use std::path::PathBuf;

use clap::{Parser, ValueEnum};
use types::{Address, Epoch, GraffitiString, Slot};

/// Build a finalized chain for every past slot of a devnet whose genesis lies in the past.
#[derive(Parser, Debug)]
#[command(name = "timeskip", version)]
pub struct Cli {
    /// Directory holding `config.yaml` and `genesis.ssz` (ethereum-package `el_cl_genesis_data`).
    #[arg(long, value_name = "DIR")]
    pub testnet_dir: PathBuf,

    /// Mnemonic the genesis validators were derived from.
    #[arg(long, env = "TIMESKIP_MNEMONIC", hide_env_values = true)]
    pub mnemonic: String,

    /// Number of validators derived from the mnemonic; must equal the genesis validator count.
    #[arg(long)]
    pub validator_count: usize,

    /// Engine API endpoint of the execution client that builds and executes the payloads.
    #[arg(long, value_name = "URL")]
    pub engine_url: String,

    /// JWT secret shared with the execution client.
    #[arg(long, value_name = "FILE")]
    pub jwt_secret: PathBuf,

    /// Stop after the block at this slot. Without a stop flag, run up to the wall-clock slot.
    #[arg(long, value_name = "SLOT", conflicts_with = "until_finalized_epoch")]
    pub until_slot: Option<u64>,

    /// Stop once the head state's finalized epoch reaches this value.
    #[arg(long, value_name = "EPOCH")]
    pub until_finalized_epoch: Option<u64>,

    /// Follow the wall clock as usual, but never produce a block past this slot.
    #[arg(long, value_name = "SLOT", conflicts_with_all = ["until_slot", "until_finalized_epoch"])]
    pub max_slot: Option<u64>,

    /// Follow the wall clock this many slots ahead, for blocks published at their slot times later.
    #[arg(long, value_name = "SLOTS", default_value_t = 0, conflicts_with_all = ["until_slot", "until_finalized_epoch"])]
    pub ahead_slots: u64,

    /// Directory for blocks, envelopes, manifest, summary and the slashing-protection interchange.
    #[arg(long, value_name = "DIR")]
    pub output_dir: PathBuf,

    /// How attestations and sync committee contributions are signed and pooled.
    #[arg(long, value_enum, default_value_t = SigningMode::Summed)]
    pub signing: SigningMode,

    /// Fee recipient for every payload.
    #[arg(long, default_value = "0x8943545177806ED17B9F23F0a21ee5948eCaa776")]
    pub fee_recipient: Address,

    /// Graffiti for every block, at most 32 bytes.
    #[arg(long, default_value = "timeskip")]
    pub graffiti: GraffitiString,

    /// Skip writing a JSON copy of each block next to its SSZ.
    #[arg(long)]
    pub no_json: bool,

    /// From this slot on, only `--proposers` propose and only `--attesters` attest, sync-sign and
    /// vote in the PTC; slots whose proposer is outside the set stay empty. Before it, everyone participates.
    #[arg(long, value_name = "SLOT", requires = "proposers")]
    pub split_slot: Option<u64>,

    /// Validator indices that propose from `--split-slot` on, e.g. `0-95,128-159` (inclusive ranges).
    #[arg(long, value_name = "RANGES", value_parser = parse_index_ranges, requires = "split_slot")]
    pub proposers: Option<IndexRanges>,

    /// Validator indices that attest, sync-sign and vote in the PTC from `--split-slot` on; default `--proposers`.
    #[arg(long, value_name = "RANGES", value_parser = parse_index_ranges, requires = "split_slot")]
    pub attesters: Option<IndexRanges>,

    /// Fail unless the head's finalized checkpoint is still a block from before `--split-slot`
    /// (the minority branch of a split).
    #[arg(long, requires = "split_slot")]
    pub expect_prefix_finality: bool,
}

/// Inclusive validator index ranges from the command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexRanges(pub Vec<(usize, usize)>);

impl IndexRanges {
    /// One flag per validator index below `count`.
    pub fn mask(&self, count: usize) -> Vec<bool> {
        let mut mask = vec![false; count];
        for &(first, last) in &self.0 {
            for flag in mask.iter_mut().take(last.saturating_add(1)).skip(first) {
                *flag = true;
            }
        }
        mask
    }
}

fn parse_index_ranges(value: &str) -> Result<IndexRanges, String> {
    let parse = |s: &str| {
        s.trim()
            .parse::<usize>()
            .map_err(|e| format!("invalid validator index '{s}': {e}"))
    };
    let mut ranges = Vec::new();
    for part in value.split(',').filter(|part| !part.trim().is_empty()) {
        let (first, last) = match part.split_once('-') {
            Some((first, last)) => (parse(first)?, parse(last)?),
            None => (parse(part)?, parse(part)?),
        };
        if first > last {
            return Err(format!("range {part} is empty"));
        }
        ranges.push((first, last));
    }
    if ranges.is_empty() {
        return Err("no validator indices given".into());
    }
    Ok(IndexRanges(ranges))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum SigningMode {
    /// One signature per committee with the summed secret keys, inserted straight into the op pool.
    Summed,
    /// One signature per validator, passed through gossip verification like the test harness.
    Harness,
}

impl SigningMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Summed => "summed",
            Self::Harness => "harness",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum StopCondition {
    WallClock { max: Option<Slot>, ahead: u64 },
    Slot(Slot),
    FinalizedEpoch(Epoch),
}

impl Cli {
    pub fn stop_condition(&self) -> StopCondition {
        match (self.until_slot, self.until_finalized_epoch) {
            (Some(slot), _) => StopCondition::Slot(Slot::new(slot)),
            (None, Some(epoch)) => StopCondition::FinalizedEpoch(Epoch::new(epoch)),
            (None, None) => StopCondition::WallClock {
                max: self.max_slot.map(Slot::new),
                ahead: self.ahead_slots,
            },
        }
    }
}
