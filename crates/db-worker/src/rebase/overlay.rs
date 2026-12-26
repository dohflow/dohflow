//! The class-3 preservation overlay (personal-cfo-bxsbz.6; ADR 0074 decision 2, ADR 0073
//! Addendum D).
//!
//! A scratch vault is a copy of the base image: its class-3 tables hold what the device had when
//! the base was taken, and a credential never (`base_image::SECRET_BEARING_TABLES`). The live
//! vault's class-3 state has moved on since, and it is the authoritative copy: the credential, the
//! watermark, a staged import, `device.*` settings, a durable job, the audit trail, backup history
//! and the queue exist only on this device. The overlay carries them across, per the CLASS-0
//! manifest's `rebase_phase`:
//!
//! ```text
//! DbWorker::capture_preservation()   one critical section: the live class-3 rows and the unpushed
//!                                    commands (the immutable plan), read together
//! rollback_to(base_seq)              records the keys of the class-3 rows the base itself carries
//! apply_pulled / rebase_local        the live vault's attachment staging is carried first (once,
//!                                    inside `apply_pulled`, so inside `replay` and
//!                                    `reconcile_and_replay`); the class-1 state is rebuilt; replay
//!                                    writes its own memos, outbox rows and replay-owned audit rows
//! Scratch::overlay_class3(image)     in one transaction: drop ONLY the base-inherited rows, insert
//!                                    the stable live rows, validate their references against the
//!                                    rebuilt class-1 state, commit or leave the scratch untouched
//! ```
//!
//! **Only base-inherited rows are dropped.** A row the pulled envelopes or the replay wrote has a
//! key the base did not carry, so it stays unless the live vault holds the same key with other
//! content, which is a [`BlockCause::KeyCollision`] and not a silent choice. (A pulled command's
//! class-3 effect on a base-inherited row is re-run after the overlay by the registry of
//! bxsbz.6's next slice.)
//!
//! **Withheld, not overlaid.** The memo, the outbox and the replay-owned audit rows are rebuilt by
//! the replay or the reconciliation, under the new `op_seq`s; copying the live rows would point at
//! rows that no longer exist. A live memo that is not tied to any planned or queued command and is
//! not already in the scratch vault cannot be remapped, so it blocks.
//!
//! **A failure keeps everything.** The live vault is only read: the image is captured under its
//! writer lock and every write goes to the scratch vault, inside a transaction that is dropped
//! unless every reference holds. A [`RebaseBlockedLocalState`] names the table and the cause (row
//! counts and tags, never a value) and the scratch path, which the caller keeps as the evidence.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rusqlite::types::Value;
use rusqlite::{params_from_iter, Connection};
use sha2::{Digest, Sha256};
use zeroize::Zeroize;

use super::execute::read_local_commands_on;
use super::{LocalCommand, RebaseError, Scratch};
use crate::base_image::SECRET_BEARING_TABLES;
use crate::{DbError, DbWorker, WorkerState};

/// What a missing reference does to a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Missing {
    /// The rebase is blocked: the person's local state names something the rebuilt vault lacks.
    Block,
    /// The row is a stale notice and is dropped (the manifest: "never blocks the swap").
    Drop,
}

/// One column that must name a row of a class-1 table in the rebuilt vault.
struct Ref {
    column: &'static str,
    target_table: &'static str,
    target_column: &'static str,
    missing: Missing,
}

/// How a table is carried across.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Drop the base-inherited keys, then insert the live rows.
    Keyed,
    /// A table with no primary key (one row): replace its contents with the live rows.
    ReplaceAll,
}

struct Spec {
    table: &'static str,
    /// A SQL predicate selecting the rows this overlay owns (the table holds other scopes too).
    filter: Option<&'static str>,
    kind: Kind,
    refs: &'static [Ref],
}

const fn connection_ref(missing: Missing) -> Ref {
    Ref {
        column: "connection_id",
        target_table: "connector_connections",
        target_column: "id",
        missing,
    }
}

const fn source_record_ref() -> Ref {
    Ref {
        column: "source_record_id",
        target_table: "source_records",
        target_column: "id",
        missing: Missing::Block,
    }
}

const fn account_ref(column: &'static str) -> Ref {
    Ref {
        column,
        target_table: "accounts",
        target_column: "id",
        missing: Missing::Block,
    }
}

/// The class-3 tables whose rows are `rebase_phase = "stable"`, in insert order. A tombstoned
/// connection counts as present (the identity row survives a delete).
const OVERLAID: &[Spec] = &[
    Spec {
        table: "sync_base",
        filter: None,
        kind: Kind::Keyed,
        refs: &[],
    },
    Spec {
        table: "vault_meta",
        filter: None,
        kind: Kind::ReplaceAll,
        refs: &[],
    },
    Spec {
        table: "vault_metadata",
        filter: None,
        kind: Kind::Keyed,
        refs: &[],
    },
    Spec {
        table: "outbox_queue",
        filter: None,
        kind: Kind::Keyed,
        refs: &[],
    },
    Spec {
        table: "settings",
        filter: Some("substr(key, 1, 7) = 'device.'"),
        kind: Kind::Keyed,
        refs: &[],
    },
    Spec {
        table: "connector_connection_secrets",
        filter: None,
        kind: Kind::Keyed,
        refs: &[connection_ref(Missing::Block)],
    },
    Spec {
        table: "connector_link_cursors",
        filter: None,
        kind: Kind::Keyed,
        refs: &[connection_ref(Missing::Block)],
    },
    Spec {
        table: "connector_attention",
        filter: None,
        kind: Kind::Keyed,
        refs: &[connection_ref(Missing::Drop)],
    },
    Spec {
        table: "staged_accounts",
        filter: None,
        kind: Kind::Keyed,
        refs: &[
            Ref {
                column: "source_batch_id",
                target_table: "source_batches",
                target_column: "id",
                missing: Missing::Block,
            },
            account_ref("matched_account_id"),
        ],
    },
    Spec {
        table: "staged_balances",
        filter: None,
        kind: Kind::Keyed,
        refs: &[source_record_ref(), account_ref("account_ref")],
    },
    Spec {
        table: "staged_transactions",
        filter: None,
        kind: Kind::Keyed,
        refs: &[source_record_ref(), account_ref("proposed_account_id")],
    },
    Spec {
        table: "durable_jobs",
        filter: None,
        kind: Kind::Keyed,
        refs: &[],
    },
    Spec {
        table: "backup_history",
        filter: None,
        kind: Kind::Keyed,
        refs: &[],
    },
    // The snooze and dismiss journal (personal-cfo-5ymg8.6): device-local, "preserve every row byte for
    // byte". An entry whose item is gone matches nothing, so it has no reference to validate.
    Spec {
        table: "change_journal_entries",
        filter: None,
        kind: Kind::Keyed,
        refs: &[],
    },
    // The Sync device-local state of 1cltt (the counter register, the genesis, the saved snapshot
    // record) and of 0g528 (the artifact mapping, the notices): each is "preserve every row byte for
    // byte" in the manifest, so the live row replaces the base copy. A counter never goes back (a
    // reused counter under one key is a reused nonce): the live register only ever moved forward
    // from the base's.
    Spec {
        table: "sync_counter_register",
        filter: None,
        kind: Kind::Keyed,
        refs: &[],
    },
    Spec {
        table: "sync_genesis",
        filter: None,
        kind: Kind::Keyed,
        refs: &[],
    },
    // The accepted epoch records after the genesis (personal-cfo-elciw). The map only grows, so a
    // row the live vault gained since the base is added and no base row differs; a swap that lost
    // one would read as rolled back against the witness.
    Spec {
        table: "sync_epoch_map",
        filter: None,
        kind: Kind::Keyed,
        refs: &[],
    },
    Spec {
        table: "sync_saved_snapshot",
        filter: None,
        kind: Kind::Keyed,
        refs: &[],
    },
    Spec {
        table: "sync_artifacts",
        filter: None,
        kind: Kind::Keyed,
        refs: &[],
    },
    // The origin's retained attachment staging (personal-cfo-5ymg8.6, B2 and B3). The rows are also
    // carried into the scratch vault BEFORE the pulled envelopes apply, so a pulled or replayed
    // CreateAttachment finds its fields; this rule then only adds a row the live vault gained since.
    // It has no reference to validate: a retained row outlives the attachment it staged.
    Spec {
        table: "attachment_staging",
        filter: None,
        kind: Kind::Keyed,
        refs: &[],
    },
    Spec {
        table: "sync_notices",
        filter: None,
        kind: Kind::Keyed,
        refs: &[],
    },
];

