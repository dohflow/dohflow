//! One step of the Sync cycle (A3-1) for a second device, against the in-memory log in
//! `support/`. The founder and enrollment fixture is the one `sync_two_replica.rs` uses, cut to
//! what these tests need.
//!
//! Not shown here: installing a prepared rebase (tests go on in copies of its files), any
//! acknowledgement, and how a wire answer becomes a `ServiceStop`.

#![allow(dead_code)]

#[path = "support/artifact_cycle.rs"]
mod artifact_cycle;
#[path = "support/artifacts.rs"]
mod artifacts;
mod common;
#[path = "support/cycle_service.rs"]
mod cycle_service;
#[path = "support/log_service.rs"]
mod log_service;
#[path = "../../vault-crypto/tests/common/snapshot_service.rs"]
mod snapshot_service;

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use common::{meta, sample_account};
use core_ledger::AccountId;
use cycle_service::{Call, Cycle, Faults};
use db_worker::base_image::{base_image_path, base_image_temp_path};
use db_worker::rebase::SwapInputs;
use db_worker::sync_bootstrap::{bootstrap_replica, ReplicaSource};
use db_worker::sync_enable::{enable_sync, EnableOutcome, EnablingDevice};
use db_worker::sync_genesis;
use db_worker::sync_genesis_gap::{fetch_genesis, reconcile_genesis_gap_with, GenesisProof};
use db_worker::sync_loop::{step, Evidence, ServiceStop, Step, Stop};
use db_worker::sync_push::{push_pending, Confirmed, LogError, PushDevice, PushError};
use db_worker::sync_rebase::{prepare_follow, prepare_rebase};
use db_worker::{DbWorker, Outcome, WriteCommand};
use log_service::LogService;
use platform_mock::{MockSecretStore, MockWitness};
use platform_traits::{CounterContext, RollbackWitness};
use rusqlite::types::Value;
use snapshot_service::{Credential, FakeSnapshotService};
use sync_core::header::OBJECT_ENVELOPE;
use sync_core::membership::{
    verify_chain, Action, MembershipBody, Reason, SignedRecord, VerifiedState, KEM_ID,
    MAX_EPOCH_BODY, SUITE_ID,
};
use sync_core::status::{EngineVersion, SyncStatus};
use uuid::Uuid;
use vault_crypto::sync::TagSecret;
use vault_crypto::sync_custody::SyncKeyCustody;
use vault_crypto::sync_envelope::EpochKey;
use vault_crypto::sync_keys::DeviceKeys;
use vault_crypto::sync_records::{
    accept_records, seal_epoch_record, sign_membership, RecipientKeys, SealSpec,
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

/// The founding device: one account, Sync enabled and armed on its genesis.
struct Founder {
    _dir: tempfile::TempDir,
    dek: Dek,
    worker: DbWorker,
    secrets: MockSecretStore,
    witness: MockWitness,
    service: FakeSnapshotService,
    artifacts: artifacts::FakeService,
    account: AccountId,
}

impl Founder {
    fn armed() -> Self {
        Self::armed_after(Vec::new())
    }

    /// [`Self::armed`], with `earlier` run after the account is made and before Sync is enabled.
    fn armed_after(earlier: Vec<WriteCommand>) -> Self {
        Self::armed_around(earlier, |_, _| {})
    }

    /// [`Self::armed_after`], with `gap` run between the genesis export and the arming.
    fn armed_around(earlier: Vec<WriteCommand>, gap: impl FnOnce(&DbWorker, AccountId)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let dek = vault_crypto::generate_dek().unwrap();
        let worker =
            DbWorker::open_with_raw_key(dir.path().join("a.vault"), copy_dek(&dek)).unwrap();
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
        for command in earlier {
            worker.dispatch(meta(), command).unwrap();
        }
        let founder = Self {
            _dir: dir,
            dek,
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
        gap(&founder.worker, founder.account);

        let chain = founder.genesis_chain();
        let key = founder.custody().load_epoch_key(&chain, 1).unwrap();
        founder.service.set_credential(Credential::Device);
        reconcile_genesis_gap_with(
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

/// Enroll a second device by a same-key grant and give what each device then holds.
fn enroll(founder: &Founder) -> (MockSecretStore, VerifiedState, VerifiedState) {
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
    let grant = seal_epoch_record(&SealSpec {
        reason: Reason::Grant,
        membership_head: SignedRecord::parse(&add, MAX_EPOCH_BODY).unwrap().id(),
        prev_epoch_id: chain.epoch_head_id(),
        sealer: &signer,
        epoch_key: &founder.custody().load_epoch_key(&chain, 1).unwrap(),
        tag_secret: &founder.custody().load_tag_secret(&chain).unwrap(),
        recipients: &[RecipientKeys {
            device_id: SECOND_DEVICE_ID,
            public: keys.public(),
        }],
    })
    .unwrap();
    let genesis = founder.genesis();
    let at_a = accept_records(&chain, &[&add], &[&grant], &signer).unwrap();
    founder.custody().install(&at_a).unwrap();
    let at_b = accept_records(
        &VerifiedState::empty(founder.vault_id()),
        &[&genesis.membership_record, &add],
        &[&genesis.epoch_record, &grant],
        &keys,
    )
    .unwrap();
    SyncKeyCustody::new(&secrets, founder.vault_id())
        .install(&at_b)
        .unwrap();
    (secrets, at_a.state, at_b.state)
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

/// The second device's vault, built from the founder's published genesis.
fn second_replica(
    founder: &Founder,
    b: &Material,
    dek: &Arc<Dek>,
) -> (tempfile::TempDir, DbWorker) {
    let dir = tempfile::tempdir().unwrap();
    let genesis = founder.genesis();
    let own = engine();
    let no_artifacts = artifacts::FakeService::default();
    let (verified, version) = fetch_genesis(
        &founder.service,
        &founder.vault_id(),
        &genesis.genesis_snapshot_id.unwrap(),
        &genesis.genesis_container_sha256.unwrap(),
        &GenesisProof {
            epoch_key: &b.key,
            chain: &b.chain,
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

/// Command id, state, saved envelope and bound position of every outbox row.
type OutboxRows = Vec<(Uuid, String, Option<Vec<u8>>, Option<i64>)>;

fn outbox(worker: &DbWorker) -> OutboxRows {
    let conn = worker.read_connection().unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT command_id, state, sealed_container, bound_seq
               FROM sync_outbox ORDER BY op_seq",
        )
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn states(worker: &DbWorker) -> Vec<(Uuid, String)> {
    outbox(worker)
        .into_iter()
        .map(|(id, state, _, _)| (id, state))
        .collect()
}

fn base_row(worker: &DbWorker) -> (i64, Option<Vec<u8>>, String) {
    worker
        .read_connection()
        .unwrap()
        .query_row(
            "SELECT base_seq, base_digest, state FROM sync_base WHERE singleton = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
}

fn next_to_apply(worker: &DbWorker) -> u64 {
    worker.sync_position().unwrap().unwrap().next_to_apply
}

fn next_envelope_counter(worker: &DbWorker) -> Option<i64> {
    worker
        .read_connection()
        .unwrap()
        .query_row(
            "SELECT max(next_counter) FROM sync_counter_register WHERE object_type = ?1",
            [OBJECT_ENVELOPE],
            |r| r.get(0),
        )
        .unwrap()
}

fn read_if_present(path: &Path) -> Option<Vec<u8>> {
    match std::fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("cannot read a vault file: {error}"),
    }
}

/// The rows, files and cursor a stop must leave as they were.
#[derive(PartialEq)]
struct Held {
    files: [Option<Vec<u8>>; 3],
    outbox: OutboxRows,
    base: (i64, Option<Vec<u8>>, String),
    next_to_apply: u64,
}

fn held(worker: &DbWorker) -> Held {
    let mut wal = worker.db_path().as_os_str().to_owned();
    wal.push("-wal");
    Held {
        files: [
            read_if_present(worker.db_path()),
            read_if_present(&PathBuf::from(wal)),
            read_if_present(&base_image_path(worker.db_path())),
        ],
        outbox: outbox(worker),
        base: base_row(worker),
        next_to_apply: next_to_apply(worker),
    }
}

/// The founder, the second device's vault and the service between them.
struct World {
    founder: Founder,
    a: Material,
    b: Material,
    dir: tempfile::TempDir,
    dek: Arc<Dek>,
    worker: DbWorker,
    service: Cycle,
    witness: MockWitness,
}

impl World {
    fn new() -> Self {
        Self::with_founder(Founder::armed())
    }

    fn with_founder(founder: Founder) -> Self {
        let (secrets, chain_a, chain_b) = enroll(&founder);
        let vault_id = founder.vault_id();
        let a = Material::load(vault_id, FOUNDER.device_id, &founder.secrets, chain_a);
        let b = Material::load(vault_id, SECOND_DEVICE_ID, &secrets, chain_b);
        let dek = Arc::new(vault_crypto::generate_dek().unwrap());
        let (dir, worker) = second_replica(&founder, &b, &dek);
        let service = Cycle::new(LogService::new(vault_id, a.chain.clone()));
        Self {
            founder,
            a,
            b,
            dir,
            dek,
            worker,
            service,
            witness: MockWitness::new(),
        }
    }

    fn rename(&self, name: &str) -> Uuid {
        rename(&self.worker, self.founder.account, name)
    }

    fn scratch(&self) -> PathBuf {
        self.dir.path().join("b.scratch")
    }

    fn step_with(&mut self, permit: &dyn Fn() -> bool) -> Result<Step, Stop> {
        let scratch = self.scratch();
        step(
            &self.worker,
            &mut self.service,
            &self.b.device(),
            &self.witness,
            &scratch,
            permit,
        )
    }

    fn step(&mut self) -> Result<Step, Stop> {
        self.step_with(&|| true)
    }

    fn stop(&mut self) -> Stop {
        self.step().unwrap_err()
    }

    /// The founder renames the account once per name and pushes, with an honest service.
    fn founder_pushes(&mut self, names: &[&str]) {
        for name in names {
            rename(&self.founder.worker, self.founder.account, name);
        }
        let faults = std::mem::take(&mut self.service.faults);
        push_pending(
            &self.founder.worker,
            &mut self.service,
            &self.a.device(),
            &self.founder.witness,
        )
        .unwrap();
        self.service.faults = faults;
        self.service.calls.clear();
        self.service.pushed.clear();
    }

    /// Go on in a copy of a prepared rebase. This is not the swap.
    fn continue_on_copy(&mut self, inputs: &SwapInputs) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.vault");
        let base = base_image_path(&path);
        std::fs::create_dir_all(base.parent().unwrap()).unwrap();
        std::fs::copy(&inputs.scratch_path, &path).unwrap();
        std::fs::copy(&inputs.new_base_path, &base).unwrap();
        // The swap leaves the blob directory where it is.
        if let Ok(blobs) = std::fs::read_dir(self.worker.blobs_dir()) {
            let kept = dir.path().join("blobs");
            std::fs::create_dir_all(&kept).unwrap();
            for blob in blobs {
                let blob = blob.unwrap();
                std::fs::copy(blob.path(), kept.join(blob.file_name())).unwrap();
            }
        }
        self.worker = DbWorker::open_with_raw_key(&path, copy_dek(&self.dek)).unwrap();
        self.dir = dir;
    }

    /// Envelopes at 1 to 6 and a second device that has applied 1 to 4. The void at 7 is the
    /// service's to report.
    fn before_a_void() -> Self {
        let mut world = Self::new();
        world.founder_pushes(&["A1", "A2", "A3", "A4"]);
        let Ok(Step::Swap(prepared)) = world.step() else {
            panic!("the first four were not taken in");
        };
        world.continue_on_copy(&prepared.inputs);
        world.founder_pushes(&["A5", "A6"]);
        assert_eq!(world.service.log.head_seq(), 6);
        assert_eq!(next_to_apply(&world.worker), 5);
        world.service.faults.voids = Some(vec![7]);
        world
    }

    /// Close the second device's vault and open it again. The service and the witness live on.
    fn reopen(self) -> Self {
        let Self {
            founder,
            a,
            b,
            dir,
            dek,
            worker,
            service,
            witness,
        } = self;
        drop(worker);
        let worker =
            DbWorker::open_with_raw_key(dir.path().join("b.vault"), copy_dek(&dek)).unwrap();
        Self {
            founder,
            a,
            b,
            dir,
            dek,
            worker,
            service,
            witness,
        }
    }

    /// Run `sql` on the second device's vault, past the worker.
    fn tamper(&self, sql: &str) {
        self.worker
            .read_connection()
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    }
}

// The two controls. They use no code of the step: red means the fixture or the wrapped service is
// wrong, and nothing below says anything.

#[test]
fn control_the_a1_fixture_pushes_and_confirms_through_the_wrapped_service() {
    let mut world = World::new();
    let command_id = world.rename("B");

    let result = push_pending(
        &world.worker,
        &mut world.service,
        &world.b.device(),
        &world.witness,
    );

    assert_eq!(result, Ok(vec![Confirmed { command_id, seq: 1 }]));
    assert!(outbox(&world.worker).is_empty());
}

#[test]
fn control_a_stale_push_prepares_a_rebase_through_the_wrapped_service() {
    let mut world = World::new();
    world.founder_pushes(&["A"]);
    world.rename("B");

    let pushed = push_pending(
        &world.worker,
        &mut world.service,
        &world.b.device(),
        &world.witness,
    );
    assert_eq!(
        pushed,
        Err(PushError::Log(LogError::HeadMismatch { head_seq: 1 }))
    );
    let scratch = world.scratch();
    let prepared = prepare_rebase(
        &world.worker,
        &mut world.service,
        &world.b.device(),
        &scratch,
    );
    assert!(matches!(prepared, Ok(Some(_))), "{prepared:?}");
}

#[test]
fn an_empty_outbox_at_the_head_is_idle_and_names_the_head() {
    let mut world = World::new();
    assert!(matches!(world.step(), Ok(Step::Idle { head: 0 })));
    assert_eq!(world.service.calls, [Call::Pull(0)]);

    world.rename("B");
    assert!(matches!(world.step(), Ok(Step::Confirmed(_))));
    world.service.calls.clear();
    assert!(matches!(world.step(), Ok(Step::Idle { head: 1 })));
    assert_eq!(world.service.calls, [Call::Pull(1)]);
    assert!(!world.scratch().exists());
}

#[test]
fn a_push_is_confirmed_and_the_base_advances() {
    let mut world = World::new();
    let command_id = world.rename("B");

    let Ok(Step::Confirmed(confirmed)) = world.step() else {
        panic!("not confirmed");
    };

    assert_eq!(confirmed, [Confirmed { command_id, seq: 1 }]);
    assert_eq!(base_row(&world.worker).0, 1);
    assert!(outbox(&world.worker).is_empty());
    // No acknowledgement: that is the caller's, after it has seen the base.
    assert_eq!(world.service.calls, [Call::Push, Call::Pull(0)]);
}

#[test]
fn a_stale_push_returns_a_swap_and_changes_no_live_row() {
    let mut world = World::new();
    world.founder_pushes(&["A"]);
    let command_id = world.rename("B");
    let base = base_row(&world.worker);
    let cursor = next_to_apply(&world.worker);

    let Ok(Step::Swap(prepared)) = world.step() else {
        panic!("no swap");
    };

    assert_eq!(prepared.inputs.head_seq, 1);
    // The push, the rebase's pull and its probe.
    assert_eq!(world.service.calls, [Call::Push, Call::Pull(0), Call::Push]);
    assert_eq!(account_name(&world.worker, world.founder.account), "B");
    assert_eq!(base_row(&world.worker), base);
    assert_eq!(next_to_apply(&world.worker), cursor);
    // The push saved what it sealed before it was refused.
    assert_eq!(states(&world.worker), [(command_id, "Approved".to_owned())]);
}

#[test]
fn a_probe_protocol_fork_halts_before_a_later_probe_can_mask_it() {
    let mut world = World::new();
    let ids = [world.rename("B1"), world.rename("B2")];
    world.founder_pushes(&["A"]);
    let before = held(&world.worker);
    let waiting = ServiceStop::Waiting {
        retry_after: Some(7),
    };
    world.service.faults.single_push_stops = [ServiceStop::ProtocolFork, waiting].into();

    let stop = world.stop();
    assert_eq!(stop, Stop::Halted(Evidence::ProtocolFork));
    assert!(!stop.is_retryable());
    assert_eq!(world.service.calls, [Call::Push, Call::Pull(0), Call::Push]);
    assert_eq!(
        world.service.faults.single_push_stops.front(),
        Some(&waiting)
    );
    assert_eq!(world.service.log.head_seq(), 1);
    assert!(!world.scratch().exists());
    let after = held(&world.worker);
    assert!(after.base == before.base);
    assert_eq!(after.files[2], before.files[2]);
    assert_eq!(after.next_to_apply, before.next_to_apply);
    assert_eq!(after.outbox.len(), ids.len());
    for (i, (id, state, sealed, bound)) in after.outbox.iter().enumerate() {
        assert_eq!(*id, ids[i]);
        assert_eq!(state, "Approved");
        assert_eq!(sealed.as_ref(), Some(&world.service.pushed[0][i]));
        assert_eq!(*bound, None);
    }
    assert_eq!(
        world.service.pushed[1].as_slice(),
        &world.service.pushed[0][..1]
    );
}

// ---- the founder's first rebuild: its base is the genesis ----------------------------------------

/// A founder whose history before Sync has two commands, one of them with a replay-owned audit row.
fn world_with_history() -> World {
    World::with_founder(Founder::armed_after(vec![
        WriteCommand::SetHouseholdTimezone {
            timezone: "Europe/Paris".to_owned(),
        },
    ]))
}

/// The second device renames the account and pushes it: the log holds one envelope.
fn second_pushes(world: &mut World) -> Uuid {
    let command_id = world.rename("B");
    push_pending(
        &world.worker,
        &mut world.service,
        &world.b.device(),
        &world.witness,
    )
    .unwrap();
    command_id
}

fn all_rows(conn: &rusqlite::Connection, sql: &str) -> Vec<Vec<Value>> {
    let mut stmt = conn.prepare(sql).unwrap();
    let width = stmt.column_count();
    stmt.query_map([], |r| {
        (0..width)
            .map(|i| r.get(i))
            .collect::<rusqlite::Result<Vec<Value>>>()
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

/// The command ids of the log, in `op_seq` order.
fn logged(conn: &rusqlite::Connection) -> Vec<Uuid> {
    let mut stmt = conn
        .prepare("SELECT command_id FROM operation_log ORDER BY op_seq")
        .unwrap();
    stmt.query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// The founder's history as `(log, provenance links, replay-owned audit rows)`.
fn history(conn: &rusqlite::Connection) -> [Vec<Vec<Value>>; 3] {
    [
        "SELECT * FROM operation_log ORDER BY op_seq",
        "SELECT * FROM provenance_links ORDER BY op_seq, entity_id",
        "SELECT * FROM audit_events WHERE event_type = 'household_timezone_changed'",
    ]
    .map(|sql| all_rows(conn, sql))
}

/// The rebuilt vault keeps `before` as it was, holds `then` after it once each, and every memo
/// names the log row of its own command.
fn assert_rebuilt_keeps_history(
    founder: &Founder,
    inputs: &SwapInputs,
    before: &[Vec<Vec<Value>>; 3],
    then: &[Uuid],
) {
    let dir = tempfile::tempdir().unwrap();
    let rebuilt = founder
        .worker
        .scratch_from_image(
            &inputs.scratch_path,
            inputs.head_seq,
            &dir.path().join("inspect.db"),
        )
        .unwrap();
    let conn = rebuilt.worker().read_connection().unwrap();
    let after = history(&conn);
    assert!(before.iter().all(|rows| !rows.is_empty()));
    assert_eq!(after[0][..before[0].len()], before[0][..]);
    assert_eq!(after[1][..before[1].len()], before[1][..]);
    assert_eq!(after[2], before[2], "the audit row, once");

    let ids = logged(&conn);
    assert_eq!(ids[before[0].len()..], *then);

    let (memos, joined): (i64, i64) = conn
        .query_row(
            "SELECT count(*), count(l.op_seq)
               FROM command_idempotency_keys k
               LEFT JOIN operation_log l
                 ON l.op_seq = k.op_seq AND l.command_id = k.command_id
                AND l.idempotency_key = k.idempotency_key",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let commands = i64::try_from(ids.len()).unwrap();
    assert_eq!((memos, joined), (commands, commands));
    assert_eq!(
        db_worker::sync_genesis_gap::armed_position(&conn).unwrap(),
        Some((None, 2))
    );
}

#[test]
fn a_founder_that_never_pushed_takes_in_the_log_from_its_genesis_base() {
    let mut world = world_with_history();
    let pulled = second_pushes(&mut world);
    // The founder's log before its rebuild: nothing but history from before Sync.
    let before = history(&world.founder.worker.read_connection().unwrap());
    let scratch = world.dir.path().join("a.scratch");

    // The rebuild itself, not `step`, so that a refusal is shown by name.
    let prepared = prepare_follow(
        &world.founder.worker,
        &mut world.service,
        &world.a.device(),
        &scratch,
    )
    .unwrap()
    .expect("the log moved");

    assert_eq!(prepared.inputs.head_seq, 1);
    assert_rebuilt_keeps_history(&world.founder, &prepared.inputs, &before, &[pulled]);
}

#[test]
fn a_founders_first_push_that_is_stale_rebases_on_its_genesis_base() {
    let mut world = world_with_history();
    let pulled = second_pushes(&mut world);
    let before = history(&world.founder.worker.read_connection().unwrap());
    // B renamed the original account. Create a different one so A's write replays.
    let meta = meta();
    let unsent = meta.command_id;
    let outcome = world
        .founder
        .worker
        .dispatch(
            meta,
            WriteCommand::CreateAccount {
                account: Box::new(sample_account()),
                opening_balance: None,
            },
        )
        .unwrap();
    assert!(matches!(outcome, Outcome::Applied { .. }));
    let scratch = world.dir.path().join("a.scratch");

    let step = step(
        &world.founder.worker,
        &mut world.service,
        &world.a.device(),
        &world.founder.witness,
        &scratch,
        &|| true,
    );

    let Ok(Step::Swap(prepared)) = step else {
        panic!("no swap: {step:?}");
    };
    assert_eq!(prepared.inputs.head_seq, 1);
    assert_rebuilt_keeps_history(&world.founder, &prepared.inputs, &before, &[pulled, unsent]);
}

#[test]
fn nothing_unsent_and_a_moved_head_returns_a_swap() {
    let mut world = World::new();
    world.founder_pushes(&["A"]);
    let before = held(&world.worker);

    let Ok(Step::Swap(prepared)) = world.step() else {
        panic!("no swap");
    };

    assert_eq!(prepared.inputs.head_seq, 1);
    assert_eq!(world.service.calls, [Call::Pull(0)]);
    assert!(held(&world.worker) == before, "the live vault changed");
}

#[test]
fn permit_false_makes_no_service_call_and_keeps_recording() {
    let mut world = World::new();
    let first = world.rename("B");

    assert_eq!(world.step_with(&|| false).unwrap_err(), Stop::Off);
    let second = world.rename("C");
    assert_eq!(world.step_with(&|| false).unwrap_err(), Stop::Off);

    assert!(world.service.calls.is_empty());
    assert_eq!(
        states(&world.worker),
        [
            (first, "Pending".to_owned()),
            (second, "Pending".to_owned())
        ]
    );
}

/// The permit is asked at the start, then before each call.
#[test]
fn a_permit_withdrawn_during_a_step_stops_the_next_call() {
    for (allowed, calls, state) in [(1, vec![], "Approved"), (2, vec![Call::Push], "Bound")] {
        let mut world = World::new();
        let command_id = world.rename("B");
        let asked = Cell::new(0);

        let result = world.step_with(&|| {
            asked.set(asked.get() + 1);
            asked.get() <= allowed
        });

        assert_eq!(result.unwrap_err(), Stop::Off);
        assert_eq!(world.service.calls, calls);
        assert_eq!(states(&world.worker), [(command_id, state.to_owned())]);
        assert!(matches!(world.step(), Ok(Step::Confirmed(_))));
    }
}

#[test]
fn a_vault_never_set_up_makes_no_service_call() {
    let mut world = World::new();
    let (_dir, plain) = common::worker();
    let account = sample_account();
    let id = account.id();
    plain
        .dispatch(
            meta(),
            WriteCommand::CreateAccount {
                account: Box::new(account),
                opening_balance: None,
            },
        )
        .unwrap();
    world.worker = plain;

    assert_eq!(world.stop(), Stop::NotSetUp);
    rename(&world.worker, id, "A");
    assert_eq!(world.stop(), Stop::NotSetUp);
    assert!(world.service.calls.is_empty());
    assert!(outbox(&world.worker).is_empty());
}

fn service_stops() -> [(ServiceStop, Stop); 11] {
    [
        (
            ServiceStop::Waiting { retry_after: None },
            Stop::Waiting { retry_after: None },
        ),
        (
            ServiceStop::Waiting {
                retry_after: Some(30),
            },
            Stop::Waiting {
                retry_after: Some(30),
            },
        ),
        (ServiceStop::UpdateRequired, Stop::UpdateRequired),
        (ServiceStop::VoidInLog, Stop::VoidInLog),
        (ServiceStop::TooFarBehind, Stop::TooFarBehind),
        (ServiceStop::WritesSuspended, Stop::WritesSuspended),
        (ServiceStop::ChainBehind, Stop::ChainBehind),
        (
            ServiceStop::Denied("DeviceRevoked"),
            Stop::Denied("DeviceRevoked"),
        ),
        (
            ServiceStop::ProtocolFork,
            Stop::Halted(Evidence::ProtocolFork),
        ),
        (ServiceStop::BadAnswer, Stop::Halted(Evidence::BadAnswer)),
        (ServiceStop::NotSent, Stop::LocalFault),
    ]
}

#[test]
fn each_service_stop_from_a_pull_is_its_named_stop_and_changes_nothing() {
    let mut world = World::new();
    world.founder_pushes(&["A"]);
    let before = held(&world.worker);

    for (reason, expected) in service_stops() {
        world.service.faults.pull = Some(reason);
        world.service.calls.clear();
        assert_eq!(world.stop(), expected, "{reason:?}");
        assert_eq!(world.service.calls, [Call::Pull(0)], "{reason:?}");
        assert!(
            held(&world.worker) == before,
            "{reason:?} changed the vault"
        );
        assert!(!world.scratch().exists());
    }
}

/// The log is ahead here, so a refusal read as `HeadMismatch` would pull and prepare a rebase.
#[test]
fn a_refused_push_is_not_rebased_and_changes_nothing() {
    let mut world = World::new();
    world.rename("B");
    world.service.faults.push = Some(ServiceStop::Waiting { retry_after: None });
    assert_eq!(world.stop(), Stop::Waiting { retry_after: None });
    world.founder_pushes(&["A"]);
    let before = held(&world.worker);

    for (reason, expected) in service_stops() {
        world.service.faults.push = Some(reason);
        world.service.calls.clear();
        assert_eq!(world.stop(), expected, "{reason:?}");
        assert_eq!(world.service.calls, [Call::Push], "{reason:?}");
        assert!(
            held(&world.worker) == before,
            "{reason:?} changed the vault"
        );
        assert!(!world.scratch().exists());
    }
}

#[test]
fn a_log_that_disagrees_halts_with_what_it_showed() {
    // Nothing where the service said it accepted the command, then another envelope there.
    for lost in [true, false] {
        let mut world = World::new();
        let command_id = world.rename("B");
        if lost {
            world.service.faults.omit = Some(1);
        } else {
            world.service.faults.flip = Some(1);
        }
        let expected = if lost {
            Evidence::LostWrite { command_id, seq: 1 }
        } else {
            Evidence::Fork { command_id, seq: 1 }
        };
        assert_eq!(world.stop(), Stop::Halted(expected));
        assert_eq!(states(&world.worker), [(command_id, "Bound".to_owned())]);
    }

    // A pulled envelope that does not open.
    let mut world = World::new();
    world.founder_pushes(&["A"]);
    world.service.faults.flip = Some(1);
    let before = held(&world.worker);
    assert_eq!(
        world.stop(),
        Stop::Halted(Evidence::RefusedEnvelope { seq: 1 })
    );
    assert!(held(&world.worker) == before);

    // A stale push that the log does not bear out.
    let mut world = World::new();
    world.rename("B");
    world.service.faults.stale_at = Some(3);
    assert_eq!(
        world.stop(),
        Stop::Halted(Evidence::HeadWithoutEntries { head_seq: 3 })
    );
}

#[test]
fn an_unusable_ready_image_stops_before_push_or_idle() {
    for pending in [false, true] {
        for mismatched in [false, true] {
            let mut world = World::new();
            if pending {
                world.rename("B");
            }
            let base = base_image_path(world.worker.db_path());
            std::fs::rename(&base, world.dir.path().join("base.saved")).unwrap();
            if mismatched {
                std::fs::write(&base, b"not the recorded image").unwrap();
            }
            let before = held(&world.worker);
            assert_eq!(before.base.2, "Ready");
            assert_eq!(
                world.worker.base_image_status().unwrap(),
                db_worker::base_image::BaseImageStatus::NoBase
            );

            assert_eq!(world.stop(), Stop::TooFarBehind);
            assert!(world.service.calls.is_empty());
            assert!(held(&world.worker) == before);
            assert!(!world.scratch().exists());
        }
    }
}

#[test]
fn what_fails_on_this_device_is_named_and_calls_no_service() {
    // No usable base.
    let mut world = World::new();
    world.tamper("UPDATE sync_base SET state = 'NoBase', base_digest = NULL");
    assert_eq!(world.stop(), Stop::TooFarBehind);
    assert!(world.service.calls.is_empty());

    // A command another engine recorded.
    let mut world = World::new();
    world.rename("B");
    world.tamper(
        "DROP TRIGGER operation_log_no_update;
         UPDATE operation_log SET engine_version = 'dohflow-engine-0'",
    );
    assert_eq!(world.stop(), Stop::UpdateRequired);
    assert!(world.service.calls.is_empty());

    // A counter register behind its witness.
    let mut world = World::new();
    world.rename("B");
    world
        .witness
        .advance_counter(
            &CounterContext {
                vault_id: world.founder.vault_id(),
                key_epoch: 1,
                fingerprint: *world.b.keys.public().fingerprint.as_bytes(),
                object_type: OBJECT_ENVELOPE,
            },
            3,
        )
        .unwrap();
    assert_eq!(world.stop(), Stop::LocalFault);
    assert!(world.service.calls.is_empty());
}

/// The push is confirmed but the base cannot be advanced, so the next step meets the device's own
/// command in the log.
#[test]
fn a_base_not_advanced_is_a_local_fault_and_an_own_command_that_differs_halts() {
    let mut world = World::new();
    let command_id = world.rename("B");
    let blocker = base_image_temp_path(world.worker.db_path());
    std::fs::create_dir_all(&blocker).unwrap();
    assert_eq!(world.stop(), Stop::LocalFault);
    std::fs::remove_dir(&blocker).unwrap();
    assert!(outbox(&world.worker).is_empty());

    world.tamper(
        "DROP TRIGGER operation_log_no_update;
         UPDATE operation_log SET write_set_hash = zeroblob(32)",
    );
    assert_eq!(
        world.stop(),
        Stop::Halted(Evidence::OwnCommandDiffers { command_id, seq: 1 })
    );
}

#[test]
fn only_waiting_is_retryable() {
    for (_, stop) in service_stops() {
        assert_eq!(
            stop.is_retryable(),
            matches!(stop, Stop::Waiting { .. }),
            "{stop:?}"
        );
    }
    for stop in [Stop::Off, Stop::NotSetUp, Stop::CannotSendYet] {
        assert!(!stop.is_retryable(), "{stop:?}");
    }
}

#[test]
fn a_lost_answer_resends_the_same_bytes_on_the_next_step() {
    let mut world = World::new();
    let command_id = world.rename("B");
    world.service.faults.lose_answer = true;
    assert_eq!(world.stop(), Stop::Waiting { retry_after: None });
    assert_eq!(world.service.log.head_seq(), 1, "the log had accepted it");

    world.service.faults = Faults::default();
    let Ok(Step::Confirmed(confirmed)) = world.step() else {
        panic!("not confirmed");
    };

    assert_eq!(confirmed, [Confirmed { command_id, seq: 1 }]);
    let [first, second] = world.service.pushed.as_slice() else {
        panic!("two pushes, got {}", world.service.pushed.len());
    };
    assert!(first == second, "the retry sealed again");
    assert_eq!(world.service.log.head_seq(), 1);
}

#[test]
fn an_artifact_command_is_cannot_send_yet_and_later_commands_stay_recorded() {
    let mut world = World::new();
    world
        .worker
        .import_attachment(b"synthetic", Some("text/plain"), Some("note.txt"))
        .unwrap();
    world.rename("B");
    assert_eq!(world.stop(), Stop::CannotSendYet);
    world.rename("C");
    assert_eq!(world.stop(), Stop::CannotSendYet);

    assert!(world.service.calls.is_empty());
    let rows = states(&world.worker);
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|(_, state)| state == "Pending"), "{rows:?}");
}

// The void stop (rows VS0.1 to VS0.6). Conditional on owner Decision 56, which is pending: it is
// not selected behaviour. What a `voids` member on the wire means is the adapter's to decide;
// these state only what the step does once the service gives that reason.

#[test]
fn a_void_in_a_pull_page_is_the_named_stop() {
    let mut world = World::before_a_void();
    assert_eq!(world.stop(), Stop::VoidInLog);
    assert_eq!(world.service.calls, [Call::Pull(4)]);
    assert!(!world.scratch().exists());
}

/// Behind the head the answer is to a stale push; at the head it is a push result.
#[test]
fn a_void_in_a_mismatch_or_a_push_result_is_the_named_stop() {
    for behind in [true, false] {
        let mut world = if behind {
            World::before_a_void()
        } else {
            let mut world = World::new();
            world.service.faults.voids = Some(vec![7]);
            world
        };
        world.rename("B");
        assert_eq!(world.stop(), Stop::VoidInLog);
        assert_eq!(world.service.calls, [Call::Push]);
        assert!(!world.scratch().exists());
    }
}

#[test]
fn an_empty_voids_member_is_the_same_stop() {
    let mut world = World::before_a_void();
    world.service.faults.voids = Some(Vec::new());
    assert_eq!(world.stop(), Stop::VoidInLog);
}

#[test]
fn the_void_stop_changes_no_cursor_base_or_outbox_row() {
    let mut world = World::before_a_void();
    let before = held(&world.worker);
    assert_eq!(world.stop(), Stop::VoidInLog);
    assert!(held(&world.worker) == before);

    assert_eq!(next_to_apply(&world.worker), 5);
    assert_eq!(base_row(&world.worker).0, 4);
}

// #403 commits retry evidence before the service can return a stop. These first-attempt
// checks document the AP6/VS0.4 exception pending Hermes's ruling; the pull-only check above
// still demands byte equality from the first attempt.
#[test]
fn a_first_void_refusal_keeps_the_reserved_counter_and_approved_bytes() {
    let mut world = World::before_a_void();
    let command_id = world.rename("B");
    let before = held(&world.worker);
    let counter = next_envelope_counter(&world.worker);
    assert_eq!(
        before.outbox,
        [(command_id, "Pending".to_owned(), None, None)]
    );

    assert_eq!(world.stop(), Stop::VoidInLog);
    let sealed = held(&world.worker);
    let reserved = next_envelope_counter(&world.worker);
    assert_eq!(reserved, Some(counter.unwrap_or(0) + 1));
    assert_eq!(sealed.base, before.base);
    assert_eq!(sealed.files[2], before.files[2]);
    assert_eq!(sealed.next_to_apply, before.next_to_apply);
    let first = world.service.pushed[0][0].clone();
    assert_eq!(
        sealed.outbox,
        [(command_id, "Approved".to_owned(), Some(first), None)]
    );

    assert_eq!(world.stop(), Stop::VoidInLog);
    assert_eq!(world.service.calls, [Call::Push, Call::Push]);
    assert_eq!(world.service.pushed[0], world.service.pushed[1]);
    assert!(held(&world.worker) == sealed);
    assert_eq!(next_envelope_counter(&world.worker), reserved);
}

#[test]
fn a_void_during_confirmation_keeps_the_first_binding_and_its_bytes() {
    let mut world = World::new();
    let command_id = world.rename("B");
    let before = held(&world.worker);
    let counter = next_envelope_counter(&world.worker);
    assert_eq!(
        before.outbox,
        [(command_id, "Pending".to_owned(), None, None)]
    );
    world.service.faults.pull = Some(ServiceStop::VoidInLog);

    assert_eq!(world.stop(), Stop::VoidInLog);
    let bound = held(&world.worker);
    let reserved = next_envelope_counter(&world.worker);
    assert_eq!(reserved, Some(counter.unwrap_or(0) + 1));
    assert_eq!(bound.base, before.base);
    assert_eq!(bound.files[2], before.files[2]);
    assert_eq!(bound.next_to_apply, before.next_to_apply);
    let first = world.service.pushed[0][0].clone();
    assert_eq!(
        bound.outbox,
        [(command_id, "Bound".to_owned(), Some(first), Some(1))]
    );

    assert_eq!(world.stop(), Stop::VoidInLog);
    assert_eq!(
        world.service.calls,
        [Call::Push, Call::Pull(0), Call::Pull(0)]
    );
    assert_eq!(world.service.log.head_seq(), 1);
    assert!(held(&world.worker) == bound);
    assert_eq!(next_envelope_counter(&world.worker), reserved);
}

#[test]
fn the_void_stop_sends_no_ack_and_is_not_retryable() {
    let mut world = World::before_a_void();
    let stop = world.stop();
    assert_eq!(stop, Stop::VoidInLog);
    assert!(!stop.is_retryable());
    assert!(!world
        .service
        .calls
        .iter()
        .any(|call| matches!(call, Call::Ack(_))));
}

#[test]
fn the_void_stop_is_rederived_after_a_reopen_and_local_writes_continue() {
    let mut world = World::before_a_void();
    assert_eq!(world.stop(), Stop::VoidInLog);

    let mut world = world.reopen();
    assert_eq!(world.stop(), Stop::VoidInLog);
    let command_id = world.rename("B");
    assert_eq!(world.stop(), Stop::VoidInLog);

    assert_eq!(account_name(&world.worker, world.founder.account), "B");
    assert_eq!(states(&world.worker), [(command_id, "Approved".to_owned())]);
    assert_eq!(world.service.log.head_seq(), 6);
}
