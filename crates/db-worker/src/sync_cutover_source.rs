//! The state a key-changing epoch's snapshot is exported from (personal-cfo-1cltt.6, `C2`;
//! `vault-format.md` C.7 "Epoch position" and C.8 "Publishing a snapshot").
//!
//! A cutover or a forced rotation publishes a snapshot at the log head `h` that the service
//! accepts. That snapshot is the state **of the log at `h`**, never the live vault: the live vault
//! also holds the effects of local commands no envelope has sequenced, and one stuck in the outbox
//! after a failed seal-then-verify would otherwise be published as the vault's canonical state.
//!
//! [`DbWorker::export_at_head`] reads the state from a **scratch file**, always:
//!
//! 1. the base image must be usable ([`BaseImageStatus::Ready`]); with none the export is refused
//!    with [`CutoverSourceError::NoValidBase`] and **never falls back to the live vault**, so the
//!    device takes the pull-first rebootstrap first;
//! 2. the scratch is a copy of `sync/base.db` ([`DbWorker::rollback_to`]), opened under the vault's
//!    key. The base image itself is never opened, and neither it nor the live vault is written;
//! 3. the pulled envelopes `(base_seq, h]` are applied to the scratch, in order, with their write-set
//!    hashes verified. **No outbox command is replayed**: a stuck or pending local entry therefore
//!    never reaches the snapshot, and never blocks a revocation;
//! 4. the scratch is exported, and **deleted whatever the outcome** (including a compare-and-swap
//!    the caller loses), with its journal files. A crash mid-export leaves it, so the worker
//!    removes it when it opens (`reconcile_base_image`); nothing resumes from it.
//!
//! One export runs at a time (`cutover_gate`). A key rotation waits for an export in flight, then
//! removes a present scratch before it re-encrypts the Sync images; an export that starts once a
//! rotation has begun is refused ([`CutoverSourceError::RotationInFlight`]), so no scratch is built
//! under the key being retired.
//!
//! [`DbWorker::export_cutover_at_head`] is what a cutover publishes: the same export, given the
//! re-addressed closure and the void list, each checked against the scratch in the read transaction
//! that produces the plaintext. A closure whose logical ids are not the ones the exported state
//! reaches, or a void list that is not the scratch's ledger, is refused.
//!
//! The scratch lives beside the base image under a name with the reserved `rebase` prefix
//! ([`crate::base_image::REBASE_ARTIFACT_PREFIXES`]), so the orphan-blob sweep stands down while it
//! exists and a rotation does not mistake it for a vault.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use sync_core::artifact_closure::LogicalRef;
use sync_core::envelope::BoundArtifact;
use sync_core::snapshot::RecordedVoid;
use thiserror::Error;

use crate::base_image::{remove_image_files, sync_dir, BaseImageStatus};
use crate::logical_export::{export_within, ExportError, ExportInput};
use crate::rebase::{PulledEnvelope, RebaseError};
use crate::sync_live_closure::LiveEntry;
use crate::sync_produce::{closure_sources_in, ProduceError};
use crate::{DbError, DbWorker};

/// The scratch file's name under the vault's `sync/` directory. It starts with the reserved
/// `rebase` prefix, which a sweep and a rotation read as "a scratch vault is in flight".
pub const CUTOVER_SCRATCH_FILE: &str = "rebase-cutover.db";

/// Where the cutover's scratch vault is built for the vault at `vault_path`.
#[must_use]
pub fn cutover_scratch_path(vault_path: &Path) -> PathBuf {
    sync_dir(vault_path).join(CUTOVER_SCRATCH_FILE)
}

