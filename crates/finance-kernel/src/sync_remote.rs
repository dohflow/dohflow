//! The Sync service as the cycle step sees it (personal-cfo-elciw): [`sync_client::SyncClient`]
//! behind `db_worker`'s [`LogService`] and [`CycleService`]. No caller yet.
//!
//! Every answer that is not success, `HeadMismatch` or `ProtocolFork` is
//! [`LogError::ResponseLost`], on which the engine keeps every outbox entry, so a refusal is never
//! read as "not accepted, seal again". The typed reason is kept for [`CycleService::take_stop`],
//! which describes the last call only. A `HeadMismatch` that requires a snapshot, or whose page
//! holds an epoch this device cannot verify, is such an answer too.
//!
//! It names no host and stores nothing: the caller supplies the transport and the credential, and
//! builds one [`RemoteLog`] per cycle.
//!
//! [`enter`] builds one in the order a restart needs: the vault's own map, saved evidence,
//! settlement, then a fetched chain that is saved before it is judged. Its log holds each epoch
//! marker to the map's ordinal and position. It has no caller either, and nothing implements its
//! [`EvidenceAdmission`].

use std::cell::Cell;

use db_worker::base_image::BaseImageStatus;
use db_worker::sync_chain_refresh::{ChainRefreshError, FetchedChain};
use db_worker::sync_cutover::{resume_cutover, Settled};
use db_worker::sync_epoch_map::{EpochMapEntry, EpochMapError, VerifiedEpochMap};
use db_worker::sync_genesis::GenesisState;
use db_worker::sync_loop::{CycleService, ServiceStop};
use db_worker::sync_push::{Accepted, LogError, LogService, PulledEntry};
use db_worker::DbWorker;
use platform_traits::RollbackWitness;
use sync_client::{
    Chain, ClientError, Credential, ErrorCode, LogEntry, OutboundEnvelope, Request, Response,
    SyncClient, Transport, TransportError,
};
use sync_core::membership::{
    fork_evidence, EpochAtPosition, EpochBody, SignedRecord, VerifiedState, MAX_EPOCH_BODY,
};
use sync_core::producer::UploadApproved;
use thiserror::Error;
use vault_crypto::sync::TagSecret;
use vault_crypto::sync_envelope::EpochKey;
use vault_crypto::sync_keys::DeviceKeys;

/// The most envelopes one catch-up holds. More is [`ServiceStop::TooFarBehind`]: a stall, with
/// nothing lost.
pub const MAX_CATCH_UP_ENVELOPES: usize = 4096;

/// One cycle's connection to one vault's log.
pub struct RemoteLog<T: Transport> {
    client: SyncClient<T>,
    credential: Credential,
    /// The chain this device verified for itself. It names the vault.
    chain: VerifiedState,
    /// The committed map of an entered log. A marker must name one of its rows as it stands
    /// there; [`Self::connect`] has none and knows a marker by its record id only.
    map: Option<VerifiedEpochMap>,
    push_batch_max: usize,
    stop: Option<ServiceStop>,
}

impl<T: Transport> std::fmt::Debug for RemoteLog<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteLog").finish_non_exhaustive()
    }
}

impl<T: Transport> RemoteLog<T> {
    /// Read the service's limits (`getInfo`) for this cycle.
    ///
    /// # Errors
    /// The [`ServiceStop`] that `getInfo` came to.
    pub fn connect(
        transport: T,
        credential: Credential,
        chain: &VerifiedState,
    ) -> Result<Self, ServiceStop> {
        let client = SyncClient::new(transport);
        let info = client.get_info().map_err(|error| stop_of(&error))?;
        Ok(Self {
            client,
            credential,
            chain: chain.clone(),
            map: None,
            push_batch_max: usize::try_from(info.limits.push_batch_max_envelopes)
                .unwrap_or(usize::MAX),
            stop: None,
        })
    }

    fn lost(&mut self, stop: ServiceStop) -> LogError {
        self.stop = Some(stop);
        LogError::ResponseLost
    }

