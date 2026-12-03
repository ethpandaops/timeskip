//! `timeskip feed-engine`: replays a worker's `engine_newPayload` requests into ELs up to the run's
//! anchor, following the worker while it generates. While it runs, each EL is fed up to the finalized
//! checkpoint in the worker's progress; once the run is ready, up to the anchor and never past it,
//! since geth refuses forkchoice updates that rewind its head by more than 32 blocks. A head-only
//! forkchoice update goes out every `FCU_EVERY` payloads (geth stops taking payloads far above its head)
//! and one more at the anchor. With `--prune`, the worker drops files every EL is past.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use clap::Args;
use execution_layer::HttpJsonRpc;
use execution_layer::auth::{Auth, JwtKey, strip_prefix};
use sensitive_url::SensitiveUrl;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::watch;
use tracing::{info, warn};

use crate::client::{Refused, SlotFile, WorkerClient};
use crate::worker::State;

const FCU_EVERY: u64 = 32;
const RETRIES: u64 = 5;
const POLL: Duration = Duration::from_millis(500);
const ZERO_HASH: &str = "0x0000000000000000000000000000000000000000000000000000000000000000";

#[derive(Args, Debug)]
pub struct FeedEngineArgs {
    /// The worker's API, such as `http://ff-worker:5000`.
    #[arg(long, value_name = "URL")]
    pub worker: String,

    /// JWT secret shared with the ELs.
    #[arg(long, value_name = "FILE")]
    pub jwt_secret: PathBuf,

    /// Have the worker delete payload, block and envelope files once every EL is past them.
    #[arg(long)]
    pub prune: bool,

    /// Write per-EL results here as JSON.
    #[arg(long, value_name = "FILE")]
    pub report: Option<PathBuf>,

    /// ELs to feed, as `name=http://el:8551`.
    #[arg(required = true, value_name = "NAME=URL")]
    pub els: Vec<String>,
}

/// How far the feeders may go: up to `limit`, and once `last` is known, through it and no further.
#[derive(Debug, Clone, Default)]
struct Target {
    limit: u64,
    /// The anchor slot, once the run is ready.
    last: Option<u64>,
    /// Block slots from the manifest, once the run is ready.
    blocks: Option<Arc<Vec<u64>>>,
    /// The anchor's payload hash, where every EL must end.
    anchor_hash: Option<String>,
    failed: Option<String>,
}

#[derive(Debug, Default, Serialize)]
struct ElReport {
    el: String,
    payloads: u64,
    statuses: BTreeMap<String, u64>,
    head: Option<String>,
    head_status: Option<String>,
    fed_when_ready: Option<u64>,
    seconds: f64,
    error: Option<String>,
}

struct Engine {
    name: String,
    rpc: HttpJsonRpc,
    fed: AtomicU64,
    /// Set when this EL failed, so the others stop too.
    error: std::sync::Mutex<Option<String>>,
}

impl Engine {
    async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let mut last = None;
        for attempt in 0..RETRIES {
            match self
                .rpc
                .rpc_request::<Value>(method, params.clone(), Duration::from_secs(120))
                .await
            {
                Ok(result) => return Ok(result),
                Err(e) => last = Some(e),
            }
            tokio::time::sleep(Duration::from_millis(500 * (attempt + 1))).await;
        }
        bail!(
            "{}: {method} failed after {RETRIES} attempts: {:?}",
            self.name,
            last
        )
    }
}

fn forkchoice(head: &str) -> Value {
    json!([{ "headBlockHash": head, "safeBlockHash": ZERO_HASH, "finalizedBlockHash": ZERO_HASH }, null])
}

async fn feed_el(
    engine: Arc<Engine>,
    client: WorkerClient,
    mut target: watch::Receiver<Target>,
) -> ElReport {
    let started = Instant::now();
    let mut report = ElReport {
        el: engine.name.clone(),
        ..Default::default()
    };
    if let Err(e) = feed_el_inner(&engine, &client, &mut target, &mut report).await {
        report.error = Some(format!("{e:#}"));
        if let Ok(mut error) = engine.error.lock() {
            *error = report.error.clone();
        }
    }
    report.seconds = started.elapsed().as_secs_f64();
    report
}