/// The class-1b rows of an import still in progress (bxsbz.6 AC5): its batch, the batch's records and
/// parser runs. An import is in progress while a staged row of it is `staged` or `flagged`, or it has
/// staged accounts or balances; its already-decided rows travel with it, as one local unit. They are carried only under the
/// rules of `carry_sources`.
const SRC_BATCHES: Spec = Spec {
    table: "source_batches",
    filter: Some(
        "id IN (SELECT source_batch_id FROM staged_accounts
                       UNION SELECT source_batch_id FROM source_records
                              WHERE id IN (SELECT source_record_id FROM staged_transactions
                                            WHERE commit_status IN ('staged', 'flagged')
                                            UNION SELECT source_record_id FROM staged_balances))",
    ),
    kind: Kind::Keyed,
    refs: &[Ref {
        column: "connector_connection_id",
        target_table: "connector_connections",
        target_column: "id",
        missing: Missing::Block,
    }],
};
const SRC_RECORDS: Spec = Spec {
    table: "source_records",
    filter: Some(
        "source_batch_id IN (SELECT source_batch_id FROM staged_accounts
                       UNION SELECT source_batch_id FROM source_records
                              WHERE id IN (SELECT source_record_id FROM staged_transactions
                                            WHERE commit_status IN ('staged', 'flagged')
                                            UNION SELECT source_record_id FROM staged_balances))",
    ),
    kind: Kind::Keyed,
    refs: &[Ref {
        column: "source_batch_id",
        target_table: "source_batches",
        target_column: "id",
        missing: Missing::Block,
    }],
};
const SRC_RUNS: Spec = Spec {
    table: "parser_runs",
    filter: Some(
        "source_batch_id IN (SELECT source_batch_id FROM staged_accounts
                       UNION SELECT source_batch_id FROM source_records
                              WHERE id IN (SELECT source_record_id FROM staged_transactions
                                            WHERE commit_status IN ('staged', 'flagged')
                                            UNION SELECT source_record_id FROM staged_balances))",
    ),
    kind: Kind::Keyed,
    refs: &[Ref {
        column: "source_batch_id",
        target_table: "source_batches",
        target_column: "id",
        missing: Missing::Block,
    }],
};

/// Class-3 tables the overlay reads but carries by their own rule.
const AUDIT: Spec = Spec {
    table: "audit_events",
    filter: None,
    kind: Kind::Keyed,
    refs: &[],
};
const MEMOS: Spec = Spec {
    table: "command_idempotency_keys",
    filter: None,
    kind: Kind::Keyed,
    refs: &[],
};
const MIGRATIONS: Spec = Spec {
    table: "schema_migrations",
    filter: None,
    kind: Kind::Keyed,
    refs: &[],
};

/// The void ledger (personal-cfo-1cltt.5, vault-format B.2): append-only, so it is never dropped
/// from the scratch vault. The base image's copy is a prefix of the live one, and the swap appends
/// the live rows the base copy lacks, in ordinal order ([`overlay_voids`]).
const VOIDS: Spec = Spec {
    table: "sync_voids",
    filter: None,
    kind: Kind::Keyed,
    refs: &[],
};
/// The applied cursor: a singleton that only moves forward. The swapped-in vault keeps the larger
/// of its own (the rebase applied the pulled envelopes there) and the live one ([`overlay_position`]).
const POSITION: Spec = Spec {
    table: "sync_position",
    filter: None,
    kind: Kind::Keyed,
    refs: &[],
};

/// The audit event types written by a planned command's apply arm: the replay writes them again
/// under its own plan, so the live row is withheld (ADR 0073 Addendum D). Every other event type is
/// a stable security or capability acknowledgement, or a token-removal record, and is never
/// dropped.
pub(crate) const REPLAY_OWNED_AUDIT: &[&str] =
    &[crate::apply::household::HOUSEHOLD_TIMEZONE_CHANGED];

/// Every class-3 table the rebase accounts for, with the rule that carries it: overlaid, or
/// withheld/validated/rebuilt (`sync_outbox`, `projection_cursors`, and the three read by their
/// own rule). `tests` fails when the CLASS-0 manifest gains a class-3 table that is not here.
#[cfg(test)]
pub(crate) fn class_three_tables_handled() -> Vec<&'static str> {
    OVERLAID
        .iter()
        .map(|spec| spec.table)
        .chain([
            AUDIT.table,
            MEMOS.table,
            MIGRATIONS.table,
            VOIDS.table,
            POSITION.table,
            "sync_outbox",
            "projection_cursors",
            // The live closure (C.9) is neither overlaid nor read from the live vault: the base
            // image carries it at the accepted base, each pulled envelope's apply brings it forward
            // on the scratch (before the local replay, while the outbox is empty), and the replay
            // never writes it. The scratch's table is therefore the accepted closure at the new
            // head, and the swap takes it as it stands. Listing it in `OVERLAID` would be wrong:
            // `drop_inherited` would empty it and the live vault's copy would replace it.
            "sync_live_closure",
            // An attempt's cutover artifacts are stable across the swap like the artifact mapping:
            // the rebase never reads, writes or re-derives them.
            "sync_cutover_artifacts",
        ])
        .collect()
}

/// The base-inherited keys of every [`Kind::Keyed`] overlay table, captured when the scratch vault
/// is rolled back to the base.
pub(super) type Inherited = BTreeMap<&'static str, Vec<Vec<Value>>>;

/// Why a rebase is blocked by local state. Counts and tags only: a value never appears.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockCause {
    /// Live rows name a row of `target` that the rebuilt class-1 state lacks.
    MissingReference {
        /// The referencing column.
        column: &'static str,
        /// The class-1 table it names.
        target: &'static str,
        /// The rows that do.
        rows: Offending,
    },
    /// A row the pulled envelopes or the replay wrote has the key of a live row with other content.
    KeyCollision {
        /// The rows that collide.
        rows: Offending,
    },
    /// A scratch row cannot be dropped because class-1 state still refers to it.
    StillReferenced {
        /// The rows.
        rows: Offending,
    },
    /// A source row of an in-flight import has the id of a row a pulled envelope (or the replay)
    /// wrote: the same file was imported elsewhere. Blocks until bxsbz.8's AlreadyPresent rule.
    SourceIdCollision {
        /// The class-1b table.
        kind: &'static str,
        /// The rows.
        rows: Offending,
    },
    /// A live memo belongs to no planned or queued command and is not in the scratch vault.
    UnplannedMemo {
        /// The memos.
        rows: Offending,
    },
    /// A stable audit row has a command or correlation id that is not 16 bytes.
    MalformedAudit {
        /// The rows.
        rows: Offending,
    },
    /// The live and the scratch vault differ in a table's columns: they are not the same schema.
    SchemaDiffers,
    /// The applied migrations of the scratch vault are not the live vault's.
    MigrationHistoryDiffers,
    /// An outbox entry of the rebuilt vault names no operation-log row.
    OutboxWithoutLog {
        /// The entries.
        rows: Offending,
    },
    /// A projection cursor is ahead of the rebuilt operation log.
    CursorAhead {
        /// The cursors.
        rows: Offending,
    },
}

/// How many rows offended, and a few tags to tell them apart in the evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offending {
    /// The number of rows.
    pub count: usize,
    /// Up to five tags: the first 6 bytes of the SHA-256 of the row key, hex.
    pub sample: Vec<String>,
}

