//! The persisted genesis (personal-cfo-1cltt.4 AC5; `vault-format.md` C.6).
//!
//! Enabling Sync on the founding device is `prepare_genesis`, then **persist the records**, then
//! `install_genesis`, then publish. The records are the start of the accepted epoch chain, and the
//! row in `sync_genesis` (class 3, migration 68) is the authority for them: a vault that holds one
//! never mints a second genesis, a retry installs from these exact bytes, and a lost `K_1` or `S` is
//! restored by unsealing them with the device's agreement key.
//!
//! The row is written once and its records never change. Its `state` only moves forward:
//!
//! ```text
//! Persisted -> Installed -> Published
//!     \            \
//!      +------------+--> VaultKnown          (terminal: the service already knows the vault)
//!      +------------+--> GenesisResumeLost   (terminal: the service holds a genesis snapshot
//!                                             this device can no longer send)
//! ```
//!
//! `VaultKnown` records that the service refused this genesis because the vault already exists
//! (R39). Such a genesis is never published, retried or re-minted, and nothing in the vault is
//! discarded: the device bootstraps from the service's snapshot instead.
//!
//! `GenesisResumeLost` records that an earlier attempt of **this** genesis reached the service (it
//! staged the snapshot, or the genesis is installed) and the saved container that was sent is gone,
//! so a fresh export would differ from what the service holds. Nothing is published, minted or
//! discarded, and the state is persisted so that a restart never retries: every retry would seal
//! again and burn a counter. The device shows it in Sync status with the support path; it does not
//! bootstrap on its own, because the vault holds changes the service's snapshot lacks.

use rusqlite::{params, Connection, OptionalExtension};
use sync_core::membership::{verify_chain, MAX_EPOCH_RECORD_LEN, MAX_MEMBERSHIP_RECORD_LEN};
use thiserror::Error;

use crate::DbError;
use platform_traits::VerifiedMark;

// The record bounds as SQL parameters: SQLite integers are signed. Both are a few KiB or MiB.
pub(crate) const EPOCH_SQL_LIMIT: i64 = MAX_EPOCH_RECORD_LEN as i64;
pub(crate) const MEMBERSHIP_SQL_LIMIT: i64 = MAX_MEMBERSHIP_RECORD_LEN as i64;

/// How far enabling got. See the module comment for the only moves allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum GenesisState {
    /// The records are durable; no key has been installed from them.
    Persisted,
    /// `K_1` and `S` are installed from the records; nothing has been published.
    Installed,
    /// The service accepted the genesis.
    Published,
    /// The service refused it because the vault already exists. Terminal.
    VaultKnown,
    /// An earlier attempt of this genesis reached the service and the container it sent is gone, so
    /// a fresh export would not be what the service holds. Terminal.
    GenesisResumeLost,
}

impl GenesisState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Persisted => "Persisted",
            Self::Installed => "Installed",
            Self::Published => "Published",
            Self::VaultKnown => "VaultKnown",
            Self::GenesisResumeLost => "GenesisResumeLost",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "Persisted" => Some(Self::Persisted),
            "Installed" => Some(Self::Installed),
            "Published" => Some(Self::Published),
            "VaultKnown" => Some(Self::VaultKnown),
            "GenesisResumeLost" => Some(Self::GenesisResumeLost),
            _ => None,
        }
    }

    /// Whether the state may move to `to` (or already is `to`).
    const fn may_become(self, to: Self) -> bool {
        matches!(
            (self, to),
            (Self::Persisted, Self::Persisted | Self::Installed)
                | (Self::Installed, Self::Installed | Self::Published)
                | (Self::Published, Self::Published)
                | (Self::VaultKnown, Self::VaultKnown)
                | (Self::GenesisResumeLost, Self::GenesisResumeLost)
                | (
                    Self::Persisted | Self::Installed,
                    Self::VaultKnown | Self::GenesisResumeLost
                )
        )
    }
}

