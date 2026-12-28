//! The client's path after `HeadMismatch` (`sync-service-protocol.md` 4.6; ADR 0074 decision 2):
//! pull the log past the base image, check each envelope as a receiver, and rebase the unpushed
//! commands on it.
//!
//! [`prepare_rebase`] stops at the finished files. It writes nothing to the live vault and has no
//! desktop caller. Installing them as the live vault (the journaled swap) is not built here, so the
//! live outbox and base are as they were, and no rebased command can be pushed or settled yet.
//!
//! The rebuilt vault keeps the outbox rows this rebase settled until a push confirms them. The new
//! base image holds no outbox row, so restoring it does not bring a confirmed one back.
//!
//! A cycle given an artifact service ([`crate::sync_loop::step_with`]) also takes commands and
//! envelopes that reference class-1b artifacts: what a pulled envelope names is fetched, verified
//! and materialized in the live vault, which writes no class-1 row, and carried to the scratch
//! vault before that envelope applies. A rebase that then stops leaves what was materialized, and
//! the next one finds it.
//!
//! Not covered, each refused: a `Bound` entry ([`crate::sync_push::push_pending`] settles those),
//! a command or envelope that references class-1b artifacts when there is no artifact service
//! (the public functions here have none), a command of another engine or schema
//! version, a log that holds a command still waiting for a choice (by id or idempotency key), and
//! an envelope of another key epoch. Not covered and not detected: paged pulls and
//! voids, which [`LogService`] does not carry, and persisting a fork halt.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use rusqlite::{params, OptionalExtension};
use sync_core::artifact_closure::{LogicalRef, PayloadRef};
use sync_core::envelope::{check_envelope, BoundManifest, EnvelopePlaintext, IdempotencyKey};
use sync_core::header::{parse_container, ClearHeader};
use sync_core::membership::EpochAtPosition;
use sync_core::producer::EnvelopeOpener;
use sync_core::source_batch::SourceBatch;
use thiserror::Error;
use uuid::Uuid;
use vault_crypto::sync_envelope::{approve_for_upload, classify_envelope, ReceiverOpener, Verdict};

use crate::payload::decode_payload;
use crate::rebase::{
    command_envelope_with, reconcile, AcceptedEvidence, Executed, LocalCommand, OutboxEntryState,
    Preservation, Probe, PulledEnvelope, PulledLogEntry, RebaseError, Reconciliation, Scratch,
    SwapInputs, Undecodable,
};
use crate::sync_delta::{self, ArtifactAccess};
use crate::sync_live_closure::{self, LiveEntry};
use crate::sync_push::{
    ready_base, same_recorded_versions, same_version, tag_of, LogError, LogService, PulledEntry,
    PushDevice, PushError,
};
use crate::sync_receive::{receive_delta_permitted, ReceiveError};
use crate::sync_references::closure_references;
use crate::{ActorType, CommandMeta, DbError, DbWorker, IssuedAt};

/// A finished rebase that is not installed.
#[derive(Debug)]
pub struct PreparedRebase {
    /// The live state the rebuilt vault was made from, which the swap compares the live vault with.
    pub captured: Preservation,
    /// The rebuilt vault and the new base image.
    pub inputs: SwapInputs,
    /// Which entries the service had already accepted.
    pub reconciliation: Reconciliation,
    /// What was replayed and what was queued.
    pub executed: Executed,
}

