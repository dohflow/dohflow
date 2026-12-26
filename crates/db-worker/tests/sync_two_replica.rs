//! Two synthetic vaults on one Sync vault id (personal-cfo-elciw): a second device enrolled by a
//! same-key grant through the existing record acceptance, built from the founder's genesis, then
//! the same account renamed on both while neither has pushed or pulled.
//!
//! The founder's `add` and grant records are signed here with the public signing and sealing
//! functions and handed to each device in memory.
//!
//! There is no Sync client engine yet. T1 to T6 join the existing public pieces themselves (seal,
//! producer check, receiver checks, rollback, reconcile and replay) against the in-memory log in
//! `support/log_service.rs`. They show that the pieces join, **not** that a client does it.
//! Not covered, because the production code does not exist:
//!
//! * push: reserving the invocation counter, and persisting an outbox entry as `Approved` or
//!   `Bound` (every entry here stays `Pending`, and each key seals once under counter 0). So also
//!   not covered: a push whose acknowledgement is lost, then a reopen and a retry of the identical
//!   bytes with no new reservation, one append and a durable `Bound`;
//! * pull: a client cursor, and fetching or positioning records;
//! * Keep queued: `queued_groups`, `keep_queued`, its refusal of a group that is not one
//!   `queue_choose` command (K4), a derived "resolved" state, and doing nothing when the same
//!   group is chosen again (T5 composes the choice by hand, once);
//! * K1's "no service call" and K2's "nothing applied", which need a caller to observe;
//! * installing the rebuilt vault as the live one. A reopened scratch file is not an install.
//!
//! The tests from `outbox_row` down are different: they call the client push,
//! `db_worker::sync_push`, against the same in-memory log. Three state the lost-acknowledgement
//! retry with an honest pull, with the accepted position missing from it, and with another envelope
//! there; others state what a push refuses or keeps, and a confirmation below the base; the last
//! ones push more than one command in one request, and the ones after them call
//! `db_worker::sync_rebase` when the log is past the base. That prepares the rebuilt files and
//! installs nothing, so no test here shows a rebased command being pushed. The "not covered" list
//! above is about T1 to T6.

#![allow(dead_code)]

#[path = "support/artifacts.rs"]
mod artifacts;
mod common;
#[path = "support/log_service.rs"]
mod log_service;
#[path = "../../vault-crypto/tests/common/snapshot_service.rs"]
mod snapshot_service;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use common::{meta, sample_account};
use core_ledger::AccountId;
use db_worker::base_image::{base_image_path, BaseImageStatus};
use db_worker::payload::{decode_payload, PAYLOAD_SCHEMA_VERSION};
use db_worker::rebase::{
    reconcile_and_replay, AcceptedEvidence, Executed, LocalCommand, OutboxEntryState,
    PulledEnvelope, PulledLogEntry, QueueCause, QueueReason, RebaseError, Scratch, SwapInputs,
};
use db_worker::sync_bootstrap::{bootstrap_replica, ReplicaSource};
use db_worker::sync_enable::{enable_sync, EnableOutcome, EnablingDevice};
use db_worker::sync_genesis;
use db_worker::sync_genesis_gap::{fetch_genesis, reconcile_genesis_gap_with, Armed, GenesisProof};
use db_worker::sync_push::{
    push_pending, Accepted, Confirmed, LogError, LogService as ClientLog, PulledEntry, PushDevice,
    PushError,
};
use db_worker::sync_rebase::{prepare_follow, prepare_rebase, PrepareError, PreparedRebase};
use db_worker::{ActorType, DbWorker, Outcome, WriteCommand};
use log_service::{LogService, Refused};
use platform_mock::{MockSecretStore, MockWitness};
use platform_traits::{CounterContext, RollbackWitness, WitnessError};
use rusqlite::OptionalExtension;
use snapshot_service::{Credential, FakeSnapshotService};
use sync_core::envelope::{
    check_envelope, BoundManifest, EnvelopePlaintext, IdempotencyKey, ImmutableMeta, ReceiverError,
};
use sync_core::header::{
    encode_container, parse_container, ClearHeader, IdempotencyKeyTag, NonceDomain, ObjectKind,
    OBJECT_ENVELOPE,
};
use sync_core::membership::{
    verify_chain, Action, ChainError, EpochAtPosition, MembershipBody, Reason, SignedRecord,
    VerifiedState, KEM_ID, MAX_EPOCH_BODY, SUITE_ID,
};
use sync_core::producer::{verify_before_upload, EnvelopeOpener, UploadApproved};
use sync_core::status::{EngineVersion, SyncStatus};
use uuid::Uuid;
use vault_crypto::sync::{idempotency_key_tag, idempotency_tag_key, TagSecret};
use vault_crypto::sync_counter::{LostReason, NonceError};
use vault_crypto::sync_custody::SyncKeyCustody;
use vault_crypto::sync_envelope::{
    classify_envelope, seal_envelope, EpochKey, InvalidReason, OpenFailure, ReceiverOpener,
    SealerIdentity, Verdict,
};
use vault_crypto::sync_keys::DeviceKeys;
use vault_crypto::sync_records::{
    accept_records, seal_epoch_record, sign_membership, AcceptError, RecipientKeys, SealSpec,
};
use vault_crypto::{derive_kek, generate_salt, unwrap_dek, wrap_dek, Dek, Profile};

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
    second_replica_keyed(
        founder,
        enrolled,
        &Arc::new(vault_crypto::generate_dek().unwrap()),
    )
}

/// [`second_replica`] under a data key the caller keeps, so that it can reopen a file.
fn second_replica_keyed(
    founder: &Founder,
    enrolled: &Enrolled,
    dek: &Arc<Dek>,
) -> (tempfile::TempDir, DbWorker) {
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
        dek,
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
    assert!(!base_image_path(worker.db_path()).exists());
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

/// One device's sealing identity and the key material it verified for itself.
struct Sealer<'a> {
    vault_id: [u8; 16],
    device_id: [u8; 16],
    keys: DeviceKeys,
    key: EpochKey,
    secret: TagSecret,
    chain: &'a VerifiedState,
}

fn sealer<'a>(
    vault_id: [u8; 16],
    device_id: [u8; 16],
    secrets: &MockSecretStore,
    chain: &'a VerifiedState,
) -> Sealer<'a> {
    let custody = SyncKeyCustody::new(secrets, vault_id);
    Sealer {
        vault_id,
        device_id,
        keys: custody.load_device_keys().unwrap(),
        key: custody.load_epoch_key(chain, 1).unwrap(),
        secret: custody.load_tag_secret(chain).unwrap(),
        chain,
    }
}

/// A pulled envelope this device opened and checked.
struct Opened {
    seq: u64,
    bytes: Vec<u8>,
    header: ClearHeader,
    plaintext: EnvelopePlaintext,
}

impl Sealer<'_> {
    fn tag(&self, key: &IdempotencyKey) -> IdempotencyKeyTag {
        tag_of(&self.secret, &self.vault_id, key)
    }

    /// Seal `local` as recorded and pass it through the producer's own receiver check. The
    /// envelope names the Sync device id, which the header must restate.
    fn approve(&self, worker: &DbWorker, local: &LocalCommand, base_seq: u64) -> UploadApproved {
        let schema_version = u32::try_from(worker.schema_version()).unwrap();
        self.approve_for_schema(local, base_seq, schema_version)
    }

    /// [`Self::approve`] with the schema version the header states.
    fn approve_for_schema(
        &self,
        local: &LocalCommand,
        base_seq: u64,
        schema_version: u32,
    ) -> UploadApproved {
        let meta = &local.meta;
        let meta = ImmutableMeta {
            command_id: *meta.command_id.as_bytes(),
            correlation_id: *meta.correlation_id.as_bytes(),
            causation_id: meta.causation_id.map(|id| *id.as_bytes()),
            actor_type: match meta.actor_type {
                ActorType::User => 1,
                other => panic!("these commands are a person's, got {other:?}"),
            },
            actor_id: meta.actor_id.clone(),
            idempotency_key: IdempotencyKey::parse(&meta.idempotency_key).unwrap(),
            issued_at: meta.issued_at.as_unix_micros(),
            device_id: self.device_id,
        };
        let fingerprint = self.keys.public().fingerprint;
        let header = ClearHeader {
            vault_id: self.vault_id,
            key_epoch: 1,
            object: ObjectKind::Envelope {
                idempotency_key_tag: self.tag(&meta.idempotency_key),
                immutable_metadata_commitment: meta.commitment().unwrap(),
                artifact_manifest_commitment: None,
                artifact_binding_commitment: None,
            },
            object_id: meta.command_id,
            device_id: self.device_id,
            device_key_fingerprint: fingerprint,
            nonce_domain: NonceDomain::derive(&self.vault_id, 1, &fingerprint, OBJECT_ENVELOPE),
            invocation_counter: 0,
            base_seq,
            payload_schema_version: local.payload_version,
            engine_version: db_worker::ENGINE_VERSION.to_owned(),
            schema_version,
        };
        let plaintext = EnvelopePlaintext {
            meta,
            write_set_hash: local.write_set_hash,
            delta_manifest: BoundManifest::empty(),
            payload: local.payload.clone(),
        };
        let container = seal_envelope(
            &self.key,
            &SealerIdentity {
                vault_id: self.vault_id,
                device_id: self.device_id,
                fingerprint,
            },
            &header,
            &plaintext.encode().unwrap(),
        )
        .unwrap();
        verify_before_upload(
            &container,
            &ReceiverOpener::for_producer(&self.key, self.chain),
            |key| self.tag(key),
        )
        .unwrap()
    }

    /// The receiver path at the position right after the grant.
    fn open(&self, (seq, bytes): (u64, Vec<u8>)) -> Opened {
        let position =
            EpochAtPosition::after_epoch_record(self.chain, &self.chain.epoch_head_id().unwrap())
                .unwrap();
        assert_eq!(
            classify_envelope(
                &bytes,
                db_worker::ENGINE_VERSION,
                std::slice::from_ref(&self.key),
                self.chain,
                Some(&position),
                |key| self.tag(key),
            ),
            Verdict::Valid
        );
        let container = parse_container(&bytes).unwrap();
        let opened = ReceiverOpener::at_position(&self.key, self.chain, &position)
            .open(&container)
            .unwrap();
        let header = container.header.clone();
        let plaintext = EnvelopePlaintext::decode(&opened).unwrap();
        Opened {
            seq,
            bytes,
            header,
            plaintext,
        }
    }

    fn checked<'o>(&self, opened: &'o Opened) -> PulledEnvelope<'o> {
        PulledEnvelope {
            seq: opened.seq,
            checked: check_envelope(&opened.header, &opened.plaintext, |key| self.tag(key))
                .unwrap(),
        }
    }
}

/// The one unpushed command of a vault.
fn only_local(worker: &DbWorker) -> LocalCommand {
    let mut local = worker.read_local_commands().unwrap();
    assert_eq!(local.len(), 1);
    local.remove(0)
}

