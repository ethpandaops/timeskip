//! `timeskip serve`: one worker per builder EL. It generates one run from its config file as soon as it
//! starts, validates it, then serves it: `/v1/...` on the API port and a checkpoint beacon API at the root of
//! the beacon port. The mnemonic comes from `TIMESKIP_MNEMONIC`; nothing secret goes in requests.
//!
//! The API is read-only except for two calls a bootstrap makes: `POST /v1/prune` (opt-in with `prune: true`)
//! drops files no consumer reads again, and `POST /v1/cutoff` records the handover slot, after which nothing
//! signed after it is served again, so nothing can replay blocks or attestations the live validators may also
//! sign.

mod api;
mod beacon;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail, ensure};
use axum::http::StatusCode;
use bytes::Bytes;
use eip_3076::Interchange;
use futures::FutureExt;
use serde::{Deserialize, Serialize};
use tracing::{error, info};
use types::{ChainSpec, EthSpec, MainnetEthSpec, MinimalEthSpec};

use crate::cli::{Cli, SigningMode};
use crate::network;
use crate::run_files::{Anchor, Block, Manifest, Progress, SlotAttesters, Summary, write_atomic};
use crate::watermark::SLOT_ATTESTER_HISTORY;

/// The worker config file (`--config`). Paths are the worker's own; the engine JWT is read from a file.
/// Generator options left out take the command line's defaults.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerConfig {
    /// Directory holding `config.yaml` and `genesis.ssz`.
    pub testnet_dir: PathBuf,
    pub validator_count: usize,
    /// Engine API of the builder EL that builds and executes this run's payloads.
    pub engine_url: String,
    pub jwt_secret: PathBuf,
    /// The run goes to `<data_dir>/run`, the worker's state next to it.
    pub data_dir: PathBuf,
    pub stop: StopConfig,
    #[serde(default)]
    pub expect: Option<ExpectConfig>,
    #[serde(default)]
    pub split: Option<SplitConfig>,
    #[serde(default)]
    pub load: Option<LoadConfigFile>,
    #[serde(default)]
    pub signing: Option<SigningMode>,
    #[serde(default)]
    pub fee_recipient: Option<String>,
    #[serde(default)]
    pub graffiti: Option<String>,
    /// Per-slot attester records kept: a handover cutoff needs an epoch of them before it, so at least the
    /// slots generation runs ahead of the wall clock plus an epoch.
    #[serde(default)]
    pub attester_history: Option<usize>,
    /// Also write a JSON copy of each block next to its SSZ.
    #[serde(default)]
    pub write_json: bool,
    /// Allow `POST /v1/prune`.
    #[serde(default)]
    pub prune: bool,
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

/// Storage-writing transaction load from the genesis-funded accounts of the mnemonic; see `load.rs`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoadConfigFile {
    /// JSON-RPC endpoint of the builder EL.
    pub rpc_url: String,
    pub gas_per_block: u64,
    /// Default 1, or the split slot with a split.
    pub from_slot: Option<u64>,
    pub tx_gas: Option<u64>,
    pub senders: Option<usize>,
}

