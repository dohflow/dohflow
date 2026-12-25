//! Vault key rotation, database side (ADR 0083 §2–§3, personal-cfo-2y8).
//!
//! Rotation never converts the live vault in place. This module builds a
//! **re-encrypted copy** beside it and verifies that copy; the Finance Kernel
//! owns the journal, the envelope, the blob links and the swap (ADR 0083 §2).
//!
//! The copy is made with SQLCipher's `sqlcipher_export` into an attached
//! database keyed with the new DEK, in rollback-journal mode, so that every
//! byte of it lands in the copy's own file — nothing can be stranded in a
//! `-wal` that a later rename would leave behind (ADR 0083 §2, "finalize the
//! copy as one closed file"). Inside the copy, each attachment's content key is
//! re-wrapped under the new DEK and its storage id recomputed under the new
//! addressing subkey (§3). Blob ciphertext and content keys never change.

use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OpenFlags};
use uuid::Uuid;
use vault_crypto::{Dek, WrappedContentKey};
use zeroize::Zeroizing;

use crate::{attachments, migrations, DbError, DbWorker, WorkerState};

/// One attachment blob's on-disk name before and after re-addressing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobRename {
    /// The storage id (file name) under the current DEK.
    pub old: String,
    /// The storage id (file name) under the new DEK.
    pub new: String,
}

/// The side files SQLite may create beside a database file.
const SIDE_SUFFIXES: [&str; 3] = ["-wal", "-shm", "-journal"];

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_owned();
    os.push(suffix);
    PathBuf::from(os)
}

/// Fail unless `path` has no `-wal`, `-shm` or `-journal` sibling.
fn assert_no_side_files(path: &Path) -> Result<(), DbError> {
    for suffix in SIDE_SUFFIXES {
        if with_suffix(path, suffix).exists() {
            return Err(DbError::InvalidCommand(format!(
                "rekeyed copy left a {suffix} side file"
            )));
        }
    }
    Ok(())
}

/// Open `path` keyed with `dek`, in rollback-journal mode, never creating it.
fn open_copy(path: &Path, dek: &Dek, flags: OpenFlags) -> Result<Connection, DbError> {
    let conn = crate::open_vault_connection(path, flags)?;
    crate::key_raw(&conn, dek)?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    Ok(conn)
}

