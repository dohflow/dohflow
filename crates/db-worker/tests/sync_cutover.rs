//! The revocation cutover and the forced rotation (`db_worker::sync_cutover`, personal-cfo-1cltt.6,
//! C4a): one compare-and-swap at the head installs the epoch record, the re-addressed closure and
//! the snapshot; a lost compare-and-swap discards the attempt; a stopped or halted replica is refused
//! before anything; and a crash after the service accepted the epoch resumes by promoting the attempt
//! the chain shows, while an attempt the chain shows another commitment against is deleted. The vault
//! is real (SQLCipher, the SQLite register, the base image); the services are the fakes that run the
//! protocol's decision procedure.

#![allow(dead_code)]

#[path = "support/artifacts.rs"]
mod artifacts;
mod common;
#[path = "../../vault-crypto/tests/common/snapshot_service.rs"]
mod snapshot_service;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{ErrorKind, Read};
use std::sync::Mutex;

use db_worker::base_image::saved_snapshots_dir;
use db_worker::sync_artifacts::{ArtifactKind as MappedKind, Descriptor};
use db_worker::sync_bootstrap::{bootstrap_replica, ClosureSource, ReplicaSource};
use db_worker::sync_cutover::{
    cutover_or_rotate, resume_cutover, ChainEpoch, ChainRead, ChainReadError, ChainRecordError,
    ChainRecorder, CutoverError, CutoverOutcome, CutoverRequest, InstalledChain,
};
use db_worker::sync_cutover_closure::{attempt_rows, record_attempt_row, AttemptRow};
use db_worker::sync_cutover_source::CutoverSourceError;
use db_worker::sync_enable::{enable_sync, EnablingDevice};
use db_worker::sync_genesis;
use db_worker::sync_live_closure::{entries, LiveEntry};
use db_worker::DbWorker;
use platform_mock::{MockSecretStore, MockWitness};
use snapshot_service::{Credential, FakeSnapshotService, Fault};
use sync_core::artifact::{ArtifactId, ArtifactKind, ArtifactReceipt, TransportPlaintext};
use sync_core::artifact_closure::LogicalRef;
use sync_core::artifact_transport::{ArtifactStatus, ArtifactTransport, TransportError};
use sync_core::header::parse_container;
use sync_core::membership::{
    verify_chain, Action, EpochBody, MembershipBody, Reason, SignedRecord, VerifiedState, KEM_ID,
    MAX_EPOCH_BODY, SUITE_ID,
};
use sync_core::snapshot::{verify, RecordedVoid, Verified};
use sync_core::snapshot_service::{
    EpochInstall, InstalledEpoch, PublishedSnapshot, ServiceError, SnapshotService, StagedClosure,
    StagedSnapshot,
};
use sync_core::status::{
    ApplyFailureCode, EngineVersion, HaltEvidence, InvalidEnvelope, StopReason, SyncStatus,
};
use vault_crypto::sync_artifact::{first_artifact_id, Fixity};
use vault_crypto::sync_artifact_flow::publish;
use vault_crypto::sync_custody::SyncKeyCustody;
use vault_crypto::sync_envelope::EpochKey;
use vault_crypto::sync_records::{
    accept_records, seal_epoch_record, sign_membership, RecipientKeys, RevokeTarget, SealSpec,
};
use vault_crypto::sync_snapshot::SnapshotOpener;

const DEVICE: EnablingDevice = EnablingDevice {
    device_id: [0xa1; 16],
    issued_at: 1_700_000_000,
};
const PDF: &[u8] = b"%PDF-1.4\nthe first attachment\n%%EOF\n";

/// The artifact service and the snapshot service are one service: a put's receipt reaches the
/// snapshot service, which the compare-and-swap checks.
struct Bridged<'a> {
    artifacts: &'a artifacts::FakeService,
    snapshots: &'a FakeSnapshotService,
}

impl ArtifactTransport for Bridged<'_> {
    fn put(
        &self,
        vault_id: &[u8; 16],
        key_epoch: u64,
        artifact_id: &ArtifactId,
        container: &[u8],
    ) -> Result<ArtifactReceipt, TransportError> {
        let receipt = self
            .artifacts
            .put(vault_id, key_epoch, artifact_id, container)?;
        self.snapshots
            .receipt_with_hash(*artifact_id, receipt.ciphertext_sha256);
        Ok(receipt)
    }

    fn get(
        &self,
        vault_id: &[u8; 16],
        key_epoch: u64,
        artifact_id: &ArtifactId,
    ) -> Result<Vec<u8>, TransportError> {
        self.artifacts.get(vault_id, key_epoch, artifact_id)
    }

    fn status(
        &self,
        vault_id: &[u8; 16],
        key_epoch: u64,
        ids: &[ArtifactId],
    ) -> Result<Vec<ArtifactStatus>, TransportError> {
        self.artifacts.status(vault_id, key_epoch, ids)
    }
}

/// A recorder that notes every installed chain it is handed, and can refuse.
#[derive(Default)]
struct Recorder {
    seen: Mutex<Vec<(u64, u64)>>,
    refuse: Cell<bool>,
}

impl ChainRecorder for Recorder {
    fn record(&self, installed: &InstalledChain<'_>) -> Result<(), ChainRecordError> {
        if self.refuse.get() {
            return Err(ChainRecordError);
        }
        self.seen
            .lock()
            .unwrap()
            .push((installed.installed.key_epoch, installed.installed.position));
        Ok(())
    }
}

/// A recorder that settles the vault's attempts while the orchestrator is still inside `record`.
struct SettlingRecorder<'a> {
    worker: &'a DbWorker,
    promoted: Cell<usize>,
}

impl ChainRecorder for SettlingRecorder<'_> {
    fn record(&self, installed: &InstalledChain<'_>) -> Result<(), ChainRecordError> {
        let settled =
            resume_cutover(self.worker, &installed.accepted.state).map_err(|_| ChainRecordError)?;
        self.promoted.set(settled.promoted.len());
        Ok(())
    }
}

/// A chain that shows fixed commitments, as the persisted chain would.
struct FixedChain {
    vault_id: [u8; 16],
    epochs: BTreeMap<u64, ChainEpoch>,
}