impl WorkerConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let config: Self =
            yaml_serde::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        Ok(config)
    }

    fn run_dir(&self) -> PathBuf {
        self.data_dir.join("run")
    }

    fn attester_history(&self) -> usize {
        self.attester_history.unwrap_or(SLOT_ATTESTER_HISTORY)
    }

    /// The generator's own command line for this config; its defaults and checks apply, and the mnemonic
    /// comes from `TIMESKIP_MNEMONIC`.
    fn cli(&self) -> Result<Cli> {
        let mut args: Vec<String> = vec!["timeskip".into()];
        let mut flag = |name: &str, value: String| {
            args.push(format!("--{name}"));
            args.push(value);
        };
        let path = |p: &Path| p.display().to_string();
        flag("testnet-dir", path(&self.testnet_dir));
        flag("validator-count", self.validator_count.to_string());
        flag("engine-url", self.engine_url.clone());
        flag("jwt-secret", path(&self.jwt_secret));
        flag("output-dir", path(&self.run_dir()));
        flag("attester-history", self.attester_history().to_string());
        let stop = &self.stop;
        let numbers = [
            ("until-slot", stop.until_slot),
            ("until-finalized-epoch", stop.until_finalized_epoch),
            ("ahead-slots", stop.ahead_slots),
            ("max-slot", stop.max_slot),
        ];
        for (name, value) in numbers {
            if let Some(value) = value {
                flag(name, value.to_string());
            }
        }
        if let Some(split) = &self.split {
            flag("split-slot", split.slot.to_string());
            flag("proposers", split.proposers.clone());
            if let Some(attesters) = &split.attesters {
                flag("attesters", attesters.clone());
            }
        }
        if let Some(load) = &self.load {
            flag("load-rpc-url", load.rpc_url.clone());
            flag("load-gas-per-block", load.gas_per_block.to_string());
            for (name, value) in [
                ("load-from-slot", load.from_slot),
                ("load-tx-gas", load.tx_gas),
                ("load-senders", load.senders.map(|n| n as u64)),
            ] {
                if let Some(value) = value {
                    flag(name, value.to_string());
                }
            }
        }
        if let Some(signing) = self.signing {
            flag("signing", signing.as_str().into());
        }
        if let Some(fee_recipient) = &self.fee_recipient {
            flag("fee-recipient", fee_recipient.clone());
        }
        if let Some(graffiti) = &self.graffiti {
            flag("graffiti", graffiti.clone());
        }
        if self
            .split
            .as_ref()
            .is_some_and(|s| s.expect_prefix_finality)
        {
            args.push("--expect-prefix-finality".into());
        }
        if !self.write_json {
            args.push("--no-json".into());
        }
        <Cli as clap::Parser>::try_parse_from(&args).map_err(|e| anyhow!("worker config: {e}"))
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

/// `<data_dir>/pruned.json`: files before `before` / `payloads_before` are no longer served, written before any file
/// is removed. The `cleaned_*` fields say how far the files are actually gone, written after; a prune interrupted
/// in between resumes the removal on the next request.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Pruned {
    pub before: u64,
    pub payloads_before: u64,
    #[serde(default)]
    cleaned_before: u64,
    #[serde(default)]
    payloads_cleaned_before: u64,
}

/// An API failure with its HTTP status.
#[derive(Debug)]
pub struct ApiError(pub StatusCode, pub String);

impl ApiError {
    fn new(code: StatusCode, message: impl Into<String>) -> Self {
        Self(code, message.into())
    }
}

/// A validated run, loaded once it is ready; the documents the API serves are encoded once.
pub struct Run {
    summary: Summary,
    summary_json: Bytes,
    manifest: Vec<Block>,
    manifest_json: Bytes,
    attesters: Vec<SlotAttesters>,
    interchange: Interchange,
    /// The slot of the oldest kept attester record, when older ones were dropped.
    truncated_from: Option<u64>,
    anchor: Option<beacon::AnchorFiles>,
}

impl Run {
    fn last_slot(&self) -> u64 {
        self.manifest.last().map_or(0, |block| block.slot)
    }
}

