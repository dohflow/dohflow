//! Two synthetic vaults on one Sync vault id (personal-cfo-elciw): a second device enrolled by a
//! same-key grant through the existing record acceptance, built from the founder's genesis, then
//! the same account renamed on both while neither has pushed or pulled.
//!
//! This file holds only what runs against existing code. No push, pull or queue resolution is
//! exercised: there is no client for them yet. The founder's `add` and grant records are signed
//! here with the public signing and sealing functions and handed to each device in memory.

#![allow(dead_code)]

#[path = "support/artifacts.rs"]
mod artifacts;
mod common;
#[path = "../../vault-crypto/tests/common/snapshot_service.rs"]
mod snapshot_service;

use std::sync::Arc;

use common::{meta, sample_account};
use core_ledger::AccountId;
use db_worker::sync_bootstrap::{bootstrap_replica, ReplicaSource};
use db_worker::sync_enable::{enable_sync, EnableOutcome, EnablingDevice};
use db_worker::sync_genesis;
use db_worker::sync_genesis_gap::{fetch_genesis, reconcile_genesis_gap_with, Armed, GenesisProof};
use db_worker::{DbWorker, Outcome, WriteCommand};
use platform_mock::{MockSecretStore, MockWitness};
use snapshot_service::{Credential, FakeSnapshotService};
use sync_core::envelope::{BoundManifest, EnvelopePlaintext, IdempotencyKey, ImmutableMeta};
use sync_core::header::{ClearHeader, IdempotencyKeyTag, NonceDomain, ObjectKind, OBJECT_ENVELOPE};
use sync_core::membership::{
    verify_chain, Action, ChainError, EpochAtPosition, MembershipBody, Reason, SignedRecord,
    VerifiedState, KEM_ID, MAX_EPOCH_BODY, SUITE_ID,
};
use sync_core::status::{EngineVersion, SyncStatus};
use uuid::Uuid;
use vault_crypto::sync::{idempotency_key_tag, idempotency_tag_key, TagSecret};
use vault_crypto::sync_custody::SyncKeyCustody;
use vault_crypto::sync_envelope::{
    classify_envelope, seal_envelope, EpochKey, InvalidReason, OpenFailure, SealerIdentity, Verdict,
};
use vault_crypto::sync_keys::DeviceKeys;
use vault_crypto::sync_records::{
    accept_records, seal_epoch_record, sign_membership, AcceptError, RecipientKeys, SealSpec,
};

const FOUNDER: EnablingDevice = EnablingDevice {
    device_id: [0xa1; 16],
    issued_at: 1_700_000_000,
};
const SECOND_DEVICE_ID: [u8; 16] = [0xb2; 16];

fn engine() -> EngineVersion {
    EngineVersion::new(db_worker::ENGINE_VERSION).unwrap()
}

/// The founding device: a raw-keyed vault with one account, Sync enabled and armed on its genesis.
struct Founder {
    _dir: tempfile::TempDir,
    worker: DbWorker,
    secrets: MockSecretStore,
    witness: MockWitness,
    service: FakeSnapshotService,
    artifacts: artifacts::FakeService,
    account: AccountId,
}

impl Founder {
    fn armed() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let worker = DbWorker::open_with_raw_key(
            dir.path().join("a.vault"),
            vault_crypto::generate_dek().unwrap(),
        )
        .unwrap();
        let account = sample_account();
        let id = account.id();
        worker
            .dispatch(
                meta(),
                WriteCommand::CreateAccount {
                    account: Box::new(account),
                    opening_balance: None,
                },
            )
            .unwrap();
        let founder = Self {
            _dir: dir,
            worker,
            secrets: MockSecretStore::new(),
            witness: MockWitness::new(),
            service: FakeSnapshotService::new(Credential::Account),
            artifacts: artifacts::FakeService::default(),
            account: id,
        };
        let enabled = enable_sync(
            &founder.worker,
            &founder.secrets,
            &founder.witness,
            &founder.service,
            &founder.artifacts,
            &SyncStatus::Healthy,
            &FOUNDER,
        )
        .unwrap();
        assert_eq!(enabled, EnableOutcome::Enabled);