async fn feed_el_inner(
    engine: &Engine,
    client: &WorkerClient,
    target: &mut watch::Receiver<Target>,
    report: &mut ElReport,
) -> Result<()> {
    let mut next = 1u64;
    let mut head: Option<(String, &'static str)> = None;
    loop {
        let current = target
            .wait_for(|t| {
                t.failed.is_some() || t.limit >= next || t.last.is_some_and(|last| next > last)
            })
            .await
            .map_err(|_| anyhow!("the feed stopped"))?
            .clone();
        if let Some(reason) = current.failed {
            bail!("{reason}");
        }
        if current.last.is_some_and(|last| next > last) {
            break;
        }
        let limit = current
            .last
            .map_or(current.limit, |last| last.min(current.limit));
        if current.last.is_some() && report.fed_when_ready.is_none() {
            report.fed_when_ready = Some(next - 1);
        }
        let slots: Vec<u64> = match &current.blocks {
            Some(blocks) => blocks
                .iter()
                .copied()
                .filter(|slot| (next..=limit).contains(slot))
                .collect(),
            None => (next..=limit).collect(),
        };
        for slot in slots {
            if let Some(reason) = &target.borrow().failed {
                bail!("stopped: {reason}");
            }
            let bytes = loop {
                match client.slot_file("payloads", slot).await? {
                    SlotFile::Found(bytes) => break Some(bytes),
                    // A slot without a block, such as an empty slot of a split run.
                    SlotFile::Missing => break None,
                    SlotFile::NotYet => tokio::time::sleep(POLL).await,
                }
            };
            let Some(bytes) = bytes else {
                engine.fed.store(slot, Ordering::Relaxed);
                continue;
            };
            let request: Value = serde_json::from_slice(&bytes)
                .with_context(|| format!("parsing the payload request for slot {slot}"))?;
            let method = request["method"]
                .as_str()
                .ok_or_else(|| anyhow!("payload {slot} has no method"))?;
            let block_hash = request["params"][0]["blockHash"]
                .as_str()
                .ok_or_else(|| anyhow!("payload {slot} has no blockHash"))?
                .to_string();
            let fcu = if method == "engine_newPayloadV5" {
                "engine_forkchoiceUpdatedV4"
            } else {
                "engine_forkchoiceUpdatedV3"
            };
            let result = engine.call(method, request["params"].clone()).await?;
            let status = result["status"].as_str().unwrap_or("?").to_string();
            *report.statuses.entry(status.clone()).or_default() += 1;
            if status != "VALID" {
                bail!(
                    "{}: {method} for slot {slot} returned {status}",
                    engine.name
                );
            }
            report.payloads += 1;
            if report.payloads.is_multiple_of(FCU_EVERY) {
                engine.call(fcu, forkchoice(&block_hash)).await?;
            }
            head = Some((block_hash, fcu));
            engine.fed.store(slot, Ordering::Relaxed);
        }
        next = next.max(limit + 1);
        engine.fed.store(next - 1, Ordering::Relaxed);
    }
    let (hash, fcu) = head.ok_or_else(|| anyhow!("{}: nothing to feed", engine.name))?;
    let anchor_hash = target.borrow().anchor_hash.clone();
    if anchor_hash
        .as_deref()
        .is_some_and(|anchor| !anchor.eq_ignore_ascii_case(&hash))
    {
        bail!(
            "{}: the last payload fed is {hash}, not the anchor's {}",
            engine.name,
            anchor_hash.unwrap_or_default()
        );
    }
    let result = engine.call(fcu, forkchoice(&hash)).await?;
    let status = result["payloadStatus"]["status"]
        .as_str()
        .unwrap_or("?")
        .to_string();
    report.head = Some(hash.clone());
    report.head_status = Some(status.clone());
    if status != "VALID" {
        bail!(
            "{}: forkchoice update to the anchor payload {hash} returned {status}",
            engine.name
        );
    }
    Ok(())
}

pub async fn feed_engine(args: FeedEngineArgs) -> Result<()> {
    let client = WorkerClient::new(&args.worker)?;
    let secret = std::fs::read_to_string(&args.jwt_secret)
        .with_context(|| format!("reading {}", args.jwt_secret.display()))?;
    let key = JwtKey::from_slice(
        &hex::decode(strip_prefix(secret.trim())).context("decoding the JWT secret")?,
    )
    .map_err(|e| anyhow!("JWT secret: {e}"))?;
    let mut engines = vec![];
    for spec in &args.els {
        let (name, url) = spec
            .split_once('=')
            .ok_or_else(|| anyhow!("expected NAME=URL, got {spec}"))?;
        let url = SensitiveUrl::parse(url).map_err(|e| anyhow!("{name}: {e:?}"))?;
        let auth = Auth::new(key.clone(), None, None).map_err(|e| anyhow!("{e:?}"))?;
        engines.push(Arc::new(Engine {
            name: name.to_string(),
            rpc: HttpJsonRpc::new_with_auth(url, auth, None).map_err(|e| anyhow!("{e:?}"))?,
            fed: AtomicU64::new(0),
            error: std::sync::Mutex::new(None),
        }));
    }

    let started = Instant::now();
    let (tx, rx) = watch::channel(Target::default());
    let tasks: Vec<_> = engines
        .iter()
        .map(|engine| tokio::spawn(feed_el(engine.clone(), client.clone(), rx.clone())))
        .collect();

    let mut pruned = 0;
    let mut ready_at = None;
    let mut failure = loop {
        if tasks.iter().all(|task| task.is_finished()) {
            break None;
        }
        if let Some(error) = engines
            .iter()
            .find_map(|e| e.error.lock().ok().and_then(|error| error.clone()))
        {
            break Some(error);
        }
        let status = match client.status().await {
            Ok(status) => status,
            Err(e) => break Some(format!("{e:#}")),
        };
        match status.state {
            State::Failed => {
                break Some(format!(
                    "the worker's run failed: {}",
                    status.error.unwrap_or_default()
                ));
            }
            State::Generating => {
                if let Some(progress) = &status.progress {
                    tx.send_if_modified(|t| {
                        let advance = progress.finalized_slot > t.limit;
                        t.limit = t.limit.max(progress.finalized_slot);
                        advance
                    });
                }
            }
            State::Ready if ready_at.is_none() => {
                let Some(anchor) = status.anchor else {
                    break Some(
                        "the run has no anchor (no finalized checkpoint after genesis)".into(),
                    );
                };
                let manifest = match client.manifest().await {
                    Ok(manifest) => manifest,
                    Err(e) => break Some(format!("{e:#}")),
                };
                let blocks = manifest.blocks.iter().map(|b| b.slot).collect();
                ready_at = Some(Instant::now());
                info!(
                    anchor_slot = anchor.slot,
                    "Run ready; feeding up to the anchor"
                );
                tx.send_modify(|t| {
                    t.limit = anchor.slot;
                    t.last = Some(anchor.slot);
                    t.blocks = Some(Arc::new(blocks));
                    t.anchor_hash = Some(format!("{:?}", anchor.el_block_hash));
                });
            }
            State::Ready => {}
        }
        if args.prune {
            let limit = tx.borrow().limit;
            let keep_from = engines
                .iter()
                .map(|e| e.fed.load(Ordering::Relaxed))
                .chain([limit])
                .min()
                .unwrap_or(0);
            if keep_from > pruned {
                // A worker that refuses (prune disabled, or past its limit) refuses every time; anything else
                // is retried on the next poll, as it only costs disk.
                match client.prune(keep_from).await {
                    Ok(()) => pruned = keep_from,
                    Err(e) if e.is::<Refused>() => {
                        break Some(format!("--prune: {e:#}"));
                    }
                    Err(e) => warn!("prune before slot {keep_from} failed: {e:#}"),
                }
            }
        }
        tokio::time::sleep(POLL).await;
    };
    if let Some(reason) = &failure {
        tx.send_modify(|t| t.failed = Some(reason.clone()));
    }

    let mut reports = vec![];
    for task in tasks {
        reports.push(task.await?);
    }
    let anchor_slot = rx.borrow().last;
    if failure.is_none()
        && args.prune
        && let Some(anchor_slot) = anchor_slot
        && reports.iter().all(|r| r.error.is_none())
    {
        // The beacon nodes start from the anchor, so nothing before it is read again.
        match client.prune(anchor_slot).await {
            Ok(()) => {}
            Err(e) if e.is::<Refused>() => {
                failure = Some(format!(
                    "--prune before the anchor slot {anchor_slot}: {e:#}"
                ));
            }
            Err(e) => warn!("prune before the anchor slot {anchor_slot} failed: {e:#}"),
        }
    }
    let report = json!({
        "seconds": started.elapsed().as_secs_f64(),
        "after_ready_s": ready_at.map(|at| at.elapsed().as_secs_f64()),
        "anchor_slot": anchor_slot,
        "els": reports,
    });
    if let Some(path) = &args.report {
        crate::run_files::write_atomic(path, &serde_json::to_vec_pretty(&report)?)?;
    }
    for r in &reports {
        info!(el = %r.el, report = %serde_json::to_string(r)?, "EL");
    }
    println!("{report}");
    if let Some(reason) = failure {
        bail!("{reason}");
    }
    if let Some(r) = reports.iter().find(|r| r.error.is_some()) {
        bail!("{}", r.error.clone().unwrap_or_default());
    }
    Ok(())
}