/// The genesis this vault persisted.
#[derive(Clone, PartialEq, Eq)]
pub struct PersistedGenesis {
    /// The vault the genesis founds.
    pub vault_id: [u8; 16],
    /// The signed membership record (version 1, `add`).
    pub membership_record: Vec<u8>,
    /// The signed reason-1 epoch record, sealed to the founding device only.
    pub epoch_record: Vec<u8>,
    /// How far enabling got.
    pub state: GenesisState,
    /// The `operation_log` high-water mark read in the transaction that exported the genesis
    /// snapshot (`None` until an export is made). A log that has grown past it once the genesis is
    /// published holds local commands the genesis does not carry.
    pub export_high_water: Option<u64>,
    /// The id of the genesis snapshot this device published, recorded when the genesis was
    /// recorded as published (`None` before that, for a genesis that ended any other way, and for a
    /// vault that enabled Sync under a build that did not record it).
    pub genesis_snapshot_id: Option<[u8; 16]>,
    /// The SHA-256 of the container this device sent for it; `Some` exactly when
    /// [`Self::genesis_snapshot_id`] is.
    pub genesis_container_sha256: Option<[u8; 32]>,
}

impl core::fmt::Debug for PersistedGenesis {
    /// The records are signed and sealed, but they are the root of the epoch chain: they are not
    /// printed.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PersistedGenesis")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

/// Why the genesis could not be read or changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum GenesisStoreError {
    /// The store could not be read or written.
    #[error("the persisted genesis is not available")]
    Unavailable,
    /// A genesis is already persisted and these are not its records. A vault has one genesis.
    #[error("a different genesis is already persisted")]
    Conflict,
    /// There is no persisted genesis to move.
    #[error("no genesis is persisted")]
    NotPersisted,
    /// The state cannot move that way.
    #[error("the genesis state cannot move from {from:?} to {to:?}")]
    BadTransition {
        /// Where it is.
        from: GenesisState,
        /// Where it was asked to go.
        to: GenesisState,
    },
    /// The records offered do not verify as a genesis for this vault (a chain of one membership
    /// record and one epoch record). Nothing was written.
    #[error("the records are not a valid genesis for this vault")]
    Invalid,
    /// The persisted records no longer verify as a chain for the vault, or the row is not what this
    /// module writes: damage after the write. Nothing is installed from them.
    #[error("the persisted genesis does not verify")]
    Corrupt,
}

impl From<DbError> for GenesisStoreError {
    fn from(_: DbError) -> Self {
        Self::Unavailable
    }
}

fn unavailable(_: rusqlite::Error) -> GenesisStoreError {
    GenesisStoreError::Unavailable
}

/// `vault_id`, `membership_record`, `epoch_record`, `state`, `export_high_water`,
/// `genesis_snapshot_id` and `genesis_container_sha256` as the table stores them.
type GenesisRow = (
    [u8; 16],
    Option<Vec<u8>>,
    Option<Vec<u8>>,
    Option<GenesisState>,
    Option<i64>,
    Option<[u8; 16]>,
    Option<[u8; 32]>,
);

