//! A minimal beacon API at the root of the worker's beacon port: the run's anchor as the finalized
//! checkpoint (block, post-state and, from Gloas on, its envelope), plus genesis and config, which is
//! what Lighthouse, Prysm (which drops any path prefix) and the other clients read for checkpoint sync.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use serde_json::{Value, json};
use tracing::info;

use super::Worker;
use super::api::error;

/// Fork names in activation order, as `config.yaml` schedules them.
const FORKS: [&str; 9] = [
    "phase0",
    "altair",
    "bellatrix",
    "capella",
    "deneb",
    "electra",
    "fulu",
    "gloas",
    "heze",
];

/// `anchor/` as the generator writes it.
pub struct AnchorFiles {
    anchor: Value,
    block_ssz: Bytes,
    block_json: Value,
    state_ssz: Bytes,
    pub envelope_ssz: Option<Bytes>,
    envelope_json: Option<Value>,
}

impl AnchorFiles {
    pub fn load(dir: &Path) -> Result<Self> {
        let read = |name: &str| {
            std::fs::read(dir.join(name))
                .map(Bytes::from)
                .with_context(|| format!("reading anchor/{name}"))
        };
        let parse = |name: &str| -> Result<Value> {
            serde_json::from_slice(&read(name)?).with_context(|| format!("parsing anchor/{name}"))
        };
        let envelope_ssz = dir
            .join("envelope.ssz")
            .exists()
            .then(|| read("envelope.ssz"))
            .transpose()?;
        let envelope_json = envelope_ssz
            .is_some()
            .then(|| parse("envelope.json"))
            .transpose()?;
        Ok(Self {
            anchor: parse("anchor.json")?,
            block_ssz: read("block.ssz")?,
            block_json: parse("block.json")?,
            state_ssz: read("state.ssz")?,
            envelope_ssz,
            envelope_json,
        })
    }

    fn field(&self, key: &str) -> String {
        match &self.anchor[key] {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        }
    }

    fn version(&self) -> String {
        self.field("version")
    }

    fn is_anchor(&self, id: &str) -> bool {
        matches!(id, "finalized" | "head" | "justified")
            || id == self.field("slot")
            || id.eq_ignore_ascii_case(&self.field("block_root"))
            || id.eq_ignore_ascii_case(&self.field("state_root"))
    }
}

/// The testnet dir's genesis state and config, for genesis and spec requests.
pub struct NetworkFiles {
    genesis_ssz: Bytes,
    config: Vec<(String, String)>,
}

impl NetworkFiles {
    #[cfg(test)]
    pub fn empty() -> Self {
        Self {
            genesis_ssz: Bytes::new(),
            config: vec![],
        }
    }

    pub fn load(dir: &Path) -> Result<Self> {
        let genesis_ssz = std::fs::read(dir.join("genesis.ssz"))
            .context("reading genesis.ssz")?
            .into();
        let text =
            std::fs::read_to_string(dir.join("config.yaml")).context("reading config.yaml")?;
        Ok(Self {
            genesis_ssz,
            config: read_config(&text),
        })
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.config
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn genesis_fork(&self) -> &'static str {
        let mut name = FORKS[0];
        for fork in &FORKS[1..] {
            if self.get(&format!("{}_FORK_EPOCH", fork.to_uppercase())) == Some("0") {
                name = fork;
            }
        }
        name
    }

    fn fork_schedule(&self) -> Vec<Value> {
        let mut schedule = vec![];
        let mut previous = self.get("GENESIS_FORK_VERSION").map(str::to_string);
        for fork in &FORKS[1..] {
            let upper = fork.to_uppercase();
            let (Some(epoch), Some(version)) = (
                self.get(&format!("{upper}_FORK_EPOCH")),
                self.get(&format!("{upper}_FORK_VERSION")),
            ) else {
                continue;
            };
            if epoch.parse::<u64>().is_ok_and(|e| e == u64::MAX) {
                continue;
            }
            schedule.push(json!({
                "previous_version": previous,
                "current_version": version,
                "epoch": epoch,
            }));
            previous = Some(version.to_string());
        }
        schedule
    }
}

/// Top-level scalar keys of `config.yaml` as strings, in file order; lists and nested maps are skipped.
fn read_config(text: &str) -> Vec<(String, String)> {
    let mut config = vec![];
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim_end();
        if line.starts_with([' ', '-']) {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim().trim_matches(['\'', '"']);
        if !value.is_empty() {
            config.push((key.trim().to_string(), value.to_string()));
        }
    }
    config
}

