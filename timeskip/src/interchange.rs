//! EIP-3076 slashing-protection watermarks for a validator handover: one run's watermark at a cutoff slot
//! (served by the worker) and the per-key maximum across several interchanges (`timeskip interchange merge`).

use std::collections::HashMap;

use anyhow::{Result, bail, ensure};
use eip_3076::{Interchange, InterchangeData, SignedAttestation, SignedBlock};
use types::{Epoch, Slot};

use crate::run_files::{Block, SlotAttesters};

/// The watermark for a handover after the generated history was published through `through_slot`: each
/// key's last generated block at or before it, and its last attestation from a slot before it.
///
/// `tip` is the run's own interchange at its last slot. `truncated_from` is the slot of the oldest per-slot
/// attester record when older ones were dropped. A cutoff needs at least one epoch of retained records before
/// it. A key with no attestation in the retained records before the cutoff keeps its tip attestation: it is
/// never lower than the true one, so it is safe, and at worst the key skips attestations until that target
/// epoch passes.
pub fn through_slot(
    tip: &Interchange,
    last_slot: u64,
    manifest: &[Block],
    attesters: &[SlotAttesters],
    through_slot: u64,
    truncated_from: Option<u64>,
    slots_per_epoch: u64,
) -> Result<Interchange> {
    if let Some(first) = truncated_from
        && through_slot < first + slots_per_epoch
        && through_slot < last_slot
    {
        bail!(
            "cutoff slot {through_slot} is too early: attester records are kept from slot {first} only, and a cutoff needs one epoch of them before it (raise attester_history)"
        );
    }
    if through_slot >= last_slot {
        return Ok(tip.clone());
    }

    let mut blocks: HashMap<usize, u64> = HashMap::new();
    for block in manifest.iter().filter(|block| block.slot <= through_slot) {
        let mark = blocks.entry(block.proposer_index as usize).or_default();
        *mark = (*mark).max(block.slot);
    }
    let mut attestations: HashMap<usize, (u64, u64)> = HashMap::new();
    for record in attesters.iter().filter(|r| r.slot < through_slot) {
        for &index in &record.validators {
            let newer = attestations
                .get(&index)
                .is_none_or(|&(_, target)| record.target > target);
            if newer {
                attestations.insert(index, (record.source, record.target));
            }
        }
    }

    let data = tip
        .data
        .iter()
        .enumerate()
        .map(|(index, key)| InterchangeData {
            pubkey: key.pubkey,
            signed_blocks: blocks
                .get(&index)
                .map(|&slot| SignedBlock {
                    slot: Slot::new(slot),
                    signing_root: None,
                })
                .into_iter()
                .collect(),
            signed_attestations: match attestations.get(&index) {
                Some(&(source, target)) => vec![SignedAttestation {
                    source_epoch: Epoch::new(source),
                    target_epoch: Epoch::new(target),
                    signing_root: None,
                }],
                None => key.signed_attestations.clone(),
            },
        })
        .collect();
    Ok(Interchange {
        metadata: tip.metadata.clone(),
        data,
    })
}

