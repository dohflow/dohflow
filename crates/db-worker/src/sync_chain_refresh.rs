//! A fetched chain judged against the durable epoch map (personal-cfo-elciw; `vault-format.md` C.6
//! freshness rules 4 and 5).
//!
//! The vault's own map is judged first, by [`DbWorker::admit_sync`]: a service's answer never
//! repairs or replaces it. Then, over the answer: every record is put to rule 4 against the held
//! chain and what extends it, the whole chain is verified from the genesis, every held record is
//! required at its place and position, and what follows is appended with the witness raised before
//! the map is returned.
//!
//! A fork is returned, not recorded: retaining the two records and halting is the caller's. No
//! host calls this yet.

use std::collections::HashMap;

use platform_traits::RollbackWitness;
use sync_core::membership::{
    extend, verify_chain, ChainError, EpochBody, SignedRecord, VerifiedState, MAX_EPOCH_BODY,
    MAX_MEMBERSHIP_RECORD_LEN,
};
use thiserror::Error;

use crate::sync_epoch_map::{EpochMapEntry, EpochMapError, VerifiedEpochMap};
use crate::DbWorker;

/// Both chains as a service gave them from the start, unverified.
#[derive(Debug, Clone, Copy)]
pub struct FetchedChain<'a> {
    /// The signed membership records, in version order.
    pub memberships: &'a [&'a [u8]],
    /// Each signed epoch record with the log position the service gave it, in install order.
    pub epochs: &'a [(u64, &'a [u8])],
}

/// Why a fetched chain was not used. Nothing was written, except as
/// [`DbWorker::append_epoch_records`] says for a failed mark.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum ChainRefreshError {
    /// The vault's own map, its store or its witness refused.
    #[error("{0}")]
    Map(#[from] EpochMapError),
    /// The chain agrees with the vault's as far as it goes and stops short of it, or lacks the
    /// epoch record for its newest membership record. Fetch again later.
    #[error("the fetched chain ends early")]
    Older,
    /// A record that is valid where it departs from the chain the vault holds (C.6 rule 4).
    #[error("the fetched chain forks: {0}")]
    Fork(ChainError),
    /// The chain does not verify, or does not hold the vault's records where the vault does.
    #[error("the fetched chain is not acceptable")]
    Invalid,
}

fn id_of(record: &[u8], max_body: usize) -> Option<[u8; 32]> {
    Some(SignedRecord::parse(record, max_body).ok()?.id())
}

/// The verified state after `rows`.
fn replay(vault_id: [u8; 16], rows: &[EpochMapEntry]) -> Option<VerifiedState> {
    rows.iter()
        .try_fold(VerifiedState::empty(vault_id), |state, row| {
            let membership = row.membership_record.as_deref();
            extend(
                &state,
                membership.as_slice(),
                &[row.epoch_record.as_slice()],
            )
            .ok()
        })
}

/// The served membership records with this id. An id does not cover the signature, so an answer
/// may hold several under one id.
fn memberships_named<'a>(chain: FetchedChain<'a>, id: [u8; 32]) -> impl Iterator<Item = &'a [u8]> {
    chain
        .memberships
        .iter()
        .copied()
        .filter(move |m| id_of(m, MAX_MEMBERSHIP_RECORD_LEN) == Some(id))
}

/// The held chain followed as far as the served records extend it, one record at a time: the state
/// there and the rows that lead to it. A record that does not verify is passed over.
fn reach(held: &VerifiedEpochMap, chain: FetchedChain<'_>) -> (VerifiedState, Vec<EpochMapEntry>) {
    let mut followers: HashMap<[u8; 32], Vec<(u64, &[u8], [u8; 32])>> = HashMap::new();
    for &(position, bytes) in chain.epochs {
        let Ok(record) = SignedRecord::parse(bytes, MAX_EPOCH_BODY) else {
            continue;
        };
        let Ok(body) = EpochBody::decode(&record.body) else {
            continue;
        };
        if let Some(prev) = body.prev_epoch_id {
            followers
                .entry(prev)
                .or_default()
                .push((position, bytes, body.membership_head));
        }
    }

    let mut state = held.state().clone();
    let mut path = held.entries().to_vec();
    while let Some(candidates) = state.epoch_head_id().and_then(|tip| followers.remove(&tip)) {
        let next = candidates.into_iter().find_map(|(position, bytes, head)| {
            let brought: Vec<Option<&[u8]>> = if state.membership_version_of(&head).is_some() {
                vec![None]
            } else {
                memberships_named(chain, head).map(Some).collect()
            };
            brought.into_iter().find_map(|membership| {
                let next = extend(&state, membership.as_slice(), &[bytes]).ok()?;
                let row = EpochMapEntry {
                    ordinal: path.len() as u64 + 1,
                    position,
                    epoch_record: bytes.to_vec(),
                    membership_record: membership.map(<[u8]>::to_vec),
                };
                Some((next, row))
            })
        });
        let Some((next, row)) = next else {
            break;
        };
        state = next;
        path.push(row);
    }
    (state, path)
}