fn copy_dek(dek: &Dek) -> Dek {
    let kek = derive_kek(
        b"synthetic",
        &generate_salt().unwrap(),
        &Profile::LegacyCompatibility.params(),
    )
    .unwrap();
    unwrap_dek(&kek, &wrap_dek(&kek, dek).unwrap()).unwrap()
}

/// Both vaults after their offline renames, and an empty log.
struct Conflict {
    founder: Founder,
    enrolled: Enrolled,
    b_dir: tempfile::TempDir,
    b: DbWorker,
    b_dek: Arc<Dek>,
    log: LogService,
    from_a: Uuid,
    from_b: Uuid,
}

impl Conflict {
    fn new() -> Self {
        let founder = Founder::armed();
        let enrolled = enroll(&founder);
        let b_dek = Arc::new(vault_crypto::generate_dek().unwrap());
        let (b_dir, b) = second_replica_keyed(&founder, &enrolled, &b_dek);
        let from_a = rename(&founder.worker, founder.account, "A");
        let from_b = rename(&b, founder.account, "B");
        let log = LogService::new(founder.vault_id(), enrolled.chain_a.clone());
        Self {
            founder,
            enrolled,
            b_dir,
            b,
            b_dek,
            log,
            from_a,
            from_b,
        }
    }

    fn sealer_a(&self) -> Sealer<'_> {
        sealer(
            self.founder.vault_id(),
            FOUNDER.device_id,
            &self.founder.secrets,
            &self.enrolled.chain_a,
        )
    }

    fn sealer_b(&self) -> Sealer<'_> {
        sealer(
            self.founder.vault_id(),
            SECOND_DEVICE_ID,
            &self.enrolled.enrollment.secrets,
            &self.enrolled.chain_b,
        )
    }

    /// Seal A's rename and push it onto the empty log.
    fn push_a(&mut self) -> (UploadApproved, u64) {
        let approved =
            self.sealer_a()
                .approve(&self.founder.worker, &only_local(&self.founder.worker), 0);
        let seq = self.log.push(0, &approved).unwrap();
        (approved, seq)
    }

    /// B tries its rename at the position it still holds, after A's was sequenced. Nothing
    /// records the attempt on B: the entry stays `Pending`.
    fn push_b_stale(&mut self) -> UploadApproved {
        let stale = self.sealer_b().approve(&self.b, &only_local(&self.b), 0);
        assert_eq!(
            self.log.push(0, &stale),
            Err(Refused::HeadMismatch { head_seq: 1 })
        );
        stale
    }

    fn pulled(&self) -> Opened {
        let mut page = self.log.pull(0);
        assert_eq!(page.len(), 1);
        self.sealer_b().open(page.remove(0))
    }

    /// B rebuilt from its base with `opened` applied and its own rename reconciled.
    fn rebase_b(&self, opened: &Opened) -> (Scratch<'_>, Executed) {
        let local = self.b.read_local_commands().unwrap();
        let mut scratch = self
            .b
            .rollback_to(0, &self.b_dir.path().join("b.scratch"))
            .unwrap();
        let (reconciled, executed) = reconcile_and_replay(
            &mut scratch,
            &[PulledLogEntry {
                envelope: self.sealer_b().checked(opened),
                container: &opened.bytes,
                result_ref: None,
            }],
            &local,
            &AcceptedEvidence::new(),
        )
        .unwrap();
        assert!(reconciled.settled.is_empty() && reconciled.unknown.is_empty());
        (scratch, executed)
    }
}

/// `None` only for a file that does not exist; any other read failure stops the test.
fn read_if_present(path: &Path) -> Option<Vec<u8>> {
    match std::fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("cannot read a vault file: {error}"),
    }
}

/// The vault file, its write-ahead log and its base image, as bytes on disk.
fn vault_files(worker: &DbWorker) -> [Option<Vec<u8>>; 3] {
    let mut wal = worker.db_path().as_os_str().to_owned();
    wal.push("-wal");
    let files = [
        read_if_present(worker.db_path()),
        read_if_present(&PathBuf::from(wal)),
        read_if_present(&base_image_path(worker.db_path())),
    ];
    assert!(files[0].is_some() && files[2].is_some());
    files
}

/// The `sync_base` row: position, image digest and state. `None` when there is none.
fn base_row(worker: &DbWorker) -> Option<(i64, Option<Vec<u8>>, String)> {
    let conn = worker.read_connection().unwrap();
    let mut stmt = conn
        .prepare("SELECT base_seq, base_digest, state FROM sync_base WHERE singleton = 1")
        .unwrap();
    let mut rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap();
    rows.next().map(Result::unwrap)
}

/// Every column of the queue that records what was queued and why.
fn queue_rows(worker: &DbWorker) -> Vec<(Uuid, String, Vec<u8>, Vec<u8>)> {
    let conn = worker.read_connection().unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT command_id, reason, envelope, audit_evidence
               FROM outbox_queue ORDER BY command_id",
        )
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// The commands the operation log records as caused by `cause`.
fn successors(worker: &DbWorker, cause: Uuid) -> Vec<Uuid> {
    let conn = worker.read_connection().unwrap();
    let mut stmt = conn
        .prepare("SELECT command_id FROM operation_log WHERE causation_id = ?1")
        .unwrap();
    stmt.query_map([cause], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// One column of the operation-log row of `command_id`.
fn logged<T: rusqlite::types::FromSql>(worker: &DbWorker, command_id: Uuid, column: &str) -> T {
    worker
        .read_connection()
        .unwrap()
        .query_row(
            &format!("SELECT {column} FROM operation_log WHERE command_id = ?1"),
            [command_id],
            |r| r.get(0),
        )
        .unwrap()
}

/// The queued commands: id, reason and the decoded command.
fn queued(worker: &DbWorker) -> Vec<(Uuid, String, WriteCommand)> {
    let conn = worker.read_connection().unwrap();
    let mut stmt = conn
        .prepare("SELECT command_id, reason, envelope FROM outbox_queue ORDER BY command_id")
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, Vec<u8>>(2)?)))
        .unwrap()
        .map(|row| {
            let (id, reason, envelope) = row.unwrap();
            let plaintext = EnvelopePlaintext::decode(&envelope).unwrap();
            let command = decode_payload(PAYLOAD_SCHEMA_VERSION, &plaintext.payload).unwrap();
            (id, reason, command)
        })
        .collect()
}