pub struct Worker {
    config: WorkerConfig,
    spec: ChainSpec,
    slots_per_epoch: u64,
    slot_duration_ms: u64,
    genesis_time: u64,
    status: RwLock<StoredStatus>,
    run: OnceLock<Run>,
    pruned_before: AtomicU64,
    payloads_pruned_before: AtomicU64,
    /// The handover slot recorded by `POST /v1/cutoff`.
    cutoff: RwLock<Option<u64>>,
    /// Serializes prune and cutoff.
    mutation: Mutex<()>,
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

/// The slot files a prune removes; payloads alone when `payloads_only`.
fn slot_files(slot: u64, payloads_only: bool) -> Vec<String> {
    let mut files = vec![format!("payloads/{slot}.json")];
    if !payloads_only {
        for sub in ["blocks", "envelopes"] {
            files.push(format!("{sub}/{slot}.ssz"));
            files.push(format!("{sub}/{slot}.json"));
        }
    }
    files
}

impl Worker {
    fn new(
        config: WorkerConfig,
        spec: ChainSpec,
        slots_per_epoch: u64,
        genesis_time: u64,
        network: beacon::NetworkFiles,
    ) -> Result<Self> {
        let previous: Option<StoredStatus> = read_json(&config.data_dir.join("status.json")).ok();
        let pruned: Pruned = read_json(&config.data_dir.join("pruned.json")).unwrap_or_default();
        // A recorded handover must never be forgotten: only a missing file means none was recorded.
        let cutoff_path = config.data_dir.join("cutoff");
        let cutoff = match std::fs::read_to_string(&cutoff_path) {
            Ok(text) => Some(
                text.trim()
                    .parse::<u64>()
                    .with_context(|| format!("parsing {}", cutoff_path.display()))?,
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e).with_context(|| format!("reading {}", cutoff_path.display())),
        };
        Ok(Self {
            slot_duration_ms: u64::try_from(spec.get_slot_duration().as_millis())?,
            spec,
            slots_per_epoch,
            genesis_time,
            status: RwLock::new(previous.unwrap_or(StoredStatus {
                state: State::Generating,
                error: None,
                started_at: now(),
                finished_at: None,
            })),
            run: OnceLock::new(),
            pruned_before: AtomicU64::new(pruned.before),
            payloads_pruned_before: AtomicU64::new(pruned.payloads_before),
            cutoff: RwLock::new(cutoff),
            mutation: Mutex::new(()),
            network,
            config,
        })
    }

    fn run_dir(&self) -> PathBuf {
        self.config.run_dir()
    }

    pub fn state(&self) -> State {
        self.status.read().map(|s| s.state).unwrap_or(State::Failed)
    }

    pub fn run(&self) -> Option<&Run> {
        self.run.get()
    }

    pub fn cutoff(&self) -> Option<u64> {
        self.cutoff.read().ok().and_then(|c| *c)
    }

    fn set_status(&self, state: State, error: Option<String>) -> Result<()> {
        let stored = {
            let mut status = self
                .status
                .write()
                .map_err(|_| anyhow!("status lock poisoned"))?;
            status.state = state;
            status.error = error;
            match state {
                State::Generating => {
                    status.started_at = now();
                    status.finished_at = None;
                }
                _ => status.finished_at = Some(now()),
            }
            status.clone()
        };
        write_atomic(
            &self.config.data_dir.join("status.json"),
            &serde_json::to_vec_pretty(&stored)?,
        )
    }

    fn wall_slot(&self) -> u64 {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or_default();
        now_ms.saturating_sub(self.genesis_time * 1000) / self.slot_duration_ms.max(1)
    }

    /// The generator's last epoch-boundary progress, while it runs. Its finalized checkpoint never passes the
    /// anchor the run ends with.
    pub fn progress(&self) -> Option<Progress> {
        read_json(&self.run_dir().join("progress.json")).ok()
    }

    /// Highest slot whose generated files are complete: the whole run once ready, else the last epoch boundary.
    pub fn complete_through(&self) -> Option<u64> {
        match self.run() {
            Some(run) => Some(run.last_slot()),
            None => self.progress().map(|p| p.head_slot),
        }
    }

