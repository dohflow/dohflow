//! Client push of the unpushed outbox (ADR 0074 decision 2; `sync-service-protocol.md` 4.6, 4.7
//! and 5; `vault-format.md` C.10).
//!
//! **Deviation from `vault-format.md` C.4 producer rule 1:** that rule commits the counter advance
//! in the op-log row's transaction. Here it is committed at push time, still before anything is
//! encrypted. The specification has not been amended for this.
//!
//! [`push_pending`] settles the oldest outbox entry and no other. It has no desktop caller. Not
//! covered yet, each refused or kept rather than guessed at: a push batch (a second unsealed
//! command waits), a command that references class-1b artifacts, a command recorded or sealed
//! under another engine or schema version (C.4 re-seals it after an update; this refuses it), a
//! `HeadMismatch` rebase, paged pulls, voids and epoch records, and the probe for an `Approved`
//! entry the log refuses.

use platform_traits::{CounterContext, RollbackWitness};
use rusqlite::params;
use sync_core::accepted::PushIdentity;
use sync_core::envelope::{EnvelopePlaintext, IdempotencyKey};
use sync_core::header::{
    parse_container, ClearHeader, IdempotencyKeyTag, NonceDomain, ObjectKind, OBJECT_ENVELOPE,
};
use sync_core::membership::VerifiedState;
use sync_core::producer::{ProducerError, UploadApproved};
use thiserror::Error;
use uuid::Uuid;
use vault_crypto::sync::{idempotency_key_tag, idempotency_tag_key, TagSecret};
use vault_crypto::sync_counter::{CounterRegister, NonceError};
use vault_crypto::sync_envelope::{
    approve_for_upload, seal_for_upload, EpochKey, SealForUploadError, SealerIdentity,
};
use vault_crypto::sync_keys::DeviceKeys;

use crate::base_image::{read_base_row, BaseImageError, SyncBaseState};
use crate::rebase::{command_envelope, LocalCommand, OutboxEntryState};
use crate::sync_live_closure::apply_delta;
use crate::sync_references::closure_references;
use crate::sync_register::SqliteRegisterStore;
use crate::{DbError, DbWorker};

/// The service's answer for one accepted envelope (protocol 4.6). It is a claim, not a
/// confirmation: only the pulled log settles an outbox entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accepted {
    /// The log position the service says it holds the envelope at.
    pub seq: u64,
    /// The service's result reference, which the protocol allows to be absent.
    pub result_ref: Option<Vec<u8>>,
}

/// One envelope as pulled from the log, not yet opened or checked (protocol 4.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PulledEntry {
    /// The log position it was pulled at.
    pub seq: u64,
    /// The sealed container.
    pub envelope: Vec<u8>,
}

/// Why a call to the log gave no usable answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum LogError {
    /// No answer arrived. The service may or may not have accepted the request.
    #[error("no answer from the Sync service")]
    ResponseLost,
    /// The push was stale: the client pulls and rebases before sending again.
    #[error("the log head is {head_seq}")]
    HeadMismatch {
        /// The head the service holds.
        head_seq: u64,
    },
    /// An identity is already bound to a different envelope (C.10).
    #[error("the service holds a different envelope under this identity")]
    ProtocolFork,
}

/// The two log calls a push needs. A push takes only an [`UploadApproved`], so what is sent is
/// what was verified.
pub trait LogService {
    /// Send one envelope sealed on `base_seq`.
    ///
    /// # Errors
    /// [`LogError`].
    fn push(&mut self, base_seq: u64, approved: &UploadApproved) -> Result<Accepted, LogError>;

    /// The envelopes after `after_seq`, in log order.
    ///
    /// # Errors
    /// [`LogError`].
    fn pull(&mut self, after_seq: u64) -> Result<Vec<PulledEntry>, LogError>;
}

/// This device's sealing identity and the key material it verified for itself. It carries no
/// counter: one is only ever obtained by reserving it in the vault's register.
pub struct PushDevice<'a> {
    /// The enrolled Sync device id, which the envelope header and metadata both name.
    pub device_id: [u8; 16],
    /// The device's signing and sealing keys.
    pub keys: &'a DeviceKeys,
    /// The key of the epoch in force.
    pub epoch_key: &'a EpochKey,
    /// The vault's tag secret.
    pub tag_secret: &'a TagSecret,
    /// The verified membership chain.
    pub chain: &'a VerifiedState,
}

