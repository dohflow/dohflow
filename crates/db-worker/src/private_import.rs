//! Original-issuer evidence (vault-format D.3). This is local transaction bookkeeping,
//! not part of deterministic apply, and never a decision to publish.

use crate::apply::import_identity::CommitResult;
use crate::apply::restore_question::ClaimResult;
use crate::{payload::PreparedPayload, CommandMeta, DbError, WriteCommand};
use rusqlite::{params, types::ValueRef, Connection, OptionalExtension, Transaction};
use sha2::{Digest, Sha256};
use uuid::Uuid;

mod dependencies;
mod finish;
pub(super) use dependencies::{check_staged, record_independent_raise, Dependencies};

pub(super) fn validate_merchant(
    tx: &Transaction<'_>,
    vault: Uuid,
    batch: Uuid,
    revision: i64,
    meta: &CommandMeta,
) -> Result<(), DbError> {
    let matches:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM private_imports p JOIN private_import_members m USING(vault_id,batch_id)
        WHERE p.vault_id=?1 AND p.batch_id=?2 AND p.phase='finished' AND m.kind='command' AND m.member_id=p.create_command_id AND m.cause_id=?3 AND m.correlation_id=?4)",params![vault,batch,meta.causation_id,meta.correlation_id],|r|r.get(0))?;
    if !matches || finish::revision(tx, vault, batch)? != revision {
        return Err(DbError::PrivateImportHistory);
    }
    Ok(())
}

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
    owner: Uuid,
    id: Uuid,
) -> Result<[u8; 32], DbError> {
    let sql = match kind {
        "batch" => "SELECT id, source_type, source_name, file_fingerprint, parser_version,
                 summary_json, imported_at, created_at, connector_connection_id
                 FROM source_batches WHERE id=?1 AND id=?2",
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
        "staged_account" => "SELECT id, source_batch_id, external_name, external_number_hash,
                 proposed_subtype, matched_account_id, created_at FROM staged_accounts
                 WHERE source_batch_id=?1 AND id=?2",
        "staged_transaction" => "SELECT id, source_record_id, proposed_account_id, posted_at,
                 amount_minor, currency, normalized_merchant, description, txn_fingerprint,
                 dedupe_status, commit_status, committed_transaction_id, created_at, transaction_date,
                 imported_category, row_ordinal, flag_reason, flag_matched_transaction_id
                 FROM staged_transactions WHERE source_record_id=?1 AND id=?2",
        // Review may legitimately change the workflow columns before a forced commit.
        "staged_input" => "SELECT id, source_record_id, proposed_account_id, posted_at,
                 amount_minor, currency, normalized_merchant, description, txn_fingerprint,
                 created_at, transaction_date, imported_category, row_ordinal
                 FROM staged_transactions WHERE source_record_id=?1 AND id=?2",
        "staged_balance" => "SELECT id, source_record_id, account_ref, observed_at,
                 balance_minor, currency, created_at FROM staged_balances
                 WHERE source_record_id=?1 AND id=?2",
        _ => return Err(DbError::PrivateImportInvariant),
    };
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query([owner, id])?;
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

/// A missing or mismatched parent cannot turn surviving evidence into a legacy batch.
/// Look across lineages: a foreign vault id is not proof that this batch is untracked.
pub(super) fn has_history(tx: &Transaction<'_>, batch: Uuid) -> Result<bool, DbError> {
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM private_imports WHERE batch_id=?1)
             OR EXISTS(SELECT 1 FROM private_import_members WHERE batch_id=?1)
             OR EXISTS(SELECT 1 FROM private_import_discards WHERE batch_id=?1)
             OR EXISTS(SELECT 1 FROM sync_publication_members WHERE batch_id=?1)",
        [batch],
        |row| row.get(0),
    )?)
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
            None if has_history(tx, self.batch)? => Err(DbError::PrivateImportHistory),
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

    fn owns_record(&self, tx: &Transaction<'_>, id: Uuid, digest: &[u8]) -> Result<bool, DbError> {
        let prior: Option<(Option<Uuid>, Vec<u8>)> = tx
            .query_row(
                "SELECT owner_id, content_digest FROM private_import_members
              WHERE vault_id=?1 AND batch_id=?2 AND kind='record' AND member_id=?3",
                [self.vault, self.batch, id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match prior {
            None => Ok(false),
            Some((Some(owner), prior)) if owner == self.batch && prior.as_slice() == digest => {
                Ok(true)
            }
            Some(_) => Err(DbError::PrivateImportHistory),
        }
    }

    fn attach(&self, tx: &Transaction<'_>, id: Uuid, meta: &CommandMeta) -> Result<(), DbError> {
        let digest = input_binding(tx, "record", self.batch, id)?;
        if self.owns_record(tx, id, &digest)? {
            return Ok(());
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

/// One direct pass, under the same writer transaction as its input rows.
pub(super) struct DirectInput<'a, 'conn> {
    tx: &'a Transaction<'conn>,
    history: Option<History>,
    writer: &'static str,
}

impl<'a, 'conn> DirectInput<'a, 'conn> {
    pub(super) fn begin(
        tx: &'a Transaction<'conn>,
        batch: Uuid,
        writer: &'static str,
    ) -> Result<Self, DbError> {
        let history = History {
            vault: lineage(tx)?,
            batch,
        };
        let tracked = history.tracked(tx, true)?;
        Ok(Self {
            tx,
            history: tracked.then_some(history),
            writer,
        })
    }

    pub(super) fn record(&self, requested: Uuid, effective: Uuid) -> Result<(), DbError> {
        let Some(history) = &self.history else {
            return Ok(());
        };
        if requested == effective {
            return self.child("record", history.batch, effective);
        }
        // A deduped row is not ours to re-parent or backfill. Validate the
        // original binding before adding children under its effective id.
        let digest = input_binding(self.tx, "record", history.batch, effective)?;
        if !history.owns_record(self.tx, effective, &digest)? {
            return Err(DbError::PrivateImportHistory);
        }
        let ordinal = history.advance_revision(self.tx)?;
        self.tx.execute(
            "INSERT INTO private_import_members
             (vault_id,batch_id,kind,member_id,ordinal,owner_id,requested_id,direct_writer,content_digest)
             VALUES (?1,?2,'operation',?3,?4,?5,?3,?6,?7)",
            params![history.vault,history.batch,requested,ordinal,effective,self.writer,digest.as_slice()],
        )?;
        Ok(())
    }

    /// Capture the actual member tail, not a possibly advanced revision counter.
    /// A subsequent command must find that exact revision under its own lock.
    pub(super) fn cursor(&self) -> Result<Option<InputCursor>, DbError> {
        let Some(h) = &self.history else {
            return Ok(None);
        };
        let cursor = self
            .tx
            .query_row(
                "SELECT p.local_origin, max(m.ordinal) FROM private_imports p
             JOIN private_import_members m USING(vault_id,batch_id)
             WHERE p.vault_id=?1 AND p.batch_id=?2 GROUP BY p.local_origin",
                [h.vault, h.batch],
                |r| {
                    Ok(InputCursor {
                        vault: h.vault,
                        origin: r.get(0)?,
                        revision: r.get(1)?,
                    })
                },
            )
            .optional()?
            .ok_or(DbError::PrivateImportHistory)?;
        Ok(Some(cursor))
    }

    pub(super) fn child(&self, kind: &str, owner: Uuid, id: Uuid) -> Result<(), DbError> {
        let Some(history) = &self.history else {
            return Ok(());
        };
        let digest = input_binding(self.tx, kind, owner, id)?;
        let immutable = (kind == "staged_transaction")
            .then(|| input_binding(self.tx, "staged_input", owner, id))
            .transpose()?;
        let ordinal = history.advance_revision(self.tx)?;
        self.tx.execute(
            "INSERT INTO private_import_members
              (vault_id,batch_id,kind,member_id,ordinal,owner_id,direct_writer,content_digest,pre_effect_image)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                history.vault,
                history.batch,
                kind,
                id,
                ordinal,
                owner,
                self.writer,
                digest.as_slice(),
                immutable.as_ref().map(|bytes| bytes.as_slice())
            ],
        )?;
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) struct InputCursor {
    vault: Uuid,
    origin: Uuid,
    revision: i64,
}

impl InputCursor {
    pub(super) fn validate_upload(
        &self,
        tx: &Transaction<'_>,
        vault: Uuid,
        batch: Uuid,
        fingerprint: &str,
    ) -> Result<(), DbError> {
        let history = History { vault, batch };
        if self.vault != vault || lineage(tx)? != vault || !history.tracked(tx, true)? {
            return Err(DbError::PrivateImportHistory);
        }
        let matches: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM private_imports p
             JOIN source_batches b ON b.id=p.batch_id
             WHERE p.vault_id=?1 AND p.batch_id=?2 AND p.local_origin=?3
               AND p.revision=?4 AND b.file_fingerprint=?5
               AND p.revision=(SELECT max(m.ordinal) FROM private_import_members m
                               WHERE m.vault_id=p.vault_id AND m.batch_id=p.batch_id))",
            params![vault, batch, self.origin, self.revision, fingerprint],
            |r| r.get(0),
        )?;
        if !matches {
            return Err(DbError::PrivateImportHistory);
        }
        Ok(())
    }

    pub(super) fn applied(&mut self) {
        // The committed command appended exactly one member.
        self.revision += 1;
    }
}

/// Issuer-only context. No local staging identity travels in the payload.
pub(super) struct Promotion {
    pub(super) batch: Uuid,
    pub(super) record: Uuid,
    pub(super) staged: Uuid,
    pub(super) cursor: Option<InputCursor>,
}

impl Promotion {
    pub(super) fn validate(&self, tx: &Transaction<'_>, vault: Uuid) -> Result<(), DbError> {
        let h = History {
            vault,
            batch: self.batch,
        };
        if lineage(tx)? != vault || h.tracked(tx, true)? != self.cursor.is_some() {
            return Err(DbError::PrivateImportHistory);
        }
        let Some(cursor) = self.cursor else {
            return Ok(()); // Legacy or peer input has no local Create.
        };
        let record = input_binding(tx, "record", self.batch, self.record)?;
        let staged = input_binding(tx, "staged_balance", self.record, self.staged)?;
        let matches: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM private_imports p
             JOIN private_import_members m USING(vault_id,batch_id)
             WHERE p.vault_id=?1 AND p.batch_id=?2 AND p.local_origin=?3 AND p.revision=?4
               AND m.kind='staged_balance' AND m.member_id=?5 AND m.owner_id=?6
               AND m.direct_writer='stage_sync_batch' AND m.content_digest=?7 AND m.ordinal<=p.revision)",
            params![vault, self.batch, cursor.origin, cursor.revision, self.staged, self.record, staged.as_slice()],
            |r| r.get(0),
        )?;
        if vault != cursor.vault || !matches || !h.owns_record(tx, self.record, &record)? {
            return Err(DbError::PrivateImportHistory);
        }
        Ok(())
    }

    fn consume(&self, tx: &Transaction<'_>) -> Result<(), DbError> {
        if tx.execute(
            "DELETE FROM staged_balances WHERE id=?1 AND source_record_id=?2
             AND EXISTS(SELECT 1 FROM source_records WHERE id=?2 AND source_batch_id=?3)",
            [self.staged, self.record, self.batch],
        )? != 1
        {
            return Err(DbError::PrivateImportHistory);
        }
        Ok(())
    }
}