/// Why a snapshot could not be exported at a head.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum CutoverSourceError {
    /// The device has no usable base image: Sync is off, the base is missing or does not match its
    /// recorded digest, or a swap is in flight. Nothing was exported, and the live vault is never
    /// the fallback; the device rebootstraps pull-first.
    #[error("there is no usable base image to export from: {0:?}")]
    NoValidBase(BaseImageStatus),
    /// The head asked for is behind the base: the base is the only restore point, so an earlier
    /// state cannot be rebuilt.
    #[error("the head {head} is behind the base image at {base_seq}")]
    HeadBehindBase {
        /// The base image's position.
        base_seq: i64,
        /// The head asked for.
        head: u64,
    },
    /// A key rotation is in flight beside the vault. The export is refused until it commits or is
    /// abandoned: a scratch built now would sit under the key the rotation retires.
    #[error("a key rotation is in flight, so no cutover snapshot is exported now")]
    RotationInFlight,
    /// The pulled envelopes handed over are not exactly `base_seq + 1` through the head, in order.
    /// A tail with a hole would export a state the log never had.
    #[error("the pulled tail is not exactly the envelopes after {base_seq} up to {head}")]
    TailNotContiguous {
        /// The base image's position.
        base_seq: i64,
        /// The head asked for.
        head: u64,
    },
    /// The void list handed over is not the ledger of the state being exported.
    #[error("the void list is not the ledger of the state at the head")]
    VoidLedgerNotAtHead,
    /// The closure handed over does not name exactly the attachments and batches the exported state
    /// reaches. Counts only, never an id.
    #[error(
        "the closure is not the one of the state at the head: {missing} missing, {unexpected} unexpected"
    )]
    ClosureNotAtHead {
        /// How many the state reaches and the closure does not name.
        missing: usize,
        /// How many the closure names and the state does not reach.
        unexpected: usize,
    },
    /// The scratch vault could not be built or the envelopes applied (including a write-set hash
    /// that differs, which is a fork).
    #[error("{0}")]
    Rebase(RebaseError),
    /// The scratch vault could not be exported.
    #[error("{0}")]
    Export(ExportError),
    /// The database failed.
    #[error("{0}")]
    Db(DbError),
}

impl From<RebaseError> for CutoverSourceError {
    fn from(error: RebaseError) -> Self {
        Self::Rebase(error)
    }
}

impl From<ExportError> for CutoverSourceError {
    fn from(error: ExportError) -> Self {
        Self::Export(error)
    }
}

impl From<DbError> for CutoverSourceError {
    fn from(error: DbError) -> Self {
        Self::Db(error)
    }
}

/// A snapshot plaintext read from the state of the log at one head.
#[derive(Debug)]
pub struct CutoverExport {
    /// The snapshot plaintext (C.8), exported from the scratch vault.
    pub plaintext: Vec<u8>,
    /// The log position the plaintext is the state of: the snapshot's `base_seq`.
    pub head: u64,
    /// The base image the scratch was rolled back to.
    pub base_seq: i64,
}

/// Every void the vault records, seeded then honored, ascending: what a snapshot it publishes
/// records.
pub(crate) fn recorded_voids(worker: &DbWorker) -> Result<Vec<RecordedVoid>, DbError> {
    Ok(worker
        .void_ledger()?
        .recorded()
        .into_iter()
        .map(|void| RecordedVoid {
            void_id: void.void_id,
            first: void.first,
            last: void.last,
        })
        .collect())
}

/// Refuse unless `closure`'s logical ids are exactly the ones the state `conn` reads reaches, by the
/// one reachability rule. By logical id: a `LiveEntry` carries no part index.
fn require_closure(conn: &Connection, closure: &[LiveEntry]) -> Result<(), CutoverSourceError> {
    let sources = closure_sources_in(conn).map_err(|error| match error {
        ProduceError::Db(error) => CutoverSourceError::Db(error),
        other => CutoverSourceError::Db(DbError::SelfTestFailed(other.to_string())),
    })?;
    let reached: BTreeSet<LogicalRef> = sources
        .attachments
        .into_iter()
        .map(LogicalRef::Attachment)
        .chain(sources.batches.into_iter().map(LogicalRef::Batch))
        .collect();
    let named: BTreeSet<LogicalRef> = closure.iter().map(|entry| entry.logical).collect();
    let missing = reached.difference(&named).count();
    let unexpected = named.difference(&reached).count();
    if missing == 0 && unexpected == 0 {
        Ok(())
    } else {
        Err(CutoverSourceError::ClosureNotAtHead {
            missing,
            unexpected,
        })
    }
}

/// Removes the scratch vault and its journal files when it goes out of scope, so no path out of the
/// export (an error, a panic, a lost compare-and-swap) leaves a copy of the vault behind.
struct ScratchFiles(PathBuf);

impl Drop for ScratchFiles {
    fn drop(&mut self) {
        let _ = remove_image_files(&self.0);
    }
}

