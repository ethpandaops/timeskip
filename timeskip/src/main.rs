mod cli;
mod client;
mod engine_export;
mod feed;
mod generator;
mod interchange;
mod keys;
mod load;
mod network;
mod output;
mod replay;
mod run_files;
mod signing;
mod timing;
mod watermark;
mod worker;

use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::process::ExitCode;
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use serde::Serialize;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;
use types::{EthSpec, Hash256, MainnetEthSpec, MinimalEthSpec, Slot};

use crate::cli::{Cli, InterchangeCommand, TOOLS, Tool, Tools};
use crate::generator::{ChainTip, Generator, GeneratorConfig, Split};
use crate::timing::{EngineCalls, PhaseSummary};
use crate::watermark::WatermarkSummary;

#[derive(Debug, Serialize)]
struct Summary {
    genesis: GenesisInfo,
    genesis_block_root: Hash256,
    validator_count: usize,
    signing: &'static str,
    first_slot: Option<u64>,
    last_slot: Option<u64>,
    blocks: usize,
    envelopes: usize,
    first_gloas_slot: Option<u64>,
    missed_slots: Vec<u64>,
    #[serde(flatten)]
    tip: ChainTip,
    wall_clock_slot_at_end: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    load: Option<load::LoadSummary>,
    watermarks: WatermarkSummary,
    timings: Timings,
}

#[derive(Debug, Serialize)]
struct GenesisInfo {
    genesis_time: String,
    genesis_validators_root: Hash256,
}

#[derive(Debug, Serialize)]
struct Timings {
    startup_ms: BTreeMap<&'static str, f64>,
    generation_ms: f64,
    finish_ms: f64,
    total_ms: f64,
    slots_per_second: f64,
    phases: BTreeMap<String, PhaseSummary>,
    engine_calls: EngineCalls,
}