/// The `causation_id` of each operation-log row of `command_id`.
fn causes(worker: &DbWorker, command_id: Uuid) -> Vec<Option<Uuid>> {
    let conn = worker.read_connection().unwrap();
    let mut stmt = conn
        .prepare("SELECT causation_id FROM operation_log WHERE command_id = ?1")
        .unwrap();
    stmt.query_map([command_id], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn assert_renames(command: &WriteCommand, account: AccountId, expected: &str) {
    match command {
        WriteCommand::UpdateAccount { id, name } => {
            assert_eq!((*id, name.as_str()), (account, expected));
        }
        other => panic!("expected the rename, got {other:?}"),
    }
}

/// T1. The retained bytes are the ones the log holds. Nothing records the entry as bound.
#[test]
fn t1_the_founders_sealed_rename_passes_the_producer_check_and_is_sequenced_first() {
    let mut conflict = Conflict::new();
    let (approved, seq) = conflict.push_a();
    assert_eq!(seq, 1);
    assert_eq!(conflict.log.pull(0), [(1, approved.bytes().to_vec())]);
    assert_eq!(
        only_local(&conflict.founder.worker).entry,
        OutboxEntryState::Pending
    );
}

/// T2. The head comparison is the test log's; the envelope and the identity checks are not.
#[test]
fn t2_the_second_devices_stale_push_is_a_head_mismatch_and_sequences_nothing() {
    let mut conflict = Conflict::new();
    conflict.push_a();
    let live = vault_files(&conflict.b);
    conflict.push_b_stale();
    assert!(vault_files(&conflict.b) == live, "the live vault changed");
    assert_eq!(conflict.log.head_seq(), 1);
    assert_eq!(
        outbox(&conflict.b),
        [(conflict.from_b, "Pending".to_owned())]
    );
}

/// T3. `apply_pulled` refuses an envelope whose write set it does not reproduce.
#[test]
fn t3_the_pulled_rename_opens_at_its_position_and_reproduces_its_write_set() {
    let mut conflict = Conflict::new();
    conflict.push_a();
    let opened = conflict.pulled();
    assert_eq!(
        opened.plaintext.meta.command_id,
        *conflict.from_a.as_bytes()
    );

    let mut scratch = conflict
        .b
        .rollback_to(0, &conflict.b_dir.path().join("b.scratch"))
        .unwrap();
    scratch
        .apply_pulled(&[conflict.sealer_b().checked(&opened)])
        .unwrap();
    assert_eq!(scratch.head_seq(), 1);
    assert_eq!(
        account_name(scratch.worker(), conflict.founder.account),
        "A"
    );
}

/// T4. The queued bytes name the vault's node id, not the enrolled Sync device id, so they are
/// not an upload: under the header of B's own upload the receiver check refuses them.
#[test]
fn t4_the_other_rename_queues_queue_choose_with_both_values_readable() {
    let mut conflict = Conflict::new();
    conflict.push_a();
    let live = vault_files(&conflict.b);
    let row = base_row(&conflict.b);
    let stale = conflict.push_b_stale();
    let opened = conflict.pulled();

    let (scratch, executed) = conflict.rebase_b(&opened);

    assert!(executed.replayed.is_empty());
    let planned: Vec<_> = executed
        .plan
        .queued()
        .map(|(command, cause, reason)| (command.command_id, cause, reason))
        .collect();
    assert_eq!(
        planned,
        [(conflict.from_b, QueueCause::Touched, QueueReason::Choose)]
    );
    let rebuilt = scratch.worker();
    let account = conflict.founder.account;
    assert_eq!(account_name(rebuilt, account), "A");
    let held = queued(rebuilt);
    assert_eq!(held.len(), 1);
    assert_eq!(
        (held[0].0, held[0].1.as_str()),
        (conflict.from_b, "queue_choose")
    );
    assert_renames(&held[0].2, account, "B");
    assert_eq!(causes(rebuilt, conflict.from_a).len(), 1);
    assert!(causes(rebuilt, conflict.from_b).is_empty());
    assert!(outbox(rebuilt).is_empty());

    let node: Uuid = logged(&conflict.b, conflict.from_b, "node_id");
    let kept = EnvelopePlaintext::decode(&queue_rows(rebuilt)[0].2).unwrap();
    assert_eq!(kept.meta.device_id, *node.as_bytes());
    assert_ne!(kept.meta.device_id, SECOND_DEVICE_ID);
    let uploaded = parse_container(stale.bytes()).unwrap().header;
    assert_eq!(uploaded.device_id, SECOND_DEVICE_ID);
    let by_b = conflict.sealer_b();
    assert!(matches!(
        check_envelope(&uploaded, &kept, |key| by_b.tag(key)),
        Err(ReceiverError::DeviceMismatch)
    ));

    drop(scratch);
    assert!(vault_files(&conflict.b) == live, "the live vault changed");
    assert_eq!(base_row(&conflict.b), row);
}

/// T5. The rebuilt vault is finished by the production steps (preservation, class-3 overlay and
/// effects, `into_swap`) and the two files it hands over are **copied** into a directory of their
/// own. That is not the swap, and reopening the copy is not a restart of an installed vault. The
/// choice is composed here from the queued row (ADR 0073 1.2) and dispatched once: there is no
/// `keep_queued`, and nothing here shows that a client would not choose twice.
#[test]
fn t5_a_queued_rename_dispatched_again_is_still_there_once_after_a_reopen() {
    let mut conflict = Conflict::new();
    conflict.push_a();
    let live = vault_files(&conflict.b);
    let row = base_row(&conflict.b);
    let position = row.as_ref().map(|row| row.0);
    assert_eq!(position, Some(0));
    conflict.push_b_stale();
    let opened = conflict.pulled();
    let account = conflict.founder.account;

    let image = conflict.b.capture_preservation().unwrap();
    let (mut scratch, _) = conflict.rebase_b(&opened);
    // The base image was copied before B recorded its position, so a rebuilt vault records none
    // until the overlay carries the live row; `into_swap` then moves it to the new head.
    assert_eq!(base_row(scratch.worker()), None);
    scratch.overlay_class3(&image).unwrap();
    assert_eq!(base_row(scratch.worker()), row);
    scratch.apply_pulled_class3_effects().unwrap();
    let inputs = scratch.into_swap().unwrap();
    assert_eq!((inputs.old_base_seq, inputs.head_seq), (0, 1));

    let pair = tempfile::tempdir().unwrap();
    let path = pair.path().join("b.vault");
    let base = base_image_path(&path);
    std::fs::create_dir_all(base.parent().unwrap()).unwrap();
    std::fs::copy(&inputs.scratch_path, &path).unwrap();
    std::fs::copy(&inputs.new_base_path, &base).unwrap();
    let open = || {
        let worker = DbWorker::open_with_raw_key(&path, copy_dek(&conflict.b_dek)).unwrap();
        assert_eq!(
            worker.base_image_status().unwrap(),
            BaseImageStatus::Ready { base_seq: 1 }
        );
        worker
    };

    let finished = open();
    assert_eq!(account_name(&finished, account), "A");
    assert!(outbox(&finished).is_empty());
    let audit = queue_rows(&finished);
    let held = queued(&finished);
    assert_eq!(held.len(), 1);
    let (queued_id, _, command) = held.into_iter().next().unwrap();
    assert_eq!(queued_id, conflict.from_b);
    assert!(successors(&finished, queued_id).is_empty());

    let mut choice = meta();
    choice.causation_id = Some(queued_id);
    let keep_id = choice.command_id;
    let outcome = finished.dispatch(choice, command).unwrap();
    assert!(matches!(outcome, Outcome::Applied { .. }));
    drop(finished);

    let reopened = open();
    assert_eq!(account_name(&reopened, account), "B");
    assert_eq!(successors(&reopened, queued_id), [keep_id]);
    assert_eq!(outbox(&reopened), [(keep_id, "Pending".to_owned())]);
    let applied_on: Option<i64> = logged(&reopened, keep_id, "applied_base_seq");
    assert_eq!(applied_on, Some(1));
    // The queued row and its evidence stay: nothing marks the group resolved.
    assert_eq!(queue_rows(&reopened), audit);
    assert_eq!(causes(&reopened, conflict.from_a).len(), 1);
    assert!(causes(&reopened, conflict.from_b).is_empty());
    drop(reopened);

    assert!(vault_files(&conflict.b) == live, "the live vault changed");
    assert_eq!(base_row(&conflict.b), row);
}

/// T6. The replay decision is `decide_push`, and the retry reuses the approval still held in
/// memory: nothing here survives a lost acknowledgement or a reopen. The second pull is refused by
/// the rebase, since no client cursor exists that would not ask for it.
#[test]
fn t6_an_exact_retry_keeps_its_seq_and_the_same_entry_is_not_applied_twice() {
    let mut conflict = Conflict::new();
    let (approved, seq) = conflict.push_a();
    assert_eq!(conflict.log.push(0, &approved), Ok(seq));
    assert_eq!(conflict.log.head_seq(), 1);

    let live = vault_files(&conflict.b);
    let opened = conflict.pulled();
    let mut scratch = conflict
        .b
        .rollback_to(0, &conflict.b_dir.path().join("b.scratch"))
        .unwrap();
    let entry = conflict.sealer_b().checked(&opened);
    scratch.apply_pulled(&[entry]).unwrap();
    let refused = scratch.apply_pulled(&[entry]).unwrap_err();
    assert!(
        matches!(
            refused,
            RebaseError::OutOfOrder {
                expected: 2,
                got: 1
            }
        ),
        "{refused:?}"
    );
    assert_eq!(causes(scratch.worker(), conflict.from_a).len(), 1);
    drop(scratch);
    assert!(vault_files(&conflict.b) == live, "the live vault changed");
}

/// One command's committed outbox state, saved bytes and `bound_seq`, or `None` once the entry is
/// gone.
type OutboxRow = Option<(String, Option<Vec<u8>>, Option<i64>)>;

fn outbox_row(worker: &DbWorker, command_id: Uuid) -> OutboxRow {
    worker
        .read_connection()
        .unwrap()
        .query_row(
            "SELECT state, sealed_container, bound_seq FROM sync_outbox WHERE command_id = ?1",
            [command_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .unwrap()
}

/// The committed next counter of every context this key has reserved in.
fn next_counters(worker: &DbWorker, keys: &DeviceKeys) -> Vec<i64> {
    let conn = worker.read_connection().unwrap();
    let mut stmt = conn
        .prepare("SELECT next_counter FROM sync_counter_register WHERE fingerprint = ?1")
        .unwrap();
    stmt.query_map([*keys.public().fingerprint.as_bytes()], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// What had been committed, read on another connection, when a send reached the service.
struct Sent {
    base_seq: u64,
    bytes: Vec<u8>,
    row: OutboxRow,
    counters: Vec<i64>,
}

/// What a pull shows at position 1, where the pushed envelope was accepted.
enum Tail {
    /// What the log holds.
    Honest,
    /// Nothing.
    Omitted,
    /// Another envelope.
    Replaced(Vec<u8>),
}

fn refusal(refused: Refused) -> LogError {
    match refused {
        Refused::HeadMismatch { head_seq } => LogError::HeadMismatch { head_seq },
        Refused::ProtocolFork => LogError::ProtocolFork,
    }
}

/// The in-memory log behind the client's interface. It can drop the answer to a push **after**
/// the log has handled it, and can misreport position 1 on a pull.
struct Wire<'a> {
    log: &'a mut LogService,
    worker: &'a DbWorker,
    keys: &'a DeviceKeys,
    command_id: Uuid,
    lose_answer: bool,
    tail: Tail,
    sent: Vec<Sent>,
    /// Whether a push has been answered with an acceptance.
    answered: bool,
    /// The outbox row, read on another connection, at the first pull after that answer.
    row_at_pull: Option<OutboxRow>,
}

impl ClientLog for Wire<'_> {
    fn push_batch_max(&self) -> usize {
        64
    }

    fn push(
        &mut self,
        base_seq: u64,
        approved: &[UploadApproved],
    ) -> Result<Vec<Accepted>, LogError> {
        let [approved] = approved else {
            panic!("this wire carries one envelope, got {}", approved.len());
        };
        self.sent.push(Sent {
            base_seq,
            bytes: approved.bytes().to_vec(),
            row: outbox_row(self.worker, self.command_id),
            counters: next_counters(self.worker, self.keys),
        });
        let answer = self.log.push(base_seq, approved);
        if self.lose_answer {
            return Err(LogError::ResponseLost);
        }
        self.answered |= answer.is_ok();
        answer
            .map(|seq| {
                vec![Accepted {
                    seq,
                    result_ref: None,
                }]
            })
            .map_err(refusal)
    }

    fn pull(&mut self, after_seq: u64) -> Result<Vec<PulledEntry>, LogError> {
        if self.answered && self.row_at_pull.is_none() {
            self.row_at_pull = Some(outbox_row(self.worker, self.command_id));
        }
        let mut page: Vec<PulledEntry> = self
            .log
            .pull(after_seq)
            .into_iter()
            .map(|(seq, envelope)| PulledEntry { seq, envelope })
            .collect();
        match &self.tail {
            Tail::Honest => {}
            Tail::Omitted => page.retain(|entry| entry.seq != 1),
            Tail::Replaced(other) => {
                for entry in page.iter_mut().filter(|entry| entry.seq == 1) {
                    entry.envelope.clone_from(other);
                }
            }
        }
        Ok(page)
    }
}

/// What position 1 shows when the retry pulls it.
#[derive(Clone, Copy)]
enum AfterRetry {
    Honest,
    Omitted,
    Replaced,
}

/// B pushes its rename, the log accepts it and the answer is lost; B reopens and pushes again.
/// The entry is cleared only if the pulled position 1 holds the saved envelope.
fn lose_the_answer_then_retry(after_retry: AfterRetry) {
    let founder = Founder::armed();
    let enrolled = enroll(&founder);
    let dek = Arc::new(vault_crypto::generate_dek().unwrap());
    let (dir, worker) = second_replica_keyed(&founder, &enrolled, &dek);
    let command_id = rename(&worker, founder.account, "B");
    let mut log = LogService::new(founder.vault_id(), enrolled.chain_a.clone());
    let b = sealer(
        founder.vault_id(),
        SECOND_DEVICE_ID,
        &enrolled.enrollment.secrets,
        &enrolled.chain_b,
    );
    let device = PushDevice {
        device_id: b.device_id,
        keys: &b.keys,
        epoch_key: &b.key,
        tag_secret: &b.secret,
        chain: b.chain,
    };
    // The witness outlives the reopen, as the platform's does.
    let witness = MockWitness::new();

    let mut wire = Wire {
        log: &mut log,
        worker: &worker,
        keys: &b.keys,
        command_id,
        lose_answer: true,
        tail: Tail::Honest,
        sent: Vec::new(),
        answered: false,
        row_at_pull: None,
    };
    assert_eq!(
        push_pending(&worker, &mut wire, &device, &witness),
        Err(PushError::Log(LogError::ResponseLost))
    );
    assert_eq!(wire.sent.len(), 1);
    let first = wire.sent.remove(0);
    let approved = Some(("Approved".to_owned(), Some(first.bytes.clone()), None));
    assert_eq!(first.base_seq, 0);
    assert_eq!(first.row, approved, "committed before the first send");
    assert_eq!(first.counters, [1], "reserved before the first send");
    let sent_header = parse_container(&first.bytes).unwrap().header;
    assert_eq!(
        sent_header.invocation_counter, 0,
        "the register is past every saved counter"
    );
    assert_eq!(outbox_row(&worker, command_id), approved);
    assert_eq!(log.head_seq(), 1, "the service had accepted it");

    drop(worker);
    let path = dir.path().join("b.vault");
    let worker = DbWorker::open_with_raw_key(&path, copy_dek(&dek)).unwrap();
    assert_eq!(outbox_row(&worker, command_id), approved);

    let (tail, expected) = match after_retry {
        AfterRetry::Honest => (Tail::Honest, Ok(vec![Confirmed { command_id, seq: 1 }])),
        AfterRetry::Omitted => (
            Tail::Omitted,
            Err(PushError::LostWrite { command_id, seq: 1 }),
        ),
        AfterRetry::Replaced => {
            // A's rename, properly sealed for the same position: valid, but not B's.
            rename(&founder.worker, founder.account, "A");
            let a = sealer(
                founder.vault_id(),
                FOUNDER.device_id,
                &founder.secrets,
                &enrolled.chain_a,
            );
            let other = a.approve(&founder.worker, &only_local(&founder.worker), 0);
            (
                Tail::Replaced(other.bytes().to_vec()),
                Err(PushError::Fork { command_id, seq: 1 }),
            )
        }
    };
    let bound = Some(("Bound".to_owned(), Some(first.bytes.clone()), Some(1)));
    let left = match after_retry {
        AfterRetry::Honest => None,
        AfterRetry::Omitted | AfterRetry::Replaced => bound.clone(),
    };

    let mut wire = Wire {
        log: &mut log,
        worker: &worker,
        keys: &b.keys,
        command_id,
        lose_answer: false,
        tail,
        sent: Vec::new(),
        answered: false,
        row_at_pull: None,
    };
    assert_eq!(
        push_pending(&worker, &mut wire, &device, &witness),
        expected
    );
    assert_eq!(wire.sent.len(), 1);
    assert_eq!(wire.sent[0].base_seq, 0);
    assert!(wire.sent[0].bytes == first.bytes, "the retry sealed again");
    assert_eq!(wire.sent[0].counters, [1], "the retry reserved again");
    assert_eq!(
        wire.row_at_pull,
        Some(bound),
        "Bound and committed when the accepted position is pulled"
    );
    assert_eq!(log.head_seq(), 1, "one append");
    assert_eq!(next_counters(&worker, &b.keys), [1]);
    assert_eq!(outbox_row(&worker, command_id), left);
    // The base moves to the accepted head only with the confirmation.
    let base_seq = if left.is_none() { 1 } else { 0 };
    assert_eq!(
        base_row(&worker).map(|(seq, _, state)| (seq, state)),
        Some((base_seq, "Ready".to_owned()))
    );

    drop(worker);
    let worker = DbWorker::open_with_raw_key(&path, copy_dek(&dek)).unwrap();
    assert_eq!(outbox_row(&worker, command_id), left);
    assert_eq!(account_name(&worker, founder.account), "B");
}

#[test]
fn a_push_whose_answer_is_lost_is_retried_after_reopen_and_cleared_only_once_pulled() {
    lose_the_answer_then_retry(AfterRetry::Honest);
}

#[test]
fn a_bound_command_missing_from_the_pulled_log_is_kept_as_a_lost_write() {
    lose_the_answer_then_retry(AfterRetry::Omitted);
}

#[test]
fn a_different_envelope_at_the_bound_position_is_a_fork_and_keeps_the_command() {
    lose_the_answer_then_retry(AfterRetry::Replaced);
}

/// A log that counts its calls and answers every push with `seq`.
struct Answers {
    seq: u64,
    pushes: usize,
    pulls: usize,
}

impl ClientLog for Answers {
    /// The smallest limit the protocol allows.
    fn push_batch_max(&self) -> usize {
        1
    }

    fn push(&mut self, _: u64, _: &[UploadApproved]) -> Result<Vec<Accepted>, LogError> {
        self.pushes += 1;
        Ok(vec![Accepted {
            seq: self.seq,
            result_ref: None,
        }])
    }

    fn pull(&mut self, _: u64) -> Result<Vec<PulledEntry>, LogError> {
        self.pulls += 1;
        Ok(Vec::new())
    }
}

/// What one push answered, the outbox it left and the register's next counters.
type PushedOnce = (
    Result<Vec<Confirmed>, PushError>,
    Vec<(Uuid, String)>,
    Vec<i64>,
);

/// B with `renames` unpushed renames, pushed once against `log`.
fn push_b_once(renames: &[&str], witnessed: Option<u64>, log: &mut Answers) -> PushedOnce {
    let founder = Founder::armed();
    let enrolled = enroll(&founder);
    let (_dir, worker) = second_replica(&founder, &enrolled);
    for name in renames {
        rename(&worker, founder.account, name);
    }
    let b = sealer(
        founder.vault_id(),
        SECOND_DEVICE_ID,
        &enrolled.enrollment.secrets,
        &enrolled.chain_b,
    );
    let device = PushDevice {
        device_id: b.device_id,
        keys: &b.keys,
        epoch_key: &b.key,
        tag_secret: &b.secret,
        chain: b.chain,
    };
    let witness = MockWitness::new();
    if let Some(next) = witnessed {
        witness
            .advance_counter(
                &CounterContext {
                    vault_id: founder.vault_id(),
                    key_epoch: 1,
                    fingerprint: *b.keys.public().fingerprint.as_bytes(),
                    object_type: OBJECT_ENVELOPE,
                },
                next,
            )
            .unwrap();
    }
    let result = push_pending(&worker, log, &device, &witness);
    (result, outbox(&worker), next_counters(&worker, &b.keys))
}

/// The log takes one envelope per push here, so two unsealed commands do not fit in one.
#[test]
fn a_second_unsealed_command_is_refused_before_anything_is_reserved_or_sent() {
    let mut log = Answers {
        seq: 1,
        pushes: 0,
        pulls: 0,
    };
    let (result, rows, counters) = push_b_once(&["B", "C"], None, &mut log);
    assert_eq!(result, Err(PushError::Unsupported));
    assert_eq!((log.pushes, log.pulls), (0, 0));
    assert!(rows.iter().all(|(_, state)| state == "Pending"), "{rows:?}");
    assert_eq!(rows.len(), 2);
    assert!(counters.is_empty());
}

/// The witness has seen a counter the register has no record of, as after a restore.
#[test]
fn a_register_behind_its_witness_seals_and_sends_nothing() {
    let mut log = Answers {
        seq: 1,
        pushes: 0,
        pulls: 0,
    };
    let (result, rows, counters) = push_b_once(&["B"], Some(3), &mut log);
    assert_eq!(
        result,
        Err(PushError::Counter(NonceError::NonceStateLost(
            LostReason::RegisterMissing
        )))
    );
    assert_eq!((log.pushes, log.pulls), (0, 0));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, "Pending");
    assert!(counters.is_empty());
}

/// The command was recorded (`Pending`) or sealed (`Approved`) by another version of the app.
#[test]
fn a_command_from_another_engine_or_schema_version_is_refused_before_reserve_or_send() {
    let founder = Founder::armed();
    let enrolled = enroll(&founder);
    let (_dir, worker) = second_replica(&founder, &enrolled);
    let command_id = rename(&worker, founder.account, "B");
    let b = sealer(
        founder.vault_id(),
        SECOND_DEVICE_ID,
        &enrolled.enrollment.secrets,
        &enrolled.chain_b,
    );
    let device = PushDevice {
        device_id: b.device_id,
        keys: &b.keys,
        epoch_key: &b.key,
        tag_secret: &b.secret,
        chain: b.chain,
    };
    let witness = MockWitness::new();
    // Answers a position that does not follow the base, so a push that sends stays `Approved`.
    let mut log = Answers {
        seq: 5,
        pushes: 0,
        pulls: 0,
    };
    let record = |engine: &str, schema: i64| {
        worker
            .read_connection()
            .unwrap()
            .execute(
                "UPDATE operation_log SET engine_version = ?2, vault_schema_version = ?3
                  WHERE command_id = ?1",
                rusqlite::params![command_id, engine, schema],
            )
            .unwrap();
    };
    worker
        .read_connection()
        .unwrap()
        .execute_batch("DROP TRIGGER operation_log_no_update;")
        .unwrap();
    let engine_now = db_worker::ENGINE_VERSION;
    let schema_now = worker.schema_version();

    for (engine, schema) in [
        ("dohflow-engine-0", schema_now),
        (engine_now, schema_now - 1),
    ] {
        record(engine, schema);
        assert_eq!(
            push_pending(&worker, &mut log, &device, &witness),
            Err(PushError::VersionMismatch)
        );
        assert_eq!(log.pushes, 0);
        assert_eq!(outbox(&worker), [(command_id, "Pending".to_owned())]);
        assert!(next_counters(&worker, &b.keys).is_empty());
    }

    // With the versions back the same command is sealed, sent and left `Approved`.
    record(engine_now, schema_now);
    assert!(matches!(
        push_pending(&worker, &mut log, &device, &witness),
        Err(PushError::Fork { .. })
    ));
    let saved = outbox_row(&worker, command_id)
        .and_then(|(_, bytes, _)| bytes)
        .unwrap();

    let other_engine: fn(&mut ClearHeader) = |h| h.engine_version = "dohflow-engine-0".to_owned();
    let other_schema: fn(&mut ClearHeader) = |h| h.schema_version -= 1;
    for change in [other_engine, other_schema] {
        let container = parse_container(&saved).unwrap();
        let mut header = container.header.clone();
        change(&mut header);
        let other = encode_container(&header, container.ciphertext).unwrap();
        worker
            .read_connection()
            .unwrap()
            .execute(
                "UPDATE sync_outbox SET sealed_container = ?2 WHERE command_id = ?1",
                rusqlite::params![command_id, other],
            )
            .unwrap();
        assert_eq!(
            push_pending(&worker, &mut log, &device, &witness),
            Err(PushError::VersionMismatch)
        );
        assert_eq!((log.pushes, log.pulls), (1, 0), "only the control was sent");
        assert_eq!(outbox(&worker), [(command_id, "Approved".to_owned())]);
        assert_eq!(next_counters(&worker, &b.keys), [1]);
    }
}

/// A rebase can leave a `Bound` entry below the base. It is confirmed without moving the base.
#[test]
fn a_bound_command_below_the_base_is_confirmed_and_the_base_stays() {
    let founder = Founder::armed();
    let enrolled = enroll(&founder);
    let (_dir, worker) = second_replica(&founder, &enrolled);
    let command_id = rename(&worker, founder.account, "B");
    let mut log = LogService::new(founder.vault_id(), enrolled.chain_a.clone());
    let b = sealer(
        founder.vault_id(),
        SECOND_DEVICE_ID,
        &enrolled.enrollment.secrets,
        &enrolled.chain_b,
    );
    let device = PushDevice {
        device_id: b.device_id,
        keys: &b.keys,
        epoch_key: &b.key,
        tag_secret: &b.secret,
        chain: b.chain,
    };
    let witness = MockWitness::new();
    let mut wire = Wire {
        log: &mut log,
        worker: &worker,
        keys: &b.keys,
        command_id,
        lose_answer: false,
        tail: Tail::Omitted,
        sent: Vec::new(),
        answered: false,
        row_at_pull: None,
    };
    assert_eq!(
        push_pending(&worker, &mut wire, &device, &witness),
        Err(PushError::LostWrite { command_id, seq: 1 })
    );

    worker
        .read_connection()
        .unwrap()
        .execute("UPDATE sync_base SET base_seq = 2 WHERE singleton = 1", [])
        .unwrap();
    wire.tail = Tail::Honest;
    assert_eq!(
        push_pending(&worker, &mut wire, &device, &witness),
        Ok(vec![Confirmed { command_id, seq: 1 }])
    );
    assert_eq!(wire.sent.len(), 1, "a Bound entry is not sent again");
    assert_eq!(outbox_row(&worker, command_id), None);
    assert_eq!(base_row(&worker).map(|(seq, _, _)| seq), Some(2));
}

#[test]
fn a_position_that_does_not_follow_the_base_is_a_fork_and_is_not_bound() {
    let mut log = Answers {
        seq: 5,
        pushes: 0,
        pulls: 0,
    };
    let (result, rows, counters) = push_b_once(&["B"], None, &mut log);
    assert!(
        matches!(result, Err(PushError::Fork { seq: 5, .. })),
        "{result:?}"
    );
    assert_eq!((log.pushes, log.pulls), (1, 0));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, "Approved");
    assert_eq!(counters, [1]);
}

/// The second device with its sealing material and an empty log, before any rename.
struct Offline {
    founder: Founder,
    enrolled: Enrolled,
    dir: tempfile::TempDir,
    dek: Arc<Dek>,
    worker: DbWorker,
    log: LogService,
    witness: MockWitness,
}

impl Offline {
    fn new() -> Self {
        let founder = Founder::armed();
        let enrolled = enroll(&founder);
        let dek = Arc::new(vault_crypto::generate_dek().unwrap());
        let (dir, worker) = second_replica_keyed(&founder, &enrolled, &dek);
        let log = LogService::new(founder.vault_id(), enrolled.chain_a.clone());
        Self {
            founder,
            enrolled,
            dir,
            dek,
            worker,
            log,
            witness: MockWitness::new(),
        }
    }

    fn rename(&self, name: &str) -> Uuid {
        rename(&self.worker, self.founder.account, name)
    }

    /// Close B's vault and open it again. The log and the witness live on.
    fn reopen(self) -> Self {
        let Self {
            founder,
            enrolled,
            dir,
            dek,
            worker,
            log,
            witness,
        } = self;
        drop(worker);
        let worker =
            DbWorker::open_with_raw_key(dir.path().join("b.vault"), copy_dek(&dek)).unwrap();
        Self {
            founder,
            enrolled,
            dir,
            dek,
            worker,
            log,
            witness,
        }
    }

    fn sealer(&self) -> Sealer<'_> {
        sealer(
            self.founder.vault_id(),
            SECOND_DEVICE_ID,
            &self.enrolled.enrollment.secrets,
            &self.enrolled.chain_b,
        )
    }

    /// One push of B's outbox, and what each request it made carried.
    fn push(&mut self, plan: Plan) -> (Result<Vec<Confirmed>, PushError>, Vec<Request>) {
        let b = sealer(
            self.founder.vault_id(),
            SECOND_DEVICE_ID,
            &self.enrolled.enrollment.secrets,
            &self.enrolled.chain_b,
        );
        let device = PushDevice {
            device_id: b.device_id,
            keys: &b.keys,
            epoch_key: &b.key,
            tag_secret: &b.secret,
            chain: b.chain,
        };
        let mut batches = Batches {
            log: &mut self.log,
            worker: &self.worker,
            plan,
            requests: Vec::new(),
        };
        let result = push_pending(&self.worker, &mut batches, &device, &self.witness);
        let requests = batches.requests;
        (result, requests)
    }

    fn counters(&self) -> Vec<i64> {
        next_counters(&self.worker, &self.sealer().keys)
    }

    fn states(&self) -> Vec<(Uuid, String)> {
        outbox(&self.worker)
    }

    fn base(&self) -> Option<(i64, String)> {
        base_row(&self.worker).map(|(seq, _, state)| (seq, state))
    }
}

/// What one [`Batches`] push does.
#[derive(Clone, Copy)]
struct Plan {
    max: usize,
    /// Drop the answer **after** the log has handled the push.
    lose_answer: bool,
    /// Leave this position out of every pull.
    omit: Option<u64>,
    /// Flip the last byte of the envelope pulled from this position.
    flip: Option<u64>,
}

const HONEST: Plan = Plan {
    max: 64,
    lose_answer: false,
    omit: None,
    flip: None,
};

/// One push request, with what was committed for its envelopes when it reached the service.
struct Request {
    base_seq: u64,
    envelopes: Vec<Vec<u8>>,
    rows: Vec<OutboxRow>,
}

/// The in-memory log behind the client's interface, for pushes of any size.
struct Batches<'a> {
    log: &'a mut LogService,
    worker: &'a DbWorker,
    plan: Plan,
    requests: Vec<Request>,
}

