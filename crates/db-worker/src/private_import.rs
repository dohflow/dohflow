//! Original-issuer evidence (vault-format D.3). This is local transaction bookkeeping,
//! not part of deterministic apply, and never a decision to publish.

use crate::apply::import_identity::CommitResult;
use crate::apply::restore_question::ClaimResult;
use crate::{payload::PreparedPayload, CommandMeta, DbError, WriteCommand};
use rusqlite::{params, types::ValueRef, Connection, OptionalExtension, Transaction};
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Bind after migration and identity installation. Neither reopen nor a scratch replay
/// may move the boundary. Do not manufacture a replacement for a damaged history.
pub(super) fn bind_epoch(conn: &Connection) -> Result<(), DbError> {
    conn.execute(
        "INSERT INTO private_import_epoch (singleton, vault_id, boundary_op_seq, recorded_at)
         SELECT 1, vault_id, (SELECT COALESCE(MAX(op_seq),0) FROM operation_log), ?1
           FROM vault_metadata WHERE singleton=1
            AND NOT EXISTS (SELECT 1 FROM private_import_epoch)
            AND NOT EXISTS (SELECT 1 FROM private_imports)
            AND NOT EXISTS (SELECT 1 FROM private_import_members)
            AND NOT EXISTS (SELECT 1 FROM private_import_discards)
            AND NOT EXISTS (SELECT 1 FROM sync_publication_units)
            AND NOT EXISTS (SELECT 1 FROM sync_publication_members)",
        [chrono::Utc::now().to_rfc3339()],
    )?;
    Ok(())
}

fn lineage(conn: &Connection) -> Result<Uuid, DbError> {
    Ok(conn.query_row(
        "SELECT e.vault_id FROM private_import_epoch e JOIN vault_metadata v
           ON v.singleton=e.singleton AND v.vault_id=e.vault_id WHERE e.singleton=1",
        [],
        |r| r.get(0),
    )?)
}

// Full stored fields in fixed order, not a size-limited envelope or the requested
// Attach payload (which can alias a different effective record).
fn input_binding(
    conn: &Connection,
    kind: &str,
    batch: Uuid,
    id: Uuid,
) -> Result<[u8; 32], DbError> {
    let sql = match kind {
        "record" => {
            "SELECT id, source_batch_id, external_id, source_hash, normalized_json,
                         parse_confidence_bps, created_at FROM source_records
                       WHERE source_batch_id=?1 AND id=?2"
        }
        "parser_run" => {
            "SELECT id, source_batch_id, parser_name, parser_version, bytes_in,
                             records_out, status, limit_hit, started_at, finished_at
                           FROM parser_runs WHERE source_batch_id=?1 AND id=?2"
        }
        _ => return Err(DbError::PrivateImportInvariant),
    };
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query([batch, id])?;
    let row = rows.next()?.ok_or(DbError::PrivateImportHistory)?;
    let mut hash = Sha256::new();
    hash.update(kind.as_bytes());
    for index in 0..row.as_ref().column_count() {
        match row.get_ref(index)? {
            ValueRef::Null => hash.update([0]),
            ValueRef::Integer(value) => {
                hash.update([1]);
                hash.update(value.to_be_bytes());
            }
            ValueRef::Text(bytes) => {
                hash.update([2]);
                field(&mut hash, bytes);
            }
            ValueRef::Blob(bytes) => {
                hash.update([3]);
                field(&mut hash, bytes);
            }
            ValueRef::Real(_) => return Err(DbError::PrivateImportHistory),
        }
    }
    Ok(hash.finalize().into())
}

fn field(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_be_bytes());
    hash.update(bytes);
}

struct History {
    vault: Uuid,
    batch: Uuid,
}

