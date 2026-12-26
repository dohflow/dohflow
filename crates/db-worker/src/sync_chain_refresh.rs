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

use platform_traits::RollbackWitness;
use sync_core::membership::{
    fork_evidence, verify_chain, ChainError, EpochBody, SignedRecord, MAX_EPOCH_BODY,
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
    /// Two authenticated records conflict at one position (C.6 rule 4).
    #[error("the fetched chain forks: {0}")]
    Fork(ChainError),
    /// The chain does not verify, or does not hold the vault's records where the vault does.
    #[error("the fetched chain is not acceptable")]
    Invalid,
}

fn id_of(record: &[u8], max_body: usize) -> Option<[u8; 32]> {
    Some(SignedRecord::parse(record, max_body).ok()?.id())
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
        let epochs: Vec<&[u8]> = chain.epochs.iter().map(|&(_, record)| record).collect();
        if let Some(fork) = fork_evidence(held.state(), chain.memberships, &epochs) {
            return Err(ChainRefreshError::Fork(fork));
        }
        // Verification from nothing trusts whoever founded the answer: require the accepted root.
        let rooted = chain
            .memberships
            .first()
            .and_then(|record| id_of(record, MAX_MEMBERSHIP_RECORD_LEN))
            .is_some_and(|id| held.state().membership_version_of(&id) == Some(1));
        if !rooted {
            return Err(ChainRefreshError::Invalid);
        }
        verify_chain(held.state().vault_id(), chain.memberships, &epochs).map_err(|error| {
            if error.halts_sync() {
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
