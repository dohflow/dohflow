//! The epoch position of a key-changing epoch, and what a client checks against it
//! (`docs/architecture/vault-format.md` C.7 "Epoch position"; `personal-cfo-1cltt.6`, `C4b`).
//!
//! Pure decision logic: no storage, no transport, no keys. The caller supplies the positions it has
//! verified and the envelope it is looking at; the answers are the spec's rules and nothing else.
//!
//! * The **position** of an epoch is the log head `h` at which the compare-and-swap that installed it
//!   was accepted (`0` for the first epoch). The boundary is exact: an envelope with `seq <= h`
//!   belongs to the earlier epoch and one with `seq > h` to the new one ([`epoch_at`]).
//! * A client rejects with [`EpochPositionError::EpochRejected`] an envelope whose `key_epoch` is not
//!   the epoch in force at its `seq`: an older key after a key-changing epoch, or an epoch not yet
//!   installed at that position ([`check_envelope_epoch`]). An envelope accepted at `seq <= h` keeps
//!   its place.
//! * The position the service reports for an epoch record must equal the authenticated `base_seq` of
//!   that epoch's first snapshot, or the record is invalid ([`check_snapshot_position`]).
//! * An outbox entry sealed under an old epoch is re-encrypted under a new one only when the
//!   service's index shows **both** its `command_id` and its tag unknown ([`reencrypt_verdict`], F5).

use thiserror::Error;

use crate::accepted::{AcceptedRecord, PushDecision};

/// One verified epoch: its number and the log head at which it was installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpochAt {
    /// The key epoch (`1` is the genesis epoch).
    pub key_epoch: u64,
    /// The log head `h` at which the record that installed it was accepted; `0` for epoch `1`.
    pub position: u64,
}

/// Why a client refuses an epoch or an envelope's epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum EpochPositionError {
    /// The envelope's `key_epoch` is not the epoch in force at its `seq` (C.11 `EpochRejected`).
    #[error("the envelope's key epoch is not the epoch in force at its position")]
    EpochRejected,
    /// The epoch record's position is not the authenticated `base_seq` of its first snapshot, or the
    /// list of positions is not a chain (C.11 `EpochRecordInvalid`).
    #[error("the epoch record's position does not match its snapshot")]
    EpochRecordInvalid,
}

/// Whether `epochs` is a chain: it starts at epoch `1` at position `0`, each next epoch is the
/// previous plus one, and positions never go backwards (an epoch installed at the head the last one
/// was installed at has no envelopes of its own).
fn is_chain(epochs: &[EpochAt]) -> bool {
    match epochs.first() {
        Some(first) if first.key_epoch == 1 && first.position == 0 => {}
        _ => return false,
    }
    epochs.windows(2).all(|pair| {
        pair[0].key_epoch.checked_add(1) == Some(pair[1].key_epoch)
            && pair[0].position <= pair[1].position
    })
}

/// The epoch in force at `seq`: the newest epoch whose position is below `seq`. `seq <= h` is the
/// earlier epoch and `seq > h` the new one, exactly.
///
/// # Errors
/// [`EpochPositionError::EpochRecordInvalid`] if `epochs` is not a chain. `seq` `0` is not an
/// envelope position and is refused the same way.
pub fn epoch_at(epochs: &[EpochAt], seq: u64) -> Result<u64, EpochPositionError> {
    if !is_chain(epochs) || seq == 0 {
        return Err(EpochPositionError::EpochRecordInvalid);
    }
    Ok(epochs
        .iter()
        .rev()
        .find(|epoch| epoch.position < seq)
        .map_or(1, |epoch| epoch.key_epoch))
}

/// Check that an envelope at `seq` was sealed under the epoch in force there.
///
/// # Errors
/// [`EpochPositionError::EpochRejected`] when `key_epoch` is another epoch (older or not yet
/// installed); [`EpochPositionError::EpochRecordInvalid`] when `epochs` is not a chain.
pub fn check_envelope_epoch(
    epochs: &[EpochAt],
    seq: u64,
    key_epoch: u64,
) -> Result<(), EpochPositionError> {
    if epoch_at(epochs, seq)? == key_epoch {
        Ok(())
    } else {
        Err(EpochPositionError::EpochRejected)
    }
}

/// Check the position the service reports for a key-changing epoch record against the
/// authenticated `base_seq` of that epoch's first snapshot.
///
/// # Errors
/// [`EpochPositionError::EpochRecordInvalid`] on any difference.
pub const fn check_snapshot_position(
    reported_position: u64,
    snapshot_base_seq: u64,
) -> Result<(), EpochPositionError> {
    if reported_position == snapshot_base_seq {
        Ok(())
    } else {
        Err(EpochPositionError::EpochRecordInvalid)
    }
}

/// What a client does with an outbox entry sealed under an old epoch, given what the service's
/// index says about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReencryptVerdict {
    /// Both identities are unknown: the entry may be sealed again under the new epoch (a new seal,
    /// a new counter in the new context, seal-then-verify again).
    Reencrypt,
    /// The envelope is already accepted: bind the entry to this `seq` and result. It is never
    /// re-encrypted, even from a revoked device and even though its epoch is old.
    BindToAccepted {
        /// The sequence number the service assigned.
        seq: u64,
        /// The service's opaque result reference.
        result_ref: Option<Vec<u8>>,
    },
    /// One identity matches and the other does not, or the bound values differ.
    ProtocolFork,
}

