//! Deterministic transaction load for generated blocks. From a given slot on, before each block is produced the
//! builder EL's pool is topped up with calls to a small contract that writes a given number of storage slots, sized
//! from gas estimates so every block carries up to `gas_per_block` of state writes. Senders are the genesis-funded accounts of the
//! mnemonic (`m/44'/60'/0'/0/i`), so nothing has to be funded on chain, and no transaction is sent before the
//! starting slot, so a split's prefix stays the same on every run.

use std::time::Duration;

use alloy_consensus::{SignableTransaction, TxEip1559, TxEnvelope};
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, Bytes, TxKind, U256};
use alloy_signer::SignerSync;
use alloy_signer_local::{MnemonicBuilder, PrivateKeySigner, coins_bip39::English};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use tracing::info;
use types::Slot;

/// Runtime of the load contract. Slot 0 holds a counter n; a call with a 32-byte word k in its calldata writes the
/// block number to slots `(n + 1) & 0xfffff` and on, k of them, then stores n + k. The first million writes create
/// slots; later ones rewrite them, so state stays bounded while every block changes thousands of slots. The count is
/// explicit because forks that price state growth separately make a gas-left loop overrun and revert.
const RUNTIME: [u8; 36] = [
    0x5f, 0x54, 0x5f, 0x35, // PUSH0 SLOAD PUSH0 CALLDATALOAD   [n, k]
    0x5b, // JUMPDEST (loop, 0x04)
    0x80, 0x15, 0x61, 0x00, 0x1f, 0x57, // DUP1 ISZERO PUSH2 end JUMPI   [n, k]
    0x60, 0x01, 0x90, 0x03, // PUSH1 1 SWAP1 SUB                  [n, k-1]
    0x90, 0x60, 0x01, 0x01, // SWAP1 PUSH1 1 ADD                  [k-1, n+1]
    0x43, 0x81, // NUMBER DUP2                                 [k-1, n+1, number, n+1]
    0x62, 0x0f, 0xff, 0xff, 0x16, // PUSH3 0xfffff AND           [k-1, n+1, number, key]
    0x55, 0x90, // SSTORE SWAP1                                [n+1, k-1]
    0x60, 0x04, 0x56, // PUSH1 loop JUMP
    0x5b, 0x50, 0x5f, 0x55, 0x00, // JUMPDEST (end, 0x1f) POP PUSH0 SSTORE STOP
];

/// Copies the runtime that follows it into memory and returns it.
const INIT_PREFIX: [u8; 10] = [0x60, 36, 0x60, 10, 0x5f, 0x39, 0x60, 36, 0x5f, 0xf3];

/// Writes per estimate probe; the per-write gas is re-estimated every `ESTIMATE_EVERY` loaded slots.
const PROBE_WRITES: u64 = 100;
const ESTIMATE_EVERY: u64 = 32;
/// Share of each transaction's gas limit the writes aim to use, leaving room for estimate drift.
const FILL: f64 = 0.85;

const DEPLOY_GAS: u64 = 5_000_000;
/// Slots the deployment may take to be mined before the run fails.
const DEPLOY_WITHIN_SLOTS: u64 = 8;
/// How long the builder's JSON-RPC may take to come up.
const RPC_READY_TIMEOUT: Duration = Duration::from_secs(120);
const TIP: u128 = 1_000_000_000;

#[derive(Debug, Clone)]
pub struct LoadConfig {
    /// The builder EL's JSON-RPC endpoint (not the engine API).
    pub rpc_url: String,
    pub from_slot: Slot,
    pub gas_per_block: u64,
    pub tx_gas: u64,
    pub senders: usize,
}

struct Sender {
    signer: PrivateKeySigner,
    address: Address,
    nonce: u64,
}

/// Totals for the summary.
#[derive(Debug, Clone, Default, Serialize)]
pub struct LoadSummary {
    pub from_slot: u64,
    pub gas_per_block: u64,
    pub tx_gas: u64,
    pub contract: Option<Address>,
    pub transactions_sent: u64,
    /// Blocks from the first one that could carry load through the last one before the final slot: those with
    /// gas used, those without, and their total gas used.
    pub blocks_loaded: u64,
    pub blocks_without_load: u64,
    pub gas_used: u64,
    /// Storage writes per transaction at the last estimate.
    pub writes_per_tx: u64,
}

