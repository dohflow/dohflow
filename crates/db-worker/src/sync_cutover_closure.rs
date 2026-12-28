//! Re-addressing a vault's live artifacts for a key-changing epoch (`vault-format.md` C.9
//! "Re-addressing at a key-changing epoch"; `personal-cfo-1cltt.6`, `C3`).
//!
//! A cutover or a forced rotation moves the vault from `K_e` to a fresh `K_{e+1}`, and every artifact
//! of the live closure at the head `h` is re-addressed (`readdress_id`, chained from its epoch-`e` id,
//! so any member can compute it without fetching) and re-sealed under `K_{e+1}`. The snapshot the
//! epoch publishes names exactly those artifacts, in that order, so **a closure with a hole is never
//! published**.
//!
//! # Where each artifact's bytes come from
//!
//! 1. **The local copy, when it is the published plaintext.** The device recorded, for every
//!    address, the SHA-256 of the complete transport plaintext at it and the `logical_metadata`
//!    bytes that plaintext carried: a producer at its first seal, a receiver at materialization
//!    (`sync_artifacts`, C.9). A local copy is used only when (a) the row at `(e, id)` carries that
//!    descriptor, (b) the row's ciphertext hash is the live closure's bound hash (a producer's
//!    digest proves only its own seal), (c) the bytes are found by the row's logical id **and part
//!    index**, never by scanning, and (d) the plaintext rebuilt from the STORED metadata and those
//!    bytes has the stored digest, compared in constant time. A copy that fails any of this is "no
//!    local copy", never an error. **Nothing is ever sealed under `K_e` to test a copy**: the
//!    fixed-plaintext rule permits one plaintext per address, and the zero nonce makes a second,
//!    different seal under it a keystream reuse. The plaintext lives in memory only, zeroized, and
//!    is sealed under `K_{e+1}` alone.
//! 2. **The epoch-`e` object from the service**, otherwise: fetched, checked against the bound hash
//!    and opened under `K_e` at its expected address.
//!
//! # Refusals (AC8)
//!
//! * [`CutoverClosureError::CutoverArtifactsLost`]: the object is absent from the service **and** no
//!   local copy matches. Decided for the whole closure **before anything is sealed or put**, and it
//!   names every such artifact, so the owner is asked once (the lost-set confirmation, `C5`). This
//!   never marks anything lost and never publishes a hole.
//! * [`CutoverClosureError::ArtifactMissing`]: the service did not deliver (unreachable, or bytes
//!   that are not the bound ones). A service fault: the same attempt is retried; nothing is judged.
//! * [`CutoverClosureError::ArtifactMaterializationFailed`]: this device could not do it (a disk, a
//!   key, a write), or the epoch-`e` object does not open at its address.
//!
//! # The attempt's rows
//!
//! Each attempt seals under a fresh `K_{e+1}`, so its rows live in `sync_cutover_artifacts`, keyed by
//! that key's commitment, never in `sync_artifacts` at the epoch number: an abandoned attempt and the
//! next one cannot collide. A row, with the digest of its complete transport plaintext and its
//! logical metadata, is written **before** its put, so a retry of the same attempt is an exact
//! retry (a seal with [`Fixity::Expected`]); the receipt is recorded after. The rows are promoted
//! into `sync_artifacts` by [`DbWorker::promote_cutover_attempt`], in one transaction with the live
//! closure's rebuild, from the **installed epoch record's** commitment; they are deleted by
//! [`DbWorker::discard_cutover_attempt`] and [`DbWorker::discard_cutover_attempts_except`]. This
//! module never decides which attempt was installed: that is read from the chain by the caller, and
//! nothing here deletes at open.

use core_ledger::AttachmentId;
use rusqlite::{params, Connection, OptionalExtension};
use sync_core::artifact::{ArtifactId, ArtifactKind, LogicalBinding, TransportPlaintext};
use sync_core::artifact_closure::LogicalRef;
use sync_core::artifact_transport::ArtifactTransport;
use thiserror::Error;
use vault_crypto::sync_artifact::{
    plaintext_has_digest, readdress_id, readdress_plaintext, Fixity,
};
use vault_crypto::sync_artifact_flow::{
    fetch_container, open_fetched, put_sealed, FetchError, PublishError,
};
use vault_crypto::sync_envelope::EpochKey;