impl ClientLog for Batches<'_> {
    fn push_batch_max(&self) -> usize {
        self.plan.max
    }

    fn push(
        &mut self,
        base_seq: u64,
        approved: &[UploadApproved],
    ) -> Result<Vec<Accepted>, LogError> {
        let rows = approved
            .iter()
            .map(|one| {
                let header = parse_container(one.bytes()).unwrap().header;
                outbox_row(self.worker, Uuid::from_bytes(header.object_id))
            })
            .collect();
        self.requests.push(Request {
            base_seq,
            envelopes: approved.iter().map(|one| one.bytes().to_vec()).collect(),
            rows,
        });
        let answer = self.log.push_batch(base_seq, approved);
        if self.plan.lose_answer {
            return Err(LogError::ResponseLost);
        }
        answer
            .map(|seqs| {
                seqs.into_iter()
                    .map(|seq| Accepted {
                        seq,
                        result_ref: None,
                    })
                    .collect()
            })
            .map_err(refusal)
    }

    fn pull(&mut self, after_seq: u64) -> Result<Vec<PulledEntry>, LogError> {
        Ok(self
            .log
            .pull(after_seq)
            .into_iter()
            .filter(|(seq, _)| Some(*seq) != self.plan.omit)
            .map(|(seq, mut envelope)| {
                if Some(seq) == self.plan.flip {
                    *envelope.last_mut().unwrap() ^= 1;
                }
                PulledEntry { seq, envelope }
            })
            .collect())
    }
}

