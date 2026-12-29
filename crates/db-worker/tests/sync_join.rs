//! Joining from the service's retained snapshot, using the existing snapshot-service fixture.
//! Every input is fictional; the stores, the witness and the service are test doubles.

#![allow(dead_code)] // Shared fixtures expose helpers this suite does not need.

#[path = "support/artifacts.rs"]
mod artifacts;
mod common;
#[path = "../../vault-crypto/tests/common/snapshot_service.rs"]
mod snapshot_service;

use std::io::{Cursor, Read};
use std::path::PathBuf;
use std::sync::Arc;

use core_ledger::{AccountId, TransactionId};
use core_money::{Currency, Money};
use db_worker::logical_export::{export_genesis_plaintext, ExportInput};
use db_worker::payload::PAYLOAD_SCHEMA_VERSION;
use db_worker::snapshot_install::InstallError;
use db_worker::sync_bootstrap::{BootstrapError, SyncPosition};
use db_worker::sync_enable::{enable_sync, EnableOutcome, EnablingDevice};
use db_worker::sync_genesis::{self, PersistedGenesis};
use db_worker::sync_genesis_gap::{build_genesis_image, fetch_genesis, GenesisProof};
use db_worker::sync_join::{fetch_root, join_replica, FetchedRoot, RootError};
use db_worker::sync_register::SqliteRegisterStore;
use db_worker::{DbWorker, WriteCommand, ENGINE_VERSION};
use platform_mock::{MockSecretStore, MockWitness};
use platform_traits::CounterContext;
use snapshot_service::{Credential, FakeSnapshotService, Fault};
use sync_core::artifact::ArtifactId;
use sync_core::envelope::BoundArtifact;
use sync_core::header::OBJECT_SNAPSHOT;
use sync_core::membership::{verify_chain, VerifiedState};
use sync_core::snapshot::{verify, TableEntry};
use sync_core::snapshot_service::{
    copy_snapshot_container, CopyError, EpochInstall, InstalledEpoch, PublishedSnapshot,
    ServiceError, SnapshotService, StagedClosure, StagedSnapshot,
};
use sync_core::status::{EngineVersion, SyncStatus};
use vault_crypto::sync_counter::CounterRegister;
use vault_crypto::sync_custody::SyncKeyCustody;
use vault_crypto::sync_envelope::{EpochKey, SealerIdentity};
use vault_crypto::sync_grant::{create_grant, GrantRequest};
use vault_crypto::sync_keys::{epoch_key_commitment, generate_secret, DeviceKeys};
use vault_crypto::sync_records::accept_records;
use vault_crypto::sync_snapshot::{seal_snapshot, SnapshotFields, SnapshotOpenFailure};

const DEVICE: EnablingDevice = EnablingDevice {
    device_id: [0xa1; 16],
    issued_at: 1_700_000_000,
};
const JOINER_ID: [u8; 16] = [0xc3; 16];
const MAX_BYTES: u64 = 8 * 1024 * 1024;

struct Origin {
    dir: tempfile::TempDir,
    worker: DbWorker,
    secrets: MockSecretStore,
    witness: MockWitness,
    service: FakeSnapshotService,
    artifacts: artifacts::FakeService,
    genesis: PersistedGenesis,
    vault_id: [u8; 16],
    chain: VerifiedState,
    key: EpochKey,
    engine: EngineVersion,
}

impl Origin {
    fn new() -> Self {
        Self::with(|worker| {
            worker
                .dispatch(common::meta(), common::create_account_cmd())
                .unwrap();
        })
    }