    /// Files of `kind` (`blocks`, `envelopes`, `payloads`) before this slot are gone.
    fn pruned_boundary(&self, kind: &str) -> u64 {
        let all = self.pruned_before.load(Ordering::Acquire);
        if kind == "payloads" {
            all.max(self.payloads_pruned_before.load(Ordering::Acquire))
        } else {
            all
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
                "finalized_slot": p.finalized_slot,
            })),
            "anchor": run.and_then(|r| r.summary.anchor.clone()),
            "last_slot": run.map(Run::last_slot),
            "cutoff_slot": self.cutoff(),
            "pruned_before": self.pruned_before.load(Ordering::Acquire),
            "payloads_pruned_before": self.pruned_boundary("payloads"),
            "prune_enabled": self.config.prune,
            "genesis_time": self.genesis_time,
            "slot_duration_ms": self.slot_duration_ms,
            "slots_per_epoch": self.slots_per_epoch,
        })
    }

    /// A slot's generated file. 404: no block at the slot; 410: pruned, or after the handover cutoff;
    /// 503: not generated yet; 409: the run failed.
    pub fn slot_file(&self, kind: &str, slot: u64, extension: &str) -> Result<Vec<u8>, ApiError> {
        // Nothing from a failed run is served, even slots it completed.
        if self.state() == State::Failed {
            return Err(ApiError::new(StatusCode::CONFLICT, "the run failed"));
        }
        if let Some(cutoff) = self.cutoff()
            && slot > cutoff
        {
            return Err(ApiError::new(
                StatusCode::GONE,
                format!("slot {slot} is after the handover cutoff {cutoff}"),
            ));
        }
        let gone = |boundary: u64| {
            ApiError::new(
                StatusCode::GONE,
                format!("slot {slot} was pruned (before {boundary})"),
            )
        };
        let boundary = self.pruned_boundary(kind);
        if slot < boundary {
            return Err(gone(boundary));
        }
        match self.complete_through() {
            Some(last) if slot <= last => {}
            _ => {
                return Err(ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("slot {slot} is not generated yet"),
                ));
            }
        }
        let path = self
            .run_dir()
            .join(kind)
            .join(format!("{slot}.{extension}"));
        std::fs::read(&path).map_err(|e| {
            let boundary = self.pruned_boundary(kind);
            if e.kind() != std::io::ErrorKind::NotFound {
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("reading {kind}/{slot}: {e}"),
                )
            } else if slot < boundary {
                gone(boundary)
            } else {
                ApiError::new(StatusCode::NOT_FOUND, format!("no {kind} at slot {slot}"))
            }
        })
    }

    /// Deletes files before `before_slot` that no consumer reads again: payloads, blocks and envelopes up to
    /// the finalized checkpoint while generating (it never passes the final anchor) and up to the anchor once
    /// ready; with `payloads_only`, payloads up to the run's end. The new boundary is persisted before any
    /// file goes, so a crash or a concurrent read never sees a missing file below it treated as missing data.
    pub fn prune(&self, before_slot: u64, payloads_only: bool) -> Result<Pruned, ApiError> {
        if !self.config.prune {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "prune is disabled; set prune: true in the worker config",
            ));
        }
        let _guard = self
            .mutation
            .lock()
            .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned"))?;
        let limit = match (self.state(), self.run()) {
            (State::Failed, _) => {
                return Err(ApiError::new(StatusCode::CONFLICT, "the run failed"));
            }
            (_, Some(run)) if payloads_only => run.last_slot() + 1,
            (_, Some(run)) => run
                .summary
                .anchor
                .as_ref()
                .map(|anchor| anchor.slot)
                .ok_or_else(|| {
                    ApiError::new(StatusCode::CONFLICT, "the run has no anchor to prune up to")
                })?,
            (_, None) => self.progress().map(|p| p.finalized_slot).unwrap_or(0),
        };
        if before_slot > limit {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                format!("cannot prune before slot {before_slot}: only slots before {limit} may go"),
            ));
        }
        let path = self.config.data_dir.join("pruned.json");
        let old: Pruned = read_json(&path).unwrap_or_default();
        let mut new = Pruned {
            before: if payloads_only {
                old.before
            } else {
                old.before.max(before_slot)
            },
            payloads_before: old.payloads_before.max(old.before).max(before_slot),
            ..old
        };
        let internal =
            |e: anyhow::Error| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"));
        let save = |pruned: &Pruned| {
            write_atomic(
                &path,
                &serde_json::to_vec(pruned).map_err(|e| internal(e.into()))?,
            )
            .map_err(internal)
        };
        save(&new)?;
        self.pruned_before.store(new.before, Ordering::Release);
        self.payloads_pruned_before
            .store(new.payloads_before, Ordering::Release);
        let dir = self.run_dir();
        // From where the last removal got to, not from the old serving boundary.
        let ranges = [
            (old.cleaned_before..new.before, false),
            (
                old.payloads_cleaned_before.max(new.before)..new.payloads_before,
                true,
            ),
        ];
        for (slots, payloads) in ranges {
            for slot in slots {
                for file in slot_files(slot, payloads) {
                    match std::fs::remove_file(dir.join(&file)) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => {
                            return Err(internal(anyhow!("removing {file}: {e}")));
                        }
                    }
                }
            }
        }
        new.cleaned_before = new.before;
        new.payloads_cleaned_before = new.payloads_before;
        save(&new)?;
        Ok(new)
    }

    /// Records the handover slot. From then on nothing signed after it is served: no block, envelope or
    /// payload past it, and no watermark past it. Recording the same slot again is a no-op.
    pub fn set_cutoff(&self, slot: u64) -> Result<u64, ApiError> {
        let _guard = self
            .mutation
            .lock()
            .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "lock poisoned"))?;
        let run = self.run().ok_or_else(|| {
            ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "the run is not ready")
        })?;
        match self.cutoff() {
            Some(existing) if existing == slot => return Ok(slot),
            Some(existing) => {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    format!("the handover cutoff is already slot {existing}"),
                ));
            }
            None => {}
        }
        if slot > run.last_slot() {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                format!(
                    "slot {slot} is past the generated history (last slot {})",
                    run.last_slot()
                ),
            ));
        }
        // The checkpoint port serves the anchor regardless of the cutoff, so a handover before it would leave
        // signed history past the handover on offer.
        if let Some(anchor) = &run.summary.anchor
            && slot < anchor.slot
        {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                format!("slot {slot} is before the anchor at slot {}", anchor.slot),
            ));
        }
        write_atomic(
            &self.config.data_dir.join("cutoff"),
            slot.to_string().as_bytes(),
        )
        .map_err(|e| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("writing cutoff: {e:#}"),
            )
        })?;
        if let Ok(mut cutoff) = self.cutoff.write() {
            *cutoff = Some(slot);
        }
        info!(slot, "Handover cutoff recorded");
        Ok(slot)
    }

    /// The run's EIP-3076 watermark through `through_slot` (`None`: at the tip).
    pub fn interchange(&self, through_slot: Option<u64>) -> Result<Interchange, ApiError> {
        let run = self.run().ok_or_else(|| {
            ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "the run is not ready")
        })?;
        let last_slot = run.last_slot();
        let through = through_slot.unwrap_or(last_slot);
        if let Some(cutoff) = self.cutoff()
            && through > cutoff
        {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                format!("the handover cutoff is slot {cutoff}; no watermark past it is served"),
            ));
        }
        crate::interchange::through_slot(
            &run.interchange,
            last_slot,
            &run.manifest,
            &run.attesters,
            through,
            run.truncated_from,
            self.slots_per_epoch,
        )
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("{e:#}")))
    }

    /// Loads the finished run and checks it before it is served as `ready`.
    fn validate(&self) -> Result<Run> {
        let dir = self.run_dir();
        let summary_bytes =
            std::fs::read(dir.join("summary.json")).context("reading summary.json")?;
        let summary: Summary =
            serde_json::from_slice(&summary_bytes).context("parsing summary.json")?;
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
        // A feeder may prune while this runs: a file that turns out missing is fine when the boundary has since
        // passed its slot.
        let check_files = |block: &Block| {
            self.check_slot_files(&dir, block)
                .or_else(|_| self.check_slot_files(&dir, block))
        };
        let mut parent = summary.genesis_block_root;
        let mut previous_slot = 0;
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
            check_files(block)?;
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

        let checkpoints = &summary.finality_checkpoints;
        if let Some(expect) = &self.config.expect {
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
        }

        let truncated_from = (attesters.len() >= self.config.attester_history())
            .then(|| attesters.first().map(|r| r.slot))
            .flatten();
        let manifest_json = serde_json::to_vec(&Manifest {
            anchor: summary.anchor.clone(),
            blocks: manifest.clone(),
        })?;
        Ok(Run {
            summary,
            summary_json: summary_bytes.into(),
            manifest,
            manifest_json: manifest_json.into(),
            attesters,
            interchange,
            truncated_from,
            anchor,
        })
    }

    /// One manifest block's files, where they are not pruned.
    fn check_slot_files(&self, dir: &Path, block: &Block) -> Result<()> {
        if block.slot >= self.pruned_boundary("blocks") {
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
                !block.has_envelope() || dir.join(format!("envelopes/{}.ssz", block.slot)).exists(),
                "missing envelopes/{}.ssz",
                block.slot
            );
        }
        ensure!(
            block.slot < self.pruned_boundary("payloads")
                || dir.join(format!("payloads/{}.json", block.slot)).exists(),
            "missing payloads/{}.json",
            block.slot
        );
        Ok(())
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

    /// Settles a previous start's state before serving: a validated run stays ready, anything else is failed.
    /// Returns true when there is nothing yet and generation should start.
    fn recover(&self) -> Result<bool> {
        let had_status = self.config.data_dir.join("status.json").exists();
        if !had_status {
            if self.run_dir().exists() {
                self.set_status(
                    State::Failed,
                    Some(
                        "the run directory exists without a worker status; not regenerating".into(),
                    ),
                )?;
                return Ok(false);
            }
            return Ok(true);
        }
        match self.state() {
            State::Ready => match self.validate() {
                Ok(run) => {
                    let _ = self.run.set(run);
                    info!("Serving the run from a previous start");
                }
                Err(e) => self.set_status(
                    State::Failed,
                    Some(format!("the stored run no longer validates: {e:#}")),
                )?,
            },
            State::Failed => info!("Serving the failure from a previous start"),
            State::Generating => self.set_status(
                State::Failed,
                Some("the worker restarted while generating; the run is incomplete".into()),
            )?,
        }
        Ok(false)
    }

    /// Generates the run and validates it, failing on an error or a panic.
    async fn generate(&self) -> Result<()> {
        let cli = self.config.cli()?;
        if let Some(max) = self.config.stop.max_slot {
            let wall = self.wall_slot();
            ensure!(
                wall <= max,
                "launch overran: the wall slot {wall} is already past slot {max}, the last one to generate"
            );
        }
        std::panic::AssertUnwindSafe(crate::run(cli))
            .catch_unwind()
            .await
            .map_err(|panic| {
                let message = panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default();
                anyhow!("the generator panicked: {message}")
            })??;
        let run = self.validate()?;
        let _ = self.run.set(run);
        Ok(())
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
    std::fs::create_dir_all(&config.data_dir)
        .with_context(|| format!("creating {}", config.data_dir.display()))?;
    let worker = Arc::new(Worker::new(
        config.clone(),
        network.spec.clone(),
        E::slots_per_epoch(),
        network.genesis_state.genesis_time(),
        beacon::NetworkFiles::load(&config.testnet_dir)?,
    )?);
    drop(network);

    // Settle a previous start before anything is served, so a restart never answers ready without its run.
    let fresh = worker.recover()?;
    if fresh {
        worker.set_status(State::Generating, None)?;
    }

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
        info!(dir = %worker.run_dir().display(), "Generating");
        match worker.generate().await {
            Ok(()) => {
                worker.set_status(State::Ready, None)?;
                info!("Run validated and ready");
            }
            Err(e) => {
                error!("Run failed: {e:#}");
                worker.set_status(State::Failed, Some(format!("{e:#}")))?;
            }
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
