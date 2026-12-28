//! Client push of the unpushed outbox (ADR 0074 decision 2; `sync-service-protocol.md` 4.6, 4.7
//! and 5; `vault-format.md` C.10). Counters are reserved at the seal (`vault-format.md` C.4 "The
//! counter is reserved at the seal", ADR 0074 Addendum N).
//!
//! [`push_pending`] settles the oldest run of outbox entries that share a state and no other, and
//! sends a run as one push sealed on one base. It has no desktop caller. A command that references
//! class-1b artifacts is sent only by a cycle given an artifact service
//! ([`crate::sync_loop::step_with`]): every object is published and receipted before the envelope
//! is sealed. Not covered yet, each refused or kept rather than guessed at: more unsealed commands
//! than one push may carry, a command recorded after older ones were sealed (it is not added to
//! their push; once they are confirmed it is behind the log head, and [`crate::sync_rebase`]
//! prepares the rebase that follows, which is not installed), a command recorded or sealed under
//! another engine or schema version (C.4 re-seals it after an update; this refuses it), paged
//! pulls, voids and epoch records.

use platform_traits::{CounterContext, RollbackWitness};
use rusqlite::params;
use sync_core::accepted::PushIdentity;
use sync_core::envelope::{BoundManifest, EnvelopePlaintext, IdempotencyKey};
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
use crate::rebase::{command_envelope_with, LocalCommand, OutboxEntryState};
use crate::sync_delta::{self, ArtifactAccess};
use crate::sync_live_closure::apply_delta;
use crate::sync_references::closure_references;
use crate::sync_register::SqliteRegisterStore;
use crate::{DbError, DbWorker, WriteCommand};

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
    /// The most envelopes one push may carry: the service's `push_batch_max_envelopes`, at least
    /// 1.
    fn push_batch_max(&self) -> usize;

    /// Send the envelopes of one push, all sealed on `base_seq`, in log order. The service
    /// accepts all of them or none and answers one [`Accepted`] each, in the same order.
    ///
    /// # Errors
    /// [`LogError`].
    fn push(
        &mut self,
        base_seq: u64,
        approved: &[UploadApproved],
    ) -> Result<Vec<Accepted>, LogError>;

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

impl PushDevice<'_> {
    /// Validate the independently supplied keys against this vault's chain before
    /// using them for any service call. Historical epochs remain valid for replay.
    pub(crate) fn matches_vault(&self, vault_id: [u8; 16]) -> bool {
        *self.chain.vault_id() == vault_id
            && *self.epoch_key.vault_id() == vault_id
            && self.chain.epoch_key_commitment(self.epoch_key.key_epoch())
                == Some(self.epoch_key.commitment())
            && self.chain.tag_key_commitment() == Some(self.tag_secret.commitment())
    }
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
    /// More commands than one push may carry, or a command with artifacts and no artifact
    /// service: this push cannot send them yet. Nothing was reserved or sent.
    #[error("this outbox cannot be pushed yet")]
    Unsupported,
    /// The artifact service did not answer. No envelope was sent; a retry puts the same bytes.
    #[error("the artifact service did not answer")]
    ArtifactUnavailable,
    /// An artifact of a command could not be published. No envelope was sent.
    #[error("an artifact could not be published")]
    Artifact,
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

/// Push the oldest unpushed commands of `worker`'s vault, in the order they were applied, and
/// remove them once the pulled log confirms them.
///
/// One counter per command is reserved in the vault's register (guarded by `witness`) and the
/// entries are committed as `Approved` with the exact bytes, in one transaction, before the first
/// send. A retry sends those bytes without a second reservation. The entries are committed as
/// `Bound` with the positions the service gives, and removed together only after the envelope
/// pulled at each position has the saved digest, tag and metadata commitment. A missing envelope
/// is [`PushError::LostWrite`] and a different one [`PushError::Fork`]; either keeps every entry
/// of the run.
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
    push_run(worker, log, None, device, witness, Admission::CURRENT)
}