/// Why no rebase was prepared. The live vault is unchanged by every one of these.
#[derive(Debug, Error)]
pub enum PrepareError {
    /// A refusal or failure the push has too.
    #[error(transparent)]
    Push(#[from] PushError),
    /// The rebase engine stopped.
    #[error(transparent)]
    Rebase(#[from] RebaseError),
    /// The device's chain or epoch key is for another vault than the worker's. No service was
    /// called.
    #[error("the Sync device belongs to another vault")]
    OtherVault,
    /// [`prepare_follow`] was called with commands still in the outbox, which it would not
    /// replay. No service was called.
    #[error("there are commands still to be sent")]
    UnsentCommands,
    /// The log holds the id or idempotency key of a command still waiting for a choice. Nothing
    /// was applied.
    #[error("the envelope at position {seq} is a command still waiting for a choice")]
    WaitingCommandInTail {
        /// The waiting command.
        command_id: Uuid,
        /// The position.
        seq: u64,
    },
    /// What a pulled envelope names was not received. The log was not installed.
    #[error("the artifacts of the envelope at position {seq} were not received")]
    Artifacts {
        /// The position.
        seq: u64,
        /// Why.
        error: ReceiveError,
    },
    /// A pulled envelope did not pass the receiver checks. Nothing was applied.
    #[error("the envelope at position {seq} did not pass the receiver checks")]
    Refused {
        /// The position.
        seq: u64,
        /// The receiver's verdict.
        verdict: Verdict,
    },
    /// The log holds an envelope under the id of a command this device applied, and it is not
    /// that command as recorded.
    #[error("the envelope at position {seq} is not the command this device recorded")]
    OwnCommandDiffers {
        /// The command.
        command_id: Uuid,
        /// The position.
        seq: u64,
    },
}

/// A pulled envelope that passed the receiver checks.
struct Opened {
    seq: u64,
    bytes: Vec<u8>,
    header: ClearHeader,
    plaintext: EnvelopePlaintext,
    /// The class-1b objects the command names.
    references: Vec<PayloadRef>,
}

/// Rebase the unpushed commands of `worker`'s vault onto the log past its base image, on a scratch
/// vault at `scratch_path`. `None`, with no scratch vault, when nothing is unpushed or the log
/// holds nothing past the base.
///
/// An `Approved` entry that the pulled log does not hold is pushed again byte for byte, which the
/// log cannot append on its old base, to learn whether the service accepted it. No counter is
/// reserved and nothing is sealed.
///
/// # Errors
/// A [`PrepareError`]. A failure after the scratch vault was made may leave it at `scratch_path`;
/// an existing file there is refused.
pub fn prepare_rebase<L: LogService>(
    worker: &DbWorker,
    log: &mut L,
    device: &PushDevice<'_>,
    scratch_path: &Path,
) -> Result<Option<PreparedRebase>, PrepareError> {
    prepare_rebase_with(
        worker,
        log,
        None,
        device,
        scratch_path,
        crate::sync_push::Admission::CURRENT,
    )
}

/// [`prepare_rebase`], with the artifact service when the cycle has one.
pub(crate) fn prepare_rebase_with<L: LogService>(
    worker: &DbWorker,
    log: &mut L,
    artifacts: Option<&ArtifactAccess<'_>>,
    device: &PushDevice<'_>,
    scratch_path: &Path,
    admission: crate::sync_push::Admission,
) -> Result<Option<PreparedRebase>, PrepareError> {
    let vault_id = worker.vault_id().map_err(PushError::from)?.into_bytes();
    if !device.matches_vault(vault_id) {
        return Err(PrepareError::OtherVault);
    }
    let before = worker.capture_preservation()?;
    let local = before.local();
    admission.check(local)?;
    if local.is_empty() {
        return Ok(None);
    }
    let base_seq = ready_base(worker)?;
    if local.iter().any(|command| {
        matches!(command.entry, OutboxEntryState::Bound { .. })
            || artifacts.is_none() && !closure_references(&command.cmd).is_empty()
    }) {
        return Err(PushError::Unsupported.into());
    }
    same_recorded_versions(worker, &local.iter().collect::<Vec<_>>())?;

    let page = log.pull(base_seq).map_err(PushError::from)?;
    check_sequence(base_seq, &page)?;
    let Some(head) = page.last().map(|entry| entry.seq) else {
        return Ok(None);
    };
    let opened = page
        .into_iter()
        .map(|entry| open(device, artifacts.is_some(), entry))
        .collect::<Result<Vec<_>, _>>()?;
    for one in &opened {
        same_version(
            worker,
            &one.header.engine_version,
            i64::from(one.header.schema_version),
        )?;
    }
    refuse_waiting(worker, &opened)?;
    let evidence = probe(worker, log, device, local, &opened, head)?;
    let own = own_confirmed(worker, device, local, &opened)?;

    let mut pulled = Vec::with_capacity(opened.len());
    for one in &opened {
        let checked = check_envelope(&one.header, &one.plaintext, |key| tag_of(device, key))
            .map_err(|_| PushError::Vault)?;
        pulled.push(PulledLogEntry {
            envelope: PulledEnvelope {
                seq: one.seq,
                checked,
            },
            container: &one.bytes,
            result_ref: None,
        });
    }
    let reconciliation = reconcile(&pulled, local, &evidence)?;
    let unsettled = reconciliation.unsettled(local);
    let batches = if artifacts.is_some() {
        replay_batches(worker, device, &unsettled, &before)?
    } else {
        BTreeMap::new()
    };
    let envelopes: Vec<PulledEnvelope<'_>> = pulled.iter().map(|entry| entry.envelope).collect();

    let base = i64::try_from(base_seq).map_err(|_| PushError::NoUsableBase)?;
    let mut scratch = worker.rollback_to(base, scratch_path)?;
    apply_tail(
        worker,
        &mut scratch,
        artifacts,
        device,
        &envelopes,
        &opened,
        &reconciliation,
        &own,
    )?;
    let executed = scratch.rebase_local_with(&unsettled, &batches)?;
    // Taken now: receiving the tail's artifacts wrote class-3 rows to the live vault, which the
    // overlay carries and the swap compares.
    let captured = worker.capture_preservation()?;
    scratch.check_arrivals(
        &before,
        &captured,
        device.epoch_key.key_epoch(),
        opened.iter().flat_map(|o| {
            o.plaintext
                .delta_manifest
                .entries()
                .iter()
                .map(|e| (e.id, e.ciphertext_sha256))
        }),
    )?;
    scratch.overlay_class3(&captured)?;
    scratch.apply_pulled_class3_effects()?;
    let inputs = scratch.into_swap()?;
    Ok(Some(PreparedRebase {
        captured,
        inputs,
        reconciliation,
        executed,
    }))
}

/// [`prepare_rebase`] for a vault with nothing unsent: apply the log past the base image on a
/// scratch vault at `scratch_path`, with nothing to replay. `None`, with no scratch vault, when
/// the log holds nothing past the base.
///
/// No command is pushed or probed, no counter is reserved and nothing is sealed. Like a rebase,
/// it writes nothing to the live vault and installs nothing.
///
/// # Errors
/// A [`PrepareError`]; [`PrepareError::UnsentCommands`] for a vault whose outbox is not empty. A
/// failure after the scratch vault was made may leave it at `scratch_path`; an existing file there
/// is refused.
pub fn prepare_follow<L: LogService>(
    worker: &DbWorker,
    log: &mut L,
    device: &PushDevice<'_>,
    scratch_path: &Path,
) -> Result<Option<PreparedRebase>, PrepareError> {
    prepare_follow_with(worker, log, None, device, scratch_path)
}

/// [`prepare_follow`], with the artifact service when the cycle has one.
pub(crate) fn prepare_follow_with<L: LogService>(
    worker: &DbWorker,
    log: &mut L,
    artifacts: Option<&ArtifactAccess<'_>>,
    device: &PushDevice<'_>,
    scratch_path: &Path,
) -> Result<Option<PreparedRebase>, PrepareError> {
    let vault_id = worker.vault_id().map_err(PushError::from)?.into_bytes();
    if !device.matches_vault(vault_id) {
        return Err(PrepareError::OtherVault);
    }
    // The swap installs what is built here, and nothing below replays a command.
    let before = worker.capture_preservation()?;
    if !before.local().is_empty() {
        return Err(PrepareError::UnsentCommands);
    }
    let base_seq = ready_base(worker)?;

    let page = log.pull(base_seq).map_err(PushError::from)?;
    check_sequence(base_seq, &page)?;
    if page.is_empty() {
        return Ok(None);
    }
    let opened = page
        .into_iter()
        .map(|entry| open(device, artifacts.is_some(), entry))
        .collect::<Result<Vec<_>, _>>()?;
    for one in &opened {
        same_version(
            worker,
            &one.header.engine_version,
            i64::from(one.header.schema_version),
        )?;
    }
    refuse_waiting(worker, &opened)?;
    let own = own_confirmed(worker, device, &[], &opened)?;
    let envelopes = opened
        .iter()
        .map(|one| {
            let checked = check_envelope(&one.header, &one.plaintext, |key| tag_of(device, key))
                .map_err(|_| PushError::Vault)?;
            Ok::<_, PushError>(PulledEnvelope {
                seq: one.seq,
                checked,
            })
        })
        .collect::<Result<Vec<_>, PushError>>()?;
    let reconciliation = Reconciliation::default();

    let base = i64::try_from(base_seq).map_err(|_| PushError::NoUsableBase)?;
    let mut scratch = worker.rollback_to(base, scratch_path)?;
    apply_tail(
        worker,
        &mut scratch,
        artifacts,
        device,
        &envelopes,
        &opened,
        &reconciliation,
        &own,
    )?;
    // Nothing to replay. The call is what takes the new base image the swap needs.
    let executed = scratch.rebase_local(&[])?;
    // Taken now: receiving the tail's artifacts wrote class-3 rows to the live vault.
    let captured = worker.capture_preservation()?;
    if !captured.local().is_empty() {
        return Err(PrepareError::UnsentCommands);
    }
    scratch.check_arrivals(
        &before,
        &captured,
        device.epoch_key.key_epoch(),
        opened.iter().flat_map(|o| {
            o.plaintext
                .delta_manifest
                .entries()
                .iter()
                .map(|e| (e.id, e.ciphertext_sha256))
        }),
    )?;
    scratch.overlay_class3(&captured)?;
    scratch.apply_pulled_class3_effects()?;
    let inputs = scratch.into_swap()?;
    Ok(Some(PreparedRebase {
        captured,
        inputs,
        reconciliation,
        executed,
    }))
}

/// Staging can create records without an AttachSourceRecord command. Bind
/// those dependencies to the original approved manifest, not just to a batch
/// id. Keep them out of the accepted image and share one copy across commits.
fn replay_batches(
    worker: &DbWorker,
    device: &PushDevice<'_>,
    local: &[LocalCommand],
    before: &Preservation,
) -> Result<BTreeMap<Uuid, Arc<SourceBatch>>, PushError> {
    let mut by_command = BTreeMap::new();
    let mut batches = BTreeMap::new();
    let conn = worker.read_connection()?;
    let tx = conn.unchecked_transaction().map_err(DbError::from)?;
    before.check_snapshot(&tx).map_err(|_| PushError::Vault)?;
    for command in local {
        for reference in closure_references(&command.cmd) {
            let PayloadRef::Record(record) = reference else {
                continue;
            };
            let id = sync_delta::batch_of(&tx, &record)?;
            let epoch = device.epoch_key.key_epoch();
            let ids = match &command.entry {
                OutboxEntryState::Approved { sealed } => {
                    let approved =
                        approve_for_upload(sealed, device.epoch_key, device.chain, |key| {
                            tag_of(device, key)
                        })?;
                    if approved.artifact_manifest().is_empty() {
                        return Err(PushError::Artifact);
                    }
                    approved.artifact_manifest().to_vec()
                }
                OutboxEntryState::Pending => {
                    crate::sync_artifacts::lookup_logical(&tx, epoch, false, &id)
                        .map_err(|_| PushError::Vault)?
                        .into_iter()
                        .map(|s| s.mapping.artifact_id)
                        .collect()
                }
                OutboxEntryState::Bound { .. } => return Err(PushError::Unsupported),
            };
            let batch = match batches.entry(id) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    let batch = if ids.is_empty() {
                        // Behind an Approved prefix a Pending import may never
                        // have been sealed. Validate the local snapshot without
                        // publishing it; the next push still requires stage 9.
                        let local = crate::sync_produce::local_batch(&tx, &id)
                            .map_err(|_| PushError::Artifact)?;
                        local.split().map_err(|_| PushError::Artifact)?;
                        local
                    } else {
                        crate::sync_produce::verified_batch(&tx, epoch, &id, &ids)
                            .map_err(|_| PushError::Artifact)?
                    };
                    slot.insert((ids.clone(), Arc::new(batch)))
                }
                std::collections::btree_map::Entry::Occupied(slot) => slot.into_mut(),
            };
            if batch.0 != ids {
                return Err(PushError::Artifact);
            }
            by_command.insert(command.meta.command_id, Arc::clone(&batch.1));
        }
    }
    Ok(by_command)
}

