//! Local dependency evidence. A question is not a file name or a batch id.
use super::{History, OriginalResult};
use crate::apply::restore_question::{disposition_id, question_id, RaiseEffect};
use crate::{DbError, WriteCommand};
use core_ids::{DerivedIds, FileFingerprint};
use rusqlite::{params, OptionalExtension, Transaction};
use std::collections::BTreeSet;
use uuid::Uuid;

#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct Image {
    disposition_id: Uuid,
    subject_id: Uuid,
    kind: String,
    status: String,
    generation: i64,
    outcome: Option<String>,
    claimed_source_batch_id: Option<Uuid>,
    detail: Option<String>,
    created_at: String,
    decided_at: Option<String>,
}

fn read(tx: &Transaction<'_>, id: Uuid) -> Result<Option<Image>, DbError> {
    Ok(tx
        .query_row(
            "SELECT disposition_id, subject_id, kind, status, generation, outcome,
                claimed_source_batch_id, detail, created_at, decided_at
           FROM import_dispositions WHERE disposition_id=?1",
            [id],
            |r| {
                Ok(Image {
                    disposition_id: r.get(0)?,
                    subject_id: r.get(1)?,
                    kind: r.get(2)?,
                    status: r.get(3)?,
                    generation: r.get(4)?,
                    outcome: r.get(5)?,
                    claimed_source_batch_id: r.get(6)?,
                    detail: r.get(7)?,
                    created_at: r.get(8)?,
                    decided_at: r.get(9)?,
                })
            },
        )
        .optional()?)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Transition {
    effect: String,
    before: Option<Image>,
    after: Option<Image>,
}

#[derive(Default)]
pub(crate) struct Dependencies {
    pub(super) batches: BTreeSet<Uuid>,
    pub(super) question: Option<(Uuid, i64)>,
    pub(super) image: Option<Vec<u8>>,
    before: Option<Image>,
    disposition: Option<Uuid>,
}

impl Dependencies {
    pub(crate) fn capture(
        tx: &Transaction<'_>,
        ids: &DerivedIds,
        cmd: &WriteCommand,
    ) -> Result<Self, DbError> {
        let mut dep = Self::default();
        let q = match cmd {
            WriteCommand::RaiseRestoreQuestion { file_fingerprint } => {
                // Leave malformed payloads to shared apply and its existing rejection code.
                let Ok(fp) = FileFingerprint::parse(file_fingerprint) else {
                    return Ok(dep);
                };
                question_id(ids, &fp)?
            }
            WriteCommand::DismissRestore {
                question_id,
                generation,
            }
            | WriteCommand::ConfirmRestore {
                question_id,
                generation,
                ..
            }
            | WriteCommand::ClaimImportAnyway {
                question_id,
                generation,
                ..
            } => {
                dep.question = Some((*question_id, i64::from(*generation)));
                *question_id
            }
            WriteCommand::CommitImportedTransaction {
                authorization: Some(a),
                ..
            } => {
                dep.question = Some((a.question_id, i64::from(a.generation)));
                a.question_id
            }
            _ => return Ok(dep),
        };
        let id = disposition_id(ids, q)?;
        dep.before = read(tx, id)?;
        dep.disposition = Some(id);
        Ok(dep)
    }

    fn add_transaction(&mut self, tx: &Transaction<'_>, id: Uuid) -> Result<(), DbError> {
        let mut stmt = tx.prepare(
            "SELECT sr.source_batch_id FROM source_provenance_links pl
               JOIN source_records sr ON sr.id=pl.source_record_id
              WHERE pl.entity_type='ledger_transaction' AND pl.relationship='created_from'
                AND pl.entity_id=?1",
        )?;
        for batch in stmt.query_map([id], |r| r.get::<_, Uuid>(0))? {
            self.batches.insert(batch?);
        }
        Ok(())
    }

    pub(super) fn resolve(
        &mut self,
        tx: &Transaction<'_>,
        vault: Uuid,
        cmd: &WriteCommand,
        original: Option<&OriginalResult>,
    ) -> Result<(), DbError> {
        match original {
            Some(OriginalResult::Repoint(batches)) => self.batches.extend(batches),
            Some(OriginalResult::Confirm(originals)) => {
                for id in originals {
                    self.add_transaction(tx, *id)?;
                }
            }
            Some(OriginalResult::Merchant(batch)) => {
                self.batches.insert(*batch);
            }
            _ => {}
        }
        if let WriteCommand::ApplyMerchantMemory { assignments } = cmd {
            for assignment in assignments {
                self.add_transaction(tx, assignment.transaction_id.as_uuid())?;
            }
        }
        let Some(id) = self.disposition else {
            return Ok(());
        };
        let after = read(tx, id)?;
        let effect = if let Some(OriginalResult::Raise(_, effect)) = original {
            if !matches!(effect, RaiseEffect::Suppressed) {
                let row = after
                    .as_ref()
                    .filter(|r| r.status == "pending" && r.kind == "restore_question")
                    .ok_or(DbError::PrivateImportHistory)?;
                self.question = Some((row.subject_id, row.generation));
            }
            match effect {
                RaiseEffect::Raised => "raised",
                RaiseEffect::Pending => "pending",
                RaiseEffect::Suppressed => "suppressed",
            }
        } else {
            if let Some(row) = self
                .before
                .as_ref()
                .filter(|row| self.question == Some((row.subject_id, row.generation)))
            {
                if let Some(batch) = row.claimed_source_batch_id {
                    self.batches.insert(batch);
                }
                // A pending no-op on an accepted question does not own it. Only
                // a transition still present in the applied audit can be a parent.
                let mut stmt=tx.prepare("SELECT m.batch_id,m.pre_effect_image FROM private_import_members m
                    JOIN audit_events a ON a.command_id=m.member_id AND a.event_type='import.restore_question_raised'
                    JOIN operation_log l ON l.command_id=m.member_id AND l.operation_type='raise_restore_question'
                    WHERE m.vault_id=?1 AND m.kind='command' AND m.question_id=?2 AND m.question_generation=?3")?;
                let mut parent = None;
                for item in stmt.query_map(params![vault, row.subject_id, row.generation], |r| {
                    Ok((r.get::<_, Uuid>(0)?, r.get::<_, Vec<u8>>(1)?))
                })? {
                    let (batch, bytes) = item?;
                    let saved: Transition = serde_json::from_slice(&bytes)
                        .map_err(|_| DbError::PrivateImportHistory)?;
                    if saved.effect == "raised"
                        && saved.after.as_ref().is_some_and(|old| {
                            old.disposition_id == id
                                && old.generation == row.generation
                                && old.created_at == row.created_at
                        })
                        && parent.replace(batch).is_some()
                    {
                        return Err(DbError::PrivateImportHistory);
                    }
                }
                if let Some(batch) = parent {
                    self.batches.insert(batch);
                }
            }
            if after == self.before {
                "unchanged"
            } else {
                "answered"
            }
        };
        self.image = Some(
            serde_json::to_vec(&Transition {
                effect: effect.into(),
                before: self.before.take(),
                after,
            })
            .map_err(|_| DbError::PrivateImportInvariant)?,
        );
        Ok(())
    }
}

pub(crate) fn check_staged(
    tx: &Transaction<'_>,
    vault: Uuid,
    staged: Uuid,
    record: Uuid,
) -> Result<(), DbError> {
    let batch = tx
        .query_row(
            "SELECT r.source_batch_id FROM staged_transactions s
           JOIN source_records r ON s.source_record_id=r.id WHERE s.id=?1 AND r.id=?2",
            [staged, record],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(DbError::PrivateImportHistory)?;
    let h = History { vault, batch };
    if !h.tracked(tx, false)? {
        return Ok(());
    }
    let revision = super::finish::revision(tx, vault, batch)?;
    let digest = super::input_binding(tx, "staged_input", record, staged)?;
    // A manual Attach can have local scratch without a direct staging pass.
    // Never invent an original staged member for such a row.
    let valid: bool = tx.query_row(
        "SELECT CASE WHEN EXISTS (SELECT 1 FROM private_import_members
           WHERE vault_id=?1 AND kind='staged_transaction' AND member_id=?3)
         THEN EXISTS (SELECT 1 FROM private_import_members WHERE vault_id=?1 AND batch_id=?2
           AND kind='staged_transaction' AND member_id=?3 AND owner_id=?4
           AND pre_effect_image=?5 AND ordinal<=?6)
         ELSE EXISTS (SELECT 1 FROM private_import_members WHERE vault_id=?1 AND batch_id=?2
           AND kind='record' AND member_id=?4 AND originating_command_id IS NOT NULL)
           AND NOT EXISTS (SELECT 1 FROM private_import_members WHERE vault_id=?1 AND batch_id=?2
           AND direct_writer IN ('stage_parsed_batch','stage_sync_batch')) END",
        params![vault, batch, staged, record, digest.as_slice(), revision],
        |r| r.get(0),
    )?;
    if !valid {
        return Err(DbError::PrivateImportHistory);
    }
    Ok(())
}
