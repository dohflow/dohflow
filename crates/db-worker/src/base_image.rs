//! The base image store (personal-cfo-bxsbz.3; ADR 0074 decision 2, ADR 0083 Addendum C).
//!
//! A rebase restores the vault as of `sync_base.base_seq` and replays on top of it (bxsbz.4). That
//! restore point is `<vault dir>/sync/base.db`: a copy of `vault.db`, encrypted under the same DEK,
//! taken only when this device has nothing unpushed. This module owns the file and the one record
//! that vouches for it; the rebase, the swap and the pre-rebase copy that a swap leaves behind
//! belong to later children of the bead (the swap writes `sync/pre-rebase.db`, this module only
//! scrubs and re-keys it).
//!
//! **Taking and advancing the base.** [`DbWorker::initialize_base_image`] makes the first base (a
//! bootstrapped replica, or the first time Sync is enabled) and [`DbWorker::advance_base_image`]
//! moves it forward in three phases, one capture at a time. Under the writer lock, in one critical
//! section, check that the outbox is empty, fold the WAL and stream the checkpointed file to a temp
//! file. With the writer free, strip the secrets from the temp file, vacuum and hash it. Under the
//! writer lock again, rename it into place and record `base_seq`, `base_digest` and the `Ready`
//! state in `sync_base` in one transaction. The vault is never read into memory, and the one slow
//! step (the vacuum) does not hold the writer.
//!
//! **No credential in the base.** Every table the CLASS-0 manifest marks `secret_bearing` is
//! emptied in the copy and the copy is vacuumed, so a credential removed from `vault.db` leaves no
//! stale copy in `base.db` (the base's class-3 rows are never authoritative; the rebase overlays
//! the live ones). [`SECRET_BEARING_TABLES`] is that set in code; `tests/table_classes.rs` keeps it
//! equal to the manifest.
//!
//! **A base the vault can vouch for.** `sync_base.base_digest` is the SHA-256 of the file. A
//! backup carries `vault.db` (and so the `sync_base` row) but not `sync/`, so a restored vault
//! finds a digest with no matching file. On every open [`DbWorker::base_image_status`] is checked
//! and a missing or mismatched base is recorded as `NoBase`: the vault never rebases on it and
//! goes to the pull-first rebootstrap with its unpushed work exported (elciw AC6, R39).
//!
//! **Rekey.** A key rotation re-encrypts `base.db` and `pre-rebase.db` inside the rekey journal
//! (see [`DbWorker::prepare_rekeyed_images`]), so no copy under the retired DEK survives.

use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::PoisonError;
use std::time::{Duration, Instant};

use chrono::Utc;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use vault_crypto::Dek;

use crate::rekey::{self, BlobRename, RewrapError};
use crate::{attachments, DbError, DbWorker, KeyMaterial, WorkerState};

/// The tables whose rows are credentials: emptied from every base image at capture. This is the
/// set the CLASS-0 manifest marks `secret_bearing = "true"`; `tests/table_classes.rs` fails if
/// the two differ, so adding a credential holder is a reviewed change to both.
pub const SECRET_BEARING_TABLES: &[&str] = &["connector_connection_secrets"];

/// The directory beside `vault.db` that holds the Sync images.
pub const SYNC_DIR: &str = "sync";
/// The base image: the vault as of `sync_base.base_seq`, credentials stripped.
pub const BASE_IMAGE_FILE: &str = "base.db";
/// The copy of the live vault a rebase swap keeps until the next accepted push (bxsbz.7).
pub const PRE_REBASE_FILE: &str = "pre-rebase.db";
/// Suffix of the re-encrypted copy of an image while a key rotation is in flight.
pub const REKEY_NEW_SUFFIX: &str = ".rekey-new";

/// The Sync image directory for the vault at `vault_path`.
#[must_use]
pub fn sync_dir(vault_path: &Path) -> PathBuf {
    vault_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(SYNC_DIR)
}

/// The directory under [`SYNC_DIR`] that holds the sealed snapshot saved for an exact-byte
/// retransmission (`personal-cfo-1cltt.4`, `vault-format.md` C.4 "Saved sealed snapshot").
pub const SAVED_SNAPSHOTS_DIR: &str = "snapshots";

/// Where the saved sealed snapshots of the vault at `vault_path` live: `sync/snapshots`, one
/// `<snapshot id as 32 hex digits>.snapshot` file per publish in flight. The directory is the
/// caller's to create (`std::fs::create_dir_all`) before the first seal.
#[must_use]
pub fn saved_snapshots_dir(vault_path: &Path) -> PathBuf {
    sync_dir(vault_path).join(SAVED_SNAPSHOTS_DIR)
}

/// Where the base image of the vault at `vault_path` lives.
#[must_use]
pub fn base_image_path(vault_path: &Path) -> PathBuf {
    sync_dir(vault_path).join(BASE_IMAGE_FILE)
}

/// Where a capture in flight keeps its copy before the strip. A crash leaves it behind with the
/// secrets still in it, so every open and every rotation removes it.
#[must_use]
pub fn base_image_temp_path(vault_path: &Path) -> PathBuf {
    with_suffix(&base_image_path(vault_path), ".tmp")
}

/// Where the pre-rebase copy of the vault at `vault_path` lives.
#[must_use]
pub fn pre_rebase_path(vault_path: &Path) -> PathBuf {
    sync_dir(vault_path).join(PRE_REBASE_FILE)
}

/// Names under [`SYNC_DIR`] that mark a rebase in flight or just swapped, apart from the two files
/// above: any entry whose name starts with one of these is a rebase scratch vault (or one of its
/// siblings: the new base image, the trial copies, their runner-lock sidecars). The rebase swap
/// (`personal-cfo-bxsbz.7`) names its working files with this prefix.
pub const REBASE_ARTIFACT_PREFIXES: &[&str] = &["rebase"];