        let chain = founder.genesis_chain();
        let key = founder.custody().load_epoch_key(&chain, 1).unwrap();
        founder.service.set_credential(Credential::Device);
        let armed = reconcile_genesis_gap_with(
            &founder.worker,
            &founder.service,
            &GenesisProof {
                epoch_key: &key,
                chain: &chain,
                own_engine_version: &engine(),
                artifacts: &founder.artifacts,
            },
            &mut || {},
        )
        .unwrap();
        assert_eq!(
            armed,
            Armed {
                commands: 0,
                base_seq: 0
            }
        );
        founder
    }

    fn vault_id(&self) -> [u8; 16] {
        *self.worker.vault_id().unwrap().as_bytes()
    }

    fn custody(&self) -> SyncKeyCustody<'_> {
        SyncKeyCustody::new(&self.secrets, self.vault_id())
    }

    fn genesis(&self) -> sync_genesis::PersistedGenesis {
        self.worker
            .write_sync_state(|tx| sync_genesis::load(tx))
            .unwrap()
            .unwrap()
    }

    fn genesis_chain(&self) -> VerifiedState {
        let genesis = self.genesis();
        verify_chain(
            &self.vault_id(),
            &[genesis.membership_record.as_slice()],
            &[genesis.epoch_record.as_slice()],
        )
        .unwrap()
    }
}

/// The second device's keys and the founder's two records that enroll it: a signed `add`, then a
/// reason-3 (grant) epoch record carrying the unchanged `K_1` and `S`.
struct Enrollment {
    secrets: MockSecretStore,
    keys: DeviceKeys,
    add: Vec<u8>,
    add_id: [u8; 32],
}

impl Enrollment {
    fn new(founder: &Founder) -> Self {
        let chain = founder.genesis_chain();
        let signer = founder.custody().load_device_keys().unwrap();
        let secrets = MockSecretStore::new();
        SyncKeyCustody::new(&secrets, founder.vault_id())
            .store_device_keys(&DeviceKeys::generate().unwrap())
            .unwrap();
        let keys = SyncKeyCustody::new(&secrets, founder.vault_id())
            .load_device_keys()
            .unwrap();
        let public = keys.public();
        let add = sign_membership(
            &signer,
            &MembershipBody {
                suite_id: SUITE_ID,
                kem_id: KEM_ID,
                vault_id: founder.vault_id(),
                version: chain.head_version() + 1,
                prev_id: chain.head_id(),
                action: Action::Add,
                signer_fingerprint: signer.public().fingerprint,
                device_id: SECOND_DEVICE_ID,
                ed25519_pk: public.ed25519_pk,
                kem_public_key: public.kem_public_key,
                issued_at: FOUNDER.issued_at + 1,
            },
        )
        .unwrap();
        let add_id = SignedRecord::parse(&add, MAX_EPOCH_BODY).unwrap().id();
        Self {
            secrets,
            keys,
            add,
            add_id,
        }
    }

    fn recipient(&self) -> RecipientKeys {
        RecipientKeys {
            device_id: SECOND_DEVICE_ID,
            public: self.keys.public(),
        }
    }

    /// The founder's grant of its own `K_1` and `S` to `recipients`.
    fn grant(&self, founder: &Founder, recipients: &[RecipientKeys]) -> Vec<u8> {
        let chain = founder.genesis_chain();
        let sealer = founder.custody().load_device_keys().unwrap();
        seal_epoch_record(&SealSpec {
            reason: Reason::Grant,
            membership_head: self.add_id,
            prev_epoch_id: chain.epoch_head_id(),
            sealer: &sealer,
            epoch_key: &founder.custody().load_epoch_key(&chain, 1).unwrap(),
            tag_secret: &founder.custody().load_tag_secret(&chain).unwrap(),
            recipients,
        })
        .unwrap()
    }
}

/// Both devices after each accepted the grant and installed what it unsealed.
struct Enrolled {
    enrollment: Enrollment,
    /// The chain each device verified for itself.
    chain_a: VerifiedState,
    chain_b: VerifiedState,
}