/// [`push_pending`], with the artifact service when the cycle has one.
pub(crate) fn push_run<L: LogService, W: RollbackWitness>(
    worker: &DbWorker,
    log: &mut L,
    artifacts: Option<&ArtifactAccess<'_>>,
    device: &PushDevice<'_>,
    witness: &W,
    admission: Admission,
) -> Result<Vec<Confirmed>, PushError> {
    let local = worker.read_local_commands().map_err(|_| PushError::Vault)?;
    admission.check(&local)?;
    transport(worker, log, artifacts, device, witness, &local)
}

// Only this module can construct an admission. Rebase probes are sends too.
#[derive(Clone, Copy)]
pub(crate) struct Admission(fn(&[LocalCommand]) -> Result<(), PushError>);

impl Admission {
    pub(crate) const CURRENT: Self = Self(admit);

    #[cfg(test)]
    pub(crate) const HISTORICAL: Self = Self(|_| Ok(()));

    pub(crate) fn check(self, local: &[LocalCommand]) -> Result<(), PushError> {
        // Not admission policy: every sender needs it, before any service call.
        saved_for_their_commands(local)?;
        (self.0)(local)
    }
}

/// A saved envelope belongs to the command its outbox row names. Otherwise the row is damaged,
/// and what [`admit`] reads from the command says nothing about the bytes that would be sent.
fn saved_for_their_commands(local: &[LocalCommand]) -> Result<(), PushError> {
    for command in local {
        let (OutboxEntryState::Approved { sealed } | OutboxEntryState::Bound { sealed, .. }) =
            &command.entry
        else {
            continue;
        };
        let header = parse_container(sealed)
            .map_err(|_| PushError::Vault)?
            .header;
        if header.object_id != *command.meta.command_id.as_bytes() {
            return Err(PushError::Vault);
        }
    }
    Ok(())
}

fn admit(local: &[LocalCommand]) -> Result<(), PushError> {
    // D.5: no publication proof yet. Even replayed or pre-recording work
    // can lack an ownership row. Hold the whole run, including saved retries
    // and confirmations, before even asking the log for its batch limit.
    if local.iter().any(|c| {
        matches!(
            c.cmd,
            WriteCommand::CreateSourceBatch { .. }
                | WriteCommand::AttachSourceRecord { .. }
                | WriteCommand::UpdateBatchState { .. }
                | WriteCommand::CommitStaged { .. }
                | WriteCommand::SkipStaged { .. }
                | WriteCommand::CommitImportedTransaction { .. }
                | WriteCommand::RaiseRestoreQuestion { .. }
                | WriteCommand::DismissRestore { .. }
                | WriteCommand::ConfirmRestore { .. }
                | WriteCommand::ClaimImportAnyway { .. }
                | WriteCommand::RepointImportIdentities { .. }
                | WriteCommand::RecordConnectorBalance { .. }
                | WriteCommand::MintMerchantAnchors { .. }
                | WriteCommand::ApplyMerchantMemory { .. }
        )
    }) {
        return Err(PushError::Unsupported);
    }
    Ok(())
}

