//! `timeskip replay-beacon`: publishes a worker's blocks and Gloas envelopes into beacon nodes over their
//! beacon API, in a burst (until every node's head is the target block) or at slot times, optionally
//! choosing the validator handover slot. Replaces ethereum-package's `insert.py` and `drip.py`.
//!
//! A block counts as imported once the node's head slot reaches it or the node serves its root. In a
//! burst, a 503 means the node is syncing from a peer that is already ahead, so it gets no more posts,
//! and no node runs more than `WINDOW` blocks ahead of the slowest one still being published to, so none
//! sees a peer far enough ahead to fall back to range sync. A Gloas envelope is posted right after its
//! block with empty blobs, and counts as imported once the node serves it back, or, for `--el-confirm`
//! nodes, once their EL head reaches the payload (which also keeps their forkchoice updates in order).
//! After checkpoint sync (`--from anchor`), the anchor's envelope goes first: the node has the anchor
//! state but not its payload, which the next block may build on.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::{Args, ValueEnum};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tracing::info;

use crate::client::{Status, WorkerClient};
use crate::run_files::{Block, Manifest};

const CONFIRM_TIMEOUT: Duration = Duration::from_secs(15);
const RESENDS: usize = 2;
const POLL: Duration = Duration::from_millis(20);
/// Blocks a node may run ahead of the slowest node still being published to, in a burst.
pub const WINDOW: usize = 16;
/// Slot-time delivery: how long a node may be unreachable or syncing before it is given up.
const NODE_DOWN_TIMEOUT: Duration = Duration::from_secs(180);
const POST_RETRY: Duration = Duration::from_millis(500);
/// Forks whose blocks carry no blobs in the publish request.
const BARE_BLOCK_FORKS: [&str; 2] = ["gloas", "heze"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum From {
    /// The nodes start from genesis: publish every block.
    Genesis,
    /// The nodes checkpoint-synced from the run's anchor: publish its envelope, then the blocks after it.
    Anchor,
}

#[derive(Args, Debug)]
pub struct ReplayBeaconArgs {
    /// The worker's API, such as `http://ff-worker:5000`.
    #[arg(long, value_name = "URL")]
    pub worker: String,

    #[arg(long, value_enum, default_value_t = From::Genesis)]
    pub from: From,

    /// Last slot to publish: a slot, `wall` (the wall-clock slot when the command starts) or `tip`.
    #[arg(long, default_value = "tip")]
    pub until: String,

    /// Publish each block at its slot's start, from the first block after every node's head, instead of
    /// in a burst.
    #[arg(long)]
    pub slot_time: bool,

    /// Burst: give up on nodes not at the target head after this many seconds.
    #[arg(long, default_value_t = 300)]
    pub timeout: u64,

    /// Burst: fail when the published head ends this many slots or more behind the wall clock.
    #[arg(long, default_value_t = 32)]
    pub max_gap_slots: u64,

    /// Burst: skip the wall-clock gap check, for a branch that ends before the wall clock.
    #[arg(long)]
    pub no_gap_check: bool,

    /// Comma-separated nodes whose envelopes are confirmed by their EL head.
    #[arg(long, default_value = "")]
    pub el_confirm: String,

    /// Slot time: once every node holds the current block, hand over this many slots after the wall clock.
    #[arg(long, value_name = "SLOTS", requires = "slot_time")]
    pub handover_lead_slots: Option<u64>,

    /// Slot time: hand over at this slot instead, provided the wall clock is at least the lead before it.
    #[arg(long, value_name = "SLOT", requires = "handover_lead_slots")]
    pub handover_slot: Option<u64>,

    /// Slot time: how long every node may take to reach the published head before a handover is chosen.
    #[arg(long, value_name = "SECONDS", default_value_t = 240)]
    pub caught_up_timeout: u64,

    /// Validator clients start this many seconds before the handover slot.
    #[arg(long, default_value_t = 6)]
    pub vc_lead_seconds: u64,

    /// Slot time: write the handover here as JSON, replaced atomically: `{"status": "selected", "handover_slot",
    /// "vc_start_at", ...}` once the slot is chosen, then `"delivered"` or `"failed"` once publishing ends.
    #[arg(long, value_name = "FILE", requires = "handover_lead_slots")]
    pub out: Option<PathBuf>,

    /// Write the per-node report here as JSON.
    #[arg(long, value_name = "FILE")]
    pub report: Option<PathBuf>,

    /// Beacon nodes, as `name=http://beacon:5052` or `name=http://beacon:5052@http://el:8545`.
    #[arg(required = true, value_name = "NAME=URL[@EL_RPC]")]
    pub nodes: Vec<String>,
}

/// One publish step: a block and its envelope, or only the envelope of a block the node already has.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub block: Block,
    pub envelope_only: bool,
}

/// What a burst publishes, in order: the anchor's envelope after checkpoint sync, then every block after
/// the starting point through `until`. Fails unless each block builds on the one before it, so a node
/// never gets a block whose parent it lacks.
pub fn plan_burst(manifest: &Manifest, from: From, until: u64) -> Result<Vec<Item>> {
    let mut items = vec![];
    let mut parent = None;
    let mut after = 0;
    if from == From::Anchor {
        let anchor = manifest
            .anchor
            .as_ref()
            .ok_or_else(|| anyhow!("--from anchor: the run has no anchor"))?;
        let block = manifest
            .blocks
            .iter()
            .find(|b| b.slot == anchor.slot && b.root == anchor.block_root)
            .ok_or_else(|| anyhow!("the anchor block is not in the manifest"))?;
        if block.has_envelope() {
            items.push(Item {
                block: block.clone(),
                envelope_only: true,
            });
        }
        parent = Some(block.root);
        after = anchor.slot;
    }
    for block in manifest
        .blocks
        .iter()
        .filter(|b| b.slot > after && b.slot <= until)
    {
        if let Some(parent) = parent {
            ensure!(
                block.parent_root == parent,
                "block at slot {} does not build on the block before it in the manifest",
                block.slot
            );
        }
        parent = Some(block.root);
        items.push(Item {
            block: block.clone(),
            envelope_only: false,
        });
    }
    Ok(items)
}

