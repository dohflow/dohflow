//! Encrypted attachment store (personal-cfo-bcj, ADR 0023).
//!
//! Metadata lives in `attachments` / `attachment_links` (SQLCipher-encrypted at
//! rest); the encrypted bytes live in `<vault>/blobs/`, each file named by its
//! keyed [`vault_crypto::StorageId`]. Every attachment has a per-blob content key
//! wrapped under the DEK (ADR 0002 §5).
//!
//! **No plaintext attachment bytes ever leave the vault.** Import encrypts in
//! memory and writes ciphertext via a `.tmp` sibling *inside* `blobs/` followed
//! by an atomic rename — the OS temp dir is never used. Deletion is a
//! crypto-shred: dropping the metadata row removes that row's wrapped copy of the
//! content key. Two attachments may share one blob (the same bytes attached on two
//! devices, AC9), each row holding a wrapped copy of the one content key, so the
//! blob stays readable while any row or staging names it and is permanently
//! undecryptable, and its file removed, with the last.
//!
//! This module holds the SQL + filesystem helpers; the `DbWorker` methods that
//! orchestrate them (supplying the DEK, the writer lock, and the vault path) live
//! in [`crate`].

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use core_ledger::AttachmentId;
use rusqlite::{params, Connection, OptionalExtension};
use uuid::Uuid;
use vault_crypto::{EncryptedBlob, StorageId, WrappedContentKey};

use crate::DbError;

/// The AEAD token recorded per blob (informational; the format is fixed).
pub(crate) const CONTENT_ALG: &str = "AES-256-GCM";

/// AES-GCM nonce length (96-bit), as stored in `content_*_nonce` BLOB columns.
const NONCE_LEN: usize = 12;

/// Display metadata for an attachment — never key material or bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentMeta {
    /// Stable identity (UUIDv7).
    pub id: AttachmentId,
    /// IANA media type, if known at import.
    pub mime_type: Option<String>,
    /// The original filename, stored only inside the encrypted DB.
    pub original_filename: Option<String>,
    /// Plaintext size in bytes.
    pub plaintext_size: u64,
    /// Number of live links from domain entities.
    pub ref_count: u64,
    /// RFC 3339 creation instant.
    pub created_at: String,
}

/// The per-blob crypto fields needed to decrypt an attachment.
pub(crate) struct CryptoFields {
    pub storage_id: String,
    pub wrapped: WrappedContentKey,
    pub content_nonce: [u8; NONCE_LEN],
}

/// The `blobs/` directory beside the vault DB at `db_path`.
pub(crate) fn blobs_dir(db_path: &Path) -> PathBuf {
    db_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("blobs")
}

/// Write `ciphertext` to `blobs/<storage_id>` atomically and **never via the OS
/// temp dir**: a `.tmp` sibling inside `blobs/` is written, fsynced, then
/// renamed (an atomic overwrite). Dedup is handled at the metadata layer
/// ([`find_id_by_storage_id`]); this is only called on the fresh path, so it
/// always writes — overwriting any crash-orphaned file (which would otherwise
/// hold ciphertext under a now-shredded key) with the current ciphertext.
pub(crate) fn write_blob(
    dir: &Path,
    storage_id: &StorageId,
    ciphertext: &[u8],
) -> Result<(), DbError> {
    fs::create_dir_all(dir)?;
    let final_path = dir.join(storage_id.as_str());
    let tmp_path = dir.join(format!("{}.tmp", storage_id.as_str()));
    {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(ciphertext)?;
        file.sync_all()?;
    }
    fs::rename(&tmp_path, &final_path)?;
    Ok(())
}

/// Read the ciphertext for `storage_id` and pair it with its `content_nonce`.
pub(crate) fn read_blob(
    dir: &Path,
    storage_id: &str,
    content_nonce: [u8; NONCE_LEN],
) -> Result<EncryptedBlob, DbError> {
    let ciphertext = fs::read(dir.join(storage_id))?;
    Ok(EncryptedBlob {
        nonce: content_nonce,
        ciphertext,
    })
}

/// Unlink a blob file, treating an already-absent file as success.
pub(crate) fn remove_blob(dir: &Path, storage_id: &str) -> Result<(), DbError> {
    match fs::remove_file(dir.join(storage_id)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(DbError::Io(e)),
    }
}