pub(super) enum OriginalResult {
    Finish(i64),
    Merchant(Uuid),
    Confirm(Vec<Uuid>),
    Repoint(Vec<Uuid>),
    Raise(Uuid, crate::apply::restore_question::RaiseEffect),
    Promotion(Promotion),
    Staged(crate::apply::ingestion_cmds::StagedResult),
    Commit(CommitResult),
    Claim(ClaimResult),
}

fn command_binding(command: Uuid, key: &str, payload: &[u8], entity: Uuid) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"command");
    hash.update(command.as_bytes());
    field(&mut hash, key.as_bytes());
    field(&mut hash, payload);
    hash.update(entity.as_bytes());
    hash.finalize().into()
}

// Also bind the batch a member was issued under, so swapped or re-parented rows
// no longer verify. This detects damage, not rewriting by a vault-key holder.
fn member_binding(batch: Uuid, command: &[u8; 32]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"member");
    hash.update(batch.as_bytes());
    hash.update(command);
    hash.finalize().into()
}

pub(super) fn record_command(
    tx: &Transaction<'_>,
    vault: Uuid,
    meta: &CommandMeta,
    prepared: &PreparedPayload,
    entity: Uuid,
    original: Option<OriginalResult>,
    mut dependencies: Dependencies,
) -> Result<(), DbError> {
    if matches!(prepared.command, WriteCommand::RaiseRestoreQuestion { .. }) && original.is_none() {
        return Ok(());
    }
    dependencies.resolve(tx, vault, &prepared.command, original.as_ref())?;
    let mut finish = None;
    let mut result = "applied";
    let question = dependencies.question;
    let mut qualifying_transaction = None;
    let mut qualifying_question = None;
    let (batch, owner, requested) = match &prepared.command {
        WriteCommand::RaiseRestoreQuestion { .. } => {
            let Some(OriginalResult::Raise(batch, _)) = original else {
                return Ok(()); // No upload context: never guess from a fingerprint.
            };
            (batch, batch, None)
        }
        WriteCommand::RecordConnectorBalance { .. } => {
            let Some(OriginalResult::Promotion(promotion)) = original else {
                return Ok(()); // Standalone command, no staged input.
            };
            promotion.consume(tx)?;
            (promotion.batch, promotion.staged, None)
        }
        WriteCommand::CreateSourceBatch { .. } => {
            dependencies.image = Some(input_binding(tx, "batch", entity, entity)?.to_vec());
            (entity, entity, None)
        }
        WriteCommand::UpdateBatchState {
            batch_id, status, ..
        } => {
            if let Some(OriginalResult::Finish(expected)) = original {
                if finish::revision(tx, vault, batch_id.as_uuid())? != expected {
                    return Err(DbError::PrivateImportHistory);
                }
                finish = Some((expected, status));
            }
            (batch_id.as_uuid(), entity, None)
        }
        WriteCommand::AttachSourceRecord { batch_id, id, .. } => {
            (batch_id.as_uuid(), entity, Some(id.as_uuid()))
        }
        WriteCommand::CommitStaged {
            staged_transaction_id,
            ..
        }
        | WriteCommand::SkipStaged {
            staged_transaction_id,
        } => {
            let Some(OriginalResult::Staged(staged)) = original else {
                return Err(DbError::PrivateImportInvariant);
            };
            if staged.staged_id != staged_transaction_id.as_uuid() {
                return Err(DbError::PrivateImportHistory);
            }
            check_staged(tx, vault, staged.staged_id, staged.record)?;
            let batch = tx.query_row(
                "SELECT source_batch_id FROM source_records WHERE id=?1",
                [staged.record],
                |r| r.get(0),
            )?;
            dependencies.image = Some(
                serde_json::to_vec(&staged.image()).map_err(|_| DbError::PrivateImportInvariant)?,
            );
            if let crate::apply::ingestion_cmds::StagedOutcome::Committed { transaction_id } =
                staged.outcome
            {
                result = "new_transaction";
                qualifying_transaction = Some(transaction_id);
            }
            (batch, staged.record, None)
        }
        WriteCommand::CommitImportedTransaction {
            source_record_id, ..
        } => {
            let record = source_record_id.as_uuid();
            let batch = tx.query_row(
                "SELECT source_batch_id FROM source_records WHERE id=?1",
                [record],
                |r| r.get(0),
            )?;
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
            source_record_id, ..
        } => {
            let Some(OriginalResult::Claim(claim)) = original else {
                return Err(DbError::PrivateImportInvariant);
            };
            if claim.won {
                result = "claim";
                qualifying_question = question;
            } else {
                result = "stale";
            }
            (claim.batch, source_record_id.as_uuid(), None)
        }
        _ => {
            let Some(batch) = dependencies.batches.pop_first() else {
                return Ok(());
            };
            (batch, entity, None)
        }
    };
    if lineage(tx)? != vault {
        return Err(DbError::PrivateImportHistory);
    }
    let digest = command_binding(
        meta.command_id,
        &meta.idempotency_key,
        &prepared.bytes,
        entity,
    );
    dependencies.batches.remove(&batch);
    for target in std::iter::once(batch).chain(dependencies.batches) {
        let primary = target == batch;
        let history = History {
            vault,
            batch: target,
        };
        let ordinal = if matches!(&prepared.command, WriteCommand::CreateSourceBatch { .. }) {
            tx.execute(
            "INSERT INTO private_imports (vault_id,batch_id,local_origin,create_command_id,phase,revision)
             VALUES (?1,?2,?3,?3,'open',1)",params![vault,batch,meta.command_id],
        )?;
            1
        } else {
            if !history.tracked(tx, requested.is_some())? {
                if finish.is_some() {
                    return Err(DbError::PrivateImportHistory);
                }
                continue;
            }
            if primary
                && matches!(
                    prepared.command,
                    WriteCommand::CommitImportedTransaction { .. }
                        | WriteCommand::CommitStaged { .. }
                        | WriteCommand::SkipStaged { .. }
                        | WriteCommand::ClaimImportAnyway { .. }
                )
            {
                if !history.owns_record(tx, owner, &input_binding(tx, "record", batch, owner)?)? {
                    return Err(DbError::PrivateImportHistory);
                }
                if question.is_some() {
                    history.check_closed(tx)?;
                }
            }
            history.advance_revision(tx)?
        };
        tx.execute(
        "INSERT INTO private_import_members
          (vault_id,batch_id,kind,member_id,ordinal,owner_id,originating_command_id,requested_id,
           content_digest,result,correlation_id,cause_id,question_id,question_generation,pre_effect_image)
         VALUES (?1,?2,'command',?3,?4,?5,?3,?6,?7,?8,?9,?10,?11,?12,?13)",
        params![
            vault,
            target,
            meta.command_id,
            ordinal,
            owner,
            requested,
            member_binding(target, &digest).as_slice(),
            result,
            meta.correlation_id,
            meta.causation_id,
            question.map(|q| q.0),
            question.map(|q| q.1),
            dependencies.image
        ],
    )?;
        if !primary {
            continue;
        }
        if let Some((expected, status)) = finish {
            history.finish(tx, expected, status)?;
        }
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
    }
    Ok(())
}