use crate::sync_artifacts::{ArtifactKind as MappedKind, Descriptor, MappingError};
use crate::sync_live_closure::{self, LiveClosureError, LiveEntry};
use crate::sync_materialize::{load_batch, load_records, load_runs};
use crate::{sync_artifacts, DbError, DbWorker, WorkerState};
use sync_core::source_batch::SourceBatch;

/// How many ids one `getArtifactStatus` call carries (protocol 4.10).
const STATUS_PAGE: usize = 4096;

/// An artifact of the live closure the device cannot re-address: the service does not hold it and no
/// local copy matches. The ids are what a confirmation names; the owner is shown the attachment's
/// filename and owning record locally (`C5`), never an id alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LostArtifact {
    /// Its epoch-`e` id.
    pub artifact_id: ArtifactId,
    /// The attachment or batch it belongs to.
    pub logical: LogicalRef,
}

/// Why a closure was not re-addressed.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum CutoverClosureError {
    /// The two keys are not consecutive epochs of one vault.
    #[error("the keys are not consecutive epochs of one vault")]
    NotTheNextEpoch,
    /// The service did not deliver an epoch-`e` object (unreachable, or bytes that are not the bound
    /// ones). A service fault, retried; no artifact is judged lost by it.
    #[error("the service did not deliver an artifact of the closure")]
    ArtifactMissing(ArtifactId),
    /// This device could not re-address an artifact (a disk, a key, a write), or the epoch-`e` object
    /// does not open at its address.
    #[error("an artifact of the closure could not be re-addressed on this device")]
    ArtifactMaterializationFailed(ArtifactId),
    /// Artifacts the service does not hold and no local copy matches. Nothing was sealed or put.
    #[error("{} artifacts of the closure are lost", .0.len())]
    CutoverArtifactsLost(Vec<LostArtifact>),
    /// The attempt's own row for an address is not the bytes this seal produced: the rows it was
    /// made from changed, which an immutable artifact never does.
    #[error("an artifact of this attempt is not the bytes first sealed")]
    Changed(ArtifactId),
    /// A put or its receipt check failed.
    #[error("an artifact could not be published: {0}")]
    Publish(#[from] PublishError),
    /// The attempt's rows could not be read or written.
    #[error("the attempt's rows could not be used: {0}")]
    Mapping(#[from] MappingError),
    /// The live closure could not be read or rebuilt.
    #[error("{0}")]
    Closure(#[from] LiveClosureError),
    /// The database failed, or the worker does not accept writes.
    #[error("{0}")]
    Db(#[from] DbError),
}

impl From<rusqlite::Error> for CutoverClosureError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Db(DbError::from(error))
    }
}

/// The epoch-`e` artifact's bytes as this device holds them, when they are the published ones.
struct LocalCopy {
    kind: ArtifactKind,
    metadata: Vec<u8>,
    blob: zeroize::Zeroizing<Vec<u8>>,
}

/// One attempt's row read back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptRow {
    /// The epoch-`e+1` address.
    pub artifact_id: ArtifactId,
    /// The SHA-256 of the AEAD output the service holds for it.
    pub ciphertext_sha256: [u8; 32],
    /// What it carries.
    pub kind: MappedKind,
    /// The attachment or batch it binds.
    pub logical_id: [u8; 16],
    /// What it was sealed from.
    pub descriptor: Descriptor,
    /// When a receipt that matched was recorded.
    pub receipt_at: Option<String>,
}

fn kind_columns(kind: MappedKind) -> (i64, Option<i64>, Option<i64>) {
    match kind {
        MappedKind::Attachment => (1, None, None),
        MappedKind::BatchPart { index, count } => {
            (2, Some(i64::from(index)), Some(i64::from(count)))
        }
    }
}

fn epoch_i64(epoch: u64) -> Result<i64, MappingError> {
    i64::try_from(epoch).map_err(|_| MappingError::Corrupt)
}

