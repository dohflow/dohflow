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
//! Not covered, each refused: a `Bound` entry ([`crate::sync_push::push_pending`] settles those),
//! a command or envelope that references class-1b artifacts, a command of another engine or schema
//! version, a log that holds a command still waiting for a choice (by id or idempotency key), and
//! an envelope of another key epoch. Not covered and not detected: paged pulls and
//! voids, which [`LogService`] does not carry, and persisting a fork halt.

use std::collections::BTreeMap;
use std::path::Path;

use rusqlite::{params, OptionalExtension};
use sync_core::envelope::{check_envelope, EnvelopePlaintext, IdempotencyKey};
use sync_core::header::{parse_container, ClearHeader};
use sync_core::membership::EpochAtPosition;
use sync_core::producer::EnvelopeOpener;
use thiserror::Error;
use uuid::Uuid;
use vault_crypto::sync_envelope::{approve_for_upload, classify_envelope, ReceiverOpener, Verdict};

use crate::payload::decode_payload;
use crate::rebase::{
    command_envelope, reconcile, AcceptedEvidence, Executed, LocalCommand, OutboxEntryState,
    Preservation, Probe, PulledEnvelope, PulledLogEntry, RebaseError, Reconciliation, SwapInputs,
    Undecodable,
};
use crate::sync_push::{
    ready_base, same_recorded_versions, same_version, tag_of, LogError, LogService, PulledEntry,
    PushDevice, PushError,
};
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
    let vault_id = worker.vault_id().map_err(PushError::from)?.into_bytes();
    if *device.chain.vault_id() != vault_id || *device.epoch_key.vault_id() != vault_id {
        return Err(PrepareError::OtherVault);
    }
    let captured = worker.capture_preservation()?;
    let local = captured.local();
    if local.is_empty() {
        return Ok(None);
    }
    let base_seq = ready_base(worker)?;
    if local.iter().any(|command| {
        matches!(command.entry, OutboxEntryState::Bound { .. })
            || !closure_references(&command.cmd).is_empty()
    }) {
        return Err(PushError::Unsupported.into());
    }
    same_recorded_versions(worker, &local.iter().collect::<Vec<_>>())?;

    let page = log.pull(base_seq).map_err(PushError::from)?;
    let Some(head) = page.last().map(|entry| entry.seq) else {
        return Ok(None);
    };
    let opened = page
        .into_iter()
        .map(|entry| open(device, entry))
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
    let envelopes: Vec<PulledEnvelope<'_>> = pulled.iter().map(|entry| entry.envelope).collect();

    let base = i64::try_from(base_seq).map_err(|_| PushError::NoUsableBase)?;
    let mut scratch = worker.rollback_to(base, scratch_path)?;
    scratch.apply_reconciled_with_own(&envelopes, &reconciliation, &own)?;
    let executed = scratch.rebase_local(&reconciliation.unsettled(local))?;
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
    let vault_id = worker.vault_id().map_err(PushError::from)?.into_bytes();
    if *device.chain.vault_id() != vault_id || *device.epoch_key.vault_id() != vault_id {
        return Err(PrepareError::OtherVault);
    }
    let captured = worker.capture_preservation()?;
    // The swap installs what is built here, and nothing below replays a command.
    if !captured.local().is_empty() {
        return Err(PrepareError::UnsentCommands);
    }
    let base_seq = ready_base(worker)?;

    let page = log.pull(base_seq).map_err(PushError::from)?;
    if page.is_empty() {
        return Ok(None);
    }
    let opened = page
        .into_iter()
        .map(|entry| open(device, entry))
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
    scratch.apply_reconciled_with_own(&envelopes, &reconciliation, &own)?;
    // Nothing to replay. The call is what takes the new base image the swap needs.
    let executed = scratch.rebase_local(&[])?;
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

/// The receiver path for one pulled envelope, in the one key epoch this client handles.
fn open(device: &PushDevice<'_>, entry: PulledEntry) -> Result<Opened, PrepareError> {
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
    if !plaintext.delta_manifest.entries().is_empty() {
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
    if !closure_references(&command).is_empty() {
        return Err(PushError::Unsupported.into());
    }
    Ok(Opened {
        seq,
        header,
        plaintext,
        bytes,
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
            (Some(meta), Some(payload), Some(hash)) => {
                command_envelope(&meta, hash, payload, Uuid::from_bytes(device.device_id))
            }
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
