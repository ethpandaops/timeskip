//! The worker's state machine, prune bounds and ordering, the handover cutoff and the API's status codes,
//! against a synthetic run in a temporary directory.

use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::json;
use tower::ServiceExt;
use types::{ChainSpec, MainnetEthSpec};

use super::*;

const PUBKEY: &str = "0xa99a76ed7796f7be22d5b7e85deeb7c5677e88e511e0b337618f8c4eb61349b4bf2d153f649f7b53359fe8b94a38e44c";

fn root(n: u64) -> String {
    format!("0x{n:064x}")
}

fn config(dir: &Path, prune: bool) -> WorkerConfig {
    WorkerConfig {
        testnet_dir: dir.into(),
        validator_count: 1,
        engine_url: "http://127.0.0.1:1".into(),
        jwt_secret: dir.join("jwt"),
        data_dir: dir.into(),
        stop: StopConfig::default(),
        expect: None,
        split: None,
        load: None,
        signing: None,
        fee_recipient: None,
        graffiti: None,
        attester_history: None,
        write_json: false,
        prune,
        api_port: 0,
        beacon_port: 0,
    }
}

fn worker(dir: &Path, prune: bool) -> Worker {
    Worker::new(
        config(dir, prune),
        ChainSpec::mainnet(),
        32,
        0,
        beacon::NetworkFiles::empty(),
    )
    .expect("worker")
}

/// A linked chain of blocks at `slots` with files on disk and an anchor at `anchor`.
fn write_run(dir: &Path, slots: &[u64], anchor: u64) {
    let run = dir.join("run");
    for sub in ["blocks", "payloads", "envelopes", "anchor"] {
        std::fs::create_dir_all(run.join(sub)).unwrap();
    }
    let mut parent = root(0);
    let mut manifest = vec![];
    for &slot in slots {
        std::fs::write(run.join(format!("blocks/{slot}.ssz")), [7u8; 10]).unwrap();
        std::fs::write(run.join(format!("payloads/{slot}.json")), b"{}").unwrap();
        manifest.push(json!({
            "slot": slot, "root": root(slot), "parent_root": parent, "version": "fulu",
            "el_block_hash": root(slot + 1000), "el_block_number": slot, "proposer_index": 0,
            "ssz_bytes": 10, "envelope_ssz_bytes": null,
        }));
        parent = root(slot);
    }
    let last = *slots.last().unwrap();
    let anchor_info = json!({
        "slot": anchor, "epoch": anchor / 32, "block_root": root(anchor), "state_root": root(anchor + 2000),
        "el_block_hash": root(anchor + 1000), "el_block_number": anchor,
    });
    let summary = json!({
        "genesis": {"genesis_time": "0", "genesis_validators_root": root(9999)},
        "genesis_block_root": root(0), "last_slot": last, "head_slot": last,
        "finality_checkpoints": {"current_justified": {"epoch": "1"}, "finalized": {"epoch": "1"}},
        "anchor": anchor_info,
    });
    let interchange = json!({
        "metadata": {"interchange_format_version": "5", "genesis_validators_root": root(9999)},
        "data": [{"pubkey": PUBKEY, "signed_blocks": [], "signed_attestations": []}],
    });
    for (name, value) in [
        ("manifest.json", json!(manifest)),
        ("summary.json", summary),
        ("attesters.json", json!([])),
        ("interchange.json", interchange),
        ("anchor/anchor.json", anchor_info_doc(anchor)),
        ("anchor/block.json", json!({"version": "fulu", "data": {}})),
    ] {
        std::fs::write(run.join(name), serde_json::to_vec(&value).unwrap()).unwrap();
    }
    std::fs::write(run.join("anchor/block.ssz"), [1u8; 4]).unwrap();
    std::fs::write(run.join("anchor/state.ssz"), [2u8; 4]).unwrap();
}

fn anchor_info_doc(anchor: u64) -> serde_json::Value {
    json!({"version": "fulu", "slot": anchor, "epoch": anchor / 32, "block_root": root(anchor)})
}

fn write_status(dir: &Path, state: &str) {
    std::fs::write(
        dir.join("status.json"),
        serde_json::to_vec(
            &json!({"state": state, "error": null, "started_at": 0, "finished_at": null}),
        )
        .unwrap(),
    )
    .unwrap();
}

fn slots(range: std::ops::RangeInclusive<u64>) -> Vec<u64> {
    range.collect()
}

#[test]
fn a_fresh_data_dir_generates() {
    let dir = tempfile::tempdir().unwrap();
    assert!(worker(dir.path(), false).recover().unwrap());
}

#[test]
fn a_restart_while_generating_reports_failed() {
    let dir = tempfile::tempdir().unwrap();
    write_status(dir.path(), "generating");
    let w = worker(dir.path(), false);
    assert!(!w.recover().unwrap());
    assert_eq!(w.state(), State::Failed);
    assert!(w.run().is_none());
}