#[tokio::main]
async fn main() -> ExitCode {
    let tool = std::env::args()
        .nth(1)
        .is_some_and(|first| TOOLS.contains(&first.as_str()));
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("timeskip=info,warn"));
    if tool {
        // The tools print their results on stdout; logs go to stderr.
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_target(false)
            .with_ansi(std::io::stderr().is_terminal())
            .with_writer(std::io::stderr)
            .init();
        // As a container's PID 1, nothing ends the process on SIGTERM unless it says so.
        tokio::spawn(async {
            if let Ok(mut term) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            {
                term.recv().await;
                std::process::exit(143);
            }
        });
    } else {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_target(false)
            .with_ansi(std::io::stdout().is_terminal())
            .init();
    }

    let result = if tool {
        run_tool(Tools::parse().command).await
    } else {
        run(Cli::parse()).await
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            error!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run_tool(tool: Tool) -> Result<()> {
    match tool {
        Tool::Serve { config } => worker::serve(&config).await,
        Tool::FeedEngine(args) => feed::feed_engine(args).await,
        Tool::ReplayBeacon(args) => replay::replay_beacon(args).await,
        Tool::Interchange(InterchangeCommand::Merge { out, inputs }) => {
            let mut interchanges = vec![];
            for input in &inputs {
                let bytes = client::fetch(input).await?;
                interchanges.push(
                    serde_json::from_slice(&bytes)
                        .with_context(|| format!("parsing the interchange from {input}"))?,
                );
            }
            let merged = interchange::merge(&interchanges)?;
            let json = serde_json::to_vec(&merged)?;
            match out {
                Some(path) => run_files::write_atomic(&path, &json)?,
                None => println!("{}", String::from_utf8_lossy(&json)),
            }
            Ok(())
        }
    }
}

async fn run(cli: Cli) -> Result<()> {
    match network::preset(&cli.testnet_dir)?.as_str() {
        "mainnet" => generate::<MainnetEthSpec>(cli).await,
        "minimal" => generate::<MinimalEthSpec>(cli).await,
        other => bail!("unsupported preset {other}"),
    }
}

fn millis(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1e3
}

async fn generate<E: EthSpec>(cli: Cli) -> Result<()> {
    ensure!(
        cli.attester_history > 0,
        "--attester-history must keep at least one slot of attester records"
    );
    if let (Some(from), Some(split)) = (cli.load_from_slot, cli.split_slot) {
        ensure!(
            from >= split,
            "--load-from-slot {from} is before --split-slot {split}: the prefix shared with the other run must carry no load"
        );
    }
    let run_started = Instant::now();
    let mut startup_ms = BTreeMap::new();

    let started = Instant::now();
    let network = network::load::<E>(&cli.testnet_dir)?;
    startup_ms.insert("load_network", millis(started));

    let started = Instant::now();
    let keypairs = keys::derive_keypairs(&cli.mnemonic, cli.validator_count)?;
    keys::verify_against_genesis(&keypairs, &network.genesis_state)?;
    startup_ms.insert("derive_keys", millis(started));
    info!(
        validators = keypairs.len(),
        "Derived keys match the genesis validators"
    );

    let split = match (cli.split_slot, &cli.proposers) {
        (Some(slot), Some(proposers)) => {
            let attesters = cli.attesters.as_ref().unwrap_or(proposers);
            for ranges in [proposers, attesters] {
                if let Some(&(_, last)) = ranges.0.iter().max_by_key(|(_, last)| *last)
                    && last >= cli.validator_count
                {
                    bail!(
                        "validator index {last} is out of range ({} validators)",
                        cli.validator_count
                    );
                }
            }
            // The branches fork from a generated prefix block, so slot 1 at least must precede the split.
            if slot < 2 {
                bail!("--split-slot must be 2 or later, after at least one prefix block");
            }
            Some(Split {
                slot: Slot::new(slot),
                proposers: proposers.mask(cli.validator_count),
                attesters: attesters.mask(cli.validator_count),
            })
        }
        _ => None,
    };

    let started = Instant::now();
    let mut generator = Generator::new(
        network.spec,
        network.genesis_state,
        keypairs,
        GeneratorConfig {
            engine_url: cli.engine_url.clone(),
            jwt_secret: cli.jwt_secret.clone(),
            fee_recipient: cli.fee_recipient,
            graffiti: cli.graffiti.clone().into(),
            signing: cli.signing,
            output_dir: cli.output_dir.clone(),
            write_json: !cli.no_json,
            split,
            ahead_slots: cli.ahead_slots,
            attester_history: cli.attester_history,
        },
    )?;
    startup_ms.insert("build_harness", millis(started));
    if cli.load_gas_per_block > 0
        && let Some(rpc_url) = &cli.load_rpc_url
    {
        generator.load = Some(
            load::Load::new(
                load::LoadConfig {
                    rpc_url: rpc_url.clone(),
                    from_slot: Slot::new(cli.load_from_slot.or(cli.split_slot).unwrap_or(1)),
                    gas_per_block: cli.load_gas_per_block,
                    tx_gas: cli.load_tx_gas,
                    senders: cli.load_senders,
                },
                &cli.mnemonic,
            )
            .await?,
        );
    }
    info!(
        genesis_time = generator.genesis_time(),
        genesis_block_root = ?generator.genesis_block_root(),
        signing = cli.signing.as_str(),
        "Harness ready"
    );

    let engine_before = EngineCalls::snapshot();
    let started = Instant::now();
    generator.run(cli.stop_condition()).await?;
    let generation_ms = millis(started);

    let started = Instant::now();
    let tip = generator.finish().await?;
    let finish_ms = millis(started);
    let engine_calls = EngineCalls::snapshot().since(&engine_before);

    let manifest = generator.output().manifest();
    let first_slot = manifest.first().map(|entry| entry.slot);
    let last_slot = manifest.last().map(|entry| entry.slot);
    let produced: std::collections::HashSet<u64> =
        manifest.iter().map(|entry| entry.slot).collect();
    let missed_slots = match last_slot {
        Some(last) => (1..=last).filter(|slot| !produced.contains(slot)).collect(),
        None => vec![],
    };

    let interchange = generator
        .watermarks()
        .to_interchange(&generator.pubkeys(), generator.genesis_validators_root());
    let summary = Summary {
        genesis: GenesisInfo {
            genesis_time: generator.genesis_time().to_string(),
            genesis_validators_root: generator.genesis_validators_root(),
        },
        genesis_block_root: generator.genesis_block_root(),
        validator_count: cli.validator_count,
        signing: cli.signing.as_str(),
        first_slot,
        last_slot,
        blocks: manifest.len(),
        envelopes: manifest
            .iter()
            .filter(|entry| entry.envelope_ssz_bytes.is_some())
            .count(),
        first_gloas_slot: manifest
            .iter()
            .find(|entry| entry.version.gloas_enabled())
            .map(|entry| entry.slot),
        missed_slots,
        tip,
        wall_clock_slot_at_end: generator.wall_clock_slot().ok().map(|slot| slot.as_u64()),
        load: generator.load.as_ref().map(|load| load.summary().clone()),
        watermarks: generator.watermarks().summary(),
        timings: Timings {
            startup_ms,
            generation_ms,
            finish_ms,
            total_ms: millis(run_started),
            slots_per_second: manifest.len() as f64 / (generation_ms / 1e3),
            phases: generator.timings().summary(),
            engine_calls,
        },
    };

    let output = generator.output();
    output.write_manifest()?;
    output.write_json_file("interchange.json", &interchange)?;
    output.write_json_file("attesters.json", generator.watermarks().slot_attesters())?;
    output.write_json_file("summary.json", &summary)?;
    print_report(&summary);
    if cli.expect_prefix_finality
        && let Some(split) = &summary.tip.split
        && !split.finalized_in_prefix
    {
        bail!(
            "the branch finalized past the prefix: finalized checkpoint {:?} is from slot {} or later",
            summary.tip.finality_checkpoints.finalized,
            split.split_slot
        );
    }
    Ok(())
}

fn print_report(summary: &Summary) {
    let tip = &summary.tip;
    let checkpoints = &tip.finality_checkpoints;
    let timings = &summary.timings;
    println!(
        "timeskip: {} blocks, {} envelopes (slots {:?}..{:?}, Gloas from {:?}) in {:.0} ms, {:.1} slots/s, signing={}",
        summary.blocks,
        summary.envelopes,
        summary.first_slot,
        summary.last_slot,
        summary.first_gloas_slot,
        timings.generation_ms,
        timings.slots_per_second,
        summary.signing
    );
    println!(
        "head slot {} root {:?}; justified {} finalized {} ({:?}); EL #{} {:?} confirmed={}",
        tip.head_slot,
        tip.head_root,
        checkpoints.current_justified.epoch,
        checkpoints.finalized.epoch,
        checkpoints.finalized.root,
        tip.el_head.number,
        tip.el_head.hash,
        tip.el_head.confirmed_by_engine
    );
    if let Some(split) = &tip.split {
        println!(
            "split at slot {}: last common block slot {} {:?}, EL #{} {:?}; prefix finalized {} justified {}; {} branch blocks from slot {:?}; finalized in prefix: {}",
            split.split_slot,
            split.last_common_slot,
            split.last_common_root,
            split.last_common_el_block_number,
            split.last_common_el_block_hash,
            split.prefix_finalized.epoch,
            split.prefix_justified.epoch,
            split.branch_blocks,
            split.branch_first_slot,
            split.finalized_in_prefix
        );
    }
    match &tip.anchor {
        Some(anchor) => println!(
            "anchor slot {} root {:?} state {:?}; EL #{} {:?}",
            anchor.slot,
            anchor.block_root,
            anchor.state_root,
            anchor.el_block_number,
            anchor.el_block_hash
        ),
        None => println!("no anchor written"),
    }
    println!(
        "{:<12} {:>6} {:>10} {:>8} {:>8} {:>8} {:>8}",
        "phase", "count", "total_ms", "mean", "p50", "p90", "max"
    );
    for (phase, s) in &timings.phases {
        println!(
            "{:<12} {:>6} {:>10.1} {:>8.2} {:>8.2} {:>8.2} {:>8.2}",
            phase, s.count, s.total_ms, s.mean_ms, s.p50_ms, s.p90_ms, s.max_ms
        );
    }
    println!(
        "{:<24} {:>6} {:>10} {:>8}",
        "engine call", "count", "total_ms", "mean"
    );
    for (method, s) in &timings.engine_calls.methods {
        println!(
            "{:<24} {:>6} {:>10.1} {:>8.2}",
            method, s.count, s.total_ms, s.mean_ms
        );
    }
    println!(
        "startup {:?}; finish {:.0} ms; total {:.0} ms",
        timings.startup_ms, timings.finish_ms, timings.total_ms
    );
}
