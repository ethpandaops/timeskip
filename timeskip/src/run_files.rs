//! Typed views of what a generation run writes to its output directory, as read back by the worker and
//! served to the CLI tools. Only the fields they use are listed; the files keep every other field.

use serde::{Deserialize, Serialize};
use types::{ExecutionBlockHash, Hash256};

/// One `manifest.json` entry.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Block {
    pub slot: u64,
    pub root: Hash256,
    pub parent_root: Hash256,
    /// Fork name, such as `gloas`.
    pub version: String,
    pub el_block_hash: ExecutionBlockHash,
    pub el_block_number: u64,
    pub proposer_index: u64,
    pub ssz_bytes: usize,
    /// `None` before Gloas.
    pub envelope_ssz_bytes: Option<usize>,
}

impl Block {
    pub fn has_envelope(&self) -> bool {
        self.envelope_ssz_bytes.is_some()
    }
}

/// `summary.json`'s `anchor`: the finalized checkpoint block a beacon node can start from.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Anchor {
    pub slot: u64,
    pub epoch: u64,
    pub block_root: Hash256,
    pub state_root: Hash256,
    pub el_block_hash: ExecutionBlockHash,
    pub el_block_number: u64,
}

/// The parts of `summary.json` the worker and the CLI tools rely on.
#[derive(Debug, Clone, Deserialize)]
pub struct Summary {
    pub genesis: Genesis,
    pub genesis_block_root: Hash256,
    pub last_slot: Option<u64>,
    pub head_slot: u64,
    pub finality_checkpoints: FinalityCheckpoints,
    pub anchor: Option<Anchor>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Genesis {
    #[serde(with = "serde_utils::quoted_u64")]
    pub genesis_time: u64,
    pub genesis_validators_root: Hash256,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FinalityCheckpoints {
    pub current_justified: Checkpoint,
    pub finalized: Checkpoint,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Checkpoint {
    #[serde(with = "serde_utils::quoted_u64")]
    pub epoch: u64,
}

/// One `attesters.json` record: every validator that attested at `slot`.
#[derive(Debug, Clone, Deserialize)]
pub struct SlotAttesters {
    #[serde(with = "serde_utils::quoted_u64")]
    pub slot: u64,
    #[serde(with = "serde_utils::quoted_u64")]
    pub source: u64,
    #[serde(with = "serde_utils::quoted_u64")]
    pub target: u64,
    pub validators: Vec<usize>,
}

/// `progress.json`, replaced at every epoch boundary while the generator runs.
#[derive(Debug, Clone, Deserialize)]
pub struct Progress {
    pub head_slot: u64,
    pub finalized_epoch: u64,
    /// The finalized checkpoint block's slot: at or before the epoch's first slot.
    pub finalized_slot: u64,
}

/// `GET /v1/manifest`: every generated block in slot order, plus the anchor.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Manifest {
    pub anchor: Option<Anchor>,
    pub blocks: Vec<Block>,
}

/// Replaces `path` through a temporary file, so readers and restarts never see a partial document.
pub fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> anyhow::Result<()> {
    use anyhow::Context;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
}
