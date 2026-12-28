//! Producer closure is not a property of a workflow status or tally.
use super::{field, input_binding, lineage, History};
use crate::{CommandMeta, DbError, DbWorker, Fault, LocalEffect, Outcome, WriteCommand};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use sha2::{Digest, Sha256};
use uuid::Uuid;

impl DbWorker {
    /// Capture the local revision before planning the final importer transition.
    ///
    /// # Errors
    /// Refuses absent or inconsistent local ownership.
    pub fn import_revision(&self, batch: Uuid) -> Result<i64, DbError> {
        let guard = self.lock();
        revision(&guard.conn, lineage(&guard.conn)?, batch)
    }

    /// Dispatch the producer's final status and close its carried input atomically.
    /// Ordinary status updates never finish an input. Failed inputs are terminal.
    ///
    /// # Errors
    /// As for dispatch; also refuses a stale revision, changed input or invalid transition.
    pub fn finish_import(
        &self,
        meta: CommandMeta,
        update: WriteCommand,
        expected: i64,
    ) -> Result<Outcome, DbError> {
        self.dispatch_with_effect(
            meta,
            update,
            Fault::None,
            Some(LocalEffect::Finish(expected)),
        )
    }
}

pub(super) fn revision(conn: &Connection, vault: Uuid, batch: Uuid) -> Result<i64, DbError> {
    conn.query_row(
        "SELECT p.revision FROM private_imports p JOIN private_import_members c USING(vault_id,batch_id)
        WHERE p.vault_id=?1 AND p.batch_id=?2 AND c.kind='command' AND c.member_id=p.create_command_id
        AND c.ordinal=1 AND p.local_origin=p.create_command_id
        AND p.revision=(SELECT max(m.ordinal) FROM private_import_members m
                         WHERE m.vault_id=?1 AND m.batch_id=?2)",
        [vault,batch], |r|r.get(0),
    ).optional()?.ok_or(DbError::PrivateImportHistory)
}

impl History {
    fn validate_rows(
        &self,
        tx: &Transaction<'_>,
        kind: &str,
        ids: impl Iterator<Item = [u8; 16]>,
    ) -> Result<(), DbError> {
        let mut stmt = tx.prepare(
            "SELECT member_id,content_digest FROM private_import_members
             WHERE vault_id=?1 AND batch_id=?2 AND owner_id=?2 AND kind=?3 ORDER BY member_id",
        )?;
        let mut rows = stmt.query(params![self.vault, self.batch, kind])?;
        for id in ids {
            let id = Uuid::from_bytes(id);
            let row = rows.next()?.ok_or(DbError::PrivateImportHistory)?;
            if row.get::<_, Uuid>(0)? != id
                || row.get::<_, Vec<u8>>(1)? != input_binding(tx, kind, self.batch, id)?
            {
                return Err(DbError::PrivateImportHistory);
            }
        }
        if rows.next()?.is_some() {
            return Err(DbError::PrivateImportHistory);
        }
        Ok(())
    }

    fn binding(&self, tx: &Transaction<'_>) -> Result<([u8; 32], i64, i64), DbError> {
        let input = crate::sync_produce::local_batch(tx, self.batch.as_bytes())
            .map_err(|_| DbError::PrivateImportHistory)?;
        let header = input_binding(tx, "batch", self.batch, self.batch)?;
        let matches: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM private_imports p JOIN private_import_members m USING(vault_id,batch_id)
            WHERE p.vault_id=?1 AND p.batch_id=?2 AND m.kind='command' AND m.member_id=p.create_command_id AND m.pre_effect_image=?3
            AND p.revision=(SELECT count(*) FROM private_import_members WHERE vault_id=?1 AND batch_id=?2)
            AND NOT EXISTS(SELECT 1 FROM private_import_members WHERE vault_id=?1 AND batch_id=?2
                           AND kind IN ('record','parser_run') AND owner_id IS NOT ?2))",
            params![self.vault,self.batch,header.as_slice()], |r| r.get(0),
        )?;
        if !matches
            || input
                .runs
                .iter()
                .any(|r| r.status != "ok" || r.finished_at.is_none())
        {
            return Err(DbError::PrivateImportHistory);
        }
        self.validate_rows(tx, "record", input.records.iter().map(|r| r.id))?;
        self.validate_rows(tx, "parser_run", input.runs.iter().map(|r| r.id))?;
        let records =
            i64::try_from(input.records.len()).map_err(|_| DbError::PrivateImportHistory)?;
        let runs = i64::try_from(input.runs.len()).map_err(|_| DbError::PrivateImportHistory)?;
        let mut hash = Sha256::new();
        hash.update(b"private-import-input-v1");
        hash.update(runs.to_be_bytes());
        hash.update(records.to_be_bytes());
        input
            .visit_input(|bytes| field(&mut hash, bytes))
            .map_err(|_| DbError::PrivateImportHistory)?;
        Ok((hash.finalize().into(), records, runs))
    }

    pub(super) fn finish(
        &self,
        tx: &Transaction<'_>,
        expected: i64,
        status: &str,
    ) -> Result<(), DbError> {
        if !self.tracked(tx, true)?
            || revision(tx, self.vault, self.batch)?
                != expected
                    .checked_add(1)
                    .ok_or(DbError::PrivateImportHistory)?
        {
            return Err(DbError::PrivateImportHistory);
        }
        let changed = match status {
            "failed" => tx.execute(
                "UPDATE private_imports SET phase='failed'
                 WHERE vault_id=?1 AND batch_id=?2 AND phase='open'",
                [self.vault, self.batch],
            )?,
            "staged" | "committed" | "partially_committed" => {
                let (digest, records, runs) = self.binding(tx)?;
                tx.execute(
                    "UPDATE private_imports SET phase='finished',input_digest=?3,record_count=?4,run_count=?5
                     WHERE vault_id=?1 AND batch_id=?2 AND phase='open'",
                    params![self.vault,self.batch,digest.as_slice(),records,runs],
                )?
            }
            _ => return Err(DbError::PrivateImportInvariant),
        };
        if changed != 1 {
            return Err(DbError::PrivateImportHistory);
        }
        Ok(())
    }

    pub(super) fn check_closed(&self, tx: &Transaction<'_>) -> Result<(), DbError> {
        let closed: Option<(Vec<u8>, i64, i64)> = tx
            .query_row(
                "SELECT input_digest,record_count,run_count FROM private_imports
             WHERE vault_id=?1 AND batch_id=?2 AND phase='finished'",
                [self.vault, self.batch],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        if let Some((saved, n, m)) = closed {
            let (digest, records, runs) = self.binding(tx)?;
            if saved != digest || (n, m) != (records, runs) {
                return Err(DbError::PrivateImportHistory);
            }
        }
        Ok(())
    }
}