impl core::fmt::Debug for PushDevice<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PushDevice").finish_non_exhaustive()
    }
}

/// An outbox entry that was found in the pulled log and then removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Confirmed {
    /// The command.
    pub command_id: Uuid,
    /// The position it was pulled at.
    pub seq: u64,
}

/// Why a push stopped. The outbox entry is kept by every variant except
/// [`PushError::BaseNotAdvanced`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum PushError {
    /// The vault could not be read or written, or an outbox row is not what this push left.
    #[error("the vault could not be read or written")]
    Vault,
    /// Sync has no usable base image to push from.
    #[error("there is no usable base image to push from")]
    NoUsableBase,
    /// A second unsealed command, or a command with artifacts: this push cannot send it yet.
    /// Nothing was reserved or sent.
    #[error("this outbox cannot be pushed yet")]
    Unsupported,
    /// The command was recorded or sealed under another engine or schema version than this
    /// build's. Nothing was reserved or sent.
    #[error("the command is from another version of the app")]
    VersionMismatch,
    /// The command cannot be written as an envelope. Nothing was reserved or sent.
    #[error("the command cannot be sealed")]
    Unsealable,
    /// No counter was handed out. Nothing was encrypted or sent.
    #[error(transparent)]
    Counter(#[from] NonceError),
    /// The envelope was not sealed or did not pass the producer's check. Nothing was sent.
    #[error(transparent)]
    Seal(#[from] SealForUploadError),
    /// The saved bytes did not pass the producer's check. Nothing was sent.
    #[error(transparent)]
    Saved(#[from] ProducerError),
    /// The log call failed.
    #[error(transparent)]
    Log(#[from] LogError),
    /// The pulled log has no envelope at the position the service gave for this command.
    #[error("the log has no envelope at position {seq}, where the service said it accepted one")]
    LostWrite {
        /// The command.
        command_id: Uuid,
        /// The position the service gave.
        seq: u64,
    },
    /// The log holds a different envelope at that position, or the service gave a position that
    /// does not follow the envelope's base.
    #[error("the log disagrees about position {seq}")]
    Fork {
        /// The command.
        command_id: Uuid,
        /// The position the service gave.
        seq: u64,
    },
    /// The command was confirmed and removed, but the base image was not advanced to it.
    #[error("the command was accepted at position {seq}, but the base image was not advanced")]
    BaseNotAdvanced {
        /// The command.
        command_id: Uuid,
        /// The position it was pulled at.
        seq: u64,
    },
}

impl From<DbError> for PushError {
    fn from(_: DbError) -> Self {
        Self::Vault
    }
}

fn sql(error: rusqlite::Error) -> PushError {
    PushError::from(DbError::from(error))
}

/// Push the oldest unpushed command of `worker`'s vault and remove it once the pulled log
/// confirms it.
///
/// The counter is reserved in the vault's register (guarded by `witness`) and the entry is
/// committed as `Approved` with the exact bytes before the first send. A retry sends those bytes
/// without a second reservation. The entry is committed as `Bound` with the position the service
/// gives, and removed only after the envelope pulled at that position has the saved digest, tag
/// and metadata commitment. A missing envelope there is [`PushError::LostWrite`] and a different
/// one [`PushError::Fork`].
///
/// An empty outbox answers an empty list and calls no service.
///
/// # Errors
/// A [`PushError`].
pub fn push_pending<L: LogService, W: RollbackWitness>(
    worker: &DbWorker,
    log: &mut L,
    device: &PushDevice<'_>,
    witness: &W,
) -> Result<Vec<Confirmed>, PushError> {
    let local = worker.read_local_commands().map_err(|_| PushError::Vault)?;
    let Some(command) = local.first() else {
        return Ok(Vec::new());
    };
    let command_id = command.meta.command_id;
    let base_seq = ready_base(worker)?;

    let approved = match &command.entry {
        OutboxEntryState::Bound { sealed, seq, .. } => {
            return confirm(worker, log, device, command_id, sealed, *seq, base_seq);
        }
        OutboxEntryState::Approved { sealed } => {
            let header = parse_container(sealed)
                .map_err(|_| PushError::Vault)?
                .header;
            same_version(
                worker,
                &header.engine_version,
                i64::from(header.schema_version),
            )?;
            approve_for_upload(sealed, device.epoch_key, device.chain, |key| {
                tag_of(device, key)
            })?
        }
        OutboxEntryState::Pending => {
            // A second command would be sealed on a head this vault has no base for.
            if local.len() > 1 || !closure_references(&command.cmd).is_empty() {
                return Err(PushError::Unsupported);
            }
            let (engine, schema): (String, i64) = worker
                .read_connection()?
                .query_row(
                    "SELECT engine_version, vault_schema_version
                       FROM operation_log WHERE command_id = ?1",
                    params![command_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(sql)?;
            same_version(worker, &engine, schema)?;
            let approved = seal_pending(worker, device, witness, command, base_seq)?;
            store_approved(worker, command_id, approved.bytes())?;
            approved
        }
    };

    let container = parse_container(approved.bytes()).map_err(|_| PushError::Vault)?;
    if container.header.object_id != *command_id.as_bytes() {
        return Err(PushError::Vault);
    }
    let sealed_on = container.header.base_seq;
    let accepted = log.push(sealed_on, &approved)?;
    // The log appends only at its head, so an accepted envelope sits right after its base.
    if sealed_on.checked_add(1) != Some(accepted.seq) {
        return Err(PushError::Fork {
            command_id,
            seq: accepted.seq,
        });
    }
    bind(worker, command_id, &accepted)?;
    confirm(
        worker,
        log,
        device,
        command_id,
        approved.bytes(),
        accepted.seq,
        base_seq,
    )
}

/// Refuse a command that another engine or schema version recorded or sealed (C.13): every
/// replica of that version would stop at its position.
fn same_version(worker: &DbWorker, engine: &str, schema: i64) -> Result<(), PushError> {
    if engine == crate::ENGINE_VERSION && schema == worker.schema_version() {
        Ok(())
    } else {
        Err(PushError::VersionMismatch)
    }
}

fn ready_base(worker: &DbWorker) -> Result<u64, PushError> {
    let row = worker.write_sync_state(|tx| read_base_row(tx).map_err(PushError::from))?;
    match row {
        Some((seq, _, SyncBaseState::Ready)) => {
            u64::try_from(seq).map_err(|_| PushError::NoUsableBase)
        }
        _ => Err(PushError::NoUsableBase),
    }
}

fn tag_of(device: &PushDevice<'_>, key: &IdempotencyKey) -> IdempotencyKeyTag {
    IdempotencyKeyTag::from_derived(idempotency_key_tag(
        &idempotency_tag_key(device.tag_secret, device.epoch_key.vault_id()),
        key.as_bytes(),
    ))
}

/// Reserve a counter, seal the command under it and check the result as a receiver would.
fn seal_pending<W: RollbackWitness>(
    worker: &DbWorker,
    device: &PushDevice<'_>,
    witness: &W,
    command: &LocalCommand,
    base_seq: u64,
) -> Result<UploadApproved, PushError> {
    let vault_id = *worker.vault_id()?.as_bytes();
    if vault_id != *device.epoch_key.vault_id() {
        return Err(PushError::Unsealable);
    }
    let schema_version =
        u32::try_from(worker.schema_version()).map_err(|_| PushError::Unsealable)?;
    let plaintext = command_envelope(
        &command.meta,
        command.write_set_hash,
        command.payload.clone(),
        Uuid::from_bytes(device.device_id),
    )
    .ok_or(PushError::Unsealable)?;
    let meta = EnvelopePlaintext::decode(&plaintext)
        .map_err(|_| PushError::Unsealable)?
        .meta;

    let fingerprint = device.keys.public().fingerprint;
    let key_epoch = device.epoch_key.key_epoch();
    let store = SqliteRegisterStore::new(worker);
    let reservation = CounterRegister::new(&store, witness).reserve(&CounterContext {
        vault_id,
        key_epoch,
        fingerprint: *fingerprint.as_bytes(),
        object_type: OBJECT_ENVELOPE,
    })?;
    let header = ClearHeader {
        vault_id,
        key_epoch,
        object: ObjectKind::Envelope {
            idempotency_key_tag: tag_of(device, &meta.idempotency_key),
            immutable_metadata_commitment: meta.commitment().map_err(|_| PushError::Unsealable)?,
            artifact_manifest_commitment: None,
            artifact_binding_commitment: None,
        },
        object_id: meta.command_id,
        device_id: device.device_id,
        device_key_fingerprint: fingerprint,
        nonce_domain: NonceDomain::derive(&vault_id, key_epoch, &fingerprint, OBJECT_ENVELOPE),
        // Taken from the reservation by the sealer.
        invocation_counter: 0,
        base_seq,
        payload_schema_version: command.payload_version,
        engine_version: crate::ENGINE_VERSION.to_owned(),
        schema_version,
    };
    let sealer = SealerIdentity {
        vault_id,
        device_id: device.device_id,
        fingerprint,
    };
    Ok(seal_for_upload(
        device.epoch_key,
        device.chain,
        &sealer,
        &header,
        reservation,
        &plaintext,
        |key| tag_of(device, key),
    )?)
}

fn store_approved(worker: &DbWorker, command_id: Uuid, bytes: &[u8]) -> Result<(), PushError> {
    worker.write_sync_state(|tx| {
        let changed = tx
            .execute(
                "UPDATE sync_outbox SET state = 'Approved', sealed_container = ?2
                  WHERE command_id = ?1 AND state = 'Pending'",
                params![command_id, bytes],
            )
            .map_err(sql)?;
        if changed == 1 {
            Ok(())
        } else {
            Err(PushError::Vault)
        }
    })
}

fn bind(worker: &DbWorker, command_id: Uuid, accepted: &Accepted) -> Result<(), PushError> {
    let seq = i64::try_from(accepted.seq).map_err(|_| PushError::Vault)?;
    worker.write_sync_state(|tx| {
        let changed = tx
            .execute(
                "UPDATE sync_outbox SET state = 'Bound', bound_seq = ?2, result_ref = ?3
                  WHERE command_id = ?1 AND state = 'Approved'",
                params![command_id, seq, accepted.result_ref],
            )
            .map_err(sql)?;
        if changed == 1 {
            Ok(())
        } else {
            Err(PushError::Vault)
        }
    })
}

/// The identity of a sealed container: digest, tag, metadata commitment and the rest of C.10.
fn identity_of(container: &[u8]) -> Option<PushIdentity> {
    PushIdentity::from_container(&parse_container(container).ok()?).ok()
}

/// Remove a `Bound` entry once position `seq` of the pulled log holds its saved envelope.
fn confirm<L: LogService>(
    worker: &DbWorker,
    log: &mut L,
    device: &PushDevice<'_>,
    command_id: Uuid,
    sealed: &[u8],
    seq: u64,
    base_seq: u64,
) -> Result<Vec<Confirmed>, PushError> {
    let after_seq = seq
        .checked_sub(1)
        .ok_or(PushError::Fork { command_id, seq })?;
    let page = log.pull(after_seq)?;
    let entry = page
        .iter()
        .find(|entry| entry.seq == seq)
        .ok_or(PushError::LostWrite { command_id, seq })?;
    let saved = identity_of(sealed).ok_or(PushError::Vault)?;
    if identity_of(&entry.envelope) != Some(saved) {
        return Err(PushError::Fork { command_id, seq });
    }

    let stored_seq = i64::try_from(seq).map_err(|_| PushError::Vault)?;
    let emptied = worker.write_sync_state(|tx| {
        let removed = tx
            .execute(
                "DELETE FROM sync_outbox
                  WHERE command_id = ?1 AND state = 'Bound' AND bound_seq = ?2",
                params![command_id, stored_seq],
            )
            .map_err(sql)?;
        if removed != 1 {
            return Err(PushError::Vault);
        }
        let emptied: bool = tx
            .query_row("SELECT NOT EXISTS(SELECT 1 FROM sync_outbox)", [], |r| {
                r.get(0)
            })
            .map_err(sql)?;
        // The transaction that empties the outbox brings the live closure to the accepted head.
        if emptied {
            apply_delta(tx, device.epoch_key.key_epoch(), &[]).map_err(|_| PushError::Vault)?;
        }
        Ok(emptied)
    })?;
    // A rebase can leave the base at or past a `Bound` position; the base never moves back.
    if emptied && base_seq < seq {
        match worker.advance_base_image(stored_seq) {
            // A command applied since the removal: the vault is no longer the accepted state.
            Ok(_) | Err(BaseImageError::OutboxNotEmpty { .. }) => {}
            Err(_) => return Err(PushError::BaseNotAdvanced { command_id, seq }),
        }
    }
    Ok(vec![Confirmed { command_id, seq }])
}
