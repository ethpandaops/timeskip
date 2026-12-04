//! The worker's `/v1` API. Every path is fixed, so Kurtosis recipes can poll it. File reads, SSZ decoding and
//! pruning run on the blocking pool, off the two HTTP threads.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use ssz::Decode;
use types::{EthSpec, SignedBeaconBlock, SignedExecutionPayloadEnvelope, Slot};

use super::{ApiError, State as RunState, Worker};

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
        .route("/v1/cutoff", post(cutoff))
        .with_state(worker)
}

pub fn error(code: StatusCode, message: impl Into<String>) -> Response {
    let body = serde_json::json!({ "code": code.as_u16(), "message": message.into() });
    (code, axum::Json(body)).into_response()
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        error(self.0, self.1)
    }
}

/// Runs blocking work (file I/O, decoding) on the blocking pool.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(work).await.map_err(|e| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("task failed: {e}"),
        )
    })?
}

fn not_ready(worker: &Worker) -> Response {
    match worker.state() {
        RunState::Failed => error(StatusCode::CONFLICT, "the run failed"),
        _ => error(StatusCode::SERVICE_UNAVAILABLE, "the run is not ready"),
    }
}

fn json_bytes(bytes: bytes::Bytes) -> Response {
    (
        [(header::CONTENT_TYPE, "application/json")],
        Body::from(bytes),
    )
        .into_response()
}

async fn status(State(worker): State<Arc<Worker>>) -> Response {
    match blocking(move || Ok(worker.status_json())).await {
        Ok(status) => axum::Json(status).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn summary(State(worker): State<Arc<Worker>>) -> Response {
    match worker.run() {
        Some(run) => json_bytes(run.summary_json.clone()),
        None => not_ready(&worker),
    }
}

/// Every generated block in slot order, plus the anchor. Roots only: nothing signed.
async fn manifest(State(worker): State<Arc<Worker>>) -> Response {
    match worker.run() {
        Some(run) => json_bytes(run.manifest_json.clone()),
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

fn with_version(version: &str, response: impl IntoResponse) -> Response {
    (
        [(
            header::HeaderName::from_static("eth-consensus-version"),
            version.to_string(),
        )],
        response,
    )
        .into_response()
}

enum Encoded {
    Ssz(Vec<u8>),
    Json(Vec<u8>),
}

/// A block or envelope as SSZ, or as `{version, data}` JSON when asked for.
async fn signed_object<E: EthSpec, T: serde::Serialize + Send + 'static>(
    worker: Arc<Worker>,
    kind: &'static str,
    slot: u64,
    headers: HeaderMap,
    decode: fn(&[u8], &types::ChainSpec) -> Option<T>,
) -> Response {
    let version = worker
        .spec
        .fork_name_at_slot::<E>(Slot::new(slot))
        .to_string();
    let json = wants_json(&headers);
    let result = blocking(move || {
        let bytes = worker.slot_file(kind, slot, "ssz")?;
        if !json {
            return Ok(Encoded::Ssz(bytes));
        }
        decode(&bytes, &worker.spec)
            .and_then(|object| serde_json::to_vec(&object).ok())
            .map(Encoded::Json)
            .ok_or_else(|| {
                ApiError(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("decoding {kind}/{slot}"),
                )
            })
    })
    .await;
    match result {
        Ok(Encoded::Ssz(ssz)) => with_version(
            &version,
            ([(header::CONTENT_TYPE, "application/octet-stream")], ssz),
        ),
        Ok(Encoded::Json(data)) => {
            let mut body = format!("{{\"version\":\"{version}\",\"data\":").into_bytes();
            body.extend_from_slice(&data);
            body.push(b'}');
            with_version(
                &version,
                ([(header::CONTENT_TYPE, "application/json")], body),
            )
        }
        Err(e) => e.into_response(),
    }
}

async fn block<E: EthSpec>(
    State(worker): State<Arc<Worker>>,
    Path(slot): Path<u64>,
    headers: HeaderMap,
) -> Response {
    signed_object::<E, _>(worker, "blocks", slot, headers, |bytes, spec| {
        SignedBeaconBlock::<E>::from_ssz_bytes(bytes, spec).ok()
    })
    .await
}

async fn envelope<E: EthSpec>(
    State(worker): State<Arc<Worker>>,
    Path(slot): Path<u64>,
    headers: HeaderMap,
) -> Response {
    signed_object::<E, _>(worker, "envelopes", slot, headers, |bytes, _| {
        SignedExecutionPayloadEnvelope::<E>::from_ssz_bytes(bytes).ok()
    })
    .await
}

/// The `engine_newPayload` JSON-RPC request that imports this slot's payload into an EL.
async fn payload(State(worker): State<Arc<Worker>>, Path(slot): Path<u64>) -> Response {
    match blocking(move || worker.slot_file("payloads", slot, "json")).await {
        Ok(bytes) => ([(header::CONTENT_TYPE, "application/json")], bytes).into_response(),
        Err(e) => e.into_response(),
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
    match blocking(move || worker.interchange(through)).await {
        Ok(interchange) => axum::Json(interchange).into_response(),
        Err(e) => e.into_response(),
    }
}

#[derive(Deserialize)]
struct PruneQuery {
    before_slot: u64,
    #[serde(default)]
    payloads_only: bool,
}

/// Deletes the files before `before_slot`; see `Worker::prune`. Opt-in with `prune: true`.
async fn prune(State(worker): State<Arc<Worker>>, Query(query): Query<PruneQuery>) -> Response {
    match blocking(move || worker.prune(query.before_slot, query.payloads_only)).await {
        Ok(pruned) => axum::Json(serde_json::json!({
            "pruned_before": pruned.before,
            "payloads_pruned_before": pruned.payloads_before,
        }))
        .into_response(),
        Err(e) => e.into_response(),
    }
}

#[derive(Deserialize)]
struct CutoffQuery {
    slot: u64,
}

/// Records the handover slot; see `Worker::set_cutoff`.
async fn cutoff(State(worker): State<Arc<Worker>>, Query(query): Query<CutoffQuery>) -> Response {
    match blocking(move || worker.set_cutoff(query.slot)).await {
        Ok(slot) => axum::Json(serde_json::json!({ "cutoff_slot": slot })).into_response(),
        Err(e) => e.into_response(),
    }
}
