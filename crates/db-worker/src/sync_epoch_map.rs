//! The durable epoch map (personal-cfo-elciw; `vault-format.md` C.6 freshness rule 5): every
//! accepted epoch record with its log position and the membership record it brought, so that the
//! verified state can be judged against the witness from the vault alone.
//!
//! Row 1 of the map is the founder's `sync_genesis` row, at position 0; `sync_epoch_map` (class 3,
//! migration 81) holds the rows after it. A vault with no genesis of its own holds row 1 in the
//! table; nothing writes such a root yet. The table only grows.
//!
//! The order is: judge what the vault holds, commit the new rows durably, then raise the witness. A
//! crash between the last two leaves a map ahead of the witness, which the next
//! [`DbWorker::admit_sync`] proves and records. The witness is never born here, the map is never
//! repaired from the witness or from a service, and a longer map is accepted only when its prefix
//! is exactly what the witness names.
//!
//! The mark names ids and a count, not log positions: a position changed without breaking their
//! order is not detected from it.

use platform_traits::{RollbackWitness, VerifiedMark};
use rusqlite::{params, Connection};
use sync_core::membership::{
    extend, SignedRecord, VerifiedState, MAX_CHAIN_LEN, MAX_EPOCH_BODY, MAX_EPOCH_RECORD_LEN,
    MAX_MEMBERSHIP_RECORD_LEN,
};
use thiserror::Error;
use uuid::Uuid;
use vault_crypto::sync_counter::{verified_mark_of, VerifiedStateError, VerifiedStateGuard};

use crate::sync_genesis::{
    self, GenesisState, GenesisStoreError, PersistedGenesis, EPOCH_SQL_LIMIT, MEMBERSHIP_SQL_LIMIT,
};
use crate::{DbError, DbWorker, WorkerState};

// Keep an oversized optional record distinct from a rotation's genuine NULL.
const SELECT_ROWS: &str = "SELECT ordinal, position_be,
    CASE WHEN typeof(epoch_record) = 'blob' AND length(epoch_record) BETWEEN 1 AND ?1 THEN epoch_record END,
    CASE WHEN typeof(membership_record) = 'blob' AND length(membership_record) BETWEEN 1 AND ?2 THEN membership_record END,
    membership_record IS NOT NULL
    FROM sync_epoch_map ORDER BY ordinal";

/// One row of the map.
#[derive(Clone, PartialEq, Eq)]
pub struct EpochMapEntry {
    /// The place of the epoch record in the chain, from 1.
    pub ordinal: u64,
    /// The log position the epoch boundary was observed at. It is not authenticated.
    pub position: u64,
    /// The signed epoch record.
    pub epoch_record: Vec<u8>,
    /// The signed membership record this epoch record brought; `None` for a forced rotation.
    pub membership_record: Option<Vec<u8>>,
}

impl EpochMapEntry {
    fn within_bounds(&self) -> bool {
        (1..=MAX_EPOCH_RECORD_LEN).contains(&self.epoch_record.len())
            && self
                .membership_record
                .as_ref()
                .is_none_or(|m| (1..=MAX_MEMBERSHIP_RECORD_LEN).contains(&m.len()))
    }
}

fn bounded_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<Option<EpochMapEntry>> {
    let Some(epoch_record) = row.get(2)? else {
        return Ok(None);
    };
    let membership_record: Option<Vec<u8>> = row.get(3)?;
    if membership_record.is_none() && row.get::<_, bool>(4)? {
        return Ok(None);
    }
    let Ok(ordinal) = u64::try_from(row.get::<_, i64>(0)?) else {
        return Ok(None);
    };
    Ok(Some(EpochMapEntry {
        ordinal,
        position: u64::from_be_bytes(row.get(1)?),
        epoch_record,
        membership_record,
    }))
}

impl core::fmt::Debug for EpochMapEntry {
    /// The records are the root of the chain: they are not printed.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("EpochMapEntry")
            .field("ordinal", &self.ordinal)
            .field("position", &self.position)
            .finish_non_exhaustive()
    }
}

/// The map as verified and, through [`DbWorker::admit_sync`], judged against the witness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedEpochMap {
    genesis: Option<PersistedGenesis>,
    entries: Vec<EpochMapEntry>,
    state: VerifiedState,
    mark: Option<VerifiedMark>,
    /// The open of the vault that admitted this map.
    session: Uuid,
}