    /// The stop an epoch marker in the log comes to, or `None` if it can be passed over.
    fn marker_stop(&self, entry: &LogEntry) -> Option<ServiceStop> {
        let LogEntry::Epoch {
            position,
            ordinal,
            record_id,
        } = entry
        else {
            return None;
        };
        let Some(map) = &self.map else {
            return EpochAtPosition::after_epoch_record(&self.chain, record_id)
                .is_none()
                .then_some(ServiceStop::ChainBehind);
        };
        let named = |row: &&EpochMapEntry| {
            SignedRecord::parse(&row.epoch_record, MAX_EPOCH_BODY)
                .is_ok_and(|record| record.id() == *record_id)
        };
        match map.entries().iter().find(named) {
            None => Some(ServiceStop::ChainBehind),
            Some(row) if (row.ordinal, row.position) != (*ordinal, *position) => {
                Some(ServiceStop::BadAnswer)
            }
            Some(_) => None,
        }
    }
}

impl<T: Transport> LogService for RemoteLog<T> {
    fn push_batch_max(&self) -> usize {
        self.push_batch_max
    }

    fn push(
        &mut self,
        base_seq: u64,
        approved: &[UploadApproved],
    ) -> Result<Vec<Accepted>, LogError> {
        self.stop = None;
        // The sidecar is the verified plaintext's own; the client refuses one that is not the
        // header's. The cycle here has no artifact service, so it seals none itself yet.
        let envelopes: Vec<OutboundEnvelope<'_>> = approved
            .iter()
            .map(|one| OutboundEnvelope {
                container: one.bytes(),
                artifact_manifest: one.artifact_manifest(),
            })
            .collect();
        match self.client.push(
            &self.credential,
            self.chain.vault_id(),
            base_seq,
            &envelopes,
        ) {
            Ok(accepted) => Ok(accepted
                .results
                .into_iter()
                .map(|one| Accepted {
                    seq: one.seq,
                    result_ref: one.result_ref,
                })
                .collect()),
            // The rebase probes after its pull and reads a mismatch as "unknown", so no later
            // pull is certain to see what this page says. A stop in it is raised here.
            Err(ClientError::HeadMismatch(mismatch)) => Err(if mismatch.snapshot_required {
                self.lost(ServiceStop::TooFarBehind)
            } else if let Some(stop) = mismatch
                .entries
                .iter()
                .find_map(|entry| self.marker_stop(entry))
            {
                self.lost(stop)
            } else {
                // Not a stop: the engine rebases, and pulls the envelopes again.
                LogError::HeadMismatch {
                    head_seq: mismatch.head_seq,
                }
            }),
            Err(error) => {
                let stop = stop_of(&error);
                let lost = self.lost(stop);
                Err(if stop == ServiceStop::ProtocolFork {
                    LogError::ProtocolFork
                } else {
                    lost
                })
            }
        }
    }

    /// Every page after `after_seq` as one list, or nothing.
    fn pull(&mut self, after_seq: u64) -> Result<Vec<PulledEntry>, LogError> {
        self.stop = None;
        let mut pulled = Vec::new();
        // The highest envelope position read: never the head and never an epoch's position. The
        // client refuses a page that does not continue it, or that claims more without moving it.
        let mut cursor = after_seq;
        loop {
            let page = self
                .client
                .pull(&self.credential, self.chain.vault_id(), cursor)
                .map_err(|error| self.lost(stop_of(&error)))?;
            for entry in page.entries {
                if let Some(stop) = self.marker_stop(&entry) {
                    return Err(self.lost(stop));
                }
                if let LogEntry::Envelope { seq, container, .. } = entry {
                    cursor = seq;
                    pulled.push(PulledEntry {
                        seq,
                        envelope: container,
                    });
                }
            }
            if pulled.len() > MAX_CATCH_UP_ENVELOPES {
                return Err(self.lost(ServiceStop::TooFarBehind));
            }
            if !page.has_more {
                return Ok(pulled);
            }
        }
    }
}

