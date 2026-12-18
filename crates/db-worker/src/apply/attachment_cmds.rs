//! The attachment commands (`personal-cfo-5ymg8.6`; ADR 0074 Addendum L, ADR 0073 Addendum P;
//! vault-format.md C.9): `CreateAttachment`, `LinkAttachment` and `UnlinkAttachment`.
//!
//! `attachments` and `attachment_links` are class 1: a document attached on one device appears on
//! the others. The bytes are class 1b and travel as an artifact the peer materializes; this module
//! writes only rows.
//!
//! **What the payload carries.** `CreateAttachment` carries the id (minted by the origin), the file
//! name, the media type and the plaintext length. The storage id, the wrapped content key and the
//! nonces are receiver-local: apply reads them from this device's staging, never from the payload,
//! so each device wraps the content key under its own DEK.
//!
//! **Where the staging is.** An attachment this device imported is staged in `attachment_staging`
//! (keyed by the attachment id) before its Create is dispatched. An attachment a peer sent is
//! staged in `sync_artifacts` by the materializer, keyed by the artifact. Apply reads the first and
//! falls back to the second.
//!
//! **What apply does with the staging afterwards.**
//! - On a vault with a `sync_base` row (Sync is armed) the staging is **kept**, as an
//!   `attachment_staging` row with `create_applied = 1`: a rebase rolls back to the base image and
//!   replays this command, a push seals the artifact from it after the document may have been
//!   removed, and a pulled re-apply over a lagging base must find it again. The base-advance step
//!   clears the rows whose Create the new base includes.
//! - On a vault without one nothing can replay the command, so the staging is deleted in the same
//!   transaction, and the `attachments` row is the only long-lived copy of the key material.
//!
//! **Reading the clock.** `created_at` is the command's `issued_at`, never the wall clock.
//!
//! **Files.** Apply never touches the blob file. The worker unlinks it after the commit once
//! nothing else names it, and the orphan sweep reclaims the rest.

use rusqlite::{params, Connection, OptionalExtension};
use uuid::Uuid;

use super::issued_at_text;
use crate::attachments::{self, CanonicalFields};
use crate::sync_artifacts::{self, MappingError, StagedAttachment};
use crate::{CommandMeta, DbError, RejectCode};
use core_ledger::AttachmentId;

/// The entity kinds a link may name, with the class-1 table whose row the link needs. A new kind
/// is a deliberate addition here (and a bump of the engine version: it changes which payloads
/// apply accepts).
const ATTACHABLE: &[(&str, &str)] = &[("transaction", "ledger_transactions")];

/// Applies [`WriteCommand::CreateAttachment`](crate::WriteCommand). Returns the attachment's id.
pub(crate) fn apply_create(
    tx: &Connection,
    meta: &CommandMeta,
    id: AttachmentId,
    original_filename: Option<&str>,
    mime_type: Option<&str>,
    plaintext_size: u64,
) -> Result<Uuid, DbError> {
    let canonical = CanonicalFields {
        original_filename: original_filename.map(str::to_owned),
        mime_type: mime_type.map(str::to_owned),
        plaintext_size,
    };
    // A row with this id is a redelivery when its logical fields are the command's, never keyed on
    // the storage id (a rekey or another device's wrap changes that without changing the row).
    if let Some(existing) = attachments::canonical_fields(tx, id)? {
        if existing == canonical {
            return Ok(id.as_uuid());
        }
        return Err(DbError::reject(
            RejectCode::PayloadInvalid,
            "an attachment with this id exists with other fields",
        ));
    }

    let staged = match attachments::read_staging(tx, id)? {
        Some(row) => row,
        None => sync_artifacts::staged_for_logical(tx, id.as_uuid().as_bytes())
            .map_err(mapping_error)?
            .ok_or(DbError::ArtifactMissing)?,
    };
    // The artifact's bytes are bound by the log, so the producer's payload and the bytes disagree
    // the same way on every replica: a refusal, not a local fault.
    if staged.plaintext_size != plaintext_size || staged.mime_type.as_deref() != mime_type {
        return Err(DbError::reject(
            RejectCode::PayloadInvalid,
            "the attachment's size or media type is not the staged bytes'",
        ));
    }

    attachments::insert_attachment_fields(
        tx,
        id,
        &attachments::AttachmentFields {
            storage_id: &staged.storage_id,
            wrapped_content_key: &staged.wrapped_content_key,
            content_key_nonce: &staged.content_key_nonce,
            content_nonce: &staged.content_nonce,
            content_alg: &staged.content_alg,
            plaintext_size,
            mime_type,
            original_filename,
            created_at: &issued_at_text(meta),
        },
    )?;
    settle_staging(tx, id, &staged)?;
    Ok(id.as_uuid())
}

