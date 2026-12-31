//! The reversible Sync switch on this device (personal-cfo-915.28), on a founding vault and on a
//! joined one. Every input is fictional; the stores, the witness and the service are test doubles.

#![allow(dead_code)] // Shared fixtures expose helpers this suite does not need.

#[path = "support/artifacts.rs"]
mod artifacts;
mod common;
#[path = "../../vault-crypto/tests/common/snapshot_service.rs"]
mod snapshot_service;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use common::{create_account_cmd, meta, worker};
use db_worker::base_image::base_image_path;
use db_worker::sync_enable::{enable_sync, EnableOutcome, EnablingDevice};
use db_worker::sync_genesis;
use db_worker::sync_genesis_gap::{reconcile_genesis_gap_with, GenesisProof};
use db_worker::sync_join::{fetch_root, join_replica};
use db_worker::sync_switch::{Switch, SwitchError, UnsentWork};
use db_worker::{DbError, DbWorker, ENGINE_VERSION};
use platform_mock::{MockSecretStore, MockWitness};
use rusqlite::types::Value;
use snapshot_service::{Credential, FakeSnapshotService};
use sync_core::membership::verify_chain;
use sync_core::status::{EngineVersion, SyncStatus};
use uuid::Uuid;
use vault_crypto::sync_custody::SyncKeyCustody;
use vault_crypto::{derive_kek, generate_salt, unwrap_dek, wrap_dek, Dek, Profile};

const DEVICE: EnablingDevice = EnablingDevice {
    device_id: [0xa1; 16],
    issued_at: 1_700_000_000,
};
const KEY: &str = "device.sync_off";

fn copy_dek(dek: &Dek) -> Dek {
    let kek = derive_kek(
        b"synthetic",
        &generate_salt().unwrap(),
        &Profile::LegacyCompatibility.params(),
    )
    .unwrap();
    unwrap_dek(&kek, &wrap_dek(&kek, dek).unwrap()).unwrap()
}

/// A vault with a base row: a founding device, or a replica joined from its genesis.
struct Armed {
    worker: DbWorker,
    dek: Dek,
    _dirs: Vec<tempfile::TempDir>,
}

impl Armed {
    fn founder() -> Self {
        Self::build(false)
    }

    fn joined() -> Self {
        Self::build(true)
    }

    fn build(join: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let dek = vault_crypto::generate_dek().unwrap();
        let origin =
            DbWorker::open_with_raw_key(dir.path().join("a.vault"), copy_dek(&dek)).unwrap();
        origin.dispatch(meta(), create_account_cmd()).unwrap();
        let secrets = MockSecretStore::new();
        let witness = MockWitness::new();
        let service = FakeSnapshotService::new(Credential::Account);
        let artifacts = artifacts::FakeService::default();
        let enabled = enable_sync(
            &origin,
            &secrets,
            &witness,
            &service,
            &artifacts,
            &SyncStatus::Healthy,
            &DEVICE,
        )
        .unwrap();
        assert_eq!(enabled, EnableOutcome::Enabled);
        service.set_credential(Credential::Device);
        let genesis = origin
            .write_sync_state(|tx| sync_genesis::load(tx))
            .unwrap()
            .unwrap();
        let vault_id = *origin.vault_id().unwrap().as_bytes();
        let chain = verify_chain(
            &vault_id,
            &[&genesis.membership_record],
            &[&genesis.epoch_record],
        )
        .unwrap();
        let key = SyncKeyCustody::new(&secrets, vault_id)
            .load_epoch_key(&chain, 1)
            .unwrap();
        let engine = EngineVersion::new(ENGINE_VERSION).unwrap();

        if !join {
            reconcile_genesis_gap_with(
                &origin,
                &service,
                &GenesisProof {
                    epoch_key: &key,
                    chain: &chain,
                    own_engine_version: &engine,
                    artifacts: &artifacts,
                },
                &mut || {},
            )
            .unwrap();
            return Self {
                worker: origin,
                dek,
                _dirs: vec![dir],
            };
        }

        let fetched = fetch_root(
            &service,
            &vault_id,
            &key,
            &chain,
            &engine,
            &dir.path().join("join.container"),
            8 * 1024 * 1024,
        )
        .unwrap();
        let joined = tempfile::tempdir().unwrap();
        let join_dek = Arc::new(vault_crypto::generate_dek().unwrap());
        let replica =
            join_replica(&joined.path().join("b.vault"), &join_dek, &fetched, None).unwrap();
        Self {
            worker: replica.worker,
            dek: copy_dek(&join_dek),
            _dirs: vec![dir, joined],
        }
    }