#[test]
fn a_restart_after_ready_serves_the_validated_run() {
    let dir = tempfile::tempdir().unwrap();
    write_run(dir.path(), &slots(1..=70), 64);
    write_status(dir.path(), "ready");
    let w = worker(dir.path(), false);
    assert!(!w.recover().unwrap());
    assert_eq!(w.state(), State::Ready);
    assert_eq!(w.run().map(Run::last_slot), Some(70));
}

#[test]
fn a_ready_run_that_no_longer_validates_reports_failed() {
    let dir = tempfile::tempdir().unwrap();
    write_run(dir.path(), &slots(1..=70), 64);
    std::fs::remove_file(dir.path().join("run/blocks/40.ssz")).unwrap();
    write_status(dir.path(), "ready");
    let w = worker(dir.path(), false);
    w.recover().unwrap();
    assert_eq!(w.state(), State::Failed);
}

#[test]
fn a_run_directory_without_status_is_not_regenerated() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("run")).unwrap();
    let w = worker(dir.path(), false);
    assert!(!w.recover().unwrap());
    assert_eq!(w.state(), State::Failed);
}

#[test]
fn prune_is_opt_in_and_refused_for_a_failed_run() {
    let dir = tempfile::tempdir().unwrap();
    let w = worker(dir.path(), false);
    assert_eq!(w.prune(1, false).unwrap_err().0, StatusCode::FORBIDDEN);
    write_status(dir.path(), "failed");
    let w = worker(dir.path(), true);
    assert_eq!(w.prune(1, false).unwrap_err().0, StatusCode::CONFLICT);
}

#[test]
fn prune_while_generating_stops_at_the_reported_finalized_slot_and_never_moves_back() {
    let dir = tempfile::tempdir().unwrap();
    write_run(dir.path(), &slots(1..=70), 64);
    std::fs::write(
        dir.path().join("run/progress.json"),
        // Epoch 1's first slot (32) is empty, so its checkpoint block is the one at slot 30: nothing from 30 on
        // may go, though 32 is the epoch's start.
        br#"{"head_slot": 70, "finalized_epoch": 1, "finalized_root": "0x00", "finalized_slot": 30}"#,
    )
    .unwrap();
    let w = worker(dir.path(), true);
    assert_eq!(w.prune(32, false).unwrap_err().0, StatusCode::CONFLICT);
    assert_eq!(w.prune(31, false).unwrap_err().0, StatusCode::CONFLICT);
    assert_eq!(w.prune(30, false).unwrap().before, 30);
    assert!(!dir.path().join("run/blocks/29.ssz").exists());
    assert!(dir.path().join("run/blocks/30.ssz").exists());
    std::fs::write(
        dir.path().join("run/progress.json"),
        br#"{"head_slot": 70, "finalized_epoch": 1, "finalized_root": "0x00", "finalized_slot": 32}"#,
    )
    .unwrap();
    assert_eq!(w.prune(33, false).unwrap_err().0, StatusCode::CONFLICT);
    assert_eq!(w.prune(32, false).unwrap().before, 32);
    assert!(!dir.path().join("run/blocks/31.ssz").exists());
    assert!(dir.path().join("run/blocks/32.ssz").exists());
    // The boundary is on disk, and a lower request leaves it.
    let pruned: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("pruned.json")).unwrap()).unwrap();
    assert_eq!(pruned["before"], 32);
    assert_eq!(w.prune(10, false).unwrap().before, 32);
    assert_eq!(
        w.slot_file("blocks", 5, "ssz").unwrap_err().0,
        StatusCode::GONE
    );
    assert_eq!(
        w.slot_file("payloads", 31, "json").unwrap_err().0,
        StatusCode::GONE
    );
    // A restart keeps the boundary.
    let w = worker(dir.path(), true);
    assert_eq!(
        w.slot_file("blocks", 20, "ssz").unwrap_err().0,
        StatusCode::GONE
    );
}

#[test]
fn prune_of_a_ready_run_stops_at_the_anchor_but_payloads_may_go_to_the_end() {
    let dir = tempfile::tempdir().unwrap();
    write_run(dir.path(), &slots(1..=70), 64);
    write_status(dir.path(), "ready");
    let w = worker(dir.path(), true);
    w.recover().unwrap();
    assert_eq!(w.prune(65, false).unwrap_err().0, StatusCode::CONFLICT);
    assert_eq!(w.prune(64, false).unwrap().before, 64);
    assert!(dir.path().join("run/blocks/64.ssz").exists());
    let pruned = w.prune(71, true).unwrap();
    assert_eq!((pruned.before, pruned.payloads_before), (64, 71));
    assert!(dir.path().join("run/blocks/70.ssz").exists());
    assert!(!dir.path().join("run/payloads/70.json").exists());
    assert_eq!(
        w.slot_file("payloads", 70, "json").unwrap_err().0,
        StatusCode::GONE
    );
    assert!(w.slot_file("blocks", 70, "ssz").is_ok());
}