/// Two served membership records for one version, neither of them held. The ones that verify are
/// accumulated, so that one that does not cannot stand between two that do.
fn membership_fork(state: &VerifiedState, memberships: &[&[u8]]) -> Option<ChainError> {
    let mut verified: Vec<&[u8]> = Vec::new();
    for &record in memberships {
        let known = id_of(record, MAX_MEMBERSHIP_RECORD_LEN)
            .is_some_and(|id| state.membership_version_of(&id).is_some());
        if known {
            continue;
        }
        verified.push(record);
        match extend(state, &verified, &[]) {
            Err(error) if error.halts_sync() => return Some(error),
            // It verified and has no epoch record here: keep it.
            Err(error) if error.is_retryable() => {}
            _ => {
                verified.pop();
            }
        }
    }
    None
}

/// Rule 4 over every record shown, against the held chain and the records that extend it, so that
/// an invalid or missing record elsewhere in the answer does not hide a conflicting one.
/// Unauthenticated bytes are never a fork.
fn fork_in(held: &VerifiedEpochMap, chain: FetchedChain<'_>) -> Option<ChainError> {
    let (state, path) = reach(held, chain);
    if let Some(fork) = membership_fork(&state, chain.memberships) {
        return Some(fork);
    }

    let path_ids: Vec<Option<[u8; 32]>> = path
        .iter()
        .map(|entry| id_of(&entry.epoch_record, MAX_EPOCH_BODY))
        .collect();
    for &(_, bytes) in chain.epochs {
        let Ok(record) = SignedRecord::parse(bytes, MAX_EPOCH_BODY) else {
            continue;
        };
        let id = record.id();
        if path_ids.contains(&Some(id)) {
            continue;
        }
        if let Err(error) = extend(&state, &[], &[bytes]) {
            if error.halts_sync() {
                return Some(error);
            }
        }
        // A rival that brings a membership record of its own is judged where it departs.
        let Ok(body) = EpochBody::decode(&record.body) else {
            continue;
        };
        if state.membership_version_of(&body.membership_head).is_some() {
            continue;
        }
        let Some(at) = body
            .prev_epoch_id
            .and_then(|prev| path_ids.iter().position(|held| *held == Some(prev)))
        else {
            continue;
        };
        let Some(&Some(accepted)) = path_ids.get(at + 1) else {
            continue;
        };
        let mut brought = memberships_named(chain, body.membership_head).peekable();
        if brought.peek().is_none() {
            continue;
        }
        let Some(prefix) = replay(*state.vault_id(), &path[..=at]) else {
            continue;
        };
        if brought.any(|membership| extend(&prefix, &[membership], &[bytes]).is_ok()) {
            return Some(ChainError::EpochEquivocation {
                accepted,
                conflicting: id,
            });
        }
    }
    None
}

/// The map rows of a chain that has verified: an epoch record that names a new membership head
/// brought the next membership record.
fn rows_of(chain: FetchedChain<'_>) -> Option<Vec<EpochMapEntry>> {
    let mut memberships = chain.memberships.iter();
    let mut head = None;
    chain
        .epochs
        .iter()
        .zip(1_u64..)
        .map(|(&(position, bytes), ordinal)| {
            let record = SignedRecord::parse(bytes, MAX_EPOCH_BODY).ok()?;
            let body = EpochBody::decode(&record.body).ok()?;
            let membership_record = if head == Some(body.membership_head) {
                None
            } else {
                head = Some(body.membership_head);
                Some(memberships.next()?.to_vec())
            };
            Some(EpochMapEntry {
                ordinal,
                position,
                epoch_record: bytes.to_vec(),
                membership_record,
            })
        })
        .collect()
}

impl DbWorker {
    /// Offer a chain fetched from the start to the vault. Only the returned map may be used: it is
    /// committed and its mark raised.
    ///
    /// # Errors
    /// [`ChainRefreshError`]; on any error nothing from the answer may be sealed, opened or
    /// installed.
    pub fn refresh_chain<W: RollbackWitness>(
        &self,
        witness: &W,
        chain: FetchedChain<'_>,
    ) -> Result<VerifiedEpochMap, ChainRefreshError> {
        let held = self.admit_sync(witness)?;
        if held.entries().is_empty() {
            return Err(EpochMapError::NotExtendable.into());
        }
        if let Some(fork) = fork_in(&held, chain) {
            return Err(ChainRefreshError::Fork(fork));
        }

        let epochs: Vec<&[u8]> = chain.epochs.iter().map(|&(_, record)| record).collect();
        // Verification from nothing trusts whoever founded the answer: a conflict it finds counts
        // only if that is the founder the vault accepted.
        let rooted = chain
            .memberships
            .first()
            .and_then(|record| id_of(record, MAX_MEMBERSHIP_RECORD_LEN))
            .is_some_and(|id| held.state().membership_version_of(&id) == Some(1));
        verify_chain(held.state().vault_id(), chain.memberships, &epochs).map_err(|error| {
            if error.halts_sync() && rooted {
                ChainRefreshError::Fork(error)
            } else if error.is_retryable() {
                ChainRefreshError::Older
            } else {
                ChainRefreshError::Invalid
            }
        })?;
        let fetched = rows_of(chain).ok_or(ChainRefreshError::Invalid)?;

        let in_place = held.entries().iter().zip(&fetched).all(|(mine, theirs)| {
            mine.position == theirs.position
                && id_of(&mine.epoch_record, MAX_EPOCH_BODY)
                    == id_of(&theirs.epoch_record, MAX_EPOCH_BODY)
        });
        if !in_place {
            return Err(ChainRefreshError::Invalid);
        }
        let suffix = fetched
            .get(held.entries().len()..)
            .ok_or(ChainRefreshError::Older)?;
        Ok(self.append_epoch_records(witness, &held, suffix)?)
    }
}