    /// Close the vault and open it again.
    fn reopen(self) -> Self {
        let Self { worker, dek, _dirs } = self;
        let path = worker.db_path().to_path_buf();
        drop(worker);
        let worker = DbWorker::open_existing_with_raw_key(&path, copy_dek(&dek)).unwrap();
        Self { worker, dek, _dirs }
    }
}

type Tables = BTreeMap<String, Vec<Vec<Value>>>;

/// Every row of every table.
fn tables(worker: &DbWorker) -> Tables {
    let conn = worker.read_connection().unwrap();
    let names: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    names
        .into_iter()
        .map(|name| {
            let mut stmt = conn.prepare(&format!("SELECT * FROM \"{name}\"")).unwrap();
            let width = stmt.column_count();
            let rows: Vec<Vec<Value>> = stmt
                .query_map([], |r| {
                    (0..width)
                        .map(|i| r.get(i))
                        .collect::<rusqlite::Result<Vec<Value>>>()
                })
                .unwrap()
                .map(Result::unwrap)
                .collect();
            (name, rows)
        })
        .collect()
}

/// `tables` without the switch's row, and the value that row holds.
fn without_switch(mut tables: Tables) -> (Tables, Option<Value>) {
    let settings = tables.get_mut("settings").unwrap();
    let key = Value::Text(KEY.to_owned());
    let value = settings
        .iter()
        .find(|row| row[0] == key)
        .map(|row| row[1].clone());
    settings.retain(|row| row[0] != key);
    (tables, value)
}

/// Every file under `sync/`, with its bytes.
fn sync_files(worker: &DbWorker) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                let bytes = std::fs::read(&path).unwrap();
                out.insert(path, bytes);
            }
        }
    }
    let mut files = BTreeMap::new();
    walk(
        base_image_path(worker.db_path()).parent().unwrap(),
        &mut files,
    );
    files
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

fn edit(worker: &DbWorker) -> Uuid {
    let meta = meta();
    let command_id = meta.command_id;
    worker.dispatch(meta, create_account_cmd()).unwrap();
    command_id
}

fn pending(pending: u64) -> UnsentWork {
    UnsentWork {
        pending,
        ..UnsentWork::default()
    }
}

/// Store `value` as the switch's row, which no production call does.
fn plant(worker: &DbWorker, value: &str) {
    worker
        .write_sync_state(|tx| -> Result<(), DbError> {
            tx.execute(
                "INSERT OR REPLACE INTO settings (key, value, value_schema_version, updated_at)
                 VALUES (?1, ?2, 1, 'planted')",
                [KEY, value],
            )?;
            Ok(())
        })
        .unwrap();
}

// ---- S01: off and on again ---------------------------------------------------------------------