impl VerifiedEpochMap {
    /// The founder's genesis, read in the same snapshot as the rows.
    #[must_use]
    pub const fn genesis(&self) -> Option<&PersistedGenesis> {
        self.genesis.as_ref()
    }

    /// Every row, the genesis first. Empty when the vault holds no verified state.
    #[must_use]
    pub fn entries(&self) -> &[EpochMapEntry] {
        &self.entries
    }

    /// The chain the rows verify to.
    #[must_use]
    pub const fn state(&self) -> &VerifiedState {
        &self.state
    }

    /// The mark of the whole map; `None` when it is empty.
    #[must_use]
    pub const fn mark(&self) -> Option<VerifiedMark> {
        self.mark
    }

    /// The row in force for log position `seq`: the last one whose position is below it.
    #[must_use]
    pub fn entry_for_seq(&self, seq: u64) -> Option<&EpochMapEntry> {
        self.entries.iter().rev().find(|entry| entry.position < seq)
    }
}

/// Why the map could not be admitted or extended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum EpochMapError {
    /// The store could not be read or written, or the worker is not healthy.
    #[error("the epoch map is not available")]
    Unavailable,
    /// What the vault holds is not a map this module writes, or does not verify.
    #[error("the epoch map does not verify")]
    Corrupt,
    /// The records offered do not extend the map. Nothing was written.
    #[error("the records do not extend the epoch map")]
    Invalid,
    /// There is no map to extend, or enabling Sync is not published.
    #[error("this vault has no epoch map to extend")]
    NotExtendable,
    /// The map changed, or the vault was reopened, after the records were checked against it.
    /// Nothing was written.
    #[error("the epoch map changed since it was read")]
    Stale,
    /// The witness refused the map, or could not answer.
    #[error("{0}")]
    Verified(VerifiedStateError),
}

impl From<DbError> for EpochMapError {
    fn from(_: DbError) -> Self {
        Self::Unavailable
    }
}

impl From<VerifiedStateError> for EpochMapError {
    fn from(error: VerifiedStateError) -> Self {
        Self::Verified(error)
    }
}

impl From<GenesisStoreError> for EpochMapError {
    fn from(error: GenesisStoreError) -> Self {
        match error {
            GenesisStoreError::Corrupt => Self::Corrupt,
            _ => Self::Unavailable,
        }
    }
}

fn unavailable(_: rusqlite::Error) -> EpochMapError {
    EpochMapError::Unavailable
}

const ROLLED_BACK: EpochMapError = EpochMapError::Verified(VerifiedStateError::StateRolledBack);

/// The rows as stored. `entries` is the dense prefix; `damaged` says more was there than that.
struct Stored {
    genesis: Option<PersistedGenesis>,
    entries: Vec<EpochMapEntry>,
    state: VerifiedState,
    damaged: bool,
    /// The founder row names another vault, so nothing of this vault's chain is held.
    foreign: bool,
}

impl Stored {
    // Stop on the first bad row, rather than retaining an unverified suffix.
    fn accept(&mut self, entry: EpochMapEntry) -> bool {
        if follows(&self.entries, &entry) {
            if let Some(next) = extend_chain(&self.state, &entry) {
                self.state = next;
                self.entries.push(entry);
                return true;
            }
        }
        self.damaged = true;
        false
    }
}