impl DbWorker {
    /// Build a re-encrypted copy of this vault at `dest`, keyed with `new_dek`
    /// (ADR 0083 §2 "Prepare"), and return every attachment's old and new blob
    /// name. The live vault is only read.
    ///
    /// Holds the writer lock throughout, so no write can land between the WAL
    /// checkpoint and the export. On return the copy is one closed file with
    /// no side files, its `user_version` equals the live vault's, and every
    /// attachment row in it is re-wrapped and re-addressed under `new_dek`.
    /// Blob files are not touched: the caller links them under their new names
    /// once its journal lists them.
    ///
    /// # Errors
    /// [`DbError::KeyUnavailable`] in passphrase mode;
    /// [`DbError::WorkerUnavailable`] if the writer is not healthy;
    /// [`DbError::InvalidCommand`] if `dest` already exists or the copy leaves a
    /// side file; [`DbError::Sqlite`] / [`DbError::Crypto`] / [`DbError::Io`]
    /// on an export, crypto or blob-read failure. On error `dest` may exist and
    /// is the caller's to remove.
    pub fn prepare_rekeyed_copy(
        &self,
        new_dek: &Dek,
        dest: &Path,
    ) -> Result<Vec<BlobRename>, DbError> {
        let old_dek = self.dek()?;
        // A genesis that is persisted and not yet published is Sync being enabled: its closure's
        // artifacts are being put under addresses derived from the storage ids this rotation
        // rewrites. Refuse before anything is created (C.9: no code path moves a published
        // artifact's address; the mapping keeps the ids, and a rotation after the enable cannot
        // move them).
        if self.genesis_in_flight()? {
            return Err(DbError::RekeyRefusedGenesisInFlight);
        }
        // Create the destination as an empty file first, atomically refusing an
        // existing one. The writer of an unlocked vault is opened without
        // SQLITE_OPEN_CREATE, and an ATTACH inherits its connection's flags, so
        // it cannot create the file itself; SQLCipher treats an empty file as a
        // new, empty database to key and export into.
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dest)
        {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(DbError::InvalidCommand(
                    "rekey copy destination already exists".to_owned(),
                ))
            }
            Err(error) => return Err(error.into()),
        }
        let blobs = attachments::blobs_dir(&self.path);
        let guard = self.lock();
        if guard.state != WorkerState::Healthy {
            return Err(DbError::WorkerUnavailable(guard.state));
        }
        let conn = &guard.conn;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        let user_version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;

        // Export into an attached database keyed with the new raw DEK. An
        // attached database keeps SQLite's default rollback journal, so the
        // export's writes go straight into `dest`.
        let dest_str = dest
            .to_str()
            .ok_or_else(|| DbError::InvalidCommand("rekey copy path is not UTF-8".to_owned()))?;
        // The new key never appears in SQL text or as a bound parameter (personal-cfo-7ie.17,
        // option 4c): the file is attached WITHOUT a KEY clause, then keyed through
        // `sqlite3_key_v2` on the attached schema, while it is still empty. The order matters
        // (attach, key, export), and `rekey_copy.rs` pins it: the export is written under the new
        // key, reopens only with the new DEK, and the old DEK no longer opens it.
        // The file must still be empty, and nothing may touch the schema between the ATTACH and
        // the keying below: SQLCipher attaches a key-less file under the MAIN key, and it ignores
        // a later `sqlite3_key_v2` once that codec has been used (the export would then be written
        // under the OLD DEK). `open_copy` and `verify_rekeyed_copy` would catch that before the
        // swap; this keeps it from happening at all.
        if std::fs::metadata(dest)?.len() != 0 {
            return Err(DbError::InvalidCommand(
                "rekey copy destination is not empty".to_owned(),
            ));
        }
        conn.execute("ATTACH DATABASE ?1 AS rekeyed", params![dest_str])?;
        if let Err(error) = crate::key_raw_schema(conn, "rekeyed", new_dek) {
            let _ = conn.execute_batch("DETACH DATABASE rekeyed;");
            return Err(error);
        }
        let exported = conn
            .query_row("SELECT sqlcipher_export('rekeyed')", [], |_| Ok(()))
            .map_err(DbError::from)
            .and_then(|()| {
                // `sqlcipher_export` copies schema and rows; the version marker
                // is set explicitly so the copy can never read as a different
                // schema than the vault it came from.
                conn.execute_batch(&format!("PRAGMA rekeyed.user_version = {user_version};"))
                    .map_err(DbError::from)
            });
        let detached = conn.execute_batch("DETACH DATABASE rekeyed;");
        exported?;
        detached?;
        drop(guard);

        let renames = rewrap_attachments(dest, old_dek, new_dek, &blobs)
            .map_err(RewrapError::into_db_error)?;
        assert_no_side_files(dest)?;
        Ok(renames)
    }
}

/// Add `rename` unless the list has it: attachments sharing a blob (AC9), and a staged artifact
/// sharing one with a row, all name one file, and it is linked and renamed once (a second hard link
/// to the new name would fail on the first).
fn push_once(renames: &mut Vec<BlobRename>, rename: BlobRename) {
    if !renames
        .iter()
        .any(|seen| seen.old == rename.old && seen.new == rename.new)
    {
        renames.push(rename);
    }
}

/// Why [`rewrap_attachments`] stopped. The class is set where the failing call is made, never
/// read off the [`DbError`] afterwards.
pub(crate) enum RewrapError {
    /// A row cannot be moved to the new key: a stored nonce is malformed, its content key does not
    /// unwrap, its blob is missing, or the blob does not decrypt under that key.
    Row(DbError),
    /// Any other failure.
    Other(DbError),
}

impl RewrapError {
    fn into_db_error(self) -> DbError {
        match self {
            Self::Row(error) | Self::Other(error) => error,
        }
    }
}