fn enroll(founder: &Founder) -> Enrolled {
    let enrollment = Enrollment::new(founder);
    let grant = enrollment.grant(founder, &[enrollment.recipient()]);
    let genesis = founder.genesis();

    let a_keys = founder.custody().load_device_keys().unwrap();
    let at_a = accept_records(
        &founder.genesis_chain(),
        &[&enrollment.add],
        &[&grant],
        &a_keys,
    )
    .unwrap();
    assert!(
        at_a.installs.is_empty() && at_a.tag_secret.is_none(),
        "a grant to another device gives the founder no key"
    );
    founder.custody().install(&at_a).unwrap();

    let at_b = accept_records(
        &VerifiedState::empty(founder.vault_id()),
        &[&genesis.membership_record, &enrollment.add],
        &[&genesis.epoch_record, &grant],
        &enrollment.keys,
    )
    .unwrap();
    assert_eq!(at_b.installs.len(), 1);
    assert!(at_b.tag_secret.is_some());
    SyncKeyCustody::new(&enrollment.secrets, founder.vault_id())
        .install(&at_b)
        .unwrap();

    Enrolled {
        enrollment,
        chain_a: at_a.state,
        chain_b: at_b.state,
    }
}

impl Enrolled {
    fn key_b(&self, founder: &Founder) -> EpochKey {
        SyncKeyCustody::new(&self.enrollment.secrets, founder.vault_id())
            .load_epoch_key(&self.chain_b, 1)
            .unwrap()
    }
}

/// The second device's vault, built from the founder's published genesis with the key the grant
/// gave it.
fn second_replica(founder: &Founder, enrolled: &Enrolled) -> (tempfile::TempDir, DbWorker) {
    let dir = tempfile::tempdir().unwrap();
    let genesis = founder.genesis();
    let key = enrolled.key_b(founder);
    let own = engine();
    let no_artifacts = artifacts::FakeService::default();
    let (verified, version) = fetch_genesis(
        &founder.service,
        &founder.vault_id(),
        &genesis.genesis_snapshot_id.unwrap(),
        &genesis.genesis_container_sha256.unwrap(),
        &GenesisProof {
            epoch_key: &key,
            chain: &enrolled.chain_b,
            own_engine_version: &own,
            artifacts: &no_artifacts,
        },
        &dir.path().join("genesis.container"),
    )
    .unwrap();
    let replica = bootstrap_replica(
        &dir.path().join("b.vault"),
        &Arc::new(vault_crypto::generate_dek().unwrap()),
        &ReplicaSource {
            vault_id: founder.vault_id(),
            root: 0,
            snapshot: &verified,
            engine_version: &version,
            own_engine_version: &own,
            held_voids: &[],
            closure: None,
        },
    )
    .unwrap();
    (dir, replica.worker)
}

fn account_name(worker: &DbWorker, id: AccountId) -> String {
    worker
        .read_connection()
        .unwrap()
        .query_row(
            "SELECT name FROM accounts WHERE id = ?1",
            [id.as_uuid()],
            |r| r.get(0),
        )
        .unwrap()
}