    /// A fresh device A: `setup` runs its commands, then Sync is enabled, so the published genesis
    /// snapshot is taken after them.
    fn with(setup: impl FnOnce(&DbWorker)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let worker = DbWorker::open_with_raw_key(
            dir.path().join("origin.vault"),
            vault_crypto::generate_dek().unwrap(),
        )
        .unwrap();
        setup(&worker);
        let secrets = MockSecretStore::new();
        let witness = MockWitness::new();
        let service = FakeSnapshotService::new(Credential::Account);
        let artifacts = artifacts::FakeService::default();
        assert_eq!(
            enable_sync(
                &worker,
                &secrets,
                &witness,
                &service,
                &artifacts,
                &SyncStatus::Healthy,
                &DEVICE
            )
            .unwrap(),
            EnableOutcome::Enabled
        );
        service.set_credential(Credential::Device);
        let genesis = worker
            .write_sync_state(|tx| sync_genesis::load(tx))
            .unwrap()
            .unwrap();
        let vault_id = *worker.vault_id().unwrap().as_bytes();
        let chain = verify_chain(
            &vault_id,
            &[&genesis.membership_record],
            &[&genesis.epoch_record],
        )
        .unwrap();
        let key = SyncKeyCustody::new(&secrets, vault_id)
            .load_epoch_key(&chain, 1)
            .unwrap();
        Self {
            dir,
            worker,
            secrets,
            witness,
            service,
            artifacts,
            genesis,
            vault_id,
            chain,
            key,
            engine: EngineVersion::new(ENGINE_VERSION).unwrap(),
        }
    }

    fn dest(&self) -> PathBuf {
        self.dir.path().join("join.container")
    }

    fn fetch(&self, max_bytes: u64) -> Result<FetchedRoot, RootError> {
        let dest = self.dest();
        let result = fetch_root(
            &self.service,
            &self.vault_id,
            &self.key,
            &self.chain,
            &self.engine,
            &dest,
            max_bytes,
        );
        assert!(
            !dest.exists(),
            "the downloaded container must not survive fetch_root"
        );
        result
    }

    fn published_bytes(&self, id: &[u8; 16]) -> Vec<u8> {
        let mut bytes = Vec::new();
        self.service
            .get_snapshot(&self.vault_id, id)
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        bytes
    }

    /// Grant a new device B, with keys of its own, over the service's chain. Returns what B itself
    /// verified and was granted: the chain state and the epoch key from B's own custody.
    fn grant_to_new_device(&self) -> (VerifiedState, EpochKey) {
        let custody_a = SyncKeyCustody::new(&self.secrets, self.vault_id);
        let joiner = DeviceKeys::generate().unwrap();
        let public = joiner.public();
        let grant = create_grant(
            &self.chain,
            &custody_a.load_device_keys().unwrap(),
            &self.key,
            &custody_a.load_tag_secret(&self.chain).unwrap(),
            &GrantRequest {
                device_id: JOINER_ID,
                ed25519_pk: public.ed25519_pk,
                kem_public_key: public.kem_public_key,
            },
            DEVICE.issued_at + 1,
        )
        .unwrap();
        self.service
            .add_device(&self.vault_id, grant.add, grant.epoch)
            .unwrap();

        let (memberships, epochs) = self.service.chain_records().unwrap();
        let memberships: Vec<&[u8]> = memberships.iter().map(Vec::as_slice).collect();
        let epochs: Vec<&[u8]> = epochs.iter().map(Vec::as_slice).collect();
        let accepted = accept_records(
            &VerifiedState::empty(self.vault_id),
            &memberships,
            &epochs,
            &joiner,
        )
        .unwrap();
        let secrets_b = MockSecretStore::new();
        let custody_b = SyncKeyCustody::new(&secrets_b, self.vault_id);
        custody_b.store_device_keys(&joiner).unwrap();
        custody_b.install(&accepted).unwrap();
        let key = custody_b.load_epoch_key(&accepted.state, 1).unwrap();
        (accepted.state, key)
    }
}

/// A service that answers with exactly this publication and these bytes, whatever they name. The
/// fixture service refuses to hold a container under another id or vault, so the two mismatches a
/// client must catch for itself are served from here.
struct Served {
    latest: PublishedSnapshot,
    bytes: Vec<u8>,
}

impl SnapshotService for Served {
    fn stage_snapshot(
        &self,
        _: &[u8; 16],
        _: &[u8; 16],
        _: &[u8],
    ) -> Result<StagedSnapshot, ServiceError> {
        unreachable!("a join only reads")
    }