/// Read the logical map of `vault_id`. The caller holds one snapshot.
fn read(conn: &Connection, vault_id: &[u8; 16]) -> Result<Stored, EpochMapError> {
    let mut stored = Stored {
        genesis: None,
        entries: Vec::new(),
        state: VerifiedState::empty(*vault_id),
        damaged: false,
        foreign: false,
    };
    let genesis = match sync_genesis::load(conn) {
        Err(GenesisStoreError::Corrupt) => {
            stored.damaged = true;
            return Ok(stored);
        }
        result => result?,
    };
    if let Some(genesis) = genesis {
        if genesis.vault_id != *vault_id {
            stored.damaged = true;
            stored.foreign = true;
            return Ok(stored);
        }
        if !stored.accept(EpochMapEntry {
            ordinal: 1,
            position: 0,
            epoch_record: genesis.epoch_record.clone(),
            membership_record: Some(genesis.membership_record.clone()),
        }) {
            return Ok(stored);
        }
        stored.genesis = Some(genesis);
    }
    let mut statement = conn.prepare(SELECT_ROWS).map_err(unavailable)?;
    let mut rows = statement
        .query(params![EPOCH_SQL_LIMIT, MEMBERSHIP_SQL_LIMIT])
        .map_err(unavailable)?;
    while let Some(row) = rows.next().map_err(unavailable)? {
        if stored.entries.len() >= MAX_CHAIN_LEN {
            stored.damaged = true;
            break;
        }
        let Some(entry) = bounded_entry(row).map_err(unavailable)? else {
            stored.damaged = true;
            break;
        };
        if !stored.accept(entry) {
            break;
        }
    }
    // Nothing is appended to a founder before it is published, and `Published` is never left.
    // The rows stay in `entries`, so the witnessed prefix is still judged first.
    if stored.entries.len() > 1
        && stored
            .genesis
            .as_ref()
            .is_some_and(|genesis| genesis.state != GenesisState::Published)
    {
        stored.damaged = true;
    }
    Ok(stored)
}

/// Whether `entry` is the row that may come after `entries`.
fn follows(entries: &[EpochMapEntry], entry: &EpochMapEntry) -> bool {
    entry.ordinal == entries.len() as u64 + 1
        && entries
            .last()
            .map_or(entry.position == 0, |last| entry.position >= last.position)
}

/// The chain after one more row, which brings exactly one new epoch record and at most the one
/// membership record it names.
fn extend_chain(state: &VerifiedState, entry: &EpochMapEntry) -> Option<VerifiedState> {
    let membership = entry.membership_record.as_deref();
    let next = extend(
        state,
        membership.as_slice(),
        &[entry.epoch_record.as_slice()],
    )
    .ok()?;
    let id = SignedRecord::parse(&entry.epoch_record, MAX_EPOCH_BODY)
        .ok()?
        .id();
    // `extend` accepts a repeat of a held record; a row never is one.
    (next.epoch_head_id() == Some(id)
        && state.epoch_head_id() != Some(id)
        && next.head_version() == state.head_version() + u64::from(membership.is_some()))
    .then_some(next)
}

/// Judge the stored map against what the witness holds. Changes nothing. Loss or divergence the
/// witness can show takes precedence over damage.
fn judge(
    session: Uuid,
    vault_id: &[u8; 16],
    stored: Stored,
    witnessed: Option<VerifiedMark>,
) -> Result<VerifiedEpochMap, EpochMapError> {
    let Stored {
        genesis,
        entries,
        state,
        damaged,
        foreign,
    } = stored;
    let real = witnessed.filter(|mark| !mark.is_birth());
    // With no mark at all, another vault's founder is damage: there is nothing it could lose.
    if witnessed.is_none() && !foreign && (damaged || !entries.is_empty()) {
        return Err(ROLLED_BACK);
    }
    let mark = verified_mark_of(&state, entries.len() as u64);
    // The witnessed prefix first, whatever is above it. All five fields: progress alone would
    // accept a longer chain that replaced a record.
    if let Some(prior) = real.filter(|prior| Some(*prior) != mark) {
        let count = usize::try_from(prior.positioned_records).map_err(|_| ROLLED_BACK)?;
        let prefix = entries.get(..count).ok_or(ROLLED_BACK)?;
        let prefix_state = prefix
            .iter()
            .try_fold(VerifiedState::empty(*vault_id), |s, e| extend_chain(&s, e))
            .ok_or(ROLLED_BACK)?;
        if verified_mark_of(&prefix_state, prior.positioned_records) != Some(prior) {
            return Err(ROLLED_BACK);
        }
    }
    if damaged {
        return Err(EpochMapError::Corrupt);
    }
    Ok(VerifiedEpochMap {
        genesis,
        entries,
        state,
        mark,
        session,
    })
}

fn vault_id_of(conn: &Connection) -> Result<[u8; 16], EpochMapError> {
    conn.query_row(
        "SELECT vault_id FROM vault_metadata WHERE singleton = 1",
        [],
        |r| r.get(0),
    )
    .map_err(unavailable)
}