impl ChainRead for FixedChain {
    fn vault_id(&self) -> [u8; 16] {
        self.vault_id
    }

    fn epoch_at(&self, key_epoch: u64) -> Result<ChainEpoch, ChainReadError> {
        Ok(self
            .epochs
            .get(&key_epoch)
            .copied()
            .unwrap_or(ChainEpoch::Absent))
    }
}

/// The shared fake behind a test-local wrapper: it can move the head just before an install, change
/// the install's answer, and it notes every epoch record sent. The fake itself decides everything.
struct Wrapped<'a> {
    inner: &'a FakeSnapshotService,
    /// The head another device moves the log to just before the next install, once.
    advance_head: Cell<Option<u64>>,
    alter: fn(&mut InstalledEpoch),
    epoch_records: RefCell<Vec<Vec<u8>>>,
}

impl<'a> Wrapped<'a> {
    fn new(inner: &'a FakeSnapshotService) -> Self {
        Self {
            inner,
            advance_head: Cell::new(None),
            alter: |_| {},
            epoch_records: RefCell::new(Vec::new()),
        }
    }

    /// The `key_commitment_ke` of every epoch record sent, in order.
    fn commitments(&self) -> Vec<[u8; 32]> {
        self.epoch_records
            .borrow()
            .iter()
            .map(|signed| {
                let record = SignedRecord::parse(signed, MAX_EPOCH_BODY).unwrap();
                EpochBody::decode(&record.body).unwrap().key_commitment_ke
            })
            .collect()
    }
}

impl SnapshotService for Wrapped<'_> {
    fn stage_snapshot(
        &self,
        vault_id: &[u8; 16],
        snapshot_id: &[u8; 16],
        container: &[u8],
    ) -> Result<StagedSnapshot, ServiceError> {
        self.inner.stage_snapshot(vault_id, snapshot_id, container)
    }

    fn stage_snapshot_closure(
        &self,
        vault_id: &[u8; 16],
        snapshot_id: &[u8; 16],
        sidecar: &[u8],
    ) -> Result<StagedClosure, ServiceError> {
        self.inner
            .stage_snapshot_closure(vault_id, snapshot_id, sidecar)
    }

    fn get_snapshot_closure(
        &self,
        vault_id: &[u8; 16],
        snapshot_id: &[u8; 16],
    ) -> Result<Vec<u8>, ServiceError> {
        self.inner.get_snapshot_closure(vault_id, snapshot_id)
    }

    fn publish_snapshot(
        &self,
        vault_id: &[u8; 16],
        snapshot_id: &[u8; 16],
        base_seq: u64,
        artifact_manifest: &[ArtifactId],
    ) -> Result<PublishedSnapshot, ServiceError> {
        self.inner
            .publish_snapshot(vault_id, snapshot_id, base_seq, artifact_manifest)
    }

    fn install_epoch(
        &self,
        vault_id: &[u8; 16],
        install: &EpochInstall<'_>,
    ) -> Result<InstalledEpoch, ServiceError> {
        self.epoch_records
            .borrow_mut()
            .push(install.epoch_record.to_vec());
        if let Some(head) = self.advance_head.take() {
            self.inner.advance_head_to(head);
        }
        let mut installed = self.inner.install_epoch(vault_id, install)?;
        (self.alter)(&mut installed);
        Ok(installed)
    }

    fn latest_snapshot(
        &self,
        vault_id: &[u8; 16],
    ) -> Result<Option<PublishedSnapshot>, ServiceError> {
        self.inner.latest_snapshot(vault_id)
    }

    fn log_head(&self, vault_id: &[u8; 16]) -> Result<u64, ServiceError> {
        self.inner.log_head(vault_id)
    }

    fn get_snapshot<'s>(
        &'s self,
        vault_id: &[u8; 16],
        snapshot_id: &[u8; 16],
    ) -> Result<Box<dyn Read + 's>, ServiceError> {
        self.inner.get_snapshot(vault_id, snapshot_id)
    }
}

/// How a test's vault differs from the usual one.
#[derive(Default)]
struct Setup {
    /// The position the base image is taken at.
    base_seq: i64,
    /// `(origin, first, last)` rows of the void ledger, written before the base image is taken.
    voids: &'static [(&'static str, u64, u64)],
    without_attachment: bool,
    /// Leave the epoch-1 live closure empty.
    without_closure: bool,
}

/// One device that has enabled Sync with an attachment in its genesis, a base image at position 0
/// and the epoch-1 live closure.
struct Device {
    _dir: tempfile::TempDir,
    worker: DbWorker,
    secrets: MockSecretStore,
    witness: MockWitness,
    snapshots: FakeSnapshotService,
    artifacts: artifacts::FakeService,
    recorder: Recorder,
}

impl Device {
    fn new() -> Self {
        Self::with(&Setup::default())
    }

