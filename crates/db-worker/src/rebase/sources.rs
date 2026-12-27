//! Source ownership lasts exactly as long as the scratch copy that earned it.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use sync_core::artifact_closure::PayloadRef;
use sync_core::source_batch::SourceBatch;
use uuid::Uuid;

use super::{LocalCommand, RebaseError, Scratch};
use crate::sync_materialize::{self, SourceKey};
use crate::sync_references::closure_references;
use crate::{CommandMeta, DbWorker, WriteCommand};

pub(super) fn writer(cmd: &WriteCommand) -> Option<SourceKey> {
    match cmd {
        WriteCommand::CreateSourceBatch { id, .. } => {
            Some(SourceKey::Batch(id.as_uuid().into_bytes()))
        }
        WriteCommand::AttachSourceRecord { id, .. } => {
            Some(SourceKey::Record(id.as_uuid().into_bytes()))
        }
        _ => None,
    }
}

// An Attach may return a different id on hash dedupe. Never award it the
// requested id merely because dispatch succeeded.
pub(super) fn check_attach(
    worker: &DbWorker,
    meta: &CommandMeta,
    cmd: &WriteCommand,
) -> Result<(), RebaseError> {
    if let WriteCommand::AttachSourceRecord {
        id,
        batch_id,
        external_id,
        source_hash,
        normalized_json,
        parse_confidence_bps,
    } = cmd
    {
        let exact: bool = worker.lock().conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM source_records
              WHERE id=?1 AND source_batch_id=?2 AND external_id IS ?3
                AND source_hash=?4 AND normalized_json=?5
                AND parse_confidence_bps IS ?6 AND created_at=?7)",
            rusqlite::params![
                id.as_uuid(),
                batch_id.as_uuid(),
                external_id,
                source_hash,
                normalized_json,
                parse_confidence_bps,
                crate::apply::issued_at_text(meta)
            ],
            |r| r.get(0),
        )?;
        if !exact {
            return Err(RebaseError::LiveMovedOn);
        }
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct TrialSources {
    pub(super) writers: BTreeMap<SourceKey, Uuid>,
    pub(super) inserted: BTreeMap<SourceKey, Uuid>,
    pub(super) replayed: BTreeSet<Uuid>,
    // First consumer and entire unfiltered snapshot, shared by exact equality.
    pub(super) batches: BTreeMap<[u8; 16], (Uuid, Arc<SourceBatch>)>,
}

impl TrialSources {
    pub(super) fn carry(
        &mut self,
        trial: &DbWorker,
        command: &LocalCommand,
        batch: &Arc<SourceBatch>,
        reserved: &BTreeSet<SourceKey>,
    ) -> Result<(), RebaseError> {
        let id = batch.batch.id;
        let consumer = command.meta.command_id;
        if !references(&command.cmd, batch) {
            return Err(RebaseError::LiveMovedOn);
        }
        if let Some((_, first)) = self.batches.get(&id) {
            if first != batch {
                return Err(RebaseError::LiveMovedOn);
            }
            return Ok(());
        }
        let mut offered = (**batch).clone();
        offered
            .records
            .retain(|r| !reserved.contains(&SourceKey::Record(r.id)));
        let guard = trial.lock();
        let tx = guard.conn.unchecked_transaction()?;
        if sync_materialize::load_batch(&tx, &id)
            .map_err(|_| RebaseError::LiveMovedOn)?
            .is_none()
        {
            return Err(RebaseError::LiveMovedOn);
        }
        let keys =
            sync_materialize::write_rows(&tx, &offered).map_err(|_| RebaseError::LiveMovedOn)?;
        tx.commit()?;
        for key in keys {
            if self.inserted.insert(key, consumer).is_some() {
                return Err(RebaseError::LiveMovedOn);
            }
        }
        self.batches.insert(id, (consumer, Arc::clone(batch)));
        Ok(())
    }
}

pub(super) fn references(cmd: &WriteCommand, batch: &SourceBatch) -> bool {
    closure_references(cmd).iter().any(|reference| {
        matches!(reference, PayloadRef::Record(id) if batch.records.iter()
            .any(|r| r.id == *id && r.source_batch_id == batch.batch.id))
    })
}

impl Scratch<'_> {
    #[cfg(test)]
    pub(crate) fn trial_insertions(&self) -> usize {
        self.trial_sources.inserted.len()
    }

    // A verified accepted batch is not a trial insertion. Never copy issuer
    // workflow fields into the rollback image, even on an own confirmation.
    pub(crate) fn carry_received(
        &mut self,
        batch: &SourceBatch,
        own: bool,
    ) -> Result<(), RebaseError> {
        let guard = self.worker.lock();
        let tx = guard.conn.unchecked_transaction()?;
        sync_materialize::write_rows(&tx, batch).map_err(|_| RebaseError::LiveMovedOn)?;
        if crate::sync_produce::local_batch(&tx, &batch.batch.id)
            .map_err(|_| RebaseError::LiveMovedOn)?
            != *batch
        {
            return Err(RebaseError::LiveMovedOn);
        }
        tx.commit()?;
        for key in keys(batch) {
            self.accepted_sources
                .entry(key)
                .and_modify(|ours| *ours |= own)
                .or_insert(own);
        }
        Ok(())
    }
}

pub(super) fn keys(batch: &SourceBatch) -> impl Iterator<Item = SourceKey> + '_ {
    std::iter::once(SourceKey::Batch(batch.batch.id))
        .chain(batch.runs.iter().map(|r| SourceKey::Run(r.id)))
        .chain(batch.records.iter().map(|r| SourceKey::Record(r.id)))
}