/// The command id, counter and base position each envelope's header names.
fn headers(envelopes: &[Vec<u8>]) -> Vec<(Uuid, u64, u64)> {
    envelopes
        .iter()
        .map(|bytes| {
            let header = parse_container(bytes).unwrap().header;
            (
                Uuid::from_bytes(header.object_id),
                header.invocation_counter,
                header.base_seq,
            )
        })
        .collect()
}

#[test]
fn two_offline_commands_go_in_one_push_and_settle_in_order_after_a_lost_answer() {
    let mut b = Offline::new();
    let first = b.rename("B");
    let second = b.rename("C");
    assert!(b.counters().is_empty(), "applying reserves nothing");

    let (result, requests) = b.push(Plan {
        lose_answer: true,
        ..HONEST
    });
    assert_eq!(result, Err(PushError::Log(LogError::ResponseLost)));
    let [sent] = requests.as_slice() else {
        panic!("one request, got {}", requests.len());
    };
    assert_eq!(sent.base_seq, 0);
    assert_eq!(headers(&sent.envelopes), [(first, 0, 0), (second, 1, 0)]);
    let approved: Vec<OutboxRow> = sent
        .envelopes
        .iter()
        .map(|bytes| Some(("Approved".to_owned(), Some(bytes.clone()), None)))
        .collect();
    assert_eq!(sent.rows, approved, "both committed before the send");
    assert_eq!(b.counters(), [2]);
    assert_eq!(b.log.head_seq(), 2, "the service had accepted both");

    let mut b = b.reopen();
    let saved = sent.envelopes.clone();

    // A log that now takes fewer per push than were saved gets nothing.
    let (result, requests) = b.push(Plan { max: 1, ..HONEST });
    assert_eq!(result, Err(PushError::Unsupported));
    assert!(requests.is_empty());

    // The retry sends the saved bytes. The second position is missing from the pull, so neither
    // command is removed.
    let (result, requests) = b.push(Plan {
        omit: Some(2),
        ..HONEST
    });
    assert_eq!(
        result,
        Err(PushError::LostWrite {
            command_id: second,
            seq: 2
        })
    );
    assert_eq!(requests.len(), 1);
    assert!(requests[0].envelopes == saved, "the retry sealed again");
    assert_eq!(b.counters(), [2], "the retry reserved again");
    assert_eq!(
        b.states(),
        [(first, "Bound".to_owned()), (second, "Bound".to_owned())]
    );
    assert_eq!(b.base(), Some((0, "Ready".to_owned())));

    let (result, requests) = b.push(HONEST);
    assert_eq!(
        result,
        Ok(vec![
            Confirmed {
                command_id: first,
                seq: 1
            },
            Confirmed {
                command_id: second,
                seq: 2
            },
        ])
    );
    assert!(requests.is_empty(), "a Bound entry is not sent again");
    assert!(b.states().is_empty());
    assert_eq!(b.base(), Some((2, "Ready".to_owned())));
    assert_eq!(b.counters(), [2]);
    assert_eq!(
        b.log.pull(0),
        [(1, saved[0].clone()), (2, saved[1].clone())]
    );
    assert_eq!(account_name(&b.worker, b.founder.account), "C");
}

/// The second command is recorded after the first was sealed and sent. It cannot join the saved
/// push, and on the old base the log refuses it: what follows is the rebase below.
#[test]
fn a_command_recorded_after_a_lost_answer_is_not_sent_with_the_saved_push() {
    let mut b = Offline::new();
    let first = b.rename("B");
    let (result, requests) = b.push(Plan {
        lose_answer: true,
        ..HONEST
    });
    assert_eq!(result, Err(PushError::Log(LogError::ResponseLost)));
    let saved = requests[0].envelopes.clone();
    let second = b.rename("C");

    let (result, requests) = b.push(HONEST);
    assert_eq!(
        result,
        Ok(vec![Confirmed {
            command_id: first,
            seq: 1
        }])
    );
    assert_eq!(requests.len(), 1);
    assert!(requests[0].envelopes == saved, "only the saved envelope");
    assert_eq!(b.states(), [(second, "Pending".to_owned())]);
    assert_eq!(b.counters(), [1]);
    assert_eq!(b.base(), Some((0, "Ready".to_owned())));

    let (result, _) = b.push(HONEST);
    assert_eq!(
        result,
        Err(PushError::Log(LogError::HeadMismatch { head_seq: 1 }))
    );
    assert_eq!(b.states(), [(second, "Approved".to_owned())]);
    assert_eq!(b.log.head_seq(), 1);
}

#[test]
fn a_burned_counter_is_never_sealed_with() {
    let mut b = Offline::new();
    let command_id = b.rename("B");
    // The new context's first advance goes through and the reservation's own fails.
    b.witness.fail_counter_advances_after(1, 1);

    let (result, requests) = b.push(HONEST);
    assert_eq!(
        result,
        Err(PushError::Counter(NonceError::Witness(
            WitnessError::Unavailable
        )))
    );
    assert!(requests.is_empty());
    assert_eq!(b.states(), [(command_id, "Pending".to_owned())]);
    assert_eq!(b.counters(), [1]);

    let (result, requests) = b.push(HONEST);
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(headers(&requests[0].envelopes), [(command_id, 1, 0)]);
    assert_eq!(b.counters(), [2]);
}