impl Offending {
    pub(super) fn from_keys(keys: &[Vec<u8>]) -> Self {
        Self {
            count: keys.len(),
            sample: keys.iter().take(5).map(|key| tag(key)).collect(),
        }
    }
}

impl BlockCause {
    fn describe(&self) -> String {
        match self {
            Self::MissingReference {
                column,
                target,
                rows,
            } => format!(
                "{} row(s) name a {target} the rebuilt vault does not have ({column})",
                rows.count
            ),
            Self::KeyCollision { rows } => {
                format!("{} row(s) collide with a row the rebase wrote", rows.count)
            }
            Self::StillReferenced { rows } => {
                format!(
                    "{} row(s) are still referenced by rebuilt state",
                    rows.count
                )
            }
            Self::SourceIdCollision { kind, rows } => format!(
                "{} {kind} row(s) of an in-flight import share an id with a row the rebase wrote",
                rows.count
            ),
            Self::UnplannedMemo { rows } => format!(
                "{} idempotency memo(s) belong to no planned or queued command",
                rows.count
            ),
            Self::MalformedAudit { rows } => {
                format!(
                    "{} audit row(s) have a malformed command or correlation id",
                    rows.count
                )
            }
            Self::SchemaDiffers => {
                "the live and the scratch vault are not the same schema".to_owned()
            }
            Self::MigrationHistoryDiffers => {
                "the scratch vault's migration history is not the live vault's".to_owned()
            }
            Self::OutboxWithoutLog { rows } => {
                format!("{} outbox entr(ies) name no operation-log row", rows.count)
            }
            Self::CursorAhead { rows } => {
                format!(
                    "{} projection cursor(s) are ahead of the operation log",
                    rows.count
                )
            }
        }
    }
}

/// The typed block (`RebaseBlockedLocalState`): the person's device-local state does not fit the
/// rebuilt vault. The live vault is untouched and `scratch` is kept as the evidence; nothing was
/// overlaid onto it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RebaseBlockedLocalState {
    /// The class-3 table.
    pub table: &'static str,
    /// What does not fit.
    pub cause: BlockCause,
    /// The scratch vault, kept for diagnosis.
    pub scratch: PathBuf,
}

impl RebaseBlockedLocalState {
    /// A sentence that names the table and the cause, never a value.
    #[must_use]
    pub fn describe(&self) -> String {
        format!(
            "the rebase is blocked by local state in {}: {}",
            self.table,
            self.cause.describe()
        )
    }
}

/// One table as read: its columns, its primary-key columns and its rows, sorted.
struct TableImage {
    table: &'static str,
    columns: Vec<String>,
    pk: Vec<usize>,
    rows: Vec<Vec<Value>>,
}

impl std::fmt::Debug for TableImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TableImage")
            .field("table", &self.table)
            .field("rows", &self.rows.len())
            .finish_non_exhaustive()
    }
}

impl TableImage {
    fn column(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c == name)
    }

    fn key_of(&self, row: &[Value]) -> Vec<Value> {
        self.pk.iter().map(|&i| row[i].clone()).collect()
    }
}

impl Drop for TableImage {
    fn drop(&mut self) {
        if !SECRET_BEARING_TABLES.contains(&self.table) {
            return;
        }
        for value in self.rows.iter_mut().flatten() {
            match value {
                Value::Text(text) => text.zeroize(),
                Value::Blob(bytes) => bytes.zeroize(),
                _ => {}
            }
        }
    }
}

/// The live vault's class-3 state and unpushed commands, captured together. Immutable: the
/// controller replays from [`Preservation::local`], not from a second read of the live vault.
pub struct Preservation {
    local: Vec<LocalCommand>,
    tables: Vec<TableImage>,
    audit: TableImage,
    memos: TableImage,
    migrations: TableImage,
    /// The void ledger and the applied cursor, which the overlay carries by their own rules.
    voids: TableImage,
    position: TableImage,
    /// The in-flight import's batch, records and parser runs, in that order.
    sources: Vec<TableImage>,
    digest: [u8; 32],
}

impl std::fmt::Debug for Preservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Preservation")
            .field("local_commands", &self.local.len())
            .field("tables", &self.tables)
            .field("digest", &self.digest)
            .finish_non_exhaustive()
    }
}

impl Preservation {
    /// The unpushed commands as of the capture, in local order: the immutable plan.
    #[must_use]
    pub fn local(&self) -> &[LocalCommand] {
        &self.local
    }

    /// A digest of everything captured. A controller that captured under the writer lock compares
    /// it with a second capture under the lock that installs the swap: unequal means the live
    /// vault moved on and the rebase starts over.
    #[must_use]
    pub const fn digest(&self) -> [u8; 32] {
        self.digest
    }

    /// The command ids a rebase plans or has queued: their memo and audit rows are withheld.
    fn planned_ids(&self) -> BTreeSet<Vec<u8>> {
        let mut ids: BTreeSet<Vec<u8>> = self
            .local
            .iter()
            .map(|c| c.meta.command_id.as_bytes().to_vec())
            .collect();
        if let Some(queue) = self.tables.iter().find(|t| t.table == "outbox_queue") {
            if let Some(column) = queue.column("command_id") {
                for row in &queue.rows {
                    if let Value::Blob(id) = &row[column] {
                        ids.insert(id.clone());
                    }
                }
            }
        }
        ids
    }
}

impl DbWorker {
    /// Capture the preservation image: under the writer lock, in one read transaction, every
    /// stable class-3 row and the unpushed commands. The live vault is only read.
    ///
    /// # Errors
    /// [`RebaseError::Db`], or whatever [`DbWorker::read_local_commands`] refuses.
    pub fn capture_preservation(&self) -> Result<Preservation, RebaseError> {
        let guard = self.lock();
        if guard.state != WorkerState::Healthy {
            return Err(DbError::WorkerUnavailable(guard.state).into());
        }
        capture_in(&guard.conn)
    }
}

/// [`DbWorker::capture_preservation`] on a connection the caller holds under the writer lock. The
/// swap uses it to compare the live vault with the image the rebase was built from.
pub(super) fn capture_in(conn: &Connection) -> Result<Preservation, RebaseError> {
    {
        let tx = conn.unchecked_transaction()?;
        let local = read_local_commands_on(&tx)?;
        let tables = OVERLAID
            .iter()
            .map(|spec| read_table(&tx, spec))
            .collect::<Result<Vec<_>, _>>()?;
        let audit = read_table(&tx, &AUDIT)?;
        let memos = read_table(&tx, &MEMOS)?;
        let migrations = read_table(&tx, &MIGRATIONS)?;
        let voids = read_table(&tx, &VOIDS)?;
        let position = read_table(&tx, &POSITION)?;
        let sources = [&SRC_BATCHES, &SRC_RECORDS, &SRC_RUNS]
            .into_iter()
            .map(|spec| read_table(&tx, spec))
            .collect::<Result<Vec<_>, _>>()?;
        drop(tx);
        let mut hasher = Sha256::new();
        for command in &local {
            hasher.update(command.meta.command_id.as_bytes());
        }
        for table in tables
            .iter()
            .chain([&audit, &memos, &migrations, &voids, &position])
            .chain(&sources)
        {
            hasher.update(table.table.as_bytes());
            for row in &table.rows {
                let mut buf = Vec::new();
                for value in row {
                    encode_value(&mut buf, value);
                }
                hasher.update(u64::try_from(buf.len()).unwrap_or(u64::MAX).to_be_bytes());
                hasher.update(&buf);
            }
        }
        Ok(Preservation {
            local,
            tables,
            audit,
            memos,
            migrations,
            voids,
            position,
            sources,
            digest: hasher.finalize().into(),
        })
    }
}

/// The keys of the class-3 rows the freshly opened scratch vault carries, per overlay table.
pub(super) fn inherited_keys(worker: &DbWorker) -> Result<Inherited, RebaseError> {
    let guard = worker.lock();
    let mut out = Inherited::new();
    for spec in OVERLAID.iter().filter(|s| s.kind == Kind::Keyed) {
        let image = read_table(&guard.conn, spec)?;
        let keys = image.rows.iter().map(|row| image.key_of(row)).collect();
        out.insert(spec.table, keys);
    }
    Ok(out)
}

