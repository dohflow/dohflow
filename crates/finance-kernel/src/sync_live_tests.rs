//! The Sync cycle end to end over two real vaults (personal-cfo-elciw): two
//! [`VaultController`]s in separate directories, real sealing, real receiver checks, the real
//! swap, and `sync_client` over the wire-level fake in
//! `sync-client/tests/support/fake_service.rs`. The secret store and the witness are mocks.
//!
//! The second vault is enrolled by a hand-made grant and bootstrapped from the founder's genesis,
//! because no production join exists. The fake is test support, so nothing here says what the real
//! service accepts.

#[path = "../../db-worker/tests/support/artifacts.rs"]
mod artifacts;
#[path = "../../sync-client/tests/support/fake_service.rs"]
mod fake_service;
#[allow(dead_code)]
#[path = "../../vault-crypto/tests/common/snapshot_service.rs"]
mod snapshot_service;

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::{Cursor, Read as _};
use std::path::PathBuf;
use std::sync::Arc;

use db_worker::base_image::{
    base_image_path, pre_rebase_path, rebase_scratch_path, BaseImageStatus,
};
use db_worker::logical_export::{export_genesis_plaintext, ExportInput};
use db_worker::payload::{decode_payload, PAYLOAD_SCHEMA_VERSION};
use db_worker::sync_bootstrap::{bootstrap_replica, ReplicaSource};
use db_worker::sync_enable::{enable_sync, EnableOutcome, EnablingDevice};
use db_worker::sync_genesis;
use db_worker::sync_genesis_gap::{fetch_genesis, reconcile_genesis_gap_with, GenesisProof};
use db_worker::sync_loop::Stop;
use db_worker::sync_push::{LogService, PushDevice};
use db_worker::sync_switch::{Switch, SwitchError};
use db_worker::{ActorType, CommandMeta, DbWorker, WriteCommand};
use fake_service::{FakeService, Script};
use platform_mock::{MockSecretStore, MockWitness};
use serde_json::{json, Value};
use snapshot_service::{Credential as GenesisCredential, FakeSnapshotService};
use sync_client::{Credential, Method, Request, Response, Transport, TransportError};
use sync_core::envelope::EnvelopePlaintext;
use sync_core::membership::{
    verify_chain, Action, MembershipBody, Reason, SignedRecord, VerifiedState, KEM_ID,
    MAX_EPOCH_BODY, SUITE_ID,
};
use sync_core::service::parse_push;
use sync_core::snapshot::TableEntry;
use sync_core::status::{EngineVersion, SyncStatus};
use tempfile::TempDir;
use uuid::Uuid;
use vault_crypto::sync::TagSecret;
use vault_crypto::sync_custody::SyncKeyCustody;
use vault_crypto::sync_envelope::EpochKey;
use vault_crypto::sync_keys::DeviceKeys;
use vault_crypto::sync_records::{
    accept_records, seal_epoch_record, sign_membership, RecipientKeys, SealSpec,
};
use vault_crypto::{derive_kek, generate_dek, generate_salt, wrap_dek, Profile, VaultEnvelope};

use crate::rebase_swap::CrashPoint;
use crate::sync_remote::RemoteLog;
use crate::sync_session::{Hooks, Synced, MAX_SWAPS_PER_CYCLE};
use crate::{
    Account, AccountFlags, AccountId, CashflowRole, Currency, IssuedAt, Kernel, LedgerAccountId,
    Money, RebaseRecovery, TransactionId, VaultController,
};

const PASSWORD: &[u8] = b"sync live test password";
const FOUNDER: EnablingDevice = EnablingDevice {
    device_id: [0xa1; 16],
    issued_at: 1_700_000_000,
};
const SECOND_DEVICE_ID: [u8; 16] = [0xb2; 16];

fn engine() -> EngineVersion {
    EngineVersion::new(db_worker::ENGINE_VERSION).unwrap()
}

fn meta() -> CommandMeta {
    CommandMeta {
        command_id: Uuid::now_v7(),
        correlation_id: Uuid::now_v7(),
        causation_id: None,
        actor_type: ActorType::User,
        actor_id: "tester".to_owned(),
        idempotency_key: Uuid::new_v4().to_string(),
        issued_at: IssuedAt::now(),
    }
}

fn account(name: &str) -> Account {
    Account::new(
        AccountId::new(),
        LedgerAccountId::new(),
        name,
        CashflowRole::LiquidCash,
        Currency::Usd,
        AccountFlags::default(),
    )
}

fn worker(vault: &VaultController) -> &DbWorker {
    &vault.kernel().expect("an unlocked vault").worker
}

fn dispatch(worker: &DbWorker, command: WriteCommand) -> Uuid {
    let meta = meta();
    let command_id = meta.command_id;
    worker.dispatch(meta, command).unwrap();
    command_id
}

fn create_account(worker: &DbWorker, name: &str) -> Uuid {
    dispatch(
        worker,
        WriteCommand::CreateAccount {
            account: Box::new(account(name)),
            opening_balance: None,
        },
    )
}

fn credential() -> Credential {
    Credential::new("synthetic".to_owned())
}

/// A reader of the fake's log, outside any cycle.
fn connect<'a>(service: &'a FakeService, chain: &VerifiedState) -> RemoteLog<&'a FakeService> {
    RemoteLog::connect(service, credential(), chain).unwrap()
}

/// One device's sealing material.
struct Material {
    device_id: [u8; 16],
    keys: DeviceKeys,
    key: EpochKey,
    secret: TagSecret,
    chain: VerifiedState,
}