#[test]
fn a_counter_failure_on_the_second_command_saves_and_sends_neither() {
    let mut b = Offline::new();
    let first = b.rename("B");
    let second = b.rename("C");
    b.witness.fail_counter_advances_after(2, 1);

    let (result, requests) = b.push(HONEST);
    assert!(matches!(result, Err(PushError::Counter(_))), "{result:?}");
    assert!(requests.is_empty());
    assert_eq!(
        b.states(),
        [
            (first, "Pending".to_owned()),
            (second, "Pending".to_owned())
        ]
    );
    assert_eq!(b.counters(), [2]);

    let (result, requests) = b.push(HONEST);
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        headers(&requests[0].envelopes),
        [(first, 2, 0), (second, 3, 0)]
    );
    assert_eq!(b.counters(), [4]);
}

/// The second command's refusal is decided before the first command takes a counter.
#[test]
fn a_later_command_from_another_version_reserves_nothing() {
    let mut b = Offline::new();
    let first = b.rename("B");
    let second = b.rename("C");
    b.worker
        .read_connection()
        .unwrap()
        .execute_batch("DROP TRIGGER operation_log_no_update;")
        .unwrap();
    b.worker
        .read_connection()
        .unwrap()
        .execute(
            "UPDATE operation_log SET engine_version = 'dohflow-engine-0' WHERE command_id = ?1",
            [second],
        )
        .unwrap();

    let (result, requests) = b.push(HONEST);
    assert_eq!(result, Err(PushError::VersionMismatch));
    assert!(requests.is_empty());
    assert_eq!(
        b.states(),
        [
            (first, "Pending".to_owned()),
            (second, "Pending".to_owned())
        ]
    );
    assert!(b.counters().is_empty());
}

impl Offline {
    /// One rebase of B onto the log, and each request it made.
    fn rebase(
        &mut self,
        plan: Plan,
    ) -> (Result<Option<PreparedRebase>, PrepareError>, Vec<Request>) {
        let b = sealer(
            self.founder.vault_id(),
            SECOND_DEVICE_ID,
            &self.enrolled.enrollment.secrets,
            &self.enrolled.chain_b,
        );
        let device = PushDevice {
            device_id: b.device_id,
            keys: &b.keys,
            epoch_key: &b.key,
            tag_secret: &b.secret,
            chain: b.chain,
        };
        let mut batches = Batches {
            log: &mut self.log,
            worker: &self.worker,
            plan,
            requests: Vec::new(),
        };
        let scratch = self.dir.path().join("b.scratch");
        let result = prepare_rebase(&self.worker, &mut batches, &device, &scratch);
        let requests = batches.requests;
        (result, requests)
    }

    /// The founder renames the account once per name and pushes, through the client push.
    fn founder_pushes(&mut self, names: &[&str]) {
        for name in names {
            rename(&self.founder.worker, self.founder.account, name);
        }
        let a = sealer(
            self.founder.vault_id(),
            FOUNDER.device_id,
            &self.founder.secrets,
            &self.enrolled.chain_a,
        );
        let device = PushDevice {
            device_id: a.device_id,
            keys: &a.keys,
            epoch_key: &a.key,
            tag_secret: &a.secret,
            chain: a.chain,
        };
        let mut batches = Batches {
            log: &mut self.log,
            worker: &self.founder.worker,
            plan: HONEST,
            requests: Vec::new(),
        };
        push_pending(
            &self.founder.worker,
            &mut batches,
            &device,
            &self.founder.witness,
        )
        .unwrap();
    }

    /// B's first rename is accepted with its answer lost, a second is recorded, the retry
    /// confirms the first, and the second is refused on the old base.
    fn behind_its_own_command() -> (Self, Uuid, Uuid) {
        let mut b = Self::new();
        let first = b.rename("B");
        let (result, _) = b.push(Plan {
            lose_answer: true,
            ..HONEST
        });
        assert_eq!(result, Err(PushError::Log(LogError::ResponseLost)));
        let second = b.rename("C");
        let (result, _) = b.push(HONEST);
        assert!(result.is_ok(), "{result:?}");
        let (result, _) = b.push(HONEST);
        assert_eq!(
            result,
            Err(PushError::Log(LogError::HeadMismatch { head_seq: 1 }))
        );
        assert_eq!(b.states(), [(second, "Approved".to_owned())]);
        (b, first, second)
    }
}

/// Copies of the two files a prepared rebase produced, opened to read what is in them. This is
/// not the swap, and nothing about the live vault follows from it.
fn rebuilt(inputs: &SwapInputs, dek: &Dek) -> (tempfile::TempDir, DbWorker) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("b.vault");
    let base = base_image_path(&path);
    std::fs::create_dir_all(base.parent().unwrap()).unwrap();
    std::fs::copy(&inputs.scratch_path, &path).unwrap();
    std::fs::copy(&inputs.new_base_path, &base).unwrap();
    let worker = DbWorker::open_with_raw_key(&path, copy_dek(dek)).unwrap();
    (dir, worker)
}

/// The command recorded after a push was sealed builds on this device's own earlier command,
/// which the push already confirmed and removed. That one is not another device's change.
#[test]
fn a_command_behind_its_own_confirmed_one_is_replayed_and_not_queued() {
    let (mut b, first, second) = Offline::behind_its_own_command();
    let saved = outbox_row(&b.worker, second).unwrap().1.unwrap();
    let live = vault_files(&b.worker);

    let (result, requests) = b.rebase(HONEST);
    let prepared = result.unwrap().unwrap();

    let [probe] = requests.as_slice() else {
        panic!("one probe, got {}", requests.len());
    };
    assert_eq!(probe.base_seq, 0);
    assert!(probe.envelopes == [saved], "the probe sealed again");
    let replayed: Vec<Uuid> = prepared
        .executed
        .replayed
        .iter()
        .map(|command| command.command_id)
        .collect();
    assert_eq!(replayed, [second]);
    assert_eq!(prepared.executed.plan.queued().count(), 0);
    assert_eq!(
        (prepared.inputs.old_base_seq, prepared.inputs.head_seq),
        (0, 1)
    );

    // Nothing is installed or settled.
    assert!(vault_files(&b.worker) == live, "the live vault changed");
    assert_eq!(b.states(), [(second, "Approved".to_owned())]);
    assert_eq!(b.base(), Some((0, "Ready".to_owned())));
    assert_eq!(b.log.head_seq(), 1);
    assert_eq!(b.counters(), [2]);

    let (_dir, copy) = rebuilt(&prepared.inputs, &b.dek);
    assert_eq!(account_name(&copy, b.founder.account), "C");
    assert_eq!(outbox(&copy), [(second, "Pending".to_owned())]);
    assert!(queue_rows(&copy).is_empty());
    assert_eq!(causes(&copy, first).len(), 1);
    assert_eq!(
        base_row(&copy).map(|(seq, _, state)| (seq, state)),
        Some((1, "Ready".to_owned()))
    );
}

/// Another device's rename is at the head, whether this one's was already sealed or not.
#[test]
fn a_rename_behind_another_devices_is_queued_for_a_choice() {
    for sealed in [true, false] {
        let mut b = Offline::new();
        b.founder_pushes(&["A"]);
        let from_b = b.rename("B");
        if sealed {
            let (result, _) = b.push(HONEST);
            assert_eq!(
                result,
                Err(PushError::Log(LogError::HeadMismatch { head_seq: 1 }))
            );
        }
        let live = vault_files(&b.worker);

        let (result, requests) = b.rebase(HONEST);
        let prepared = result.unwrap().unwrap();

        assert_eq!(
            requests.len(),
            usize::from(sealed),
            "only a sealed one is probed"
        );
        assert!(prepared.executed.replayed.is_empty());
        let planned: Vec<_> = prepared
            .executed
            .plan
            .queued()
            .map(|(command, cause, reason)| (command.command_id, cause, reason))
            .collect();
        assert_eq!(
            planned,
            [(from_b, QueueCause::Touched, QueueReason::Choose)]
        );
        assert!(vault_files(&b.worker) == live, "the live vault changed");
        assert_eq!(b.log.head_seq(), 1);

        let (_dir, copy) = rebuilt(&prepared.inputs, &b.dek);
        let account = b.founder.account;
        assert_eq!(account_name(&copy, account), "A");
        assert!(outbox(&copy).is_empty());
        let held = queued(&copy);
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].0, from_b);
        assert_renames(&held[0].2, account, "B");
    }
}

/// The tail holds this device's own entry, so it is bound there and not probed, and the command
/// built on it is replayed.
#[test]
fn an_accepted_entry_still_in_the_outbox_is_bound_and_the_later_one_replayed() {
    let mut b = Offline::new();
    let first = b.rename("B");
    let (result, _) = b.push(Plan {
        lose_answer: true,
        ..HONEST
    });
    assert_eq!(result, Err(PushError::Log(LogError::ResponseLost)));
    let second = b.rename("C");

    let (result, requests) = b.rebase(HONEST);
    let prepared = result.unwrap().unwrap();

    assert!(requests.is_empty());
    assert_eq!(prepared.reconciliation.settled.len(), 1);
    assert_eq!(prepared.executed.plan.queued().count(), 0);
    let (_dir, copy) = rebuilt(&prepared.inputs, &b.dek);
    assert_eq!(account_name(&copy, b.founder.account), "C");
    assert_eq!(
        outbox(&copy),
        [(first, "Bound".to_owned()), (second, "Pending".to_owned())]
    );
}

#[test]
fn nothing_past_the_base_prepares_no_rebase() {
    let mut b = Offline::new();
    let command_id = b.rename("B");

    let (result, requests) = b.rebase(HONEST);
    assert!(matches!(result, Ok(None)), "{result:?}");
    assert!(requests.is_empty());
    assert_eq!(b.states(), [(command_id, "Pending".to_owned())]);
    assert!(!b.dir.path().join("b.scratch").exists());
}

#[test]
fn a_probe_with_no_answer_makes_no_scratch_vault_and_keeps_the_entry() {
    let (mut b, _, second) = Offline::behind_its_own_command();

    let (result, requests) = b.rebase(Plan {
        lose_answer: true,
        ..HONEST
    });
    assert!(
        matches!(
            result,
            Err(PrepareError::Push(PushError::Log(LogError::ResponseLost)))
        ),
        "{result:?}"
    );
    assert_eq!(requests.len(), 1);
    assert_eq!(b.states(), [(second, "Approved".to_owned())]);
    assert!(!b.dir.path().join("b.scratch").exists());
}