fn transport<L: LogService, W: RollbackWitness>(
    worker: &DbWorker,
    log: &mut L,
    artifacts: Option<&ArtifactAccess<'_>>,
    device: &PushDevice<'_>,
    witness: &W,
    local: &[LocalCommand],
) -> Result<Vec<Confirmed>, PushError> {
    let Some(oldest) = local.first() else {
        return Ok(Vec::new());
    };
    // Publication, recovery and confirmation can all touch artifacts before
    // (or without) seal_pending. Match the follow/rebase boundary here too.
    if !device.matches_vault(worker.vault_id()?.into_bytes()) {
        return Err(PushError::Unsealable);
    }
    let base_seq = ready_base(worker)?;

    match &oldest.entry {
        OutboxEntryState::Bound { .. } => {
            let bound: Vec<BoundEntry<'_>> = local
                .iter()
                .map_while(|command| match &command.entry {
                    OutboxEntryState::Bound { sealed, seq, .. } => Some(BoundEntry {
                        command_id: command.meta.command_id,
                        sealed,
                        seq: *seq,
                    }),
                    _ => None,
                })
                .collect();
            confirm(worker, log, device, &bound, base_seq)
        }
        OutboxEntryState::Approved { .. } => {
            let saved: Vec<(Uuid, &[u8])> = local
                .iter()
                .map_while(|command| match &command.entry {
                    OutboxEntryState::Approved { sealed } => {
                        Some((command.meta.command_id, sealed.as_slice()))
                    }
                    _ => None,
                })
                .collect();
            if saved.len() > log.push_batch_max() {
                return Err(PushError::Unsupported);
            }
            let mut command_ids = Vec::with_capacity(saved.len());
            let mut approved = Vec::with_capacity(saved.len());
            for (command_id, sealed) in saved {
                let header = parse_container(sealed)
                    .map_err(|_| PushError::Vault)?
                    .header;
                same_version(
                    worker,
                    &header.engine_version,
                    i64::from(header.schema_version),
                )?;
                approved.push(approve_for_upload(
                    sealed,
                    device.epoch_key,
                    device.chain,
                    |key| tag_of(device, key),
                )?);
                command_ids.push(command_id);
            }
            if let Some(access) = artifacts {
                let named: Vec<[u8; 32]> = approved
                    .iter()
                    .flat_map(|one| one.artifact_manifest().iter().copied())
                    .collect();
                sync_delta::restore_missing(worker, access, device.epoch_key, &named)?;
            } else if approved
                .iter()
                .any(|one| !one.artifact_manifest().is_empty())
            {
                // A lost reply does not guarantee the service still holds the objects.
                // Leave the whole sealed run approved until we can check and restore it.
                return Err(PushError::Unsupported);
            }
            send(worker, log, device, &command_ids, &approved, base_seq)
        }
        OutboxEntryState::Pending => {
            let pending: Vec<&LocalCommand> = local
                .iter()
                .take_while(|command| matches!(command.entry, OutboxEntryState::Pending))
                .collect();
            if pending.len() > log.push_batch_max()
                || artifacts.is_none()
                    && pending
                        .iter()
                        .any(|command| !closure_references(&command.cmd).is_empty())
            {
                return Err(PushError::Unsupported);
            }
            same_recorded_versions(worker, &pending)?;
            // Only new seals require a current signer. An exact retry can be
            // acknowledged even after a cutover (C.4 replay lookup).
            let epoch = device.epoch_key.key_epoch();
            let signer = device
                .chain
                .authorized_member_in_epoch(&device.device_id, epoch);
            if epoch != device.chain.key_epoch()
                || signer.map(|member| member.fingerprint) != Some(device.keys.public().fingerprint)
            {
                return Err(PushError::Unsealable);
            }
            // Preflight the whole run: a later unfinished import must not even
            // let an earlier attachment create a mapping or reach the service.
            if artifacts.is_some() {
                sync_delta::check_batches(worker, pending.iter().map(|c| &c.cmd))?;
            }
            // Every artifact of the run is published before the first counter is reserved.
            let deltas = pending
                .iter()
                .map(|command| match artifacts {
                    Some(access) => {
                        sync_delta::command_delta(worker, access, device.epoch_key, &command.cmd)
                    }
                    None => Ok(BoundManifest::empty()),
                })
                .collect::<Result<Vec<_>, _>>()?;
            let approved = seal_pending(worker, device, witness, &pending, deltas, base_seq)?;
            let command_ids: Vec<Uuid> = pending
                .iter()
                .map(|command| command.meta.command_id)
                .collect();
            store_approved(worker, &command_ids, &approved)?;
            send(worker, log, device, &command_ids, &approved, base_seq)
        }
    }
}