impl Material {
    fn load(
        vault_id: [u8; 16],
        device_id: [u8; 16],
        secrets: &MockSecretStore,
        chain: VerifiedState,
    ) -> Self {
        let custody = SyncKeyCustody::new(secrets, vault_id);
        Self {
            device_id,
            keys: custody.load_device_keys().unwrap(),
            key: custody.load_epoch_key(&chain, 1).unwrap(),
            secret: custody.load_tag_secret(&chain).unwrap(),
            chain,
        }
    }

    fn device(&self) -> PushDevice<'_> {
        PushDevice {
            device_id: self.device_id,
            keys: &self.keys,
            epoch_key: &self.key,
            tag_secret: &self.secret,
            chain: &self.chain,
        }
    }
}

struct Device {
    dir: TempDir,
    vault: VaultController,
    material: Material,
    witness: MockWitness,
}

impl Device {
    fn path(&self) -> PathBuf {
        self.vault.path().to_path_buf()
    }

    fn worker(&self) -> &DbWorker {
        worker(&self.vault)
    }

    fn cycle_over<T: Transport>(
        &mut self,
        transport: T,
        permit: &dyn Fn() -> bool,
    ) -> Result<Synced, Stop> {
        self.vault.sync_cycle(
            transport,
            credential(),
            &self.material.device(),
            &self.witness,
            permit,
        )
    }

    /// One cycle. `scripts` apply to the requests after its `getInfo`.
    fn cycle_with(
        &mut self,
        service: &FakeService,
        scripts: Vec<Script>,
        permit: &dyn Fn() -> bool,
    ) -> Result<Synced, Stop> {
        if !scripts.is_empty() {
            service.script(Script::Pass);
        }
        for script in scripts {
            service.script(script);
        }
        self.cycle_over(service, permit)
    }

    fn cycle(&mut self, service: &FakeService) -> Result<Synced, Stop> {
        self.cycle_with(service, Vec::new(), &|| true)
    }

    fn cycle_hooked(
        &mut self,
        service: &FakeService,
        before_swap: &dyn Fn(&Kernel),
        crash: Option<CrashPoint>,
    ) -> Result<Synced, Stop> {
        self.vault.sync_cycle_with(
            service,
            credential(),
            &self.material.device(),
            &self.witness,
            &|| true,
            Hooks { before_swap, crash },
        )
    }

    /// Close the vault and open it again, running startup recovery.
    fn reopen(&mut self) {
        let path = self.path();
        // The old controller goes first: it may hold the vault's lease.
        self.vault = VaultController::open(self.dir.path().join("unused"));
        self.vault = VaultController::open(&path);
        self.vault.unlock(PASSWORD).unwrap();
    }

    fn base_seq(&self) -> i64 {
        match self.worker().base_image_status().unwrap() {
            BaseImageStatus::Ready { base_seq } => base_seq,
            other => panic!("no ready base: {other:?}"),
        }
    }