/// Record one artifact of an attempt before it is put. An existing row keeps what it has (the first
/// seal's descriptor is the one every later seal is checked against).
///
/// # Errors
/// [`MappingError`].
pub fn record_attempt_row(
    conn: &Connection,
    commitment: &[u8; 32],
    key_epoch: u64,
    row: &AttemptRow,
) -> Result<(), MappingError> {
    let (kind, index, count) = kind_columns(row.kind);
    conn.execute(
        "INSERT INTO sync_cutover_artifacts
             (attempt_commitment, key_epoch, sync_artifact_id, ciphertext_sha256, kind, logical_id,
              part_index, part_count, transport_plaintext_sha256, logical_metadata)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT (attempt_commitment, sync_artifact_id) DO NOTHING",
        params![
            commitment.as_slice(),
            epoch_i64(key_epoch)?,
            row.artifact_id.as_bytes().as_slice(),
            row.ciphertext_sha256.as_slice(),
            kind,
            row.logical_id.as_slice(),
            index,
            count,
            row.descriptor.transport_plaintext_sha256.as_slice(),
            row.descriptor.logical_metadata.as_slice(),
        ],
    )?;
    Ok(())
}

/// Record that the service's receipt for an attempt's artifact matched what was computed.
///
/// # Errors
/// [`MappingError`].
pub fn record_attempt_receipt(
    conn: &Connection,
    commitment: &[u8; 32],
    artifact_id: &ArtifactId,
    now: &str,
) -> Result<bool, MappingError> {
    let changed = conn.execute(
        "UPDATE sync_cutover_artifacts SET receipt_at = COALESCE(receipt_at, ?3)
          WHERE attempt_commitment = ?1 AND sync_artifact_id = ?2",
        params![
            commitment.as_slice(),
            artifact_id.as_bytes().as_slice(),
            now
        ],
    )?;
    Ok(changed == 1)
}

type RawRow = (
    Vec<u8>,
    Vec<u8>,
    i64,
    Vec<u8>,
    Option<i64>,
    Option<i64>,
    Vec<u8>,
    Vec<u8>,
    Option<String>,
);

fn fixed<const N: usize>(bytes: &[u8]) -> Result<[u8; N], MappingError> {
    bytes.try_into().map_err(|_| MappingError::Corrupt)
}

fn decode_row(raw: RawRow) -> Result<AttemptRow, MappingError> {
    let (id, hash, kind, logical, index, count, digest, metadata, receipt_at) = raw;
    let kind = match (kind, index, count) {
        (1, None, None) => MappedKind::Attachment,
        (2, Some(index), Some(count)) => MappedKind::BatchPart {
            index: u32::try_from(index).map_err(|_| MappingError::Corrupt)?,
            count: u32::try_from(count).map_err(|_| MappingError::Corrupt)?,
        },
        _ => return Err(MappingError::Corrupt),
    };
    Ok(AttemptRow {
        artifact_id: ArtifactId::from_derived(fixed(&id)?),
        ciphertext_sha256: fixed(&hash)?,
        kind,
        logical_id: fixed(&logical)?,
        descriptor: Descriptor {
            transport_plaintext_sha256: fixed(&digest)?,
            logical_metadata: metadata,
        },
        receipt_at,
    })
}

const ROW_COLUMNS: &str = "sync_artifact_id, ciphertext_sha256, kind, logical_id, part_index,
     part_count, transport_plaintext_sha256, logical_metadata, receipt_at";

fn map_raw(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawRow> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
        r.get(8)?,
    ))
}

/// One attempt's row for `artifact_id`, if the attempt wrote it.
///
/// # Errors
/// [`MappingError`].
pub fn lookup_attempt_row(
    conn: &Connection,
    commitment: &[u8; 32],
    artifact_id: &ArtifactId,
) -> Result<Option<AttemptRow>, MappingError> {
    let raw = conn
        .query_row(
            &format!(
                "SELECT {ROW_COLUMNS} FROM sync_cutover_artifacts
                  WHERE attempt_commitment = ?1 AND sync_artifact_id = ?2"
            ),
            params![commitment.as_slice(), artifact_id.as_bytes().as_slice()],
            map_raw,
        )
        .optional()?;
    raw.map(decode_row).transpose()
}

/// Every row of an attempt, ascending by artifact id.
///
/// # Errors
/// [`MappingError`].
pub fn attempt_rows(
    conn: &Connection,
    commitment: &[u8; 32],
) -> Result<Vec<AttemptRow>, MappingError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {ROW_COLUMNS} FROM sync_cutover_artifacts
          WHERE attempt_commitment = ?1 ORDER BY sync_artifact_id"
    ))?;
    let rows = stmt.query_map([commitment.as_slice()], map_raw)?;
    rows.map(|row| decode_row(row?)).collect()
}