/// A tail is evidence for probes and artifact reads only if every position is
/// accounted for. The per-apply order check remains the final guard.
fn check_sequence(mut previous: u64, page: &[PulledEntry]) -> Result<(), RebaseError> {
    for entry in page {
        let expected = previous.saturating_add(1);
        if entry.seq != expected || entry.seq <= previous || i64::try_from(entry.seq).is_err() {
            return Err(RebaseError::OutOfOrder {
                expected,
                got: entry.seq,
            });
        }
        previous = entry.seq;
    }
    Ok(())
}

/// Apply the pulled tail to the scratch vault and bind the device's accepted commands. With an
/// artifact service, one envelope at a time: what it names is received into the live vault,
/// judged against the live closure at the position before it, carried to the scratch vault, and
/// after the apply added to the scratch vault's live closure. An envelope that is this device's
/// own is not fetched: the vault holds its objects.
#[allow(clippy::too_many_arguments)]
fn apply_tail(
    worker: &DbWorker,
    scratch: &mut Scratch<'_>,
    artifacts: Option<&ArtifactAccess<'_>>,
    device: &PushDevice<'_>,
    envelopes: &[PulledEnvelope<'_>],
    opened: &[Opened],
    reconciliation: &Reconciliation,
    own: &BTreeMap<Uuid, i64>,
) -> Result<(), PrepareError> {
    let Some(access) = artifacts else {
        scratch.apply_reconciled_with_own(envelopes, reconciliation, own)?;
        return Ok(());
    };
    let mut remap = reconciliation.remap();
    remap.extend(own.iter().map(|(&id, &op_seq)| (id, op_seq)));
    let epoch = device.epoch_key.key_epoch();
    for (envelope, one) in envelopes.iter().zip(opened) {
        let live = {
            let conn = scratch
                .worker()
                .read_connection()
                .map_err(PushError::from)?;
            sync_live_closure::load(&conn, epoch).map_err(|_| PushError::Vault)?
        };
        let delta: &BoundManifest = &one.plaintext.delta_manifest;
        if !remap.contains_key(&Uuid::from_bytes(one.header.object_id))
            && !(delta.is_empty() && one.references.is_empty())
        {
            receive_delta_permitted(
                worker,
                access,
                device.epoch_key,
                delta,
                &one.references,
                &live,
                &scratch.base_sources,
            )
            .map_err(|error| PrepareError::Artifacts {
                seq: one.seq,
                error,
            })?;
        }
        let entries = {
            let conn = worker.read_connection().map_err(PushError::from)?;
            sync_delta::delta_entries(&conn, epoch, delta)?
        };
        if !entries.is_empty() {
            let mut batches = BTreeSet::new();
            for entry in &entries {
                if let LogicalRef::Batch(batch) = entry.logical {
                    batches.insert(batch);
                }
            }
            for id in batches {
                let ids: Vec<_> = entries
                    .iter()
                    .filter(|e| e.logical == LogicalRef::Batch(id))
                    .map(|e| *e.id.as_bytes())
                    .collect();
                let conn = worker.read_connection().map_err(PushError::from)?;
                let tx = conn
                    .unchecked_transaction()
                    .map_err(DbError::from)
                    .map_err(PushError::from)?;
                let batch = crate::sync_produce::verified_batch(&tx, epoch, &id, &ids)
                    .map_err(|_| PushError::Artifact)?;
                scratch.carry_received(
                    &batch,
                    remap.contains_key(&Uuid::from_bytes(one.header.object_id)),
                )?;
            }
            if entries
                .iter()
                .any(|entry| matches!(entry.logical, LogicalRef::Attachment(_)))
            {
                scratch.recarry_attachment_staging();
            }
        }
        scratch.apply_pulled_remapping(std::slice::from_ref(envelope), &remap)?;
        add_to_live_closure(scratch.worker(), epoch, &entries)?;
    }
    scratch.apply_reconciled_with_own(&[], reconciliation, own)?;
    Ok(())
}

/// Bring the scratch vault's live closure past the envelope just applied.
fn add_to_live_closure(
    scratch: &DbWorker,
    key_epoch: u64,
    entries: &[LiveEntry],
) -> Result<(), PushError> {
    let sql = |error: rusqlite::Error| PushError::from(DbError::from(error));
    let guard = scratch.lock();
    let tx = guard.conn.unchecked_transaction().map_err(sql)?;
    sync_live_closure::apply_delta(&tx, key_epoch, entries).map_err(|_| PushError::Vault)?;
    tx.commit().map_err(sql)
}

/// The receiver path for one pulled envelope, in the one key epoch this client handles. One that
/// names artifacts is refused unless `artifacts`.
fn open(
    device: &PushDevice<'_>,
    artifacts: bool,
    entry: PulledEntry,
) -> Result<Opened, PrepareError> {
    let PulledEntry {
        seq,
        envelope: bytes,
    } = entry;
    let position = device
        .chain
        .epoch_head_id()
        .and_then(|id| EpochAtPosition::after_epoch_record(device.chain, &id))
        .ok_or(PushError::Vault)?;
    let verdict = classify_envelope(
        &bytes,
        crate::ENGINE_VERSION,
        std::slice::from_ref(device.epoch_key),
        device.chain,
        Some(&position),
        |key| tag_of(device, key),
    );
    if verdict != Verdict::Valid {
        return Err(PrepareError::Refused { seq, verdict });
    }
    let container = parse_container(&bytes).map_err(|_| PushError::Vault)?;
    let plaintext = ReceiverOpener::at_position(device.epoch_key, device.chain, &position)
        .open(&container)
        .ok_or(PushError::Vault)?;
    let plaintext = EnvelopePlaintext::decode(&plaintext).map_err(|_| PushError::Vault)?;
    if !artifacts && !plaintext.delta_manifest.entries().is_empty() {
        return Err(PushError::Unsupported.into());
    }
    let header = container.header.clone();
    // An empty manifest does not show that the command names no artifact.
    let command =
        decode_payload(header.payload_schema_version, &plaintext.payload).map_err(|error| {
            RebaseError::Undecodable {
                seq,
                cause: Undecodable::Payload(error),
            }
        })?;
    let references = closure_references(&command);
    if !artifacts && !references.is_empty() {
        return Err(PushError::Unsupported.into());
    }
    Ok(Opened {
        seq,
        header,
        plaintext,
        bytes,
        references,
    })
}

/// Refuse a log that holds a waiting command, by its id or idempotency key. The rebase checks
/// memos, and a waiting command has none, so it would be applied with its choice still open.
fn refuse_waiting(worker: &DbWorker, opened: &[Opened]) -> Result<(), PrepareError> {
    let sql = |error: rusqlite::Error| PushError::from(DbError::from(error));
    let conn = worker.read_connection().map_err(PushError::from)?;
    let mut statement = conn
        .prepare("SELECT command_id, envelope FROM outbox_queue")
        .map_err(sql)?;
    let waiting = statement
        .query_map([], |r| Ok((r.get::<_, Uuid>(0)?, r.get::<_, Vec<u8>>(1)?)))
        .map_err(sql)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql)?;
    for (command_id, envelope) in waiting {
        let key: IdempotencyKey = EnvelopePlaintext::decode(&envelope)
            .map_err(|_| PushError::Vault)?
            .meta
            .idempotency_key;
        if let Some(one) = opened.iter().find(|one| {
            one.header.object_id == *command_id.as_bytes()
                || one.plaintext.meta.idempotency_key == key
        }) {
            return Err(PrepareError::WaitingCommandInTail {
                command_id,
                seq: one.seq,
            });
        }
    }
    Ok(())
}