/// The blob names a Sync image (the base image) holds in its `attachments` rows and staged mappings.
/// The image is the rollback target of a rebase, so a blob only it names must survive a sweep.
/// A table the image's schema predates is simply absent.
pub(crate) fn names_in_image(
    image: &Connection,
) -> Result<std::collections::HashSet<String>, DbError> {
    let has = |table: &str| -> Result<bool, DbError> {
        Ok(image.query_row(
            "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            params![table],
            |r| r.get(0),
        )?)
    };
    let mut names = std::collections::HashSet::new();
    let mut collect = |sql: &str| -> Result<(), DbError> {
        let mut stmt = image.prepare(sql)?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        for name in rows {
            names.insert(name?);
        }
        Ok(())
    };
    if has("attachments")? {
        collect("SELECT storage_id FROM attachments")?;
    }
    if has("sync_artifacts")? {
        collect(
            "SELECT staged_storage_id FROM sync_artifacts WHERE staged_storage_id IS NOT NULL",
        )?;
    }
    if has("attachment_staging")? {
        collect("SELECT storage_id FROM attachment_staging")?;
    }
    Ok(names)
}

/// What keeps a blob file besides the database it is opened beside: a swap or a rebase in progress
/// (the new-name blobs of an interrupted rotation, and any blob only a rebase's scratch vault, the
/// base image or the pre-rebase copy names, are not named by the database), and the names the base
/// image (`sync/base.db`, the rollback target of a rebase) holds. The one place that decides whether
/// a blob may go, for the orphan sweep, an unlink and a materialization's own cleanup (AC9).
#[derive(Debug, Default)]
pub(crate) struct BlobKeep {
    /// Nothing may be removed: a swap or a rebase is in progress.
    pub(crate) hold_all: bool,
    /// The names the base image holds in its rows and stagings.
    pub(crate) image: std::collections::HashSet<String>,
}

/// Whether the database names the blob `name`: an `attachments` row, a staged mapping or a
/// retained `attachment_staging` row (an origin's own staged fields, or a Create's kept until the
/// base image passes it).
pub(crate) fn named_in_db(conn: &Connection, name: &str) -> Result<bool, DbError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM attachments WHERE storage_id = ?1)
             OR EXISTS (SELECT 1 FROM sync_artifacts WHERE staged_storage_id = ?1)
             OR EXISTS (SELECT 1 FROM attachment_staging WHERE storage_id = ?1)",
        params![name],
        |r| r.get(0),
    )?)
}

/// Remove the blob file `name` unless something names it: an `attachments` row, a staged mapping,
/// the base image, or a swap or rebase in progress. A blob is owned by the SET of rows and stagings
/// naming it and goes with the last; the caller holds the writer lock and has already committed the
/// change that removed the last name (never remove before commit). Returns whether it removed.
pub(crate) fn remove_if_unnamed(
    dir: &Path,
    conn: &Connection,
    keep: &BlobKeep,
    name: &str,
) -> Result<bool, DbError> {
    if keep.hold_all || keep.image.contains(name) || named_in_db(conn, name)? {
        return Ok(false);
    }
    remove_blob(dir, name)?;
    Ok(true)
}