fn count(worker: &DbWorker, table: &str) -> i64 {
    worker
        .read_connection()
        .unwrap()
        .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

/// Rename the account and return the command's id.
fn rename(worker: &DbWorker, id: AccountId, name: &str) -> Uuid {
    let meta = meta();
    let command_id = meta.command_id;
    let outcome = worker
        .dispatch(
            meta,
            WriteCommand::UpdateAccount {
                id,
                name: name.to_owned(),
            },
        )
        .unwrap();
    assert!(matches!(outcome, Outcome::Applied { .. }));
    command_id
}

fn outbox(worker: &DbWorker) -> Vec<(Uuid, String)> {
    let conn = worker.read_connection().unwrap();
    let mut stmt = conn
        .prepare("SELECT command_id, state FROM sync_outbox ORDER BY op_seq")
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn tag_of(secret: &TagSecret, vault_id: &[u8; 16], key: &IdempotencyKey) -> IdempotencyKeyTag {
    IdempotencyKeyTag::from_derived(idempotency_key_tag(
        &idempotency_tag_key(secret, vault_id),
        key.as_bytes(),
    ))
}

/// A coherent envelope sealed by `device_id` with `keys` under `key`. Its payload is a placeholder:
/// these containers are judged, never applied.
fn sealed_by(
    vault_id: [u8; 16],
    device_id: [u8; 16],
    keys: &DeviceKeys,
    key: &EpochKey,
    secret: &TagSecret,
) -> Vec<u8> {
    let command_id = Uuid::now_v7();
    let meta = ImmutableMeta {
        command_id: *command_id.as_bytes(),
        correlation_id: *Uuid::now_v7().as_bytes(),
        causation_id: None,
        actor_type: 1,
        actor_id: "tester".to_owned(),
        idempotency_key: IdempotencyKey::from_bytes(*Uuid::new_v4().as_bytes()).unwrap(),
        issued_at: 1_790_000_000_000_000,
        device_id,
    };
    let fingerprint = keys.public().fingerprint;
    let header = ClearHeader {
        vault_id,
        key_epoch: 1,
        object: ObjectKind::Envelope {
            idempotency_key_tag: tag_of(secret, &vault_id, &meta.idempotency_key),
            immutable_metadata_commitment: meta.commitment().unwrap(),
            artifact_manifest_commitment: None,
            artifact_binding_commitment: None,
        },
        object_id: meta.command_id,
        device_id,
        device_key_fingerprint: fingerprint,
        nonce_domain: NonceDomain::derive(&vault_id, 1, &fingerprint, OBJECT_ENVELOPE),
        invocation_counter: 0,
        base_seq: 0,
        payload_schema_version: 1,
        engine_version: db_worker::ENGINE_VERSION.to_owned(),
        schema_version: 1,
    };
    let plaintext = EnvelopePlaintext {
        meta,
        write_set_hash: [0x44; 32],
        delta_manifest: BoundManifest::empty(),
        payload: b"{}".to_vec(),
    };
    seal_envelope(
        key,
        &SealerIdentity {
            vault_id,
            device_id,
            fingerprint,
        },
        &header,
        &plaintext.encode().unwrap(),
    )
    .unwrap()
}

/// The founder's verdict on a container positioned right after the grant.
fn founder_verdict(founder: &Founder, enrolled: &Enrolled, container: &[u8]) -> Verdict {
    let chain = &enrolled.chain_a;
    let key = founder.custody().load_epoch_key(chain, 1).unwrap();
    let secret = founder.custody().load_tag_secret(chain).unwrap();
    let position =
        EpochAtPosition::after_epoch_record(chain, &chain.epoch_head_id().unwrap()).unwrap();
    classify_envelope(
        container,
        db_worker::ENGINE_VERSION,
        std::slice::from_ref(&key),
        chain,
        Some(&position),
        |k| tag_of(&secret, &founder.vault_id(), k),
    )
}

#[test]
fn a_same_key_grant_to_the_new_device_is_accepted_by_both_devices() {
    let founder = Founder::armed();
    let enrolled = enroll(&founder);
    assert_eq!(enrolled.chain_a.head_id(), enrolled.chain_b.head_id());
    assert_eq!(
        enrolled.chain_a.epoch_head_id(),
        enrolled.chain_b.epoch_head_id()
    );
    assert_eq!(enrolled.chain_b.key_epoch(), 1);
    assert_eq!(
        enrolled.key_b(&founder).commitment(),
        founder
            .custody()
            .load_epoch_key(&enrolled.chain_a, 1)
            .unwrap()
            .commitment()
    );
}

/// C.6: a grant lists exactly the devices added since the previous record, not every member.
#[test]
fn a_grant_that_also_lists_the_founder_is_refused() {
    let founder = Founder::armed();
    let enrollment = Enrollment::new(&founder);
    let keys = founder.custody().load_device_keys().unwrap();
    let grant = enrollment.grant(
        &founder,
        &[
            RecipientKeys {
                device_id: FOUNDER.device_id,
                public: keys.public(),
            },
            enrollment.recipient(),
        ],
    );
    let refused = accept_records(
        &founder.genesis_chain(),
        &[&enrollment.add],
        &[&grant],
        &keys,
    )
    .unwrap_err();
    assert_eq!(
        refused,
        AcceptError::Chain(ChainError::RecipientsMismatch { at: 0 })
    );
}

#[test]
fn both_vaults_rename_the_same_account_offline_and_each_keeps_its_own_pending_command() {
    let founder = Founder::armed();
    let enrolled = enroll(&founder);
    let (_dir, b) = second_replica(&founder, &enrolled);
    assert_eq!(*b.vault_id().unwrap().as_bytes(), founder.vault_id());
    assert_eq!(account_name(&b, founder.account), "Checking");

    let from_a = rename(&founder.worker, founder.account, "A");
    let from_b = rename(&b, founder.account, "B");

    assert_eq!(account_name(&founder.worker, founder.account), "A");
    assert_eq!(account_name(&b, founder.account), "B");
    assert_eq!(outbox(&founder.worker), [(from_a, "Pending".to_owned())]);
    assert_eq!(outbox(&b), [(from_b, "Pending".to_owned())]);
    assert_eq!(count(&founder.worker, "outbox_queue"), 0);
    assert_eq!(count(&b, "outbox_queue"), 0);
}

/// K1, as far as it can run today: a vault that never enabled Sync takes the same commands and
/// grows no Sync rows. There is no log service yet whose calls could be counted.
#[test]
fn a_vault_that_never_enabled_sync_records_nothing_to_send() {
    let (_dir, worker) = common::worker();
    let account = sample_account();
    let id = account.id();
    worker
        .dispatch(
            meta(),
            WriteCommand::CreateAccount {
                account: Box::new(account),
                opening_balance: None,
            },
        )
        .unwrap();
    rename(&worker, id, "A");

    assert_eq!(account_name(&worker, id), "A");
    for table in ["sync_outbox", "sync_base", "outbox_queue"] {
        assert_eq!(count(&worker, table), 0, "{table}");
    }
    assert!(!db_worker::base_image::base_image_path(worker.db_path()).exists());
}

/// K2, receiver half: one flipped ciphertext byte does not open. That nothing is applied needs the
/// pull path.
#[test]
fn an_envelope_with_one_flipped_ciphertext_byte_does_not_open() {
    let founder = Founder::armed();
    let enrolled = enroll(&founder);
    let secret = SyncKeyCustody::new(&enrolled.enrollment.secrets, founder.vault_id())
        .load_tag_secret(&enrolled.chain_b)
        .unwrap();
    let mut container = sealed_by(
        founder.vault_id(),
        SECOND_DEVICE_ID,
        &enrolled.enrollment.keys,
        &enrolled.key_b(&founder),
        &secret,
    );
    assert_eq!(
        founder_verdict(&founder, &enrolled, &container),
        Verdict::Valid
    );
    *container.last_mut().unwrap() ^= 1;
    assert_eq!(
        founder_verdict(&founder, &enrolled, &container),
        Verdict::Invalid(InvalidReason::Open(OpenFailure::NotOpenable))
    );
}

/// K3: a device the chain never added is refused, even holding the epoch key.
#[test]
fn an_envelope_sealed_by_a_device_outside_the_chain_does_not_open() {
    let founder = Founder::armed();
    let enrolled = enroll(&founder);
    let secret = founder
        .custody()
        .load_tag_secret(&enrolled.chain_a)
        .unwrap();
    let container = sealed_by(
        founder.vault_id(),
        [0xc3; 16],
        &DeviceKeys::generate().unwrap(),
        &enrolled.key_b(&founder),
        &secret,
    );
    assert_eq!(
        founder_verdict(&founder, &enrolled, &container),
        Verdict::Invalid(InvalidReason::Open(OpenFailure::DeviceOutsideEpoch))
    );
}