/// The rebuilt vault of a rebase while it is being made and swapped in, under [`SYNC_DIR`]. Its
/// siblings take the same stem (`rebase-scratch.post-pull.db`, the new base image;
/// `rebase-scratch.trial-N.db`; the `.runner.lock` sidecars), so one prefix names them all.
pub const REBASE_SCRATCH_FILE: &str = "rebase-scratch.db";

/// Suffix of the rebase journal beside the vault (`vault.db.rebase`), kept by the kernel.
pub const REBASE_JOURNAL_SUFFIX: &str = ".rebase";

/// Where the rebuilt vault of a rebase at `vault_path` is made: `sync/rebase-scratch.db`, on the
/// same filesystem as the vault, so the swap is a rename.
#[must_use]
pub fn rebase_scratch_path(vault_path: &Path) -> PathBuf {
    sync_dir(vault_path).join(REBASE_SCRATCH_FILE)
}

/// Where the rebase journal of the vault at `vault_path` lives (`vault.db.rebase`).
#[must_use]
pub fn rebase_journal_path(vault_path: &Path) -> PathBuf {
    with_suffix(vault_path, REBASE_JOURNAL_SUFFIX)
}

/// Whether `name` (a file name under [`SYNC_DIR`]) is one of a rebase's working files.
#[must_use]
pub fn is_rebase_artifact(name: &str) -> bool {
    REBASE_ARTIFACT_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// Remove every rebase working file under [`SYNC_DIR`] (the scratch vault, the new base image, the
/// trial copies, their side files and runner-lock sidecars). Only files whose name starts with a
/// [`REBASE_ARTIFACT_PREFIXES`] entry are touched: `base.db`, `pre-rebase.db` and the saved
/// snapshots directory are never matched. Returns how many files it removed. Callers hold the vault
/// lease, so no rebase is running; a rebase journal that still names these files must be settled
/// first (the kernel's recovery does that before any open).
///
/// # Errors
/// [`io::Error`] if the directory cannot be listed or a file cannot be removed.
pub fn remove_rebase_artifacts(vault_path: &Path) -> io::Result<usize> {
    let dir = sync_dir(vault_path);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let is_artifact = entry.file_name().to_str().is_some_and(is_rebase_artifact);
        if is_artifact && entry.file_type().is_ok_and(|kind| kind.is_file()) {
            remove_if_present(&entry.path())?;
            removed += 1;
        }
    }
    if removed > 0 {
        fsync_dir(&dir)?;
    }
    Ok(removed)
}

/// Whether a swap or a rebase is in progress beside the vault at `vault_path`, so that anything
/// which removes files the database does not name (the orphan-blob sweep) must stand down: a
/// crashed key rotation leaves new-name blobs that only the re-encrypted copy names, and a crashed
/// rebase can leave blobs that only its scratch vault, the base image or the pre-rebase copy name.
///
/// True while any of these exists: a file of an interrupted rotation beside `vault.db`
/// (`vault.db.rekey*`, `vault.db.envelope.rekey*`, ADR 0083 §2), the pre-rebase copy, the base
/// image's capture temp file, or an entry of [`SYNC_DIR`] named by [`REBASE_ARTIFACT_PREFIXES`].
/// This is the one place that answers the question; a new swap or rebase file is added here.
#[must_use]
pub fn swap_or_rebase_in_progress(vault_path: &Path) -> bool {
    if rotation_in_flight(vault_path) {
        return true;
    }
    // A rebase swap's journal (and its temp file) beside the vault.
    if let (Some(name), Some(dir)) = (
        vault_path.file_name().and_then(|n| n.to_str()),
        vault_path.parent().or(Some(Path::new("."))),
    ) {
        let rebase = std::fs::read_dir(dir).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|candidate| candidate.starts_with(&format!("{name}.rebase")))
            })
        });
        if rebase {
            return true;
        }
    }
    if pre_rebase_path(vault_path).exists() || base_image_temp_path(vault_path).exists() {
        return true;
    }
    std::fs::read_dir(sync_dir(vault_path)).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            entry.file_name().to_str().is_some_and(|candidate| {
                REBASE_ARTIFACT_PREFIXES
                    .iter()
                    .any(|prefix| candidate.starts_with(prefix))
            })
        })
    })
}

/// Whether a key rotation has left or is writing a file beside the vault at `vault_path`
/// (`vault.db.rekey*`, `vault.db.envelope.rekey*`, ADR 0083 §2). A cutover export refuses while
/// this is true, so a scratch vault is never built under the key being retired.
#[must_use]
pub(crate) fn rotation_in_flight(vault_path: &Path) -> bool {
    let (Some(name), Some(dir)) = (
        vault_path.file_name().and_then(|n| n.to_str()),
        vault_path.parent().or(Some(Path::new("."))),
    ) else {
        return false;
    };
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            entry.file_name().to_str().is_some_and(|candidate| {
                candidate.starts_with(&format!("{name}.rekey"))
                    || candidate.starts_with(&format!("{name}.envelope.rekey"))
            })
        })
    })
}

/// The `sync_base.state` column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncBaseState {
    /// No usable image: none was ever captured, or the one on disk is missing or does not match
    /// the recorded digest.
    NoBase,
    /// `base.db` is the vault as of `base_seq`.
    Ready,
    /// A rebase swap is in flight (bxsbz.7).
    Rebasing,
}

impl SyncBaseState {
    fn parse(text: &str) -> Result<Self, DbError> {
        match text {
            "NoBase" => Ok(Self::NoBase),
            "Ready" => Ok(Self::Ready),
            "Rebasing" => Ok(Self::Rebasing),
            // The column's CHECK rules this out; an unknown word is a newer build's state.
            _ => Err(DbError::UnsupportedSchema),
        }
    }
}

