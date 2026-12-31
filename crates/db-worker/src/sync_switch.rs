//! The reversible Sync switch on this device (personal-cfo-915.28).
//!
//! **Stored** as the class-3 settings row `device.sync_off`: `1` is off; `0` or no row is on. A
//! vault with no `sync_base` row ([`crate::sync_state`]) is not set up, whatever the row says. Any
//! other value, or a row that cannot be read, is unavailable and is never coerced or repaired.
//!
//! **Off removes nothing.** A transition writes that one row in one transaction and makes no file
//! call: the base row and images, the outbox, the queued commands, the genesis, the positions and
//! the keys stay, so edits keep being recorded while off and are sent after on.
//!
//! Turning on runs no turn-on check, and nothing here stops a request already in flight.

use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension, Transaction};

use crate::sync_state::applied_base_seq;
use crate::{DbError, DbWorker};

/// The settings key; `set_device_setting` refuses its `device.sync_` prefix.
const SYNC_OFF_KEY: &str = "device.sync_off";

/// Whether this device's Sync cycle may run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Switch {
    /// Set up and not turned off.
    On,
    /// Set up and turned off.
    Off,
}

/// Why the switch was not read or changed.
#[derive(Debug, thiserror::Error)]
pub enum SwitchError {
    /// Sync was never set up on this device (no `sync_base` row).
    #[error("Sync is not set up on this device")]
    NotSetUp,
    /// The stored state cannot be read, or holds a value this build does not know.
    #[error("the Sync setting of this device cannot be read")]
    Unavailable,
    /// The database failed, or the worker is not healthy.
    #[error(transparent)]
    Db(#[from] DbError),
}

/// What this device still holds that the other devices have not taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UnsentWork {
    /// Outbox rows in the `Pending` state.
    pub pending: u64,
    /// Outbox rows in the `Approved` state.
    pub approved: u64,
    /// Outbox rows in the `Bound` state.
    pub bound: u64,
    /// Groups of queued commands (distinct correlation ids).
    pub queued_groups: u64,
}

/// What [`DbWorker::turn_sync_off`] or [`DbWorker::turn_sync_on`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwitchChange {
    /// Where the switch stands now.
    pub switch: Switch,
    /// Whether this call wrote it (`false`: it already stood there).
    pub changed: bool,
    /// The unsent and queued work, all of which is kept.
    pub unsent: UnsentWork,
}

fn read_switch(tx: &Transaction<'_>) -> Result<Switch, SwitchError> {
    if applied_base_seq(tx)
        .map_err(|_| SwitchError::Unavailable)?
        .is_none()
    {
        return Err(SwitchError::NotSetUp);
    }
    let stored: Option<String> = tx
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            params![SYNC_OFF_KEY],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| SwitchError::Unavailable)?;
    match stored.as_deref() {
        None | Some("0") => Ok(Switch::On),
        Some("1") => Ok(Switch::Off),
        Some(_) => Err(SwitchError::Unavailable),
    }
}

/// A count of rows. A count that cannot be read is an error, never zero.
fn count(conn: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<u64, DbError> {
    let found: i64 = conn.query_row(sql, params, |r| r.get(0))?;
    u64::try_from(found)
        .map_err(|_| DbError::from(rusqlite::Error::IntegralValueOutOfRange(0, found)))
}

fn unsent_work(conn: &Connection) -> Result<UnsentWork, DbError> {
    let in_state = |state: &str| {
        count(
            conn,
            "SELECT count(*) FROM sync_outbox WHERE state = ?1",
            params![state],
        )
    };
    Ok(UnsentWork {
        pending: in_state("Pending")?,
        approved: in_state("Approved")?,
        bound: in_state("Bound")?,
        queued_groups: count(
            conn,
            "SELECT count(DISTINCT correlation_id) FROM outbox_queue",
            [],
        )?,
    })
}

impl DbWorker {
    /// Where the switch stands. Writes nothing.
    ///
    /// # Errors
    /// [`SwitchError::NotSetUp`], [`SwitchError::Unavailable`], or [`SwitchError::Db`] if the
    /// worker is not healthy or the transaction fails.
    pub fn sync_switch(&self) -> Result<Switch, SwitchError> {
        self.write_sync_state(read_switch)
    }

    /// Turn Sync off on this device. A second call writes nothing.
    ///
    /// # Errors
    /// As [`Self::sync_switch`]; nothing is written on any of them.
    pub fn turn_sync_off(&self) -> Result<SwitchChange, SwitchError> {
        self.turn_sync(Switch::Off)
    }

    /// Turn Sync on again on this device. A second call writes nothing.
    ///
    /// # Errors
    /// As [`Self::sync_switch`]; nothing is written on any of them.
    pub fn turn_sync_on(&self) -> Result<SwitchChange, SwitchError> {
        self.turn_sync(Switch::On)
    }

    /// Whether a Sync request may be made: `true` only while the switch is readably on.
    #[must_use]
    pub fn sync_permit(&self) -> bool {
        matches!(self.sync_switch(), Ok(Switch::On))
    }

    fn turn_sync(&self, to: Switch) -> Result<SwitchChange, SwitchError> {
        self.write_sync_state(|tx| -> Result<SwitchChange, SwitchError> {
            let changed = read_switch(tx)? != to;
            let unsent = unsent_work(tx)?;
            if changed {
                let value = match to {
                    Switch::On => "0",
                    Switch::Off => "1",
                };
                tx.execute(
                    "INSERT INTO settings (key, value, value_schema_version, updated_at)
                     VALUES (?1, ?2, 1, ?3)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value,
                         updated_at = excluded.updated_at",
                    params![SYNC_OFF_KEY, value, Utc::now().to_rfc3339()],
                )
                .map_err(DbError::from)?;
            }
            Ok(SwitchChange {
                switch: to,
                changed,
                unsent,
            })
        })
    }
}