    fn outbox(&self) -> Vec<(Uuid, String)> {
        let conn = self.worker().read_connection().unwrap();
        let mut stmt = conn
            .prepare("SELECT command_id, state FROM sync_outbox ORDER BY op_seq")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn logged(&self, command_id: Uuid) -> i64 {
        self.worker()
            .read_connection()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM operation_log WHERE command_id = ?1",
                [command_id],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn account_name(&self, id: AccountId) -> String {
        self.worker()
            .read_connection()
            .unwrap()
            .query_row(
                "SELECT name FROM accounts WHERE id = ?1",
                [id.as_uuid()],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn rename(&self, id: AccountId, name: &str) -> Uuid {
        dispatch(
            self.worker(),
            WriteCommand::UpdateAccount {
                id,
                name: name.to_owned(),
            },
        )
    }

    /// The class-1 table entries of the vault's logical export.
    fn class_one(&self) -> Vec<TableEntry> {
        let conn = self.worker().read_connection().unwrap();
        let plaintext = export_genesis_plaintext(&conn, &ExportInput::default()).unwrap();
        sync_core::snapshot::verify(&plaintext)
            .unwrap()
            .manifest
            .tables
    }

    /// The vault, its log and its base image, the outbox and the applied cursor.
    fn held(&self) -> Held {
        let path = self.path();
        let mut wal = path.clone().into_os_string();
        wal.push("-wal");
        Held {
            files: [
                std::fs::read(&path).ok(),
                std::fs::read(wal).ok(),
                std::fs::read(base_image_path(&path)).ok(),
            ],
            outbox: self.outbox(),
            next_to_apply: self
                .worker()
                .sync_position()
                .unwrap()
                .map(|position| position.next_to_apply),
        }
    }
}

#[derive(PartialEq)]
struct Held {
    files: [Option<Vec<u8>>; 3],
    outbox: Vec<(Uuid, String)>,
    next_to_apply: Option<u64>,
}

/// The founder (`a`), the enrolled second vault (`b`) and the log between them.
struct World {
    a: Device,
    b: Device,
    service: FakeService,
    /// The account both vaults hold from the genesis.
    checking: AccountId,
}

impl World {
    fn new() -> Self {
        // The founder: a password vault, one account, Sync enabled and armed on its genesis.
        let dir_a = tempfile::tempdir().unwrap();
        let mut vault_a = VaultController::open(dir_a.path().join("vault.db"));
        vault_a.create(PASSWORD).unwrap();
        let first = account("Checking");
        let checking = first.id();
        dispatch(
            worker(&vault_a),
            WriteCommand::CreateAccount {
                account: Box::new(first),
                opening_balance: None,
            },
        );
        let secrets_a = MockSecretStore::new();
        let witness_a = MockWitness::new();
        let snapshots = FakeSnapshotService::new(GenesisCredential::Account);
        let artifacts = artifacts::FakeService::default();
        let enabled = enable_sync(
            worker(&vault_a),
            &secrets_a,
            &witness_a,
            &snapshots,
            &artifacts,
            &SyncStatus::Healthy,
            &FOUNDER,
        )
        .unwrap();
        assert_eq!(enabled, EnableOutcome::Enabled);
        let vault_id = *worker(&vault_a).vault_id().unwrap().as_bytes();
        let genesis = worker(&vault_a)
            .write_sync_state(|tx| sync_genesis::load(tx))
            .unwrap()
            .unwrap();
        let chain = verify_chain(
            &vault_id,
            &[genesis.membership_record.as_slice()],
            &[genesis.epoch_record.as_slice()],
        )
        .unwrap();
        let custody_a = SyncKeyCustody::new(&secrets_a, vault_id);
        let epoch_key = custody_a.load_epoch_key(&chain, 1).unwrap();
        snapshots.set_credential(GenesisCredential::Device);
        reconcile_genesis_gap_with(
            worker(&vault_a),
            &snapshots,
            &GenesisProof {
                epoch_key: &epoch_key,
                chain: &chain,
                own_engine_version: &engine(),
                artifacts: &artifacts,
            },
            &mut || {},
        )
        .unwrap();

        // The second device: added to the chain and granted the epoch key.
        let signer = custody_a.load_device_keys().unwrap();
        let secrets_b = MockSecretStore::new();
        let custody_b = SyncKeyCustody::new(&secrets_b, vault_id);
        custody_b
            .store_device_keys(&DeviceKeys::generate().unwrap())
            .unwrap();
        let keys = custody_b.load_device_keys().unwrap();
        let public = keys.public();
        let add = sign_membership(
            &signer,
            &MembershipBody {
                suite_id: SUITE_ID,
                kem_id: KEM_ID,
                vault_id,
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
        let grant = seal_epoch_record(&SealSpec {
            reason: Reason::Grant,
            membership_head: SignedRecord::parse(&add, MAX_EPOCH_BODY).unwrap().id(),
            prev_epoch_id: chain.epoch_head_id(),
            sealer: &signer,
            epoch_key: &epoch_key,
            tag_secret: &custody_a.load_tag_secret(&chain).unwrap(),
            recipients: &[RecipientKeys {
                device_id: SECOND_DEVICE_ID,
                public: keys.public(),
            }],
        })
        .unwrap();
        let at_a = accept_records(&chain, &[&add], &[&grant], &signer).unwrap();
        custody_a.install(&at_a).unwrap();
        let at_b = accept_records(
            &VerifiedState::empty(vault_id),
            &[&genesis.membership_record, &add],
            &[&genesis.epoch_record, &grant],
            &keys,
        )
        .unwrap();
        custody_b.install(&at_b).unwrap();
        let material_a = Material::load(vault_id, FOUNDER.device_id, &secrets_a, at_a.state);
        let material_b = Material::load(vault_id, SECOND_DEVICE_ID, &secrets_b, at_b.state);

        // Its vault: bootstrapped from the genesis under a data key its own envelope wraps.
        let dir_b = tempfile::tempdir().unwrap();
        let path_b = dir_b.path().join("vault.db");
        let params = Profile::LegacyCompatibility.params();
        let salt = generate_salt().unwrap();
        let kek = derive_kek(PASSWORD, &salt, &params).unwrap();
        let dek = generate_dek().unwrap();
        let envelope = VaultEnvelope::new(params, salt, wrap_dek(&kek, &dek).unwrap());
        let mut sidecar = path_b.clone().into_os_string();
        sidecar.push(".envelope");
        std::fs::write(sidecar, envelope.to_bytes()).unwrap();
        let own = engine();
        let (verified, version) = fetch_genesis(
            &snapshots,
            &vault_id,
            &genesis.genesis_snapshot_id.unwrap(),
            &genesis.genesis_container_sha256.unwrap(),
            &GenesisProof {
                epoch_key: &material_b.key,
                chain: &material_b.chain,
                own_engine_version: &own,
                artifacts: &artifacts,
            },
            &dir_b.path().join("genesis.container"),
        )
        .unwrap();
        let replica = bootstrap_replica(
            &path_b,
            &Arc::new(dek),
            &ReplicaSource {
                vault_id,
                root: 0,
                snapshot: &verified,
                engine_version: &version,
                own_engine_version: &own,
                held_voids: &[],
                closure: None,
            },
        )
        .unwrap();
        drop(replica);
        let mut vault_b = VaultController::open(&path_b);
        vault_b.unlock(PASSWORD).unwrap();

        Self {
            a: Device {
                dir: dir_a,
                vault: vault_a,
                material: material_a,
                witness: witness_a,
            },
            b: Device {
                dir: dir_b,
                vault: vault_b,
                material: material_b,
                witness: MockWitness::new(),
            },
            service: FakeService::new(vault_id),
            checking,
        }
    }

    fn acks(&self) -> usize {
        self.service.count(Method::Post, "acks")
    }

    /// A renames once per name and sends them all in one cycle. The command ids, in order.
    fn a_sends(&mut self, names: &[&str]) -> Vec<Uuid> {
        let sent = names
            .iter()
            .map(|name| self.a.rename(self.checking, name))
            .collect();
        self.a.cycle(&self.service).unwrap();
        sent
    }

    /// The command is applied once on each vault and held once by the service.
    fn assert_once(&self, command_id: Uuid) {
        let chain = &self.a.material.chain;
        let in_service = connect(&self.service, chain)
            .pull(0)
            .unwrap()
            .iter()
            .filter(|entry| {
                let parsed = parse_push(&entry.envelope, chain.vault_id()).unwrap();
                parsed.header.object_id == *command_id.as_bytes()
            })
            .count();
        assert_eq!(
            (
                self.a.logged(command_id),
                self.b.logged(command_id),
                in_service
            ),
            (1, 1, 1)
        );
    }

    fn assert_converged(&self) {
        assert_eq!(self.a.class_one(), self.b.class_one());
        assert!(self.a.outbox().is_empty());
        assert!(self.b.outbox().is_empty());
    }
}

// ---- E1 and E2: the controls. They use no cycle code; red means the fixture is wrong. ----------

#[test]
fn e1_control_the_founder_is_armed() {
    let world = World::new();
    assert_eq!(world.a.base_seq(), 0);
    assert!(world.a.outbox().is_empty());
}

#[test]
fn e2_control_the_second_vault_is_bootstrapped_and_granted() {
    let world = World::new();
    assert_eq!(world.b.base_seq(), 0);
    assert!(world.b.outbox().is_empty());
    assert_eq!(world.a.class_one(), world.b.class_one());
}

// ---- E3 to E5: each direction ------------------------------------------------------------------

#[test]
fn e3_to_e5_a_transaction_crosses_each_way() {
    let mut world = World::new();
    let record = |device: &Device, account_id: AccountId, minor: i64| {
        dispatch(
            device.worker(),
            WriteCommand::RecordTransaction {
                transaction_id: TransactionId::new(),
                account_id,
                amount: Money::new(minor, Currency::Usd),
                occurred_at: chrono::DateTime::from_timestamp(1_780_000_000, 0).unwrap(),
            },
        )
    };

    // E3: A records and cycles.
    let from_a = record(&world.a, world.checking, -1_299);
    let synced = world.a.cycle(&world.service).unwrap();
    assert_eq!(synced.confirmed.len(), 1);
    assert_eq!(
        (synced.confirmed[0].command_id, synced.confirmed[0].seq),
        (from_a, 1)
    );
    assert_eq!((synced.base_seq, synced.swaps), (1, 0));
    assert!(world.a.outbox().is_empty());
    assert_eq!(world.a.base_seq(), 1);
    assert_eq!((world.acks(), world.service.acked.get()), (1, 1));

    // E4: B, with nothing unsent, takes it in by one swap.
    assert_ne!(world.a.class_one(), world.b.class_one());
    let synced = world.b.cycle(&world.service).unwrap();
    assert_eq!((synced.base_seq, synced.swaps), (1, 1));
    assert!(synced.confirmed.is_empty());
    world.assert_converged();
    assert!(
        pre_rebase_path(&world.b.path()).exists(),
        "kept until the next accepted push"
    );

    // E5: the reverse direction.
    record(&world.b, world.checking, -4_200);
    let synced = world.b.cycle(&world.service).unwrap();
    assert_eq!((synced.confirmed.len(), synced.base_seq), (1, 2));
    assert!(
        !pre_rebase_path(&world.b.path()).exists(),
        "removed by the accepted push"
    );
    let synced = world.a.cycle(&world.service).unwrap();
    assert_eq!((synced.base_seq, synced.swaps), (2, 1));
    world.assert_converged();
}

// ---- E6: the service is unreachable ------------------------------------------------------------

#[test]
fn e6_both_edit_while_the_service_is_unreachable_and_converge_after() {
    let mut world = World::new();
    create_account(world.a.worker(), "From A");
    create_account(world.b.worker(), "From B");

    for device in [&mut world.a, &mut world.b] {
        let stop = device
            .cycle_with(&world.service, vec![Script::Lose], &|| true)
            .unwrap_err();
        assert_eq!(stop, Stop::Waiting { retry_after: None });
        assert!(stop.is_retryable());
        assert_eq!(device.outbox().len(), 1, "nothing lost");
    }
    assert_eq!(world.service.head_seq(), 0);
    assert_eq!(world.acks(), 0);

    world.a.cycle(&world.service).unwrap();
    let synced = world.b.cycle(&world.service).unwrap();
    assert_eq!((synced.swaps, synced.confirmed.len()), (1, 1));
    world.a.cycle(&world.service).unwrap();
    world.assert_converged();
}

// ---- E7: the same account renamed on both ------------------------------------------------------

#[test]
fn e7_a_conflicting_rename_is_queued_and_keeping_it_reaches_both() {
    let mut world = World::new();
    world.a.rename(world.checking, "A");
    let from_b = world.b.rename(world.checking, "B");
    world.a.cycle(&world.service).unwrap();

    let synced = world.b.cycle(&world.service).unwrap();
    assert_eq!(synced.swaps, 1);
    assert!(synced.confirmed.is_empty());
    assert_eq!(world.b.account_name(world.checking), "A");
    assert!(world.b.outbox().is_empty());
    let queued: Vec<(Uuid, String, Vec<u8>)> = {
        let conn = world.b.worker().read_connection().unwrap();
        let mut stmt = conn
            .prepare("SELECT command_id, reason, envelope FROM outbox_queue")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(queued.len(), 1);
    let (queued_id, reason, envelope) = &queued[0];
    assert_eq!((*queued_id, reason.as_str()), (from_b, "queue_choose"));
    let payload = EnvelopePlaintext::decode(envelope).unwrap().payload;
    let command = decode_payload(PAYLOAD_SCHEMA_VERSION, &payload).unwrap();
    assert!(matches!(
        &command,
        WriteCommand::UpdateAccount { id, name } if *id == world.checking && name == "B"
    ));

    // Keep queued, composed by hand (ADR 0073 1.2): no production call for it exists yet.
    let mut choice = meta();
    choice.causation_id = Some(*queued_id);
    world.b.worker().dispatch(choice, command).unwrap();
    world.b.cycle(&world.service).unwrap();
    world.a.cycle(&world.service).unwrap();
    assert_eq!(world.a.account_name(world.checking), "B");
    assert_eq!(world.b.account_name(world.checking), "B");
    world.assert_converged();
}

// ---- E8: reopen in the middle ------------------------------------------------------------------

#[test]
fn e8_a_lost_answer_is_completed_after_a_reopen_and_applied_once() {
    let mut world = World::new();
    let command_id = create_account(world.b.worker(), "From B");

    let stop = world
        .b
        .cycle_with(&world.service, vec![Script::LoseAnswer], &|| true)
        .unwrap_err();
    assert_eq!(stop, Stop::Waiting { retry_after: None });
    assert_eq!(world.service.head_seq(), 1);
    world.a.reopen();
    world.b.reopen();

    let synced = world.b.cycle(&world.service).unwrap();
    assert_eq!(synced.confirmed.len(), 1);
    world.a.cycle(&world.service).unwrap();
    assert_eq!(world.service.head_seq(), 1, "the service holds it once");
    world.assert_once(command_id);
    world.assert_converged();
}

#[test]
fn e8_a_reopen_after_the_swap_and_before_the_push_completes() {
    let mut world = World::new();
    let from_a = world.a_sends(&["A"])[0];
    let command_id = create_account(world.b.worker(), "From B");

    // The refused push, the rebase's pull and its probe; after the swap the push never arrives.
    let scripts = vec![Script::Pass, Script::Pass, Script::Pass, Script::Lose];
    let stop = world
        .b
        .cycle_with(&world.service, scripts, &|| true)
        .unwrap_err();
    assert_eq!(stop, Stop::Waiting { retry_after: None });
    assert_eq!(world.b.base_seq(), 1, "the swap was installed");
    assert_eq!(world.service.head_seq(), 1);
    world.a.reopen();
    world.b.reopen();

    let synced = world.b.cycle(&world.service).unwrap();
    assert_eq!((synced.swaps, synced.confirmed.len()), (0, 1));
    assert!(!pre_rebase_path(&world.b.path()).exists());
    world.a.cycle(&world.service).unwrap();
    assert_eq!(world.service.head_seq(), 2);
    world.assert_once(from_a);
    world.assert_once(command_id);
    world.assert_converged();
}

#[test]
fn e8_a_reopen_after_a_confirmed_push_sends_nothing_again() {
    let mut world = World::new();
    let command_id = create_account(world.b.worker(), "From B");
    world.b.cycle(&world.service).unwrap();
    world.a.reopen();
    world.b.reopen();

    let synced = world.b.cycle(&world.service).unwrap();
    assert!(synced.confirmed.is_empty());
    assert_eq!(world.service.head_seq(), 1);
    world.a.cycle(&world.service).unwrap();
    world.assert_once(command_id);
    world.assert_converged();
}

#[test]
fn a_refused_acknowledgement_is_sent_by_the_next_cycle() {
    let mut world = World::new();
    create_account(world.b.worker(), "From B");

    let scripts = vec![Script::Pass, Script::Pass, Script::Lose];
    let stop = world
        .b
        .cycle_with(&world.service, scripts, &|| true)
        .unwrap_err();
    assert_eq!(stop, Stop::Waiting { retry_after: None });
    assert_eq!((world.b.base_seq(), world.service.acked.get()), (1, 0));

    world.b.cycle(&world.service).unwrap();
    assert_eq!(world.service.acked.get(), 1);
}

// ---- E9: a death at each of the swap's crash points ---------------------------------------------

#[test]
fn e9_a_death_at_each_crash_point_is_recovered_and_the_next_cycle_converges() {
    for (point, recovery) in [
        (CrashPoint::Frozen, RebaseRecovery::Clean),
        (
            CrashPoint::PreparingJournalWritten,
            RebaseRecovery::RolledBack,
        ),
        (
            CrashPoint::PreparedJournalWritten,
            RebaseRecovery::RolledBack,
        ),
        (CrashPoint::Committed, RebaseRecovery::RolledForward),
        (
            CrashPoint::OldSideFilesRemoved,
            RebaseRecovery::RolledForward,
        ),
        (CrashPoint::OldLiveKept, RebaseRecovery::RolledForward),
        (CrashPoint::RebuiltInstalled, RebaseRecovery::RolledForward),
        (CrashPoint::BaseInstalled, RebaseRecovery::RolledForward),
        (CrashPoint::ArtifactsRemoved, RebaseRecovery::RolledForward),
    ] {
        let mut world = World::new();
        world.a_sends(&["A"]);
        let command_id = create_account(world.b.worker(), "From B");

        let stop = world
            .b
            .cycle_hooked(&world.service, &|_| {}, Some(point))
            .unwrap_err();
        assert_eq!(stop, Stop::LocalFault, "{point:?}");
        world.b.reopen();
        assert_eq!(world.b.vault.rebase_recovery(), recovery, "{point:?}");

        let synced = world.b.cycle(&world.service).unwrap();
        assert_eq!(synced.confirmed.len(), 1, "{point:?}");
        world.a.cycle(&world.service).unwrap();
        assert_eq!(world.service.head_seq(), 2, "{point:?}");
        assert_eq!(world.b.logged(command_id), 1, "{point:?}");
        world.assert_converged();
    }
}

// ---- E10: nothing to do with Sync ---------------------------------------------------------------

#[test]
fn e10_a_vault_never_set_up_and_a_refused_permit_make_no_call() {
    let mut world = World::new();
    let dir = tempfile::tempdir().unwrap();
    let mut vault = VaultController::open(dir.path().join("vault.db"));
    vault.create(PASSWORD).unwrap();
    create_account(worker(&vault), "Never set up");
    // It has no Sync identity, so another vault's stands in: the cycle must end before using it.
    let before = world.service.seen.borrow().len();
    let stop = vault.sync_cycle(
        &world.service,
        credential(),
        &world.b.material.device(),
        &world.b.witness,
        &|| true,
    );
    assert_eq!(stop, Err(Stop::NotSetUp));
    assert_eq!(world.service.seen.borrow().len(), before);
    let count = |sql: &str| -> i64 {
        worker(&vault)
            .read_connection()
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(count("SELECT count(*) FROM sync_outbox"), 0);
    assert_eq!(count("SELECT count(*) FROM sync_base"), 0);
    assert_eq!(count("SELECT count(*) FROM accounts"), 1);

    let command_id = create_account(world.b.worker(), "While off");
    let before = world.service.seen.borrow().len();
    let stop = world.b.cycle_over(&world.service, &|| false);
    assert_eq!(stop, Err(Stop::Off));
    assert_eq!(world.service.seen.borrow().len(), before);
    assert_eq!(world.b.outbox(), [(command_id, "Pending".to_owned())]);
}

#[test]
fn a_permit_refused_before_the_swap_leaves_the_vault_as_it_was() {
    let mut world = World::new();
    world.a_sends(&["A"]);
    let before = world.b.held();
    let pulls = world.service.count(Method::Get, "envelopes");
    let service = &world.service;

    // Off as soon as this cycle has pulled.
    let stop = world.b.cycle_with(service, Vec::new(), &|| {
        service.count(Method::Get, "envelopes") == pulls
    });

    assert_eq!(stop, Err(Stop::Off));
    assert!(world.b.held() == before, "the live vault changed");
    assert!(!rebase_scratch_path(&world.b.path()).exists());
    assert!(!pre_rebase_path(&world.b.path()).exists());
}

#[test]
fn a_permit_refused_after_the_first_page_sends_no_second_one() {
    let mut world = World::new();
    world.a_sends(&["A1", "A2"]);
    world.service.page_max.set(1);
    let before = world.b.held();
    let pulls = world.service.count(Method::Get, "envelopes");
    let acks = world.acks();
    let service = &world.service;

    let stop = world.b.cycle_with(service, Vec::new(), &|| {
        service.count(Method::Get, "envelopes") == pulls
    });

    assert_eq!(stop, Err(Stop::Off));
    assert_eq!(world.service.count(Method::Get, "envelopes"), pulls + 1);
    assert_eq!(world.acks(), acks);
    assert!(world.b.held() == before, "the live vault changed");
    assert!(!rebase_scratch_path(&world.b.path()).exists());
    assert!(!pre_rebase_path(&world.b.path()).exists());
}

#[test]
fn a_command_recorded_while_the_rebuild_was_made_is_kept_and_the_rebuild_redone() {
    let mut world = World::new();
    world.a_sends(&["A"]);
    let once = Cell::new(false);
    let recorded = RefCell::new(None);

    let synced = world
        .b
        .cycle_hooked(
            &world.service,
            &|kernel| {
                if !once.replace(true) {
                    *recorded.borrow_mut() = Some(create_account(&kernel.worker, "Meanwhile"));
                }
            },
            None,
        )
        .unwrap();

    let command_id = recorded.into_inner().unwrap();
    assert_eq!((synced.swaps, synced.confirmed.len()), (1, 1));
    assert_eq!(synced.confirmed[0].command_id, command_id);
    assert_eq!(world.b.logged(command_id), 1);
}

#[test]
fn a_rebuild_left_behind_does_not_stop_the_next_cycle() {
    let mut world = World::new();
    world.a_sends(&["A"]);
    let scratch = rebase_scratch_path(&world.b.path());
    std::fs::create_dir_all(scratch.parent().unwrap()).unwrap();
    std::fs::write(&scratch, b"left behind").unwrap();

    let synced = world.b.cycle(&world.service).unwrap();

    assert_eq!(synced.swaps, 1);
    assert!(!scratch.exists());
}

/// A log that gains one envelope after each pull.
struct Moving<'a> {
    service: &'a FakeService,
    later: RefCell<VecDeque<Vec<u8>>>,
}

impl Transport for Moving<'_> {
    fn send(&self, request: &Request<'_>) -> Result<Response<'_>, TransportError> {
        let answer = self.service.send(request);
        if request.method == Method::Get && request.path.contains("envelopes") {
            if let Some(next) = self.later.borrow_mut().pop_front() {
                self.service.append(next);
            }
        }
        answer
    }
}

#[test]
fn a_log_that_keeps_moving_ends_the_cycle_at_the_swap_limit() {
    let mut world = World::new();
    // A's five envelopes, taken from a log B does not read.
    let source = FakeService::new(*world.a.material.chain.vault_id());
    for name in ["1", "2", "3", "4", "5"] {
        world.a.rename(world.checking, name);
    }
    world.a.cycle(&source).unwrap();
    let mut later: VecDeque<Vec<u8>> = connect(&source, &world.a.material.chain)
        .pull(0)
        .unwrap()
        .into_iter()
        .map(|entry| entry.envelope)
        .collect();
    assert_eq!(later.len(), 5);
    world.service.append(later.pop_front().unwrap());
    let log = Moving {
        service: &world.service,
        later: RefCell::new(later),
    };

    let synced = world.b.cycle_over(log, &|| true).unwrap();

    assert!(synced.swap_limit_reached);
    assert_eq!(synced.swaps, MAX_SWAPS_PER_CYCLE);
    assert_eq!((synced.base_seq, world.service.acked.get()), (3, 3));
    assert!(!rebase_scratch_path(&world.b.path()).exists());
}

// ---- E11: the service refuses -------------------------------------------------------------------

#[test]
fn e11_a_revoked_or_forbidden_device_stops_by_name_and_changes_nothing() {
    for code in ["DeviceRevoked", "Forbidden"] {
        let mut world = World::new();
        world.a_sends(&["A"]);
        let before = world.b.held();
        let acks = world.acks();
        let refusal = Script::Answer {
            status: 403,
            retry_after: None,
            body: fake_service::error_body(code, json!({})),
        };

        let stop = world
            .b
            .cycle_with(&world.service, vec![refusal], &|| true)
            .unwrap_err();

        assert_eq!(stop, Stop::Denied(code));
        assert!(!stop.is_retryable());
        assert!(world.b.held() == before, "{code}: the local vault changed");
        assert_eq!(world.acks(), acks);
        let command_id = create_account(world.b.worker(), "Later");
        assert_eq!(world.b.outbox(), [(command_id, "Pending".to_owned())]);
    }
}

#[test]
fn e11_suspended_writes_stop_by_name_and_keep_the_command() {
    let mut world = World::new();
    world.a_sends(&["A"]);
    world.b.cycle(&world.service).unwrap();
    let command_id = create_account(world.b.worker(), "From B");
    let refusal = || Script::Answer {
        status: 403,
        retry_after: None,
        body: fake_service::error_body("WritesSuspended", json!({})),
    };
    let acks = world.acks();

    let stop = world
        .b
        .cycle_with(&world.service, vec![refusal()], &|| true)
        .unwrap_err();

    assert_eq!(stop, Stop::WritesSuspended);
    assert_eq!(world.b.base_seq(), 1);
    // The push saved what it sealed before it was refused.
    assert_eq!(world.b.outbox(), [(command_id, "Approved".to_owned())]);
    assert_eq!(world.acks(), acks);

    // The retry sends the saved bytes, so its refusal writes nothing.
    let before = world.b.held();
    let pushes = world.service.count(Method::Post, "envelopes");
    let stop = world
        .b
        .cycle_with(&world.service, vec![refusal()], &|| true)
        .unwrap_err();
    assert_eq!(stop, Stop::WritesSuspended);
    assert_eq!(world.service.count(Method::Post, "envelopes"), pushes + 1);
    assert!(world.b.held() == before, "the local vault changed");
    assert_eq!(world.acks(), acks);
    let later = create_account(world.b.worker(), "Later");
    assert_eq!(
        world.b.outbox(),
        [
            (command_id, "Approved".to_owned()),
            (later, "Pending".to_owned())
        ]
    );
}

// ---- E12: a void in the log (conditional on Decision 56) -----------------------------------------

/// The fake only ever sends `voids: []`. With `at_seven`, every page and mismatch also holds a
/// void at position 7, past the fake's six envelopes. The client reads no member of it.
struct Voided<'a> {
    service: &'a FakeService,
    at_seven: bool,
}

impl Transport for Voided<'_> {
    fn send(&self, request: &Request<'_>) -> Result<Response<'_>, TransportError> {
        let mut response = self.service.send(request)?;
        if !self.at_seven || !request.path.contains("envelopes") {
            return Ok(response);
        }
        let mut bytes = Vec::new();
        response.body.read_to_end(&mut bytes).unwrap();
        let mut body: Value = serde_json::from_slice(&bytes).unwrap();
        let page = match (request.method, response.status) {
            (Method::Get, 200) => Some(&mut body),
            (Method::Post, 409) => body.pointer_mut("/error/details"),
            _ => None,
        };
        if let Some(page) = page {
            page["head_seq"] = json!("7");
            page["voids"] = json!([{
                "position": "7",
                "void_id": "ab".repeat(32),
                "record": "AAAA",
            }]);
            bytes = body.to_string().into_bytes();
        }
        response.body = Box::new(Cursor::new(bytes));
        Ok(response)
    }
}

#[test]
fn e12_a_void_in_the_log_stops_every_cycle_and_moves_nothing() {
    assert_voids_stop_every_cycle(true);
}

#[test]
fn e12_control_an_empty_voids_member_is_the_same_stop() {
    assert_voids_stop_every_cycle(false);
}

/// A holds 1 to 6 in the log, B has applied 1 to 4, and the log then answers with `voids`.
fn assert_voids_stop_every_cycle(at_seven: bool) {
    let mut world = World::new();
    world.a_sends(&["A1", "A2", "A3", "A4"]);
    world.b.cycle(&world.service).unwrap();
    world.a_sends(&["A5", "A6"]);
    world.service.voids.set(true);
    let before = world.b.held();
    assert_eq!(before.next_to_apply, Some(5));
    let acks = world.acks();
    let service = &world.service;
    let log = || Voided { service, at_seven };

    let stop = world.b.cycle_over(log(), &|| true).unwrap_err();
    assert_eq!(stop, Stop::VoidInLog);
    assert!(!stop.is_retryable());
    assert!(world.b.held() == before, "a stop changed the vault");
    assert_eq!(world.service.count(Method::Post, "acks"), acks);

    // Closing can checkpoint the WAL and unlock can write the live DB. Only
    // the Sync state and the separate base image must survive byte-for-byte.
    assert_eq!(world.b.base_seq(), 4);
    world.b.reopen();
    let reopened = world.b.held();
    assert_eq!(reopened.next_to_apply, before.next_to_apply);
    assert_eq!(reopened.outbox, before.outbox);
    assert_eq!(world.b.base_seq(), 4);
    assert!(reopened.files[2] == before.files[2], "base image changed");

    assert_eq!(world.b.cycle_over(log(), &|| true), Err(Stop::VoidInLog));
    assert!(world.b.held() == reopened, "a stop changed the vault");
    let command_id = create_account(world.b.worker(), "Later");
    assert_eq!(world.b.cycle_over(log(), &|| true), Err(Stop::VoidInLog));
    assert_eq!(
        world.b.outbox().iter().map(|r| r.0).collect::<Vec<_>>(),
        [command_id]
    );
    assert_eq!(world.b.base_seq(), 4);
    assert_eq!(
        world.b.held().next_to_apply,
        Some(5),
        "the cursor never moved"
    );
    assert_eq!(world.service.count(Method::Post, "acks"), acks);
}

// ---- K1 to K5: the stored switch (personal-cfo-915.28) -----------------------------------------

#[test]
fn k1_a_stored_off_makes_no_request() {
    let mut world = World::new();
    let command_id = create_account(world.b.worker(), "While off");
    world.b.vault.turn_sync_off().unwrap();
    let before = world.service.seen.borrow().len();

    let stop = world.b.cycle(&world.service);

    assert_eq!(stop, Err(Stop::Off));
    assert_eq!(world.service.seen.borrow().len(), before);
    assert_eq!(world.b.outbox(), [(command_id, "Pending".to_owned())]);

    // A vault that is not unlocked has no switch to read.
    let dir = tempfile::tempdir().unwrap();
    let locked = VaultController::open(dir.path().join("vault.db"));
    assert!(matches!(
        locked.sync_switch(),
        Err(SwitchError::Unavailable)
    ));
    assert!(matches!(
        locked.turn_sync_off(),
        Err(SwitchError::Unavailable)
    ));
    assert!(matches!(
        locked.turn_sync_on(),
        Err(SwitchError::Unavailable)
    ));
}

#[test]
fn k2_an_edit_made_while_off_is_pushed_once_after_on() {
    let mut world = World::new();
    world.b.vault.turn_sync_off().unwrap();
    let command_id = create_account(world.b.worker(), "While off");
    assert_eq!(world.b.cycle(&world.service), Err(Stop::Off));
    assert_eq!(world.service.head_seq(), 0);

    world.b.vault.turn_sync_on().unwrap();
    assert_eq!(world.b.vault.sync_switch().unwrap(), Switch::On);
    let synced = world.b.cycle(&world.service).unwrap();
    assert_eq!(synced.confirmed.len(), 1);
    world.a.cycle(&world.service).unwrap();

    assert_eq!(world.service.head_seq(), 1);
    world.assert_once(command_id);
    world.assert_converged();
}

#[test]
fn k3_both_sides_changed_while_one_was_off_converge_after_on() {
    let mut world = World::new();
    let record = |device: &Device, account_id: AccountId, minor: i64, at: i64| {
        dispatch(
            device.worker(),
            WriteCommand::RecordTransaction {
                transaction_id: TransactionId::new(),
                account_id,
                amount: Money::new(minor, Currency::Usd),
                occurred_at: chrono::DateTime::from_timestamp(at, 0).unwrap(),
            },
        )
    };
    world.b.vault.turn_sync_off().unwrap();
    let from_a = record(&world.a, world.checking, -1_299, 1_780_000_000);
    world.a.cycle(&world.service).unwrap();
    let from_b = record(&world.b, world.checking, -4_200, 1_780_086_400);
    assert_eq!(world.b.cycle(&world.service), Err(Stop::Off));

    world.b.vault.turn_sync_on().unwrap();
    world.b.cycle(&world.service).unwrap();
    world.a.cycle(&world.service).unwrap();

    world.assert_once(from_a);
    world.assert_once(from_b);
    world.assert_converged();
    let rows = |device: &Device| device.worker().recent_transactions(500).unwrap();
    assert_eq!(rows(&world.a).len(), 2);
    assert_eq!(rows(&world.a), rows(&world.b));
    for device in [&world.a, &world.b] {
        assert_eq!(
            device.worker().account_balance(world.checking).unwrap(),
            Some(Money::new(-5_499, Currency::Usd))
        );
    }
}

#[test]
fn k4_an_unreadable_setting_is_a_local_fault_and_makes_no_request() {
    let mut world = World::new();
    create_account(world.b.worker(), "From B");
    world
        .b
        .worker()
        .write_sync_state(|tx| -> Result<(), db_worker::DbError> {
            tx.execute(
                "INSERT INTO settings (key, value, value_schema_version, updated_at)
                 VALUES ('device.sync_off', '2', 1, 'planted')",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let before = world.service.seen.borrow().len();

    let stop = world.b.cycle(&world.service);

    assert_eq!(stop, Err(Stop::LocalFault));
    assert_eq!(world.service.seen.borrow().len(), before);
    assert!(matches!(
        world.b.vault.sync_switch(),
        Err(SwitchError::Unavailable)
    ));
}

#[test]
fn k5_control_a_refused_permit_with_the_switch_on_is_still_off() {
    let mut world = World::new();
    create_account(world.b.worker(), "From B");
    assert_eq!(world.b.vault.sync_switch().unwrap(), Switch::On);
    let before = world.service.seen.borrow().len();

    let stop = world.b.cycle_over(&world.service, &|| false);

    assert_eq!(stop, Err(Stop::Off));
    assert_eq!(world.service.seen.borrow().len(), before);
}