/// Remove every file in `dir` that nothing names (D7, `personal-cfo-0g528.2`): the ciphertext of a
/// blob whose key was never committed, or a stale `.tmp`. The caller holds the writer lock, so no
/// import or materialization is between writing its blob and recording its row. Returns how many
/// files were removed.
pub(crate) fn sweep_orphans(
    dir: &Path,
    conn: &Connection,
    keep: &BlobKeep,
) -> Result<usize, DbError> {
    if keep.hold_all {
        return Ok(0);
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(DbError::Io(e)),
    };
    let mut removed = 0;
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if remove_if_unnamed(dir, conn, keep, &name)? {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Whether an `attachments` row with `id` exists.
pub(crate) fn row_exists(conn: &Connection, id: AttachmentId) -> Result<bool, DbError> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM attachments WHERE id = ?1",
            params![id.as_uuid()],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// The attachment id already storing `storage_id`, if any (dedup lookup).
pub(crate) fn find_id_by_storage_id(
    conn: &Connection,
    storage_id: &str,
) -> Result<Option<AttachmentId>, DbError> {
    let id: Option<Uuid> = conn
        .query_row(
            "SELECT id FROM attachments WHERE storage_id = ?1 ORDER BY id LIMIT 1",
            params![storage_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(id.map(AttachmentId::from_uuid))
}

/// The columns of an `attachments` row that its writers supply (`ref_count` starts at 0; links
/// bump it).
pub(crate) struct AttachmentFields<'a> {
    pub storage_id: &'a str,
    pub wrapped_content_key: &'a [u8],
    pub content_key_nonce: &'a [u8],
    pub content_nonce: &'a [u8],
    pub content_alg: &'a str,
    pub plaintext_size: u64,
    pub mime_type: Option<&'a str>,
    pub original_filename: Option<&'a str>,
    pub created_at: &'a str,
}

/// Insert a new attachment metadata row (ref_count starts at 0; links bump it). The one statement
/// that creates an `attachments` row: the import path and the receiver's staged path share it.
pub(crate) fn insert_attachment_fields(
    conn: &Connection,
    id: AttachmentId,
    fields: &AttachmentFields<'_>,
) -> Result<(), DbError> {
    conn.execute(
        "INSERT INTO attachments (
            id, storage_id, wrapped_content_key, content_key_nonce, content_nonce,
            content_alg, plaintext_size, mime_type, original_filename, ref_count,
            created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, ?10)",
        params![
            id.as_uuid(),
            fields.storage_id,
            fields.wrapped_content_key,
            fields.content_key_nonce,
            fields.content_nonce,
            fields.content_alg,
            i64::try_from(fields.plaintext_size).unwrap_or(i64::MAX),
            fields.mime_type,
            fields.original_filename,
            fields.created_at,
        ],
    )?;
    Ok(())
}

/// The logical fields an `attachments` row carries that a `CreateAttachment` payload also carries:
/// what a redelivery is compared on, never `storage_id` or any crypto field (those are
/// receiver-local).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CanonicalFields {
    pub original_filename: Option<String>,
    pub mime_type: Option<String>,
    pub plaintext_size: u64,
}

/// The logical fields of the `attachments` row `id`, or `None` if there is none.
pub(crate) fn canonical_fields(
    conn: &Connection,
    id: AttachmentId,
) -> Result<Option<CanonicalFields>, DbError> {
    Ok(conn
        .query_row(
            "SELECT original_filename, mime_type, plaintext_size FROM attachments WHERE id = ?1",
            params![id.as_uuid()],
            |r| {
                Ok(CanonicalFields {
                    original_filename: r.get(0)?,
                    mime_type: r.get(1)?,
                    plaintext_size: u64::try_from(r.get::<_, i64>(2)?).unwrap_or(0),
                })
            },
        )
        .optional()?)
}

/// Record the staged fields of an attachment this device imported, before its `CreateAttachment` is
/// dispatched. `create_applied` starts at 0.
pub(crate) fn insert_staging(
    conn: &Connection,
    id: AttachmentId,
    fields: &crate::sync_artifacts::StagedAttachment,
) -> Result<(), DbError> {
    conn.execute(
        "INSERT INTO attachment_staging (
            attachment_id, storage_id, wrapped_content_key, content_key_nonce, content_nonce,
            content_alg, plaintext_size, mime_type, create_applied
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0)",
        params![
            id.as_uuid(),
            fields.storage_id,
            fields.wrapped_content_key,
            fields.content_key_nonce,
            fields.content_nonce,
            fields.content_alg,
            i64::try_from(fields.plaintext_size).unwrap_or(i64::MAX),
            fields.mime_type,
        ],
    )?;
    Ok(())
}

/// The staging row of attachment `id`, if there is one.
pub(crate) fn read_staging(
    conn: &Connection,
    id: AttachmentId,
) -> Result<Option<crate::sync_artifacts::StagedAttachment>, DbError> {
    Ok(conn
        .query_row(
            "SELECT storage_id, wrapped_content_key, content_key_nonce, content_nonce, content_alg,
                    plaintext_size, mime_type
               FROM attachment_staging WHERE attachment_id = ?1",
            params![id.as_uuid()],
            |r| {
                Ok(crate::sync_artifacts::StagedAttachment {
                    storage_id: r.get(0)?,
                    wrapped_content_key: r.get(1)?,
                    content_key_nonce: r.get(2)?,
                    content_nonce: r.get(3)?,
                    content_alg: r.get(4)?,
                    plaintext_size: u64::try_from(r.get::<_, i64>(5)?).unwrap_or(0),
                    mime_type: r.get(6)?,
                })
            },
        )
        .optional()?)
}

/// Keep `fields` as the retained staging of `id` with its `CreateAttachment` applied: the row is
/// inserted, or an existing one is marked applied (its fields are the same bytes). A retained row
/// keeps the wrapped content key and pins the blob until the base image passes the Create.
pub(crate) fn retain_applied_staging(
    conn: &Connection,
    id: AttachmentId,
    fields: &crate::sync_artifacts::StagedAttachment,
) -> Result<(), DbError> {
    conn.execute(
        "INSERT INTO attachment_staging (
            attachment_id, storage_id, wrapped_content_key, content_key_nonce, content_nonce,
            content_alg, plaintext_size, mime_type, create_applied
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1)
         ON CONFLICT (attachment_id) DO UPDATE SET create_applied = 1",
        params![
            id.as_uuid(),
            fields.storage_id,
            fields.wrapped_content_key,
            fields.content_key_nonce,
            fields.content_nonce,
            fields.content_alg,
            i64::try_from(fields.plaintext_size).unwrap_or(i64::MAX),
            fields.mime_type,
        ],
    )?;
    Ok(())
}