#[test]
fn a_pulled_envelope_that_does_not_open_is_refused_before_anything_is_applied() {
    let mut b = Offline::new();
    b.founder_pushes(&["A"]);
    let from_b = b.rename("B");

    let (result, requests) = b.rebase(Plan {
        flip: Some(1),
        ..HONEST
    });
    assert!(
        matches!(
            result,
            Err(PrepareError::Refused {
                seq: 1,
                verdict: Verdict::Invalid(_)
            })
        ),
        "{result:?}"
    );
    assert!(requests.is_empty());
    assert_eq!(b.states(), [(from_b, "Pending".to_owned())]);
    assert!(!b.dir.path().join("b.scratch").exists());
}

#[test]
fn a_pulled_log_with_a_hole_is_refused() {
    let mut b = Offline::new();
    b.founder_pushes(&["A", "A2"]);
    let from_b = b.rename("B");

    let (result, _) = b.rebase(Plan {
        omit: Some(1),
        ..HONEST
    });
    assert!(
        matches!(
            result,
            Err(PrepareError::Rebase(RebaseError::OutOfOrder {
                expected: 1,
                got: 2
            }))
        ),
        "{result:?}"
    );
    assert_eq!(b.states(), [(from_b, "Pending".to_owned())]);
    assert_eq!(b.base(), Some((0, "Ready".to_owned())));
}

/// What the log holds under a confirmed command's id must be what this device recorded.
#[test]
fn an_own_envelope_that_differs_from_the_operation_log_is_refused() {
    let (mut b, first, second) = Offline::behind_its_own_command();
    let conn = b.worker.read_connection().unwrap();
    conn.execute_batch("DROP TRIGGER operation_log_no_update;")
        .unwrap();
    conn.execute(
        "UPDATE operation_log SET write_set_hash = zeroblob(32) WHERE command_id = ?1",
        [first],
    )
    .unwrap();
    drop(conn);

    let (result, _) = b.rebase(HONEST);
    assert!(
        matches!(
            result,
            Err(PrepareError::OwnCommandDiffers { command_id, seq: 1 }) if command_id == first
        ),
        "{result:?}"
    );
    assert_eq!(b.states(), [(second, "Approved".to_owned())]);
    assert!(!b.dir.path().join("b.scratch").exists());
}

impl Offline {
    /// Go on in [`rebuilt`] copies of a prepared rebase. This is not the swap.
    fn continue_on_copies(&mut self, inputs: &SwapInputs) {
        let (dir, worker) = rebuilt(inputs, &self.dek);
        self.worker = worker;
        self.dir = dir;
    }

    /// The founder renames the account and its envelope is appended at the head, stating a schema
    /// version `ahead` of the founder's. The founder's own vault does not pull, so its client
    /// push cannot be used here.
    fn founder_appends(&mut self, name: &str, ahead: u32) {
        rename(&self.founder.worker, self.founder.account, name);
        let local = only_local(&self.founder.worker);
        let schema = u32::try_from(self.founder.worker.schema_version()).unwrap() + ahead;
        let head = self.log.head_seq();
        let approved = sealer(
            self.founder.vault_id(),
            FOUNDER.device_id,
            &self.founder.secrets,
            &self.enrolled.chain_a,
        )
        .approve_for_schema(&local, head, schema);
        self.log.push(head, &approved).unwrap();
    }
}

/// A command still waiting for a choice has no memo, so only this check keeps a log that holds it
/// from applying it. An honest log does not: this one is made to.
#[test]
fn a_log_holding_a_waiting_command_is_refused_and_the_choice_stays() {
    for same_id in [true, false] {
        let mut b = Offline::new();
        b.founder_pushes(&["A"]);
        let from_b = b.rename("B");
        let mut waiting = only_local(&b.worker);
        let (result, _) = b.rebase(HONEST);
        let prepared = result.unwrap().unwrap();
        b.continue_on_copies(&prepared.inputs);
        let held = queue_rows(&b.worker);
        assert_eq!(held.len(), 1);

        let other = b.rename("D");
        if same_id {
            // Only the command id matches the waiting command.
            let key = Uuid::new_v4().to_string();
            assert_ne!(key, waiting.meta.idempotency_key);
            waiting.meta.idempotency_key = key;
        } else {
            // Another command id under the waiting command's idempotency key.
            waiting.meta.command_id = Uuid::now_v7();
        }
        let approved = b.sealer().approve(&b.worker, &waiting, 1);
        assert_eq!(b.log.push(1, &approved), Ok(2));

        let (result, requests) = b.rebase(HONEST);
        assert!(
            matches!(
                result,
                Err(PrepareError::WaitingCommandInTail { command_id, seq: 2 })
                    if command_id == from_b
            ),
            "{result:?}"
        );
        assert!(requests.is_empty());
        assert_eq!(queue_rows(&b.worker), held);
        assert_eq!(account_name(&b.worker, b.founder.account), "D");
        assert_eq!(b.states(), [(other, "Pending".to_owned())]);
        assert!(!b.dir.path().join("b.scratch").exists());
    }
}

/// The rebuilt vault keeps the binding until confirmation. Its base keeps the accepted
/// operation, but not the binding, even when restored outside the preparation driver.
#[test]
fn a_second_rebase_does_not_restore_a_confirmed_row() {
    let mut b = Offline::new();
    let first = b.rename("B");
    let (result, _) = b.push(Plan {
        lose_answer: true,
        ..HONEST
    });
    assert_eq!(result, Err(PushError::Log(LogError::ResponseLost)));
    let second = b.rename("C");
    let (result, _) = b.rebase(HONEST);
    let prepared = result.unwrap().unwrap();
    b.continue_on_copies(&prepared.inputs);
    assert_eq!(
        b.states(),
        [(first, "Bound".to_owned()), (second, "Pending".to_owned())]
    );

    let (result, _) = b.push(HONEST);
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(b.states(), [(second, "Pending".to_owned())]);
    assert_eq!(b.base(), Some((1, "Ready".to_owned())));
    {
        let path = b.dir.path().join("direct-rollback.db");
        let scratch = b.worker.rollback_to(1, &path).unwrap();
        assert!(outbox(scratch.worker()).is_empty());
        assert_eq!(account_name(scratch.worker(), b.founder.account), "B");
    }
    b.founder_appends("A", 0);

    let (result, _) = b.rebase(HONEST);
    let prepared = result.unwrap().unwrap();
    let (_dir, copy) = rebuilt(&prepared.inputs, &b.dek);
    assert!(outbox(&copy).is_empty(), "{first} came back");
    let held = queued(&copy);
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].0, second);
}

/// Only this device's own envelope is let through: the other device's, after it, still queues the
/// later rename of the same account.
#[test]
fn another_devices_rename_after_an_own_one_still_queues_the_later_rename() {
    let (mut b, _, second) = Offline::behind_its_own_command();
    b.founder_appends("A", 0);

    let (result, _) = b.rebase(HONEST);
    let prepared = result.unwrap().unwrap();

    assert!(prepared.executed.replayed.is_empty());
    let (_dir, copy) = rebuilt(&prepared.inputs, &b.dek);
    let account = b.founder.account;
    assert_eq!(account_name(&copy, account), "A");
    assert!(outbox(&copy).is_empty());
    let held = queued(&copy);
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].0, second);
    assert_renames(&held[0].2, account, "C");
}

/// A service no call may reach.
struct NoService;

impl ClientLog for NoService {
    fn push_batch_max(&self) -> usize {
        0
    }

    fn push(&mut self, _: u64, _: &[UploadApproved]) -> Result<Vec<Accepted>, LogError> {
        panic!("a push reached the service")
    }

    fn pull(&mut self, _: u64) -> Result<Vec<PulledEntry>, LogError> {
        panic!("a pull reached the service")
    }
}

#[test]
fn a_device_of_another_vault_reaches_no_service() {
    let b = Offline::new();
    let command_id = b.rename("B");
    let other = Founder::armed();
    let other_enrolled = enroll(&other);
    let stranger = sealer(
        other.vault_id(),
        SECOND_DEVICE_ID,
        &other_enrolled.enrollment.secrets,
        &other_enrolled.chain_b,
    );
    let device = PushDevice {
        device_id: stranger.device_id,
        keys: &stranger.keys,
        epoch_key: &stranger.key,
        tag_secret: &stranger.secret,
        chain: stranger.chain,
    };
    let scratch = b.dir.path().join("b.scratch");

    let result = prepare_rebase(&b.worker, &mut NoService, &device, &scratch);

    assert!(
        matches!(result, Err(PrepareError::OtherVault)),
        "{result:?}"
    );
    assert_eq!(b.states(), [(command_id, "Pending".to_owned())]);
    assert!(!scratch.exists());
}

#[test]
fn a_pulled_envelope_of_another_schema_version_is_refused_before_a_probe() {
    let mut b = Offline::new();
    b.founder_appends("A", 1);
    let from_b = b.rename("B");
    let (result, _) = b.push(HONEST);
    assert_eq!(
        result,
        Err(PushError::Log(LogError::HeadMismatch { head_seq: 1 }))
    );

    let (result, requests) = b.rebase(HONEST);
    assert!(
        matches!(result, Err(PrepareError::Push(PushError::VersionMismatch))),
        "{result:?}"
    );
    assert!(requests.is_empty());
    assert_eq!(b.states(), [(from_b, "Approved".to_owned())]);
    assert!(!b.dir.path().join("b.scratch").exists());
}

/// The envelope binds no artifact, and its command still names one.
#[test]
fn a_pulled_command_that_names_an_artifact_is_refused() {
    let mut b = Offline::new();
    b.founder
        .worker
        .import_attachment(b"synthetic", Some("text/plain"), Some("note.txt"))
        .unwrap();
    let local = only_local(&b.founder.worker);
    let approved = sealer(
        b.founder.vault_id(),
        FOUNDER.device_id,
        &b.founder.secrets,
        &b.enrolled.chain_a,
    )
    .approve(&b.founder.worker, &local, 0);
    assert_eq!(b.log.push(0, &approved), Ok(1));
    let from_b = b.rename("B");

    let (result, requests) = b.rebase(HONEST);
    assert!(
        matches!(result, Err(PrepareError::Push(PushError::Unsupported))),
        "{result:?}"
    );
    assert!(requests.is_empty());
    assert_eq!(b.states(), [(from_b, "Pending".to_owned())]);
    assert!(!b.dir.path().join("b.scratch").exists());
}

impl Offline {
    /// One follow of B, which has nothing unsent, and each push request it made.
    fn follow(
        &mut self,
        plan: Plan,
    ) -> (Result<Option<PreparedRebase>, PrepareError>, Vec<Request>) {
        let scratch = self.dir.path().join("b.scratch");
        self.follow_into(plan, &scratch)
    }

    /// [`Self::follow`] with its scratch vault at `scratch`.
    fn follow_into(
        &mut self,
        plan: Plan,
        scratch: &Path,
    ) -> (Result<Option<PreparedRebase>, PrepareError>, Vec<Request>) {
        let b = sealer(
            self.founder.vault_id(),
            SECOND_DEVICE_ID,
            &self.enrolled.enrollment.secrets,
            &self.enrolled.chain_b,
        );
        let device = PushDevice {
            device_id: b.device_id,
            keys: &b.keys,
            epoch_key: &b.key,
            tag_secret: &b.secret,
            chain: b.chain,
        };
        let mut batches = Batches {
            log: &mut self.log,
            worker: &self.worker,
            plan,
            requests: Vec::new(),
        };
        let result = prepare_follow(&self.worker, &mut batches, &device, scratch);
        let requests = batches.requests;
        (result, requests)
    }
}