    fn with(setup: &Setup) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let worker = DbWorker::open_with_raw_key(
            dir.path().join("vault.db"),
            vault_crypto::generate_dek().unwrap(),
        )
        .unwrap();
        if !setup.without_attachment {
            worker
                .import_attachment(PDF, Some("application/pdf"), None)
                .unwrap();
        }
        let device = Self {
            _dir: dir,
            worker,
            secrets: MockSecretStore::new(),
            witness: MockWitness::new(),
            snapshots: FakeSnapshotService::new(Credential::Account),
            artifacts: artifacts::FakeService::default(),
            recorder: Recorder::default(),
        };
        enable_sync(
            &device.worker,
            &device.secrets,
            &device.witness,
            &device.snapshots,
            &device.bridge(),
            &SyncStatus::Healthy,
            &DEVICE,
        )
        .unwrap();
        // Once a genesis is installed the account credential is not a device (protocol 2.4).
        device.snapshots.set_credential(Credential::Device);
        for &(origin, first, last) in setup.voids {
            device.insert_void(origin, first, last);
        }
        device.worker.initialize_base_image(setup.base_seq).unwrap();
        if !setup.without_attachment && !setup.without_closure {
            let live = device.epoch_one_entries();
            device.worker.seed_live_closure(1, &live).unwrap();
        }
        device
    }

    /// A row of the void ledger, with a void id made of the first skipped position.
    fn insert_void(&self, origin: &str, first: u64, last: u64) {
        self.worker
            .read_connection()
            .unwrap()
            .execute(
                "INSERT INTO sync_voids (ordinal, void_id, first, last, origin)
                 VALUES ((SELECT COALESCE(MAX(ordinal), 0) + 1 FROM sync_voids), ?1, ?2, ?3, ?4)",
                rusqlite::params![
                    [u8::try_from(first).unwrap(); 32].as_slice(),
                    i64::try_from(first).unwrap(),
                    i64::try_from(last).unwrap(),
                    origin,
                ],
            )
            .unwrap();
    }

    fn bridge(&self) -> Bridged<'_> {
        Bridged {
            artifacts: &self.artifacts,
            snapshots: &self.snapshots,
        }
    }

    fn vault_id(&self) -> [u8; 16] {
        *self.worker.vault_id().unwrap().as_bytes()
    }

    /// The live closure of the genesis epoch, from the mapping the genesis produced.
    fn epoch_one_entries(&self) -> Vec<LiveEntry> {
        let conn = self.worker.read_connection().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT sync_artifact_id, ciphertext_sha256, logical_id FROM sync_artifacts
                  WHERE key_epoch = 1 ORDER BY sync_artifact_id",
            )
            .unwrap();
        let live: Vec<LiveEntry> = stmt
            .query_map([], |r| {
                let id: Vec<u8> = r.get(0)?;
                let hash: Vec<u8> = r.get(1)?;
                let logical: Vec<u8> = r.get(2)?;
                Ok(LiveEntry {
                    id: ArtifactId::from_derived(id.try_into().unwrap()),
                    ciphertext_sha256: hash.try_into().unwrap(),
                    logical: LogicalRef::Attachment(logical.try_into().unwrap()),
                })
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(live.len(), 1, "the genesis produced the attachment");
        live
    }

    /// The verified chain of the genesis, as a device that holds nothing later would have it.
    fn genesis_chain(&self) -> VerifiedState {
        let vault_id = self.vault_id();
        let genesis = self
            .worker
            .write_sync_state(|tx| sync_genesis::load(tx))
            .unwrap()
            .unwrap();
        verify_chain(
            &vault_id,
            &[genesis.membership_record.as_slice()],
            &[genesis.epoch_record.as_slice()],
        )
        .unwrap()
    }

    fn run(&self, status: &SyncStatus, head: u64) -> Result<CutoverOutcome, CutoverError> {
        let chain = self.genesis_chain();
        self.run_with(&self.snapshots, &self.recorder, &chain, status, head)
    }

    fn run_with<Service: SnapshotService>(
        &self,
        service: &Service,
        recorder: &dyn ChainRecorder,
        chain: &VerifiedState,
        status: &SyncStatus,
        head: u64,
    ) -> Result<CutoverOutcome, CutoverError> {
        cutover_or_rotate(
            &self.worker,
            &self.secrets,
            &self.witness,
            service,
            &self.bridge(),
            recorder,
            &CutoverRequest {
                chain,
                status,
                device_id: DEVICE.device_id,
                revoke: None,
                head,
                tail: &[],
                issued_at: 1_700_000_100,
            },
        )
    }

    fn count(&self, sql: &str) -> i64 {
        self.worker
            .read_connection()
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }

    fn attempt_rows(&self) -> i64 {
        self.count("SELECT COUNT(*) FROM sync_cutover_artifacts")
    }

    fn mapping_rows(&self, epoch: u64) -> i64 {
        self.count(&format!(
            "SELECT COUNT(*) FROM sync_artifacts WHERE key_epoch = {epoch}"
        ))
    }

    fn has_epoch_key(&self, epoch: u64) -> bool {
        SyncKeyCustody::new(&self.secrets, self.vault_id())
            .has_epoch_key(epoch)
            .unwrap()
    }

    fn saved_files(&self) -> usize {
        match std::fs::read_dir(saved_snapshots_dir(self.worker.db_path())) {
            Ok(files) => files.map(Result::unwrap).count(),
            Err(error) if error.kind() == ErrorKind::NotFound => 0,
            Err(error) => panic!("the saved snapshot directory could not be read: {error}"),
        }
    }

    fn epoch_key(&self, chain: &VerifiedState, epoch: u64) -> EpochKey {
        SyncKeyCustody::new(&self.secrets, self.vault_id())
            .load_epoch_key(chain, epoch)
            .unwrap()
    }

    /// The newest published snapshot, opened under epoch 2's key and verified.
    fn published_snapshot(&self) -> Verified {
        let chain = self.service_chain();
        let key = self.epoch_key(&chain, 2);
        let published = *self.snapshots.published().last().unwrap();
        assert_eq!(published.key_epoch, 2);
        let mut container = Vec::new();
        self.snapshots
            .get_snapshot(&self.vault_id(), &published.snapshot_id)
            .unwrap()
            .read_to_end(&mut container)
            .unwrap();
        let plaintext = SnapshotOpener::new(&key, &chain)
            .open(&parse_container(&container).unwrap())
            .unwrap();
        verify(&plaintext).unwrap()
    }

    /// Nothing of a new epoch exists: the service holds the genesis the vault already had.
    fn assert_nothing_was_installed(&self) {
        assert_eq!(self.attempt_rows(), 0);
        assert!(!self.has_epoch_key(2));
        assert_eq!(self.service_chain().key_epoch(), 1);
        assert_eq!(self.snapshots.published().len(), 1, "only the genesis");
        assert!(self.recorder.seen.lock().unwrap().is_empty());
    }

    fn live_ids(&self, epoch: u64) -> Vec<ArtifactId> {
        entries(&self.worker.read_connection().unwrap(), epoch)
            .unwrap()
            .into_iter()
            .map(|entry| entry.id)
            .collect()
    }

    /// The chain a device would fetch from the service after an install.
    fn service_chain(&self) -> VerifiedState {
        let (memberships, epochs) = self.snapshots.chain_records().unwrap();
        let memberships: Vec<&[u8]> = memberships.iter().map(Vec::as_slice).collect();
        let epochs: Vec<&[u8]> = epochs.iter().map(Vec::as_slice).collect();
        verify_chain(&self.vault_id(), &memberships, &epochs).unwrap()
    }
}