/// The mark of the verified state the vault holds, without a witness to judge it by.
pub(crate) fn loaded_mark(conn: &Connection) -> Result<Option<VerifiedMark>, EpochMapError> {
    // One snapshot for both reads. A caller inside a transaction (`write_sync_state`) has one
    // already, and SQLite refuses a second BEGIN.
    let _snapshot = if conn.is_autocommit() {
        Some(conn.unchecked_transaction().map_err(unavailable)?)
    } else {
        None
    };
    let vault_id = match sync_genesis::load(conn)? {
        Some(genesis) => genesis.vault_id,
        None => vault_id_of(conn)?,
    };
    let stored = read(conn, &vault_id)?;
    if stored.damaged {
        return Err(EpochMapError::Corrupt);
    }
    Ok(verified_mark_of(&stored.state, stored.entries.len() as u64))
}

fn read_snapshot(conn: &Connection, vault_id: &[u8; 16]) -> Result<Stored, EpochMapError> {
    let tx = conn.unchecked_transaction().map_err(unavailable)?;
    read(&tx, vault_id)
}

/// Judge the map and, where it is ahead of the witness, record it. The caller holds the writer
/// lock.
fn admit_held<W: RollbackWitness>(
    session: Uuid,
    conn: &Connection,
    vault_id: &[u8; 16],
    witness: &W,
) -> Result<VerifiedEpochMap, EpochMapError> {
    let stored = read_snapshot(conn, vault_id)?;
    let witnessed = witness
        .verified_mark(vault_id)
        .map_err(VerifiedStateError::from)?;
    let map = judge(session, vault_id, stored, witnessed)?;
    if let (Some(prior), Some(mark)) = (witnessed, map.mark) {
        VerifiedStateGuard::new(witness).advance_from(vault_id, &prior, &mark)?;
    }
    Ok(map)
}

/// Run `f` in a transaction whose commit is on disk when this returns: `synchronous` at least
/// `FULL`, and `fullfsync` (on macOS a plain `fsync` leaves the drive's cache unflushed).
fn commit_durably(
    conn: &Connection,
    f: impl FnOnce(&Connection) -> Result<(), EpochMapError>,
) -> Result<(), EpochMapError> {
    let pragma = |name: &str| -> Result<i64, EpochMapError> {
        conn.pragma_query_value(None, name, |r| r.get(0))
            .map_err(unavailable)
    };
    let (synchronous, fullfsync) = (pragma("synchronous")?, pragma("fullfsync")?);
    let set = |name: &str, value: i64| conn.pragma_update(None, name, value).map_err(unavailable);
    set("synchronous", synchronous.max(2))?;
    set("fullfsync", 1)?;
    let result = (|| {
        let tx = conn.unchecked_transaction().map_err(unavailable)?;
        f(&tx)?;
        tx.commit().map_err(unavailable)
    })();
    set("fullfsync", fullfsync)?;
    set("synchronous", synchronous)?;
    result
}

impl DbWorker {
    /// The gate every Sync session passes first, on every start: load the whole map, verify it from
    /// the genesis, judge it against `witness`, and record it where it is ahead (a crash between a
    /// commit and its mark). No service call, key install or object open happens here.
    ///
    /// No host calls this yet.
    ///
    /// # Errors
    /// [`EpochMapError`]; on any error Sync stays unavailable.
    pub fn admit_sync<W: RollbackWitness>(
        &self,
        witness: &W,
    ) -> Result<VerifiedEpochMap, EpochMapError> {
        let guard = self.lock();
        if guard.state != WorkerState::Healthy {
            return Err(EpochMapError::Unavailable);
        }
        let vault_id = vault_id_of(&guard.conn)?;
        admit_held(self.session, &guard.conn, &vault_id, witness)
    }

