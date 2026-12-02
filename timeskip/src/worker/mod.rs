//! `timeskip serve`: one worker per builder EL. It generates one run from its config file as soon as it
//! starts, validates it, then serves it read-only: `/v1/...` on the API port and a checkpoint beacon API at
//! the root of the beacon port. The mnemonic comes from `TIMESKIP_MNEMONIC`; nothing secret goes in requests.

mod api;
mod beacon;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail, ensure};
use eip_3076::Interchange;
use serde::{Deserialize, Serialize};
use tracing::{error, info};
use types::{Address, ChainSpec, EthSpec, GraffitiString, MainnetEthSpec, MinimalEthSpec};

use crate::cli::{Cli, SigningMode, parse_index_ranges};
use crate::network;
use crate::run_files::{Anchor, Block, Manifest, Progress, SlotAttesters, Summary};

/// The worker config file (`--config`). Paths are the worker's own; the engine JWT is read from a file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerConfig {
    /// Directory holding `config.yaml` and `genesis.ssz`.
    pub testnet_dir: PathBuf,
    pub validator_count: usize,
    /// Engine API of the builder EL that builds and executes this run's payloads.
    pub engine_url: String,
    pub jwt_secret: PathBuf,
    /// The run goes to `<data_dir>/run`, the worker's state to `<data_dir>/status.json`.
    pub data_dir: PathBuf,
    pub stop: StopConfig,
    #[serde(default)]
    pub expect: ExpectConfig,
    #[serde(default)]
    pub split: Option<SplitConfig>,
    #[serde(default)]
    pub signing: Option<SigningMode>,
    #[serde(default)]
    pub fee_recipient: Option<Address>,
    #[serde(default)]
    pub graffiti: Option<String>,
    /// Also write a JSON copy of each block next to its SSZ.
    #[serde(default)]
    pub write_json: bool,
    #[serde(default = "default_api_port")]
    pub api_port: u16,
    #[serde(default = "default_beacon_port")]
    pub beacon_port: u16,
}

fn default_api_port() -> u16 {
    5000
}

fn default_beacon_port() -> u16 {
    5052
}

/// When generation stops: at `until_slot`, at `until_finalized_epoch`, or (neither set) at the wall
/// clock plus `ahead_slots`, never past `max_slot`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StopConfig {
    pub until_slot: Option<u64>,
    pub until_finalized_epoch: Option<u64>,
    pub ahead_slots: Option<u64>,
    pub max_slot: Option<u64>,
}

/// Checks on the finished run before it reports `ready`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectConfig {
    pub head_slot: Option<u64>,
    pub justified_epoch: Option<u64>,
    pub finalized_epoch: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SplitConfig {
    pub slot: u64,
    /// Validator index ranges, such as `0-95,128-159`.
    pub proposers: String,
    pub attesters: Option<String>,
    #[serde(default)]
    pub expect_prefix_finality: bool,
}