pub fn router(worker: Arc<Worker>) -> Router {
    Router::new().fallback(handle).with_state(worker)
}

fn wants_ssz(headers: &HeaderMap) -> bool {
    let accept = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    accept.contains("octet-stream") && !accept.starts_with("application/json")
}

fn ssz(bytes: &Bytes, version: &str) -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (
                header::HeaderName::from_static("eth-consensus-version"),
                version.to_string(),
            ),
        ],
        Body::from(bytes.clone()),
    )
        .into_response()
}

fn json_with_version(body: Value, version: &str) -> Response {
    (
        [(
            header::HeaderName::from_static("eth-consensus-version"),
            version.to_string(),
        )],
        axum::Json(body),
    )
        .into_response()
}

fn finalized_meta(data: Value) -> Value {
    json!({ "execution_optimistic": false, "finalized": true, "data": data })
}

/// An SSZ or JSON object; the JSON form is `{version, data}` with the finality flags.
fn object(headers: &HeaderMap, ssz_bytes: &Bytes, doc: Option<&Value>, version: &str) -> Response {
    match doc {
        Some(doc) if !wants_ssz(headers) => json_with_version(
            json!({
                "version": version,
                "execution_optimistic": false,
                "finalized": true,
                "data": doc["data"],
            }),
            version,
        ),
        _ => ssz(ssz_bytes, version),
    }
}

/// Matches `pattern` against `path`, where `*` is one segment and `v*` any version such as `v1`; returns
/// the `*` segments.
fn route<'a>(path: &'a str, pattern: &str) -> Option<Vec<&'a str>> {
    let parts: Vec<&str> = path.split('/').collect();
    let expected: Vec<&str> = pattern.split('/').collect();
    if parts.len() != expected.len() {
        return None;
    }
    let mut captured = vec![];
    for (part, want) in parts.iter().zip(&expected) {
        match *want {
            "*" => captured.push(*part),
            "v*" if part.starts_with('v') && part[1..].parse::<u8>().is_ok() => {}
            _ if part == want => {}
            _ => return None,
        }
    }
    Some(captured)
}

async fn handle(State(worker): State<Arc<Worker>>, request: Request) -> Response {
    let path = request.uri().path().trim_end_matches('/').to_string();
    let user_agent = request
        .headers()
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .chars()
        .take(40)
        .collect::<String>();
    let response = respond(&worker, &path, request.headers());
    info!(
        code = response.status().as_u16(),
        %path,
        user_agent,
        "Beacon API"
    );
    response
}

