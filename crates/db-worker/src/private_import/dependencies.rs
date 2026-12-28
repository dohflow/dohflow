//! Local dependency evidence. A question is not a file name or a batch id.
use super::{History, OriginalResult};
use crate::apply::restore_question::{disposition_id, question_id, RaiseEffect};
use crate::{DbError, WriteCommand};
use core_ids::{DerivedIds, FileFingerprint};
use rusqlite::{params, OptionalExtension, Transaction};
use std::collections::BTreeSet;
use uuid::Uuid;

// Stable class-3 issuer evidence, separate from the replay-dependent raised
// event. An upload and a bare Raise have identical replicated payloads.
const INDEPENDENT: &str = "import.raise_without_local_upload";

fn independent_id(vault: Uuid, command: Uuid, binding: &[u8]) -> Result<Uuid, DbError> {
    Ok(core_ids::DerivedIdKey::for_vault(&vault).keyed_id(&command, INDEPENDENT, &[binding])?)
}

pub(crate) fn record_independent_raise(
    tx: &Transaction<'_>,
    vault: Uuid,
    meta: &crate::CommandMeta,
    payload: &[u8],
    question: Uuid,
) -> Result<(), DbError> {
    let binding = super::command_binding(meta.command_id, &meta.idempotency_key, payload, question);
    let id = independent_id(vault, meta.command_id, &binding)?;
    tx.execute(
        "INSERT INTO audit_events (id,event_type,command_id,correlation_id,created_at)
         VALUES (?1,?2,?3,?4,?5)",
        params![
            id,
            INDEPENDENT,
            meta.command_id,
            meta.correlation_id,
            crate::apply::issued_at_text(meta)
        ],
    )?;
    Ok(())
}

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

impl Image {
    // A Raise writes either nothing replicated, or just this pending row. Answers
    // change its status and decision fields but retain the generation and created_at.
    // Reconstruct the *pending* digest, not the answer's write set or an audit id.
    fn raised_hash(&self) -> Result<[u8; 32], DbError> {
        use crate::write_set::{digest_columns, to_columns, Owned, Row};
        use sync_core::row_digest::{primary_key, row_digest, Kind};
        use sync_core::write_set::{write_set_hash, Entry};

        let table = "import_dispositions";
        let spec = &crate::column_manifest::Manifest::get().tables[table];
        let id = Owned::Blob(self.disposition_id.as_bytes().to_vec());
        let key = primary_key(&[(Kind::Uuid, id.as_value())])
            .map_err(|_| DbError::PrivateImportHistory)?;
        // to_columns fills the four cleared optional columns with NULL.
        let pending = Row::from([
            ("disposition_id".into(), id),
            (
                "subject_id".into(),
                Owned::Blob(self.subject_id.as_bytes().to_vec()),
            ),
            ("kind".into(), Owned::Text(b"restore_question".to_vec())),
            ("status".into(), Owned::Text(b"pending".to_vec())),
            ("generation".into(), Owned::Int(self.generation)),
            (
                "created_at".into(),
                Owned::Text(self.created_at.as_bytes().to_vec()),
            ),
        ]);
        let cols = digest_columns(spec, None);
        let digest = row_digest(table, &to_columns(&cols, &pending))
            .map_err(|_| DbError::PrivateImportHistory)?;
        write_set_hash(&mut [Entry {
            table: table.into(),
            primary_key: key,
            digest,
        }])
        .map_err(|_| DbError::PrivateImportHistory)
    }

    fn raising_upload(&self, tx: &Transaction<'_>, vault: Uuid) -> Result<Option<Uuid>, DbError> {
        // Replay recomputes the log hash; overlay retains the ORIGINAL upload
        // member (even a suppressed Raise with no original question id).
        let mut stmt = tx.prepare(
            "SELECT l.rebased_from IS NOT NULL, m.batch_id, m.owner_id, m.pre_effect_image,
                    m.originating_command_id=l.command_id AND m.vault_id=?1 AND m.result='applied'
                    AND m.correlation_id=l.correlation_id AND m.cause_id IS l.causation_id,
                    l.command_id, l.idempotency_key, l.payload, m.content_digest, l.correlation_id
               FROM operation_log l LEFT JOIN private_import_members m
                 ON m.kind='command' AND m.member_id=l.command_id
              WHERE l.operation_type='raise_restore_question' AND l.write_set_hash=?2
                AND l.affected_entities=?3",
        )?;
        let hash = self.raised_hash()?;
        let mut rows = stmt.query(params![
            vault,
            hash.as_slice(),
            crate::affected_entities_json("import_dispositions", self.subject_id)
        ])?;
        // Missing history is not proof of a snapshot or an independent peer.
        let row = rows.next()?.ok_or(DbError::PrivateImportHistory)?;
        let replayed: bool = row.get(0)?;
        let batch: Option<Uuid> = row.get(1)?;
        let owner: Option<Uuid> = row.get(2)?;
        let image: Option<Vec<u8>> = row.get(3)?;
        let linked: Option<bool> = row.get(4)?;
        let command = row.get(5)?;
        let binding = super::command_binding(
            command,
            &row.get::<_, String>(6)?,
            &row.get::<_, Vec<u8>>(7)?,
            self.subject_id,
        );
        let stored: Option<Vec<u8>> = row.get(8)?;
        let correlation: Uuid = row.get(9)?;
        if rows.next()?.is_some() {
            return Err(DbError::PrivateImportHistory);
        }
        let independent: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM audit_events WHERE id=?1 AND event_type=?2
                AND command_id=?3 AND correlation_id=?4)",
            params![
                independent_id(vault, command, &binding)?,
                INDEPENDENT,
                command,
                correlation
            ],
            |r| r.get(0),
        )?;
        let Some(batch) = batch else {
            return independent
                .then_some(None)
                .ok_or(DbError::PrivateImportHistory);
        };
        let saved: Transition =
            serde_json::from_slice(image.as_deref().ok_or(DbError::PrivateImportHistory)?)
                .map_err(|_| DbError::PrivateImportHistory)?;
        if independent
            || owner != Some(batch)
            || linked != Some(true)
            || stored.as_deref() != Some(super::member_binding(batch, &binding).as_slice())
            || !matches!(saved.effect.as_str(), "raised" | "pending" | "suppressed")
            || (!replayed
                && (saved.effect != "raised"
                    || !saved.after.as_ref().is_some_and(|old| {
                        old.disposition_id == self.disposition_id
                            && old.generation == self.generation
                    })))
        {
            return Err(DbError::PrivateImportHistory);
        }
        super::finish::revision(tx, vault, batch)?;
        Ok(Some(batch))
    }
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
                if let Some(batch) = row.raising_upload(tx, vault)? {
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