impl WorkerConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let config: Self =
            yaml_serde::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        let stop = &config.stop;
        ensure!(
            stop.until_slot.is_none() || stop.until_finalized_epoch.is_none(),
            "stop: set until_slot or until_finalized_epoch, not both"
        );
        ensure!(
            (stop.until_slot.is_none() && stop.until_finalized_epoch.is_none())
                || (stop.ahead_slots.is_none() && stop.max_slot.is_none()),
            "stop: ahead_slots and max_slot only apply to a wall-clock stop"
        );
        Ok(config)
    }

    fn run_dir(&self) -> PathBuf {
        self.data_dir.join("run")
    }

    /// The generator's own command line for this config, with the mnemonic from the environment.
    fn cli(&self) -> Result<Cli> {
        let mnemonic = std::env::var("TIMESKIP_MNEMONIC")
            .context("TIMESKIP_MNEMONIC is not set; the worker reads the mnemonic from it")?;
        let ranges = |value: &str| parse_index_ranges(value).map_err(|e| anyhow!(e));
        let (split_slot, proposers, attesters, expect_prefix_finality) = match &self.split {
            Some(split) => (
                Some(split.slot),
                Some(ranges(&split.proposers)?),
                split.attesters.as_deref().map(ranges).transpose()?,
                split.expect_prefix_finality,
            ),
            None => (None, None, None, false),
        };
        Ok(Cli {
            testnet_dir: self.testnet_dir.clone(),
            mnemonic,
            validator_count: self.validator_count,
            engine_url: self.engine_url.clone(),
            jwt_secret: self.jwt_secret.clone(),
            until_slot: self.stop.until_slot,
            until_finalized_epoch: self.stop.until_finalized_epoch,
            max_slot: self.stop.max_slot,
            ahead_slots: self.stop.ahead_slots.unwrap_or(0),
            output_dir: self.run_dir(),
            signing: self.signing.unwrap_or(SigningMode::Summed),
            fee_recipient: match self.fee_recipient {
                Some(address) => address,
                None => "0x8943545177806ED17B9F23F0a21ee5948eCaa776".parse()?,
            },
            graffiti: self
                .graffiti
                .as_deref()
                .unwrap_or("timeskip")
                .parse::<GraffitiString>()
                .map_err(|e| anyhow!("graffiti: {e}"))?,
            no_json: !self.write_json,
            split_slot,
            proposers,
            attesters,
            expect_prefix_finality,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Generating,
    Ready,
    Failed,
}

/// `<data_dir>/status.json`: the terminal state is written only once the run is validated.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredStatus {
    state: State,
    error: Option<String>,
    started_at: u64,
    finished_at: Option<u64>,
}

/// A validated run, loaded once it is ready.
pub struct Run {
    summary: Summary,
    summary_json: serde_json::Value,
    manifest: Vec<Block>,
    attesters: Vec<SlotAttesters>,
    interchange: Interchange,
    anchor: Option<beacon::AnchorFiles>,
}

pub struct Worker {
    config: WorkerConfig,
    spec: ChainSpec,
    slots_per_epoch: u64,
    genesis_time: u64,
    status: RwLock<StoredStatus>,
    run: OnceLock<Run>,
    /// Payload, block and envelope files before this slot were pruned.
    pruned_before: AtomicU64,
    network: beacon::NetworkFiles,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
}

impl Worker {
    fn run_dir(&self) -> PathBuf {
        self.config.run_dir()
    }

    pub fn state(&self) -> State {
        self.status.read().map(|s| s.state).unwrap_or(State::Failed)
    }

    pub fn run(&self) -> Option<&Run> {
        self.run.get()
    }

    fn set_status(&self, state: State, error: Option<String>) -> Result<()> {
        let stored = {
            let mut status = self
                .status
                .write()
                .map_err(|_| anyhow!("status lock poisoned"))?;
            status.state = state;
            status.error = error;
            if state != State::Generating {
                status.finished_at = Some(now());
            }
            status.clone()
        };
        write_atomic(
            &self.config.data_dir.join("status.json"),
            &serde_json::to_vec_pretty(&stored)?,
        )
    }

    /// The generator's last epoch-boundary progress, while it runs.
    pub fn progress(&self) -> Option<Progress> {
        read_json(&self.run_dir().join("progress.json")).ok()
    }

    /// Highest slot whose generated files are complete: the whole run once ready, else the last epoch boundary.
    pub fn complete_through(&self) -> Option<u64> {
        match self.run() {
            Some(run) => run.manifest.last().map(|block| block.slot),
            None => self.progress().map(|p| p.head_slot),
        }
    }

    pub fn status_json(&self) -> serde_json::Value {
        let status = self.status.read().map(|s| s.clone()).ok();
        let progress = self.progress();
        let run = self.run();
        serde_json::json!({
            "state": self.state(),
            "error": status.as_ref().and_then(|s| s.error.clone()),
            "started_at": status.as_ref().map(|s| s.started_at),
            "finished_at": status.as_ref().and_then(|s| s.finished_at),
            "progress": progress.map(|p| serde_json::json!({
                "head_slot": p.head_slot,
                "finalized_epoch": p.finalized_epoch,
                "finalized_slot": p.finalized_epoch * self.slots_per_epoch,
            })),
            "anchor": run.and_then(|r| r.summary.anchor.clone()),
            "last_slot": run.and_then(|r| r.summary.last_slot),
            "pruned_before": self.pruned_before.load(Ordering::Relaxed),
            "genesis_time": self.genesis_time,
            "seconds_per_slot": self.spec.get_slot_duration().as_secs(),
            "slots_per_epoch": self.slots_per_epoch,
        })
    }

    pub fn manifest(&self) -> Option<Manifest> {
        self.run().map(|run| Manifest {
            anchor: run.summary.anchor.clone(),
            blocks: run.manifest.clone(),
        })
    }

    /// Deletes payload, block and envelope files before `before_slot`, which no consumer reads again.
    /// Only slots the ELs can already be fed past may go: up to the finalized checkpoint while generating,
    /// up to the anchor once ready.
    pub fn prune(&self, before_slot: u64) -> Result<u64> {
        let limit = match self.run() {
            Some(run) => run
                .summary
                .anchor
                .as_ref()
                .map(|anchor| anchor.slot)
                .ok_or_else(|| anyhow!("the run has no anchor, so nothing may be pruned"))?,
            None => self
                .progress()
                .map(|p| p.finalized_epoch * self.slots_per_epoch)
                .unwrap_or(0),
        };
        ensure!(
            before_slot <= limit,
            "cannot prune before slot {before_slot}: only slots before {limit} may go"
        );
        let from = self.pruned_before.load(Ordering::Relaxed);
        let dir = self.run_dir();
        for slot in from..before_slot {
            for path in [
                format!("payloads/{slot}.json"),
                format!("blocks/{slot}.ssz"),
                format!("blocks/{slot}.json"),
                format!("envelopes/{slot}.ssz"),
                format!("envelopes/{slot}.json"),
            ] {
                match std::fs::remove_file(dir.join(&path)) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e).with_context(|| format!("removing {path}")),
                }
            }
        }
        let pruned = from.max(before_slot);
        self.pruned_before.store(pruned, Ordering::Relaxed);
        write_atomic(
            &self.config.data_dir.join("pruned_before"),
            pruned.to_string().as_bytes(),
        )?;
        Ok(pruned)
    }

    /// The run's EIP-3076 watermark through `through_slot` (`None`: at the tip).
    pub fn interchange(&self, through_slot: Option<u64>) -> Result<Interchange> {
        let run = self.run().ok_or_else(|| anyhow!("the run is not ready"))?;
        let last_slot = run.summary.last_slot.unwrap_or(0);
        crate::interchange::through_slot(
            &run.interchange,
            last_slot,
            &run.manifest,
            &run.attesters,
            through_slot.unwrap_or(last_slot),
        )
    }

    /// Loads the finished run and checks it before it is served as `ready`.
    fn validate(&self) -> Result<Run> {
        let dir = self.run_dir();
        let summary_json: serde_json::Value = read_json(&dir.join("summary.json"))?;
        let summary: Summary =
            serde_json::from_value(summary_json.clone()).context("parsing summary.json")?;
        let manifest: Vec<Block> = read_json(&dir.join("manifest.json"))?;
        let attesters: Vec<SlotAttesters> = read_json(&dir.join("attesters.json"))?;
        let interchange: Interchange = read_json(&dir.join("interchange.json"))?;

        ensure!(!manifest.is_empty(), "the run has no blocks");
        ensure!(
            interchange.data.len() == self.config.validator_count,
            "interchange.json has {} keys, expected {}",
            interchange.data.len(),
            self.config.validator_count
        );
        let mut parent = summary.genesis_block_root;
        let mut previous_slot = 0;
        let check_files = |block: &Block| -> Result<()> {
            let size = std::fs::metadata(dir.join(format!("blocks/{}.ssz", block.slot)))
                .with_context(|| format!("block file for slot {}", block.slot))?
                .len();
            ensure!(
                size == block.ssz_bytes as u64,
                "blocks/{}.ssz has {size} bytes, the manifest says {}",
                block.slot,
                block.ssz_bytes
            );
            ensure!(
                dir.join(format!("payloads/{}.json", block.slot)).exists(),
                "missing payloads/{}.json",
                block.slot
            );
            ensure!(
                !block.has_envelope() || dir.join(format!("envelopes/{}.ssz", block.slot)).exists(),
                "missing envelopes/{}.ssz",
                block.slot
            );
            Ok(())
        };
        for block in &manifest {
            ensure!(
                block.slot > previous_slot,
                "manifest is out of order at slot {}",
                block.slot
            );
            ensure!(
                block.parent_root == parent,
                "block {} at slot {} does not build on the previous block {parent:?}",
                block.root,
                block.slot
            );
            // A feeder may prune while this runs; files it removed are not missing.
            if let Err(e) = check_files(block)
                && block.slot >= self.pruned_before.load(Ordering::Relaxed)
            {
                return Err(e);
            }
            parent = block.root;
            previous_slot = block.slot;
        }
        ensure!(
            summary.last_slot == Some(previous_slot) && summary.head_slot == previous_slot,
            "summary head slot {} / last slot {:?} is not the manifest's last block slot {previous_slot}",
            summary.head_slot,
            summary.last_slot
        );

        let anchor = match &summary.anchor {
            Some(anchor) => Some(self.validate_anchor(anchor, &manifest)?),
            None => None,
        };

        let expect = &self.config.expect;
        let checkpoints = &summary.finality_checkpoints;
        if let Some(slot) = expect.head_slot {
            ensure!(
                summary.head_slot >= slot,
                "head slot {} is before the expected {slot}",
                summary.head_slot
            );
        }
        if let Some(epoch) = expect.justified_epoch {
            ensure!(
                checkpoints.current_justified.epoch >= epoch,
                "justified epoch {} is before the expected {epoch}",
                checkpoints.current_justified.epoch
            );
        }
        if let Some(epoch) = expect.finalized_epoch {
            ensure!(
                checkpoints.finalized.epoch >= epoch,
                "finalized epoch {} is before the expected {epoch}",
                checkpoints.finalized.epoch
            );
        }

        Ok(Run {
            summary,
            summary_json,
            manifest,
            attesters,
            interchange,
            anchor,
        })
    }

    fn validate_anchor(&self, anchor: &Anchor, manifest: &[Block]) -> Result<beacon::AnchorFiles> {
        let block = manifest
            .iter()
            .find(|block| block.slot == anchor.slot)
            .ok_or_else(|| anyhow!("anchor slot {} has no block", anchor.slot))?;
        ensure!(
            block.root == anchor.block_root,
            "anchor root {:?} is not the block at slot {}",
            anchor.block_root,
            anchor.slot
        );
        let files = beacon::AnchorFiles::load(&self.run_dir().join("anchor"))?;
        ensure!(
            files.envelope_ssz.is_some() == block.has_envelope(),
            "anchor envelope files do not match the manifest"
        );
        Ok(files)
    }
}