/// The commitments that have rows, ascending: what an orchestrator reads to decide which attempts
/// the chain shows as installed, superseded or abandoned.
///
/// # Errors
/// [`MappingError`].
pub fn attempt_commitments(conn: &Connection) -> Result<Vec<([u8; 32], u64)>, MappingError> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT attempt_commitment, key_epoch FROM sync_cutover_artifacts
          ORDER BY attempt_commitment",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?)))?;
    let mut out = Vec::new();
    for row in rows {
        let (commitment, epoch) = row?;
        out.push((
            fixed(&commitment)?,
            u64::try_from(epoch).map_err(|_| MappingError::Corrupt)?,
        ));
    }
    Ok(out)
}

/// Promote an attempt's rows into `sync_artifacts` and delete them from the attempt table, inside
/// the caller's transaction. Each promoted row keeps its descriptor and receipt, so a later re-put
/// or seal at the installed epoch is checked against the same digest. Returns how many rows moved.
///
/// # Errors
/// [`MappingError`]; a row already present at `(key_epoch, id)` is a conflict and nothing is
/// promoted.
pub fn promote_in(conn: &Connection, commitment: &[u8; 32]) -> Result<usize, MappingError> {
    let moved = conn.execute(
        "INSERT INTO sync_artifacts
             (key_epoch, sync_artifact_id, ciphertext_sha256, kind, logical_id, part_index,
              part_count, receipt_at, transport_plaintext_sha256, logical_metadata, origin)
         SELECT key_epoch, sync_artifact_id, ciphertext_sha256, kind, logical_id, part_index,
                part_count, receipt_at, transport_plaintext_sha256, logical_metadata, 'produced'
           FROM sync_cutover_artifacts WHERE attempt_commitment = ?1",
        [commitment.as_slice()],
    )?;
    conn.execute(
        "DELETE FROM sync_cutover_artifacts WHERE attempt_commitment = ?1",
        [commitment.as_slice()],
    )?;
    Ok(moved)
}

fn logical_of(binding: &LogicalBinding) -> (MappedKind, [u8; 16]) {
    match *binding {
        LogicalBinding::Attachment { attachment_id } => (MappedKind::Attachment, attachment_id),
        LogicalBinding::BatchPart {
            batch_id,
            part_index,
            part_count,
        } => (
            MappedKind::BatchPart {
                index: part_index,
                count: part_count,
            },
            batch_id,
        ),
    }
}

/// The logical reference an attempt row is promoted under.
fn logical_ref(kind: MappedKind, logical_id: [u8; 16]) -> LogicalRef {
    match kind {
        MappedKind::Attachment => LogicalRef::Attachment(logical_id),
        MappedKind::BatchPart { .. } => LogicalRef::Batch(logical_id),
    }
}

fn healthy(worker: &DbWorker) -> Result<(), CutoverClosureError> {
    let state = worker.lock().state;
    if state == WorkerState::Healthy {
        Ok(())
    } else {
        Err(CutoverClosureError::Db(DbError::WorkerUnavailable(state)))
    }
}