/// Burst pacing: per node, the index of its last confirmed item; nodes that stopped are removed.
#[derive(Debug, Default)]
pub struct Window {
    done: HashMap<String, i64>,
}

impl Window {
    pub fn new<'a>(nodes: impl IntoIterator<Item = &'a str>) -> Self {
        Self {
            done: nodes.into_iter().map(|n| (n.to_string(), -1)).collect(),
        }
    }

    /// Whether item `index` may be published: it is at most `WINDOW` ahead of the slowest active node.
    pub fn may_publish(&self, index: usize) -> bool {
        let slowest = self.done.values().copied().min().unwrap_or(index as i64);
        index as i64 - slowest <= WINDOW as i64
    }

    pub fn confirmed(&mut self, node: &str, index: usize) {
        self.done.insert(node.to_string(), index as i64);
    }

    pub fn leave(&mut self, node: &str) {
        self.done.remove(node);
    }
}

/// The handover slot: `lead` slots after the wall clock, or the fixed slot when the wall clock is at least
/// `lead` before it. It must lie within the generated history, since blocks are published through it.
pub fn choose_handover_slot(
    wall: u64,
    lead: u64,
    fixed: Option<u64>,
    last_slot: u64,
) -> Result<u64> {
    let earliest = wall + lead;
    let slot = match fixed {
        Some(fixed) if earliest > fixed => bail!(
            "launch overran: wall slot {wall} is less than {lead} slots before the handover slot {fixed}"
        ),
        Some(fixed) => fixed,
        None => earliest,
    };
    ensure!(
        slot <= last_slot,
        "handover slot {slot} is past the generated history (last slot {last_slot})"
    );
    Ok(slot)
}

/// What a post is confirmed as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Confirm {
    Block,
    Envelope,
    /// The checkpoint anchor's envelope, posted after checkpoint sync.
    AnchorEnvelope,
}

struct Node {
    name: String,
    url: String,
    el: Option<String>,
    el_confirm: bool,
    stats: Mutex<NodeStats>,
}

#[derive(Debug, Default, Serialize)]
struct NodeStats {
    posts: u64,
    codes: BTreeMap<i32, u64>,
    envelope_codes: BTreeMap<i32, u64>,
    envelopes: u64,
    envelope_s: f64,
    stopped_at_503: Option<u64>,
    unconfirmed: Vec<u64>,
    unconfirmed_envelopes: Vec<u64>,
    anchor_envelope_rejected: bool,
    publish_done_s: Option<f64>,
    at_head_s: Option<f64>,
    /// Slot time: seconds after its slot start each block was confirmed.
    confirmed_after_slot_start_s: BTreeMap<u64, f64>,
    error: Option<String>,
}

impl NodeStats {
    fn failed(&self) -> bool {
        self.error.is_some()
            || !self.unconfirmed.is_empty()
            || !self.unconfirmed_envelopes.is_empty()
    }
}

#[derive(Clone)]
struct Beacon {
    http: reqwest::Client,
}

fn with_empty_blobs(object: &[u8]) -> Vec<u8> {
    // The object plus empty kzg_proofs and blobs: three offsets, then the object.
    let end = (12 + object.len()) as u32;
    let mut body = Vec::with_capacity(object.len() + 12);
    body.extend_from_slice(&12u32.to_le_bytes());
    body.extend_from_slice(&end.to_le_bytes());
    body.extend_from_slice(&end.to_le_bytes());
    body.extend_from_slice(object);
    body
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or_default()
}

impl Beacon {
    async fn request(
        &self,
        method: reqwest::Method,
        url: &str,
        body: Option<Vec<u8>>,
        headers: &[(&str, &str)],
        timeout: Duration,
    ) -> (i32, Vec<u8>) {
        let mut request = self.http.request(method, url).timeout(timeout);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        if let Some(body) = body {
            request = request.body(body);
        }
        match request.send().await {
            Ok(response) => {
                let code = response.status().as_u16() as i32;
                (
                    code,
                    response
                        .bytes()
                        .await
                        .map(|b| b.to_vec())
                        .unwrap_or_default(),
                )
            }
            Err(_) => (-1, vec![]),
        }
    }

    async fn get_json(&self, url: &str) -> Option<Value> {
        let (code, body) = self
            .request(
                reqwest::Method::GET,
                url,
                None,
                &[("Accept", "application/json")],
                Duration::from_secs(10),
            )
            .await;
        (code == 200)
            .then(|| serde_json::from_slice(&body).ok())
            .flatten()
    }

    async fn head(&self, node: &Node) -> Option<(u64, String)> {
        let doc = self
            .get_json(&format!("{}/eth/v1/beacon/headers/head", node.url))
            .await?;
        let data = &doc["data"];
        let slot = data["header"]["message"]["slot"].as_str()?.parse().ok()?;
        Some((slot, data["root"].as_str()?.to_string()))
    }

    /// The root of the node's canonical block at `slot`.
    async fn canonical_root(&self, node: &Node, slot: u64) -> Option<String> {
        let doc = self
            .get_json(&format!("{}/eth/v1/beacon/blocks/{slot}/root", node.url))
            .await?;
        Some(doc["data"]["root"].as_str()?.to_string())
    }

    async fn finality(&self, node: &Node) -> Option<Value> {
        let doc = self
            .get_json(&format!(
                "{}/eth/v1/beacon/states/head/finality_checkpoints",
                node.url
            ))
            .await?;
        Some(json!({
            "justified": doc["data"]["current_justified"]["epoch"],
            "finalized": doc["data"]["finalized"]["epoch"],
        }))
    }