fn off_and_on_again(armed: Armed) {
    let worker = &armed.worker;
    let first = edit(worker);
    assert_eq!(worker.sync_switch().unwrap(), Switch::On);
    assert!(worker.sync_permit());

    // On with no row is already on: nothing is written.
    let before = tables(worker);
    let files = sync_files(worker);
    assert!(!files.is_empty(), "control: a base image is on disk");
    let change = worker.turn_sync_on().unwrap();
    assert_eq!((change.switch, change.changed), (Switch::On, false));
    assert_eq!(tables(worker), before);

    // Off writes exactly one row and touches no file.
    let change = worker.turn_sync_off().unwrap();
    assert_eq!(
        (change.switch, change.changed, change.unsent),
        (Switch::Off, true, pending(1))
    );
    let (others, stored) = without_switch(tables(worker));
    assert_eq!(others, before);
    assert_eq!(stored, Some(Value::Text("1".to_owned())));
    assert_eq!(sync_files(worker), files);
    assert_eq!(worker.sync_switch().unwrap(), Switch::Off);
    assert!(!worker.sync_permit());

    // A repeated Off writes nothing.
    let off = tables(worker);
    let change = worker.turn_sync_off().unwrap();
    assert_eq!((change.switch, change.changed), (Switch::Off, false));
    assert_eq!(tables(worker), off);

    // An edit while Off is still recorded for the other devices.
    let second = edit(worker);
    let recorded = [
        (first, "Pending".to_owned()),
        (second, "Pending".to_owned()),
    ];
    assert_eq!(outbox(worker), recorded);

    let armed = armed.reopen();
    let worker = &armed.worker;
    assert_eq!(worker.sync_switch().unwrap(), Switch::Off);
    assert!(!worker.sync_permit());

    let (before, _) = without_switch(tables(worker));
    let files = sync_files(worker);
    let change = worker.turn_sync_on().unwrap();
    assert_eq!(
        (change.switch, change.changed, change.unsent),
        (Switch::On, true, pending(2))
    );
    let (others, stored) = without_switch(tables(worker));
    assert_eq!(others, before);
    assert_eq!(stored, Some(Value::Text("0".to_owned())));
    assert_eq!(sync_files(worker), files);
    assert_eq!(outbox(worker), recorded);
    assert!(worker.sync_permit());

    let on = tables(worker);
    let change = worker.turn_sync_on().unwrap();
    assert_eq!((change.switch, change.changed), (Switch::On, false));
    assert_eq!(tables(worker), on);
}

#[test]
fn s01_a_founder_turns_sync_off_and_on_again_and_keeps_everything() {
    off_and_on_again(Armed::founder());
}

#[test]
fn s01_a_joined_vault_turns_sync_off_and_on_again_and_keeps_everything() {
    off_and_on_again(Armed::joined());
}

// ---- S02: never set up, reserved keys, an unreadable value -------------------------------------

#[test]
fn s02_a_vault_never_set_up_is_not_set_up_whatever_the_setting_says() {
    let (_dir, worker) = worker();
    let before = tables(&worker);
    assert!(matches!(worker.sync_switch(), Err(SwitchError::NotSetUp)));
    assert!(matches!(worker.turn_sync_off(), Err(SwitchError::NotSetUp)));
    assert!(matches!(worker.turn_sync_on(), Err(SwitchError::NotSetUp)));
    assert!(!worker.sync_permit());
    assert_eq!(tables(&worker), before);

    plant(&worker, "1");
    assert!(matches!(worker.sync_switch(), Err(SwitchError::NotSetUp)));
}

#[test]
fn s02_the_device_setter_refuses_the_reserved_keys() {
    let (_dir, worker) = worker();
    let before = tables(&worker);
    for key in [KEY, "device.sync_other"] {
        assert!(
            matches!(
                worker.set_device_setting(key, "1"),
                Err(DbError::SettingScope)
            ),
            "{key}"
        );
    }
    assert_eq!(tables(&worker), before);

    // Control: another device key is still taken.
    worker.set_device_setting("device.theme", "dark").unwrap();
    assert_eq!(
        worker.get_setting("device.theme").unwrap().as_deref(),
        Some("dark")
    );
}

#[test]
fn s02_an_unknown_stored_value_is_unavailable_and_is_not_repaired() {
    let armed = Armed::founder();
    let worker = &armed.worker;
    for value in ["2", ""] {
        plant(worker, value);
        let before = tables(worker);
        assert!(
            matches!(worker.sync_switch(), Err(SwitchError::Unavailable)),
            "{value:?}"
        );
        assert!(
            matches!(worker.turn_sync_off(), Err(SwitchError::Unavailable)),
            "{value:?}"
        );
        assert!(
            matches!(worker.turn_sync_on(), Err(SwitchError::Unavailable)),
            "{value:?}"
        );
        assert!(!worker.sync_permit(), "{value:?}");
        assert_eq!(tables(worker), before, "{value:?}");
    }
}