impl DbWorker {
    /// This device's copy of an epoch-`e` artifact, **only if** it is the published plaintext (see the
    /// module comment). Any failure to build or judge a copy is "no local copy", never an error: the
    /// service's object is then the source. Nothing is sealed here.
    fn local_copy(&self, old_epoch: u64, entry: &LiveEntry) -> Option<LocalCopy> {
        let conn = self.read_connection().ok()?;
        // (a) a row at (e, id) with the plaintext's descriptor; (b) it binds the closure's hash.
        let stored = sync_artifacts::lookup(&conn, old_epoch, entry.id.as_bytes()).ok()??;
        let descriptor = stored.descriptor?;
        if stored.mapping.ciphertext_sha256 != entry.ciphertext_sha256 {
            return None;
        }
        // (c) the bytes, by the row's own logical id and part index.
        let (kind, blob) = match (entry.logical, stored.mapping.kind) {
            (LogicalRef::Attachment(attachment_id), MappedKind::Attachment)
                if stored.mapping.logical_id == attachment_id =>
            {
                let id = AttachmentId::from_uuid(uuid::Uuid::from_bytes(attachment_id));
                let blob = zeroize::Zeroizing::new(self.read_attachment_bytes(id).ok()?);
                (ArtifactKind::Attachment, blob)
            }
            (LogicalRef::Batch(batch_id), MappedKind::BatchPart { index, count })
                if stored.mapping.logical_id == batch_id =>
            {
                let tx = conn.unchecked_transaction().ok()?;
                let batch = SourceBatch {
                    batch: load_batch(&tx, &batch_id).ok()??,
                    runs: load_runs(&tx, &batch_id).ok()?,
                    records: load_records(&tx, &batch_id).ok()?,
                };
                drop(tx);
                let mut parts = batch.split().ok()?;
                if parts.len() != usize::try_from(count).ok()? {
                    return None;
                }
                let part = parts.swap_remove(usize::try_from(index).ok()?);
                if part.index != index {
                    return None;
                }
                (
                    ArtifactKind::SourceBatchPart,
                    zeroize::Zeroizing::new(part.blob),
                )
            }
            _ => return None,
        };
        // (d) the plaintext rebuilt from the STORED metadata has the stored digest.
        let candidate = TransportPlaintext {
            artifact_id: entry.id,
            kind,
            logical_metadata: &descriptor.logical_metadata,
            blob: &blob,
        };
        plaintext_has_digest(&candidate, &descriptor.transport_plaintext_sha256).then_some(
            LocalCopy {
                kind,
                metadata: descriptor.logical_metadata,
                blob,
            },
        )
    }

    /// Re-address and re-seal every artifact of the epoch-`e` live closure under `new_key`
    /// (`K_{e+1}`, fresh for this attempt), put each one, and return the epoch-`e+1` closure,
    /// ascending by id: the entries the cutover's snapshot names and the live closure is rebuilt
    /// from. Idempotent for one attempt: a retry with the same `new_key` seals the same bytes and
    /// puts them again. The attempt's rows are in `sync_cutover_artifacts` under `new_key`'s
    /// commitment; nothing is promoted, discarded or written to `sync_artifacts` here.
    ///
    /// The live closure at `old_key`'s epoch must be the closure at the head the snapshot is taken
    /// at (the caller has pulled to it first); it is read as it stands.
    ///
    /// # Errors
    /// A [`CutoverClosureError`]. [`CutoverClosureError::CutoverArtifactsLost`] is returned before
    /// anything is sealed or put. What was put before another error stays put and is unreferenced
    /// until the epoch installs; a retry re-puts it identically.
    pub fn readdress_closure<T: ArtifactTransport>(
        &self,
        transport: &T,
        old_key: &EpochKey,
        new_key: &EpochKey,
    ) -> Result<Vec<LiveEntry>, CutoverClosureError> {
        healthy(self)?;
        if old_key.vault_id() != new_key.vault_id()
            || old_key.key_epoch().checked_add(1) != Some(new_key.key_epoch())
        {
            return Err(CutoverClosureError::NotTheNextEpoch);
        }
        let commitment = new_key.commitment();
        let entries = sync_live_closure::entries(&self.read_connection()?, old_key.key_epoch())?;

        // Before anything is sealed: which artifacts have neither a local copy nor an object on the
        // service. The device never fetches to learn this; it asks the service which it holds.
        let mut without_copy: Vec<&LiveEntry> = Vec::new();
        for entry in &entries {
            if self.local_copy(old_key.key_epoch(), entry).is_none() {
                without_copy.push(entry);
            }
        }
        let mut lost: Vec<LostArtifact> = Vec::new();
        for page in without_copy.chunks(STATUS_PAGE) {
            let asked: Vec<ArtifactId> = page.iter().map(|entry| entry.id).collect();
            let answers = transport
                .status(old_key.vault_id(), old_key.key_epoch(), &asked)
                .map_err(|_| CutoverClosureError::ArtifactMissing(asked[0]))?;
            if answers.len() != asked.len() {
                return Err(CutoverClosureError::ArtifactMissing(asked[0]));
            }
            for (entry, answer) in page.iter().zip(&answers) {
                if answer.artifact_id != entry.id {
                    return Err(CutoverClosureError::ArtifactMissing(entry.id));
                }
                if !answer.present {
                    lost.push(LostArtifact {
                        artifact_id: entry.id,
                        logical: entry.logical,
                    });
                }
            }
        }
        if !lost.is_empty() {
            return Err(CutoverClosureError::CutoverArtifactsLost(lost));
        }

        let mut out = Vec::with_capacity(entries.len());
        for entry in &entries {
            out.push(self.readdress_one(transport, old_key, new_key, &commitment, entry)?);
        }
        out.sort_by_key(|entry| *entry.id.as_bytes());
        Ok(out)
    }