/// Send `approved`, the saved envelopes of `command_ids` in order, as one push, bind each to the
/// position the service gives and confirm them.
fn send<L: LogService>(
    worker: &DbWorker,
    log: &mut L,
    device: &PushDevice<'_>,
    command_ids: &[Uuid],
    approved: &[UploadApproved],
    base_seq: u64,
) -> Result<Vec<Confirmed>, PushError> {
    let mut sealed_on = None;
    for (command_id, envelope) in command_ids.iter().zip(approved) {
        let header = parse_container(envelope.bytes())
            .map_err(|_| PushError::Vault)?
            .header;
        // One push names one base.
        if header.object_id != *command_id.as_bytes()
            || sealed_on.is_some_and(|base| base != header.base_seq)
        {
            return Err(PushError::Vault);
        }
        sealed_on = Some(header.base_seq);
    }
    let (Some(sealed_on), Some(&first)) = (sealed_on, command_ids.first()) else {
        return Err(PushError::Vault);
    };
    let accepted = log.push(sealed_on, approved)?;
    if accepted.len() != command_ids.len() {
        return Err(PushError::Fork {
            command_id: first,
            seq: sealed_on.saturating_add(1),
        });
    }
    // The log appends a push only at its head and as one unit, so the accepted envelopes sit right
    // after their base, in order.
    for (offset, (&command_id, one)) in (1u64..).zip(command_ids.iter().zip(&accepted)) {
        if sealed_on.checked_add(offset) != Some(one.seq) {
            return Err(PushError::Fork {
                command_id,
                seq: one.seq,
            });
        }
    }
    bind(worker, command_ids, &accepted)?;
    let bound: Vec<BoundEntry<'_>> = command_ids
        .iter()
        .zip(approved.iter().zip(&accepted))
        .map(|(&command_id, (envelope, one))| BoundEntry {
            command_id,
            sealed: envelope.bytes(),
            seq: one.seq,
        })
        .collect();
    confirm(worker, log, device, &bound, base_seq)
}

/// Refuse a command that another engine or schema version recorded or sealed (C.13): every
/// replica of that version would stop at its position.
pub(crate) fn same_version(worker: &DbWorker, engine: &str, schema: i64) -> Result<(), PushError> {
    if engine == crate::ENGINE_VERSION && schema == worker.schema_version() {
        Ok(())
    } else {
        Err(PushError::VersionMismatch)
    }
}

pub(crate) fn ready_base(worker: &DbWorker) -> Result<u64, PushError> {
    let row = worker.write_sync_state(|tx| read_base_row(tx).map_err(PushError::from))?;
    match row {
        Some((seq, _, SyncBaseState::Ready)) => {
            u64::try_from(seq).map_err(|_| PushError::NoUsableBase)
        }
        _ => Err(PushError::NoUsableBase),
    }
}

pub(crate) fn tag_of(device: &PushDevice<'_>, key: &IdempotencyKey) -> IdempotencyKeyTag {
    IdempotencyKeyTag::from_derived(idempotency_key_tag(
        &idempotency_tag_key(device.tag_secret, device.epoch_key.vault_id()),
        key.as_bytes(),
    ))
}