    async fn el_head(&self, node: &Node, tag: &str) -> Option<(u64, String)> {
        let url = node.el.as_ref()?;
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "eth_getBlockByNumber", "params": [tag, false]});
        let (code, raw) = self
            .request(
                reqwest::Method::POST,
                url,
                Some(serde_json::to_vec(&body).ok()?),
                &[("Content-Type", "application/json")],
                Duration::from_secs(10),
            )
            .await;
        if code != 200 {
            return None;
        }
        let doc: Value = serde_json::from_slice(&raw).ok()?;
        let result = &doc["result"];
        let number =
            u64::from_str_radix(result["number"].as_str()?.trim_start_matches("0x"), 16).ok()?;
        Some((number, result["hash"].as_str()?.to_string()))
    }

    /// The node may import a block without making it head: right after checkpoint sync, the anchor's
    /// children carry an older justified checkpoint than the anchor and stay out of the viable heads.
    async fn block_imported(&self, node: &Node, block: &Block) -> bool {
        if self
            .head(node)
            .await
            .is_some_and(|(slot, _)| slot >= block.slot)
        {
            return true;
        }
        let url = format!("{}/eth/v1/beacon/blocks/{:?}/root", node.url, block.root);
        self.request(
            reqwest::Method::GET,
            &url,
            None,
            &[("Accept", "application/json")],
            Duration::from_secs(10),
        )
        .await
        .0 == 200
    }

    async fn envelope_imported(&self, node: &Node, block: &Block, anchor: bool) -> bool {
        // The ELs already hold the anchor's payload from feed-engine, so only the node itself can confirm it.
        if node.el_confirm && !anchor {
            // The head may already be past this payload when later blocks arrive by gossip.
            let Some((number, hash)) = self.el_head(node, "latest").await else {
                return false;
            };
            let expected = format!("{:?}", block.el_block_hash);
            return match number.cmp(&block.el_block_number) {
                std::cmp::Ordering::Less => false,
                std::cmp::Ordering::Equal => hash.eq_ignore_ascii_case(&expected),
                std::cmp::Ordering::Greater => self
                    .el_head(node, &format!("0x{:x}", block.el_block_number))
                    .await
                    .is_some_and(|(_, hash)| hash.eq_ignore_ascii_case(&expected)),
            };
        }
        let url = format!(
            "{}/eth/v1/beacon/execution_payload_envelopes/{:?}",
            node.url, block.root
        );
        self.request(
            reqwest::Method::GET,
            &url,
            None,
            &[("Accept", "application/json")],
            Duration::from_secs(10),
        )
        .await
        .0 == 200
    }

    async fn confirmed(&self, node: &Node, block: &Block, what: Confirm) -> bool {
        match what {
            Confirm::Block => self.block_imported(node, block).await,
            Confirm::Envelope => self.envelope_imported(node, block, false).await,
            Confirm::AnchorEnvelope => self.envelope_imported(node, block, true).await,
        }
    }

    async fn wait_confirmed(
        &self,
        node: &Node,
        block: &Block,
        what: Confirm,
        timeout: Duration,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.confirmed(node, block, what).await {
                return true;
            }
            tokio::time::sleep(POLL).await;
        }
        false
    }

    async fn post(&self, node: &Node, envelope: bool, body: Vec<u8>, version: &str) -> i32 {
        let (url, headers): (String, Vec<(&str, &str)>) = if envelope {
            (
                format!(
                    "{}/eth/v1/beacon/execution_payload_envelopes?broadcast_validation=consensus",
                    node.url
                ),
                vec![
                    ("Content-Type", "application/octet-stream"),
                    ("Eth-Consensus-Version", version),
                    ("Eth-Blob-Data-Included", "true"),
                ],
            )
        } else {
            (
                format!("{}/eth/v2/beacon/blocks", node.url),
                vec![
                    ("Content-Type", "application/octet-stream"),
                    ("Eth-Consensus-Version", version),
                ],
            )
        };
        let (code, _) = self
            .request(
                reqwest::Method::POST,
                &url,
                Some(body),
                &headers,
                Duration::from_secs(30),
            )
            .await;
        if let Ok(mut stats) = node.stats.lock() {
            stats.posts += 1;
            let codes = if envelope {
                &mut stats.envelope_codes
            } else {
                &mut stats.codes
            };
            *codes.entry(code).or_default() += 1;
        }
        code
    }
}

async fn request_body(client: &WorkerClient, block: &Block, envelope: bool) -> Result<Vec<u8>> {
    if envelope {
        Ok(with_empty_blobs(
            &client.require("envelopes", block.slot).await?,
        ))
    } else {
        let bytes = client.require("blocks", block.slot).await?;
        Ok(if BARE_BLOCK_FORKS.contains(&block.version.as_str()) {
            bytes
        } else {
            with_empty_blobs(&bytes)
        })
    }
}

fn parse_nodes(specs: &[String], el_confirm: &str) -> Result<Vec<Arc<Node>>> {
    let confirm: HashSet<&str> = el_confirm.split(',').filter(|s| !s.is_empty()).collect();
    let nodes: Vec<Arc<Node>> = specs
        .iter()
        .map(|spec| {
            let (name, rest) = spec
                .split_once('=')
                .ok_or_else(|| anyhow!("expected NAME=URL[@EL_RPC], got {spec}"))?;
            let (url, el) = match rest.split_once('@') {
                Some((url, el)) => (url, Some(el.to_string())),
                None => (rest, None),
            };
            Ok(Arc::new(Node {
                name: name.to_string(),
                url: url.trim_end_matches('/').to_string(),
                el,
                el_confirm: confirm.contains(name),
                stats: Mutex::new(NodeStats::default()),
            }))
        })
        .collect::<Result<_>>()?;
    for name in confirm {
        match nodes.iter().find(|node| node.name == name) {
            None => bail!("--el-confirm names {name}, which is not one of the nodes"),
            Some(node) if node.el.is_none() => {
                bail!("--el-confirm needs {name}'s EL RPC, as {name}=URL@EL_RPC")
            }
            Some(_) => {}
        }
    }
    Ok(nodes)
}

