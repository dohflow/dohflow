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

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::Mutex;

use db_worker::base_image::saved_snapshots_dir;
use db_worker::sync_cutover::{
    cutover_or_rotate, resume_cutover, ChainEpoch, ChainRead, ChainReadError, ChainRecordError,
    ChainRecorder, CutoverError, CutoverOutcome, CutoverRequest, InstalledChain,
};
use db_worker::sync_enable::{enable_sync, EnablingDevice};
use db_worker::sync_genesis;
use db_worker::sync_live_closure::{entries, LiveEntry};
use db_worker::DbWorker;
use platform_mock::{MockSecretStore, MockWitness};
use snapshot_service::{Credential, FakeSnapshotService, Fault};
use sync_core::artifact::{ArtifactId, ArtifactReceipt};
use sync_core::artifact_closure::LogicalRef;
use sync_core::artifact_transport::{ArtifactStatus, ArtifactTransport, TransportError};
use sync_core::membership::{verify_chain, VerifiedState};
use sync_core::snapshot_service::ServiceError;
use sync_core::status::{ApplyFailureCode, HaltEvidence, InvalidEnvelope, StopReason, SyncStatus};
use vault_crypto::sync_custody::SyncKeyCustody;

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

/// A chain that shows fixed commitments, as the persisted chain would.
struct FixedChain(BTreeMap<u64, ChainEpoch>);

impl ChainRead for FixedChain {
    fn epoch_at(&self, key_epoch: u64) -> Result<ChainEpoch, ChainReadError> {
        Ok(self
            .0
            .get(&key_epoch)
            .copied()
            .unwrap_or(ChainEpoch::Absent))
    }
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
        let dir = tempfile::tempdir().unwrap();
        let worker = DbWorker::open_with_raw_key(
            dir.path().join("vault.db"),
            vault_crypto::generate_dek().unwrap(),
        )
        .unwrap();
        worker
            .import_attachment(PDF, Some("application/pdf"), None)
            .unwrap();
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
        device.worker.initialize_base_image(0).unwrap();
        device.seed_epoch_one_closure();
        device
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
    fn seed_epoch_one_closure(&self) {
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
        drop(stmt);
        drop(conn);
        assert_eq!(live.len(), 1, "the genesis produced the attachment");
        self.worker.seed_live_closure(1, &live).unwrap();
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
        cutover_or_rotate(
            &self.worker,
            &self.secrets,
            &self.witness,
            &self.snapshots,
            &self.bridge(),
            &self.recorder,
            &CutoverRequest {
                chain: &chain,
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
        std::fs::read_dir(saved_snapshots_dir(self.worker.db_path()))
            .map(|files| files.count())
            .unwrap_or(0)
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
    script_install(
        &device,
        Fault::Refuse(ServiceError::HeadMismatch { head: 7 }),
    );

    let outcome = device.run(&SyncStatus::Healthy, 0).unwrap();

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

    // The retry (the scripted fault is spent) is a fresh attempt under a fresh key.
    let retry = device.run(&SyncStatus::Healthy, 0).unwrap();
    assert!(matches!(
        retry,
        CutoverOutcome::Installed { key_epoch: 2, .. }
    ));
    assert!(device.has_epoch_key(2));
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
    let silent = FixedChain(BTreeMap::new());
    let settled = resume_cutover(&device.worker, &silent).unwrap();
    assert_eq!(settled.pending, vec![(commitment, 2)]);
    assert_eq!(device.attempt_rows(), 1);

    // A chain that shows a different commitment at epoch 2: the attempt lost, and its rows go.
    let mut other = [0x5a; 32];
    other[0] ^= commitment[0];
    let lost = FixedChain(BTreeMap::from([(2, ChainEpoch::Installed(other))]));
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
    assert!(device
        .worker
        .cutover_attempts()
        .unwrap()
        .iter()
        .all(|(commitment, _)| commitment != &first));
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