impl History {
    /// Only an original Create establishes local ownership. Never synthesize it from
    /// a peer or legacy source row. A retired incarnation cannot acquire members.
    fn tracked(&self, tx: &Transaction<'_>, input: bool) -> Result<bool, DbError> {
        let state: Option<(String, bool)> = tx
            .query_row(
                "SELECT p.phase, d.batch_id IS NOT NULL FROM private_imports p
              LEFT JOIN private_import_discards d USING (vault_id, batch_id, local_origin)
              WHERE p.vault_id=?1 AND p.batch_id=?2",
                [self.vault, self.batch],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match state {
            None => Ok(false),
            Some((phase, false)) if !input || phase == "open" => Ok(true),
            Some((_, true)) => Err(DbError::PrivateImportRetired),
            Some((_, false)) => Err(DbError::PrivateImportClosed),
        }
    }

    fn advance_revision(&self, tx: &Transaction<'_>) -> Result<i64, DbError> {
        Ok(tx.query_row(
            "UPDATE private_imports SET revision=revision+1 WHERE vault_id=?1 AND batch_id=?2
             RETURNING revision",
            [self.vault, self.batch],
            |r| r.get(0),
        )?)
    }

    fn attach(&self, tx: &Transaction<'_>, id: Uuid, meta: &CommandMeta) -> Result<(), DbError> {
        let digest = input_binding(tx, "record", self.batch, id)?;
        let prior: Option<Vec<u8>> = tx
            .query_row(
                "SELECT content_digest FROM private_import_members
              WHERE vault_id=?1 AND batch_id=?2 AND kind='record' AND member_id=?3",
                [self.vault, self.batch, id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(prior) = prior {
            return if prior.as_slice() == digest {
                Ok(())
            } else {
                Err(DbError::PrivateImportHistory)
            };
        }
        let ordinal = self.advance_revision(tx)?;
        tx.execute(
            "INSERT INTO private_import_members
              (vault_id,batch_id,kind,member_id,ordinal,owner_id,originating_command_id,
               content_digest,correlation_id,cause_id)
             VALUES (?1,?2,'record',?3,?4,?2,?5,?6,?7,?8)",
            params![
                self.vault,
                self.batch,
                id,
                ordinal,
                meta.command_id,
                digest.as_slice(),
                meta.correlation_id,
                meta.causation_id
            ],
        )?;
        Ok(())
    }
}

pub(super) fn record_run(tx: &Transaction<'_>, batch: Uuid, id: Uuid) -> Result<(), DbError> {
    let vault = lineage(tx)?;
    let history = History { vault, batch };
    if !history.tracked(tx, true)? {
        return Ok(());
    }
    let digest = input_binding(tx, "parser_run", batch, id)?;
    let ordinal = history.advance_revision(tx)?;
    tx.execute(
        "INSERT INTO private_import_members
          (vault_id,batch_id,kind,member_id,ordinal,owner_id,direct_writer,content_digest)
         VALUES (?1,?2,'parser_run',?3,?4,?2,'record_parser_run',?5)",
        params![vault, batch, id, ordinal, digest.as_slice()],
    )?;
    Ok(())
}

pub(super) enum OriginalResult {
    Commit(CommitResult),
    Claim(ClaimResult),
}

pub(super) fn record_command(
    tx: &Transaction<'_>,
    vault: Uuid,
    meta: &CommandMeta,
    prepared: &PreparedPayload,
    entity: Uuid,
    original: Option<OriginalResult>,
) -> Result<(), DbError> {
    let mut result = "applied";
    let mut question = None;
    let mut qualifying_transaction = None;
    let mut qualifying_question = None;
    let (batch, owner, requested) = match &prepared.command {
        WriteCommand::CreateSourceBatch { .. } => (entity, entity, None),
        WriteCommand::UpdateBatchState { batch_id, .. } => (batch_id.as_uuid(), entity, None),
        WriteCommand::AttachSourceRecord { batch_id, id, .. } => {
            (batch_id.as_uuid(), entity, Some(id.as_uuid()))
        }
        WriteCommand::CommitImportedTransaction {
            source_record_id,
            authorization,
            ..
        } => {
            let record = source_record_id.as_uuid();
            let batch = tx.query_row(
                "SELECT source_batch_id FROM source_records WHERE id=?1",
                [record],
                |r| r.get(0),
            )?;
            question = authorization
                .as_ref()
                .map(|a| (a.question_id, i64::from(a.generation)));
            let Some(OriginalResult::Commit(commit)) = original else {
                return Err(DbError::PrivateImportInvariant);
            };
            (result, qualifying_transaction) = match commit {
                CommitResult::NewTransaction => ("new_transaction", Some(entity)),
                CommitResult::Merged => ("merged", Some(entity)),
                CommitResult::Conflict => ("conflict", None),
                CommitResult::Voided => ("voided", None),
                CommitResult::AlreadyPresent => ("already_present", None),
            };
            (batch, record, None)
        }
        WriteCommand::ClaimImportAnyway {
            question_id,
            generation,
            source_record_id,
        } => {
            let Some(OriginalResult::Claim(claim)) = original else {
                return Err(DbError::PrivateImportInvariant);
            };
            question = Some((*question_id, i64::from(*generation)));
            if claim.won {
                result = "claim";
                qualifying_question = question;
            } else {
                result = "stale";
            }
            (claim.batch, source_record_id.as_uuid(), None)
        }
        _ => return Ok(()),
    };
    if lineage(tx)? != vault {
        return Err(DbError::PrivateImportHistory);
    }
    let history = History { vault, batch };
    let ordinal = if matches!(&prepared.command, WriteCommand::CreateSourceBatch { .. }) {
        tx.execute(
            "INSERT INTO private_imports (vault_id,batch_id,local_origin,create_command_id,phase,revision)
             VALUES (?1,?2,?3,?3,'open',1)",params![vault,batch,meta.command_id],
        )?;
        1
    } else {
        if !history.tracked(tx, requested.is_some())? {
            return Ok(());
        }
        history.advance_revision(tx)?
    };
    let mut hash = Sha256::new();
    hash.update(b"command");
    hash.update(meta.command_id.as_bytes());
    field(&mut hash, meta.idempotency_key.as_bytes());
    field(&mut hash, &prepared.bytes);
    hash.update(entity.as_bytes());
    let digest: [u8; 32] = hash.finalize().into();
    tx.execute(
        "INSERT INTO private_import_members
          (vault_id,batch_id,kind,member_id,ordinal,owner_id,originating_command_id,requested_id,
           content_digest,result,correlation_id,cause_id,question_id,question_generation)
         VALUES (?1,?2,'command',?3,?4,?5,?3,?6,?7,?8,?9,?10,?11,?12)",
        params![
            vault,
            batch,
            meta.command_id,
            ordinal,
            owner,
            requested,
            digest.as_slice(),
            result,
            meta.correlation_id,
            meta.causation_id,
            question.map(|q| q.0),
            question.map(|q| q.1)
        ],
    )?;
    if requested.is_some() {
        history.attach(tx, entity, meta)?;
    }
    if qualifying_transaction.is_some() || qualifying_question.is_some() {
        tx.execute(
            "UPDATE private_imports SET qualifying_member_id=?3,qualifying_outcome=?4,
                    qualifying_record_id=?5,qualifying_transaction_id=?6,
                    qualifying_question_id=?7,qualifying_generation=?8
              WHERE vault_id=?1 AND batch_id=?2 AND qualifying_member_id IS NULL",
            params![
                vault,
                batch,
                meta.command_id,
                result,
                owner,
                qualifying_transaction,
                qualifying_question.map(|q| q.0),
                qualifying_question.map(|q| q.1)
            ],
        )?;
    }
    Ok(())
}
