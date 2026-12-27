//! Proofs are checked against the frozen local image and again against the
//! winning database. No source value or artifact address enters diagnostics.
use super::{
    key_bytes, read_table, row_by_key, source_key, sources, BlockCause, Connection, Offending,
    Preservation, RebaseError, Scratch, SourceKey, TableImage, Value, OVERLAID, SRC_BATCHES,
    SRC_RECORDS, SRC_RUNS,
};
use crate::WriteCommand;
use std::collections::{BTreeMap, BTreeSet};

type Id = [u8; 16];
type Block<'a> = dyn Fn(&'static str, BlockCause) -> RebaseError + 'a;

fn field<'a>(table: &TableImage, row: &'a [Value], column: &str) -> Result<&'a Value, RebaseError> {
    table
        .column(column)
        .and_then(|i| row.get(i))
        .ok_or(RebaseError::LiveMovedOn)
}
fn bytes<const N: usize>(value: &Value) -> Result<[u8; N], RebaseError> {
    let Value::Blob(b) = value else {
        return Err(RebaseError::LiveMovedOn);
    };
    b.as_slice()
        .try_into()
        .map_err(|_| RebaseError::LiveMovedOn)
}
fn identity(table: &TableImage, row: &[Value]) -> Result<(SourceKey, Id), RebaseError> {
    let id = bytes(field(table, row, "id")?)?;
    let parent = if table.table == "source_batches" {
        id
    } else {
        bytes(field(table, row, "source_batch_id")?)?
    };
    Ok((source_key(table.table, id), parent))
}
fn collision(block: &Block<'_>, key: SourceKey) -> RebaseError {
    let (kind, id) = match key {
        SourceKey::Record(id) => ("source_records", id),
        SourceKey::Run(id) => ("parser_runs", id),
        SourceKey::Batch(id) => ("source_batches", id),
    };
    block(
        kind,
        BlockCause::SourceIdCollision {
            kind,
            rows: Offending::from_keys(&[key_bytes(&[Value::Blob(id.to_vec())])]),
        },
    )
}

impl Preservation {
    // The producer reads the full, unfiltered batch on this same transaction.
    pub(crate) fn check_snapshot(&self, tx: &rusqlite::Transaction<'_>) -> Result<(), RebaseError> {
        for (table, spec) in self
            .sources
            .iter()
            .zip([&SRC_BATCHES, &SRC_RECORDS, &SRC_RUNS])
            .chain(
                self.tables
                    .iter()
                    .zip(OVERLAID)
                    .filter(|(t, _)| t.table == "sync_artifacts"),
            )
        {
            if read_table(tx, spec)?.rows != table.rows {
                return Err(RebaseError::LiveMovedOn);
            }
        }
        let closure = self
            .inputs
            .iter()
            .find(|t| t.table == "sync_live_closure")
            .ok_or(RebaseError::LiveMovedOn)?;
        let spec = super::Spec {
            table: closure.table,
            filter: None,
            kind: super::Kind::Keyed,
            refs: &[],
        };
        if read_table(tx, &spec)?.rows != closure.rows {
            return Err(RebaseError::LiveMovedOn);
        }
        Ok(())
    }

    // A direct run is local only while its batch has no published binding.
    // A partial mapping is never evidence of an unpublished suffix.
    fn check_parts(
        &self,
        tx: &Connection,
        epoch: u64,
        trial: &sources::TrialSources,
    ) -> Result<(), RebaseError> {
        use sync_core::artifact_closure::LogicalRef;
        let mut live = BTreeMap::<Id, BTreeMap<_, _>>::new();
        for entry in
            crate::sync_live_closure::entries(tx, epoch).map_err(|_| RebaseError::LiveMovedOn)?
        {
            if let LogicalRef::Batch(id) = entry.logical {
                live.entry(id)
                    .or_default()
                    .insert(*entry.id.as_bytes(), entry.ciphertext_sha256);
            }
        }
        let mut batches = self.required.clone();
        batches.extend(trial.batches.keys().copied());
        for id in batches {
            let held = crate::sync_artifacts::lookup_logical(tx, epoch, false, &id)
                .map_err(|_| RebaseError::LiveMovedOn)?;
            let bindings: BTreeMap<_, _> = held
                .iter()
                .map(|m| (m.mapping.artifact_id, m.mapping.ciphertext_sha256))
                .collect();
            if live.get(&id).is_some_and(|expected| expected != &bindings) {
                return Err(RebaseError::LiveMovedOn);
            }
            if !held.is_empty() {
                let ids: Vec<_> = bindings.into_keys().collect();
                crate::sync_produce::verified_batch(tx, epoch, &id, &ids)
                    .map_err(|_| RebaseError::LiveMovedOn)?;
            }
        }
        Ok(())
    }