/// The ids of every source batch and source record the base image carries: a row of an in-flight
/// import is carried only if the base does not already have it.
pub(super) fn base_source_ids(worker: &DbWorker) -> Result<BTreeSet<Vec<u8>>, RebaseError> {
    let guard = worker.lock();
    let mut stmt = guard
        .conn
        .prepare("SELECT id FROM source_batches UNION ALL SELECT id FROM source_records")?;
    let ids = stmt
        .query_map([], |r| r.get::<_, Vec<u8>>(0))?
        .collect::<Result<BTreeSet<_>, _>>()?;
    Ok(ids)
}

/// The source batch and record ids a command names. A command that is not listed here names none;
/// a pulled one that names a row of an in-flight import is caught as a collision instead.
fn source_ids_of(cmd: &crate::WriteCommand) -> Vec<Vec<u8>> {
    use crate::WriteCommand as W;
    match cmd {
        W::CreateSourceBatch { id, .. } => vec![id.as_uuid().as_bytes().to_vec()],
        W::AttachSourceRecord { id, batch_id, .. } => vec![
            id.as_uuid().as_bytes().to_vec(),
            batch_id.as_uuid().as_bytes().to_vec(),
        ],
        W::UpdateBatchState { batch_id, .. } => vec![batch_id.as_uuid().as_bytes().to_vec()],
        W::CommitImportedTransaction {
            source_record_id, ..
        } => vec![source_record_id.as_uuid().as_bytes().to_vec()],
        _ => Vec::new(),
    }
}

/// What an overlay did to one table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverlayTable {
    /// The table.
    pub table: &'static str,
    /// Base-inherited rows dropped.
    pub removed: usize,
    /// Live rows inserted.
    pub inserted: usize,
    /// Live rows already present, byte for byte.
    pub unchanged: usize,
    /// Live rows dropped because the thing they name is gone (a stale notice).
    pub stale: usize,
    /// Live rows deliberately not carried: rebuilt by the replay.
    pub withheld: usize,
}

/// What [`Scratch::overlay_class3`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverlayReport {
    /// One entry per table, in the order they were carried.
    pub tables: Vec<OverlayTable>,
}

impl OverlayReport {
    /// What happened to `table`.
    #[must_use]
    pub fn table(&self, table: &str) -> Option<&OverlayTable> {
        self.tables.iter().find(|t| t.table == table)
    }
}