/// Install happens at the third service call of an attempt: `log_head`, `stage_snapshot`,
/// `install_epoch` (a closure this small is never staged separately).
fn script_install(device: &Device, fault: Fault) {
    device.snapshots.script(Fault::Pass);
    device.snapshots.script(Fault::Pass);
    device.snapshots.script(fault);
}

#[test]
fn a_rotation_installs_the_epoch_promotes_its_attempt_and_records_the_chain() {
    let device = Device::new();
    let before = device.live_ids(1);

    let outcome = device.run(&SyncStatus::Healthy, 0).unwrap();

    assert_eq!(
        outcome,
        CutoverOutcome::Installed {
            key_epoch: 2,
            position: 0,
            closure: 1
        }
    );
    // The service holds the epoch and the snapshot sealed under it, at the head.
    let published = device.snapshots.published();
    assert_eq!(published.last().unwrap().key_epoch, 2);
    assert_eq!(published.last().unwrap().base_seq, 0);
    // The attempt's rows were promoted into the mapping and the live closure is the new epoch's.
    assert_eq!(device.attempt_rows(), 0, "nothing is left of the attempt");
    assert_eq!(device.mapping_rows(2), 1);
    let after = device.live_ids(2);
    assert_eq!(after.len(), 1);
    assert_ne!(after, before, "the artifact was re-addressed");
    assert!(
        device.live_ids(1).is_empty(),
        "the old epoch's rows are gone"
    );
    // K_2 is in custody and the chain was recorded; the saved container was dropped.
    assert!(device.has_epoch_key(2));
    assert_eq!(*device.recorder.seen.lock().unwrap(), vec![(2, 0)]);
    assert_eq!(device.saved_files(), 0);
    // The chain the service holds extends the genesis by the epoch record, and the promoted row's
    // address is the one the snapshot names.
    assert_eq!(device.service_chain().key_epoch(), 2);
}

#[test]
fn a_stopped_or_halted_replica_is_refused_before_anything_with_the_operator_order() {
    let device = Device::new();
    let calls = device.snapshots.calls().len();
    let halted = SyncStatus::Halted(HaltEvidence::Fork {
        version: 2,
        accepted: [1; 32],
        conflicting: [2; 32],
    });
    let error = device.run(&halted, 0).unwrap_err();
    assert!(matches!(error, CutoverError::Halted), "{error:?}");
    assert!(error.to_string().contains("the void comes first"));

    let stopped = SyncStatus::EnvelopeInvalid(InvalidEnvelope {
        seq: 9,
        envelope_digest: [3; 32],
        command_id: [4; 16],
        device_id: [0xb1; 16],
        device_key_fingerprint: vault_crypto::sync_keys::DeviceKeys::generate()
            .unwrap()
            .public()
            .fingerprint,
        reason: StopReason::Apply(ApplyFailureCode::new(1).unwrap()),
    });
    let error = device.run(&stopped, 0).unwrap_err();
    assert!(matches!(error, CutoverError::Stopped), "{error:?}");

    assert_eq!(device.snapshots.calls().len(), calls, "no request was made");
    assert_eq!(device.attempt_rows(), 0);
    assert!(!device.has_epoch_key(2));
}

#[test]
fn a_device_behind_the_service_head_pulls_first_and_makes_nothing() {
    let device = Device::new();
    device.snapshots.advance_head_to(5);

    let error = device.run(&SyncStatus::Healthy, 0).unwrap_err();

    assert!(
        matches!(
            error,
            CutoverError::NotAtHead {
                local: 0,
                service: 5
            }
        ),
        "{error:?}"
    );
    assert_eq!(device.attempt_rows(), 0);
    assert!(
        !device.artifacts.put_epochs.borrow().contains(&2),
        "nothing was put at the new epoch"
    );
}

#[test]
fn a_lost_compare_and_swap_discards_the_attempt_and_the_retry_installs_with_a_fresh_key() {
    let device = Device::new();
    // Another device's push lands between this device's head check and its compare-and-swap.
    let service = Wrapped::new(&device.snapshots);
    service.advance_head.set(Some(7));
    let chain = device.genesis_chain();

    let outcome = device
        .run_with(&service, &device.recorder, &chain, &SyncStatus::Healthy, 0)
        .unwrap();

    assert_eq!(outcome, CutoverOutcome::HeadMoved { service_head: 7 });
    assert_eq!(device.attempt_rows(), 0, "the attempt's rows are gone");
    assert_eq!(device.mapping_rows(2), 0);
    assert!(
        !device.has_epoch_key(2),
        "the lost attempt's key never reached custody"
    );
    assert_eq!(device.saved_files(), 0, "its saved container is dropped");
    assert!(device.recorder.seen.lock().unwrap().is_empty());
    assert_eq!(device.snapshots.published().len(), 1, "only the genesis");

    // A device is enrolled before the retry, so the recipients change too.
    const JOINED: [u8; 16] = [0xb2; 16];
    let joiner = enroll_second_device(&device, JOINED);
    // The device pulls to the new head (here its base advances to it) and tries again with the
    // chain as it then stands. The retry is a fresh attempt under a fresh key.
    let chain = device.service_chain();
    device.worker.advance_base_image(7).unwrap();
    let retry = device
        .run_with(&service, &device.recorder, &chain, &SyncStatus::Healthy, 7)
        .unwrap();
    assert!(matches!(
        retry,
        CutoverOutcome::Installed {
            key_epoch: 2,
            position: 7,
            ..
        }
    ));
    assert!(device.has_epoch_key(2));
    let sent = service.commitments();
    assert_eq!(sent.len(), 2);
    assert_ne!(sent[0], sent[1], "the lost attempt's key is never reused");
    assert_eq!(
        device.service_chain().epoch_key_commitment(2),
        Some(sent[1])
    );
    let records = service.epoch_records.borrow();
    let recipients = |signed: &[u8]| -> BTreeSet<[u8; 16]> {
        let record = SignedRecord::parse(signed, MAX_EPOCH_BODY).unwrap();
        let body = EpochBody::decode(&record.body).unwrap();
        body.recipients.iter().map(|r| r.device_id).collect()
    };
    assert_eq!(recipients(&records[0]), BTreeSet::from([DEVICE.device_id]));
    assert_eq!(
        recipients(&records[1]),
        BTreeSet::from([DEVICE.device_id, JOINED])
    );
    let joined = accept_records(&chain, &[], &[records[1].as_slice()], &joiner).unwrap();
    assert_eq!(joined.installs.len(), 1, "the new device holds K_2");
    assert_eq!(joined.installs[0].epoch_key.commitment(), sent[1]);
}