    fn mappings(&self) -> Result<&TableImage, RebaseError> {
        self.tables
            .iter()
            .find(|t| t.table == "sync_artifacts")
            .ok_or(RebaseError::LiveMovedOn)
    }

    fn received(&self) -> Result<BTreeSet<Id>, RebaseError> {
        let mappings = self.mappings()?;
        let mut ids = BTreeSet::new();
        for row in &mappings.rows {
            if field(mappings, row, "kind")? == &Value::Integer(2)
                && matches!(field(mappings,row,"origin")?,Value::Text(s) if s=="received")
            {
                ids.insert(bytes(field(mappings, row, "logical_id")?)?);
            }
        }
        Ok(ids)
    }
}

// Only additions are admissible; sorted image rows have unique primary keys.
fn additions<'a>(
    old: &TableImage,
    new: &'a TableImage,
) -> Result<Vec<&'a Vec<Value>>, RebaseError> {
    let mut prior: BTreeMap<_, _> = old
        .rows
        .iter()
        .map(|r| (key_bytes(&old.key_of(r)), r))
        .collect();
    let mut added = Vec::new();
    for row in &new.rows {
        match prior.remove(&key_bytes(&new.key_of(row))) {
            Some(r) if r == row => (),
            Some(_) => return Err(RebaseError::LiveMovedOn),
            None => added.push(row),
        }
    }
    if !prior.is_empty() {
        return Err(RebaseError::LiveMovedOn);
    }
    Ok(added)
}

impl Scratch<'_> {
    pub(crate) fn check_arrivals(
        &self,
        before: &Preservation,
        after: &Preservation,
        epoch: u64,
        bound: impl Iterator<Item = ([u8; 32], [u8; 32])>,
    ) -> Result<(), RebaseError> {
        let mut bindings = BTreeMap::new();
        for (id, hash) in bound {
            if bindings.insert(id, hash).is_some_and(|old| old != hash) {
                return Err(RebaseError::LiveMovedOn);
            }
        }
        let bound = bindings;
        let conn = self.live.read_connection()?;
        let tx = conn.unchecked_transaction()?;
        after.check_snapshot(&tx)?;
        after.check_parts(&tx, epoch, &self.trial_sources)?;
        for (old, new) in before
            .inputs
            .iter()
            .chain(&before.tables)
            .zip(after.inputs.iter().chain(&after.tables))
        {
            if old.table != "sync_artifacts" && old.rows != new.rows {
                return Err(RebaseError::LiveMovedOn);
            }
        }
        let new = after.mappings()?;
        for (id, hash) in &bound {
            let held = crate::sync_artifacts::lookup(&tx, epoch, id)
                .map_err(|_| RebaseError::LiveMovedOn)?
                .ok_or(RebaseError::LiveMovedOn)?;
            if held.mapping.ciphertext_sha256 != *hash {
                return Err(RebaseError::LiveMovedOn);
            }
        }
        for row in additions(before.mappings()?, new)? {
            let id: [u8; 32] = bytes(field(new, row, "sync_artifact_id")?)?;
            if field(new, row, "key_epoch")?
                != &Value::Integer(i64::try_from(epoch).map_err(|_| RebaseError::LiveMovedOn)?)
                || bound.get(&id) != Some(&bytes(field(new, row, "ciphertext_sha256")?)?)
                || !matches!(field(new,row,"origin")?,Value::Text(s) if s=="received")
                || field(new, row, "receipt_at")? != &Value::Null
            {
                return Err(RebaseError::LiveMovedOn);
            }
        }
        let cached = before.received()?;
        for (old, new) in before.sources.iter().zip(&after.sources) {
            for row in additions(old, new)? {
                let (key, _) = identity(new, row)?;
                if self.accepted_sources.get(&key) != Some(&false) {
                    return Err(RebaseError::LiveMovedOn);
                }
            }
            // A retry may encounter a verified cache fill from an earlier
            // failed tail. A local row with identical bytes isn't that cache.
            for row in &old.rows {
                let (key, parent) = identity(old, row)?;
                if self.accepted_sources.get(&key) == Some(&false)
                    && !self.base_sources.contains(&key)
                    && !cached.contains(&parent)
                {
                    return Err(collision(
                        &|table, cause| {
                            RebaseError::BlockedLocalState(Box::new(
                                super::RebaseBlockedLocalState {
                                    table,
                                    cause,
                                    scratch: self.path.clone(),
                                },
                            ))
                        },
                        key,
                    ));
                }
            }
        }
        Ok(())
    }
}

