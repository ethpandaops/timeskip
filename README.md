<p align="center">
  <img src="assets/logo.svg" width="112" alt="timeskip logo">
</p>

<h1 align="center">timeskip</h1>

<p align="center">Start Ethereum devnets already finalized.</p>

<p align="center">Built on <a href="https://github.com/sigp/lighthouse">Lighthouse</a> ❤️</p>

---

## How it works

A new devnet takes about 26 minutes to finalize. timeskip sets `genesis_time` far enough back that the chain would be finalized by now, past any fork epoch you asked for. Then it generates every slot since genesis, in seconds: a block per slot, signed attestations and sync messages, payloads executed on a real execution client. The clients load that history and validators start at the current slot, with slashing protection for everything timeskip signed.

## Quick start

```yaml
participants:
  - el_type: geth
    cl_type: lighthouse
    supernode: true
  - el_type: geth
    cl_type: teku
fast_forward:
  enabled: true
```

```sh
kurtosis run github.com/ethpandaops/ethereum-package --args-file config.yaml
```

Nodes reach the finalized head 40 to 90 seconds later. Not in an ethereum-package release yet.

| Key | Default | |
|---|---|---|
| `enabled` | `false` | |
| `until` | `finalized` at the last fork | `activated`, `justified`, `finalized`, a fork name, or `{fork\|epoch, state}` |
| `history` | `checkpoint` | `checkpoint` sync or `full` block import |
| `image` | `ghcr.io/ethpandaops/timeskip:latest` | |
| `el_image` | `ghcr.io/paradigmxyz/reth:latest` | private EL building the payloads |

## CLI

```sh
export TIMESKIP_MNEMONIC="<genesis validator mnemonic>"
timeskip \
  --testnet-dir ./network-configs \
  --validator-count 128 \
  --engine-url http://127.0.0.1:8551 \
  --jwt-secret ./jwt.hex \
  --until-finalized-epoch 2 \
  --output-dir ./out
```

Use a fresh, peerless EL on the same genesis and JWT. Gloas needs `engine_forkchoiceUpdatedV4`, `engine_getPayloadV6` and `engine_newPayloadV5` (reth 2.8.0 works).