impl<T: Transport> CycleService for RemoteLog<T> {
    fn ack(&mut self, seq: u64) -> Result<(), LogError> {
        self.stop = None;
        // The answer is the server's own record; no local cursor follows it.
        self.client
            .ack(&self.credential, self.chain.vault_id(), seq)
            .map(drop)
            .map_err(|error| self.lost(stop_of(&error)))
    }

    fn take_stop(&mut self) -> Option<ServiceStop> {
        self.stop.take()
    }
}

fn stop_of(error: &ClientError) -> ServiceStop {
    if error.retry_unchanged() {
        return ServiceStop::Waiting {
            retry_after: error.retry_after(),
        };
    }
    match error {
        ClientError::UnsupportedVoids => ServiceStop::VoidInLog,
        ClientError::TailTruncated(_) => ServiceStop::TooFarBehind,
        ClientError::InvalidRequest(_) => ServiceStop::NotSent,
        ClientError::Service(refused) => match refused.code {
            ErrorCode::UnsupportedProtocol | ErrorCode::UnsupportedSuite => {
                ServiceStop::UpdateRequired
            }
            ErrorCode::WritesSuspended => ServiceStop::WritesSuspended,
            ErrorCode::ProtocolFork => ServiceStop::ProtocolFork,
            code => ServiceStop::Denied(code.name()),
        },
        _ => ServiceStop::BadAnswer,
    }
}

/// The local admission of received evidence (`vault-format.md` Part E), as [`enter`] needs it.
///
/// A seam for tests. Nothing in the app implements it, and a test implementation's `Ok` says
/// nothing about what is on disk. An implementation must save privately, encrypted and durably.
pub trait EvidenceAdmission {
    /// Whether something was saved and has no durable outcome.
    ///
    /// # Errors
    /// [`AdmissionFailed`] if that cannot be told.
    fn unresolved(&self) -> Result<bool, AdmissionFailed>;

    /// Save `answer`, with the map it will be compared with, before anything judges it.
    ///
    /// # Errors
    /// [`AdmissionFailed`] unless the save is confirmed.
    fn stage(&self, held: &VerifiedEpochMap, answer: &Chain) -> Result<(), AdmissionFailed>;

    /// Drop what [`Self::stage`] saved, once its outcome needs it no longer.
    ///
    /// # Errors
    /// [`AdmissionFailed`] if it may still be there.
    fn release(&self) -> Result<(), AdmissionFailed>;
}

/// The evidence store did not confirm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("the sync evidence store did not confirm")]
pub struct AdmissionFailed;

/// What this device holds for the vault, checked against the verified chain before a request.
pub struct LocalDevice<'a> {
    /// This device's id.
    pub device_id: [u8; 16],
    /// Its own keys.
    pub keys: &'a DeviceKeys,
    /// The key of the epoch in force.
    pub epoch_key: &'a EpochKey,
    /// The vault's tag secret.
    pub tag_secret: &'a TagSecret,
}

/// Why [`enter`] handed out no log.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum EntryStop {
    /// No base, no published genesis or no map: nothing was requested.
    #[error("sync is not set up on this vault")]
    NotSetUp,
    /// The permit refused.
    #[error("sync is off")]
    Off,
    /// Saved evidence has no outcome yet. Nothing was settled or requested.
    #[error("saved sync evidence is unresolved")]
    Unresolved,
    /// The evidence store did not confirm.
    #[error("the sync evidence was not saved or released")]
    NotSaved,
    /// The vault's own map or witness refused. Nothing was requested.
    #[error("{0}")]
    Map(EpochMapError),
    /// An earlier key change could not be settled against the verified chain.
    #[error("an earlier sync key change could not be settled")]
    Settlement,
    /// The verified chain does not authorize this device. Nothing was requested.
    #[error("this device is not authorized for this vault")]
    NotAuthorized,
    /// The key or tag secret held is not the verified chain's. Nothing was requested.
    #[error("this device's sync keys are not the current ones")]
    KeyMismatch,
    /// The fetched chain changes the key. It is not installed, and stays saved.
    #[error("the fetched chain changes the sync key, which is not supported yet")]
    KeyChange,
    /// The vault's map moved during the entry, so what was saved or verified is not what it
    /// holds now.
    #[error("the sync map changed during entry")]
    Changed,
    /// The fetched chain was not used.
    #[error("{0}")]
    Refresh(ChainRefreshError),
    /// The service did not give a usable answer.
    #[error("the sync service stopped the cycle")]
    Service(ServiceStop),
    /// The vault could not be read.
    #[error("the vault could not be read")]
    LocalFault,
}