pub(super) enum Placement {
    Keep,
    Insert,
    Collision,
}

pub(super) struct Proof<'a> {
    image: &'a Preservation,
    owned: BTreeSet<SourceKey>,
    reserved: BTreeSet<SourceKey>,
    received: BTreeSet<Id>,
    queued_updates: BTreeSet<Id>,
    peer_updates: BTreeSet<Id>,
}

/// A committed row must not outlive a commit this rebase did not apply. One
/// that was replayed and no-opped is the settled lost-claim state instead.
fn check_commit_targets(
    tx: &Connection,
    image: &Preservation,
    s: &Scratch<'_>,
    block: &Block<'_>,
) -> Result<(), RebaseError> {
    let unapplied: BTreeSet<Id> = image
        .local
        .iter()
        .filter(|c| {
            let id = c.meta.command_id;
            !s.trial_sources.replayed.contains(&id)
                && !s
                    .pulled_commands
                    .iter()
                    .any(|p| p.own && p.meta.command_id == id)
        })
        .filter_map(|c| match &c.cmd {
            WriteCommand::CommitImportedTransaction { transaction_id, .. } => {
                Some(transaction_id.as_uuid().into_bytes())
            }
            _ => None,
        })
        .collect();
    let staged = image
        .tables
        .iter()
        .find(|t| t.table == "staged_transactions")
        .ok_or(RebaseError::LiveMovedOn)?;
    let mut orphans = Vec::new();
    for row in &staged.rows {
        let target = field(staged, row, "committed_transaction_id")?;
        if matches!(target, Value::Null) || !unapplied.contains(&bytes(target)?) {
            continue;
        }
        let found: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM ledger_transactions WHERE id=?1)",
            [target],
            |r| r.get(0),
        )?;
        if !found {
            orphans.push(key_bytes(&staged.key_of(row)));
        }
    }
    if orphans.is_empty() {
        Ok(())
    } else {
        Err(block(
            "staged_transactions",
            BlockCause::MissingReference {
                column: "committed_transaction_id",
                target: "ledger_transactions",
                rows: Offending::from_keys(&orphans),
            },
        ))
    }
}