pub async fn serve(config_path: &Path) -> Result<()> {
    let config = WorkerConfig::load(config_path)?;
    match network::preset(&config.testnet_dir)?.as_str() {
        "mainnet" => serve_preset::<MainnetEthSpec>(config).await,
        "minimal" => serve_preset::<MinimalEthSpec>(config).await,
        other => bail!("unsupported preset {other}"),
    }
}

async fn serve_preset<E: EthSpec>(config: WorkerConfig) -> Result<()> {
    let network = network::load::<E>(&config.testnet_dir)?;
    let cli = config.cli()?;
    std::fs::create_dir_all(&config.data_dir)
        .with_context(|| format!("creating {}", config.data_dir.display()))?;

    let status_path = config.data_dir.join("status.json");
    let previous: Option<StoredStatus> = read_json(&status_path).ok();
    let pruned_before = std::fs::read_to_string(config.data_dir.join("pruned_before"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    let fresh = previous.is_none() && !config.run_dir().exists();
    let initial = match &previous {
        Some(status) => status.clone(),
        None => StoredStatus {
            state: State::Generating,
            error: None,
            started_at: now(),
            finished_at: None,
        },
    };

    let worker = Arc::new(Worker {
        network: beacon::NetworkFiles::load(&config.testnet_dir)?,
        slots_per_epoch: E::slots_per_epoch(),
        genesis_time: network.genesis_state.genesis_time(),
        spec: network.spec.clone(),
        config,
        status: RwLock::new(initial),
        run: OnceLock::new(),
        pruned_before: AtomicU64::new(pruned_before),
    });
    drop(network);

    // The HTTP servers get their own runtime: block production blocks the generator's threads.
    let server = worker.clone();
    std::thread::Builder::new()
        .name("http".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("building the HTTP runtime");
            if let Err(e) = runtime.block_on(serve_http::<E>(server)) {
                error!("HTTP server stopped: {e:#}");
                std::process::exit(1);
            }
        })?;

    if fresh {
        worker.set_status(State::Generating, None)?;
        info!(dir = %worker.run_dir().display(), "Generating");
        let result = match crate::run(cli).await {
            Ok(()) => worker.validate(),
            Err(e) => Err(e),
        };
        match result {
            Ok(run) => {
                let _ = worker.run.set(run);
                worker.set_status(State::Ready, None)?;
                info!("Run validated and ready");
            }
            Err(e) => {
                error!("Run failed: {e:#}");
                worker.set_status(State::Failed, Some(format!("{e:#}")))?;
            }
        }
    } else {
        match previous.map(|status| status.state) {
            Some(State::Ready) => match worker.validate() {
                Ok(run) => {
                    let _ = worker.run.set(run);
                    info!("Serving the run from a previous start");
                }
                Err(e) => worker.set_status(
                    State::Failed,
                    Some(format!("the stored run no longer validates: {e:#}")),
                )?,
            },
            Some(State::Failed) => info!("Serving the failure from a previous start"),
            _ => worker.set_status(
                State::Failed,
                Some("the worker restarted while generating; the run is incomplete".into()),
            )?,
        }
    }

    std::future::pending::<()>().await;
    Ok(())
}

async fn serve_http<E: EthSpec>(worker: Arc<Worker>) -> Result<()> {
    let api = tokio::net::TcpListener::bind(("0.0.0.0", worker.config.api_port)).await?;
    let beacon = tokio::net::TcpListener::bind(("0.0.0.0", worker.config.beacon_port)).await?;
    info!(
        api_port = worker.config.api_port,
        beacon_port = worker.config.beacon_port,
        "Serving"
    );
    let api_server = axum::serve(api, api::router::<E>(worker.clone()));
    let beacon_server = axum::serve(beacon, beacon::router(worker));
    tokio::try_join!(api_server, beacon_server)?;
    Ok(())
}