    fn stage_snapshot_closure(
        &self,
        _: &[u8; 16],
        _: &[u8; 16],
        _: &[u8],
    ) -> Result<StagedClosure, ServiceError> {
        unreachable!("a join only reads")
    }

    fn get_snapshot_closure(&self, _: &[u8; 16], _: &[u8; 16]) -> Result<Vec<u8>, ServiceError> {
        unreachable!("fetch_root reads no closure")
    }

    fn publish_snapshot(
        &self,
        _: &[u8; 16],
        _: &[u8; 16],
        _: u64,
        _: &[ArtifactId],
    ) -> Result<PublishedSnapshot, ServiceError> {
        unreachable!("a join only reads")
    }

    fn install_epoch(
        &self,
        _: &[u8; 16],
        _: &EpochInstall<'_>,
    ) -> Result<InstalledEpoch, ServiceError> {
        unreachable!("a join only reads")
    }

    fn latest_snapshot(&self, _: &[u8; 16]) -> Result<Option<PublishedSnapshot>, ServiceError> {
        Ok(Some(self.latest))
    }

    fn log_head(&self, _: &[u8; 16]) -> Result<u64, ServiceError> {
        unreachable!("fetch_root reads no head")
    }

    fn get_snapshot<'a>(
        &'a self,
        _: &[u8; 16],
        _: &[u8; 16],
    ) -> Result<Box<dyn Read + 'a>, ServiceError> {
        Ok(Box::new(Cursor::new(self.bytes.as_slice())))
    }
}

fn class_one_hashes(worker: &DbWorker) -> Vec<TableEntry> {
    let conn = worker.read_connection().unwrap();
    let plaintext = export_genesis_plaintext(&conn, &ExportInput::default()).unwrap();
    verify(&plaintext).unwrap().manifest.tables
}

const OPENING_MINOR: i64 = 125_000;
const CAFE_MINOR: i64 = -4_235;

fn usd(minor: i64) -> Money {
    Money::new(minor, Currency::Usd)
}

/// The account's ledger rows as one vault reads them: identity and cents.
fn ledger_rows(worker: &DbWorker, account: AccountId) -> Vec<(TransactionId, Money)> {
    worker
        .recent_transactions(500)
        .unwrap()
        .into_iter()
        .filter(|row| row.account_id == account)
        .map(|row| (row.transaction_id, row.amount))
        .collect()
}

/// One run with a fresh A and a new B that holds no file of A's: money is entered on A only, and B
/// gets it from the granted key and the published snapshot.
fn a_new_replica_reads(purchase: Option<TransactionId>, expected_minor: i64) {
    let account = AccountId::new();
    let origin = Origin::with(|worker| {
        worker
            .dispatch(
                common::meta(),
                common::liquid_account_cmd(account, Currency::Usd, OPENING_MINOR),
            )
            .unwrap();
        if let Some(transaction_id) = purchase {
            worker
                .dispatch(
                    common::meta(),
                    WriteCommand::RecordTransaction {
                        transaction_id,
                        account_id: account,
                        amount: usd(CAFE_MINOR),
                        occurred_at: chrono::DateTime::from_timestamp(1_760_000_000, 0).unwrap(),
                    },
                )
                .unwrap();
        }
    });
    let (chain, key) = origin.grant_to_new_device();

    let new_device = tempfile::tempdir().unwrap();
    let container = new_device.path().join("join.container");
    let fetched = fetch_root(
        &origin.service,
        &origin.vault_id,
        &key,
        &chain,
        &origin.engine,
        &container,
        MAX_BYTES,
    )
    .unwrap();
    assert!(!container.exists());
    let dek = Arc::new(vault_crypto::generate_dek().unwrap());
    let replica = join_replica(&new_device.path().join("new.vault"), &dek, &fetched, None).unwrap();

    assert_eq!(
        origin.worker.account_balance(account).unwrap(),
        Some(usd(expected_minor))
    );
    assert_eq!(
        replica.worker.account_balance(account).unwrap(),
        Some(usd(expected_minor))
    );
    let rows = ledger_rows(&replica.worker, account);
    assert_eq!(rows, ledger_rows(&origin.worker, account));
    let purchases: Vec<_> = rows
        .into_iter()
        .filter(|(_, amount)| *amount == usd(CAFE_MINOR))
        .collect();
    let entered: Vec<_> = purchase
        .into_iter()
        .map(|id| (id, usd(CAFE_MINOR)))
        .collect();
    assert_eq!(purchases, entered);

    assert_eq!(
        class_one_hashes(&replica.worker),
        class_one_hashes(&origin.worker)
    );
    assert_eq!(origin.service.head(), Some(0));
    assert_eq!(fetched.root(), 0);
    assert_eq!(
        replica.worker.sync_position().unwrap(),
        Some(SyncPosition {
            snapshot_root: Some(0),
            next_to_apply: 1,
        })
    );
}