/// Per-key maximum block slot and attestation source and target across interchanges for the same chain,
/// in the minimal EIP-3076 form slashing protection treats as lower bounds. Keys keep the order they first
/// appear in.
pub fn merge(interchanges: &[Interchange]) -> Result<Interchange> {
    let Some(first) = interchanges.first() else {
        bail!("nothing to merge");
    };
    for other in &interchanges[1..] {
        ensure!(
            other.metadata.genesis_validators_root == first.metadata.genesis_validators_root,
            "interchanges are for different chains: genesis validators root {:?} vs {:?}",
            first.metadata.genesis_validators_root,
            other.metadata.genesis_validators_root
        );
    }
    let all = Interchange {
        metadata: first.metadata.clone(),
        data: interchanges
            .iter()
            .flat_map(|interchange| interchange.data.iter().cloned())
            .collect(),
    };
    let mut minified = all
        .minify()
        .map_err(|e| anyhow::anyhow!("merging interchanges: {e:?}"))?;
    let mut order = HashMap::new();
    for key in &all.data {
        let next = order.len();
        order.entry(key.pubkey).or_insert(next);
    }
    minified.data.sort_by_key(|key| order[&key.pubkey]);
    Ok(minified)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bls::{FixedBytesExtended, PublicKeyBytes};
    use eip_3076::InterchangeMetadata;
    use types::{ExecutionBlockHash, Hash256};

    fn pubkey(n: u8) -> PublicKeyBytes {
        let mut bytes = [0u8; 48];
        bytes[0] = n;
        PublicKeyBytes::deserialize(&bytes).expect("any 48 bytes are a PublicKeyBytes")
    }

    fn key(n: u8, block: Option<u64>, attestation: Option<(u64, u64)>) -> InterchangeData {
        InterchangeData {
            pubkey: pubkey(n),
            signed_blocks: block
                .map(|slot| SignedBlock {
                    slot: Slot::new(slot),
                    signing_root: None,
                })
                .into_iter()
                .collect(),
            signed_attestations: attestation
                .map(|(source, target)| SignedAttestation {
                    source_epoch: Epoch::new(source),
                    target_epoch: Epoch::new(target),
                    signing_root: None,
                })
                .into_iter()
                .collect(),
        }
    }

    fn interchange(root: u64, data: Vec<InterchangeData>) -> Interchange {
        Interchange {
            metadata: InterchangeMetadata {
                interchange_format_version: 5,
                genesis_validators_root: Hash256::from_low_u64_be(root),
            },
            data,
        }
    }

    fn block(slot: u64, proposer_index: u64) -> Block {
        Block {
            slot,
            root: Hash256::from_low_u64_be(slot),
            parent_root: Hash256::ZERO,
            version: "gloas".into(),
            el_block_hash: ExecutionBlockHash::zero(),
            el_block_number: slot,
            proposer_index,
            ssz_bytes: 1,
            envelope_ssz_bytes: Some(1),
        }
    }

    fn record(slot: u64, source: u64, target: u64, validators: &[usize]) -> SlotAttesters {
        SlotAttesters {
            slot,
            source,
            target,
            validators: validators.to_vec(),
        }
    }

    #[test]
    fn merge_takes_each_keys_maximum_from_either_side() {
        // Key 1's block maximum is on the left and its attestation maximum on the right; the source and
        // target maxima come from different records, as the minimal form allows.
        let a = interchange(
            7,
            vec![key(1, Some(90), Some((3, 4))), key(2, None, Some((5, 6)))],
        );
        let b = interchange(
            7,
            vec![
                key(2, Some(40), Some((2, 9))),
                key(1, Some(20), Some((4, 5))),
                key(3, Some(1), None),
            ],
        );
        let merged = merge(&[a, b]).expect("same chain");
        assert_eq!(
            merged.data,
            vec![
                key(1, Some(90), Some((4, 5))),
                key(2, Some(40), Some((5, 9))),
                key(3, Some(1), None),
            ]
        );
        assert_eq!(
            merged.metadata.genesis_validators_root,
            Hash256::from_low_u64_be(7)
        );
    }

    #[test]
    fn merge_rejects_interchanges_for_different_chains() {
        let a = interchange(7, vec![key(1, Some(1), None)]);
        let b = interchange(8, vec![key(1, Some(2), None)]);
        let error = merge(&[a, b]).expect_err("different genesis validators roots");
        assert!(error.to_string().contains("different chains"), "{error}");
    }

    #[test]
    fn cutoff_uses_blocks_through_it_and_attestations_before_it() {
        let tip = interchange(
            1,
            vec![
                key(0, Some(12), Some((1, 3))),
                key(1, Some(11), Some((1, 3))),
                key(2, None, Some((0, 1))),
            ],
        );
        let manifest = vec![block(9, 0), block(10, 1), block(11, 1), block(12, 0)];
        let attesters = vec![
            record(9, 1, 2, &[0, 1]),
            // An attestation at the cutoff slot is the validator client's to sign, so it is left out.
            record(10, 1, 2, &[1]),
            record(11, 1, 3, &[0, 1]),
        ];
        let at = through_slot(&tip, 12, &manifest, &attesters, 10, None, 8).expect("within range");
        assert_eq!(
            at.data,
            vec![
                key(0, Some(9), Some((1, 2))),
                key(1, Some(10), Some((1, 2))),
                // No record before the cutoff: the tip attestation stays, which is never too low.
                key(2, None, Some((0, 1))),
            ]
        );
    }

    #[test]
    fn cutoff_at_or_past_the_tip_is_the_tip_watermark() {
        let tip = interchange(1, vec![key(0, Some(12), Some((1, 3)))]);
        let manifest = vec![block(12, 0)];
        let attesters = vec![record(11, 1, 2, &[0])];
        for cutoff in [12, 40] {
            let at =
                through_slot(&tip, 12, &manifest, &attesters, cutoff, Some(11), 8).expect("tip");
            assert_eq!(at, tip);
        }
    }

    #[test]
    fn cutoff_needs_an_epoch_of_kept_attester_records_before_it() {
        let tip = interchange(1, vec![key(0, Some(1000), Some((30, 31)))]);
        let manifest = vec![block(1000, 0)];
        let records = vec![record(900, 29, 30, &[0])];
        // Records start at slot 900; with 32-slot epochs the earliest cutoff is 932.
        assert!(through_slot(&tip, 1000, &manifest, &records, 932, Some(900), 32).is_ok());
        let error = through_slot(&tip, 1000, &manifest, &records, 931, Some(900), 32)
            .expect_err("too early");
        assert!(error.to_string().contains("too early"), "{error}");
        // Nothing was dropped: any cutoff works, however far back.
        assert!(through_slot(&tip, 1000, &manifest, &records, 10, None, 32).is_ok());
    }
}