    fn readdress_one<T: ArtifactTransport>(
        &self,
        transport: &T,
        old_key: &EpochKey,
        new_key: &EpochKey,
        commitment: &[u8; 32],
        entry: &LiveEntry,
    ) -> Result<LiveEntry, CutoverClosureError> {
        let new_id = readdress_id(new_key, &entry.id);
        let earlier = lookup_attempt_row(&self.read_connection()?, commitment, &new_id)?;
        let fixity = earlier.as_ref().map_or(Fixity::First, |row| {
            Fixity::Expected(row.descriptor.transport_plaintext_sha256)
        });

        // The epoch-e plaintext: the local copy when it is the published object, else the service's.
        let fetched;
        let local;
        let (kind, metadata, blob): (ArtifactKind, &[u8], &[u8]) =
            if let Some(copy) = self.local_copy(old_key.key_epoch(), entry) {
                local = copy;
                (local.kind, &local.metadata, &local.blob)
            } else {
                let container =
                    fetch_container(transport, old_key, &entry.id, &entry.ciphertext_sha256)
                        .map_err(|error| match error {
                            // Absent now though the status said present: the same judgment, for one id.
                            FetchError::Missing => {
                                CutoverClosureError::CutoverArtifactsLost(vec![LostArtifact {
                                    artifact_id: entry.id,
                                    logical: entry.logical,
                                }])
                            }
                            _ => CutoverClosureError::ArtifactMissing(entry.id),
                        })?;
                fetched = open_fetched(old_key, &entry.id, &container)
                    .map_err(|_| CutoverClosureError::ArtifactMaterializationFailed(entry.id))?;
                let plaintext = fetched.plaintext();
                (plaintext.kind, plaintext.logical_metadata, plaintext.blob)
            };
        let plaintext = TransportPlaintext {
            artifact_id: entry.id,
            kind,
            logical_metadata: metadata,
            blob,
        };
        let digest = plaintext
            .digest()
            .map_err(|_| CutoverClosureError::ArtifactMaterializationFailed(entry.id))?;
        let readdressed =
            readdress_plaintext(old_key, new_key, &entry.id, &plaintext, &digest, fixity)
                .map_err(|_| CutoverClosureError::ArtifactMaterializationFailed(entry.id))?;
        debug_assert_eq!(readdressed.artifact_id, new_id);
        let hash = readdressed.sealed.receipt.ciphertext_sha256;
        // The reference returned is the attempt row's, which is what promotion names, never the old
        // live entry's label: the closure check must judge what will be installed.
        let logical = if let Some(row) = &earlier {
            if row.ciphertext_sha256 != hash {
                return Err(CutoverClosureError::Changed(new_id));
            }
            logical_ref(row.kind, row.logical_id)
        } else {
            // The binding of the plaintext names what the row is: an attachment, or a part and how
            // many parts its batch has. Written before the put.
            let binding = plaintext
                .binding()
                .map_err(|_| CutoverClosureError::ArtifactMaterializationFailed(entry.id))?;
            let (mapped, logical_id) = logical_of(&binding);
            let row = AttemptRow {
                artifact_id: new_id,
                ciphertext_sha256: hash,
                kind: mapped,
                logical_id,
                descriptor: Descriptor {
                    transport_plaintext_sha256: readdressed.sealed.plaintext_digest,
                    logical_metadata: metadata.to_vec(),
                },
                receipt_at: None,
            };
            let epoch = new_key.key_epoch();
            self.write_sync_state(|tx| -> Result<(), CutoverClosureError> {
                record_attempt_row(tx, commitment, epoch, &row)?;
                Ok(())
            })?;
            logical_ref(mapped, logical_id)
        };
        let published = put_sealed(transport, new_key, &new_id, &readdressed.sealed)?;
        debug_assert_eq!(published.receipt.ciphertext_sha256, hash);
        let now = chrono::Utc::now().to_rfc3339();
        self.write_sync_state(|tx| -> Result<(), CutoverClosureError> {
            record_attempt_receipt(tx, commitment, &new_id, &now)?;
            Ok(())
        })?;
        Ok(LiveEntry {
            id: new_id,
            ciphertext_sha256: hash,
            logical,
        })
    }