/// The transport of an entered log: the permit is asked before every request, and one refusal
/// holds.
pub struct Gated<'p, T> {
    transport: T,
    permit: &'p dyn Fn() -> bool,
    refused: Cell<bool>,
}

impl<T: Transport> Transport for Gated<'_, T> {
    fn send(&self, request: &Request<'_>) -> Result<Response<'_>, TransportError> {
        if self.refused.get() || !(self.permit)() {
            self.refused.set(true);
            return Err(TransportError::NoAnswer);
        }
        self.transport.send(request)
    }
}

/// What [`enter`] hands out.
pub struct Entered<'p, T: Transport> {
    /// A log over the refreshed chain.
    pub log: RemoteLog<Gated<'p, T>>,
    /// The committed map that chain is.
    pub map: VerifiedEpochMap,
    /// What became of earlier key changes.
    pub settled: Settled,
}

/// Admit this vault's Sync state, then fetch and refresh its chain, and only then hand out a log.
///
/// The order: the vault is armed and its map admitted against `witness`; saved evidence comes
/// first; earlier key changes are settled from the map; the device and its keys are checked; then
/// `getInfo` and the whole chain, which is saved before it is judged; the map is committed before
/// the witness moves; and settlement runs again. A suffix that changes the key is refused, as is
/// a wrong key-epoch label; neither is committed.
///
/// The map is read again after the save and before the log is handed out, and a map that moved is
/// [`EntryStop::Changed`]. That does not exclude another writer: [`DbWorker::refresh_chain`] reads
/// the map for itself and takes no basis, so a write between the first re-read and that call is
/// judged against a map that was not saved. The caller must hold the worker alone.
///
/// # Errors
/// An [`EntryStop`]. Settlement done before it stays done.
pub fn enter<'p, T: Transport, W: RollbackWitness, A: EvidenceAdmission>(
    worker: &DbWorker,
    witness: &W,
    admission: &A,
    device: &LocalDevice<'_>,
    transport: T,
    credential: Credential,
    permit: &'p dyn Fn() -> bool,
) -> Result<Entered<'p, T>, EntryStop> {
    match worker.base_image_status() {
        Ok(BaseImageStatus::SyncOff) => return Err(EntryStop::NotSetUp),
        Ok(_) => {}
        Err(_) => return Err(EntryStop::LocalFault),
    }
    let held = worker.admit_sync(witness).map_err(EntryStop::Map)?;
    let unpublished = held
        .genesis()
        .is_some_and(|genesis| genesis.state != GenesisState::Published);
    if held.entries().is_empty() || unpublished {
        return Err(EntryStop::NotSetUp);
    }
    if admission.unresolved().map_err(|_| EntryStop::NotSaved)? {
        return Err(EntryStop::Unresolved);
    }
    let mut settled = resume_cutover(worker, held.state()).map_err(|_| EntryStop::Settlement)?;
    // A suffix that is accepted below changes neither a key nor who was removed.
    check_device(held.state(), device)?;

    let client = SyncClient::new(&transport);
    let asked = |error: ClientError| EntryStop::Service(stop_of(&error));
    if !permit() {
        return Err(EntryStop::Off);
    }
    let info = client.get_info().map_err(asked)?;
    if !permit() {
        return Err(EntryStop::Off);
    }
    let chain = client
        .get_chain(&credential, held.state().vault_id(), 0, 0)
        .map_err(asked)?;
    let map = judge(worker, witness, admission, &held, &chain)?;

    let after = resume_cutover(worker, map.state()).map_err(|_| EntryStop::Settlement)?;
    settled.promoted.extend(after.promoted);
    settled.discarded.extend(after.discarded);
    settled.pending = after.pending;
    unchanged(worker, witness, &map)?;
    check_device(map.state(), device)?;
    Ok(Entered {
        log: RemoteLog {
            client: SyncClient::new(Gated {
                transport,
                permit,
                refused: Cell::new(false),
            }),
            credential,
            chain: map.state().clone(),
            map: Some(map.clone()),
            push_batch_max: usize::try_from(info.limits.push_batch_max_envelopes)
                .unwrap_or(usize::MAX),
            stop: None,
        },
        map,
        settled,
    })
}