/// Delete the staging row of `id`. Returns how many rows went.
pub(crate) fn delete_staging(conn: &Connection, id: AttachmentId) -> Result<usize, DbError> {
    Ok(conn.execute(
        "DELETE FROM attachment_staging WHERE attachment_id = ?1",
        params![id.as_uuid()],
    )?)
}

/// Take every retained staging row whose `CreateAttachment` has been applied (delete it and return
/// it): the base image is about to be copied from a state that includes those Creates, so no replay
/// or re-apply will need the staged fields again, and the copy must not carry the wrapped keys of
/// attachments removed since. The caller restores the rows with [`retain_applied_staging`] if the
/// capture then fails (the old base still needs them).
pub(crate) fn take_applied_staging(
    conn: &Connection,
) -> Result<Vec<(AttachmentId, crate::sync_artifacts::StagedAttachment)>, DbError> {
    let tx = conn.unchecked_transaction()?;
    let rows = {
        let mut stmt = tx.prepare(
            "SELECT attachment_id, storage_id, wrapped_content_key, content_key_nonce,
                    content_nonce, content_alg, plaintext_size, mime_type
               FROM attachment_staging WHERE create_applied = 1 ORDER BY attachment_id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                AttachmentId::from_uuid(r.get(0)?),
                crate::sync_artifacts::StagedAttachment {
                    storage_id: r.get(1)?,
                    wrapped_content_key: r.get(2)?,
                    content_key_nonce: r.get(3)?,
                    content_nonce: r.get(4)?,
                    content_alg: r.get(5)?,
                    plaintext_size: u64::try_from(r.get::<_, i64>(6)?).unwrap_or(0),
                    mime_type: r.get(7)?,
                },
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    tx.execute(
        "DELETE FROM attachment_staging WHERE create_applied = 1",
        [],
    )?;
    tx.commit()?;
    Ok(rows)
}

/// Delete the staging rows an import left without a command: `create_applied = 0` and no
/// `attachments` row, which is only what a crash between the import's staging write and its
/// `CreateAttachment` leaves. Called with the writer lock held at unlock, when no import is in
/// flight. Returns how many rows went.
pub(crate) fn clear_orphan_staging(conn: &Connection) -> Result<usize, DbError> {
    Ok(conn.execute(
        "DELETE FROM attachment_staging
          WHERE create_applied = 0
            AND NOT EXISTS (SELECT 1 FROM attachments a WHERE a.id = attachment_id)",
        [],
    )?)
}

/// Insert a link from a domain entity to an attachment.
pub(crate) fn insert_link(
    conn: &Connection,
    id: AttachmentId,
    entity_kind: &str,
    entity_id: Uuid,
    created_at: &str,
) -> Result<(), DbError> {
    conn.execute(
        "INSERT INTO attachment_links (attachment_id, entity_kind, entity_id, created_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![id.as_uuid(), entity_kind, entity_id, created_at],
    )?;
    Ok(())
}

/// Adjust an attachment's `ref_count` by `delta`, returning the new value.
pub(crate) fn adjust_ref_count(
    conn: &Connection,
    id: AttachmentId,
    delta: i64,
) -> Result<i64, DbError> {
    conn.execute(
        "UPDATE attachments SET ref_count = MAX(0, ref_count + ?2) WHERE id = ?1",
        params![id.as_uuid(), delta],
    )?;
    let n: i64 = conn
        .query_row(
            "SELECT ref_count FROM attachments WHERE id = ?1",
            params![id.as_uuid()],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0);
    Ok(n)
}

/// Delete one link, returning the number of rows removed (0 if no such link).
pub(crate) fn delete_link(
    conn: &Connection,
    id: AttachmentId,
    entity_kind: &str,
    entity_id: Uuid,
) -> Result<usize, DbError> {
    let removed = conn.execute(
        "DELETE FROM attachment_links
         WHERE attachment_id = ?1 AND entity_kind = ?2 AND entity_id = ?3",
        params![id.as_uuid(), entity_kind, entity_id],
    )?;
    Ok(removed)
}

/// Crypto-shred: delete the metadata row (dropping its wrapped content key) and return its
/// `storage_id`, so the caller can remove the blob if nothing else names it
/// ([`remove_if_unnamed`]). Returns `None` if the row was already gone.
pub(crate) fn take_storage_id_and_delete(
    conn: &Connection,
    id: AttachmentId,
) -> Result<Option<String>, DbError> {
    let storage_id: Option<String> = conn
        .query_row(
            "SELECT storage_id FROM attachments WHERE id = ?1",
            params![id.as_uuid()],
            |r| r.get(0),
        )
        .optional()?;
    if storage_id.is_some() {
        conn.execute(
            "DELETE FROM attachments WHERE id = ?1",
            params![id.as_uuid()],
        )?;
    }
    Ok(storage_id)
}

/// The crypto fields needed to decrypt attachment `id`.
pub(crate) fn crypto_fields(
    conn: &Connection,
    id: AttachmentId,
) -> Result<Option<CryptoFields>, DbError> {
    conn.query_row(
        "SELECT storage_id, wrapped_content_key, content_key_nonce, content_nonce
         FROM attachments WHERE id = ?1",
        params![id.as_uuid()],
        |r| {
            let storage_id: String = r.get(0)?;
            let ciphertext: Vec<u8> = r.get(1)?;
            let key_nonce: Vec<u8> = r.get(2)?;
            let content_nonce: Vec<u8> = r.get(3)?;
            Ok((storage_id, ciphertext, key_nonce, content_nonce))
        },
    )
    .optional()?
    .map(|(storage_id, ciphertext, key_nonce, content_nonce)| {
        Ok(CryptoFields {
            storage_id,
            wrapped: WrappedContentKey {
                nonce: to_nonce(&key_nonce)?,
                ciphertext,
            },
            content_nonce: to_nonce(&content_nonce)?,
        })
    })
    .transpose()
}

/// The crypto fields and media type of attachment `id` for a producer sealing its artifact: the
/// live row's, or, when the row is gone, the retained `attachment_staging` row's. A push can follow
/// the removal of a document whose attach was never pushed, and the log still carries the Create, so
/// the artifact is produced from the staging (ADR 0074 Addendum L); only an attachment with neither
/// is gone.
pub(crate) fn crypto_fields_retained(
    conn: &Connection,
    id: AttachmentId,
) -> Result<Option<(CryptoFields, Option<String>)>, DbError> {
    if let Some(fields) = crypto_fields(conn, id)? {
        let mime: Option<String> = conn.query_row(
            "SELECT mime_type FROM attachments WHERE id = ?1",
            params![id.as_uuid()],
            |r| r.get(0),
        )?;
        return Ok(Some((fields, mime)));
    }
    let Some(staged) = read_staging(conn, id)? else {
        return Ok(None);
    };
    Ok(Some((
        CryptoFields {
            storage_id: staged.storage_id,
            wrapped: WrappedContentKey {
                nonce: to_nonce(&staged.content_key_nonce)?,
                ciphertext: staged.wrapped_content_key,
            },
            content_nonce: to_nonce(&staged.content_nonce)?,
        },
        staged.mime_type,
    )))
}

/// The attachments linked to a given domain entity, newest first.
pub(crate) fn list_for(
    conn: &Connection,
    entity_kind: &str,
    entity_id: Uuid,
) -> Result<Vec<AttachmentMeta>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT a.id, a.mime_type, a.original_filename, a.plaintext_size,
                a.ref_count, a.created_at
         FROM attachments a
         JOIN attachment_links l ON l.attachment_id = a.id
         WHERE l.entity_kind = ?1 AND l.entity_id = ?2
         ORDER BY a.created_at DESC",
    )?;
    let rows = stmt.query_map(params![entity_kind, entity_id], |r| {
        let id: Uuid = r.get(0)?;
        Ok(AttachmentMeta {
            id: AttachmentId::from_uuid(id),
            mime_type: r.get(1)?,
            original_filename: r.get(2)?,
            plaintext_size: u64::try_from(r.get::<_, i64>(3)?).unwrap_or(0),
            ref_count: u64::try_from(r.get::<_, i64>(4)?).unwrap_or(0),
            created_at: r.get(5)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Convert a stored nonce BLOB to a fixed-size array, rejecting a wrong length
/// (corruption) rather than panicking.
pub(crate) fn to_nonce(bytes: &[u8]) -> Result<[u8; NONCE_LEN], DbError> {
    bytes
        .try_into()
        .map_err(|_| DbError::SelfTestFailed("attachment nonce has wrong length".into()))
}
