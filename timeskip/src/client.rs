//! HTTP client for a worker's `/v1` API, used by `feed-engine` and `replay-beacon`.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::Value;

use crate::run_files::{Anchor, Manifest};
use crate::worker::State;

const RETRIES: usize = 5;

#[derive(Debug, Clone, Deserialize)]
pub struct Status {
    pub state: State,
    pub error: Option<String>,
    pub progress: Option<StatusProgress>,
    pub anchor: Option<Anchor>,
    /// The handover slot recorded on the worker, if any.
    pub cutoff_slot: Option<u64>,
    pub genesis_time: u64,
    pub slot_duration_ms: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StatusProgress {
    pub finalized_slot: u64,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

impl Status {
    /// Unix time in milliseconds at which `slot` starts.
    pub fn slot_start_ms(&self, slot: u64) -> u64 {
        self.genesis_time * 1000 + slot * self.slot_duration_ms
    }

    pub fn wall_slot(&self) -> u64 {
        now_ms().saturating_sub(self.genesis_time * 1000) / self.slot_duration_ms.max(1)
    }
}

/// The worker refused a request (a 4xx answer); asking again gets the same answer.
#[derive(Debug)]
pub struct Refused {
    pub code: StatusCode,
    pub message: String,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the worker refused: HTTP {}: {}",
            self.code, self.message
        )
    }
}

impl std::error::Error for Refused {}

#[derive(Clone)]
pub struct WorkerClient {
    base: String,
    http: reqwest::Client,
}

/// What a slot file request found.
pub enum SlotFile {
    Found(Vec<u8>),
    /// The slot has no block.
    Missing,
    /// Not generated yet; ask again later.
    NotYet,
}