/// What this device has for a rebase to restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseImageStatus {
    /// Sync is not enabled on this device (no `sync_base` row).
    SyncOff,
    /// There is no usable base: rebootstrap pull-first.
    NoBase,
    /// `base.db` exists, matches the recorded digest, and is the vault as of `base_seq`.
    Ready {
        /// The server seq the image corresponds to.
        base_seq: i64,
    },
    /// A rebase swap is in flight; its recovery owns the files.
    Rebasing {
        /// The server seq of the base the swap started from.
        base_seq: i64,
    },
}

/// Why a base image was not taken or advanced. Nothing is written on any of these.
#[derive(Debug, thiserror::Error)]
pub enum BaseImageError {
    /// [`DbWorker::advance_base_image`] on a device that never enabled Sync.
    #[error("Sync is not enabled on this device")]
    SyncNotEnabled,
    /// [`DbWorker::initialize_base_image`] when a base image already exists.
    #[error("a base image already exists")]
    BaseAlreadyExists,
    /// [`DbWorker::advance_base_image`] when there is no usable base to advance (it was lost, or a
    /// swap is in flight): the vault rebootstraps instead.
    #[error("there is no usable base image to advance")]
    NoUsableBase(SyncBaseState),
    /// Unpushed commands remain: a base taken now would contain state the server has not seen.
    #[error("{pending} unpushed command(s) remain in the outbox")]
    OutboxNotEmpty {
        /// How many `sync_outbox` rows exist.
        pending: u64,
    },
    /// The base only moves forward.
    #[error("the base cannot move back from seq {current} to {requested}")]
    SeqWentBack {
        /// The recorded `base_seq`.
        current: i64,
        /// The seq the caller asked for.
        requested: i64,
    },
    /// A server seq is never negative.
    #[error("a base seq cannot be negative")]
    NegativeSeq,
    /// The database or the filesystem failed.
    #[error(transparent)]
    Db(#[from] DbError),
}

impl From<rusqlite::Error> for BaseImageError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Db(error.into())
    }
}

impl From<io::Error> for BaseImageError {
    fn from(error: io::Error) -> Self {
        Self::Db(error.into())
    }
}

/// A base image that was taken, with what it cost (the per-push copy cost bxsbz.7 budgets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseCapture {
    /// The server seq the image corresponds to.
    pub base_seq: i64,
    /// SHA-256 of `base.db`, as recorded in `sync_base.base_digest`.
    pub digest: [u8; 32],
    /// Size of `base.db` after the strip.
    pub image_bytes: u64,
    /// How long the writer lock was held in the first phase: the base and outbox checks, the
    /// checkpoint and the streaming copy.
    pub copy: Duration,
    /// How long the strip took (emptying the secret tables, the vacuum, the sync and the SHA-256
    /// of the result), with the writer free.
    pub strip: Duration,
    /// How long the writer lock was held in the last phase: the record check, the `sync_base`
    /// write, the rename and the directory sync.
    pub seal: Duration,
}

impl BaseCapture {
    /// The time commands were kept waiting for the writer: the first and last phases.
    #[must_use]
    pub fn writer_held(&self) -> Duration {
        self.copy + self.seal
    }
}

#[derive(Debug, Clone, Copy)]
enum Capture {
    Initialize,
    Advance,
}

/// A rekeyed image: the file name under `sync/` and the SHA-256 of its re-encrypted copy
/// (`<name>.rekey-new`), or a removal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RekeyedImage {
    /// `base.db` or `pre-rebase.db`.
    pub file: &'static str,
    /// `Some` hash of the re-encrypted copy; `None` when the image is removed instead.
    pub new_sha256: Option<[u8; 32]>,
    /// The old and new names of every blob the re-encrypted copy's rows name, which the caller
    /// links with the vault's own. Empty when the image is removed.
    pub renames: Vec<BlobRename>,
}

/// A refusal that is about the images, not about a command: it is an I/O-shaped error so it stays
/// out of the command-rejection ledger (`tests/unclassified_sites.rs`).
fn image_error(message: String) -> DbError {
    DbError::Io(io::Error::new(io::ErrorKind::InvalidData, message))
}

/// The base record changed between the phases of a capture: the copy is for a record that is gone.
fn record_moved() -> BaseImageError {
    image_error("the base record changed during the capture".to_owned()).into()
}

pub(crate) fn fsync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// SHA-256 of a file, streamed.
pub(crate) fn sha256_file(path: &Path) -> io::Result<[u8; 32]> {
    let mut reader = BufReader::with_capacity(1 << 20, File::open(path)?);
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().into())
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// The base gate, held (see [`DbWorker::hold_base_gate`]). No accessor: holding it is the point.
#[must_use = "the gate is released when the hold drops"]
pub struct BaseGateHold<'a> {
    _cutover: std::sync::MutexGuard<'a, ()>,
    _gate: std::sync::MutexGuard<'a, ()>,
}

/// The side files SQLite may leave beside an image.
const SIDE_SUFFIXES: [&str; 3] = ["-wal", "-shm", "-journal"];

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_owned();
    os.push(suffix);
    PathBuf::from(os)
}

pub(crate) fn remove_image_files(path: &Path) -> io::Result<()> {
    remove_if_present(path)?;
    for suffix in SIDE_SUFFIXES {
        remove_if_present(&with_suffix(path, suffix))?;
    }
    Ok(())
}

impl KeyMaterial {
    /// Open the image at `path` read-write with this worker's key. The caller owns its journal
    /// mode: an image is a closed, single file.
    pub(crate) fn open_image(&self, path: &Path, flags: OpenFlags) -> Result<Connection, DbError> {
        let conn = crate::open_vault_connection(path, flags)?;
        match self {
            KeyMaterial::Raw(dek) => crate::key_raw(&conn, dek)?,
            KeyMaterial::Passphrase(key) => crate::key_passphrase(&conn, key)?,
        }
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        Ok(conn)
    }
}

