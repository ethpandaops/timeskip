//! The worker's `/v1` API. Every path is fixed, so Kurtosis recipes can poll it.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use ssz::Decode;
use types::{EthSpec, SignedBeaconBlock, SignedExecutionPayloadEnvelope, Slot};

use super::{State as RunState, Worker};

pub fn router<E: EthSpec>(worker: Arc<Worker>) -> Router {
    Router::new()
        .route("/v1/status", get(status))
        .route("/v1/summary", get(summary))
        .route("/v1/manifest", get(manifest))
        .route("/v1/blocks/{slot}", get(block::<E>))
        .route("/v1/envelopes/{slot}", get(envelope::<E>))
        .route("/v1/payloads/{slot}", get(payload))
        .route("/v1/interchange", get(interchange))
        .route("/v1/prune", post(prune))
        .with_state(worker)
}

pub fn error(code: StatusCode, message: impl Into<String>) -> Response {
    let body = serde_json::json!({ "code": code.as_u16(), "message": message.into() });
    (code, axum::Json(body)).into_response()
}

fn not_ready(worker: &Worker) -> Response {
    let state = worker.state();
    let code = if state == RunState::Failed {
        StatusCode::CONFLICT
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    error(code, format!("the run is {}", state_name(state)))
}

fn state_name(state: RunState) -> &'static str {
    match state {
        RunState::Generating => "generating",
        RunState::Ready => "ready",
        RunState::Failed => "failed",
    }
}

async fn status(State(worker): State<Arc<Worker>>) -> Response {
    axum::Json(worker.status_json()).into_response()
}

async fn summary(State(worker): State<Arc<Worker>>) -> Response {
    match worker.run() {
        Some(run) => axum::Json(run.summary_json.clone()).into_response(),
        None => not_ready(&worker),
    }
}

async fn manifest(State(worker): State<Arc<Worker>>) -> Response {
    match worker.manifest() {
        Some(manifest) => axum::Json(manifest).into_response(),
        None => not_ready(&worker),
    }
}

fn wants_json(headers: &HeaderMap) -> bool {
    let accept = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    accept.contains("application/json") && !accept.contains("application/octet-stream")
}

/// A slot's generated file: 404 for a slot with no block, 410 once pruned, 503 while not generated yet.
fn slot_file(
    worker: &Worker,
    sub: &str,
    slot: u64,
    extension: &str,
) -> Result<Vec<u8>, Box<Response>> {
    let pruned_before = worker
        .pruned_before
        .load(std::sync::atomic::Ordering::Relaxed);
    if slot < pruned_before {
        return Err(Box::new(error(
            StatusCode::GONE,
            format!("slot {slot} was pruned (before {pruned_before})"),
        )));
    }
    match worker.complete_through() {
        Some(last) if slot <= last => {}
        _ if worker.state() == RunState::Failed => return Err(Box::new(not_ready(worker))),
        _ => {
            return Err(Box::new(error(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("slot {slot} is not generated yet"),
            )));
        }
    }
    let path = worker
        .run_dir()
        .join(sub)
        .join(format!("{slot}.{extension}"));
    std::fs::read(&path).map_err(|e| {
        Box::new(if e.kind() == std::io::ErrorKind::NotFound {
            error(StatusCode::NOT_FOUND, format!("no {sub} at slot {slot}"))
        } else {
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("reading {sub}/{slot}: {e}"),
            )
        })
    })
}

fn ssz_response(bytes: Vec<u8>, version: &str) -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (
                header::HeaderName::from_static("eth-consensus-version"),
                version.to_string(),
            ),
        ],
        bytes,
    )
        .into_response()
}

fn json_response<T: serde::Serialize>(value: &T, version: &str) -> Response {
    (
        [(
            header::HeaderName::from_static("eth-consensus-version"),
            version.to_string(),
        )],
        axum::Json(serde_json::json!({ "version": version, "data": value })),
    )
        .into_response()
}

async fn block<E: EthSpec>(
    State(worker): State<Arc<Worker>>,
    Path(slot): Path<u64>,
    headers: HeaderMap,
) -> Response {
    let bytes = match slot_file(&worker, "blocks", slot, "ssz") {
        Ok(bytes) => bytes,
        Err(response) => return *response,
    };
    let version = worker
        .spec
        .fork_name_at_slot::<E>(Slot::new(slot))
        .to_string();
    if !wants_json(&headers) {
        return ssz_response(bytes, &version);
    }
    match SignedBeaconBlock::<E>::from_ssz_bytes(&bytes, &worker.spec) {
        Ok(block) => json_response(&block, &version),
        Err(e) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("decoding block {slot}: {e:?}"),
        ),
    }
}

async fn envelope<E: EthSpec>(
    State(worker): State<Arc<Worker>>,
    Path(slot): Path<u64>,
    headers: HeaderMap,
) -> Response {
    let bytes = match slot_file(&worker, "envelopes", slot, "ssz") {
        Ok(bytes) => bytes,
        Err(response) => return *response,
    };
    let version = worker
        .spec
        .fork_name_at_slot::<E>(Slot::new(slot))
        .to_string();
    if !wants_json(&headers) {
        return ssz_response(bytes, &version);
    }
    match SignedExecutionPayloadEnvelope::<E>::from_ssz_bytes(&bytes) {
        Ok(envelope) => json_response(&envelope, &version),
        Err(e) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("decoding envelope {slot}: {e:?}"),
        ),
    }
}

/// The `engine_newPayload` JSON-RPC request that imports this slot's payload into an EL.
async fn payload(State(worker): State<Arc<Worker>>, Path(slot): Path<u64>) -> Response {
    match slot_file(&worker, "payloads", slot, "json") {
        Ok(bytes) => ([(header::CONTENT_TYPE, "application/json")], bytes).into_response(),
        Err(response) => *response,
    }
}

#[derive(Deserialize)]
struct InterchangeQuery {
    through_slot: String,
}

/// `?through_slot=N|tip`: the watermark after the generated history was published through slot N.
async fn interchange(
    State(worker): State<Arc<Worker>>,
    Query(query): Query<InterchangeQuery>,
) -> Response {
    if worker.run().is_none() {
        return not_ready(&worker);
    }
    let through = match query.through_slot.as_str() {
        "tip" => None,
        value => match value.parse::<u64>() {
            Ok(slot) => Some(slot),
            Err(_) => {
                return error(
                    StatusCode::BAD_REQUEST,
                    format!("through_slot must be a slot number or tip, got {value}"),
                );
            }
        },
    };
    match worker.interchange(through) {
        Ok(interchange) => axum::Json(interchange).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, format!("{e:#}")),
    }
}

#[derive(Deserialize)]
struct PruneQuery {
    before_slot: u64,
}

/// Deletes the files before `before_slot` once every EL was fed past them; see `Worker::prune`.
async fn prune(State(worker): State<Arc<Worker>>, Query(query): Query<PruneQuery>) -> Response {
    match worker.prune(query.before_slot) {
        Ok(pruned_before) => {
            axum::Json(serde_json::json!({ "pruned_before": pruned_before })).into_response()
        }
        Err(e) => error(StatusCode::CONFLICT, format!("{e:#}")),
    }
}
