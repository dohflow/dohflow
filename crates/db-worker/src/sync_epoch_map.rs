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
use sync_core::membership::{extend, SignedRecord, VerifiedState, MAX_CHAIN_LEN, MAX_EPOCH_BODY};
use thiserror::Error;
use uuid::Uuid;
use vault_crypto::sync_counter::{verified_mark_of, VerifiedStateError, VerifiedStateGuard};

use crate::sync_genesis::{self, GenesisState, GenesisStoreError, PersistedGenesis};
use crate::{DbError, DbWorker, WorkerState};

/// The longest stored record: a 4-byte length, the body and a 64-byte signature.
const MAX_RECORD_LEN: usize = 4 + MAX_EPOCH_BODY + 64;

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
    damaged: bool,
}

/// Read the logical map of `vault_id`. The caller holds one snapshot.
fn read(conn: &Connection, vault_id: &[u8; 16]) -> Result<Stored, EpochMapError> {
    let genesis = sync_genesis::load(conn)?;
    let mut entries = Vec::new();
    if let Some(genesis) = &genesis {
        if genesis.vault_id != *vault_id {
            return Err(EpochMapError::Corrupt);
        }
        entries.push(EpochMapEntry {
            ordinal: 1,
            position: 0,
            epoch_record: genesis.epoch_record.clone(),
            membership_record: Some(genesis.membership_record.clone()),
        });
    }
    // A record past its bound is never read out, and rows past the chain bound are never read.
    let bound = i64::try_from(MAX_RECORD_LEN).map_err(|_| EpochMapError::Corrupt)?;
    let mut statement = conn
        .prepare(
            "SELECT ordinal, position_be,
                    CASE WHEN length(epoch_record) <= ?1 THEN epoch_record END,
                    CASE WHEN length(membership_record) <= ?1 THEN membership_record END,
                    COALESCE(length(membership_record) > ?1, 0)
             FROM sync_epoch_map ORDER BY ordinal",
        )
        .map_err(unavailable)?;
    let rows = statement
        .query_map([bound], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, [u8; 8]>(1)?,
                r.get::<_, Option<Vec<u8>>>(2)?,
                r.get::<_, Option<Vec<u8>>>(3)?,
                r.get::<_, bool>(4)?,
            ))
        })
        .map_err(unavailable)?;
    let mut damaged = false;
    for row in rows {
        let (ordinal, position, epoch_record, membership_record, long_membership) =
            row.map_err(unavailable)?;
        let Some(epoch_record) =
            epoch_record.filter(|_| !long_membership && entries.len() < MAX_CHAIN_LEN)
        else {
            damaged = true;
            break;
        };
        let entry = EpochMapEntry {
            ordinal: u64::try_from(ordinal).map_err(|_| EpochMapError::Corrupt)?,
            position: u64::from_be_bytes(position),
            epoch_record,
            membership_record,
        };
        // A gap, a second root or a position that goes back ends what may be read: the rows
        // above it are never promoted.
        if !follows(&entries, &entry) {
            damaged = true;
            break;
        }
        entries.push(entry);
    }
    Ok(Stored {
        genesis,
        entries,
        damaged,
    })
}

/// Whether `entry` is the row that may come after `entries`.
fn follows(entries: &[EpochMapEntry], entry: &EpochMapEntry) -> bool {
    entry.ordinal == entries.len() as u64 + 1
        && entries
            .last()
            .map_or(entry.position == 0, |last| entry.position >= last.position)
}

/// The chain the leading rows verify to. `complete` says every row did.
struct Replayed {
    state: VerifiedState,
    /// The mark of the first `prefix` rows, if they all verified.
    prefix_mark: Option<VerifiedMark>,
    complete: bool,
}

/// The chain after one more row, which brings exactly one new epoch record and at most the one
/// membership record it names.
fn step(state: &VerifiedState, entry: &EpochMapEntry) -> Option<VerifiedState> {
    let memberships: Vec<&[u8]> = entry.membership_record.iter().map(Vec::as_slice).collect();
    let next = extend(state, &memberships, &[entry.epoch_record.as_slice()]).ok()?;
    let id = SignedRecord::parse(&entry.epoch_record, MAX_EPOCH_BODY)
        .ok()?
        .id();
    // `extend` accepts a repeat of a held record; a row never is one.
    (next.epoch_head_id() == Some(id)
        && state.epoch_head_id() != Some(id)
        && next.head_version() == state.head_version() + memberships.len() as u64)
        .then_some(next)
}

/// Verify the rows one at a time, up to the first that does not.
fn replay(vault_id: &[u8; 16], entries: &[EpochMapEntry], prefix: Option<u64>) -> Replayed {
    let mut replayed = Replayed {
        state: VerifiedState::empty(*vault_id),
        prefix_mark: None,
        complete: false,
    };
    for entry in entries {
        let Some(next) = step(&replayed.state, entry) else {
            return replayed;
        };
        replayed.state = next;
        if prefix == Some(entry.ordinal) {
            replayed.prefix_mark = verified_mark_of(&replayed.state, entry.ordinal);
        }
    }
    replayed.complete = true;
    replayed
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
        damaged,
    } = stored;
    let real = witnessed.filter(|mark| !mark.is_birth());
    if witnessed.is_none() && (damaged || !entries.is_empty()) {
        return Err(ROLLED_BACK);
    }
    let replayed = replay(vault_id, &entries, real.map(|mark| mark.positioned_records));
    // The witnessed prefix first, whatever is above it. All five fields: progress alone would
    // accept a longer chain that replaced a record.
    if real.is_some() && replayed.prefix_mark != real {
        return Err(ROLLED_BACK);
    }
    if damaged || !replayed.complete {
        return Err(EpochMapError::Corrupt);
    }
    let state = replayed.state;
    let mark = verified_mark_of(&state, entries.len() as u64);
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
    let replayed = replay(&vault_id, &stored.entries, None);
    if stored.damaged || !replayed.complete {
        return Err(EpochMapError::Corrupt);
    }
    Ok(verified_mark_of(
        &replayed.state,
        stored.entries.len() as u64,
    ))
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
        let mut all = held.entries.clone();
        for record in records {
            let at = usize::try_from(record.ordinal).map_err(|_| EpochMapError::Invalid)?;
            if (1..=all.len()).contains(&at) {
                if all[at - 1] != *record {
                    return Err(EpochMapError::Invalid);
                }
            } else if follows(&all, record) && all.len() < MAX_CHAIN_LEN {
                all.push(record.clone());
            } else {
                return Err(EpochMapError::Invalid);
            }
        }
        let fresh = &all[held.entries.len()..];
        if fresh.is_empty() {
            return Ok(held);
        }
        if !replay(&vault_id, &all, None).complete {
            return Err(EpochMapError::Invalid);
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