/// The persisted genesis, if any.
///
/// # Errors
/// [`GenesisStoreError::Unavailable`] or [`GenesisStoreError::Corrupt`].
pub fn load(conn: &Connection) -> Result<Option<PersistedGenesis>, GenesisStoreError> {
    let row: Option<GenesisRow> = conn
        .query_row(
            "SELECT vault_id,
                    CASE WHEN typeof(membership_record) = 'blob' AND length(membership_record) BETWEEN 1 AND ?1 THEN membership_record END,
                    CASE WHEN typeof(epoch_record) = 'blob' AND length(epoch_record) BETWEEN 1 AND ?2 THEN epoch_record END,
                    state, export_high_water,
                    genesis_snapshot_id, genesis_container_sha256
             FROM sync_genesis WHERE singleton = 1",
            params![MEMBERSHIP_SQL_LIMIT, EPOCH_SQL_LIMIT],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get_ref(3)?.as_str().ok().and_then(GenesisState::parse),
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .optional()
        .map_err(unavailable)?;
    row.map(
        |(vault_id, membership_record, epoch_record, state, high_water, snapshot_id, digest)| {
            Ok(PersistedGenesis {
                vault_id,
                membership_record: membership_record.ok_or(GenesisStoreError::Corrupt)?,
                epoch_record: epoch_record.ok_or(GenesisStoreError::Corrupt)?,
                state: state.ok_or(GenesisStoreError::Corrupt)?,
                export_high_water: high_water
                    .map(|mark| u64::try_from(mark).map_err(|_| GenesisStoreError::Corrupt))
                    .transpose()?,
                genesis_snapshot_id: snapshot_id,
                genesis_container_sha256: digest,
            })
        },
    )
    .transpose()
}

/// Persist the genesis records, durably, before any key is installed from them. Idempotent: the
/// same bytes again change nothing and return the current state, so a crash and a retry land on one
/// genesis. Different records are [`GenesisStoreError::Conflict`], because a vault has one.
///
/// The first write verifies the records as a genesis for `vault_id` and refuses anything else with
/// [`GenesisStoreError::Invalid`], writing nothing. Call it inside the writer's transaction; the caller records the verified-state birth mark in the
/// witness first (C.6 freshness rule 5), so a crash between the two is not read as a restore.
///
/// # Errors
/// [`GenesisStoreError`].
pub fn persist(
    conn: &Connection,
    vault_id: &[u8; 16],
    membership_record: &[u8],
    epoch_record: &[u8],
    now: &str,
) -> Result<GenesisState, GenesisStoreError> {
    if let Some(held) = load(conn)? {
        return if held.vault_id == *vault_id
            && held.membership_record == membership_record
            && held.epoch_record == epoch_record
        {
            Ok(held.state)
        } else {
            Err(GenesisStoreError::Conflict)
        };
    }
    // The first write is checked, so a torn record, or one vault's records filed under another,
    // can never become the vault's one genesis (a later correct genesis would be a Conflict).
    // One membership record and one epoch record verified from the empty state are a genesis by
    // construction: the chain checks refuse any first record that is not version 1.
    verify_chain(vault_id, &[membership_record], &[epoch_record])
        .map_err(|_| GenesisStoreError::Invalid)?;
    conn.execute(
        "INSERT INTO sync_genesis
             (singleton, vault_id, membership_record, epoch_record, state, persisted_at, updated_at)
         VALUES (1, ?1, ?2, ?3, 'Persisted', ?4, ?4)",
        params![vault_id, membership_record, epoch_record, now],
    )
    .map_err(unavailable)?;
    Ok(GenesisState::Persisted)
}

/// Record the `operation_log` high-water mark of the transaction that exported the genesis
/// snapshot. A later export replaces an earlier mark (the earlier one was never sealed, or the
/// caller would have resumed its saved container instead); a mark cannot be recorded for a genesis
/// that has been published or refused.
///
/// # Errors
/// [`GenesisStoreError::NotPersisted`], or [`GenesisStoreError::BadTransition`] for a genesis that
/// is already in a terminal state or `Published`.
pub fn record_export_mark(
    conn: &Connection,
    high_water: u64,
    now: &str,
) -> Result<(), GenesisStoreError> {
    let held = load(conn)?.ok_or(GenesisStoreError::NotPersisted)?;
    if !matches!(
        held.state,
        GenesisState::Persisted | GenesisState::Installed
    ) {
        return Err(GenesisStoreError::BadTransition {
            from: held.state,
            to: held.state,
        });
    }
    let mark = i64::try_from(high_water).map_err(|_| GenesisStoreError::Corrupt)?;
    conn.execute(
        "UPDATE sync_genesis SET export_high_water = ?1, updated_at = ?2 WHERE singleton = 1",
        params![mark, now],
    )
    .map_err(unavailable)?;
    Ok(())
}

/// Record which snapshot the genesis was and the SHA-256 of the container this device sent for
/// it (`personal-cfo-1cltt.5`). Call it in the transaction that records the genesis as
/// `Published`, **before** the saved container is dropped: the saved container is the only other
/// place either value lives. The same values again change nothing; other values for a genesis that
/// already has them are [`GenesisStoreError::Conflict`], because a vault has one genesis snapshot.
///
/// # Errors
/// [`GenesisStoreError::NotPersisted`], [`GenesisStoreError::BadTransition`] for a genesis that
/// is not `Published` or `Installed` (a refused or lost genesis has no snapshot of its own to
/// record), or [`GenesisStoreError::Conflict`].
pub fn record_genesis_snapshot(
    conn: &Connection,
    snapshot_id: &[u8; 16],
    container_sha256: &[u8; 32],
    now: &str,
) -> Result<(), GenesisStoreError> {
    let held = load(conn)?.ok_or(GenesisStoreError::NotPersisted)?;
    if !matches!(
        held.state,
        GenesisState::Installed | GenesisState::Published
    ) {
        return Err(GenesisStoreError::BadTransition {
            from: held.state,
            to: held.state,
        });
    }
    if let (Some(id), Some(digest)) = (held.genesis_snapshot_id, held.genesis_container_sha256) {
        return if &id == snapshot_id && &digest == container_sha256 {
            Ok(())
        } else {
            Err(GenesisStoreError::Conflict)
        };
    }
    conn.execute(
        "UPDATE sync_genesis
         SET genesis_snapshot_id = ?1, genesis_container_sha256 = ?2, updated_at = ?3
         WHERE singleton = 1",
        params![snapshot_id, container_sha256, now],
    )
    .map_err(unavailable)?;
    Ok(())
}

/// Move the persisted genesis forward to `to`. Moving to the state it is already in is a no-op, so
/// a retried step is safe; any other move that the diagram in the module comment does not draw is
/// [`GenesisStoreError::BadTransition`] and changes nothing.
///
/// # Errors
/// [`GenesisStoreError`].
pub fn advance(
    conn: &Connection,
    to: GenesisState,
    now: &str,
) -> Result<GenesisState, GenesisStoreError> {
    let held = load(conn)?.ok_or(GenesisStoreError::NotPersisted)?;
    if !held.state.may_become(to) {
        return Err(GenesisStoreError::BadTransition {
            from: held.state,
            to,
        });
    }
    if held.state != to {
        conn.execute(
            "UPDATE sync_genesis SET state = ?1, updated_at = ?2 WHERE singleton = 1",
            params![to.as_str(), now],
        )
        .map_err(unavailable)?;
        // A genesis that ends without the vault arming leaves nothing that can replay a Create or
        // seal its artifact, so the staging kept for the gap goes with the state, in the caller's
        // transaction (`write_sync_state`). The blobs it named are the sweep's.
        if matches!(
            to,
            GenesisState::VaultKnown | GenesisState::GenesisResumeLost
        ) {
            conn.execute(
                "DELETE FROM attachment_staging WHERE create_applied = 1",
                [],
            )
            .map_err(unavailable)?;
        }
    }
    Ok(to)
}

/// The mark of the verified Sync state this vault holds: `None` when it holds none, otherwise the
/// mark of the whole epoch map (the genesis and every row after it, `sync_epoch_map`).
///
/// It judges nothing against a witness; [`crate::DbWorker::admit_sync`] does.
///
/// # Errors
/// [`GenesisStoreError::Corrupt`] if the records do not verify as a map for the vault.
pub fn loaded_verified_mark(conn: &Connection) -> Result<Option<VerifiedMark>, GenesisStoreError> {
    crate::sync_epoch_map::loaded_mark(conn).map_err(|error| match error {
        crate::sync_epoch_map::EpochMapError::Corrupt => GenesisStoreError::Corrupt,
        _ => GenesisStoreError::Unavailable,
    })
}

impl crate::DbWorker {
    /// Whether Sync is being enabled on this vault: a genesis is persisted and not yet published (its
    /// state is `Persisted` or `Installed`).
    ///
    /// # Errors
    /// [`crate::DbError`] if the vault cannot be read.
    pub fn genesis_in_flight(&self) -> Result<bool, crate::DbError> {
        let conn = self.read_connection()?;
        let state: Option<String> = conn
            .query_row(
                "SELECT state FROM sync_genesis WHERE singleton = 1",
                [],
                |r| r.get(0),
            )
            .optional()?;
        Ok(matches!(state.as_deref(), Some("Persisted" | "Installed")))
    }
}