impl DbWorker {
    /// Export the state of the log at `head` as a snapshot plaintext, from a scratch vault built
    /// from the base image plus `tail`, the pulled envelopes `(base_seq, head]` in order. See the
    /// module comment for the order and for what is never done.
    ///
    /// The live vault is read only for its base-image status; its rows are never exported, and a
    /// pending or stuck outbox command is never replayed.
    ///
    /// # Errors
    /// A [`CutoverSourceError`]; on any error nothing is left on disk.
    pub fn export_at_head(
        &self,
        head: u64,
        tail: &[PulledEnvelope<'_>],
        input: &ExportInput<'_>,
    ) -> Result<CutoverExport, CutoverSourceError> {
        self.export_from_scratch(head, tail, input, |_, _| Ok(()))
    }

    /// [`Self::export_at_head`] for a key-changing epoch's snapshot: it names `closure` (ascending
    /// by id) and records `voids`, and both are checked against the scratch inside the read
    /// transaction that produces the plaintext.
    ///
    /// # Errors
    /// As [`Self::export_at_head`], and [`CutoverSourceError::VoidLedgerNotAtHead`] or
    /// [`CutoverSourceError::ClosureNotAtHead`]; on any error nothing is left on disk.
    pub fn export_cutover_at_head(
        &self,
        head: u64,
        tail: &[PulledEnvelope<'_>],
        closure: &[LiveEntry],
        voids: &[RecordedVoid],
    ) -> Result<CutoverExport, CutoverSourceError> {
        let artifacts: Vec<BoundArtifact> = closure
            .iter()
            .map(|entry| BoundArtifact {
                id: *entry.id.as_bytes(),
                ciphertext_sha256: entry.ciphertext_sha256,
            })
            .collect();
        let input = ExportInput {
            voids,
            artifacts: &artifacts,
        };
        self.export_from_scratch(head, tail, &input, |scratch, conn| {
            if recorded_voids(scratch)? != voids {
                return Err(CutoverSourceError::VoidLedgerNotAtHead);
            }
            require_closure(conn, closure)
        })
    }

    /// The export both entry points share. `check` judges the scratch inside the export's read
    /// transaction.
    fn export_from_scratch(
        &self,
        head: u64,
        tail: &[PulledEnvelope<'_>],
        input: &ExportInput<'_>,
        check: impl FnOnce(&DbWorker, &Connection) -> Result<(), CutoverSourceError>,
    ) -> Result<CutoverExport, CutoverSourceError> {
        let _one_export = self
            .cutover_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if crate::base_image::rotation_in_flight(&self.path) {
            return Err(CutoverSourceError::RotationInFlight);
        }
        let base_seq = match self.base_image_status()? {
            BaseImageStatus::Ready { base_seq } => base_seq,
            other => return Err(CutoverSourceError::NoValidBase(other)),
        };
        let base = u64::try_from(base_seq)
            .map_err(|_| CutoverSourceError::NoValidBase(BaseImageStatus::Ready { base_seq }))?;
        if head < base {
            return Err(CutoverSourceError::HeadBehindBase { base_seq, head });
        }
        let contiguous = u64::try_from(tail.len()).is_ok_and(|n| n == head - base)
            && tail
                .iter()
                .zip(base + 1..)
                .all(|(envelope, expected)| envelope.seq == expected);
        if !contiguous {
            return Err(CutoverSourceError::TailNotContiguous { base_seq, head });
        }
        let path = cutover_scratch_path(&self.path);
        // An earlier attempt that crashed left its own scratch under this fixed name: it is this
        // operation's file and nothing else's, and a stale copy must not be built on.
        remove_image_files(&path).map_err(DbError::from)?;
        let _cleanup = ScratchFiles(path.clone());
        let mut scratch = self.rollback_to(base_seq, &path)?;
        if !tail.is_empty() {
            scratch.apply_pulled(tail)?;
        }
        let conn = scratch.worker().read_connection()?;
        let tx = conn.unchecked_transaction().map_err(DbError::from)?;
        check(scratch.worker(), &tx)?;
        let (plaintext, _high_water) = export_within(&tx, input)?;
        drop(tx);
        drop(conn);
        drop(scratch);
        Ok(CutoverExport {
            plaintext,
            head,
            base_seq,
        })
    }
}