/// What happens to the staging a Create consumed (see the module doc): kept as an applied
/// `attachment_staging` row where [`keeps_applied_staging`] says so (armed, or a live genesis), deleted
/// otherwise; the peer's `sync_artifacts`
/// staging is always cleared (on an armed vault it moved into `attachment_staging`).
///
/// Also run after the overlay for a pulled Create (`rebase/effects.rs`), so it is idempotent.
pub(crate) fn settle_staging(
    tx: &Connection,
    id: AttachmentId,
    staged: &StagedAttachment,
) -> Result<(), DbError> {
    if keeps_applied_staging(tx)? {
        attachments::retain_applied_staging(tx, id, staged)?;
    } else {
        attachments::delete_staging(tx, id)?;
    }
    sync_artifacts::clear_staged_for_logical(tx, id.as_uuid().as_bytes()).map_err(mapping_error)?;
    Ok(())
}

/// The settlement of a pulled Create's staging, run again on the overlaid scratch vault
/// (`rebase/effects.rs`): whatever staging the overlay put back is settled as the live apply did.
pub(crate) fn settle_after_overlay(tx: &Connection, id: AttachmentId) -> Result<(), DbError> {
    let staged = match attachments::read_staging(tx, id)? {
        Some(row) => Some(row),
        None => sync_artifacts::staged_for_logical(tx, id.as_uuid().as_bytes())
            .map_err(mapping_error)?,
    };
    if let Some(staged) = staged {
        settle_staging(tx, id, &staged)?;
    }
    Ok(())
}

/// Whether the staging of an applied Create is kept, because something can still replay the Create or
/// seal its artifact: the vault is armed (a `sync_base` row), **or** a genesis is persisted and not
/// terminal (`sync_genesis` in `Persisted`, `Installed` or `Published`). In that window the vault is
/// not armed, yet a Create taken in it is a command of the genesis gap, which arming replays on a
/// scratch copy of the genesis and the producer seals after arming; both read the staging, and
/// nothing else keeps those fields (ADR 0074 Addendum L). A vault with neither deletes the staging at
/// apply. A terminal genesis state (`VaultKnown`, `GenesisResumeLost`) clears the rows it kept
/// (`sync_genesis::advance`).
pub(crate) fn keeps_applied_staging(conn: &Connection) -> Result<bool, DbError> {
    if is_armed(conn)? {
        return Ok(true);
    }
    let state: Option<String> = conn
        .query_row(
            "SELECT state FROM sync_genesis WHERE singleton = 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    Ok(matches!(
        state.as_deref(),
        Some("Persisted" | "Installed" | "Published")
    ))
}

/// Whether Sync is enabled on this vault: a `sync_base` row exists (`sync_state::applied_base_seq`).
pub(crate) fn is_armed(conn: &Connection) -> Result<bool, DbError> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM sync_base WHERE singleton = 1",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Applies [`WriteCommand::LinkAttachment`](crate::WriteCommand). Returns the attachment's id.
pub(crate) fn apply_link(
    tx: &Connection,
    meta: &CommandMeta,
    id: AttachmentId,
    entity_kind: &str,
    entity_id: Uuid,
) -> Result<Uuid, DbError> {
    let Some((_, table)) = ATTACHABLE.iter().find(|(kind, _)| *kind == entity_kind) else {
        return Err(DbError::reject(
            RejectCode::PayloadInvalid,
            "the entity kind cannot carry an attachment",
        ));
    };
    if !attachments::row_exists(tx, id)? {
        return Err(DbError::reject(
            RejectCode::ReferenceMissing,
            "the attachment does not exist",
        ));
    }
    let entity_present: bool = tx.query_row(
        &format!("SELECT EXISTS (SELECT 1 FROM {table} WHERE id = ?1)"),
        params![entity_id],
        |r| r.get(0),
    )?;
    if !entity_present {
        return Err(DbError::reject(
            RejectCode::ReferenceMissing,
            "the entity does not exist",
        ));
    }
    let linked: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM attachment_links
                         WHERE attachment_id = ?1 AND entity_kind = ?2 AND entity_id = ?3)",
        params![id.as_uuid(), entity_kind, entity_id],
        |r| r.get(0),
    )?;
    if !linked {
        attachments::insert_link(tx, id, entity_kind, entity_id, &issued_at_text(meta))?;
        attachments::adjust_ref_count(tx, id, 1)?;
    }
    Ok(id.as_uuid())
}

/// Applies [`WriteCommand::UnlinkAttachment`](crate::WriteCommand). Returns the attachment's id.
///
/// The last link going removes the `attachments` row, which drops the wrapped content key (the
/// crypto-shred). The blob file stays for the caller to unlink after the commit.
pub(crate) fn apply_unlink(
    tx: &Connection,
    id: AttachmentId,
    entity_kind: &str,
    entity_id: Uuid,
) -> Result<Uuid, DbError> {
    let removed = attachments::delete_link(tx, id, entity_kind, entity_id)?;
    if removed > 0 && attachments::adjust_ref_count(tx, id, -1)? == 0 {
        attachments::take_storage_id_and_delete(tx, id)?;
    }
    Ok(id.as_uuid())
}

/// A mapping failure is this device's own state, never a verdict on the command.
fn mapping_error(error: MappingError) -> DbError {
    match error {
        MappingError::Store(e) => DbError::Sqlite(e),
        MappingError::Corrupt => {
            DbError::SelfTestFailed("a stored artifact mapping value is out of range".to_owned())
        }
    }
}