| Flag | |
|---|---|
| `--testnet-dir` | `config.yaml` and `genesis.ssz` |
| `--mnemonic` | or `TIMESKIP_MNEMONIC` |
| `--validator-count` | must match genesis |
| `--engine-url`, `--jwt-secret` | the EL |
| `--output-dir` | see [Output](#output) |
| `--until-slot`, `--until-finalized-epoch` | stop condition (default: wall clock) |
| `--ahead-slots` | run ahead, to publish at slot time |
| `--max-slot` | hard cap, e.g. before a live fork |
| `--signing` | `summed` (default) or `harness`: 14x slower, same output |
| `--fee-recipient`, `--graffiti` | set on every block |
| `--no-json` | skip `.json` copies |
| `--split-slot`, `--proposers`, `--attesters` | from that slot on, only these validators propose and attest; see [Splits](#splits) |
| `--expect-prefix-finality` | fail unless the head stays finalized before the split |
| `--attester-history` | per-slot attester records kept for earlier watermark cuts (default 256) |
| `--load-gas-per-block`, `--load-rpc-url` | storage-writing transactions per block from genesis-funded accounts; see [Load](#load) |
| `--load-from-slot`, `--load-tx-gas`, `--load-senders` | first loaded slot (default 1, or the split slot), gas per transaction, senders |

Logging follows `RUST_LOG`.

## Splits

For deep-reorg tests, run timeskip twice with identical flags except `--proposers`/`--attesters`, each against its own fresh EL. Before `--split-slot` both runs produce the same chain; from it on, each set builds its own branch. Slots whose proposer is outside the set stay empty, but their committees still attest. `summary.json` gains `split`: the last common block and EL block, the prefix checkpoints, and the branch's block count. Pass `--expect-prefix-finality` to the minority run.

## Worker and tools

`timeskip serve --config worker.yaml` runs one generation as a service: one worker per builder EL. It generates as it starts, validates the run, then serves it.

```yaml
testnet_dir: /network-configs
validator_count: 384
engine_url: http://builder-el:8551
jwt_secret: /jwt/jwtsecret
data_dir: /data
stop: {ahead_slots: 37}          # or until_slot, until_finalized_epoch; max_slot caps a wall-clock stop
expect: {finalized_epoch: 20}    # head_slot, justified_epoch, finalized_epoch: checked before ready
split: {slot: 192, proposers: "0-287", expect_prefix_finality: false}
attester_history: 700            # at least the slots generated past the wall clock plus an epoch
prune: true                      # allow POST /v1/prune
load: {rpc_url: http://builder-el:8545, gas_per_block: 30000000}
api_port: 5000
beacon_port: 5052
```

The mnemonic comes from `TIMESKIP_MNEMONIC`. Every other generator option takes the command line's default.

API port, all paths fixed:

| | |
|---|---|
| `GET /v1/status` | `generating`, `ready` or `failed` (written only after validation; a restart mid-generation is `failed`), progress, anchor, cutoff, slot timing |
| `GET /v1/summary`, `GET /v1/manifest` | `summary.json`; every block's slot, root, fork and envelope flag plus the anchor |
| `GET /v1/blocks/{slot}`, `/v1/envelopes/{slot}` | SSZ, or `{version, data}` JSON with `Accept: application/json` |
| `GET /v1/payloads/{slot}` | the `engine_newPayload` request |
| `GET /v1/interchange?through_slot=N\|tip` | EIP-3076 watermark for a handover after slot N; needs an epoch of kept attester records before N |
| `POST /v1/cutoff?slot=N` | records the handover slot (at or after the anchor): nothing signed after it (blocks, envelopes, payloads, watermarks) is served again; the record survives restarts and an unreadable one stops the worker |
| `POST /v1/prune?before_slot=N[&payloads_only=true]` | opt-in; deletes files before the finalized checkpoint block's slot while generating, before the anchor once ready, or payloads up to the end; 403 when disabled, 409 past the limit |

Slot files answer 404 for an empty slot, 410 once pruned or after the cutoff, 503 before they are generated and 409 for a failed run. The beacon port serves the anchor as a checkpoint beacon API at its root (finalized state, block and envelope, genesis, spec), since Prysm drops path prefixes.

Tools that read from a worker, in the same image; results go to stdout as JSON, logs to stderr:

- `timeskip feed-engine --worker URL --jwt-secret FILE [--prune] name=http://el:8551 ...` feeds ELs up to the anchor while the run generates, ending at the anchor payload. With `--prune`, a worker that refuses (403/409) fails the command.
- `timeskip replay-beacon --worker URL [--from anchor] [--until wall|tip|N] name=http://beacon:5052[@http://el:8545] ...` publishes blocks and envelopes in a burst; with `--slot-time` at slot times, and with `--handover-lead-slots L --out FILE` it picks the handover slot once every node holds the current block, records it with `POST /v1/cutoff`, and writes `{status, handover_slot, vc_start_at, ...}` (`selected`, then `delivered` or `failed`). A restart keeps a recorded cutoff and resumes from the lowest node head, publishing that slot's envelope if it is missing. `--caught-up-timeout` (default 240 s) bounds the wait before the handover; any failure, even before publishing starts, writes `{"status": "failed", "error"}` to `--out`.
- `timeskip interchange merge [--out FILE] FILE|URL ...` takes each key's maximum across interchanges for the same chain.

## Load

`--load-gas-per-block` tops the builder EL's pool up before each block with calls to a small contract that writes the block number to a given number of storage slots (slots `1..2^20`, created first, then rewritten; the count per call comes from `eth_estimateGas`, re-estimated every 32 blocks), so blocks carry real state diffs without unbounded growth. The transaction count per block rounds down, so blocks use at most `--load-gas-per-block` and a target at half the gas limit does not raise the base fee. After about 230 loaded blocks of ~100M gas the 2^20 keys are all created and further writes rewrite them. The summary's `load` section reports the gas the blocks really used and how many carried load. Senders are the genesis-funded accounts `m/44'/60'/0'/0/i` of the mnemonic, so nothing is funded on chain; nothing is sent before `--load-from-slot`, so a split's prefix is the same on every run.

## Output

```
out/
  blocks/<slot>.ssz       signed blocks (+ .json)
  envelopes/<slot>.ssz    Gloas payload envelopes (+ .json)
  payloads/<slot>.json    engine_newPayload request
  anchor/                 finalized checkpoint: block, state, envelope, anchor.json
  interchange.json        EIP-3076 slashing protection, one record per key
  attesters.json          the last --attester-history slots' attesters, for an earlier interchange cut
  forkchoice.json         final engine_forkchoiceUpdated request
  manifest.json           per-block metadata
  summary.json            head, finality, EL hashes, watermarks, timings
  progress.json           rewritten each epoch
```

Post `blocks/` (and `envelopes/`) to beacon nodes in slot order, or start them from `anchor/` and feed their ELs `payloads/` up to it. Validators import `interchange.json` before starting.

## Forks

Fulu and Gloas, from genesis or a later epoch, `mainnet` preset. Tested with Lighthouse, Prysm, Teku, Nimbus, Lodestar and Grandine. Untested: `minimal`, Electra payload export. Nothing older.

## Images

[`ghcr.io/ethpandaops/timeskip`](https://github.com/ethpandaops/timeskip/pkgs/container/timeskip): `linux/amd64` and `linux/arm64`, entrypoint `timeskip`, with `python3` for ethereum-package's Grandine keymanager import.

- `latest`, `<sha7>`: master, against Lighthouse `unstable`
- `<ref>-<sha7>`: manual build against another Lighthouse ref
- `<version>`: release

## Building

Overlaid onto a Lighthouse checkout for its workspace patches. Needs stable Rust, `cmake`, `clang`.

```sh
./scripts/build.sh                                 # clone sigp/lighthouse@unstable
./scripts/build.sh --ref <ref>                     # another Lighthouse ref
./scripts/build.sh --lighthouse-dir ../lighthouse  # existing checkout, modified
./scripts/build.sh --prepare-only                  # overlay only
docker build --build-arg LIGHTHOUSE_REF=unstable -t timeskip .
```

Binary: `lighthouse/target/release/timeskip`. Edit `timeskip/`; each build re-copies it. `patches/`: optional Lighthouse speedups, skipped if they don't apply. CI builds against `unstable` per PR and daily.

## Limitations

- No blobs; transactions only with `--load-gas-per-block`.
- Only the EL that built a payload checks it. Gloas without the EIP-8282 genesis contracts: reth 2.8.0 accepts, geth rejects.
- The final head's duties are left to the live validators.
- Gloas at genesis: slot 1 builds on an empty parent payload. Undefined in the spec; all six clients accept it.
- Keep forks out of generated history (`until`): Lighthouse and Grandine re-gossip API-received pre-fork blocks on the post-fork topic; Prysm bans them.

Package workarounds:

- Teku: no gossip after API-only import; restart its beacon node.
- Prysm: out-of-order forkchoice updates after envelopes; wait for its EL head.
- Grandine 3.0.0: one payload behind under Gloas; `/eth/v4/validator/blocks` is GET only.

## License

[GPL-3.0](LICENSE). Built on [Lighthouse](https://github.com/sigp/lighthouse) (Apache-2.0).