#[test]
fn money_control_an_opening_balance_reads_125000_on_a_new_replica() {
    a_new_replica_reads(None, 125_000);
}

#[test]
fn money_one_purchase_before_the_snapshot_reads_120765_once_on_a_new_replica() {
    a_new_replica_reads(Some(TransactionId::new()), 120_765);
}

#[test]
fn control_the_genesis_fetched_as_latest_builds_the_replica_fetch_genesis_builds() {
    let origin = Origin::new();
    let id = origin.genesis.genesis_snapshot_id.unwrap();
    let proof = GenesisProof {
        epoch_key: &origin.key,
        chain: &origin.chain,
        own_engine_version: &origin.engine,
        artifacts: &origin.artifacts,
    };
    let (expected, engine) = fetch_genesis(
        &origin.service,
        &origin.vault_id,
        &id,
        &origin.genesis.genesis_container_sha256.unwrap(),
        &proof,
        &origin.dir.path().join("control.container"),
    )
    .unwrap();
    let control = tempfile::tempdir().unwrap();
    let control_dek = Arc::new(vault_crypto::generate_dek().unwrap());
    let control_path = control.path().join("control.vault");
    build_genesis_image(
        &control_path,
        &control_dek,
        origin.vault_id,
        &expected,
        &engine,
        &origin.engine,
        None,
    )
    .unwrap();

    let fetched = origin.fetch(MAX_BYTES).unwrap();
    assert_eq!(fetched.root(), 0);
    assert_eq!(fetched.snapshot_id(), id);
    assert_eq!(fetched.engine_version(), &engine);
    let join = tempfile::tempdir().unwrap();
    let join_dek = Arc::new(vault_crypto::generate_dek().unwrap());
    let replica =
        join_replica(&join.path().join("joined.vault"), &join_dek, &fetched, None).unwrap();
    let control_worker =
        DbWorker::open_existing_with_raw_key(&control_path, Arc::try_unwrap(control_dek).unwrap())
            .unwrap();
    assert_eq!(
        class_one_hashes(&replica.worker),
        class_one_hashes(&control_worker)
    );
}

const LATER_ID: [u8; 16] = [0xb2; 16];
const LATER_ROOT: u64 = 7;

impl Origin {
    fn seal_later(
        &self,
        root: u64,
        engine: &str,
        outside: bool,
        artifacts: &[BoundArtifact],
    ) -> Vec<u8> {
        let identity = if outside {
            SealerIdentity {
                vault_id: self.vault_id,
                device_id: [0xff; 16],
                fingerprint: DeviceKeys::generate().unwrap().public().fingerprint,
            }
        } else {
            let keys = SyncKeyCustody::new(&self.secrets, self.vault_id)
                .load_device_keys()
                .unwrap();
            SealerIdentity {
                vault_id: self.vault_id,
                device_id: DEVICE.device_id,
                fingerprint: keys.public().fingerprint,
            }
        };
        let context = CounterContext {
            vault_id: self.vault_id,
            key_epoch: self.key.key_epoch(),
            fingerprint: *identity.fingerprint.as_bytes(),
            object_type: OBJECT_SNAPSHOT,
        };
        let store = SqliteRegisterStore::new(&self.worker);
        let reservation = CounterRegister::new(&store, &self.witness)
            .reserve(&context)
            .unwrap();
        let plaintext = export_genesis_plaintext(
            &self.worker.read_connection().unwrap(),
            &ExportInput {
                artifacts,
                ..ExportInput::default()
            },
        )
        .unwrap();
        seal_snapshot(
            &self.key,
            &identity,
            &SnapshotFields {
                object_id: LATER_ID,
                base_seq: root,
                payload_schema_version: PAYLOAD_SCHEMA_VERSION,
                engine_version: engine.to_owned(),
                schema_version: u32::try_from(self.worker.schema_version()).unwrap(),
            },
            reservation,
            &plaintext,
        )
        .unwrap()
    }