/// F5: re-encrypt an old-epoch outbox entry only after the index shows both its `command_id` and its
/// tag unknown.
#[must_use]
pub fn reencrypt_verdict(decision: &PushDecision<'_>) -> ReencryptVerdict {
    match decision {
        PushDecision::Unknown => ReencryptVerdict::Reencrypt,
        PushDecision::Replay(AcceptedRecord {
            seq, result_ref, ..
        }) => ReencryptVerdict::BindToAccepted {
            seq: *seq,
            result_ref: result_ref.clone(),
        },
        PushDecision::ProtocolFork => ReencryptVerdict::ProtocolFork,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHAIN: [EpochAt; 3] = [
        EpochAt {
            key_epoch: 1,
            position: 0,
        },
        EpochAt {
            key_epoch: 2,
            position: 10,
        },
        EpochAt {
            key_epoch: 3,
            position: 25,
        },
    ];

    #[test]
    fn the_boundary_is_exact_at_h_and_at_h_plus_one() {
        assert_eq!(epoch_at(&CHAIN, 1).unwrap(), 1);
        assert_eq!(
            epoch_at(&CHAIN, 10).unwrap(),
            1,
            "seq == h is the old epoch"
        );
        assert_eq!(
            epoch_at(&CHAIN, 11).unwrap(),
            2,
            "seq == h + 1 is the new epoch"
        );
        assert_eq!(epoch_at(&CHAIN, 25).unwrap(), 2);
        assert_eq!(epoch_at(&CHAIN, 26).unwrap(), 3);
        assert_eq!(epoch_at(&CHAIN, u64::MAX).unwrap(), 3);
    }

    #[test]
    fn an_envelope_keeps_its_epoch_at_h_and_is_rejected_one_past_it() {
        // Sealed under the old epoch: accepted at h, rejected at h + 1.
        assert_eq!(check_envelope_epoch(&CHAIN, 10, 1), Ok(()));
        assert_eq!(
            check_envelope_epoch(&CHAIN, 11, 1),
            Err(EpochPositionError::EpochRejected)
        );
        // Sealed under the new epoch: not yet installed at h, in force at h + 1.
        assert_eq!(
            check_envelope_epoch(&CHAIN, 10, 2),
            Err(EpochPositionError::EpochRejected)
        );
        assert_eq!(check_envelope_epoch(&CHAIN, 11, 2), Ok(()));
        // An epoch that is not installed at all, and an older key long after.
        assert_eq!(
            check_envelope_epoch(&CHAIN, 30, 4),
            Err(EpochPositionError::EpochRejected)
        );
        assert_eq!(
            check_envelope_epoch(&CHAIN, 30, 1),
            Err(EpochPositionError::EpochRejected)
        );
    }

    #[test]
    fn two_epochs_at_one_head_leave_the_first_without_envelopes() {
        let chain = [
            EpochAt {
                key_epoch: 1,
                position: 0,
            },
            EpochAt {
                key_epoch: 2,
                position: 7,
            },
            EpochAt {
                key_epoch: 3,
                position: 7,
            },
        ];
        assert_eq!(epoch_at(&chain, 7).unwrap(), 1);
        assert_eq!(
            epoch_at(&chain, 8).unwrap(),
            3,
            "epoch 2 never held an envelope"
        );
    }

    #[test]
    fn a_list_that_is_not_a_chain_is_invalid() {
        let bad: [&[EpochAt]; 4] = [
            &[],
            &[EpochAt {
                key_epoch: 2,
                position: 0,
            }],
            &[
                EpochAt {
                    key_epoch: 1,
                    position: 0,
                },
                EpochAt {
                    key_epoch: 3,
                    position: 5,
                },
            ],
            &[
                EpochAt {
                    key_epoch: 1,
                    position: 0,
                },
                EpochAt {
                    key_epoch: 2,
                    position: 9,
                },
                EpochAt {
                    key_epoch: 3,
                    position: 4,
                },
            ],
        ];
        for epochs in bad {
            assert_eq!(
                epoch_at(epochs, 5),
                Err(EpochPositionError::EpochRecordInvalid)
            );
        }
        assert_eq!(
            epoch_at(&CHAIN, 0),
            Err(EpochPositionError::EpochRecordInvalid),
            "seq 0 is no envelope"
        );
    }

    #[test]
    fn the_reported_position_must_be_the_snapshots_base_seq() {
        assert_eq!(check_snapshot_position(10, 10), Ok(()));
        assert_eq!(
            check_snapshot_position(10, 11),
            Err(EpochPositionError::EpochRecordInvalid)
        );
        assert_eq!(
            check_snapshot_position(11, 10),
            Err(EpochPositionError::EpochRecordInvalid)
        );
    }

    #[test]
    fn an_old_epoch_entry_is_re_encrypted_only_when_both_identities_are_unknown() {
        assert_eq!(
            reencrypt_verdict(&PushDecision::Unknown),
            ReencryptVerdict::Reencrypt
        );
        assert_eq!(
            reencrypt_verdict(&PushDecision::ProtocolFork),
            ReencryptVerdict::ProtocolFork,
            "one known and one unknown is a fork, never a re-encryption"
        );
        let record = AcceptedRecord {
            vault_id: [1; 16],
            command_id: [2; 16],
            idempotency_key_tag: crate::header::IdempotencyKeyTag::from_derived([3; 32]),
            envelope_digest: [4; 32],
            metadata_commitment: crate::header::MetadataCommitment::from_derived([5; 32]),
            key_epoch: 1,
            seq: 9,
            result_ref: Some(vec![7]),
        };
        assert_eq!(
            reencrypt_verdict(&PushDecision::Replay(&record)),
            ReencryptVerdict::BindToAccepted {
                seq: 9,
                result_ref: Some(vec![7]),
            },
            "an accepted old-epoch envelope returns its original seq, even from a revoked device"
        );
    }
}