    /// Append the records that follow `basis`, all or none, then raise the witness. An exact repeat
    /// of a held row changes nothing. The writer lock is held from the check to the mark, so no
    /// write, rekey or swap comes between them. A `basis` from an earlier open of the vault is
    /// [`EpochMapError::Stale`]: admit again.
    ///
    /// The caller verified the records off the lock and has not used them: they may be used only
    /// after this returns `Ok`. A record that conflicts with a held one is refused as
    /// [`EpochMapError::Invalid`]; telling a fork apart and halting is the caller's, over every
    /// record the service showed it (C.6 rule 4).
    ///
    /// # Errors
    /// [`EpochMapError`]. A [`EpochMapError::Verified`] from the mark leaves the committed rows in
    /// place; the next [`Self::admit_sync`] settles them.
    pub fn append_epoch_records<W: RollbackWitness>(
        &self,
        witness: &W,
        basis: &VerifiedEpochMap,
        records: &[EpochMapEntry],
    ) -> Result<VerifiedEpochMap, EpochMapError> {
        let guard = self.lock();
        if guard.state != WorkerState::Healthy {
            return Err(EpochMapError::Unavailable);
        }
        if basis.session != self.session {
            return Err(EpochMapError::Stale);
        }
        let vault_id = vault_id_of(&guard.conn)?;
        let held = admit_held(self.session, &guard.conn, &vault_id, witness)?;
        if held.entries != basis.entries || *held.state.vault_id() != *basis.state.vault_id() {
            return Err(EpochMapError::Stale);
        }
        let published = held
            .genesis
            .as_ref()
            .is_none_or(|genesis| genesis.state == GenesisState::Published);
        let Some(prior) = held.mark.filter(|_| published) else {
            return Err(EpochMapError::NotExtendable);
        };
        let mut all = held.entries;
        let held_len = all.len();
        let mut state = held.state;
        for record in records {
            let at = usize::try_from(record.ordinal).map_err(|_| EpochMapError::Invalid)?;
            if (1..=all.len()).contains(&at) {
                if all[at - 1] != *record {
                    return Err(EpochMapError::Invalid);
                }
            } else if follows(&all, record) && all.len() < MAX_CHAIN_LEN && record.within_bounds() {
                state = extend_chain(&state, record).ok_or(EpochMapError::Invalid)?;
                all.push(record.clone());
            } else {
                return Err(EpochMapError::Invalid);
            }
        }
        let fresh = &all[held_len..];
        if fresh.is_empty() {
            return Ok(VerifiedEpochMap {
                entries: all,
                state,
                ..held
            });
        }

        commit_durably(&guard.conn, |tx| {
            for entry in fresh {
                tx.execute(
                    "INSERT INTO sync_epoch_map
                         (ordinal, position_be, epoch_record, membership_record)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![
                        i64::try_from(entry.ordinal).map_err(|_| EpochMapError::Invalid)?,
                        entry.position.to_be_bytes(),
                        entry.epoch_record,
                        entry.membership_record
                    ],
                )
                .map_err(unavailable)?;
            }
            let written = read(tx, &vault_id)?;
            if written.damaged || written.entries != all {
                return Err(EpochMapError::Corrupt);
            }
            Ok(())
        })?;

        // The committed rows, against the same mark as before the write.
        let committed = judge(
            self.session,
            &vault_id,
            read_snapshot(&guard.conn, &vault_id)?,
            Some(prior),
        )?;
        let mark = committed.mark.ok_or(EpochMapError::Corrupt)?;
        VerifiedStateGuard::new(witness).advance_from(&vault_id, &prior, &mark)?;
        Ok(committed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_and_append_limits_apply_before_parsing() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE sync_epoch_map (ordinal INTEGER PRIMARY KEY, position_be BLOB, epoch_record BLOB, membership_record BLOB)").unwrap();
        for (epoch, membership, accepted) in [
            (MAX_EPOCH_RECORD_LEN, Some(MAX_MEMBERSHIP_RECORD_LEN), true),
            (MAX_EPOCH_RECORD_LEN, None, true),
            (MAX_EPOCH_RECORD_LEN + 1, None, false),
            (1, Some(MAX_MEMBERSHIP_RECORD_LEN + 1), false),
        ] {
            let entry = EpochMapEntry {
                ordinal: 2,
                position: 1,
                epoch_record: vec![0; epoch],
                membership_record: membership.map(|n| vec![0; n]),
            };
            assert_eq!(entry.within_bounds(), accepted);
            conn.execute(
                "INSERT OR REPLACE INTO sync_epoch_map VALUES (2, ?1, ?2, ?3)",
                params![
                    1_u64.to_be_bytes(),
                    entry.epoch_record,
                    entry.membership_record
                ],
            )
            .unwrap();
            let mut stmt = conn.prepare(SELECT_ROWS).unwrap();
            let loaded = stmt
                .query_row(
                    params![EPOCH_SQL_LIMIT, MEMBERSHIP_SQL_LIMIT],
                    bounded_entry,
                )
                .unwrap();
            assert_eq!(loaded, accepted.then_some(entry));
        }
    }
}