    fn publish(&self, bytes: &[u8], artifacts: &[ArtifactId]) {
        self.service.advance_head_to(LATER_ROOT);
        self.service
            .stage_snapshot(&self.vault_id, &LATER_ID, bytes)
            .unwrap();
        self.service
            .publish_snapshot(&self.vault_id, &LATER_ID, LATER_ROOT, artifacts)
            .unwrap();
    }

    /// Drop the stored bytes without changing which id and position were published. Restaging
    /// exercises the existing fake's storage seam; it does not rewrite the publication metadata.
    fn replace_published_bytes(&self, id: &[u8; 16], bytes: &[u8]) {
        self.service.script(Fault::DropStaged);
        self.service
            .stage_snapshot(&self.vault_id, id, bytes)
            .unwrap();
    }

    /// Fetch this origin's join from `served` instead of the fixture service.
    fn fetch_from(&self, served: &Served) -> Result<FetchedRoot, RootError> {
        let dest = self.dest();
        let result = fetch_root(
            served,
            &self.vault_id,
            &self.key,
            &self.chain,
            &self.engine,
            &dest,
            MAX_BYTES,
        );
        assert!(!dest.exists());
        result
    }

    /// The genesis publication and its bytes, as the service holds them.
    fn served_genesis(&self) -> Served {
        let latest = self
            .service
            .latest_snapshot(&self.vault_id)
            .unwrap()
            .unwrap();
        Served {
            bytes: self.published_bytes(&latest.snapshot_id),
            latest,
        }
    }
}

#[test]
fn a_later_snapshot_roots_the_replica_at_its_base_seq() {
    let origin = Origin::new();
    origin.publish(
        &origin.seal_later(LATER_ROOT, ENGINE_VERSION, false, &[]),
        &[],
    );
    let root = origin.fetch(MAX_BYTES).unwrap();
    assert_eq!(root.snapshot_id(), LATER_ID);
    assert_eq!(root.root(), LATER_ROOT);
    let dir = tempfile::tempdir().unwrap();
    let dek = Arc::new(vault_crypto::generate_dek().unwrap());
    let joined = join_replica(&dir.path().join("joined.vault"), &dek, &root, None).unwrap();
    assert_eq!(joined.base.base_seq, i64::try_from(LATER_ROOT).unwrap());
    assert_eq!(
        joined.worker.sync_position().unwrap(),
        Some(SyncPosition {
            snapshot_root: Some(LATER_ROOT),
            next_to_apply: LATER_ROOT + 1,
        })
    );
}

#[test]
fn a_flipped_byte_does_not_open_and_no_vault_file_appears() {
    let origin = Origin::new();
    let id = origin.genesis.genesis_snapshot_id.unwrap();
    let mut bytes = origin.published_bytes(&id);
    *bytes.last_mut().unwrap() ^= 1;
    origin.replace_published_bytes(&id, &bytes);
    let vault_path = origin.dir.path().join("joined.vault");
    let dek = Arc::new(vault_crypto::generate_dek().unwrap());
    let result = origin
        .fetch(MAX_BYTES)
        .map(|root| join_replica(&vault_path, &dek, &root, None));
    assert!(matches!(
        result,
        Err(RootError::Open(SnapshotOpenFailure::NotOpenable))
    ));
    assert!(!vault_path.exists());
}