/// Ask the service about each `Approved` entry that the pulled log does not hold.
fn probe<L: LogService>(
    worker: &DbWorker,
    log: &mut L,
    device: &PushDevice<'_>,
    local: &[LocalCommand],
    opened: &[Opened],
    head: u64,
) -> Result<AcceptedEvidence, PrepareError> {
    let mut evidence = AcceptedEvidence::new();
    for command in local {
        let OutboxEntryState::Approved { sealed } = &command.entry else {
            continue;
        };
        let command_id = command.meta.command_id;
        if opened
            .iter()
            .any(|one| one.header.object_id == *command_id.as_bytes())
        {
            continue;
        }
        let header = parse_container(sealed)
            .map_err(|_| PushError::Vault)?
            .header;
        // A base behind the head is what keeps this push from appending anything.
        if header.object_id != *command_id.as_bytes() || header.base_seq >= head {
            return Err(PushError::Vault.into());
        }
        same_version(
            worker,
            &header.engine_version,
            i64::from(header.schema_version),
        )?;
        let approved = approve_for_upload(sealed, device.epoch_key, device.chain, |key| {
            tag_of(device, key)
        })
        .map_err(PushError::from)?;
        let answer = match log.push(header.base_seq, std::slice::from_ref(&approved)) {
            Ok(accepted) => match accepted.as_slice() {
                [one] => Probe::Replay {
                    seq: one.seq,
                    result_ref: one.result_ref.clone(),
                },
                _ => {
                    return Err(PushError::Fork {
                        command_id,
                        seq: head,
                    }
                    .into())
                }
            },
            Err(LogError::HeadMismatch { .. }) => Probe::Unknown,
            Err(LogError::ProtocolFork) => Probe::ProtocolFork,
            Err(error) => return Err(PushError::from(error).into()),
        };
        evidence.record(command_id, answer);
    }
    Ok(evidence)
}