/// Condition (b), first crash test: the service accepted the epoch and the answer was lost. The
/// attempt's rows are still pending, and reopening against the chain the service now holds promotes
/// them, so the device ends in the state an answered install would have left.
#[test]
fn a_crash_after_the_service_accepted_the_epoch_resumes_by_promoting_the_attempt_the_chain_shows() {
    let device = Device::new();
    script_install(&device, Fault::LoseResponse);

    let error = device.run(&SyncStatus::Healthy, 0).unwrap_err();

    assert!(
        matches!(error, CutoverError::Publish(_)),
        "the answer was lost: {error:?}"
    );
    assert_eq!(
        device.attempt_rows(),
        1,
        "the attempt is left for the chain to settle"
    );
    assert_eq!(
        device.mapping_rows(2),
        0,
        "nothing was promoted from memory"
    );
    assert!(device.recorder.seen.lock().unwrap().is_empty());

    // Reopen: the chain this device fetches shows the installed commitment at epoch 2.
    let chain = device.service_chain();
    let settled = resume_cutover(&device.worker, &chain).unwrap();

    assert_eq!(settled.promoted.len(), 1);
    assert!(settled.discarded.is_empty() && settled.pending.is_empty());
    assert_eq!(device.attempt_rows(), 0);
    assert_eq!(device.mapping_rows(2), 1);
    assert_eq!(device.live_ids(2).len(), 1);
    // A second open does nothing: the settlement is idempotent.
    let again = resume_cutover(&device.worker, &chain).unwrap();
    assert!(again.promoted.is_empty() && again.discarded.is_empty() && again.pending.is_empty());
}

/// Condition (b), second crash test: another commitment won epoch 2. Reopening against a chain that
/// shows it deletes the attempt (and only because the chain shows it), and a chain that shows nothing
/// at the epoch deletes nothing.
#[test]
fn an_attempt_the_chain_shows_another_commitment_against_is_deleted_and_one_it_does_not_show_is_kept(
) {
    let device = Device::new();
    // The answer to the install is refused as unreachable and the service did nothing: the attempt's
    // rows are pending.
    script_install(&device, Fault::Refuse(ServiceError::Unavailable));
    let error = device.run(&SyncStatus::Healthy, 0).unwrap_err();
    assert!(matches!(error, CutoverError::Publish(_)), "{error:?}");
    assert_eq!(device.attempt_rows(), 1);
    let attempt = device.worker.cutover_attempts().unwrap();
    assert_eq!(attempt.len(), 1);
    let (commitment, epoch) = attempt[0];
    assert_eq!(epoch, 2);

    // A chain that does not show epoch 2 yet: nothing is deleted blindly.
    let silent = FixedChain {
        vault_id: device.vault_id(),
        epochs: BTreeMap::new(),
    };
    let settled = resume_cutover(&device.worker, &silent).unwrap();
    assert_eq!(settled.pending, vec![(commitment, 2)]);
    assert_eq!(device.attempt_rows(), 1);

    // A chain that shows a different commitment at epoch 2: the attempt lost, and its rows go.
    let mut other = [0x5a; 32];
    other[0] ^= commitment[0];
    let lost = FixedChain {
        vault_id: device.vault_id(),
        epochs: BTreeMap::from([(2, ChainEpoch::Installed(other))]),
    };
    let settled = resume_cutover(&device.worker, &lost).unwrap();
    assert_eq!(settled.discarded, vec![(commitment, 2)]);
    assert_eq!(device.attempt_rows(), 0);
    assert_eq!(device.mapping_rows(2), 0, "nothing was promoted");
}

/// Condition (c): an attempt the chain has not settled survives a retry's start, and the retry's own
/// install deletes it (one record per epoch, so every other attempt at the epoch has lost).
#[test]
fn a_superseded_attempt_is_deleted_when_the_fresh_key_retry_installs() {
    let device = Device::new();
    script_install(&device, Fault::Refuse(ServiceError::Unavailable));
    device.run(&SyncStatus::Healthy, 0).unwrap_err();
    let first = device.worker.cutover_attempts().unwrap()[0].0;
    assert_eq!(device.attempt_rows(), 1);

    let retry = device.run(&SyncStatus::Healthy, 0).unwrap();

    assert!(matches!(retry, CutoverOutcome::Installed { .. }));
    assert_eq!(device.attempt_rows(), 0, "both attempts' rows are gone");
    let installed = device.service_chain().epoch_key_commitment(2).unwrap();
    assert_ne!(
        installed, first,
        "the first attempt is not the installed one"
    );
    assert_eq!(
        device.mapping_rows(2),
        1,
        "only the installed attempt's rows were promoted"
    );
}

#[test]
fn a_recorder_that_refuses_leaves_the_install_to_be_settled_by_the_chain() {
    let device = Device::new();
    device.recorder.refuse.set(true);

    let error = device.run(&SyncStatus::Healthy, 0).unwrap_err();

    assert!(matches!(error, CutoverError::Chain), "{error:?}");
    // The service installed it; the device holds K_2 and the attempt's rows are pending, and the
    // chain, once recorded elsewhere, settles them.
    assert!(device.has_epoch_key(2));
    assert_eq!(device.attempt_rows(), 1);
    let settled = resume_cutover(&device.worker, &device.service_chain()).unwrap();
    assert_eq!(settled.promoted.len(), 1);
    assert_eq!(device.mapping_rows(2), 1);
}