impl<'a> Proof<'a> {
    pub(super) fn check(
        tx: &Connection,
        image: &'a Preservation,
        s: &Scratch<'_>,
        block: &Block<'_>,
    ) -> Result<Self, RebaseError> {
        check_commit_targets(tx, image, s, block)?;
        let trial = &s.trial_sources;
        let mut frozen = BTreeSet::new();
        for table in &image.sources {
            for row in &table.rows {
                frozen.insert(identity(table, row)?.0);
            }
        }
        let mut owned = s.base_sources.clone();
        let mut peer = BTreeSet::new();
        let mut peer_updates = BTreeSet::new();
        for table in &image.sources {
            for row in &table.rows {
                let (key, parent) = identity(table, row)?;
                if !frozen.contains(&SourceKey::Batch(parent)) {
                    return Err(collision(block, key));
                }
            }
        }
        owned.extend(s.accepted_sources.keys().copied());
        for p in &s.pulled_commands {
            if let (false, WriteCommand::UpdateBatchState { batch_id, .. }) = (p.own, &p.cmd) {
                peer_updates.insert(batch_id.as_uuid().into_bytes());
            }
            if let Some(key) = sources::writer(&p.cmd) {
                if p.own {
                    owned.insert(key);
                } else if frozen.contains(&key) && !s.accepted_sources.contains_key(&key) {
                    return Err(collision(block, key));
                } else {
                    peer.insert(key);
                }
            }
        }
        let mut reserved = BTreeSet::new();
        let mut queued_updates = BTreeSet::new();
        let mut expected = BTreeMap::new();
        for c in &image.local {
            let id = c.meta.command_id;
            if let Some(key) = sources::writer(&c.cmd) {
                if !reserved.insert(key) {
                    return Err(collision(block, key));
                }
                if trial.replayed.contains(&id) {
                    expected.insert(key, id);
                }
            }
            if let WriteCommand::UpdateBatchState { batch_id, .. } = &c.cmd {
                if !trial.replayed.contains(&id)
                    && !s
                        .pulled_commands
                        .iter()
                        .any(|p| p.own && p.meta.command_id == id)
                {
                    queued_updates.insert(batch_id.as_uuid().into_bytes());
                }
            }
        }
        if expected != trial.writers {
            return Err(RebaseError::LiveMovedOn);
        }
        for &key in expected.keys() {
            if !owned.insert(key) {
                return Err(collision(block, key));
            }
        }
        let mut credits = trial.inserted.clone();
        for (parent, (consumer, batch)) in &trial.batches {
            let key = SourceKey::Batch(*parent);
            if !trial.replayed.contains(consumer)
                || !image
                    .local
                    .iter()
                    .any(|c| c.meta.command_id == *consumer && sources::references(&c.cmd, batch))
                || !owned.contains(&key)
            {
                return Err(collision(block, key));
            }
            for k in sources::keys(batch) {
                if let Some(id) = credits.remove(&k) {
                    if id != *consumer || reserved.contains(&k) || !owned.insert(k) {
                        return Err(collision(block, k));
                    }
                }
                if !owned.contains(&k) {
                    return Err(collision(block, k));
                }
            }
            if crate::sync_produce::local_batch(tx, parent).as_ref().ok() != Some(batch.as_ref()) {
                return Err(collision(block, key));
            }
        }
        if let Some(key) = credits
            .keys()
            .next()
            .or_else(|| owned.difference(&frozen).next())
        {
            return Err(collision(block, *key));
        }
        let actual = super::source_keys(tx)?;
        if let Some(key) = actual.difference(&owned).find(|key| !peer.contains(*key)) {
            return Err(collision(block, *key));
        }
        Ok(Self {
            image,
            owned,
            reserved,
            received: image.received()?,
            queued_updates,
            peer_updates,
        })
    }

    pub(super) fn placement(
        &self,
        tx: &Connection,
        table: &TableImage,
        row: &[Value],
    ) -> Result<Placement, RebaseError> {
        let (key, parent) = identity(table, row)?;
        let actual = row_by_key(tx, table, &table.key_of(row))?;
        let required = self.image.required.contains(&parent);
        if !self.owned.contains(&key) {
            if actual.is_some() {
                return Ok(Placement::Collision);
            }
            if !required {
                return Ok(Placement::Keep);
            }
            if self.reserved.contains(&key)
                || self.received.contains(&parent)
                || (matches!(key, SourceKey::Batch(_)) && self.queued_updates.contains(&parent))
            {
                return Ok(Placement::Collision);
            }
            return Ok(Placement::Insert);
        }
        let Some(actual) = actual else {
            return Ok(Placement::Collision);
        };
        if actual == row {
            return Ok(Placement::Keep);
        }
        const WORKFLOW: [&str; 5] = [
            "status",
            "staged_count",
            "committed_count",
            "skipped_count",
            "updated_at",
        ];
        if !matches!(key, SourceKey::Batch(_))
            || table
                .columns
                .iter()
                .enumerate()
                .any(|(i, c)| !WORKFLOW.contains(&c.as_str()) && actual[i] != row[i])
        {
            return Ok(Placement::Collision);
        }
        if required && !self.received.contains(&parent) {
            if self.queued_updates.contains(&parent) {
                return Ok(Placement::Collision);
            }
            // Holding the batch is not owning its workflow. A peer's accepted
            // update stands, unless a review here is still continuing it.
            if self.peer_updates.contains(&parent) {
                return Ok(if self.image.reviewing.contains(&parent) {
                    Placement::Collision
                } else {
                    Placement::Keep
                });
            }
            let (Value::Text(status), Value::Text(at)) = (
                field(table, row, "status")?,
                field(table, row, "updated_at")?,
            ) else {
                return Err(RebaseError::LiveMovedOn);
            };
            let count = |column: &str| -> Result<i64, RebaseError> {
                match field(table, row, column)? {
                    Value::Integer(n) => Ok(*n),
                    _ => Err(RebaseError::LiveMovedOn),
                }
            };
            crate::ingestion::update_batch_status(
                tx,
                uuid::Uuid::from_bytes(parent),
                status,
                count("staged_count")?,
                count("committed_count")?,
                count("skipped_count")?,
                at,
            )?;
        }
        Ok(Placement::Keep)
    }
}