/// The pulled envelopes that are this device's own commands, already confirmed and gone from the
/// outbox: command id to the `op_seq` it has here. The rebase must not read them as another
/// device's changes. Each must be byte for byte the plaintext this device's operation log gives.
fn own_confirmed(
    worker: &DbWorker,
    device: &PushDevice<'_>,
    local: &[LocalCommand],
    opened: &[Opened],
) -> Result<BTreeMap<Uuid, i64>, PrepareError> {
    let conn = worker.read_connection().map_err(PushError::from)?;
    let mut own = BTreeMap::new();
    for one in opened {
        let command_id = Uuid::from_bytes(one.header.object_id);
        if local
            .iter()
            .any(|command| command.meta.command_id == command_id)
        {
            continue;
        }
        let recorded = conn
            .query_row(
                "SELECT op_seq, correlation_id, causation_id, actor_type, actor_id,
                        idempotency_key, issued_at, payload, payload_schema_version,
                        write_set_hash
                   FROM operation_log WHERE command_id = ?1",
                params![command_id],
                |r| {
                    let actor: String = r.get(3)?;
                    let actor_type = match actor.as_str() {
                        "user" => Some(ActorType::User),
                        "system" => Some(ActorType::System),
                        "importer" => Some(ActorType::Importer),
                        "agent" => Some(ActorType::Agent),
                        _ => None,
                    };
                    let meta = match (actor_type, r.get::<_, Option<i64>>(6)?) {
                        (Some(actor_type), Some(issued_at)) => Some(CommandMeta {
                            command_id,
                            correlation_id: r.get(1)?,
                            causation_id: r.get(2)?,
                            actor_type,
                            actor_id: r.get(4)?,
                            idempotency_key: r.get(5)?,
                            issued_at: IssuedAt::from_unix_micros(issued_at),
                        }),
                        _ => None,
                    };
                    Ok((
                        r.get::<_, i64>(0)?,
                        meta,
                        r.get::<_, Option<Vec<u8>>>(7)?,
                        r.get::<_, Option<u32>>(8)?,
                        r.get::<_, Option<Vec<u8>>>(9)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| PushError::from(DbError::from(error)))?;
        let Some((op_seq, meta, payload, version, hash)) = recorded else {
            continue;
        };
        let expected = match (
            meta,
            payload,
            hash.and_then(|hash| <[u8; 32]>::try_from(hash).ok()),
        ) {
            // The manifest is not in the operation log. This device's fingerprint is checked
            // below, and the envelope is authenticated, so the one it sealed is the pulled one.
            (Some(meta), Some(payload), Some(hash)) => command_envelope_with(
                &meta,
                hash,
                payload,
                Uuid::from_bytes(device.device_id),
                one.plaintext.delta_manifest.clone(),
            ),
            _ => None,
        };
        let same = one.header.device_id == device.device_id
            && one.header.device_key_fingerprint == device.keys.public().fingerprint
            && version == Some(one.header.payload_schema_version)
            && expected.is_some()
            && one.plaintext.encode().ok() == expected;
        if !same {
            return Err(PrepareError::OwnCommandDiffers {
                command_id,
                seq: one.seq,
            });
        }
        own.insert(command_id, op_seq);
    }
    Ok(own)
}