/// Add a second device to the service's chain, as an enrollment would: this device signs its `add`
/// and seals the epoch-1 key to it in the `grant`. Answers the new device's keys.
fn enroll_second_device(
    device: &Device,
    device_id: [u8; 16],
) -> vault_crypto::sync_keys::DeviceKeys {
    let chain = device.genesis_chain();
    let custody = SyncKeyCustody::new(&device.secrets, device.vault_id());
    let founder = custody.load_device_keys().unwrap();
    let joiner = vault_crypto::sync_keys::DeviceKeys::generate().unwrap();
    let public = joiner.public();
    let add = sign_membership(
        &founder,
        &MembershipBody {
            suite_id: SUITE_ID,
            kem_id: KEM_ID,
            vault_id: device.vault_id(),
            version: chain.head_version() + 1,
            prev_id: chain.head_id(),
            action: Action::Add,
            signer_fingerprint: founder.public().fingerprint,
            device_id,
            ed25519_pk: public.ed25519_pk,
            kem_public_key: public.kem_public_key,
            issued_at: 1_700_000_050,
        },
    )
    .unwrap();
    let grant = seal_epoch_record(&SealSpec {
        reason: Reason::Grant,
        membership_head: SignedRecord::parse(&add, MAX_EPOCH_BODY).unwrap().id(),
        prev_epoch_id: chain.epoch_head_id(),
        sealer: &founder,
        epoch_key: &custody.load_epoch_key(&chain, 1).unwrap(),
        tag_secret: &custody.load_tag_secret(&chain).unwrap(),
        recipients: &[RecipientKeys { device_id, public }],
    })
    .unwrap();
    let accepted = accept_records(&chain, &[&add], &[&grant], &joiner).unwrap();
    assert_eq!(accepted.installs.len(), 1, "the new device holds K_1");
    device
        .snapshots
        .add_device(&device.vault_id(), add, grant)
        .unwrap();
    joiner
}

/// A revocation cutover: the named device is revoked and the new epoch is sealed to the other one.
#[test]
fn a_cutover_revokes_a_device_and_seals_the_new_epoch_to_the_remaining_member() {
    const REVOKED: [u8; 16] = [0xb1; 16];
    let device = Device::new();
    let revoked = enroll_second_device(&device, REVOKED);
    let chain = device.service_chain();
    assert_eq!(chain.authorized().count(), 2);

    let outcome = cutover_or_rotate(
        &device.worker,
        &device.secrets,
        &device.witness,
        &device.snapshots,
        &device.bridge(),
        &device.recorder,
        &CutoverRequest {
            chain: &chain,
            status: &SyncStatus::Healthy,
            device_id: DEVICE.device_id,
            revoke: Some(RevokeTarget { device_id: REVOKED }),
            head: 0,
            tail: &[],
            issued_at: 1_700_000_100,
        },
    )
    .unwrap();

    assert!(matches!(
        outcome,
        CutoverOutcome::Installed { key_epoch: 2, .. }
    ));
    let after = device.service_chain();
    assert_eq!(after.key_epoch(), 2);
    assert_ne!(
        after.head_id(),
        chain.head_id(),
        "the membership head moved"
    );
    let remaining: Vec<[u8; 16]> = after.authorized().map(|m| m.device_id).collect();
    assert_eq!(remaining, vec![DEVICE.device_id]);

    let (memberships, epochs) = device.snapshots.chain_records().unwrap();
    let revoke = memberships.last().unwrap().as_slice();
    let body =
        MembershipBody::decode(&SignedRecord::parse(revoke, MAX_EPOCH_BODY).unwrap().body).unwrap();
    assert!(matches!(body.action, Action::Revoke));
    assert_eq!(body.device_id, REVOKED);
    // The epoch-2 record lists the remaining member only, so the revoked keys get nothing from it.
    let epoch = epochs.last().unwrap().as_slice();
    let denied = accept_records(&chain, &[revoke], &[epoch], &revoked).unwrap();
    assert!(denied.installs.is_empty() && denied.tag_secret.is_none());
    let sealed_to = EpochBody::decode(&SignedRecord::parse(epoch, MAX_EPOCH_BODY).unwrap().body)
        .unwrap()
        .recipients;
    assert_eq!(sealed_to.len(), 1);
    assert_eq!(sealed_to[0].device_id, DEVICE.device_id);
    assert!(device.has_epoch_key(2));
}

/// R1: the snapshot of a rotation records every void of the ledger, so a replica bootstrapped from it
/// skips what this vault skips.
#[test]
fn the_cutover_snapshot_records_the_whole_void_ledger_at_the_head() {
    let device = Device::with(&Setup {
        base_seq: 5,
        voids: &[("seeded", 2, 2), ("honored", 4, 4)],
        ..Setup::default()
    });
    device.snapshots.advance_head_to(5);

    let outcome = device.run(&SyncStatus::Healthy, 5).unwrap();

    assert!(matches!(
        outcome,
        CutoverOutcome::Installed { position: 5, .. }
    ));
    let snapshot = device.published_snapshot();
    assert_eq!(
        snapshot.manifest.recorded_voids().unwrap(),
        vec![
            RecordedVoid {
                void_id: [2; 32],
                first: 2,
                last: 2
            },
            RecordedVoid {
                void_id: [4; 32],
                first: 4,
                last: 4
            },
        ]
    );
    let replica = tempfile::tempdir().unwrap();
    let key = device.epoch_key(&device.service_chain(), 2);
    let bridge = device.bridge();
    let version = EngineVersion::new(db_worker::ENGINE_VERSION).unwrap();
    let born = bootstrap_replica(
        &replica.path().join("replica.vault"),
        &std::sync::Arc::new(vault_crypto::generate_dek().unwrap()),
        &ReplicaSource {
            vault_id: device.vault_id(),
            root: 5,
            snapshot: &snapshot,
            engine_version: &version,
            own_engine_version: &version,
            held_voids: &[],
            closure: Some(ClosureSource {
                transport: &bridge,
                key: &key,
            }),
        },
    )
    .unwrap();
    assert_eq!(born.voids_seeded, 2);
}

/// R1: a void the base image does not reach is refused before a key, a counter or a request.
#[test]
fn a_void_honored_after_the_base_refuses_the_cutover_before_anything_is_made() {
    let device = Device::with(&Setup {
        base_seq: 5,
        ..Setup::default()
    });
    device.insert_void("honored", 7, 7);
    device.snapshots.advance_head_to(9);

    let error = device.run(&SyncStatus::Healthy, 9).unwrap_err();

    assert!(
        matches!(
            error,
            CutoverError::VoidAfterBase {
                base_seq: 5,
                last: 7
            }
        ),
        "{error:?}"
    );
    assert!(!device.artifacts.put_epochs.borrow().contains(&2));
    device.assert_nothing_was_installed();
}