impl Scratch<'_> {
    /// Carry the live vault's attachment staging into the scratch vault, **before** any command
    /// applies (`personal-cfo-5ymg8.6`, B2): the `attachment_staging` rows, and the staged crypto
    /// fields of `sync_artifacts`, read from the live vault. A scratch vault is the base image, so a
    /// CreateAttachment that applies on it, a pulled one whose artifact was materialized after the
    /// base was taken, or this device's own replayed one, would otherwise find no fields and stop
    /// with `ArtifactMissing`. Rows are carried byte for byte and keyed: a row the scratch vault
    /// holds is left, a staged field it lacks is set. Each carried key then counts as
    /// base-inherited, so the overlay drops it and puts the live vault's row back, and the
    /// pulled-effect registry settles it again.
    ///
    /// [`Scratch::apply_pulled`] and [`Scratch::apply_reconciled`] run it themselves, so neither
    /// `replay` nor `reconcile_and_replay` can skip it; it is public so that a driver can run it
    /// earlier. It runs **once** per scratch vault (a second call returns 0), and only on a rollback
    /// of the live vault ([`DbWorker::rollback_to`]), never on a scratch vault built from another
    /// image. The live vault is read, not written. The staging is part of the preservation image's
    /// digest, so a live vault that moves on after this read fails the swap's digest comparison and
    /// the rebase starts over.
    ///
    /// Returns how many rows were inserted or had staged fields set.
    ///
    /// # Errors
    /// [`RebaseError::Db`].
    pub fn carry_attachment_staging(&mut self) -> Result<usize, RebaseError> {
        if self.staging_carried {
            return Ok(0);
        }
        let images: Vec<(&'static str, TableImage)> = {
            let live = self.live.lock();
            if live.state != WorkerState::Healthy {
                return Err(DbError::WorkerUnavailable(live.state).into());
            }
            let tx = live.conn.unchecked_transaction()?;
            OVERLAID
                .iter()
                .filter(|spec| spec.table == "attachment_staging" || spec.table == "sync_artifacts")
                .map(|spec| Ok((spec.table, read_table(&tx, spec)?)))
                .collect::<Result<_, rusqlite::Error>>()?
        };
        let mut carried: Vec<(&'static str, Vec<Value>)> = Vec::new();
        {
            let guard = self.worker.lock();
            let tx = guard.conn.unchecked_transaction()?;
            for (name, table) in &images {
                let name: &'static str = name;
                let staged_columns: Vec<usize> = table
                    .columns
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.starts_with("staged_"))
                    .map(|(i, _)| i)
                    .collect();
                let staged_marker = table.column("staged_storage_id");
                let insert = format!(
                    "INSERT INTO {} ({}) VALUES ({})",
                    quote(name),
                    table
                        .columns
                        .iter()
                        .map(|c| quote(c))
                        .collect::<Vec<_>>()
                        .join(", "),
                    (1..=table.columns.len())
                        .map(|i| format!("?{i}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                for row in &table.rows {
                    // A sync_artifacts row is carried only for the staging it holds.
                    if name == "sync_artifacts"
                        && staged_marker.is_none_or(|i| matches!(row[i], Value::Null))
                    {
                        continue;
                    }
                    let key = table.key_of(row);
                    match row_by_key(&tx, table, &key)? {
                        None => {
                            tx.execute(&insert, params_from_iter(row.iter()))?;
                            carried.push((name, key));
                        }
                        Some(existing) if name == "sync_artifacts" => {
                            // The scratch row is the base's: the staged fields are what it lacks.
                            let lacks =
                                staged_marker.is_some_and(|i| matches!(existing[i], Value::Null));
                            if lacks {
                                let set = staged_columns
                                    .iter()
                                    .enumerate()
                                    .map(|(n, &i)| {
                                        format!("{} = ?{}", quote(&table.columns[i]), n + 1)
                                    })
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                let predicate = table
                                    .pk
                                    .iter()
                                    .enumerate()
                                    .map(|(n, &i)| {
                                        format!(
                                            "{} = ?{}",
                                            quote(&table.columns[i]),
                                            staged_columns.len() + n + 1
                                        )
                                    })
                                    .collect::<Vec<_>>()
                                    .join(" AND ");
                                let values = staged_columns
                                    .iter()
                                    .map(|&i| row[i].clone())
                                    .chain(key.iter().cloned());
                                tx.execute(
                                    &format!("UPDATE {} SET {set} WHERE {predicate}", quote(name)),
                                    params_from_iter(values),
                                )?;
                                carried.push((name, key));
                            }
                        }
                        Some(_) => {}
                    }
                }
            }
            tx.commit()?;
        }
        self.staging_carried = true;
        let count = carried.len();
        for (table, key) in carried {
            let keys = self.inherited.entry(table).or_default();
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        Ok(count)
    }

    /// Carry what was materialized in the live vault for a pulled envelope onto the scratch
    /// vault (`vault-format.md` C.9): the rows of `batches`, with only `records` of them, or
    /// with every record and parser run when `records` is `None`. A later envelope of the tail
    /// may still create a record that no envelope applied so far names, so all of a batch is
    /// carried only once the whole tail has applied.
    ///
    /// A carried id counts as held by the base: the scratch vault has the live row, so
    /// [`Scratch::overlay_class3`] does not add it a second time.
    pub(crate) fn carry_received(
        &mut self,
        batches: &BTreeSet<[u8; 16]>,
        records: Option<&[[u8; 16]]>,
    ) -> Result<(), RebaseError> {
        let mut wanted: Vec<(&'static str, &'static str, [u8; 16])> = batches
            .iter()
            .map(|batch| ("source_batches", "id", *batch))
            .collect();
        match records {
            Some(records) => wanted.extend(
                records
                    .iter()
                    .map(|record| ("source_records", "id", *record)),
            ),
            None => {
                for table in ["parser_runs", "source_records"] {
                    wanted.extend(
                        batches
                            .iter()
                            .map(|batch| (table, "source_batch_id", *batch)),
                    );
                }
            }
        }
        let mut found: Vec<(&'static str, Vec<String>, Vec<Value>)> = Vec::new();
        {
            let live = self.live.read_connection()?;
            for (table, column, id) in wanted {
                let columns = columns_of(&live, table)?;
                let mut statement = live.prepare(&format!(
                    "SELECT * FROM {} WHERE {} = ?1",
                    quote(table),
                    quote(column)
                ))?;
                let rows = statement
                    .query_map([id.as_slice()], |r| {
                        (0..columns.len())
                            .map(|i| r.get::<_, Value>(i))
                            .collect::<Result<Vec<_>, _>>()
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                found.extend(rows.into_iter().map(|row| (table, columns.clone(), row)));
            }
        }
        {
            let guard = self.worker.lock();
            let tx = guard.conn.unchecked_transaction()?;
            for (table, columns, row) in &found {
                let names: Vec<String> = columns.iter().map(|c| quote(c)).collect();
                let marks: Vec<String> = (1..=columns.len()).map(|i| format!("?{i}")).collect();
                let updates: Vec<String> = names
                    .iter()
                    .map(|name| format!("{name} = excluded.{name}"))
                    .collect();
                tx.execute(
                    &format!(
                        "INSERT INTO {} ({}) VALUES ({}) ON CONFLICT (id) DO UPDATE SET {}",
                        quote(table),
                        names.join(", "),
                        marks.join(", "),
                        updates.join(", ")
                    ),
                    params_from_iter(row.iter()),
                )?;
            }
            tx.commit()?;
        }
        for (_, columns, row) in found {
            let id = columns.iter().position(|c| c == "id").map(|i| &row[i]);
            if let Some(Value::Blob(id)) = id {
                self.base_sources.insert(id.clone());
            }
        }
        Ok(())
    }

    /// Have the next apply carry the live vault's attachment staging again: an attachment was
    /// received since the last time.
    pub(crate) fn recarry_attachment_staging(&mut self) {
        self.staging_carried = false;
    }

    /// Carry the live vault's stable class-3 state onto the rebuilt scratch vault, once, after
    /// [`Scratch::rebase_local`]. The whole overlay is one transaction: if any reference does not
    /// hold, nothing is written and the typed [`RebaseError::BlockedLocalState`] names why.
    ///
    /// # Errors
    /// [`RebaseError::OverlayBeforeReplay`], [`RebaseError::AlreadyOverlaid`],
    /// [`RebaseError::BlockedLocalState`], or [`RebaseError::Db`].
    pub fn overlay_class3(&mut self, image: &Preservation) -> Result<OverlayReport, RebaseError> {
        if !self.rebased {
            return Err(RebaseError::OverlayBeforeReplay);
        }
        if self.overlaid {
            return Err(RebaseError::AlreadyOverlaid);
        }
        let report = {
            let guard = self.worker.lock();
            let local: BTreeSet<Vec<u8>> = image
                .local
                .iter()
                .flat_map(|c| source_ids_of(&c.cmd))
                .collect();
            let pulled: BTreeSet<Vec<u8>> = self
                .pulled_commands
                .iter()
                .flat_map(|p| source_ids_of(&p.cmd))
                .collect();
            let carry = Carry {
                base: &self.base_sources,
                local: &local,
                pulled: &pulled,
            };
            // The device's own commands the tail applied here, whether still in the outbox or
            // already confirmed and removed from it: the scratch vault holds its own memo of each.
            let own: BTreeSet<Vec<u8>> = self
                .pulled_commands
                .iter()
                .filter(|p| p.own)
                .map(|p| p.meta.command_id.as_bytes().to_vec())
                .collect();
            overlay_in(
                &guard.conn,
                image,
                &self.inherited,
                &carry,
                &own,
                &self.path,
            )?
        };
        self.overlaid = true;
        Ok(report)
    }
}

/// What decides whether a source row of an in-flight import is carried.
struct Carry<'a> {
    /// The ids the base image already holds.
    base: &'a BTreeSet<Vec<u8>>,
    /// The ids an outbox command names: its replay or queue owns them.
    local: &'a BTreeSet<Vec<u8>>,
    /// The ids a pulled envelope names.
    pulled: &'a BTreeSet<Vec<u8>>,
}

fn overlay_in(
    conn: &Connection,
    image: &Preservation,
    inherited: &Inherited,
    carry: &Carry<'_>,
    own: &BTreeSet<Vec<u8>>,
    scratch: &Path,
) -> Result<OverlayReport, RebaseError> {
    let blocked = |table: &'static str, cause: BlockCause| {
        RebaseError::BlockedLocalState(Box::new(RebaseBlockedLocalState {
            table,
            cause,
            scratch: scratch.to_path_buf(),
        }))
    };
    let tx = conn.unchecked_transaction()?;

    for table in image.tables.iter().chain([
        &image.audit,
        &image.memos,
        &image.migrations,
        &image.voids,
        &image.position,
    ]) {
        if columns_of(&tx, table.table)? != table.columns {
            return Err(blocked(table.table, BlockCause::SchemaDiffers));
        }
    }
    let scratch_migrations = read_table(&tx, &MIGRATIONS)?;
    if migration_set(&scratch_migrations) != migration_set(&image.migrations) {
        return Err(blocked(
            MIGRATIONS.table,
            BlockCause::MigrationHistoryDiffers,
        ));
    }

    // Drop first, insert second: a key may be dropped and written back in the same overlay.
    let removed = OVERLAID
        .iter()
        .map(|spec| drop_inherited(&tx, spec, inherited, &blocked))
        .collect::<Result<Vec<_>, _>>()?;
    let mut report = OverlayReport::default();
    carry_sources(&tx, image, carry, &mut report, &blocked)?;
    for ((spec, table), removed) in OVERLAID.iter().zip(&image.tables).zip(removed) {
        let mut entry = OverlayTable {
            table: spec.table,
            removed,
            ..OverlayTable::default()
        };
        let rows: Vec<&Vec<Value>> = table.rows.iter().collect();
        place(&tx, spec, table, &rows, &mut entry, &blocked)?;
        report.tables.push(entry);
    }

    let mut audit = OverlayTable {
        table: AUDIT.table,
        ..OverlayTable::default()
    };
    overlay_audit(&tx, image, &mut audit, &blocked)?;
    report.tables.push(audit);

    let mut memos = OverlayTable {
        table: MEMOS.table,
        ..OverlayTable::default()
    };
    check_memos(&tx, image, own, &mut memos, &blocked)?;
    report.tables.push(memos);

    let mut voids = OverlayTable {
        table: VOIDS.table,
        ..OverlayTable::default()
    };
    overlay_voids(&tx, image, &mut voids, &blocked)?;
    report.tables.push(voids);

    let mut position = OverlayTable {
        table: POSITION.table,
        ..OverlayTable::default()
    };
    overlay_position(&tx, image, &mut position, &blocked)?;
    report.tables.push(position);

    check_outbox(&tx, &blocked)?;
    check_cursors(&tx, &blocked)?;
    tx.commit()?;
    Ok(report)
}

/// Delete the rows of `spec` the base carried. Returns how many.
fn drop_inherited(
    tx: &Connection,
    spec: &Spec,
    inherited: &Inherited,
    blocked: &dyn Fn(&'static str, BlockCause) -> RebaseError,
) -> Result<usize, RebaseError> {
    if spec.kind == Kind::ReplaceAll {
        return Ok(tx.execute(&format!("DELETE FROM {}", quote(spec.table)), [])?);
    }
    let pk = pk_columns(tx, spec.table)?;
    let predicate = pk
        .iter()
        .enumerate()
        .map(|(i, column)| format!("{} = ?{}", quote(column), i + 1))
        .collect::<Vec<_>>()
        .join(" AND ");
    let sql = format!("DELETE FROM {} WHERE {predicate}", quote(spec.table));
    let mut removed = 0;
    let mut still_referenced = Vec::new();
    for key in inherited.get(spec.table).into_iter().flatten() {
        match tx.execute(&sql, params_from_iter(key.iter())) {
            Ok(n) => removed += n,
            // A defensive net, unreachable at schema 78: nothing references a table the overlay drops
            // (the only such foreign key was the old `dedupe_decisions.staged_transaction_id`), and
            // `carry_sources` only adds source rows. `fk_classes` (its empty `KNOWN_VIOLATIONS`) stops
            // a replicated table from gaining a foreign key into a class-3 one, so it stays that way.
            Err(rusqlite::Error::SqliteFailure(error, _))
                if error.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY =>
            {
                still_referenced.push(key_bytes(key));
            }
            Err(other) => return Err(other.into()),
        }
    }
    if still_referenced.is_empty() {
        Ok(removed)
    } else {
        Err(blocked(
            spec.table,
            BlockCause::StillReferenced {
                rows: Offending::from_keys(&still_referenced),
            },
        ))
    }
}

/// Insert `rows` of `table` into the scratch vault: references checked first, then each row is
/// skipped if it is already there byte for byte and refused if its key holds other content.
fn place(
    tx: &Connection,
    spec: &Spec,
    table: &TableImage,
    rows: &[&Vec<Value>],
    entry: &mut OverlayTable,
    blocked: &dyn Fn(&'static str, BlockCause) -> RebaseError,
) -> Result<(), RebaseError> {
    let mut keep: Vec<&Vec<Value>> = rows.to_vec();
    for reference in spec.refs {
        let Some(column) = table.column(reference.column) else {
            return Err(blocked(spec.table, BlockCause::SchemaDiffers));
        };
        let lookup = format!(
            "SELECT EXISTS (SELECT 1 FROM {} WHERE {} = ?1)",
            quote(reference.target_table),
            quote(reference.target_column)
        );
        let mut missing = Vec::new();
        keep.retain(|row| {
            let value = &row[column];
            if matches!(value, Value::Null) {
                return true;
            }
            let found: bool = tx
                .query_row(&lookup, [value], |r| r.get(0))
                .unwrap_or(false);
            if found {
                return true;
            }
            match reference.missing {
                Missing::Block => missing.push(key_bytes(&table.key_of(row))),
                Missing::Drop => entry.stale += 1,
            }
            false
        });
        if !missing.is_empty() {
            return Err(blocked(
                spec.table,
                BlockCause::MissingReference {
                    column: reference.column,
                    target: reference.target_table,
                    rows: Offending::from_keys(&missing),
                },
            ));
        }
    }

    let columns = table
        .columns
        .iter()
        .map(|c| quote(c))
        .collect::<Vec<_>>()
        .join(", ");
    let marks = (1..=table.columns.len())
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let insert = format!(
        "INSERT INTO {} ({columns}) VALUES ({marks})",
        quote(spec.table)
    );
    let mut collisions = Vec::new();
    for row in keep {
        if spec.kind == Kind::Keyed {
            if let Some(existing) = row_by_key(tx, table, &table.key_of(row))? {
                if existing == **row {
                    entry.unchanged += 1;
                } else {
                    collisions.push(key_bytes(&table.key_of(row)));
                }
                continue;
            }
        }
        tx.execute(&insert, params_from_iter(row.iter()))?;
        entry.inserted += 1;
    }
    if collisions.is_empty() {
        Ok(())
    } else {
        Err(blocked(
            spec.table,
            BlockCause::KeyCollision {
                rows: Offending::from_keys(&collisions),
            },
        ))
    }
}

/// Carry the void ledger: append the live rows the scratch vault lacks, in ordinal order. The ledger
/// is append-only (its triggers refuse an update or a delete), so the base image's copy is a prefix
/// of the live one and nothing is dropped; a rebase that restored the ledger as it was at capture
/// could re-admit a position a void already skipped. A live row whose ordinal the scratch vault
/// holds with other content, or one the ledger's own triggers refuse (a gap, an overlap), is a
/// [`BlockCause::KeyCollision`]: the two ledgers are not one history.
fn overlay_voids(
    tx: &Connection,
    image: &Preservation,
    entry: &mut OverlayTable,
    blocked: &dyn Fn(&'static str, BlockCause) -> RebaseError,
) -> Result<(), RebaseError> {
    let table = &image.voids;
    let Some(ordinal) = table.column("ordinal") else {
        return Err(blocked(VOIDS.table, BlockCause::SchemaDiffers));
    };
    let mut rows: Vec<&Vec<Value>> = table.rows.iter().collect();
    rows.sort_by_key(|row| match &row[ordinal] {
        Value::Integer(n) => *n,
        _ => i64::MAX,
    });
    let columns = table
        .columns
        .iter()
        .map(|c| quote(c))
        .collect::<Vec<_>>()
        .join(", ");
    let marks = (1..=table.columns.len())
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let insert = format!(
        "INSERT INTO {} ({columns}) VALUES ({marks})",
        quote(VOIDS.table)
    );
    let mut collisions = Vec::new();
    for row in rows {
        match row_by_key(tx, table, &table.key_of(row))? {
            Some(existing) if existing == *row => entry.unchanged += 1,
            Some(_) => collisions.push(key_bytes(&table.key_of(row))),
            None => match tx.execute(&insert, params_from_iter(row.iter())) {
                Ok(_) => entry.inserted += 1,
                Err(rusqlite::Error::SqliteFailure(error, _))
                    if error.code == rusqlite::ErrorCode::ConstraintViolation =>
                {
                    collisions.push(key_bytes(&table.key_of(row)));
                }
                Err(other) => return Err(other.into()),
            },
        }
    }
    if collisions.is_empty() {
        Ok(())
    } else {
        Err(blocked(
            VOIDS.table,
            BlockCause::KeyCollision {
                rows: Offending::from_keys(&collisions),
            },
        ))
    }
}

/// Carry the applied cursor forward only. The rebase applied the pulled envelopes in the scratch
/// vault, so its cursor is normally ahead of the live one and is kept as it is; the live value is
/// taken only when it is the larger (a void honored after the base moved the cursor past a range the
/// pull never reached), never an older one over a newer. A live cursor the scratch vault has no row
/// for is inserted; a different `snapshot_root` is a [`BlockCause::KeyCollision`], because the root
/// of a replica never changes. A raised or inserted row counts as `inserted`; a scratch value that
/// was already the larger as `unchanged`.
fn overlay_position(
    tx: &Connection,
    image: &Preservation,
    entry: &mut OverlayTable,
    blocked: &dyn Fn(&'static str, BlockCause) -> RebaseError,
) -> Result<(), RebaseError> {
    let table = &image.position;
    let (Some(root), Some(next)) = (table.column("snapshot_root"), table.column("next_to_apply"))
    else {
        return Err(blocked(POSITION.table, BlockCause::SchemaDiffers));
    };
    let Some(live) = table.rows.first() else {
        return Ok(());
    };
    let scratch: Option<(Value, i64)> = tx
        .query_row(
            "SELECT snapshot_root, next_to_apply FROM sync_position WHERE singleton = 1",
            [],
            |r| Ok((r.get::<_, Value>(0)?, r.get::<_, i64>(1)?)),
        )
        .map(Some)
        .or_else(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })?;
    let Value::Integer(live_next) = live[next] else {
        return Err(blocked(POSITION.table, BlockCause::SchemaDiffers));
    };
    match scratch {
        None => {
            tx.execute(
                "INSERT INTO sync_position (singleton, snapshot_root, next_to_apply)
                 VALUES (1, ?1, ?2)",
                rusqlite::params![live[root], live_next],
            )?;
            entry.inserted += 1;
        }
        Some((scratch_root, _)) if scratch_root != live[root] => {
            return Err(blocked(
                POSITION.table,
                BlockCause::KeyCollision {
                    rows: Offending::from_keys(&[b"singleton".to_vec()]),
                },
            ));
        }
        Some((_, scratch_next)) if scratch_next >= live_next => entry.unchanged += 1,
        Some(_) => {
            tx.execute(
                "UPDATE sync_position SET next_to_apply = ?1 WHERE singleton = 1",
                [live_next],
            )?;
            entry.inserted += 1;
        }
    }
    Ok(())
}

/// Carry the class-1b rows of an import still in progress, with its staging rows, as one local unit
/// (bxsbz.6 AC5). A row is carried only if the base image does not hold it and no envelope or outbox
/// command names it, so it has never left this device; a row such a command names is not carried
/// here (its command replays or queues on its own). A candidate whose id the scratch vault already
/// holds was written by a pulled envelope or the replay: the same file was imported elsewhere, and
/// the rebase blocks with a typed cause until bxsbz.8's AlreadyPresent rule.
fn carry_sources(
    tx: &Connection,
    image: &Preservation,
    carry: &Carry<'_>,
    report: &mut OverlayReport,
    blocked: &dyn Fn(&'static str, BlockCause) -> RebaseError,
) -> Result<(), RebaseError> {
    let specs = [&SRC_BATCHES, &SRC_RECORDS, &SRC_RUNS];
    let mut carried_batches: BTreeSet<Vec<u8>> = BTreeSet::new();
    for (spec, table) in specs.into_iter().zip(&image.sources) {
        let Some(id_column) = table.column("id") else {
            return Err(blocked(spec.table, BlockCause::SchemaDiffers));
        };
        let batch_column = table.column("source_batch_id");
        let mut entry = OverlayTable {
            table: spec.table,
            ..OverlayTable::default()
        };
        let mut rows: Vec<&Vec<Value>> = Vec::new();
        let mut collisions = Vec::new();
        for row in &table.rows {
            let Value::Blob(id) = &row[id_column] else {
                continue;
            };
            if carry.base.contains(id) {
                continue;
            }
            // A pulled envelope names this id: the same file was imported elsewhere.
            let exists = row_by_key(tx, table, &table.key_of(row))?.is_some();
            if exists && carry.pulled.contains(id) {
                collisions.push(key_bytes(&table.key_of(row)));
                continue;
            }
            if carry.local.contains(id) || carry.pulled.contains(id) {
                continue;
            }
            // A record or run is carried only with its batch (or the base's).
            if let Some(batch_column) = batch_column {
                if let Value::Blob(batch) = &row[batch_column] {
                    if !carry.base.contains(batch) && !carried_batches.contains(batch) {
                        continue;
                    }
                }
            }
            if exists {
                collisions.push(key_bytes(&table.key_of(row)));
                continue;
            }
            rows.push(row);
        }
        if !collisions.is_empty() {
            return Err(blocked(
                spec.table,
                BlockCause::SourceIdCollision {
                    kind: spec.table,
                    rows: Offending::from_keys(&collisions),
                },
            ));
        }
        if spec.table == "source_batches" {
            for row in &rows {
                if let Value::Blob(id) = &row[id_column] {
                    carried_batches.insert(id.clone());
                }
            }
        }
        place(tx, spec, table, &rows, &mut entry, blocked)?;
        report.tables.push(entry);
    }
    Ok(())
}

/// Carry the stable audit rows; withhold the replay-owned ones. Audit is append-only, so nothing
/// is ever dropped: a base-inherited row is also a live row, and is found already in place.
fn overlay_audit(
    tx: &Connection,
    image: &Preservation,
    entry: &mut OverlayTable,
    blocked: &dyn Fn(&'static str, BlockCause) -> RebaseError,
) -> Result<(), RebaseError> {
    let table = &image.audit;
    let (Some(kind), Some(command), Some(correlation)) = (
        table.column("event_type"),
        table.column("command_id"),
        table.column("correlation_id"),
    ) else {
        return Err(blocked(AUDIT.table, BlockCause::SchemaDiffers));
    };
    let mut stable = Vec::new();
    let mut malformed = Vec::new();
    for row in &table.rows {
        if let Value::Text(event) = &row[kind] {
            if REPLAY_OWNED_AUDIT.contains(&event.as_str()) {
                entry.withheld += 1;
                continue;
            }
        }
        let well_formed = |v: &Value| matches!(v, Value::Blob(b) if b.len() == 16);
        if well_formed(&row[command]) && well_formed(&row[correlation]) {
            stable.push(row);
        } else {
            malformed.push(key_bytes(&table.key_of(row)));
        }
    }
    if !malformed.is_empty() {
        return Err(blocked(
            AUDIT.table,
            BlockCause::MalformedAudit {
                rows: Offending::from_keys(&malformed),
            },
        ));
    }
    place(tx, &AUDIT, table, &stable, entry, blocked)
}

/// A live memo is withheld when its command is planned or queued (the replay rebuilt it or
/// queued it without one) or is one of the device's `own` commands the tail applied (that apply
/// wrote its memo), and otherwise must already be in the scratch vault, unchanged.
fn check_memos(
    tx: &Connection,
    image: &Preservation,
    own: &BTreeSet<Vec<u8>>,
    entry: &mut OverlayTable,
    blocked: &dyn Fn(&'static str, BlockCause) -> RebaseError,
) -> Result<(), RebaseError> {
    let table = &image.memos;
    let Some(command) = table.column("command_id") else {
        return Err(blocked(MEMOS.table, BlockCause::SchemaDiffers));
    };
    let planned = image.planned_ids();
    let mut unplanned = Vec::new();
    for row in &table.rows {
        if matches!(&row[command], Value::Blob(id) if planned.contains(id) || own.contains(id)) {
            entry.withheld += 1;
            continue;
        }
        let key = table.key_of(row);
        match row_by_key(tx, table, &key)? {
            Some(existing) if existing == *row => entry.unchanged += 1,
            _ => unplanned.push(key_bytes(&key)),
        }
    }
    if unplanned.is_empty() {
        Ok(())
    } else {
        Err(blocked(
            MEMOS.table,
            BlockCause::UnplannedMemo {
                rows: Offending::from_keys(&unplanned),
            },
        ))
    }
}

/// Every outbox entry of the rebuilt vault names its operation-log row (the manifest's
/// `reference_validation` for `sync_outbox`).
fn check_outbox(
    tx: &Connection,
    blocked: &dyn Fn(&'static str, BlockCause) -> RebaseError,
) -> Result<(), RebaseError> {
    let mut stmt = tx.prepare(
        "SELECT o.command_id FROM sync_outbox o
          WHERE NOT EXISTS (SELECT 1 FROM operation_log l
                             WHERE l.command_id = o.command_id AND l.op_seq = o.op_seq)",
    )?;
    let orphans = stmt
        .query_map([], |r| r.get::<_, Vec<u8>>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    if orphans.is_empty() {
        Ok(())
    } else {
        Err(blocked(
            "sync_outbox",
            BlockCause::OutboxWithoutLog {
                rows: Offending::from_keys(&orphans),
            },
        ))
    }
}

/// The rebuild wrote the projection cursors; one ahead of the rebuilt log is not valid evidence.
fn check_cursors(
    tx: &Connection,
    blocked: &dyn Fn(&'static str, BlockCause) -> RebaseError,
) -> Result<(), RebaseError> {
    let mut stmt = tx.prepare(
        "SELECT read_model_name FROM projection_cursors
          WHERE last_applied_op_seq > (SELECT COALESCE(MAX(op_seq), 0) FROM operation_log)",
    )?;
    let ahead = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    if ahead.is_empty() {
        Ok(())
    } else {
        let keys: Vec<Vec<u8>> = ahead.into_iter().map(String::into_bytes).collect();
        Err(blocked(
            "projection_cursors",
            BlockCause::CursorAhead {
                rows: Offending::from_keys(&keys),
            },
        ))
    }
}

fn migration_set(table: &TableImage) -> BTreeSet<Vec<u8>> {
    let (Some(version), Some(hash)) = (table.column("version"), table.column("content_hash"))
    else {
        return BTreeSet::new();
    };
    table
        .rows
        .iter()
        .map(|row| key_bytes(&[row[version].clone(), row[hash].clone()]))
        .collect()
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn columns_of(conn: &Connection, table: &str) -> Result<Vec<String>, rusqlite::Error> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({})", quote(table)))?;
    let columns = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<Result<_, _>>();
    columns
}

/// The primary-key column names of `table`, in key order.
fn pk_columns(conn: &Connection, table: &str) -> Result<Vec<String>, rusqlite::Error> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({})", quote(table)))?;
    let mut keyed = stmt
        .query_map([], |r| Ok((r.get::<_, i64>(5)?, r.get::<_, String>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    keyed.retain(|(position, _)| *position > 0);
    keyed.sort();
    Ok(keyed.into_iter().map(|(_, name)| name).collect())
}

fn read_table(conn: &Connection, spec: &Spec) -> Result<TableImage, rusqlite::Error> {
    // Check the logical count (including a founder) before allocating the image.
    if spec.table == "sync_epoch_map" {
        let count: i64 = conn.query_row(
            "SELECT (SELECT count(*) FROM sync_epoch_map) + (SELECT count(*) FROM sync_genesis)",
            [],
            |r| r.get(0),
        )?;
        if usize::try_from(count)
            .ok()
            .is_none_or(|n| n > sync_core::membership::MAX_CHAIN_LEN)
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
    }
    let columns = columns_of(conn, spec.table)?;
    let pk_names = pk_columns(conn, spec.table)?;
    let pk = pk_names
        .iter()
        .filter_map(|name| columns.iter().position(|c| c == name))
        .collect();
    let select = columns
        .iter()
        .map(|c| projection(spec.table, c))
        .collect::<Vec<_>>()
        .join(", ");
    let filter = spec
        .filter
        .map_or_else(String::new, |f| format!(" WHERE {f}"));
    let mut stmt = conn.prepare(&format!(
        "SELECT {select} FROM {}{filter}",
        quote(spec.table)
    ))?;
    let mut rows = stmt
        .query_map([], |r| image_row(r, spec.table, &columns))?
        .collect::<Result<Vec<_>, _>>()?;
    rows.sort_by_key(|row| key_bytes(row));
    Ok(TableImage {
        table: spec.table,
        columns,
        pk,
        rows,
    })
}

/// The most bytes a signed record column of `table` may hold.
fn record_limit(table: &str, column: &str) -> Option<usize> {
    use sync_core::membership::{MAX_EPOCH_RECORD_LEN, MAX_MEMBERSHIP_RECORD_LEN};
    match (table, column) {
        ("sync_genesis" | "sync_epoch_map", "membership_record") => Some(MAX_MEMBERSHIP_RECORD_LEN),
        ("sync_genesis" | "sync_epoch_map", "epoch_record") => Some(MAX_EPOCH_RECORD_LEN),
        _ => None,
    }
}

/// What to select for `column`. SQLite builds every value it projects, so a record's bound has to
/// be in the SQL: a value outside it is not read and comes back as the integer 0, which
/// [`image_row`] refuses. A genuine NULL stays NULL.
fn projection(table: &str, column: &str) -> String {
    let name = quote(column);
    match record_limit(table, column) {
        None => name,
        Some(limit) => format!(
            "CASE WHEN {name} IS NULL THEN NULL \
             WHEN typeof({name}) = 'blob' AND length({name}) BETWEEN 1 AND {limit} THEN {name} \
             ELSE 0 END"
        ),
    }
}

// Preservation copies opaque records without replaying them. The rows come from a statement that
// selects `projection`, both on capture and on scratch comparisons.
fn image_row(
    row: &rusqlite::Row<'_>,
    table: &str,
    columns: &[String],
) -> rusqlite::Result<Vec<Value>> {
    for (i, column) in columns.iter().enumerate() {
        if record_limit(table, column).is_none() {
            continue;
        }
        match row.get_ref(i)? {
            rusqlite::types::ValueRef::Blob(_) => (),
            rusqlite::types::ValueRef::Null
                if table == "sync_epoch_map" && column == "membership_record" => {}
            _ => return Err(rusqlite::Error::InvalidQuery),
        }
    }
    (0..columns.len()).map(|i| row.get(i)).collect()
}

/// The row of `table` with primary key `key`, in the scratch vault.
fn row_by_key(
    conn: &Connection,
    table: &TableImage,
    key: &[Value],
) -> Result<Option<Vec<Value>>, rusqlite::Error> {
    if table.pk.is_empty() {
        return Ok(None);
    }
    let select = table
        .columns
        .iter()
        .map(|c| projection(table.table, c))
        .collect::<Vec<_>>()
        .join(", ");
    let predicate = table
        .pk
        .iter()
        .enumerate()
        .map(|(i, &column)| format!("{} = ?{}", quote(&table.columns[column]), i + 1))
        .collect::<Vec<_>>()
        .join(" AND ");
    let mut stmt = conn.prepare(&format!(
        "SELECT {select} FROM {} WHERE {predicate}",
        quote(table.table)
    ))?;
    let mut rows = stmt.query(params_from_iter(key.iter()))?;
    match rows.next()? {
        Some(r) => image_row(r, table.table, &table.columns).map(Some),
        None => Ok(None),
    }
}

/// A canonical, injective encoding of one value.
fn encode_value(buf: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Null => buf.push(0),
        Value::Integer(n) => {
            buf.push(1);
            buf.extend_from_slice(&n.to_be_bytes());
        }
        Value::Real(x) => {
            buf.push(2);
            buf.extend_from_slice(&x.to_bits().to_be_bytes());
        }
        Value::Text(text) => {
            buf.push(3);
            buf.extend_from_slice(&u64::try_from(text.len()).unwrap_or(u64::MAX).to_be_bytes());
            buf.extend_from_slice(text.as_bytes());
        }
        Value::Blob(bytes) => {
            buf.push(4);
            buf.extend_from_slice(&u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_be_bytes());
            buf.extend_from_slice(bytes);
        }
    }
}

fn key_bytes(values: &[Value]) -> Vec<u8> {
    let mut buf = Vec::new();
    for value in values {
        encode_value(&mut buf, value);
    }
    buf
}

/// A short, value-free tag for a row key: enough to tell rows apart in evidence.
fn tag(key: &[u8]) -> String {
    Sha256::digest(key)[..6]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{projection, Value};
    use sync_core::membership::{MAX_EPOCH_RECORD_LEN, MAX_MEMBERSHIP_RECORD_LEN};

    /// What the statement itself yields: a refusal after the row arrived would pass a test of the
    /// capture alone.
    #[test]
    fn an_overlong_record_is_not_projected() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        for table in ["sync_genesis", "sync_epoch_map"] {
            for (column, limit) in [
                ("membership_record", MAX_MEMBERSHIP_RECORD_LEN),
                ("epoch_record", MAX_EPOCH_RECORD_LEN),
            ] {
                let sql = format!(
                    "SELECT {} FROM (SELECT ?1 AS {column})",
                    projection(table, column)
                );
                let select = |value: Value| -> Value {
                    conn.query_row(&sql, [value], |r| r.get(0)).unwrap()
                };
                let exact = Value::Blob(vec![0; limit]);
                assert_eq!(select(exact.clone()), exact);
                assert_eq!(select(Value::Blob(vec![0; limit + 1])), Value::Integer(0));
                assert_eq!(select(Value::Blob(Vec::new())), Value::Integer(0));
                assert_eq!(select(Value::Null), Value::Null);
            }
        }
    }
}