impl From<DbError> for RewrapError {
    fn from(error: DbError) -> Self {
        Self::Other(error)
    }
}

impl From<rusqlite::Error> for RewrapError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Other(error.into())
    }
}

fn row_fault(error: impl Into<DbError>) -> RewrapError {
    RewrapError::Row(error.into())
}

/// Read a row's blob. Only a missing file is the row's fault; any other I/O failure is not.
fn read_row_blob(
    blobs: &Path,
    storage_id: &str,
    content_nonce: [u8; 12],
) -> Result<vault_crypto::EncryptedBlob, RewrapError> {
    attachments::read_blob(blobs, storage_id, content_nonce).map_err(|error| {
        let missing =
            matches!(&error, DbError::Io(io) if io.kind() == std::io::ErrorKind::NotFound);
        if missing {
            RewrapError::Row(error)
        } else {
            RewrapError::Other(error)
        }
    })
}

/// Whether the file has `table`. A Sync image can be older than the vault's schema.
fn has_table(conn: &Connection, table: &str) -> Result<bool, DbError> {
    Ok(conn.query_row(
        "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = ?1",
        params![table],
        |r| r.get(0),
    )?)
}

/// Re-wrap and re-address every attachment row, staged mapping and staging row inside the copy at
/// `dest` (the vault's or a Sync image's), in one transaction, and close the copy (ADR 0083 §3).
pub(crate) fn rewrap_attachments(
    dest: &Path,
    old_dek: &Dek,
    new_dek: &Dek,
    blobs: &Path,
) -> Result<Vec<BlobRename>, RewrapError> {
    let mut conn = open_copy(dest, new_dek, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.pragma_update(None, "journal_mode", "DELETE")?;
    let tx = conn.transaction()?;
    let rows: Vec<(Uuid, String)> = if has_table(&tx, "attachments")? {
        let mut stmt = tx.prepare("SELECT id, storage_id FROM attachments ORDER BY storage_id")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<Result<_, _>>()?
    } else {
        Vec::new()
    };
    let mut renames = Vec::with_capacity(rows.len());
    for (id, old_storage_id) in rows {
        let fields = attachments::crypto_fields(&tx, core_ledger::AttachmentId::from_uuid(id))
            .map_err(|error| match error {
                // The one crypto-field fault: a stored nonce of the wrong length.
                DbError::SelfTestFailed(_) => RewrapError::Row(error),
                other => RewrapError::Other(other),
            })?
            .ok_or(DbError::AttachmentNotFound)?;
        let content_key =
            vault_crypto::unwrap_content_key(old_dek, &fields.wrapped).map_err(row_fault)?;
        let blob = read_row_blob(blobs, &old_storage_id, fields.content_nonce)?;
        let plaintext =
            Zeroizing::new(vault_crypto::decrypt_blob(&content_key, &blob).map_err(row_fault)?);
        let new_storage_id = vault_crypto::storage_id(new_dek, &plaintext);
        let rewrapped: WrappedContentKey =
            vault_crypto::wrap_content_key(new_dek, &content_key).map_err(DbError::from)?;
        tx.execute(
            "UPDATE attachments
                SET storage_id = ?1, wrapped_content_key = ?2, content_key_nonce = ?3
              WHERE id = ?4",
            params![
                new_storage_id.as_str(),
                rewrapped.ciphertext,
                rewrapped.nonce.to_vec(),
                id
            ],
        )?;
        push_once(
            &mut renames,
            BlobRename {
                old: old_storage_id,
                new: new_storage_id.as_str().to_owned(),
            },
        );
    }
    // Storage ids are content-addressed, so a staged blob and an attachment holding the same bytes
    // share one file: it is renamed once.
    for rename in rewrap_staged_artifacts(&tx, old_dek, new_dek, blobs)? {
        push_once(&mut renames, rename);
    }
    // The origin's own staging (and a Create's retained staging) is key material of the same kind.
    for rename in rewrap_attachment_staging(&tx, old_dek, new_dek, blobs)? {
        push_once(&mut renames, rename);
    }
    tx.commit()?;
    drop(conn);
    Ok(renames)
}

/// Re-wrap and re-address the `attachment_staging` rows (`personal-cfo-5ymg8.6`): the crypto fields
/// of an attachment this device imported until its `CreateAttachment` applies, and of an applied
/// one kept until the base image passes it. Like an `attachments` row's they wrap a content key, so
/// nothing may stay wrapped under the retired key, and the blob they name is re-addressed with it.
fn rewrap_attachment_staging(
    tx: &rusqlite::Transaction<'_>,
    old_dek: &Dek,
    new_dek: &Dek,
    blobs: &Path,
) -> Result<Vec<BlobRename>, RewrapError> {
    if !has_table(tx, "attachment_staging")? {
        return Ok(Vec::new());
    }
    type Staged = (Vec<u8>, String, Vec<u8>, Vec<u8>, Vec<u8>);
    let rows: Vec<Staged> = {
        let mut stmt = tx.prepare(
            "SELECT attachment_id, storage_id, wrapped_content_key, content_key_nonce,
                    content_nonce
               FROM attachment_staging ORDER BY storage_id, attachment_id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?;
        rows.collect::<Result<_, _>>()?
    };
    let mut renames = Vec::with_capacity(rows.len());
    for (attachment_id, old_storage_id, wrapped, key_nonce, content_nonce) in rows {
        let wrapped = WrappedContentKey {
            nonce: attachments::to_nonce(&key_nonce).map_err(row_fault)?,
            ciphertext: wrapped,
        };
        let content_key = vault_crypto::unwrap_content_key(old_dek, &wrapped).map_err(row_fault)?;
        let blob = read_row_blob(
            blobs,
            &old_storage_id,
            attachments::to_nonce(&content_nonce).map_err(row_fault)?,
        )?;
        let plaintext =
            Zeroizing::new(vault_crypto::decrypt_blob(&content_key, &blob).map_err(row_fault)?);
        let new_storage_id = vault_crypto::storage_id(new_dek, &plaintext);
        let rewrapped: WrappedContentKey =
            vault_crypto::wrap_content_key(new_dek, &content_key).map_err(DbError::from)?;
        tx.execute(
            "UPDATE attachment_staging
                SET storage_id = ?1, wrapped_content_key = ?2, content_key_nonce = ?3
              WHERE attachment_id = ?4",
            params![
                new_storage_id.as_str(),
                rewrapped.ciphertext,
                rewrapped.nonce.to_vec(),
                attachment_id
            ],
        )?;
        push_once(
            &mut renames,
            BlobRename {
                old: old_storage_id,
                new: new_storage_id.as_str().to_owned(),
            },
        );
    }
    Ok(renames)
}

/// Re-wrap and re-address the crypto fields a received attachment artifact has staged in
/// `sync_artifacts` (personal-cfo-0g528.2, ADR 0083): until the attach command's `apply` creates the
/// `attachments` row from them they are key material like an `attachments` row's, so nothing may
/// stay wrapped under the retired key.
fn rewrap_staged_artifacts(
    tx: &rusqlite::Transaction<'_>,
    old_dek: &Dek,
    new_dek: &Dek,
    blobs: &Path,
) -> Result<Vec<BlobRename>, RewrapError> {
    if !has_table(tx, "sync_artifacts")? {
        return Ok(Vec::new());
    }
    type Staged = (i64, Vec<u8>, String, Vec<u8>, Vec<u8>, Vec<u8>);
    let rows: Vec<Staged> = {
        let mut stmt = tx.prepare(
            "SELECT key_epoch, sync_artifact_id, staged_storage_id, staged_wrapped_content_key,
                    staged_content_key_nonce, staged_content_nonce
               FROM sync_artifacts WHERE staged_storage_id IS NOT NULL
              ORDER BY staged_storage_id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?;
        rows.collect::<Result<_, _>>()?
    };
    let mut renames = Vec::with_capacity(rows.len());
    for (epoch, artifact_id, old_storage_id, wrapped, key_nonce, content_nonce) in rows {
        let wrapped = WrappedContentKey {
            nonce: attachments::to_nonce(&key_nonce).map_err(row_fault)?,
            ciphertext: wrapped,
        };
        let content_key = vault_crypto::unwrap_content_key(old_dek, &wrapped).map_err(row_fault)?;
        let blob = read_row_blob(
            blobs,
            &old_storage_id,
            attachments::to_nonce(&content_nonce).map_err(row_fault)?,
        )?;
        let plaintext =
            Zeroizing::new(vault_crypto::decrypt_blob(&content_key, &blob).map_err(row_fault)?);
        let new_storage_id = vault_crypto::storage_id(new_dek, &plaintext);
        let rewrapped: WrappedContentKey =
            vault_crypto::wrap_content_key(new_dek, &content_key).map_err(DbError::from)?;
        tx.execute(
            "UPDATE sync_artifacts
                SET staged_storage_id = ?1, staged_wrapped_content_key = ?2,
                    staged_content_key_nonce = ?3
              WHERE key_epoch = ?4 AND sync_artifact_id = ?5",
            params![
                new_storage_id.as_str(),
                rewrapped.ciphertext,
                rewrapped.nonce.to_vec(),
                epoch,
                artifact_id
            ],
        )?;
        renames.push(BlobRename {
            old: old_storage_id,
            new: new_storage_id.as_str().to_owned(),
        });
    }
    Ok(renames)
}

/// Verify a prepared rekey copy before it is committed (ADR 0083 §2): it opens
/// read-only under `new_dek`, passes `PRAGMA integrity_check`, passes the same
/// existing-schema inspection every unlock runs, carries `expected_user_version`,
/// and every attachment row unwraps under `new_dek` and names a present file in
/// `blobs`. The copy is opened without changing its journal mode and is left
/// with no side files.
///
/// # Errors
/// [`DbError::InvalidCommand`] naming the failed check, or the underlying
/// [`DbError`] from opening, keying, or reading the copy.
pub fn verify_rekeyed_copy(
    copy: &Path,
    new_dek: &Dek,
    blobs: &Path,
    expected_user_version: i64,
) -> Result<(), DbError> {
    let conn = open_copy(copy, new_dek, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let integrity: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    if integrity != "ok" {
        return Err(DbError::InvalidCommand(
            "rekeyed copy failed integrity_check".to_owned(),
        ));
    }
    migrations::inspect_existing(&conn)?;
    let user_version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if user_version != expected_user_version {
        return Err(DbError::InvalidCommand(format!(
            "rekeyed copy user_version {user_version} != {expected_user_version}"
        )));
    }
    verify_rows(&conn, new_dek, Some(blobs))?;
    drop(conn);
    assert_no_side_files(copy)
}

/// Check that every row of the rekeyed Sync image at `copy` unwraps under `new_dek`. The new blob
/// names are not linked yet, so presence is the caller's commit agreement to check.
pub(crate) fn verify_image_rows(copy: &Path, new_dek: &Dek) -> Result<(), DbError> {
    let conn = open_copy(copy, new_dek, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    verify_rows(&conn, new_dek, None)
}

/// Every attachment row, staged mapping and staging row unwraps under `new_dek` and, with `blobs`
/// given, names a present file there.
fn verify_rows(conn: &Connection, new_dek: &Dek, blobs: Option<&Path>) -> Result<(), DbError> {
    let rows: Vec<(Uuid, String)> = if has_table(conn, "attachments")? {
        let mut stmt = conn.prepare("SELECT id, storage_id FROM attachments")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<Result<_, _>>()?
    } else {
        Vec::new()
    };
    // Every blob a row names, an attachment's or a staged artifact's, must be present.
    let blob_present = |storage_id: &str| -> Result<(), DbError> {
        if blobs.is_some_and(|blobs| !blobs.join(storage_id).is_file()) {
            Err(DbError::InvalidCommand(
                "rekeyed copy names a missing blob".to_owned(),
            ))
        } else {
            Ok(())
        }
    };
    for (id, storage_id) in rows {
        let fields = attachments::crypto_fields(conn, core_ledger::AttachmentId::from_uuid(id))?
            .ok_or(DbError::AttachmentNotFound)?;
        vault_crypto::unwrap_content_key(new_dek, &fields.wrapped)?;
        blob_present(&storage_id)?;
    }
    // A received attachment's staged crypto fields are held to the same standard.
    let staged: Vec<(String, Vec<u8>, Vec<u8>)> = if has_table(conn, "sync_artifacts")? {
        let mut stmt = conn.prepare(
            "SELECT staged_storage_id, staged_wrapped_content_key, staged_content_key_nonce
               FROM sync_artifacts WHERE staged_storage_id IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect::<Result<_, _>>()?
    } else {
        Vec::new()
    };
    for (storage_id, wrapped, key_nonce) in staged {
        let wrapped = WrappedContentKey {
            nonce: attachments::to_nonce(&key_nonce)?,
            ciphertext: wrapped,
        };
        vault_crypto::unwrap_content_key(new_dek, &wrapped)?;
        blob_present(&storage_id)?;
    }
    // So are the `attachment_staging` rows (an origin's staging and a retained one).
    let staging: Vec<(String, Vec<u8>, Vec<u8>)> = if has_table(conn, "attachment_staging")? {
        let mut stmt = conn.prepare(
            "SELECT storage_id, wrapped_content_key, content_key_nonce FROM attachment_staging",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect::<Result<_, _>>()?
    } else {
        Vec::new()
    };
    for (storage_id, wrapped, key_nonce) in staging {
        let wrapped = WrappedContentKey {
            nonce: attachments::to_nonce(&key_nonce)?,
            ciphertext: wrapped,
        };
        vault_crypto::unwrap_content_key(new_dek, &wrapped)?;
        blob_present(&storage_id)?;
    }
    Ok(())
}

/// Free space, in bytes, on the filesystem holding `dir` (ADR 0083 §5 precheck).
///
/// # Errors
/// [`DbError::Io`] if the filesystem cannot be queried.
pub fn available_space(dir: &Path) -> Result<u64, DbError> {
    Ok(fs2::available_space(dir)?)
}

/// The vault's current `user_version` marker, read through the writer.
impl DbWorker {
    /// The live vault's `PRAGMA user_version` (ADR 0083 §2: the rekeyed copy
    /// must carry it exactly).
    ///
    /// # Errors
    /// [`DbError::Sqlite`] if the pragma cannot be read.
    pub fn user_version(&self) -> Result<i64, DbError> {
        Ok(self
            .lock()
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))?)
    }

    /// Total bytes of the live database file (for the §5 disk precheck).
    ///
    /// # Errors
    /// [`DbError::Io`] if the file cannot be stat'ed.
    pub fn database_size(&self) -> Result<u64, DbError> {
        Ok(std::fs::metadata(&self.path)?.len())
    }

    /// Total bytes of the Sync images beside the vault (`sync/base.db`, `sync/pre-rebase.db`),
    /// which a rotation re-encrypts beside the live ones (bxsbz.3). Missing images are zero.
    ///
    /// # Errors
    /// [`DbError::Io`] if an existing image cannot be stat'ed.
    pub fn sync_images_size(&self) -> Result<u64, DbError> {
        let mut total = 0u64;
        for file in [
            crate::base_image::BASE_IMAGE_FILE,
            crate::base_image::PRE_REBASE_FILE,
        ] {
            match std::fs::metadata(crate::base_image::sync_dir(&self.path).join(file)) {
                Ok(metadata) => total = total.saturating_add(metadata.len()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(total)
    }

    /// Total bytes of the attachment blob files (for the §5 disk precheck when
    /// hard links are unavailable). A missing blob directory is zero.
    ///
    /// # Errors
    /// [`DbError::Io`] if the directory cannot be read.
    pub fn blobs_size(&self) -> Result<u64, DbError> {
        let dir = attachments::blobs_dir(&self.path);
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error.into()),
        };
        let mut total = 0u64;
        for entry in entries {
            let metadata = entry?.metadata()?;
            if metadata.is_file() {
                total = total.saturating_add(metadata.len());
            }
        }
        Ok(total)
    }
}
