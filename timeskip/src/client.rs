//! HTTP client for a worker's `/v1` API, used by `feed-engine` and `replay-beacon`.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use reqwest::StatusCode;
use serde::Deserialize;

use crate::run_files::{Anchor, Manifest};
use crate::worker::State;

const RETRIES: usize = 5;

#[derive(Debug, Clone, Deserialize)]
pub struct Status {
    pub state: State,
    pub error: Option<String>,
    pub progress: Option<StatusProgress>,
    pub anchor: Option<Anchor>,
    pub genesis_time: u64,
    pub seconds_per_slot: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StatusProgress {
    pub finalized_slot: u64,
}

impl Status {
    pub fn slot_start(&self, slot: u64) -> u64 {
        self.genesis_time + slot * self.seconds_per_slot
    }

    pub fn wall_slot(&self) -> u64 {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        now.saturating_sub(self.genesis_time) / self.seconds_per_slot
    }
}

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

    pub async fn prune(&self, before_slot: u64) -> Result<()> {
        let path = format!("/v1/prune?before_slot={before_slot}");
        let response = self
            .http
            .post(format!("{}{path}", self.base))
            .send()
            .await?;
        if !response.status().is_success() {
            bail!(
                "POST {path}: HTTP {}: {}",
                response.status(),
                response.text().await.unwrap_or_default()
            );
        }
        Ok(())
    }
}

/// A file path or an `http(s)://` URL, such as a worker's `/v1/interchange?through_slot=N`.
pub async fn fetch(source: &str) -> Result<Vec<u8>> {
    if source.starts_with("http://") || source.starts_with("https://") {
        let response = reqwest::get(source).await?;
        let code = response.status();
        let body = response.bytes().await?;
        if !code.is_success() {
            bail!(
                "GET {source}: HTTP {code}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        Ok(body.to_vec())
    } else {
        std::fs::read(source).with_context(|| format!("reading {source}"))
    }
}