/// Writes `value` to `path` as one line through a temporary file, so readers never see a partial document.
fn write_json_atomic(path: &std::path::Path, value: &Value) -> Result<()> {
    crate::run_files::write_atomic(path, &serde_json::to_vec(value)?)
}

pub async fn replay_beacon(args: ReplayBeaconArgs) -> Result<()> {
    // Whoever waits on --out must learn of a failure before publishing starts too.
    let out = args.out.clone();
    let result = replay(args).await;
    if let (Err(e), Some(out)) = (&result, &out)
        && !matches!(
            std::fs::read(out)
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok()),
            Some(doc) if doc["status"] == "failed"
        )
    {
        write_json_atomic(
            out,
            &json!({ "status": "failed", "error": format!("{e:#}") }),
        )?;
    }
    result
}

async fn replay(args: ReplayBeaconArgs) -> Result<()> {
    let client = WorkerClient::new(&args.worker)?;
    let status = client.wait_ready().await?;
    let manifest = client.manifest().await?;
    let last_slot = manifest
        .blocks
        .last()
        .map(|b| b.slot)
        .ok_or_else(|| anyhow!("the run has no blocks"))?;
    // Nothing past the generated history exists to publish or hand over at, including when generation
    // stopped early (a max slot before the wall clock).
    let until = match args.until.as_str() {
        "tip" => last_slot,
        "wall" => status.wall_slot(),
        slot => slot
            .parse()
            .with_context(|| format!("--until must be a slot, wall or tip, got {slot}"))?,
    }
    .min(last_slot);
    let nodes = parse_nodes(&args.nodes, &args.el_confirm)?;
    let beacon = Beacon {
        http: reqwest::Client::builder().build()?,
    };
    if args.slot_time {
        slot_time(args, client, beacon, status, manifest, nodes, until).await
    } else {
        burst(args, client, beacon, status, manifest, nodes, until).await
    }
}

/// Posts `item` (block, then envelope) to `node` until confirmed, with `RESENDS` resends.
/// Returns false when the node should get no more posts.
async fn burst_item(
    beacon: &Beacon,
    client: &WorkerClient,
    node: &Node,
    item: &Item,
) -> Result<bool> {
    let block = &item.block;
    let resend = |what: Confirm, resends: usize, timeout: Duration| async move {
        let envelope = what != Confirm::Block;
        let body = request_body(client, block, envelope).await?;
        for _ in 0..=resends {
            let code = beacon
                .post(node, envelope, body.clone(), &block.version)
                .await;
            if code == 503 {
                if let Ok(mut stats) = node.stats.lock() {
                    stats.stopped_at_503 = Some(block.slot);
                }
                return Ok::<_, anyhow::Error>(Some(false));
            }
            if beacon.wait_confirmed(node, block, what, timeout).await {
                return Ok(Some(true));
            }
        }
        Ok(None)
    };
    if !item.envelope_only {
        match resend(Confirm::Block, RESENDS, CONFIRM_TIMEOUT).await? {
            Some(true) => {}
            Some(false) => return Ok(false),
            None => {
                if let Ok(mut stats) = node.stats.lock() {
                    stats.unconfirmed.push(block.slot);
                }
                return Ok(false);
            }
        }
    }
    if !block.has_envelope() {
        return Ok(true);
    }
    if item.envelope_only {
        // A node that checkpoint-synced from the state alone has no anchor block to attach it to.
        if resend(Confirm::AnchorEnvelope, 0, Duration::from_secs(3)).await? != Some(true)
            && let Ok(mut stats) = node.stats.lock()
        {
            stats.anchor_envelope_rejected = true;
        }
        return Ok(true);
    }
    let started = Instant::now();
    let result = resend(Confirm::Envelope, RESENDS, CONFIRM_TIMEOUT).await?;
    if let Ok(mut stats) = node.stats.lock() {
        stats.envelopes += 1;
        stats.envelope_s += started.elapsed().as_secs_f64();
        if result.is_none() {
            stats.unconfirmed_envelopes.push(block.slot);
        }
    }
    Ok(result == Some(true))
}