#[test]
fn a_sealer_outside_the_chain_is_refused() {
    let origin = Origin::new();
    origin.publish(
        &origin.seal_later(LATER_ROOT, ENGINE_VERSION, true, &[]),
        &[],
    );
    assert!(matches!(
        origin.fetch(MAX_BYTES),
        Err(RootError::Open(SnapshotOpenFailure::DeviceOutsideEpoch))
    ));
}

#[test]
fn a_requested_vault_the_key_is_not_for_is_refused_before_any_byte_is_fetched() {
    let origin = Origin::new();
    let before = origin.service.calls().len();
    let dest = origin.dest();
    assert!(matches!(
        fetch_root(
            &origin.service,
            &[0x77; 16],
            &origin.key,
            &origin.chain,
            &origin.engine,
            &dest,
            MAX_BYTES
        ),
        Err(RootError::KeyChainMismatch)
    ));
    assert_eq!(&origin.service.calls()[before..], &["latest_snapshot"]);
    assert!(!dest.exists());
}

#[test]
fn another_vaults_container_is_refused() {
    let origin = Origin::new();
    let other = Origin::new();
    let served = Served {
        bytes: other.served_genesis().bytes,
        ..origin.served_genesis()
    };
    assert!(matches!(
        origin.fetch_from(&served),
        Err(RootError::Open(SnapshotOpenFailure::WrongVault))
    ));
}

#[test]
fn a_service_id_that_differs_from_the_header_is_refused() {
    let origin = Origin::new();
    let mut served = origin.served_genesis();
    // Control: served unaltered, the same bytes are accepted.
    assert!(origin.fetch_from(&served).is_ok());
    served.latest.snapshot_id = [0xcc; 16];
    assert!(matches!(
        origin.fetch_from(&served),
        Err(RootError::SnapshotIdMismatch)
    ));
}

#[test]
fn a_container_over_the_bound_is_refused_and_no_more_than_the_bound_is_written() {
    let origin = Origin::new();
    let container = origin.published_bytes(&origin.genesis.genesis_snapshot_id.unwrap());
    let bound = u64::try_from(container.len()).unwrap() - 1;
    assert!(matches!(
        origin.fetch(bound),
        Err(RootError::Copy(CopyError::TooLarge { max_bytes })) if max_bytes == bound
    ));

    // Observe the sink length before cleanup using the same bounded copy primitive. The exact
    // length can be less than the bound because it never writes an overflowing chunk.
    let mut sink = Vec::new();
    assert!(matches!(
        copy_snapshot_container(&mut container.as_slice(), &mut sink, bound, None),
        Err(CopyError::TooLarge { .. })
    ));
    assert!(u64::try_from(sink.len()).unwrap() <= bound);
}

#[test]
fn a_service_position_that_differs_from_the_header_is_refused() {
    let origin = Origin::new();
    origin.publish(
        &origin.seal_later(LATER_ROOT, ENGINE_VERSION, false, &[]),
        &[],
    );
    // Both headers are authentically sealed (with different reserved counters). The service
    // still claims the original base_seq, even after serving the replacement container.
    origin.replace_published_bytes(
        &LATER_ID,
        &origin.seal_later(LATER_ROOT + 1, ENGINE_VERSION, false, &[]),
    );
    assert!(matches!(
        origin.fetch(MAX_BYTES),
        Err(RootError::PositionMismatch)
    ));
}

#[test]
fn a_latest_snapshot_of_another_key_epoch_is_refused_before_any_byte_is_fetched() {
    let origin = Origin::new();
    let secret = generate_secret().unwrap();
    let commitment = epoch_key_commitment(&secret);
    let other_key = EpochKey::from_verified(origin.vault_id, 2, secret, &commitment).unwrap();
    let before = origin.service.calls().len();
    let dest = origin.dest();
    assert!(matches!(
        fetch_root(
            &origin.service,
            &origin.vault_id,
            &other_key,
            &origin.chain,
            &origin.engine,
            &dest,
            MAX_BYTES
        ),
        Err(RootError::WrongEpoch)
    ));
    assert_eq!(&origin.service.calls()[before..], &["latest_snapshot"]);
    assert!(!dest.exists());
}