/// [`same_version`] for what the operation log recorded of each command.
pub(crate) fn same_recorded_versions(
    worker: &DbWorker,
    pending: &[&LocalCommand],
) -> Result<(), PushError> {
    let conn = worker.read_connection()?;
    for command in pending {
        let (engine, schema): (String, i64) = conn
            .query_row(
                "SELECT engine_version, vault_schema_version
                   FROM operation_log WHERE command_id = ?1",
                params![command.meta.command_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(sql)?;
        same_version(worker, &engine, schema)?;
    }
    Ok(())
}

/// Reserve a counter for each command, seal it under that counter on `base_seq` and check the
/// result as a receiver would.
fn seal_pending<W: RollbackWitness>(
    worker: &DbWorker,
    device: &PushDevice<'_>,
    witness: &W,
    pending: &[&LocalCommand],
    deltas: Vec<BoundManifest>,
    base_seq: u64,
) -> Result<Vec<UploadApproved>, PushError> {
    let vault_id = *worker.vault_id()?.as_bytes();
    if vault_id != *device.epoch_key.vault_id() {
        return Err(PushError::Unsealable);
    }
    let schema_version =
        u32::try_from(worker.schema_version()).map_err(|_| PushError::Unsealable)?;
    // Every command's vault, schema, envelope, tag and commitment refusal is settled before the
    // first reservation. The sealer's own header and membership checks come after it.
    let mut prepared = Vec::with_capacity(pending.len());
    for (command, delta) in pending.iter().zip(deltas) {
        let manifest = (!delta.is_empty()).then(|| delta.commitment());
        let binding = (!delta.is_empty()).then(|| delta.binding());
        let plaintext = command_envelope_with(
            &command.meta,
            command.write_set_hash,
            command.payload.clone(),
            Uuid::from_bytes(device.device_id),
            delta,
        )
        .ok_or(PushError::Unsealable)?;
        let meta = EnvelopePlaintext::decode(&plaintext)
            .map_err(|_| PushError::Unsealable)?
            .meta;
        let tag = tag_of(device, &meta.idempotency_key);
        let commitment = meta.commitment().map_err(|_| PushError::Unsealable)?;
        prepared.push((
            plaintext,
            meta.command_id,
            tag,
            commitment,
            command.payload_version,
            manifest,
            binding,
        ));
    }

    let fingerprint = device.keys.public().fingerprint;
    let key_epoch = device.epoch_key.key_epoch();
    let store = SqliteRegisterStore::new(worker);
    let register = CounterRegister::new(&store, witness);
    let context = CounterContext {
        vault_id,
        key_epoch,
        fingerprint: *fingerprint.as_bytes(),
        object_type: OBJECT_ENVELOPE,
    };
    let sealer = SealerIdentity {
        vault_id,
        device_id: device.device_id,
        fingerprint,
    };
    let mut approved = Vec::with_capacity(prepared.len());
    for (plaintext, command_id, tag, commitment, payload_schema_version, manifest, binding) in
        prepared
    {
        let reservation = register.reserve(&context)?;
        let header = ClearHeader {
            vault_id,
            key_epoch,
            object: ObjectKind::Envelope {
                idempotency_key_tag: tag,
                immutable_metadata_commitment: commitment,
                artifact_manifest_commitment: manifest,
                artifact_binding_commitment: binding,
            },
            object_id: command_id,
            device_id: device.device_id,
            device_key_fingerprint: fingerprint,
            nonce_domain: NonceDomain::derive(&vault_id, key_epoch, &fingerprint, OBJECT_ENVELOPE),
            // Taken from the reservation by the sealer.
            invocation_counter: 0,
            base_seq,
            payload_schema_version,
            engine_version: crate::ENGINE_VERSION.to_owned(),
            schema_version,
        };
        approved.push(seal_for_upload(
            device.epoch_key,
            device.chain,
            &sealer,
            &header,
            reservation,
            &plaintext,
            |key| tag_of(device, key),
        )?);
    }
    Ok(approved)
}

fn store_approved(
    worker: &DbWorker,
    command_ids: &[Uuid],
    approved: &[UploadApproved],
) -> Result<(), PushError> {
    worker.write_sync_state(|tx| {
        for (command_id, envelope) in command_ids.iter().zip(approved) {
            let changed = tx
                .execute(
                    "UPDATE sync_outbox SET state = 'Approved', sealed_container = ?2
                      WHERE command_id = ?1 AND state = 'Pending'",
                    params![command_id, envelope.bytes()],
                )
                .map_err(sql)?;
            if changed != 1 {
                return Err(PushError::Vault);
            }
        }
        Ok(())
    })
}

fn bind(worker: &DbWorker, command_ids: &[Uuid], accepted: &[Accepted]) -> Result<(), PushError> {
    worker.write_sync_state(|tx| {
        for (command_id, one) in command_ids.iter().zip(accepted) {
            let seq = i64::try_from(one.seq).map_err(|_| PushError::Vault)?;
            let changed = tx
                .execute(
                    "UPDATE sync_outbox SET state = 'Bound', bound_seq = ?2, result_ref = ?3
                      WHERE command_id = ?1 AND state = 'Approved'",
                    params![command_id, seq, one.result_ref],
                )
                .map_err(sql)?;
            if changed != 1 {
                return Err(PushError::Vault);
            }
        }
        Ok(())
    })
}

/// The identity of a sealed container: digest, tag, metadata commitment and the rest of C.10.
fn identity_of(container: &[u8]) -> Option<PushIdentity> {
    PushIdentity::from_container(&parse_container(container).ok()?).ok()
}

/// A `Bound` entry: its saved envelope and the position the service gave for it.
struct BoundEntry<'a> {
    command_id: Uuid,
    sealed: &'a [u8],
    seq: u64,
}

/// Remove the `Bound` entries once the pulled log holds each one's saved envelope at its position.
/// All of them are checked before any is removed.
fn confirm<L: LogService>(
    worker: &DbWorker,
    log: &mut L,
    device: &PushDevice<'_>,
    bound: &[BoundEntry<'_>],
    base_seq: u64,
) -> Result<Vec<Confirmed>, PushError> {
    // The earliest and the latest position among them.
    let (Some(low), Some(high)) = (
        bound.iter().min_by_key(|entry| entry.seq),
        bound.iter().max_by_key(|entry| entry.seq),
    ) else {
        return Err(PushError::Vault);
    };
    let after_seq = low.seq.checked_sub(1).ok_or(PushError::Fork {
        command_id: low.command_id,
        seq: low.seq,
    })?;
    let page = log.pull(after_seq)?;
    for &BoundEntry {
        command_id,
        sealed,
        seq,
    } in bound
    {
        let pulled = page
            .iter()
            .find(|entry| entry.seq == seq)
            .ok_or(PushError::LostWrite { command_id, seq })?;
        let saved = identity_of(sealed).ok_or(PushError::Vault)?;
        if identity_of(&pulled.envelope) != Some(saved) {
            return Err(PushError::Fork { command_id, seq });
        }
    }

    let head = i64::try_from(high.seq).map_err(|_| PushError::Vault)?;
    let emptied = worker.write_sync_state(|tx| {
        for entry in bound {
            let seq = i64::try_from(entry.seq).map_err(|_| PushError::Vault)?;
            let removed = tx
                .execute(
                    "DELETE FROM sync_outbox
                      WHERE command_id = ?1 AND state = 'Bound' AND bound_seq = ?2",
                    params![entry.command_id, seq],
                )
                .map_err(sql)?;
            if removed != 1 {
                return Err(PushError::Vault);
            }
        }
        let emptied: bool = tx
            .query_row("SELECT NOT EXISTS(SELECT 1 FROM sync_outbox)", [], |r| {
                r.get(0)
            })
            .map_err(sql)?;
        // The transaction that empties the outbox brings the live closure to the accepted head.
        if emptied {
            let epoch = device.epoch_key.key_epoch();
            let published = sync_delta::published_since(tx, epoch)?;
            apply_delta(tx, epoch, &published).map_err(|_| PushError::Vault)?;
        }
        Ok(emptied)
    })?;
    // A rebase can leave the base at or past a `Bound` position; the base never moves back.
    if emptied && base_seq < high.seq {
        match worker.advance_base_image(head) {
            // A command applied since the removal: the vault is no longer the accepted state.
            Ok(_) | Err(BaseImageError::OutboxNotEmpty { .. }) => {}
            Err(_) => {
                return Err(PushError::BaseNotAdvanced {
                    command_id: high.command_id,
                    seq: high.seq,
                })
            }
        }
    }
    Ok(bound
        .iter()
        .map(|entry| Confirmed {
            command_id: entry.command_id,
            seq: entry.seq,
        })
        .collect())
}

#[cfg(test)]
mod private_order;