pub struct Load {
    config: LoadConfig,
    http: reqwest::Client,
    chain_id: u64,
    senders: Vec<Sender>,
    next_sender: usize,
    /// The deployment's slot and nonce, until it is mined and its code checked.
    deployed_at: Option<(Slot, u64)>,
    /// Writes per transaction and the gas such a transaction uses, from the last estimate, and the top-up it was
    /// made at.
    writes: Option<(u64, u64, u64)>,
    top_ups: u64,
    /// The first block that can carry load, and the last block counted into the summary.
    first_block: Option<u64>,
    counted_through: u64,
    summary: LoadSummary,
}

pub fn contract_address(deployer: Address, nonce: u64) -> Address {
    deployer.create(nonce)
}

pub fn init_code() -> Bytes {
    let mut code = INIT_PREFIX.to_vec();
    code.extend_from_slice(&RUNTIME);
    code.into()
}

impl Load {
    pub async fn new(config: LoadConfig, mnemonic: &str) -> Result<Self> {
        if config.senders == 0 || config.tx_gas == 0 {
            bail!("load needs at least one sender and a positive gas per transaction");
        }
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()?;
        let mut load = Self {
            summary: LoadSummary {
                from_slot: config.from_slot.as_u64(),
                gas_per_block: config.gas_per_block,
                tx_gas: config.tx_gas,
                ..Default::default()
            },
            config,
            http,
            chain_id: 0,
            senders: vec![],
            next_sender: 0,
            deployed_at: None,
            writes: None,
            top_ups: 0,
            first_block: None,
            counted_through: 0,
        };
        // The builder starts alongside the worker and may not answer yet.
        let deadline = std::time::Instant::now() + RPC_READY_TIMEOUT;
        load.chain_id = loop {
            match load.rpc("eth_chainId", json!([])).await {
                Ok(id) => break parse_quantity(&id)?,
                Err(e) if std::time::Instant::now() < deadline => {
                    info!(error = %format!("{e:#}"), "Waiting for the builder's JSON-RPC");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                Err(e) => return Err(e.context("the builder's JSON-RPC never answered")),
            }
        };
        for index in 0..load.config.senders {
            let signer = MnemonicBuilder::<English>::default()
                .phrase(mnemonic.trim())
                .derivation_path(format!("m/44'/60'/0'/0/{index}"))?
                .build()
                .map_err(|e| anyhow!("deriving load sender {index}: {e}"))?;
            let address = signer.address();
            let nonce = parse_quantity(
                &load
                    .rpc("eth_getTransactionCount", json!([address, "pending"]))
                    .await?,
            )?;
            load.senders.push(Sender {
                signer,
                address,
                nonce,
            });
        }
        info!(
            senders = load.senders.len(),
            chain_id = load.chain_id,
            from_slot = %load.config.from_slot,
            gas_per_block = load.config.gas_per_block,
            "Transaction load ready"
        );
        Ok(load)
    }

    pub fn summary(&self) -> &LoadSummary {
        &self.summary
    }

    async fn rpc(&self, method: &str, params: Value) -> Result<Value> {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let doc: Value = self
            .http
            .post(&self.config.rpc_url)
            .json(&body)
            .send()
            .await
            .with_context(|| format!("{method} to {}", self.config.rpc_url))?
            .json()
            .await?;
        if let Some(error) = doc.get("error") {
            bail!("{method}: {error}");
        }
        Ok(doc["result"].clone())
    }

    async fn send(
        &mut self,
        sender: usize,
        to: TxKind,
        input: Bytes,
        gas: u64,
        max_fee: u128,
    ) -> Result<()> {
        let from = &mut self.senders[sender];
        let tx = TxEip1559 {
            chain_id: self.chain_id,
            nonce: from.nonce,
            gas_limit: gas,
            max_fee_per_gas: max_fee,
            max_priority_fee_per_gas: TIP,
            to,
            value: U256::ZERO,
            access_list: Default::default(),
            input,
        };
        let signature = from
            .signer
            .sign_hash_sync(&tx.signature_hash())
            .map_err(|e| anyhow!("signing: {e}"))?;
        let raw = TxEnvelope::Eip1559(tx.into_signed(signature)).encoded_2718();
        from.nonce += 1;
        self.rpc(
            "eth_sendRawTransaction",
            json!([format!("0x{}", hex::encode(raw))]),
        )
        .await?;
        self.summary.transactions_sent += 1;
        Ok(())
    }

    async fn estimate(&self, contract: Address, writes: u64) -> Result<u64> {
        parse_quantity(
            &self
                .rpc(
                    "eth_estimateGas",
                    json!([{"from": self.senders[0].address, "to": contract, "data": calldata(writes)}]),
                )
                .await?,
        )
    }

    /// Writes that fit `FILL` of a transaction's gas, from the marginal cost of a write at the current state.
    async fn writes_per_tx(&self, contract: Address) -> Result<(u64, u64)> {
        let one = self.estimate(contract, PROBE_WRITES).await?;
        let two = self.estimate(contract, 2 * PROBE_WRITES).await?;
        let per_write = (two.saturating_sub(one) / PROBE_WRITES).max(1);
        let base = one.saturating_sub(per_write * PROBE_WRITES);
        let budget = (self.config.tx_gas as f64 * FILL) as u64;
        let writes = budget.saturating_sub(base) / per_write;
        info!(
            per_write,
            base, writes, "Estimated load writes per transaction"
        );
        ensure!(
            writes > 0,
            "a {}-gas load transaction fits no write",
            self.config.tx_gas
        );
        Ok((writes, base + writes * per_write))
    }

    /// Tops the builder's pool up to one block's worth of load before `slot` is produced.
    pub async fn before_slot(&mut self, slot: Slot) -> Result<()> {
        if slot < self.config.from_slot || self.config.gas_per_block == 0 {
            return Ok(());
        }
        let latest = self
            .rpc("eth_getBlockByNumber", json!(["latest", false]))
            .await?;
        let base_fee = parse_quantity_u128(&latest["baseFeePerGas"])?;
        let max_fee = base_fee * 4 + TIP;
        // What the blocks really carried: each block once, from the first one after load started.
        let number = parse_quantity(&latest["number"])?;
        let first_block = *self.first_block.get_or_insert(number + 1);
        if number >= first_block && number > self.counted_through {
            let gas = parse_quantity(&latest["gasUsed"])?;
            if gas > 0 {
                self.summary.blocks_loaded += 1;
            } else {
                self.summary.blocks_without_load += 1;
            }
            self.summary.gas_used += gas;
            self.counted_through = number;
        }
        let contract = match self.summary.contract {
            Some(contract) => contract,
            None => {
                let deployer = self.senders[0].address;
                let nonce = self.senders[0].nonce;
                let contract = contract_address(deployer, nonce);
                self.send(0, TxKind::Create, init_code(), DEPLOY_GAS, max_fee)
                    .await?;
                self.summary.contract = Some(contract);
                self.deployed_at = Some((slot, nonce));
                info!(%contract, %slot, "Deploying the load contract");
                contract
            }
        };
        // Once the deployment is mined it must have produced code; calls to nothing burn no gas.
        if let Some((at, nonce)) = self.deployed_at
            && parse_quantity(
                &self
                    .rpc(
                        "eth_getTransactionCount",
                        json!([self.senders[0].address, "latest"]),
                    )
                    .await?,
            )? > nonce
        {
            let code = self.rpc("eth_getCode", json!([contract, "latest"])).await?;
            if code.as_str().is_none_or(|code| code.len() <= 2) {
                bail!(
                    "the load contract at {contract} has no code: its deployment at slot {at} failed"
                );
            }
            self.deployed_at = None;
        }
        if let Some((at, _)) = self.deployed_at {
            ensure!(
                slot.as_u64() <= at.as_u64() + DEPLOY_WITHIN_SLOTS,
                "the load contract's deployment at slot {at} was not mined within {DEPLOY_WITHIN_SLOTS} slots"
            );
            // Calls wait for the code, which the next block of this run carries.
            return Ok(());
        }
        let (writes, tx_gas_used) = match self.writes {
            Some((writes, used, at)) if self.top_ups < at + ESTIMATE_EVERY => (writes, used),
            _ => {
                let (writes, used) = self.writes_per_tx(contract).await?;
                self.writes = Some((writes, used, self.top_ups));
                self.summary.writes_per_tx = writes;
                (writes, used)
            }
        };
        // Our own transactions not yet mined, from each sender's nonce: the pool may count others' too, and some
        // builders update it asynchronously.
        let mut pending = 0;
        for sender in &self.senders {
            let mined = parse_quantity(
                &self
                    .rpc("eth_getTransactionCount", json!([sender.address, "latest"]))
                    .await?,
            )?;
            pending += sender.nonce.saturating_sub(mined);
        }
        let wanted = transactions_per_block(self.config.gas_per_block, tx_gas_used);
        for _ in pending..wanted {
            let sender = self.next_sender;
            self.next_sender = (self.next_sender + 1) % self.senders.len();
            self.send(
                sender,
                TxKind::Call(contract),
                calldata(writes),
                self.config.tx_gas,
                max_fee,
            )
            .await?;
        }
        self.top_ups += 1;
        Ok(())
    }
}

/// Enough transactions that the gas they use, not their limits, adds up to at most the block's load (at least one),
/// so a target at half the gas limit never pushes the base fee up block after block.
fn transactions_per_block(gas_per_block: u64, tx_gas_used: u64) -> u64 {
    (gas_per_block / tx_gas_used.max(1)).max(1)
}

fn calldata(writes: u64) -> Bytes {
    U256::from(writes).to_be_bytes::<32>().to_vec().into()
}

fn parse_quantity_u128(value: &Value) -> Result<u128> {
    let text = value
        .as_str()
        .ok_or_else(|| anyhow!("expected a hex quantity, got {value}"))?;
    u128::from_str_radix(text.trim_start_matches("0x"), 16)
        .with_context(|| format!("parsing {text}"))
}

fn parse_quantity(value: &Value) -> Result<u64> {
    let text = value
        .as_str()
        .ok_or_else(|| anyhow!("expected a hex quantity, got {value}"))?;
    u64::from_str_radix(text.trim_start_matches("0x"), 16)
        .with_context(|| format!("parsing {text}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_code_returns_the_runtime_that_follows_it() {
        let code = init_code();
        assert_eq!(INIT_PREFIX[1] as usize, RUNTIME.len());
        assert_eq!(INIT_PREFIX[3] as usize, INIT_PREFIX.len());
        assert_eq!(&code[INIT_PREFIX.len()..], &RUNTIME[..]);
    }

    #[test]
    fn runtime_jumps_land_on_jumpdests() {
        // PUSH1 0x04 before the loop JUMP, PUSH2 0x001f before the exit JUMPI.
        assert_eq!(RUNTIME[0x04], 0x5b);
        assert_eq!(RUNTIME[0x1f], 0x5b);
        assert_eq!((RUNTIME[0x08], RUNTIME[0x09]), (0x00, 0x1f));
        assert_eq!(
            (RUNTIME[0x1c], RUNTIME[0x1d], RUNTIME[0x1e]),
            (0x60, 0x04, 0x56)
        );
    }

    #[test]
    fn transactions_never_exceed_the_load_target() {
        // 12 x 8,432,017 = 101.18M would overshoot a 100M target at half a 200M limit and raise the base fee forever.
        assert_eq!(transactions_per_block(100_000_000, 8_432_017), 11);
        assert_eq!(transactions_per_block(100_000_000, 10_000_000), 10);
        assert_eq!(transactions_per_block(1_000_000, 8_432_017), 1);
        assert_eq!(transactions_per_block(100_000_000, 0), 100_000_000);
    }

    #[test]
    fn base_fee_parses_past_u64() {
        assert_eq!(
            parse_quantity_u128(&json!("0x10000000000000000")).unwrap(),
            1u128 << 64
        );
        assert!(parse_quantity_u128(&Value::Null).is_err());
    }

    #[test]
    fn calldata_is_one_big_endian_word() {
        let data = calldata(258);
        assert_eq!(data.len(), 32);
        assert_eq!(&data[30..], &[1, 2]);
    }

    #[test]
    fn contract_address_follows_the_deployer_nonce() {
        let deployer: Address = "0x8943545177806ED17B9F23F0a21ee5948eCaa776"
            .parse()
            .unwrap();
        assert_ne!(contract_address(deployer, 0), contract_address(deployer, 1));
    }
}