#[test]
fn a_device_with_nothing_unsent_follows_the_log() {
    let mut b = Offline::new();
    b.founder_pushes(&["A", "A2"]);

    let (result, requests) = b.follow(HONEST);
    let prepared = result.unwrap().unwrap();

    assert!(requests.is_empty(), "a follow pushes nothing");
    assert!(b.counters().is_empty(), "a follow reserves nothing");
    assert_eq!(prepared.reconciliation, Default::default());
    assert!(prepared.executed.replayed.is_empty());
    assert_eq!(prepared.executed.plan.queued().count(), 0);
    assert_eq!(
        (prepared.inputs.old_base_seq, prepared.inputs.head_seq),
        (0, 2)
    );

    let (_dir, copy) = rebuilt(&prepared.inputs, &b.dek);
    assert_eq!(account_name(&copy, b.founder.account), "A2");
    assert!(outbox(&copy).is_empty());
    assert!(queue_rows(&copy).is_empty());
    assert_eq!(
        base_row(&copy).map(|(seq, _, state)| (seq, state)),
        Some((2, "Ready".to_owned()))
    );
}

#[test]
fn a_follow_leaves_the_live_vault_byte_identical() {
    let mut b = Offline::new();
    b.founder_pushes(&["A"]);
    let live = vault_files(&b.worker);
    let name = account_name(&b.worker, b.founder.account);

    let (result, _) = b.follow(HONEST);
    assert!(matches!(result, Ok(Some(_))), "{result:?}");

    assert!(vault_files(&b.worker) == live, "the live vault changed");
    assert_eq!(account_name(&b.worker, b.founder.account), name);
    assert_eq!(b.base(), Some((0, "Ready".to_owned())));
    assert_eq!(b.log.head_seq(), 1);
}

/// Neither an empty log nor one that ends at the base has anything to follow.
#[test]
fn a_follow_with_an_empty_log_makes_no_scratch_vault() {
    let mut b = Offline::new();

    let (result, requests) = b.follow(HONEST);
    assert!(matches!(result, Ok(None)), "{result:?}");
    assert!(requests.is_empty());
    assert!(!b.dir.path().join("b.scratch").exists());

    b.founder_pushes(&["A"]);
    let (result, _) = b.follow(HONEST);
    let prepared = result.unwrap().unwrap();
    b.continue_on_copies(&prepared.inputs);

    let (result, requests) = b.follow(HONEST);
    assert!(matches!(result, Ok(None)), "{result:?}");
    assert!(requests.is_empty());
    assert!(!b.dir.path().join("b.scratch").exists());
}

#[test]
fn a_follow_refuses_what_a_rebase_refuses() {
    // A flipped byte.
    let mut b = Offline::new();
    b.founder_pushes(&["A"]);
    let live = vault_files(&b.worker);
    let (result, requests) = b.follow(Plan {
        flip: Some(1),
        ..HONEST
    });
    assert!(
        matches!(
            result,
            Err(PrepareError::Refused {
                seq: 1,
                verdict: Verdict::Invalid(_)
            })
        ),
        "{result:?}"
    );
    assert!(requests.is_empty());
    assert!(vault_files(&b.worker) == live, "the live vault changed");
    assert!(!b.dir.path().join("b.scratch").exists());

    // A hole. The scratch vault exists by the time the order is checked.
    let mut b = Offline::new();
    b.founder_pushes(&["A", "A2"]);
    let live = vault_files(&b.worker);
    let (result, requests) = b.follow(Plan {
        omit: Some(1),
        ..HONEST
    });
    assert!(
        matches!(
            result,
            Err(PrepareError::Rebase(RebaseError::OutOfOrder {
                expected: 1,
                got: 2
            }))
        ),
        "{result:?}"
    );
    assert!(requests.is_empty());
    assert!(vault_files(&b.worker) == live, "the live vault changed");

    // Another schema version.
    let mut b = Offline::new();
    b.founder_appends("A", 1);
    let live = vault_files(&b.worker);
    let (result, requests) = b.follow(HONEST);
    assert!(
        matches!(result, Err(PrepareError::Push(PushError::VersionMismatch))),
        "{result:?}"
    );
    assert!(requests.is_empty());
    assert!(vault_files(&b.worker) == live, "the live vault changed");
    assert!(!b.dir.path().join("b.scratch").exists());

    // A command that names an artifact.
    let mut b = Offline::new();
    b.founder
        .worker
        .import_attachment(b"synthetic", Some("text/plain"), Some("note.txt"))
        .unwrap();
    let local = only_local(&b.founder.worker);
    let approved = sealer(
        b.founder.vault_id(),
        FOUNDER.device_id,
        &b.founder.secrets,
        &b.enrolled.chain_a,
    )
    .approve(&b.founder.worker, &local, 0);
    assert_eq!(b.log.push(0, &approved), Ok(1));
    let live = vault_files(&b.worker);
    let (result, requests) = b.follow(HONEST);
    assert!(
        matches!(result, Err(PrepareError::Push(PushError::Unsupported))),
        "{result:?}"
    );
    assert!(requests.is_empty());
    assert!(vault_files(&b.worker) == live, "the live vault changed");
    assert!(!b.dir.path().join("b.scratch").exists());
}

#[test]
fn a_follow_refuses_a_log_holding_a_waiting_command() {
    let mut b = Offline::new();
    b.founder_pushes(&["A"]);
    let from_b = b.rename("B");
    let waiting = only_local(&b.worker);
    let (result, _) = b.rebase(HONEST);
    let prepared = result.unwrap().unwrap();
    b.continue_on_copies(&prepared.inputs);
    let held = queue_rows(&b.worker);
    assert_eq!(held.len(), 1);
    let approved = b.sealer().approve(&b.worker, &waiting, 1);
    assert_eq!(b.log.push(1, &approved), Ok(2));

    let (result, requests) = b.follow(HONEST);

    assert!(
        matches!(
            result,
            Err(PrepareError::WaitingCommandInTail { command_id, seq: 2 })
                if command_id == from_b
        ),
        "{result:?}"
    );
    assert!(requests.is_empty());
    assert_eq!(queue_rows(&b.worker), held);
    assert!(!b.dir.path().join("b.scratch").exists());
}

/// A follow replays nothing, so installing one over an unsent command would drop it. That and
/// another vault's device are decided before any service call.
#[test]
fn a_follow_with_unsent_work_or_another_vaults_device_reaches_no_service() {
    let b = Offline::new();
    let other = Founder::armed();
    let other_enrolled = enroll(&other);
    let stranger = sealer(
        other.vault_id(),
        SECOND_DEVICE_ID,
        &other_enrolled.enrollment.secrets,
        &other_enrolled.chain_b,
    );
    let scratch = b.dir.path().join("b.scratch");
    let device = PushDevice {
        device_id: stranger.device_id,
        keys: &stranger.keys,
        epoch_key: &stranger.key,
        tag_secret: &stranger.secret,
        chain: stranger.chain,
    };
    let result = prepare_follow(&b.worker, &mut NoService, &device, &scratch);
    assert!(
        matches!(result, Err(PrepareError::OtherVault)),
        "{result:?}"
    );

    let command_id = b.rename("B");
    let own = b.sealer();
    let device = PushDevice {
        device_id: own.device_id,
        keys: &own.keys,
        epoch_key: &own.key,
        tag_secret: &own.secret,
        chain: own.chain,
    };
    let result = prepare_follow(&b.worker, &mut NoService, &device, &scratch);
    assert!(
        matches!(result, Err(PrepareError::UnsentCommands)),
        "{result:?}"
    );
    assert_eq!(b.states(), [(command_id, "Pending".to_owned())]);
    assert!(!scratch.exists());
}

#[test]
fn a_follow_carries_queued_groups_and_device_settings() {
    let mut b = Offline::new();
    b.founder_pushes(&["A"]);
    b.rename("B");
    let (result, _) = b.rebase(HONEST);
    let prepared = result.unwrap().unwrap();
    b.continue_on_copies(&prepared.inputs);
    let held = queue_rows(&b.worker);
    assert_eq!(held.len(), 1);
    assert!(b.states().is_empty());
    b.worker.set_device_setting("device.theme", "dark").unwrap();
    b.founder_appends("A3", 0);

    let (result, _) = b.follow(HONEST);
    let prepared = result.unwrap().unwrap();

    let (_dir, copy) = rebuilt(&prepared.inputs, &b.dek);
    assert_eq!(account_name(&copy, b.founder.account), "A3");
    assert_eq!(queue_rows(&copy), held);
    let theme: String = copy
        .read_connection()
        .unwrap()
        .query_row(
            "SELECT value FROM settings WHERE key = 'device.theme'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(theme, "dark");
}

/// B's push is confirmed and its outbox emptied, but the base image could not be advanced, so the
/// log past the base holds B's own command.
#[test]
fn a_follow_names_its_own_confirmed_commands() {
    let mut b = Offline::new();
    let first = b.rename("B");
    // A directory where the capture puts its copy makes the advance fail.
    let blocker = db_worker::base_image::base_image_temp_path(b.worker.db_path());
    std::fs::create_dir_all(&blocker).unwrap();
    let (result, _) = b.push(HONEST);
    assert_eq!(
        result,
        Err(PushError::BaseNotAdvanced {
            command_id: first,
            seq: 1
        })
    );
    std::fs::remove_dir(&blocker).unwrap();
    assert!(b.states().is_empty());
    assert_eq!(b.base(), Some((0, "Ready".to_owned())));
    b.founder_appends("A", 0);
    let old_op_seq: i64 = logged(&b.worker, first, "op_seq");

    let (result, requests) = b.follow(HONEST);
    let prepared = result.unwrap().unwrap();

    assert!(requests.is_empty());
    let (_dir, copy) = rebuilt(&prepared.inputs, &b.dek);
    assert_eq!(
        logged::<Option<i64>>(&copy, first, "rebased_from"),
        Some(old_op_seq)
    );
    assert_eq!(account_name(&copy, b.founder.account), "A");
    assert!(outbox(&copy).is_empty());

    // The same id over another recorded command is refused.
    let conn = b.worker.read_connection().unwrap();
    conn.execute_batch("DROP TRIGGER operation_log_no_update;")
        .unwrap();
    conn.execute(
        "UPDATE operation_log SET write_set_hash = zeroblob(32) WHERE command_id = ?1",
        [first],
    )
    .unwrap();
    drop(conn);

    // The follow above left its scratch vault in place, so this one is given its own.
    let scratch = b.dir.path().join("b.refused.scratch");
    assert!(!scratch.exists());
    let (result, _) = b.follow_into(HONEST, &scratch);
    assert!(
        matches!(
            result,
            Err(PrepareError::OwnCommandDiffers { command_id, seq: 1 }) if command_id == first
        ),
        "{result:?}"
    );
    assert!(!scratch.exists());
}