#[test]
fn a_vault_with_no_voids_publishes_an_empty_void_list() {
    let device = Device::new();

    device.run(&SyncStatus::Healthy, 0).unwrap();

    assert!(device
        .published_snapshot()
        .manifest
        .recorded_voids()
        .unwrap()
        .is_empty());
}

/// R2: the state holds an attachment the closure does not name, so publishing would leave a hole.
#[test]
fn a_live_closure_missing_an_attachment_the_state_holds_is_refused_and_nothing_is_staged() {
    let device = Device::with(&Setup {
        without_closure: true,
        ..Setup::default()
    });

    let error = device.run(&SyncStatus::Healthy, 0).unwrap_err();

    assert!(
        matches!(
            error,
            CutoverError::Source(CutoverSourceError::ClosureNotAtHead {
                missing: 1,
                unexpected: 0
            })
        ),
        "{error:?}"
    );
    assert!(
        device.live_ids(1).is_empty(),
        "the live closure is as it was"
    );
    device.assert_nothing_was_installed();
}

/// R2: the closure names an attachment the state at the head does not hold.
#[test]
fn a_live_closure_naming_an_attachment_the_state_does_not_hold_is_refused() {
    const OTHER: [u8; 16] = [0x61; 16];
    let device = Device::with(&Setup {
        without_closure: true,
        ..Setup::default()
    });
    let key = device.epoch_key(&device.genesis_chain(), 1);
    let id = first_artifact_id(&key, &[0x51; 32]);
    let metadata = format!(
        r#"{{"attachment_id":"{}","mime_type":"application/pdf"}}"#,
        artifacts::hyphenated(&OTHER)
    );
    let published = publish(
        &device.bridge(),
        &key,
        &TransportPlaintext {
            artifact_id: id,
            kind: ArtifactKind::Attachment,
            logical_metadata: metadata.as_bytes(),
            blob: PDF,
        },
        Fixity::First,
    )
    .unwrap();
    let mut live = device.epoch_one_entries();
    live.push(LiveEntry {
        id,
        ciphertext_sha256: published.receipt.ciphertext_sha256,
        logical: LogicalRef::Attachment(OTHER),
    });
    live.sort_by_key(|entry| *entry.id.as_bytes());
    device.worker.seed_live_closure(1, &live).unwrap();
    let before = device.live_ids(1);

    let error = device.run(&SyncStatus::Healthy, 0).unwrap_err();

    assert!(
        matches!(
            error,
            CutoverError::Source(CutoverSourceError::ClosureNotAtHead {
                missing: 0,
                unexpected: 1
            })
        ),
        "{error:?}"
    );
    assert_eq!(device.live_ids(1), before);
    device.assert_nothing_was_installed();
}

/// R2: the live closure labels artifact B as attachment A, which the state holds. The check judges
/// what B binds, which is what promotion would name, never the label.
#[test]
fn a_live_entry_labelled_as_another_attachment_is_refused_and_nothing_is_staged() {
    const OTHER: [u8; 16] = [0x61; 16];
    let device = Device::with(&Setup {
        without_closure: true,
        ..Setup::default()
    });
    let key = device.epoch_key(&device.genesis_chain(), 1);
    let id = first_artifact_id(&key, &[0x51; 32]);
    let metadata = format!(
        r#"{{"attachment_id":"{}","mime_type":"application/pdf"}}"#,
        artifacts::hyphenated(&OTHER)
    );
    let published = publish(
        &device.bridge(),
        &key,
        &TransportPlaintext {
            artifact_id: id,
            kind: ArtifactKind::Attachment,
            logical_metadata: metadata.as_bytes(),
            blob: PDF,
        },
        Fixity::First,
    )
    .unwrap();
    let mislabelled = LiveEntry {
        id,
        ciphertext_sha256: published.receipt.ciphertext_sha256,
        logical: device.epoch_one_entries()[0].logical,
    };
    device.worker.seed_live_closure(1, &[mislabelled]).unwrap();
    let live = || entries(&device.worker.read_connection().unwrap(), 1).unwrap();
    let before = live();
    let fetches = device.artifacts.gets.get();
    let calls = device.snapshots.calls().len();

    let error = device.run(&SyncStatus::Healthy, 0).unwrap_err();

    assert!(
        matches!(
            error,
            CutoverError::Source(CutoverSourceError::ClosureNotAtHead {
                missing: 1,
                unexpected: 1
            })
        ),
        "{error:?}"
    );
    assert!(device.artifacts.gets.get() > fetches, "B was fetched");
    assert_eq!(
        device.snapshots.calls().len(),
        calls + 1,
        "only the head was asked for: nothing was staged or installed"
    );
    assert_eq!(live(), before);
    assert!(device.has_epoch_key(1));
    device.assert_nothing_was_installed();
}

#[test]
fn an_empty_closure_over_a_vault_with_no_attachments_installs() {
    let device = Device::with(&Setup {
        without_attachment: true,
        ..Setup::default()
    });

    let outcome = device.run(&SyncStatus::Healthy, 0).unwrap();

    assert_eq!(
        outcome,
        CutoverOutcome::Installed {
            key_epoch: 2,
            position: 0,
            closure: 0
        }
    );
}

/// R3: a second settlement of the same attempt, made before the orchestrator's own, changes nothing.
#[test]
fn a_recorder_that_settles_inside_record_does_not_empty_the_installed_closure() {
    let device = Device::new();
    let recorder = SettlingRecorder {
        worker: &device.worker,
        promoted: Cell::new(0),
    };
    let chain = device.genesis_chain();

    let outcome = device
        .run_with(
            &device.snapshots,
            &recorder,
            &chain,
            &SyncStatus::Healthy,
            0,
        )
        .unwrap();

    assert_eq!(recorder.promoted.get(), 1, "the recorder settled it first");
    assert!(matches!(
        outcome,
        CutoverOutcome::Installed { closure: 1, .. }
    ));
    assert_eq!(device.live_ids(2).len(), 1);
}