async fn burst(
    args: ReplayBeaconArgs,
    client: WorkerClient,
    beacon: Beacon,
    status: Status,
    manifest: Manifest,
    nodes: Vec<Arc<Node>>,
    until: u64,
) -> Result<()> {
    let items = Arc::new(plan_burst(&manifest, args.from, until)?);
    let target = items
        .last()
        .map(|item| item.block.clone())
        .ok_or_else(|| anyhow!("nothing to publish through slot {until}"))?;
    let window = Arc::new((
        Mutex::new(Window::new(nodes.iter().map(|n| n.name.as_str()))),
        Notify::new(),
    ));
    let started = Instant::now();
    let started_at = now_secs();
    info!(
        items = items.len(),
        head_slot = target.slot,
        nodes = nodes.len(),
        "Publishing"
    );

    let mut tasks = vec![];
    for node in &nodes {
        let (node, items, window, beacon, client) = (
            node.clone(),
            items.clone(),
            window.clone(),
            beacon.clone(),
            client.clone(),
        );
        tasks.push(tokio::spawn(async move {
            let (lock, notify) = &*window;
            for (index, item) in items.iter().enumerate() {
                loop {
                    let notified = notify.notified();
                    if lock.lock().map(|w| w.may_publish(index)).unwrap_or(true) {
                        break;
                    }
                    notified.await;
                }
                match burst_item(&beacon, &client, &node, item).await {
                    Ok(true) => {
                        if let Ok(mut w) = lock.lock() {
                            w.confirmed(&node.name, index);
                        }
                        notify.notify_waiters();
                    }
                    Ok(false) => break,
                    Err(e) => {
                        if let Ok(mut stats) = node.stats.lock() {
                            stats.error = Some(format!("{e:#}"));
                        }
                        break;
                    }
                }
            }
            if let Ok(mut w) = lock.lock() {
                w.leave(&node.name);
            }
            notify.notify_waiters();
            if let Ok(mut stats) = node.stats.lock() {
                stats.publish_done_s = Some(started.elapsed().as_secs_f64());
            }
        }));
    }

    let target_root = format!("{:?}", target.root);
    let deadline = started + Duration::from_secs(args.timeout);
    while Instant::now() < deadline {
        let mut all = true;
        for node in &nodes {
            let (done, at_head) = {
                let stats = node.stats.lock().map_err(|_| anyhow!("stats lock"))?;
                (stats.publish_done_s.is_some(), stats.at_head_s.is_some())
            };
            if at_head {
                continue;
            }
            if done
                && beacon
                    .head(node)
                    .await
                    .is_some_and(|(_, root)| root.eq_ignore_ascii_case(&target_root))
            {
                if let Ok(mut stats) = node.stats.lock() {
                    stats.at_head_s = Some(started.elapsed().as_secs_f64());
                }
            } else {
                all = false;
            }
        }
        // A worker or node error ends the wait; the report below still records every node.
        let errored = nodes
            .iter()
            .any(|n| n.stats.lock().map(|s| s.error.is_some()).unwrap_or(true));
        if all || errored {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    for task in tasks {
        task.abort();
    }

    let mut node_reports = serde_json::Map::new();
    for node in &nodes {
        let head = beacon.head(node).await;
        let el = beacon.el_head(node, "latest").await;
        let stats = serde_json::to_value(&*node.stats.lock().map_err(|_| anyhow!("stats lock"))?)?;
        let mut report = stats;
        report["head_slot"] = json!(head.as_ref().map(|h| h.0));
        report["head_root"] = json!(head.as_ref().map(|h| h.1.clone()));
        report["finality"] = json!(beacon.finality(node).await);
        report["el_head"] = json!(el.as_ref().map(|e| json!({"number": e.0, "hash": e.1})));
        report["el_at_head"] = json!(el.map(|e| {
            e.1.eq_ignore_ascii_case(&format!("{:?}", target.el_block_hash))
        }));
        report["envelope_confirm"] = json!(if node.el_confirm {
            "el_head"
        } else {
            "get_envelope"
        });
        info!(node = %node.name, report = %report, "Node");
        node_reports.insert(node.name.clone(), report);
    }
    let finished = now_secs();
    let gap_slots = status.wall_slot() as i64 - target.slot as i64;
    let report = json!({
        "started": started_at,
        "finished": finished,
        "blocks": items.len(),
        "head_slot": target.slot,
        "head_root": target.root,
        "el_head": target.el_block_hash,
        "gap_slots": gap_slots,
        "nodes": node_reports,
    });
    if let Some(path) = &args.report {
        write_json_atomic(path, &report)?;
    }
    let errors: Vec<String> = nodes
        .iter()
        .filter_map(|n| {
            let error = n.stats.lock().ok()?.error.clone()?;
            Some(format!("{}: {error}", n.name))
        })
        .collect();
    if !errors.is_empty() {
        bail!("publishing failed: {}", errors.join("; "));
    }
    if gap_slots >= args.max_gap_slots as i64 && !args.no_gap_check {
        bail!(
            "handover gap is {gap_slots} slots, at or over {}; validators would start too far behind the head",
            args.max_gap_slots
        );
    }
    let missing: Vec<&str> = nodes
        .iter()
        .filter(|n| {
            n.stats
                .lock()
                .map(|s| s.at_head_s.is_none())
                .unwrap_or(true)
        })
        .map(|n| n.name.as_str())
        .collect();
    if !missing.is_empty() {
        bail!(
            "{missing:?} did not reach head {target_root} within {}s",
            args.timeout
        );
    }
    println!(
        "{}",
        json!({
            "nodes": nodes.len(),
            "head_slot": target.slot,
            "head_root": target_root,
            "seconds": started.elapsed().as_secs_f64(),
            "gap_slots": gap_slots,
        })
    );
    Ok(())
}

/// Posts until the node confirms; connection errors and 503s mean it is restarting or catching up.
async fn post_until_confirmed(
    beacon: &Beacon,
    client: &WorkerClient,
    node: &Node,
    block: &Block,
    envelope: bool,
) -> Result<bool> {
    let body = request_body(client, block, envelope).await?;
    let what = if envelope {
        Confirm::Envelope
    } else {
        Confirm::Block
    };
    let deadline = Instant::now() + NODE_DOWN_TIMEOUT;
    while Instant::now() < deadline {
        if beacon.confirmed(node, block, what).await {
            return Ok(true);
        }
        let code = beacon
            .post(node, envelope, body.clone(), &block.version)
            .await;
        let wait = if code == -1 || code == 503 {
            POST_RETRY
        } else {
            CONFIRM_TIMEOUT
        };
        if beacon.wait_confirmed(node, block, what, wait).await {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Every node's head is at or past the latest generated block at or before the wall slot, on this run's chain:
/// its canonical block at that slot is the generated one.
async fn caught_up(beacon: &Beacon, nodes: &[Arc<Node>], blocks: &[Block], wall: u64) -> bool {
    let Some(expected) = blocks.iter().rev().find(|b| b.slot <= wall) else {
        return true;
    };
    let expected_root = format!("{:?}", expected.root);
    for node in nodes {
        let on_chain = match beacon.head(node).await {
            Some((slot, root)) if slot == expected.slot => {
                root.eq_ignore_ascii_case(&expected_root)
            }
            Some((slot, _)) if slot > expected.slot => beacon
                .canonical_root(node, expected.slot)
                .await
                .is_some_and(|root| root.eq_ignore_ascii_case(&expected_root)),
            _ => false,
        };
        if !on_chain {
            return false;
        }
    }
    true
}

/// Waits until every node answers its head, and returns the lowest.
async fn lowest_head(beacon: &Beacon, nodes: &[Arc<Node>]) -> Result<u64> {
    let deadline = Instant::now() + NODE_DOWN_TIMEOUT;
    loop {
        let mut heads = vec![];
        for node in nodes {
            heads.push(beacon.head(node).await.map(|(slot, _)| slot));
        }
        if let Some(lowest) = heads
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .and_then(|h| h.into_iter().min())
        {
            return Ok(lowest);
        }
        ensure!(Instant::now() < deadline, "not every node answers its head");
        tokio::time::sleep(POST_RETRY).await;
    }
}

async fn slot_time(
    args: ReplayBeaconArgs,
    client: WorkerClient,
    beacon: Beacon,
    status: Status,
    manifest: Manifest,
    nodes: Vec<Arc<Node>>,
    until: u64,
) -> Result<()> {
    // A handover the worker already recorded (a restart of this command) is kept, never chosen again.
    let recorded = status.cutoff_slot;
    let history_head = lowest_head(&beacon, &nodes).await?;
    let last = recorded.unwrap_or(until);
    // From the block at the lowest head on: a restart between a block and its envelope left that envelope
    // unpublished, and posting checks first, so blocks and envelopes a node holds cost one query each.
    let blocks: Arc<Vec<Block>> = Arc::new(
        manifest
            .blocks
            .iter()
            .filter(|b| b.slot >= history_head && b.slot <= last)
            .cloned()
            .collect(),
    );
    // After checkpoint sync the anchor block may be missing, so only its envelope is offered, once.
    let anchor_slot = match args.from {
        From::Anchor => Some(
            manifest
                .anchor
                .as_ref()
                .map(|anchor| anchor.slot)
                .ok_or_else(|| anyhow!("--from anchor: the run has no anchor"))?,
        ),
        From::Genesis => None,
    };
    let stop_at = Arc::new(AtomicU64::new(last));
    info!(
        history_head,
        blocks = blocks.len(),
        last,
        recorded_cutoff = ?recorded,
        "Publishing at slot times"
    );

    let mut tasks = vec![];
    for node in &nodes {
        let (node, blocks, stop_at, beacon, client, status, anchor_slot) = (
            node.clone(),
            blocks.clone(),
            stop_at.clone(),
            beacon.clone(),
            client.clone(),
            status.clone(),
            anchor_slot,
        );
        tasks.push(tokio::spawn(async move {
            let result = async {
                for block in blocks.iter() {
                    let start_ms = status.slot_start_ms(block.slot);
                    let wait_ms = start_ms.saturating_sub((now_secs() * 1000.0) as u64);
                    if wait_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                    }
                    if block.slot > stop_at.load(Ordering::Acquire) {
                        break;
                    }
                    if anchor_slot == Some(block.slot) {
                        if block.has_envelope()
                            && !beacon
                                .confirmed(&node, block, Confirm::AnchorEnvelope)
                                .await
                        {
                            let body = request_body(&client, block, true).await?;
                            beacon.post(&node, true, body, &block.version).await;
                            if !beacon
                                .wait_confirmed(
                                    &node,
                                    block,
                                    Confirm::AnchorEnvelope,
                                    Duration::from_secs(3),
                                )
                                .await
                                && let Ok(mut stats) = node.stats.lock()
                            {
                                stats.anchor_envelope_rejected = true;
                            }
                        }
                        continue;
                    }
                    if !post_until_confirmed(&beacon, &client, &node, block, false).await? {
                        if let Ok(mut stats) = node.stats.lock() {
                            stats.unconfirmed.push(block.slot);
                        }
                        break;
                    }
                    if block.has_envelope()
                        && !post_until_confirmed(&beacon, &client, &node, block, true).await?
                    {
                        if let Ok(mut stats) = node.stats.lock() {
                            stats.unconfirmed_envelopes.push(block.slot);
                        }
                        break;
                    }
                    if let Ok(mut stats) = node.stats.lock() {
                        stats
                            .confirmed_after_slot_start_s
                            .insert(block.slot, now_secs() - start_ms as f64 / 1000.0);
                    }
                }
                Ok::<_, anyhow::Error>(())
            }
            .await;
            if let Err(e) = result
                && let Ok(mut stats) = node.stats.lock()
            {
                stats.error = Some(format!("{e:#}"));
            }
        }));
    }

    let mut handover = None;
    if let Some(lead) = args.handover_lead_slots {
        let chosen = match recorded {
            Some(slot) => Ok((None, slot)),
            None => {
                let deadline = Instant::now() + Duration::from_secs(args.caught_up_timeout);
                let mut caught = false;
                while Instant::now() < deadline {
                    if caught_up(&beacon, &nodes, &manifest.blocks, status.wall_slot()).await {
                        caught = true;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                if caught {
                    let wall = status.wall_slot();
                    match choose_handover_slot(wall, lead, args.handover_slot, last) {
                        Ok(slot) => {
                            // Stop before the worker starts refusing what lies past the cutoff.
                            stop_at.store(slot, Ordering::Release);
                            client.set_cutoff(slot).await.map(|()| (Some(wall), slot))
                        }
                        Err(e) => Err(e),
                    }
                } else {
                    let mut heads = vec![];
                    for node in &nodes {
                        heads.push(format!(
                            "{}@{:?}",
                            node.name,
                            beacon.head(node).await.map(|h| h.0)
                        ));
                    }
                    Err(anyhow!(
                        "nodes not at the published head within {}s: {}",
                        args.caught_up_timeout,
                        heads.join(", ")
                    ))
                }
            }
        };
        let result = match chosen {
            Ok((wall, slot)) => {
                stop_at.store(slot, Ordering::Release);
                let vc_start_at =
                    (status.slot_start_ms(slot) / 1000).saturating_sub(args.vc_lead_seconds);
                json!({
                    "status": "selected",
                    "handover_slot": slot,
                    "vc_start_at": vc_start_at,
                    "history_head": history_head,
                    "chosen_wall_slot": wall,
                    "restored": wall.is_none(),
                    "genesis_time": status.genesis_time,
                    "slot_duration_ms": status.slot_duration_ms,
                })
            }
            Err(e) => {
                // Nothing may be published once the handover failed: stop every node at once.
                stop_at.store(0, Ordering::Release);
                for task in &tasks {
                    task.abort();
                }
                json!({ "status": "failed", "error": format!("{e:#}") })
            }
        };
        info!(handover = %result, "Handover");
        if let Some(out) = &args.out {
            write_json_atomic(out, &result)?;
        }
        handover = Some(result);
    }

    for task in tasks {
        if let Err(e) = task.await
            && !e.is_cancelled()
        {
            return Err(e.into());
        }
    }
    let mut report = serde_json::Map::new();
    let mut failed = vec![];
    for node in &nodes {
        let stats = node.stats.lock().map_err(|_| anyhow!("stats lock"))?;
        if stats.failed() {
            failed.push(node.name.clone());
        }
        report.insert(node.name.clone(), serde_json::to_value(&*stats)?);
    }
    if let Some(path) = &args.report {
        write_json_atomic(path, &Value::Object(report))?;
    }
    let mut result = handover.unwrap_or_else(|| json!({}));
    if result["status"] != "failed" {
        result["status"] = json!(if failed.is_empty() {
            "delivered"
        } else {
            "failed"
        });
        if !failed.is_empty() {
            result["error"] = json!(format!("not every block was delivered to {failed:?}"));
        }
    }
    if let Some(out) = &args.out {
        write_json_atomic(out, &result)?;
    }
    println!("{result}");
    if result["status"] == "failed" {
        bail!("{}", result["error"].as_str().unwrap_or("failed"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run_files::Anchor;
    use bls::FixedBytesExtended;
    use types::{ExecutionBlockHash, Hash256};

    fn root(n: u64) -> Hash256 {
        Hash256::from_low_u64_be(n + 1000)
    }

    /// Blocks at `slots`, each building on the one before; slot 0 stands for genesis.
    fn manifest(slots: &[u64], envelopes: bool, anchor_slot: Option<u64>) -> Manifest {
        let mut parent = root(0);
        let blocks = slots
            .iter()
            .map(|&slot| {
                let block = Block {
                    slot,
                    root: root(slot),
                    parent_root: parent,
                    version: if envelopes { "gloas" } else { "fulu" }.into(),
                    el_block_hash: ExecutionBlockHash::repeat_byte(slot as u8),
                    el_block_number: slot,
                    proposer_index: slot % 4,
                    ssz_bytes: 100,
                    envelope_ssz_bytes: envelopes.then_some(50),
                };
                parent = block.root;
                block
            })
            .collect();
        Manifest {
            anchor: anchor_slot.map(|slot| Anchor {
                slot,
                epoch: slot / 8,
                block_root: root(slot),
                state_root: Hash256::repeat_byte(9),
                el_block_hash: ExecutionBlockHash::repeat_byte(slot as u8),
                el_block_number: slot,
            }),
            blocks,
        }
    }

    fn slots(items: &[Item]) -> Vec<(u64, bool)> {
        items
            .iter()
            .map(|i| (i.block.slot, i.envelope_only))
            .collect()
    }

    #[test]
    fn burst_from_genesis_publishes_every_block_through_until_including_empty_slot_gaps() {
        let m = manifest(&[1, 2, 5, 6, 9], true, Some(5));
        let items = plan_burst(&m, From::Genesis, 6).expect("linked");
        assert_eq!(
            slots(&items),
            vec![(1, false), (2, false), (5, false), (6, false)]
        );
    }

    #[test]
    fn burst_from_anchor_sends_the_anchor_envelope_then_only_later_blocks() {
        let m = manifest(&[1, 2, 3, 4, 5, 6, 7], true, Some(4));
        let items = plan_burst(&m, From::Anchor, 6).expect("linked");
        assert_eq!(slots(&items), vec![(4, true), (5, false), (6, false)]);

        // Before Gloas the anchor has no envelope, so nothing is sent for it.
        let m = manifest(&[1, 2, 3, 4, 5], false, Some(4));
        let items = plan_burst(&m, From::Anchor, 5).expect("linked");
        assert_eq!(slots(&items), vec![(5, false)]);
    }

    #[test]
    fn burst_refuses_a_manifest_with_a_missing_parent() {
        let mut m = manifest(&[1, 2, 3, 4], true, Some(2));
        m.blocks.remove(2);
        let error = plan_burst(&m, From::Anchor, 4).expect_err("slot 4's parent is missing");
        assert!(error.to_string().contains("slot 4"), "{error}");
        let error = plan_burst(&m, From::Genesis, 4).expect_err("slot 4's parent is missing");
        assert!(error.to_string().contains("slot 4"), "{error}");
        // Up to slot 2 the chain is whole.
        assert!(plan_burst(&m, From::Genesis, 2).is_ok());
    }

    #[test]
    fn burst_from_anchor_needs_an_anchor() {
        let m = manifest(&[1, 2], true, None);
        assert!(plan_burst(&m, From::Anchor, 2).is_err());
    }

    #[test]
    fn window_holds_fast_nodes_to_the_slowest_active_node() {
        let mut window = Window::new(["fast", "slow"]);
        assert!(window.may_publish(WINDOW - 1));
        assert!(!window.may_publish(WINDOW));
        // The fast node's own progress does not widen its window while the slow node lags.
        window.confirmed("fast", 0);
        assert!(!window.may_publish(WINDOW));
        window.confirmed("slow", 0);
        assert!(window.may_publish(WINDOW));
        assert!(!window.may_publish(WINDOW + 1));
        window.confirmed("fast", 40);
        assert!(!window.may_publish(WINDOW + 1));
        // A node that stopped (503 or unconfirmed) no longer holds the others back.
        window.leave("slow");
        assert!(window.may_publish(40 + WINDOW));
        assert!(!window.may_publish(41 + WINDOW));
        window.leave("fast");
        assert!(window.may_publish(1000));
    }

    #[test]
    fn handover_slot_is_the_lead_after_the_wall_clock_within_the_history() {
        assert_eq!(choose_handover_slot(100, 4, None, 200).ok(), Some(104));
        assert_eq!(choose_handover_slot(100, 4, None, 104).ok(), Some(104));
        let error = choose_handover_slot(100, 4, None, 103).expect_err("past history");
        assert!(
            error.to_string().contains("past the generated history"),
            "{error}"
        );
    }

    #[test]
    fn fixed_handover_slot_needs_the_full_lead() {
        assert_eq!(choose_handover_slot(100, 4, Some(104), 200).ok(), Some(104));
        assert_eq!(choose_handover_slot(90, 4, Some(150), 200).ok(), Some(150));
        let error = choose_handover_slot(101, 4, Some(104), 200).expect_err("overran");
        assert!(error.to_string().contains("launch overran"), "{error}");
        assert!(choose_handover_slot(90, 4, Some(150), 149).is_err());
    }

    #[test]
    fn empty_blobs_wrap_the_object_after_three_offsets() {
        let body = with_empty_blobs(&[0xaa, 0xbb]);
        assert_eq!(
            body,
            vec![12, 0, 0, 0, 14, 0, 0, 0, 14, 0, 0, 0, 0xaa, 0xbb]
        );
    }

    #[test]
    fn el_confirm_names_known_nodes_with_an_el() {
        let specs = vec![
            "a=http://a:1@http://ea:2".to_string(),
            "b=http://b:1".to_string(),
        ];
        assert!(
            parse_nodes(&specs, "a").is_ok_and(|nodes| nodes[0].el_confirm && !nodes[1].el_confirm)
        );
        let unknown = parse_nodes(&specs, "c").err().expect("unknown node");
        assert!(
            unknown.to_string().contains("not one of the nodes"),
            "{unknown}"
        );
        let no_el = parse_nodes(&specs, "b").err().expect("no EL");
        assert!(no_el.to_string().contains("EL RPC"), "{no_el}");
    }

    /// A worker and beacon node in one: blocks from `/v1/blocks/{slot}`, a fixed head, canonical roots
    /// `root(slot + fork)` and a block endpoint that answers `post_code`.
    async fn mock(head_slot: u64, head_root: Hash256, post_code: u16) -> String {
        mock_on_fork(head_slot, head_root, post_code, 0).await
    }

    async fn mock_on_fork(head_slot: u64, head_root: Hash256, post_code: u16, fork: u64) -> String {
        use axum::extract::Path;
        use axum::routing::{get, post};
        let app = axum::Router::new()
            .route("/v1/blocks/{slot}", get(|| async { vec![1u8, 2, 3] }))
            .route(
                "/eth/v1/beacon/blocks/{slot}/root",
                get(move |Path(slot): Path<u64>| async move {
                    axum::Json(json!({"data": {"root": format!("{:?}", root(slot + fork))}}))
                }),
            )
            .route(
                "/eth/v1/beacon/headers/head",
                get(move || async move {
                    axum::Json(json!({"data": {"root": format!("{head_root:?}"),
                        "header": {"message": {"slot": head_slot.to_string()}}}}))
                }),
            )
            .route(
                "/eth/v2/beacon/blocks",
                post(move || async move {
                    axum::http::StatusCode::from_u16(post_code).expect("status")
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        tokio::spawn(async move { axum::serve(listener, app).await });
        url
    }

    fn mock_node(url: &str) -> Arc<Node> {
        parse_nodes(&[format!("n={url}")], "")
            .expect("node")
            .remove(0)
    }

    #[tokio::test]
    async fn a_503_stops_posting_to_that_node() {
        let url = mock(0, root(0), 503).await;
        let node = mock_node(&url);
        let beacon = Beacon {
            http: reqwest::Client::new(),
        };
        let client = WorkerClient::new(&url).expect("client");
        let block = manifest(&[1], false, None).blocks.remove(0);
        let item = Item {
            block,
            envelope_only: false,
        };
        assert!(
            !burst_item(&beacon, &client, &node, &item)
                .await
                .expect("no error")
        );
        let stats = node.stats.lock().expect("stats");
        assert_eq!(stats.stopped_at_503, Some(1));
        assert_eq!(stats.posts, 1);
    }

    #[tokio::test]
    async fn caught_up_checks_the_root_at_the_expected_slot() {
        let blocks = manifest(&[1, 2, 3, 5, 6, 9], true, None).blocks;
        let beacon = Beacon {
            http: reqwest::Client::new(),
        };
        // Wall slot 7: the latest block at or before it is slot 6.
        let behind = mock_node(&mock(5, root(5), 200).await);
        assert!(!caught_up(&beacon, &[behind], &blocks, 7).await);
        let wrong_root = mock_node(&mock(6, root(66), 200).await);
        assert!(!caught_up(&beacon, &[wrong_root], &blocks, 7).await);
        // Past it on another fork is not caught up: its block at slot 6 is not the run's.
        let other_fork = mock_node(&mock_on_fork(8, root(108), 200, 100).await);
        assert!(!caught_up(&beacon, &[other_fork], &blocks, 7).await);
        let at = mock_node(&mock(6, root(6), 200).await);
        let past = mock_node(&mock(8, root(8), 200).await);
        assert!(caught_up(&beacon, &[at, past], &blocks, 7).await);
    }
}