/// Empty every secret-bearing table of the image at `path` and vacuum it, leaving one closed file
/// with no side files. `secure_delete` zeroes deleted content and the vacuum rewrites the file, so
/// no free page keeps a credential the live vault once held.
pub(crate) fn strip_secrets(path: &Path, key: &KeyMaterial) -> Result<(), DbError> {
    let conn = key.open_image(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.pragma_update(None, "journal_mode", "DELETE")?;
    conn.pragma_update(None, "secure_delete", "ON")?;
    // The vacuum rebuilds the file through a temporary database. Kept in memory it would hold the
    // whole vault in RAM, which the streaming copy exists to avoid; SQLCipher keys that temporary
    // database like the main one, so a temp file is as encrypted as the image itself.
    conn.pragma_update(None, "temp_store", "FILE")?;
    for table in SECRET_BEARING_TABLES {
        conn.execute(&format!("DELETE FROM {table}"), [])?;
    }
    // Nor the staging of a Create the image already includes (ADR 0074 Addendum L). Pending rows
    // stay.
    conn.execute(
        "DELETE FROM attachment_staging WHERE create_applied = 1",
        [],
    )?;
    conn.execute_batch("VACUUM;")?;
    drop(conn);
    for suffix in SIDE_SUFFIXES {
        if with_suffix(path, suffix).exists() {
            return Err(image_error(format!(
                "a base image left a {suffix} side file"
            )));
        }
    }
    Ok(())
}

impl DbWorker {
    /// Make the first base image: `base.db` becomes this vault as it stands, with the secrets
    /// stripped, `sync_base.base_seq` is `base_seq`, its digest is recorded and the state is
    /// `Ready`. This is the entry point a bootstrapped replica calls (the bootstrap vault IS the
    /// state at `base_seq`) and the one that turns Sync on for an existing vault.
    ///
    /// It refuses, writing nothing, when a base already exists, or when the outbox is not empty.
    /// A vault whose base was lost (state `NoBase`, after a restore) may initialize again.
    ///
    /// # Errors
    /// [`BaseImageError::BaseAlreadyExists`], [`BaseImageError::OutboxNotEmpty`],
    /// [`BaseImageError::NegativeSeq`], or [`BaseImageError::Db`] for a database or file failure.
    pub fn initialize_base_image(&self, base_seq: i64) -> Result<BaseCapture, BaseImageError> {
        self.capture_base_image(Capture::Initialize, base_seq)
    }

    /// Advance the base to `head_seq`: the server head this vault's state corresponds to, known
    /// because the outbox is empty (after an accepted push, or a clean pull).
    ///
    /// The emptiness check and the copy are one critical section under the writer lock, so no
    /// command can land between them. Nothing is written when it refuses.
    ///
    /// # Errors
    /// [`BaseImageError::SyncNotEnabled`], [`BaseImageError::NoUsableBase`],
    /// [`BaseImageError::OutboxNotEmpty`], [`BaseImageError::SeqWentBack`],
    /// [`BaseImageError::NegativeSeq`], or [`BaseImageError::Db`].
    pub fn advance_base_image(&self, head_seq: i64) -> Result<BaseCapture, BaseImageError> {
        self.capture_base_image(Capture::Advance, head_seq)
    }

    /// A capture clears the retained attachment staging of every applied `CreateAttachment` in its
    /// first critical section, before the copy is streamed, so the image does not carry the wrapped
    /// key of an attachment removed since (`personal-cfo-5ymg8.6`, ADR 0074 Addendum L). If the
    /// capture then fails the old base is still the rollback target and still needs those rows, so
    /// they are put back; if it succeeds, a blob only they named is reclaimed.
    fn capture_base_image(&self, mode: Capture, seq: i64) -> Result<BaseCapture, BaseImageError> {
        let mut cleared = Vec::new();
        let result = self.capture_base_image_inner(mode, seq, &mut cleared);
        if cleared.is_empty() {
            return result;
        }
        let guard = self.lock();
        match &result {
            Err(_) => {
                for (id, fields) in &cleared {
                    // Best effort: a row that cannot be put back is reported by the next replay.
                    let _ = crate::attachments::retain_applied_staging(&guard.conn, *id, fields);
                }
            }
            Ok(_) => {
                let dir = crate::attachments::blobs_dir(&self.path);
                if let Ok(keep) = self.blob_keep() {
                    for (_, fields) in &cleared {
                        let _ = crate::attachments::remove_if_unnamed(
                            &dir,
                            &guard.conn,
                            &keep,
                            &fields.storage_id,
                        );
                    }
                }
            }
        }
        result
    }

    fn capture_base_image_inner(
        &self,
        mode: Capture,
        seq: i64,
        cleared: &mut Vec<(
            core_ledger::AttachmentId,
            crate::sync_artifacts::StagedAttachment,
        )>,
    ) -> Result<BaseCapture, BaseImageError> {
        if seq < 0 {
            return Err(BaseImageError::NegativeSeq);
        }
        // One capture at a time: the temp file and the base the phases below reason about are
        // this capture's alone.
        let _one_capture = self
            .base_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let dir = sync_dir(&self.path);
        let final_path = base_image_path(&self.path);
        let temp = base_image_temp_path(&self.path);

        // Phase 0, no writer lock: vouch for the recorded base. A base whose file is gone or
        // changed is no base (the restore rule), so it may be initialized again and cannot be
        // advanced. Hashing the existing base is a full read of it, so it happens before the
        // writer is taken; phase 1 re-reads the record and abandons the capture if it moved.
        let recorded = {
            let guard = self.lock();
            read_base_row(&guard.conn)?
        };
        let really = recorded.as_ref().map(|(_, digest, state)| {
            #[cfg(test)]
            observe::at("verifying");
            verify_base(&self.path, *state, digest.as_deref())
        });

        // Phase 1, under the writer lock: check that the outbox is empty and copy the checkpointed
        // file, in one critical section. No command can land between the check and the copy, so
        // the copy is the vault exactly as the server last saw it. Only the checks and the
        // streaming copy hold the lock.
        let copy = {
            let guard = self.lock();
            let held = Instant::now();
            if guard.state != WorkerState::Healthy {
                return Err(DbError::WorkerUnavailable(guard.state).into());
            }
            let conn = &guard.conn;
            if read_base_row(conn)? != recorded {
                return Err(record_moved());
            }
            match (mode, &recorded, really) {
                (Capture::Initialize, _, None | Some(SyncBaseState::NoBase)) => {}
                (Capture::Initialize, _, Some(_)) => return Err(BaseImageError::BaseAlreadyExists),
                (Capture::Advance, None, _) | (Capture::Advance, _, None) => {
                    return Err(BaseImageError::SyncNotEnabled)
                }
                (Capture::Advance, Some((base_seq, _, _)), Some(state)) => {
                    if state != SyncBaseState::Ready {
                        return Err(BaseImageError::NoUsableBase(state));
                    }
                    if seq < *base_seq {
                        return Err(BaseImageError::SeqWentBack {
                            current: *base_seq,
                            requested: seq,
                        });
                    }
                }
            }
            let pending: i64 =
                conn.query_row("SELECT COUNT(*) FROM sync_outbox", [], |r| r.get(0))?;
            if pending > 0 {
                return Err(BaseImageError::OutboxNotEmpty {
                    pending: pending.unsigned_abs(),
                });
            }
            #[cfg(test)]
            observe::at("checked");

            // Every applied Create is in the state about to be copied (the outbox is empty), so the
            // staging kept for a replay of it goes before the copy: the image never carries it.
            *cleared = crate::attachments::take_applied_staging(conn)?;

            // The checkpoint copies every committed frame into the main file only when no reader
            // holds an older snapshot; a busy result would leave frames behind, so the copy is
            // refused.
            let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
            if busy != 0 {
                return Err(DbError::CheckpointBusy.into());
            }

            fs::create_dir_all(&dir)?;
            remove_image_files(&temp)?;
            if let Err(error) = copy_file_synced(&self.path, &temp) {
                let _ = remove_image_files(&temp);
                return Err(error.into());
            }
            #[cfg(test)]
            observe::at("copied");
            held.elapsed()
        };

        // Phase 2, no lock: the writer is free again. The copy is private to this capture, so it
        // is stripped of credentials, compacted and hashed while commands keep landing.
        let sealed = (|| -> Result<([u8; 32], u64, Duration), BaseImageError> {
            #[cfg(test)]
            observe::at("stripping");
            let started = Instant::now();
            strip_secrets(&temp, &self.key)?;
            File::open(&temp)?.sync_all()?;
            let digest = sha256_file(&temp)?;
            let strip = started.elapsed();
            Ok((digest, fs::metadata(&temp)?.len(), strip))
        })();
        let (digest, image_bytes, strip) = match sealed {
            Ok(done) => done,
            Err(error) => {
                let _ = remove_image_files(&temp);
                return Err(error);
            }
        };

        // Phase 3, under the writer lock: record the base and put the file in place together. The
        // row is written inside a transaction that commits only after the rename, so a failed
        // rename leaves the old record standing. A crash between the two leaves a digest that
        // matches no file, which the next open reads as "no base" (the safe direction).
        let result = (|| -> Result<Duration, BaseImageError> {
            let guard = self.lock();
            let held = Instant::now();
            if guard.state != WorkerState::Healthy {
                return Err(DbError::WorkerUnavailable(guard.state).into());
            }
            let conn = &guard.conn;
            // Nothing but this capture writes the base record, but the check is cheap and keeps
            // the phases honest: a record that moved means the copy is for another base.
            if read_base_row(conn)? != recorded {
                return Err(record_moved());
            }
            let tx = conn.unchecked_transaction()?;
            let now = Utc::now().to_rfc3339();
            tx.execute(
                "INSERT INTO sync_base (singleton, base_seq, base_digest, state, updated_at)
                 VALUES (1, ?1, ?2, 'Ready', ?3)
                 ON CONFLICT (singleton) DO UPDATE SET
                     base_seq = excluded.base_seq, base_digest = excluded.base_digest,
                     state = 'Ready', updated_at = excluded.updated_at",
                params![seq, digest.as_slice(), now],
            )?;
            fs::rename(&temp, &final_path)?;
            fsync_dir(&dir)?;
            tx.commit()?;
            Ok(held.elapsed())
        })();
        let seal = match result {
            Ok(seal) => seal,
            Err(error) => {
                let _ = remove_image_files(&temp);
                return Err(error);
            }
        };
        Ok(BaseCapture {
            base_seq: seq,
            digest,
            image_bytes,
            copy,
            strip,
            seal,
        })
    }

    /// What this device has for a rebase to restore: `base.db` is checked against the digest the
    /// vault recorded for it, so a restored backup, a half-written swap or a hand-edited file all
    /// read as [`BaseImageStatus::NoBase`].
    ///
    /// # Errors
    /// [`DbError::Sqlite`] if the `sync_base` row cannot be read.
    pub fn base_image_status(&self) -> Result<BaseImageStatus, DbError> {
        let guard = self.lock();
        status_of(&guard.conn, &self.path)
    }

    /// Record a lost base: a `Ready` row whose file is missing or whose digest differs becomes
    /// `NoBase` with no digest. Runs on every open, so the recorded state is the truth the
    /// rebase and the push path read. A base that cannot be vouched for is never rebased on.
    pub(crate) fn reconcile_base_image(&self) -> Result<(), DbError> {
        // A capture that died before it stripped its copy leaves a full copy of the vault, secrets
        // included. The vault lease means no capture is running now, so whatever is here is a
        // leftover, whatever the state of the record.
        remove_image_files(&base_image_temp_path(&self.path))?;
        // The same holds for a cutover export's scratch vault (personal-cfo-1cltt.6): a crash left
        // a copy of the vault's data, nothing resumes from it, and while it exists it keeps the
        // orphan-blob sweep standing down.
        remove_image_files(&crate::sync_cutover_source::cutover_scratch_path(
            &self.path,
        ))?;
        // A rebase journal beside the vault means the kernel's recovery has not settled the swap
        // (it runs before any open, under the lease): the scratch vault, the new base image and the
        // `Rebasing` record are the swap's, and nothing here may touch them.
        let swap_unsettled = rebase_journal_path(&self.path).exists();
        if !swap_unsettled {
            // No journal: whatever rebase files are here belong to a rebase that never reached its
            // commit (a crash, or an abort). The lease means none is running. A scratch vault is a
            // full copy of the vault under the current key, so it never outlives its rebase.
            remove_rebase_artifacts(&self.path)?;
        }
        let guard = self.lock();
        let conn = &guard.conn;
        match read_base_row(conn)? {
            None => {
                // Sync is off: an image left beside the vault (an abandoned capture, or one that
                // outlived the row) is stale state that nothing will use.
                remove_image_files(&base_image_path(&self.path))?;
            }
            Some((_, digest, SyncBaseState::Ready)) => {
                if verify_base(&self.path, SyncBaseState::Ready, digest.as_deref())
                    == SyncBaseState::NoBase
                {
                    conn.execute(
                        "UPDATE sync_base
                            SET state = 'NoBase', base_digest = NULL, updated_at = ?1
                          WHERE singleton = 1",
                        params![Utc::now().to_rfc3339()],
                    )?;
                }
            }
            // A `Rebasing` row with no journal is a swap that was undone (it never committed) or
            // that crashed before its journal: this vault is the one the rebase started from and
            // `base.db` is still its base, so the base goes back to `Ready` if the file still
            // matches the recorded digest, and to `NoBase` (the vault rebootstraps pull-first) if
            // it does not. A committed swap never lands here: the vault it installs is `Ready`.
            Some((_, digest, SyncBaseState::Rebasing)) if !swap_unsettled => {
                let restored = verify_base(&self.path, SyncBaseState::Ready, digest.as_deref());
                if restored == SyncBaseState::Ready {
                    conn.execute(
                        "UPDATE sync_base SET state = 'Ready', updated_at = ?1
                          WHERE singleton = 1",
                        params![Utc::now().to_rfc3339()],
                    )?;
                } else {
                    conn.execute(
                        "UPDATE sync_base
                            SET state = 'NoBase', base_digest = NULL, updated_at = ?1
                          WHERE singleton = 1",
                        params![Utc::now().to_rfc3339()],
                    )?;
                }
            }
            Some(_) => {}
        }
        Ok(())
    }

    /// Scrub the credentials of deleted connections from `sync/pre-rebase.db`, the copy of the
    /// live vault a rebase swap keeps (bxsbz.7). A removed token must not live on in it: each
    /// listed connection's secret row is overwritten and deleted and the file is vacuumed. A
    /// missing image is nothing to do. The base image never holds a credential (see
    /// [`strip_secrets`]), so it needs no scrub.
    ///
    /// # Errors
    /// [`DbError`] if the image cannot be opened with the vault's key or written.
    pub fn scrub_pre_rebase_credentials(&self, connections: &[Uuid]) -> Result<(), DbError> {
        let path = pre_rebase_path(&self.path);
        if connections.is_empty() || !path.exists() {
            return Ok(());
        }
        let conn = self
            .key
            .open_image(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.pragma_update(None, "journal_mode", "DELETE")?;
        conn.pragma_update(None, "secure_delete", "ON")?;
        for id in connections {
            conn.execute(
                "UPDATE connector_connection_secrets SET credential = '' WHERE connection_id = ?1",
                params![id],
            )?;
            conn.execute(
                "DELETE FROM connector_connection_secrets WHERE connection_id = ?1",
                params![id],
            )?;
        }
        conn.execute_batch("VACUUM;")?;
        drop(conn);
        fsync_dir(&sync_dir(&self.path))?;
        Ok(())
    }

    /// Re-encrypt the Sync images under `new_dek` for a key rotation, beside the live ones (ADR
    /// 0083 Addendum C). Each existing image becomes `<image>.rekey-new`, written and verified
    /// under the new key, its attachment rows, staged mappings and staging rows moved to the new
    /// key like the vault's; the live image is only read. An image that cannot be re-encrypted (it
    /// is damaged, or not under the current key), or that holds a row which cannot be moved, is
    /// reported for removal instead, so a rotation after a suspected compromise never waits on a
    /// bad image. When `base.db` is re-encrypted and the recorded base is the one on disk, the new
    /// digest is written into `new_db` (the rekeyed copy of the vault) in the same step; a base
    /// that was already lost stays lost.
    ///
    /// The caller journals the result, links the blobs under their new names and swaps the files
    /// at commit.
    ///
    /// # Errors
    /// [`DbError::KeyUnavailable`] in passphrase mode, [`DbError::Io`] (invalid data) if a
    /// `.rekey-new` file already exists, or [`DbError`] for a database or file failure while
    /// writing `new_db`.
    pub fn prepare_rekeyed_images(
        &self,
        new_dek: &Dek,
        new_db: &Path,
    ) -> Result<Vec<RekeyedImage>, DbError> {
        let hold = self.hold_base_gate();
        self.prepare_rekeyed_images_held(new_dek, new_db, &hold)
    }

    /// [`remove_rebase_artifacts`] for a worker that is still open. The cutover export's scratch
    /// carries the rebase prefix, so this waits for an export in flight instead of removing the
    /// file under it. It takes the cutover gate only, which fits the cutover-then-base order.
    ///
    /// # Errors
    /// As [`remove_rebase_artifacts`].
    pub fn abandon_rebase_files(&self) -> io::Result<usize> {
        let _no_export = match self.cutover_gate.try_lock() {
            Ok(gate) => gate,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                // Only a contended gate gets here, so a test can see that the abandon waits.
                #[cfg(test)]
                observe::at("abandon-waiting");
                self.cutover_gate
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
            }
        };
        remove_rebase_artifacts(&self.path)
    }

    /// Take the base gate: the lock every capture holds for its whole run (and every rollback holds
    /// for its check and copy). A key rotation takes it before it copies the vault and holds it
    /// until its images are re-encrypted and recorded, so a capture never lands between the copy of
    /// the vault (which records the base) and the copy of the image (personal-cfo-bxsbz.7, rule 1;
    /// ADR 0083 Addendum C). Held, a capture waits; it is released when the hold drops.
    pub fn hold_base_gate(&self) -> BaseGateHold<'_> {
        // Lock order: the cutover gate first, then the base gate. A cutover export holds the
        // former while its rollback takes the latter, so the reverse order would deadlock.
        let cutover = self
            .cutover_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        BaseGateHold {
            _cutover: cutover,
            _gate: self
                .base_gate
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        }
    }

    /// [`DbWorker::prepare_rekeyed_images`] for a caller that already holds the base gate (it took
    /// it before [`DbWorker::prepare_rekeyed_copy`], so the copy of the vault and of its images are
    /// of one state). The hold proves it; this function never takes the gate itself.
    ///
    /// # Errors
    /// As [`DbWorker::prepare_rekeyed_images`].
    pub fn prepare_rekeyed_images_held(
        &self,
        new_dek: &Dek,
        new_db: &Path,
        _hold: &BaseGateHold<'_>,
    ) -> Result<Vec<RekeyedImage>, DbError> {
        let old_dek = self.dek()?;
        // A leftover capture copy (see `reconcile_base_image`) is a copy of the vault under the key
        // being retired, secrets still in it: it goes before anything is re-encrypted. The gate
        // keeps a capture from recreating it meanwhile.
        remove_image_files(&base_image_temp_path(&self.path))?;
        // A cutover export's scratch vault is under the key being retired too, and the rotation
        // would not re-encrypt it: it goes before anything is re-encrypted. The caller's hold
        // includes the cutover gate, so no export is in flight here, and an export that starts
        // after the hold drops refuses (`rotation_in_flight`), so none recreates it meanwhile.
        remove_image_files(&crate::sync_cutover_source::cutover_scratch_path(
            &self.path,
        ))?;
        // A rebase's scratch vault is a copy of the vault under the key being retired: no rebase
        // can be running (the controller runs one thing at a time), so what is here is a leftover,
        // and it goes before anything is re-encrypted. The rebase is redone.
        remove_rebase_artifacts(&self.path)?;
        let recorded = {
            let guard = self.lock();
            read_base_row(&guard.conn)?
        };
        let mut images = Vec::new();
        for file in [BASE_IMAGE_FILE, PRE_REBASE_FILE] {
            let live = sync_dir(&self.path).join(file);
            if !live.exists() {
                continue;
            }
            let dest = with_suffix(&live, REKEY_NEW_SUFFIX);
            if dest.exists() {
                return Err(image_error("an image rekey copy already exists".to_owned()));
            }
            #[cfg(test)]
            observe::at("rekey-images-exporting");
            // Only an image that cannot be READ under the current key, or that holds a row which
            // cannot be moved to the new one, is dropped; a failure while writing the copy is the
            // rotation's to report, never a reason to lose an image.
            let mut renames = Vec::new();
            let rekeyed = if image_readable(&live, old_dek) {
                export_image(&live, old_dek, new_dek, &dest)?;
                let blobs = attachments::blobs_dir(&self.path);
                match rekey::rewrap_attachments(&dest, old_dek, new_dek, &blobs) {
                    Ok(moved) => {
                        rekey::verify_image_rows(&dest, new_dek)?;
                        seal_rekeyed_image(&dest)?;
                        renames = moved;
                        // Taken after the rewrite: the journal and the vault record these bytes.
                        Some(sha256_file(&dest)?)
                    }
                    Err(RewrapError::Row(_)) => {
                        remove_image_files(&dest)?;
                        None
                    }
                    Err(RewrapError::Other(error)) => return Err(error),
                }
            } else {
                None
            };
            images.push(RekeyedImage {
                file,
                new_sha256: rekeyed,
                renames,
            });
        }
        if let Some(base) = images.iter().find(|i| i.file == BASE_IMAGE_FILE) {
            // Only a base the vault could vouch for before the rotation is vouched for after it.
            // `Rebasing` counts: a vault left mid-swap by a crash (undone at the next open) had a
            // base it vouched for, and re-encrypting must not lose it (bxsbz.7).
            let was_ready = matches!(&recorded,
                Some((_, digest, SyncBaseState::Ready | SyncBaseState::Rebasing))
                if verify_base(&self.path, SyncBaseState::Ready, digest.as_deref())
                    == SyncBaseState::Ready);
            if was_ready {
                let conn = open_new_vault(new_db, new_dek)?;
                match base.new_sha256 {
                    Some(digest) => conn.execute(
                        "UPDATE sync_base SET base_digest = ?1 WHERE singleton = 1",
                        params![digest.as_slice()],
                    )?,
                    None => conn.execute(
                        "UPDATE sync_base SET state = 'NoBase', base_digest = NULL
                          WHERE singleton = 1",
                        [],
                    )?,
                };
                drop(conn);
                for suffix in SIDE_SUFFIXES {
                    if with_suffix(new_db, suffix).exists() {
                        return Err(image_error(format!(
                            "the rekeyed copy left a {suffix} side file"
                        )));
                    }
                }
            }
        }
        Ok(images)
    }
}