fn respond(worker: &Worker, path: &str, headers: &HeaderMap) -> Response {
    let Some(run) = worker.run() else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the checkpoint is not ready yet",
        );
    };
    let network = &worker.network;
    let Some(a) = &run.anchor else {
        return error(StatusCode::NOT_FOUND, "this run has no checkpoint anchor");
    };
    let version = a.version();
    let genesis_root = format!("{:?}", run.summary.genesis_block_root);
    let is_genesis =
        |id: &str| matches!(id, "genesis" | "0") || id.eq_ignore_ascii_case(&genesis_root);
    let not_found = |what: &str| error(StatusCode::NOT_FOUND, format!("{what} not found"));

    if let Some(ids) = route(path, "/eth/v*/debug/beacon/states/*") {
        return if a.is_anchor(ids[0]) {
            ssz(&a.state_ssz, &version)
        } else if is_genesis(ids[0]) {
            ssz(&network.genesis_ssz, network.genesis_fork())
        } else {
            not_found("state")
        };
    }
    if let Some(ids) = route(path, "/eth/v*/beacon/blocks/*") {
        return if a.is_anchor(ids[0]) {
            object(headers, &a.block_ssz, Some(&a.block_json), &version)
        } else {
            not_found("block")
        };
    }
    let envelope = route(path, "/eth/v*/beacon/execution_payload_envelope/*")
        .or_else(|| route(path, "/eth/v*/beacon/execution_payload_envelopes/*"));
    if let Some(ids) = envelope {
        return match &a.envelope_ssz {
            Some(bytes) if a.is_anchor(ids[0]) => {
                object(headers, bytes, a.envelope_json.as_ref(), &version)
            }
            _ => not_found("envelope"),
        };
    }
    if let Some(ids) = route(path, "/eth/v1/beacon/blocks/*/root") {
        return if a.is_anchor(ids[0]) {
            axum::Json(finalized_meta(json!({ "root": a.field("block_root") }))).into_response()
        } else if is_genesis(ids[0]) {
            axum::Json(finalized_meta(json!({ "root": genesis_root }))).into_response()
        } else {
            not_found("block")
        };
    }
    if let Some(ids) = route(path, "/eth/v1/beacon/headers/*") {
        if !a.is_anchor(ids[0]) {
            return not_found("header");
        }
        let header = json!({
            "slot": a.field("slot"),
            "proposer_index": a.field("proposer_index"),
            "parent_root": a.field("parent_root"),
            "state_root": a.field("state_root"),
            "body_root": a.field("body_root"),
        });
        return axum::Json(finalized_meta(json!({
            "root": a.field("block_root"),
            "canonical": true,
            "header": { "message": header, "signature": a.block_json["data"]["signature"] },
        })))
        .into_response();
    }
    if route(path, "/eth/v1/beacon/states/*/finality_checkpoints").is_some() {
        let checkpoint = json!({ "epoch": a.field("epoch"), "root": a.field("block_root") });
        return axum::Json(finalized_meta(json!({
            "previous_justified": checkpoint,
            "current_justified": checkpoint,
            "finalized": checkpoint,
        })))
        .into_response();
    }
    if let Some(ids) = route(path, "/eth/v1/beacon/states/*/root")
        && a.is_anchor(ids[0])
    {
        return axum::Json(finalized_meta(json!({ "root": a.field("state_root") })))
            .into_response();
    }
    if path.starts_with("/eth/v1/beacon/blob_sidecars/")
        || path.starts_with("/eth/v1/beacon/blobs/")
        || path.starts_with("/eth/v1/debug/beacon/data_column_sidecars/")
    {
        return json_with_version(finalized_meta(json!([])), &version);
    }

    let genesis = &run.summary.genesis;
    let data = match path {
        "/eth/v1/beacon/genesis" => json!({
            "genesis_time": genesis.genesis_time.to_string(),
            "genesis_validators_root": genesis.genesis_validators_root,
            "genesis_fork_version": a.field("genesis_fork_version"),
        }),
        "/eth/v1/config/spec" => Value::Object(
            network
                .config
                .iter()
                .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                .collect(),
        ),
        "/eth/v1/config/fork_schedule" => Value::Array(network.fork_schedule()),
        "/eth/v1/config/deposit_contract" => json!({
            "chain_id": network.get("DEPOSIT_CHAIN_ID").unwrap_or("0"),
            "address": network
                .get("DEPOSIT_CONTRACT_ADDRESS")
                .map(str::to_string)
                .unwrap_or_else(|| format!("0x{}", "00".repeat(20))),
        }),
        "/eth/v1/node/version" => json!({ "version": "timeskip-worker/1" }),
        "/eth/v1/node/syncing" => json!({
            "head_slot": a.field("slot"),
            "sync_distance": "0",
            "is_syncing": false,
            "is_optimistic": false,
            "el_offline": false,
        }),
        "/eth/v1/node/health" => return StatusCode::OK.into_response(),
        _ => return error(StatusCode::NOT_FOUND, format!("not served: {path}")),
    };
    axum::Json(json!({ "data": data })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_keeps_top_level_scalars_only() {
        let config = read_config(
            "PRESET_BASE: 'mainnet'\nGLOAS_FORK_EPOCH: 0 # comment\nBLOB_SCHEDULE:\n  - EPOCH: 1\n- x: 1\nEMPTY:\n",
        );
        assert_eq!(
            config,
            vec![
                ("PRESET_BASE".to_string(), "mainnet".to_string()),
                ("GLOAS_FORK_EPOCH".to_string(), "0".to_string()),
            ]
        );
    }

    #[test]
    fn routes_match_any_api_version_and_capture_ids() {
        assert_eq!(
            route(
                "/eth/v2/debug/beacon/states/finalized",
                "/eth/v*/debug/beacon/states/*"
            ),
            Some(vec!["finalized"])
        );
        assert_eq!(
            route("/eth/v1/beacon/blocks/0xab/root", "/eth/v*/beacon/blocks/*"),
            None
        );
        assert_eq!(
            route("/eth/vx/beacon/blocks/1", "/eth/v*/beacon/blocks/*"),
            None
        );
    }
}