impl WorkerClient {
    pub fn new(base: &str) -> Result<Self> {
        Ok(Self {
            base: base.trim_end_matches('/').to_string(),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(60))
                .build()?,
        })
    }

    async fn get(&self, path: &str) -> Result<reqwest::Response> {
        let url = format!("{}{path}", self.base);
        let mut last = None;
        for attempt in 0..RETRIES {
            match self.http.get(&url).send().await {
                Ok(response) => return Ok(response),
                Err(e) => last = Some(e),
            }
            tokio::time::sleep(Duration::from_millis(500 * (attempt as u64 + 1))).await;
        }
        Err(anyhow!("GET {url}: {:?}", last))
    }

    async fn get_json<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T> {
        let response = self.get(path).await?;
        let code = response.status();
        let body = response.bytes().await?;
        if !code.is_success() {
            bail!(
                "GET {path}: HTTP {code}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        serde_json::from_slice(&body).with_context(|| format!("parsing GET {path}"))
    }

    pub async fn status(&self) -> Result<Status> {
        self.get_json("/v1/status").await
    }

    pub async fn manifest(&self) -> Result<Manifest> {
        self.get_json("/v1/manifest").await
    }

    /// Polls until the run is ready; fails as soon as it reports `failed`.
    pub async fn wait_ready(&self) -> Result<Status> {
        loop {
            let status = self.status().await?;
            match status.state {
                State::Ready => return Ok(status),
                State::Failed => bail!(
                    "the worker's run failed: {}",
                    status.error.unwrap_or_default()
                ),
                State::Generating => tokio::time::sleep(Duration::from_secs(1)).await,
            }
        }
    }

    /// `kind` is `blocks`, `envelopes` or `payloads`.
    pub async fn slot_file(&self, kind: &str, slot: u64) -> Result<SlotFile> {
        let path = format!("/v1/{kind}/{slot}");
        let response = self.get(&path).await?;
        match response.status() {
            StatusCode::OK => Ok(SlotFile::Found(response.bytes().await?.to_vec())),
            StatusCode::NOT_FOUND => Ok(SlotFile::Missing),
            StatusCode::SERVICE_UNAVAILABLE => Ok(SlotFile::NotYet),
            code => bail!(
                "GET {path}: HTTP {code}: {}",
                String::from_utf8_lossy(&response.bytes().await.unwrap_or_default())
            ),
        }
    }

    /// A slot file that must exist.
    pub async fn require(&self, kind: &str, slot: u64) -> Result<Vec<u8>> {
        match self.slot_file(kind, slot).await? {
            SlotFile::Found(bytes) => Ok(bytes),
            SlotFile::Missing => bail!("the worker has no {kind} at slot {slot}"),
            SlotFile::NotYet => bail!("the worker has not generated slot {slot} yet"),
        }
    }

    /// POSTs are idempotent here (prune and cutoff), so connection failures and 5xx answers are retried; a 4xx
    /// answer is the worker refusing the request and fails at once as [`Refused`].
    async fn post(&self, path: &str) -> Result<Value> {
        let url = format!("{}{path}", self.base);
        let mut last = String::new();
        for attempt in 0..RETRIES {
            match self.http.post(&url).send().await {
                Ok(response) => {
                    let code = response.status();
                    let body = response.bytes().await?;
                    if code.is_success() {
                        return Ok(serde_json::from_slice(&body)?);
                    }
                    let message = String::from_utf8_lossy(&body).into_owned();
                    if code.is_client_error() {
                        return Err(Refused { code, message }.into());
                    }
                    last = format!("HTTP {code}: {message}");
                }
                Err(e) => last = e.to_string(),
            }
            tokio::time::sleep(Duration::from_millis(500 * (attempt as u64 + 1))).await;
        }
        bail!("POST {url}: {last}")
    }

    pub async fn prune(&self, before_slot: u64) -> Result<()> {
        self.post(&format!("/v1/prune?before_slot={before_slot}"))
            .await
            .map(drop)
    }

    /// Records the handover slot: the worker serves nothing signed after it from then on.
    pub async fn set_cutoff(&self, slot: u64) -> Result<()> {
        self.post(&format!("/v1/cutoff?slot={slot}"))
            .await
            .map(drop)
    }
}

/// A file path or an `http(s)://` URL, such as a worker's `/v1/interchange?through_slot=N`. Connection
/// errors and 5xx answers are retried; 4xx answers fail at once.
pub async fn fetch(source: &str) -> Result<Vec<u8>> {
    if !(source.starts_with("http://") || source.starts_with("https://")) {
        return std::fs::read(source).with_context(|| format!("reading {source}"));
    }
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()?;
    let mut last = String::new();
    for attempt in 0..RETRIES {
        match http.get(source).send().await {
            Ok(response) => {
                let code = response.status();
                let body = response.bytes().await?;
                if code.is_success() {
                    return Ok(body.to_vec());
                }
                last = format!("HTTP {code}: {}", String::from_utf8_lossy(&body));
                if code.is_client_error() {
                    break;
                }
            }
            Err(e) => last = e.to_string(),
        }
        tokio::time::sleep(Duration::from_millis(500 * (attempt as u64 + 1))).await;
    }
    bail!("GET {source}: {last}")
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn worker_answering(code: u16) -> WorkerClient {
        let app = axum::Router::new().route(
            "/v1/prune",
            axum::routing::post(move || async move {
                (StatusCode::from_u16(code).expect("status"), "{}")
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        tokio::spawn(async move { axum::serve(listener, app).await });
        WorkerClient::new(&url).expect("client")
    }

    #[tokio::test]
    async fn a_refused_prune_is_permanent_and_a_5xx_is_not() {
        let refused = worker_answering(409).await.prune(10).await.unwrap_err();
        assert!(refused.is::<Refused>(), "{refused:#}");
        let forbidden = worker_answering(403).await.prune(10).await.unwrap_err();
        assert!(forbidden.is::<Refused>(), "{forbidden:#}");
        let unavailable = worker_answering(500).await.prune(10).await.unwrap_err();
        assert!(!unavailable.is::<Refused>(), "{unavailable:#}");
        assert!(worker_answering(200).await.prune(10).await.is_ok());
    }
}