#[test]
fn another_engine_version_is_update_required_and_writes_nothing() {
    let origin = Origin::new();
    origin.publish(
        &origin.seal_later(LATER_ROOT, "different-engine", false, &[]),
        &[],
    );
    let dir = tempfile::tempdir().unwrap();
    let vault_path = dir.path().join("joined.vault");
    let dek = Arc::new(vault_crypto::generate_dek().unwrap());
    let result = fetch_root(
        &origin.service,
        &origin.vault_id,
        &origin.key,
        &origin.chain,
        &origin.engine,
        &dir.path().join("join.container"),
        MAX_BYTES,
    )
    .map(|root| join_replica(&vault_path, &dek, &root, None));
    assert!(matches!(result, Err(RootError::UpdateRequired)));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn a_closure_with_no_artifact_source_is_refused() {
    let origin = Origin::new();
    let bound = BoundArtifact {
        id: [0x55; 32],
        ciphertext_sha256: [0xee; 32],
    };
    let id = ArtifactId::from_derived(bound.id);
    origin
        .service
        .receipt_with_hash(id, bound.ciphertext_sha256);
    origin.publish(
        &origin.seal_later(LATER_ROOT, ENGINE_VERSION, false, &[bound]),
        &[id],
    );
    let root = origin.fetch(MAX_BYTES).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("joined.vault");
    let dek = Arc::new(vault_crypto::generate_dek().unwrap());
    assert!(matches!(
        join_replica(&path, &dek, &root, None),
        Err(BootstrapError::Install(InstallError::NeedsArtifacts))
    ));
    assert!(!path.exists());
    assert!(!db_worker::sync_bootstrap::bootstrapping_path(&path).exists());
}

#[test]
fn an_existing_vault_path_is_never_replaced() {
    let origin = Origin::new();
    let root = origin.fetch(MAX_BYTES).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("existing.vault");
    let existing =
        DbWorker::open_with_raw_key(&path, vault_crypto::generate_dek().unwrap()).unwrap();
    drop(existing);
    let bytes = std::fs::read(&path).unwrap();
    let dek = Arc::new(vault_crypto::generate_dek().unwrap());
    assert!(matches!(
        join_replica(&path, &dek, &root, None),
        Err(BootstrapError::VaultExists)
    ));
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

#[test]
fn no_published_snapshot_is_a_typed_refusal() {
    let origin = Origin::new();
    let service = FakeSnapshotService::new(Credential::Device);
    service.seed_vault(
        origin.genesis.membership_record.clone(),
        origin.genesis.epoch_record.clone(),
    );
    let dest = origin.dest();
    assert!(matches!(
        fetch_root(
            &service,
            &origin.vault_id,
            &origin.key,
            &origin.chain,
            &origin.engine,
            &dest,
            MAX_BYTES
        ),
        Err(RootError::NoSnapshot)
    ));
    assert_eq!(service.calls(), vec!["latest_snapshot"]);
    assert!(!dest.exists());
}

#[test]
fn service_read_refusals_leave_no_container() {
    let origin = Origin::new();
    for pass_latest in [false, true] {
        if pass_latest {
            origin.service.script(Fault::Pass);
        }
        origin
            .service
            .script(Fault::Refuse(ServiceError::Unavailable));
        assert!(matches!(
            origin.fetch(MAX_BYTES),
            Err(RootError::Service(ServiceError::Unavailable))
        ));
    }
}

#[test]
fn a_preexisting_container_destination_is_neither_truncated_nor_removed() {
    let origin = Origin::new();
    let dest = origin.dest();
    std::fs::write(&dest, b"not ours").unwrap();
    assert!(matches!(
        fetch_root(
            &origin.service,
            &origin.vault_id,
            &origin.key,
            &origin.chain,
            &origin.engine,
            &dest,
            MAX_BYTES
        ),
        Err(RootError::ScratchIo)
    ));
    assert_eq!(std::fs::read(&dest).unwrap(), b"not ours");
}