#[test]
fn the_cutoff_hides_everything_signed_after_it() {
    let dir = tempfile::tempdir().unwrap();
    write_run(dir.path(), &slots(1..=70), 64);
    write_status(dir.path(), "ready");
    let w = worker(dir.path(), false);
    w.recover().unwrap();
    assert_eq!(w.set_cutoff(71).unwrap_err().0, StatusCode::CONFLICT);
    // Before the anchor, which the checkpoint port serves regardless.
    assert_eq!(w.set_cutoff(63).unwrap_err().0, StatusCode::CONFLICT);
    assert_eq!(w.set_cutoff(66).unwrap(), 66);
    assert_eq!(w.set_cutoff(66).unwrap(), 66);
    assert_eq!(w.set_cutoff(67).unwrap_err().0, StatusCode::CONFLICT);
    assert!(w.slot_file("blocks", 66, "ssz").is_ok());
    assert_eq!(
        w.slot_file("blocks", 67, "ssz").unwrap_err().0,
        StatusCode::GONE
    );
    assert!(w.interchange(Some(66)).is_ok());
    assert_eq!(w.interchange(Some(67)).unwrap_err().0, StatusCode::CONFLICT);
    assert_eq!(w.interchange(None).unwrap_err().0, StatusCode::CONFLICT);
    // A restart restores it.
    let w = worker(dir.path(), false);
    w.recover().unwrap();
    assert_eq!(w.cutoff(), Some(66));
    assert_eq!(
        w.slot_file("envelopes", 70, "ssz").unwrap_err().0,
        StatusCode::GONE
    );
    // An unreadable record fails the start instead of silently dropping the handover.
    std::fs::write(dir.path().join("cutoff"), b"6\0").unwrap();
    assert!(
        Worker::new(
            config(dir.path(), false),
            ChainSpec::mainnet(),
            32,
            0,
            beacon::NetworkFiles::empty(),
        )
        .is_err()
    );
}

async fn get(worker: Arc<Worker>, path: &str) -> StatusCode {
    api::router::<MainnetEthSpec>(worker)
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn api_status_codes() {
    let dir = tempfile::tempdir().unwrap();
    // Generating, with slots up to 32 complete.
    write_run(dir.path(), &[1, 2, 4, 32, 40], 32);
    std::fs::write(
        dir.path().join("run/progress.json"),
        br#"{"head_slot": 32, "finalized_epoch": 0, "finalized_root": "0x00", "finalized_slot": 0}"#,
    )
    .unwrap();
    let w = Arc::new(worker(dir.path(), true));
    assert_eq!(get(w.clone(), "/v1/blocks/2").await, StatusCode::OK);
    assert_eq!(get(w.clone(), "/v1/blocks/3").await, StatusCode::NOT_FOUND);
    assert_eq!(
        get(w.clone(), "/v1/blocks/40").await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        get(w.clone(), "/v1/manifest").await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(get(w.clone(), "/v1/status").await, StatusCode::OK);

    let dir = tempfile::tempdir().unwrap();
    write_run(dir.path(), &slots(1..=70), 64);
    write_status(dir.path(), "ready");
    let w = Arc::new(worker(dir.path(), true));
    w.recover().unwrap();
    w.prune(10, false).unwrap();
    assert_eq!(get(w.clone(), "/v1/blocks/9").await, StatusCode::GONE);
    assert_eq!(get(w.clone(), "/v1/payloads/10").await, StatusCode::OK);
    assert_eq!(get(w.clone(), "/v1/manifest").await, StatusCode::OK);
    assert_eq!(
        get(w.clone(), "/v1/interchange?through_slot=nope").await,
        StatusCode::BAD_REQUEST
    );

    let dir = tempfile::tempdir().unwrap();
    write_status(dir.path(), "failed");
    let w = Arc::new(worker(dir.path(), true));
    assert_eq!(get(w.clone(), "/v1/blocks/1").await, StatusCode::CONFLICT);
    assert_eq!(get(w.clone(), "/v1/summary").await, StatusCode::CONFLICT);
}

#[test]
fn an_interrupted_prune_finishes_removing_on_the_next_request() {
    let dir = tempfile::tempdir().unwrap();
    write_run(dir.path(), &slots(1..=70), 64);
    write_status(dir.path(), "ready");
    // The boundary was saved, but the worker stopped before removing the files below it.
    std::fs::write(
        dir.path().join("pruned.json"),
        br#"{"before": 32, "payloads_before": 32}"#,
    )
    .unwrap();
    let w = worker(dir.path(), true);
    w.recover().unwrap();
    assert!(dir.path().join("run/blocks/10.ssz").exists());
    assert_eq!(w.prune(20, false).unwrap().before, 32);
    assert!(!dir.path().join("run/blocks/10.ssz").exists());
    assert!(!dir.path().join("run/payloads/31.json").exists());
    assert!(dir.path().join("run/blocks/32.ssz").exists());
}

#[test]
fn a_failed_run_serves_no_slot_files() {
    let dir = tempfile::tempdir().unwrap();
    write_run(dir.path(), &slots(1..=70), 64);
    write_status(dir.path(), "failed");
    let w = worker(dir.path(), false);
    w.recover().unwrap();
    assert_eq!(
        w.slot_file("blocks", 1, "ssz").unwrap_err().0,
        StatusCode::CONFLICT
    );
}