    /// Install an attempt's closure as the vault's: promote its rows into `sync_artifacts` and
    /// rebuild the live closure for `key_epoch` from them, **in one transaction**. `commitment` is
    /// the INSTALLED epoch record's `key_commitment_ke` (read through the recipient path by the
    /// caller), never an in-memory "current attempt": a crash after the service accepted the epoch
    /// is resumed by promoting what the chain shows. Returns how many artifacts were promoted.
    ///
    /// The live closure is replaced from the attempt's own rows (the accepted cutover snapshot's
    /// closure), so a pending outbox row does not matter and none is touched.
    ///
    /// A commitment with no rows writes nothing and returns `0`: the attempt was already promoted,
    /// or its closure is empty, and in neither case is there anything to write. So a second
    /// settlement never empties the live closure.
    ///
    /// # Errors
    /// [`CutoverClosureError`]; on any error nothing is promoted.
    pub fn promote_cutover_attempt(
        &self,
        commitment: &[u8; 32],
        key_epoch: u64,
    ) -> Result<usize, CutoverClosureError> {
        self.write_sync_state(|tx| -> Result<usize, CutoverClosureError> {
            let rows = attempt_rows(tx, commitment)?;
            if rows.is_empty() {
                return Ok(0);
            }
            let mut entries = Vec::with_capacity(rows.len());
            for row in &rows {
                entries.push(LiveEntry {
                    id: row.artifact_id,
                    ciphertext_sha256: row.ciphertext_sha256,
                    logical: logical_ref(row.kind, row.logical_id),
                });
            }
            entries.dedup_by(|a, b| a.id == b.id);
            let moved = promote_in(tx, commitment)?;
            sync_live_closure::replace_for_cutover(tx, key_epoch, &entries)?;
            Ok(moved)
        })
    }

    /// Delete one attempt's rows: the attempt is discarded (a lost compare-and-swap, or the chain
    /// shows another commitment at its epoch). Its uploaded objects are unreferenced and left to the
    /// service's garbage collection; nothing is ever published for them. Returns how many rows went.
    ///
    /// # Errors
    /// [`CutoverClosureError`].
    pub fn discard_cutover_attempt(
        &self,
        commitment: &[u8; 32],
    ) -> Result<usize, CutoverClosureError> {
        self.write_sync_state(|tx| -> Result<usize, CutoverClosureError> {
            Ok(tx.execute(
                "DELETE FROM sync_cutover_artifacts WHERE attempt_commitment = ?1",
                [commitment.as_slice()],
            )?)
        })
    }

    /// Delete the rows of every attempt **at `key_epoch`** except `keep`'s. The chain carries one
    /// record per epoch (C.9), so once `keep`'s is installed every other attempt at that epoch has
    /// lost. An attempt at another epoch is left for the chain to settle. Returns how many rows
    /// went.
    ///
    /// # Errors
    /// [`CutoverClosureError`].
    pub fn discard_cutover_attempts_except(
        &self,
        key_epoch: u64,
        keep: &[u8; 32],
    ) -> Result<usize, CutoverClosureError> {
        let epoch = epoch_i64(key_epoch)?;
        self.write_sync_state(|tx| -> Result<usize, CutoverClosureError> {
            Ok(tx.execute(
                "DELETE FROM sync_cutover_artifacts
                  WHERE key_epoch = ?1 AND attempt_commitment <> ?2",
                params![epoch, keep.as_slice()],
            )?)
        })
    }

    /// The attempts that have rows, with the epoch each was sealed for.
    ///
    /// # Errors
    /// [`CutoverClosureError`].
    pub fn cutover_attempts(&self) -> Result<Vec<([u8; 32], u64)>, CutoverClosureError> {
        Ok(attempt_commitments(&self.read_connection()?)?)
    }
}