/// R3: an install settles the other attempts at its own epoch and no other epoch's.
#[test]
fn an_install_deletes_only_the_other_attempts_at_its_own_epoch() {
    let device = Device::new();
    let later = [0x3c; 32];
    // An attempt at a later epoch, written directly: the orchestrator cannot make one from here.
    record_attempt_row(
        &device.worker.read_connection().unwrap(),
        &later,
        3,
        &AttemptRow {
            artifact_id: ArtifactId::from_derived([0x3d; 32]),
            ciphertext_sha256: [0x3e; 32],
            kind: MappedKind::Attachment,
            logical_id: [0x3f; 16],
            descriptor: Descriptor {
                transport_plaintext_sha256: [0x40; 32],
                logical_metadata: b"{}".to_vec(),
            },
            receipt_at: None,
        },
    )
    .unwrap();

    device.run(&SyncStatus::Healthy, 0).unwrap();

    assert_eq!(device.worker.cutover_attempts().unwrap(), vec![(later, 3)]);
}

/// R4: another vault's chain shows another commitment at the epoch, and must not discard anything.
#[test]
fn a_chain_of_another_vault_settles_nothing() {
    let device = Device::new();
    script_install(&device, Fault::LoseResponse);
    device.run(&SyncStatus::Healthy, 0).unwrap_err();
    let other = Device::new();
    other.run(&SyncStatus::Healthy, 0).unwrap();
    assert_ne!(device.vault_id(), other.vault_id());
    let pending = device.worker.cutover_attempts().unwrap();

    let error = resume_cutover(&device.worker, &other.service_chain()).unwrap_err();

    assert!(matches!(error, CutoverError::WrongVault), "{error:?}");
    assert_eq!(device.worker.cutover_attempts().unwrap(), pending);
    assert_eq!(device.attempt_rows(), 1);
    assert_eq!(device.mapping_rows(2), 0);
}

#[test]
fn a_cutover_given_another_vaults_chain_is_refused_before_anything() {
    let device = Device::new();
    script_install(&device, Fault::Refuse(ServiceError::Unavailable));
    device.run(&SyncStatus::Healthy, 0).unwrap_err();
    let other = Device::new();
    other.run(&SyncStatus::Healthy, 0).unwrap();
    let pending = device.worker.cutover_attempts().unwrap();
    let calls = device.snapshots.calls().len();
    let puts = device.artifacts.put_epochs.borrow().len();

    let error = device
        .run_with(
            &device.snapshots,
            &device.recorder,
            &other.service_chain(),
            &SyncStatus::Healthy,
            0,
        )
        .unwrap_err();

    assert!(matches!(error, CutoverError::WrongVault), "{error:?}");
    assert_eq!(device.snapshots.calls().len(), calls, "no request was made");
    assert_eq!(device.artifacts.put_epochs.borrow().len(), puts);
    assert_eq!(device.worker.cutover_attempts().unwrap(), pending);
    assert!(!device.has_epoch_key(2));
}

/// The device's own run against a service whose install answer `alter` changes.
fn run_with_answer(
    device: &Device,
    alter: fn(&mut InstalledEpoch),
) -> Result<CutoverOutcome, CutoverError> {
    let mut service = Wrapped::new(&device.snapshots);
    service.alter = alter;
    let chain = device.genesis_chain();
    device.run_with(&service, &device.recorder, &chain, &SyncStatus::Healthy, 0)
}

/// What an answer that is not accepted leaves: the service installed, this device did nothing.
fn assert_answer_not_accepted(device: &Device) {
    assert!(!device.has_epoch_key(2));
    assert!(device.recorder.seen.lock().unwrap().is_empty());
    assert_eq!(device.attempt_rows(), 1);
    assert_eq!(device.mapping_rows(2), 0);
}

#[test]
fn an_install_answer_with_another_membership_head_is_not_accepted() {
    let device = Device::new();

    let error = run_with_answer(&device, |answer| answer.membership_head[0] ^= 1).unwrap_err();

    assert!(
        matches!(error, CutoverError::InstalledMismatch),
        "{error:?}"
    );
    assert_answer_not_accepted(&device);
}

#[test]
fn an_install_answer_with_another_record_id_epoch_or_position_is_not_accepted() {
    let device = Device::new();
    let error = run_with_answer(&device, |answer| answer.epoch_record_id[0] ^= 1).unwrap_err();
    assert!(
        matches!(error, CutoverError::InstalledMismatch),
        "{error:?}"
    );
    assert_answer_not_accepted(&device);

    let device = Device::new();
    let error = run_with_answer(&device, |answer| answer.key_epoch += 1).unwrap_err();
    assert!(
        matches!(error, CutoverError::InstalledMismatch),
        "{error:?}"
    );
    assert_answer_not_accepted(&device);

    let device = Device::new();
    let error = run_with_answer(&device, |answer| answer.position += 1).unwrap_err();
    assert!(matches!(error, CutoverError::Position(_)), "{error:?}");
    assert_answer_not_accepted(&device);
}

/// The answer was lost: the chain's owner fetches the service chain, accepts it and installs custody,
/// and the settlement then promotes the attempt.
#[test]
fn a_lost_answer_is_settled_once_the_chain_owner_has_installed_custody() {
    let device = Device::new();
    script_install(&device, Fault::LoseResponse);
    device.run(&SyncStatus::Healthy, 0).unwrap_err();
    let (commitment, epoch) = device.worker.cutover_attempts().unwrap()[0];
    let sent: Vec<ArtifactId> =
        attempt_rows(&device.worker.read_connection().unwrap(), &commitment)
            .unwrap()
            .into_iter()
            .map(|row| row.artifact_id)
            .collect();
    assert!(!device.has_epoch_key(2));

    let (_, epochs) = device.snapshots.chain_records().unwrap();
    let custody = SyncKeyCustody::new(&device.secrets, device.vault_id());
    let accepted = accept_records(
        &device.genesis_chain(),
        &[],
        &[epochs.last().unwrap().as_slice()],
        &custody.load_device_keys().unwrap(),
    )
    .unwrap();
    custody.install(&accepted).unwrap();
    let settled = resume_cutover(&device.worker, &accepted.state).unwrap();

    assert_eq!(settled.promoted, vec![(commitment, epoch)]);
    assert!(device.has_epoch_key(2));
    assert_eq!(device.live_ids(2), sent);
    assert_eq!(device.attempt_rows(), 0);
}