fn check_device(chain: &VerifiedState, device: &LocalDevice<'_>) -> Result<(), EntryStop> {
    let fingerprint = device.keys.public().fingerprint;
    if !chain
        .authorized()
        .any(|member| member.device_id == device.device_id && member.fingerprint == fingerprint)
    {
        return Err(EntryStop::NotAuthorized);
    }
    let epoch = chain.key_epoch();
    if device.epoch_key.key_epoch() != epoch
        || chain.epoch_key_commitment(epoch) != Some(device.epoch_key.commitment())
        || chain.tag_key_commitment() != Some(device.tag_secret.commitment())
    {
        return Err(EntryStop::KeyMismatch);
    }
    Ok(())
}

/// The vault's map still holds exactly the records of `expected`.
fn unchanged<W: RollbackWitness>(
    worker: &DbWorker,
    witness: &W,
    expected: &VerifiedEpochMap,
) -> Result<(), EntryStop> {
    let current = worker.admit_sync(witness).map_err(EntryStop::Map)?;
    if current.entries() != expected.entries() {
        return Err(EntryStop::Changed);
    }
    Ok(())
}

/// The key epoch an epoch record's body names. Not authenticated.
fn named_key_epoch(record: &[u8]) -> Option<u64> {
    let signed = SignedRecord::parse(record, MAX_EPOCH_BODY).ok()?;
    Some(EpochBody::decode(&signed.body).ok()?.key_epoch)
}

/// Save the fetched chain, then judge it against the map it was saved with. The evidence is
/// released only for a chain that was accepted and committed, or that merely ends early; every
/// other outcome keeps it.
fn judge<W: RollbackWitness, A: EvidenceAdmission>(
    worker: &DbWorker,
    witness: &W,
    admission: &A,
    held: &VerifiedEpochMap,
    chain: &Chain,
) -> Result<VerifiedEpochMap, EntryStop> {
    admission
        .stage(held, chain)
        .map_err(|_| EntryStop::NotSaved)?;
    unchanged(worker, witness, held)?;
    let memberships: Vec<&[u8]> = chain
        .membership
        .iter()
        .map(|entry| entry.record.as_slice())
        .collect();
    let records: Vec<&[u8]> = chain
        .epochs
        .iter()
        .map(|entry| entry.record.as_slice())
        .collect();
    let changes_key = chain.epochs.iter().skip(held.entries().len()).any(|entry| {
        named_key_epoch(&entry.record).is_some_and(|named| named > held.state().key_epoch())
    });
    let mislabelled = chain
        .epochs
        .iter()
        .any(|entry| named_key_epoch(&entry.record) != Some(entry.key_epoch));
    // A fork is named by the refresh below, whatever else the answer holds. Nothing else in a
    // mislabelled or key-changing answer may reach it: it would commit the suffix.
    if fork_evidence(held.state(), &memberships, &records).is_none() {
        if mislabelled {
            return Err(EntryStop::Service(ServiceStop::BadAnswer));
        }
        if changes_key {
            return Err(EntryStop::KeyChange);
        }
    }
    let epochs: Vec<(u64, &[u8])> = chain
        .epochs
        .iter()
        .map(|entry| (entry.position, entry.record.as_slice()))
        .collect();
    let refreshed = worker.refresh_chain(
        witness,
        FetchedChain {
            memberships: &memberships,
            epochs: &epochs,
        },
    );
    if matches!(refreshed, Ok(_) | Err(ChainRefreshError::Older)) {
        admission.release().map_err(|_| EntryStop::NotSaved)?;
    }
    refreshed.map_err(EntryStop::Refresh)
}