/// Open the rekeyed copy of the vault at `path` for the one `sync_base` update, in rollback-journal
/// mode so the write lands in the file.
fn open_new_vault(path: &Path, dek: &Dek) -> Result<Connection, DbError> {
    let conn = crate::open_vault_connection(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    crate::key_raw(&conn, dek)?;
    conn.pragma_update(None, "journal_mode", "DELETE")?;
    Ok(conn)
}

/// Whether the image at `live` opens under `dek` and passes a quick integrity check.
fn image_readable(live: &Path, dek: &Dek) -> bool {
    let check = || -> Result<bool, DbError> {
        let conn = crate::open_vault_connection(live, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        crate::key_raw(&conn, dek)?;
        let result: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        Ok(result == "ok")
    };
    check().unwrap_or(false)
}

/// Write a re-encrypted copy of the image `live` at `dest`: opened with `old_dek`, exported into a
/// database keyed with `new_dek`, then checked by reopening it under the new key.
fn export_image(live: &Path, old_dek: &Dek, new_dek: &Dek, dest: &Path) -> Result<(), DbError> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)?;
    let dest_text = dest
        .to_str()
        .ok_or_else(|| image_error("an image path is not UTF-8".to_owned()))?;
    // Read-write, because the export attaches the destination and an attached database inherits
    // the connection's flags; nothing is written to the image itself.
    let conn = crate::open_vault_connection(live, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    crate::key_raw(&conn, old_dek)?;
    let user_version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    // Attach without a key clause, then key the empty schema, as the vault copy does: the new
    // key never appears in SQL text (personal-cfo-7ie.17).
    conn.execute("ATTACH DATABASE ?1 AS rekeyed", params![dest_text])?;
    if let Err(error) = crate::key_raw_schema(&conn, "rekeyed", new_dek) {
        let _ = conn.execute_batch("DETACH DATABASE rekeyed;");
        return Err(error);
    }
    let exported = conn
        .query_row("SELECT sqlcipher_export('rekeyed')", [], |_| Ok(()))
        .map_err(DbError::from)
        .and_then(|()| {
            conn.execute_batch(&format!("PRAGMA rekeyed.user_version = {user_version};"))
                .map_err(DbError::from)
        });
    let detached = conn.execute_batch("DETACH DATABASE rekeyed;");
    exported?;
    detached?;
    drop(conn);

    let copy = crate::open_vault_connection(dest, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    crate::key_raw(&copy, new_dek)?;
    let integrity: String = copy.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    drop(copy);
    if integrity != "ok" {
        return Err(image_error(
            "a rekeyed image failed integrity_check".to_owned(),
        ));
    }
    seal_rekeyed_image(dest)
}

/// A rekeyed image is one closed file: no side file beside it, and synced.
fn seal_rekeyed_image(dest: &Path) -> Result<(), DbError> {
    for suffix in SIDE_SUFFIXES {
        if with_suffix(dest, suffix).exists() {
            return Err(image_error(format!(
                "a rekeyed image left a {suffix} side file"
            )));
        }
    }
    File::open(dest)?.sync_all()?;
    Ok(())
}

/// Stream `from` to a new file at `to` and sync it.
pub(crate) fn copy_file_synced(from: &Path, to: &Path) -> io::Result<()> {
    let mut reader = BufReader::with_capacity(1 << 20, File::open(from)?);
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    let mut writer = BufWriter::with_capacity(1 << 20, file);
    io::copy(&mut reader, &mut writer)?;
    writer.flush()?;
    writer.get_ref().sync_all()
}

/// The `sync_base` row: `(base_seq, base_digest, state)`.
pub(crate) type BaseRow = (i64, Option<Vec<u8>>, SyncBaseState);

pub(crate) fn read_base_row(conn: &Connection) -> Result<Option<BaseRow>, DbError> {
    let row: Option<(i64, Option<Vec<u8>>, String)> = conn
        .query_row(
            "SELECT base_seq, base_digest, state FROM sync_base WHERE singleton = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    row.map(|(seq, digest, state)| Ok((seq, digest, SyncBaseState::parse(&state)?)))
        .transpose()
}

/// The state a recorded base is really in: `Ready` only when the file on disk hashes to the
/// recorded digest. Any other state is returned as recorded.
fn verify_base(vault_path: &Path, recorded: SyncBaseState, digest: Option<&[u8]>) -> SyncBaseState {
    if recorded != SyncBaseState::Ready {
        return recorded;
    }
    let Some(digest) = digest else {
        return SyncBaseState::NoBase;
    };
    match sha256_file(&base_image_path(vault_path)) {
        Ok(actual) if actual.as_slice() == digest => SyncBaseState::Ready,
        _ => SyncBaseState::NoBase,
    }
}

fn status_of(conn: &Connection, vault_path: &Path) -> Result<BaseImageStatus, DbError> {
    Ok(match read_base_row(conn)? {
        None => BaseImageStatus::SyncOff,
        Some((seq, digest, state)) => match verify_base(vault_path, state, digest.as_deref()) {
            SyncBaseState::NoBase => BaseImageStatus::NoBase,
            SyncBaseState::Ready => BaseImageStatus::Ready { base_seq: seq },
            SyncBaseState::Rebasing => BaseImageStatus::Rebasing { base_seq: seq },
        },
    })
}

/// A test-only observation point inside the capture's critical section: a test installs a closure
/// on its own thread and learns where the code is, so it can look at the world at exactly that
/// step (for example, that a writer on another thread is blocked).
#[cfg(test)]
pub(crate) mod observe {
    use std::cell::RefCell;

    type Observer = Box<dyn Fn(&str)>;
    thread_local! {
        static OBSERVER: RefCell<Option<Observer>> = const { RefCell::new(None) };
    }

    pub(crate) fn install(observer: impl Fn(&str) + 'static) {
        OBSERVER.with(|o| *o.borrow_mut() = Some(Box::new(observer)));
    }

    pub(crate) fn clear() {
        OBSERVER.with(|o| *o.borrow_mut() = None);
    }

    pub(crate) fn at(label: &str) {
        OBSERVER.with(|o| {
            if let Some(observer) = o.borrow().as_ref() {
                observer(label);
            }
        });
    }
}
