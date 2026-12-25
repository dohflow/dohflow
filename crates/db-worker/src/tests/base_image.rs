//! The base image store (personal-cfo-bxsbz.3): capture and advance under the writer lock, the
//! secret strip, the restore rule and the pre-rebase scrub. Fake data only.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use super::*;
use crate::base_image::{
    base_image_path, base_image_temp_path, observe, pre_rebase_path, sha256_file, BaseImageError,
    BaseImageStatus, RekeyedImage, SyncBaseState, SECRET_BEARING_TABLES,
};
use crate::logical_export::ExportInput;
use crate::sync_cutover_source::cutover_scratch_path;

fn base_row(worker: &DbWorker) -> (i64, Option<Vec<u8>>, String) {
    worker
        .lock()
        .conn
        .query_row(
            "SELECT base_seq, base_digest, state FROM sync_base WHERE singleton = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
}

fn count_in(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

fn open_image(worker: &DbWorker, path: &std::path::Path) -> Connection {
    worker
        .key
        .open_image(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap()
}

fn live_count(worker: &DbWorker, table: &str) -> i64 {
    count_in(&worker.lock().conn, table)
}

/// Pretend every outbox command was pushed and accepted: the rows leave the outbox.
fn clear_outbox(worker: &DbWorker) {
    worker
        .lock()
        .conn
        .execute("DELETE FROM sync_outbox", [])
        .unwrap();
}

fn files_in_sync_dir(worker: &DbWorker) -> Vec<String> {
    let dir = crate::base_image::sync_dir(&worker.path);
    let mut names: Vec<String> = match std::fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    names
}

fn seed(worker: &DbWorker) {
    worker.dispatch(meta(), create_account_cmd()).unwrap();
}

fn connection(worker: &DbWorker, credential: &str) -> Uuid {
    let id = Uuid::now_v7();
    worker
        .create_connector_connection(id, "lunchflow", credential, Some("Checking"))
        .unwrap();
    id
}

#[test]
fn initializing_makes_the_base_from_the_vault_at_the_given_seq() {
    let (_dir, worker) = worker();
    seed(&worker);
    assert_eq!(
        worker.base_image_status().unwrap(),
        BaseImageStatus::SyncOff
    );

    let capture = worker.initialize_base_image(42).unwrap();

    let path = base_image_path(&worker.path);
    assert_eq!(capture.base_seq, 42);
    assert_eq!(capture.digest, sha256_file(&path).unwrap());
    assert_eq!(capture.image_bytes, std::fs::metadata(&path).unwrap().len());
    let (seq, digest, state) = base_row(&worker);
    assert_eq!((seq, state.as_str()), (42, "Ready"));
    assert_eq!(digest.as_deref(), Some(capture.digest.as_slice()));
    assert_eq!(
        worker.base_image_status().unwrap(),
        BaseImageStatus::Ready { base_seq: 42 }
    );
    // base.db IS the vault at that point: it opens under the vault's key and holds the same rows.
    let image = open_image(&worker, &path);
    assert_eq!(
        count_in(&image, "accounts"),
        live_count(&worker, "accounts")
    );
    assert!(live_count(&worker, "accounts") >= 1);
    assert_eq!(
        count_in(&image, "operation_log"),
        live_count(&worker, "operation_log")
    );
    drop(image);
    // One closed file: no temp file and no SQLite side files are left behind.
    assert_eq!(files_in_sync_dir(&worker), vec!["base.db".to_owned()]);
}

#[test]
fn initializing_turns_outbox_recording_on() {
    let (_dir, worker) = worker();
    worker.initialize_base_image(0).unwrap();
    worker.dispatch(meta(), create_account_cmd()).unwrap();
    assert_eq!(live_count(&worker, "sync_outbox"), 1);
}

#[test]
fn initializing_refuses_while_the_outbox_is_not_empty_and_writes_nothing() {
    let (_dir, worker) = worker();
    // A restored vault: Sync was on, the base is gone, and unpushed work remains.
    worker
        .lock()
        .conn
        .execute(
            "INSERT INTO sync_base (singleton, base_seq, base_digest, state, updated_at)
             VALUES (1, 3, NULL, 'NoBase', '2026-11-05T00:00:00Z')",
            [],
        )
        .unwrap();
    seed(&worker);
    assert_eq!(live_count(&worker, "sync_outbox"), 1);
    let before = base_row(&worker);

    let error = worker.initialize_base_image(9).unwrap_err();

    assert!(
        matches!(error, BaseImageError::OutboxNotEmpty { pending: 1 }),
        "{error:?}"
    );
    assert_eq!(base_row(&worker), before, "the record is unchanged");
    assert!(files_in_sync_dir(&worker).is_empty(), "no file is written");
}

#[test]
fn initializing_refuses_when_a_base_already_exists() {
    let (_dir, worker) = worker();
    worker.initialize_base_image(5).unwrap();
    let path = base_image_path(&worker.path);
    let before = std::fs::read(&path).unwrap();

    let error = worker.initialize_base_image(6).unwrap_err();

    assert!(
        matches!(error, BaseImageError::BaseAlreadyExists),
        "{error:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(base_row(&worker).0, 5);
}

#[test]
fn a_negative_seq_is_refused() {
    let (_dir, worker) = worker();
    assert!(matches!(
        worker.initialize_base_image(-1),
        Err(BaseImageError::NegativeSeq)
    ));
    worker.initialize_base_image(0).unwrap();
    assert!(matches!(
        worker.advance_base_image(-1),
        Err(BaseImageError::NegativeSeq)
    ));
}

#[test]
fn advancing_needs_an_empty_outbox_and_moves_the_base_forward() {
    let (_dir, worker) = worker();
    worker.initialize_base_image(5).unwrap();
    let path = base_image_path(&worker.path);
    let before = std::fs::read(&path).unwrap();

    // An unpushed command blocks the advance: the file and the record stay as they were.
    seed(&worker);
    let error = worker.advance_base_image(6).unwrap_err();
    assert!(
        matches!(error, BaseImageError::OutboxNotEmpty { pending: 1 }),
        "{error:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(base_row(&worker).0, 5);

    // Once the command is pushed and accepted (the row leaves the outbox), the base advances and
    // now holds that command's effects.
    clear_outbox(&worker);
    let capture = worker.advance_base_image(9).unwrap();
    assert_eq!(capture.base_seq, 9);
    assert_ne!(std::fs::read(&path).unwrap(), before);
    let (seq, digest, state) = base_row(&worker);
    assert_eq!((seq, state.as_str()), (9, "Ready"));
    assert_eq!(
        digest.as_deref(),
        Some(sha256_file(&path).unwrap().as_slice())
    );
    let image = open_image(&worker, &path);
    assert_eq!(
        count_in(&image, "accounts"),
        live_count(&worker, "accounts")
    );
    drop(image);
    assert_eq!(files_in_sync_dir(&worker), vec!["base.db".to_owned()]);
}

#[test]
fn advancing_needs_sync_on_a_usable_base_and_a_head_that_does_not_go_back() {
    let (_dir, worker) = worker();
    assert!(matches!(
        worker.advance_base_image(1),
        Err(BaseImageError::SyncNotEnabled)
    ));
    worker.initialize_base_image(10).unwrap();
    let error = worker.advance_base_image(9).unwrap_err();
    assert!(
        matches!(
            error,
            BaseImageError::SeqWentBack {
                current: 10,
                requested: 9
            }
        ),
        "{error:?}"
    );
    // The same head is fine: nothing new was pulled, the local state may have moved.
    worker.advance_base_image(10).unwrap();

    // A swap in flight, or a base that was lost, is not advanced.
    worker
        .lock()
        .conn
        .execute("UPDATE sync_base SET state = 'Rebasing'", [])
        .unwrap();
    assert!(matches!(
        worker.advance_base_image(11),
        Err(BaseImageError::NoUsableBase(SyncBaseState::Rebasing))
    ));
}

#[test]
fn the_outbox_check_and_the_copy_are_one_critical_section_and_the_strip_is_not() {
    let (_dir, worker) = worker();
    let worker = Arc::new(worker);
    worker.initialize_base_image(1).unwrap();
    let accounts_before = live_count(&worker, "accounts");

    // A writer on another thread is blocked at the check and at the end of the copy (both under
    // one hold of the writer lock), and has been let through by the time the strip starts: the
    // credentials are stripped and the file hashed with the writer free.
    let finished = Arc::new(AtomicBool::new(false));
    let writer: Arc<Mutex<Option<std::thread::JoinHandle<()>>>> = Arc::new(Mutex::new(None));
    let blocked_at: Arc<Mutex<Vec<(String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let (worker, finished, writer, blocked_at) = (
            Arc::clone(&worker),
            Arc::clone(&finished),
            Arc::clone(&writer),
            Arc::clone(&blocked_at),
        );
        observe::install(move |label| {
            if label == "verifying" {
                return;
            }
            let mut slot = writer.lock().unwrap();
            if slot.is_none() {
                let (worker, finished) = (Arc::clone(&worker), Arc::clone(&finished));
                *slot = Some(std::thread::spawn(move || {
                    worker.dispatch(meta(), create_account_cmd()).unwrap();
                    finished.store(true, Ordering::SeqCst);
                }));
            }
            if label == "stripping" {
                // The writer was let through before the strip starts, so wait for it to finish
                // rather than guess how long its dispatch takes: a fixed pause failed on a loaded
                // CI runner. The generous bound only matters when the writer is stuck, which the
                // assertion below reports.
                let deadline = std::time::Instant::now() + Duration::from_secs(60);
                while !finished.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
            } else {
                // The writer must still be blocked here. A pause is the right tool for that
                // direction: a writer that is wrongly let through finishes well inside it and the
                // test fails, and a slow machine can only make the pause too short to notice.
                std::thread::sleep(Duration::from_millis(150));
            }
            blocked_at
                .lock()
                .unwrap()
                .push((label.to_owned(), !finished.load(Ordering::SeqCst)));
        });
    }
    worker.advance_base_image(2).unwrap();
    observe::clear();

    let seen = blocked_at.lock().unwrap().clone();
    assert_eq!(
        seen,
        vec![
            ("checked".to_owned(), true),
            ("copied".to_owned(), true),
            ("stripping".to_owned(), false),
        ]
    );
    writer.lock().unwrap().take().unwrap().join().unwrap();
    assert!(finished.load(Ordering::SeqCst), "the writer finished");
    // The write landed after the copy, so the base does not contain it and the outbox holds it.
    let image = open_image(&worker, &base_image_path(&worker.path));
    assert_eq!(count_in(&image, "accounts"), accounts_before);
    drop(image);
    assert_eq!(live_count(&worker, "accounts"), accounts_before + 1);
    assert_eq!(live_count(&worker, "sync_outbox"), 1);
}

#[test]
fn a_base_never_holds_a_credential_and_the_copy_has_no_free_pages() {
    let (_dir, worker) = worker();
    let id = connection(&worker, "tok-live-secret");
    assert_eq!(live_count(&worker, "connector_connection_secrets"), 1);
    // A credential replaced in the live vault leaves the old value in the live file's free space.
    worker
        .set_connector_credential(id, "tok-rotated-secret")
        .unwrap();

    worker.initialize_base_image(1).unwrap();

    let image = open_image(&worker, &base_image_path(&worker.path));
    for table in SECRET_BEARING_TABLES {
        assert_eq!(count_in(&image, table), 0, "{table} is emptied");
    }
    let free: i64 = image
        .query_row("PRAGMA freelist_count", [], |r| r.get(0))
        .unwrap();
    assert_eq!(free, 0, "the copy is vacuumed");
    // The connection's identity (class 1) is carried; only the device-local secret is not.
    assert_eq!(count_in(&image, "connector_connections"), 1);
    drop(image);
    // The live vault keeps its credential.
    assert_eq!(live_count(&worker, "connector_connection_secrets"), 1);
}

#[test]
fn a_credential_the_live_vault_once_held_is_not_left_in_a_free_page_of_the_base() {
    let (_dir, worker) = worker();
    // Large credentials overflow into their own pages; forgetting the connections frees those
    // pages in the live file, where the old values stay readable under the key.
    let ids: Vec<Uuid> = (0..12)
        .map(|n| connection(&worker, &format!("tok-{n}-{}", "x".repeat(20_000))))
        .collect();
    for id in &ids {
        worker.delete_connector_connection(*id).unwrap();
    }
    let live_free: i64 = worker
        .lock()
        .conn
        .query_row("PRAGMA freelist_count", [], |r| r.get(0))
        .unwrap();
    assert!(live_free > 0, "the live file holds freed pages");
    worker.checkpoint_truncate().unwrap();
    let live_len = std::fs::metadata(&worker.path).unwrap().len();

    worker.initialize_base_image(1).unwrap();

    let path = base_image_path(&worker.path);
    let image = open_image(&worker, &path);
    let free: i64 = image
        .query_row("PRAGMA freelist_count", [], |r| r.get(0))
        .unwrap();
    assert_eq!(free, 0, "no freed page survives in the base");
    assert!(
        std::fs::metadata(&path).unwrap().len() < live_len,
        "the base is compacted"
    );
}

#[test]
fn a_restored_backup_has_no_base_and_never_rebases_on_a_stale_one() {
    let (dir, worker) = worker();
    seed(&worker);
    worker.initialize_base_image(7).unwrap();
    // A backup is vault.db: it carries the sync_base row and not the sync/ directory.
    let bytes = worker.snapshot_bytes().unwrap();

    let restored_path: PathBuf = dir.path().join("restored").join("test.vault");
    std::fs::create_dir_all(restored_path.parent().unwrap()).unwrap();
    std::fs::write(&restored_path, &bytes).unwrap();
    let restored = DbWorker::open(&restored_path, KEY).unwrap();

    assert_eq!(
        restored.base_image_status().unwrap(),
        BaseImageStatus::NoBase
    );
    // The open recorded it: no digest, and the state says there is no base.
    let (_, digest, state) = base_row(&restored);
    assert_eq!((digest, state.as_str()), (None, "NoBase"));
    assert!(matches!(
        restored.advance_base_image(8),
        Err(BaseImageError::NoUsableBase(SyncBaseState::NoBase))
    ));
    // It can be rebuilt (the pull-first rebootstrap's last step) once nothing is unpushed.
    restored.initialize_base_image(8).unwrap();
    assert_eq!(
        restored.base_image_status().unwrap(),
        BaseImageStatus::Ready { base_seq: 8 }
    );
}

#[test]
fn a_base_that_does_not_match_its_digest_is_no_base_on_open() {
    let (dir, worker) = worker();
    worker.initialize_base_image(7).unwrap();
    let path = worker.path.clone();
    drop(worker);

    // Another vault's base image copied over this one: same place, wrong bytes.
    let other = dir.path().join("other.vault");
    let other_worker = DbWorker::open(&other, KEY).unwrap();
    other_worker.initialize_base_image(1).unwrap();
    std::fs::copy(base_image_path(&other_worker.path), base_image_path(&path)).unwrap();
    drop(other_worker);

    let reopened = DbWorker::open(&path, KEY).unwrap();
    assert_eq!(
        reopened.base_image_status().unwrap(),
        BaseImageStatus::NoBase
    );
    assert_eq!(base_row(&reopened).2, "NoBase");
}

#[test]
fn an_image_left_beside_a_vault_with_sync_off_is_removed_on_open() {
    let (_dir, worker) = worker();
    let path = worker.path.clone();
    std::fs::create_dir_all(crate::base_image::sync_dir(&path)).unwrap();
    std::fs::write(base_image_path(&path), b"an abandoned capture").unwrap();
    drop(worker);

    let reopened = DbWorker::open(&path, KEY).unwrap();
    assert_eq!(
        reopened.base_image_status().unwrap(),
        BaseImageStatus::SyncOff
    );
    assert!(!base_image_path(&path).exists());
}

#[test]
fn the_pre_rebase_scrub_removes_only_the_deleted_connections_credential() {
    let (_dir, worker) = worker();
    // Large values overflow into pages of their own, so a scrub that only deleted the row would
    // leave the removed token in a free page.
    let gone = connection(&worker, &format!("tok-removed-{}", "x".repeat(20_000)));
    let kept = connection(&worker, "tok-kept-connection");
    // A rebase swap (bxsbz.7) keeps the previous live vault as pre-rebase.db.
    std::fs::create_dir_all(crate::base_image::sync_dir(&worker.path)).unwrap();
    std::fs::write(
        pre_rebase_path(&worker.path),
        worker.snapshot_bytes().unwrap(),
    )
    .unwrap();

    worker.delete_connector_connection(gone).unwrap();

    let image = open_image(&worker, &pre_rebase_path(&worker.path));
    let ids: Vec<Uuid> = image
        .prepare("SELECT connection_id FROM connector_connection_secrets")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(ids, vec![kept]);
    let free: i64 = image
        .query_row("PRAGMA freelist_count", [], |r| r.get(0))
        .unwrap();
    assert_eq!(free, 0, "the removed value is not left in a free page");
}

#[test]
fn the_tombstone_sweep_repeats_a_pre_rebase_scrub_that_did_not_happen() {
    let (_dir, worker) = worker();
    let gone = connection(&worker, "tok-removed-connection");
    worker.delete_connector_connection(gone).unwrap();
    // The image appears after the delete (a swap that completed later), still holding a token.
    let conn = worker.lock();
    conn.conn
        .execute(
            "INSERT INTO connector_connection_secrets (connection_id, credential, updated_at)
             VALUES (?1, 'tok-old', 't')",
            [gone],
        )
        .unwrap();
    drop(conn);
    std::fs::create_dir_all(crate::base_image::sync_dir(&worker.path)).unwrap();
    std::fs::write(
        pre_rebase_path(&worker.path),
        worker.snapshot_bytes().unwrap(),
    )
    .unwrap();
    worker.scrub_tombstoned_connector_secrets().unwrap();

    let image = open_image(&worker, &pre_rebase_path(&worker.path));
    assert_eq!(count_in(&image, "connector_connection_secrets"), 0);
}

/// A raw-key worker (the production keying) and the DEK a rotation would move it to.
fn raw_worker() -> (TempDir, DbWorker, Dek) {
    let dir = TempDir::new().unwrap();
    let worker = DbWorker::open_with_raw_key(
        dir.path().join("vault.db"),
        vault_crypto::generate_dek().unwrap(),
    )
    .unwrap();
    (dir, worker, vault_crypto::generate_dek().unwrap())
}

/// The rekeyed copy of the vault, as a rotation's prepare builds it, and its `sync_base` row.
fn rekeyed_vault(worker: &DbWorker, new_dek: &Dek, dir: &TempDir) -> PathBuf {
    let new_db = dir.path().join("vault.db.rekey-new");
    worker.prepare_rekeyed_copy(new_dek, &new_db).unwrap();
    new_db
}

fn recorded_in(new_db: &std::path::Path, new_dek: &Dek) -> (Option<Vec<u8>>, String) {
    let conn = crate::open_vault_connection(new_db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    crate::key_raw(&conn, new_dek).unwrap();
    conn.query_row(
        "SELECT base_digest, state FROM sync_base WHERE singleton = 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

#[test]
fn a_rekeyed_base_records_its_new_digest_in_the_rekeyed_vault() {
    let (dir, worker, new_dek) = raw_worker();
    let capture = worker.initialize_base_image(4).unwrap();
    let new_db = rekeyed_vault(&worker, &new_dek, &dir);

    let images = worker.prepare_rekeyed_images(&new_dek, &new_db).unwrap();

    let copy = crate::base_image::base_image_path(&worker.path).with_extension("db.rekey-new");
    let digest = sha256_file(&copy).unwrap();
    assert_eq!(
        images,
        vec![RekeyedImage {
            file: "base.db",
            new_sha256: Some(digest),
            renames: Vec::new(),
        }]
    );
    assert_ne!(digest, capture.digest, "re-encrypted bytes");
    assert_eq!(
        recorded_in(&new_db, &new_dek),
        (Some(digest.to_vec()), "Ready".to_owned())
    );
    // The live vault and its image are untouched until the swap.
    assert_eq!(
        base_row(&worker).1.as_deref(),
        Some(capture.digest.as_slice())
    );
    assert_eq!(
        sha256_file(&base_image_path(&worker.path)).unwrap(),
        capture.digest
    );
    // The copy is a vault under the NEW key only.
    let probe = |dek: &Dek| DbWorker::probe_raw_key(&copy, dek).unwrap().is_some();
    assert!(probe(&new_dek));
    assert!(!probe(worker.dek().unwrap()));
}

#[test]
fn a_base_the_vault_could_not_vouch_for_is_carried_over_but_stays_unvouched() {
    let (dir, worker, new_dek) = raw_worker();
    worker.initialize_base_image(4).unwrap();
    // The recorded digest does not match the file (a restore, or a half-finished swap).
    worker
        .lock()
        .conn
        .execute("UPDATE sync_base SET base_digest = zeroblob(32)", [])
        .unwrap();
    let new_db = rekeyed_vault(&worker, &new_dek, &dir);

    let images = worker.prepare_rekeyed_images(&new_dek, &new_db).unwrap();

    assert!(
        images[0].new_sha256.is_some(),
        "still re-encrypted: no old-key copy survives"
    );
    assert_eq!(
        recorded_in(&new_db, &new_dek),
        (Some(vec![0u8; 32]), "Ready".to_owned()),
        "a lost base is not made good by a rotation"
    );
}

#[test]
fn an_unreadable_base_is_dropped_and_the_rekeyed_vault_says_no_base() {
    let (dir, worker, new_dek) = raw_worker();
    worker.initialize_base_image(4).unwrap();
    let path = base_image_path(&worker.path);
    std::fs::write(&path, b"not a database").unwrap();
    worker
        .lock()
        .conn
        .execute(
            "UPDATE sync_base SET base_digest = ?1",
            [sha256_file(&path).unwrap().as_slice()],
        )
        .unwrap();
    let new_db = rekeyed_vault(&worker, &new_dek, &dir);

    let images = worker.prepare_rekeyed_images(&new_dek, &new_db).unwrap();

    assert_eq!(
        images,
        vec![RekeyedImage {
            file: "base.db",
            new_sha256: None,
            renames: Vec::new(),
        }]
    );
    assert_eq!(recorded_in(&new_db, &new_dek), (None, "NoBase".to_owned()));
    assert!(!path.with_extension("db.rekey-new").exists());
}

// ---- attachment rows inside the images (personal-cfo-bxsbz.7) -----------------------------------

/// A transaction with a document of `bytes` attached to it.
fn attach(worker: &DbWorker, bytes: &[u8]) -> (core_ledger::AttachmentId, Uuid) {
    let account = sample_account();
    let account_id = account.id();
    worker
        .dispatch(
            meta(),
            WriteCommand::CreateAccount {
                account: Box::new(account),
                opening_balance: None,
            },
        )
        .unwrap();
    let transaction_id = core_ledger::TransactionId::new();
    worker
        .dispatch(
            meta(),
            WriteCommand::RecordTransaction {
                transaction_id,
                account_id,
                amount: Money::new(-1_000, Currency::Usd),
                occurred_at: chrono::DateTime::from_timestamp(1_760_000_000, 0).unwrap(),
            },
        )
        .unwrap();
    let transaction = transaction_id.as_uuid();
    let id = worker
        .attach_document(bytes, None, None, "transaction", transaction)
        .unwrap();
    (id, transaction)
}

/// The rekeyed copy of the vault and the blob names it moved.
fn rekeyed_vault_and_renames(
    worker: &DbWorker,
    new_dek: &Dek,
    dir: &TempDir,
) -> (PathBuf, Vec<crate::BlobRename>) {
    let new_db = dir.path().join("vault.db.rekey-new");
    let renames = worker.prepare_rekeyed_copy(new_dek, &new_db).unwrap();
    (new_db, renames)
}

/// The vault or image at `path`, read-only under `dek`.
fn keyed(path: &std::path::Path, dek: &Dek) -> Connection {
    let conn = crate::open_vault_connection(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    crate::key_raw(&conn, dek).unwrap();
    conn
}

/// The storage id and wrapped content key of the one row `sql` selects.
fn key_row(conn: &Connection, sql: &str) -> (String, vault_crypto::WrappedContentKey) {
    let (storage_id, ciphertext, nonce): (String, Vec<u8>, Vec<u8>) = conn
        .query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap();
    (
        storage_id,
        vault_crypto::WrappedContentKey {
            nonce: nonce.as_slice().try_into().unwrap(),
            ciphertext,
        },
    )
}

const ROW_KEYS: &str = "SELECT storage_id, wrapped_content_key, content_key_nonce FROM attachments";
const STAGING_KEYS: &str =
    "SELECT storage_id, wrapped_content_key, content_key_nonce FROM attachment_staging";
const STAGED_KEYS: &str = "SELECT staged_storage_id, staged_wrapped_content_key, \
     staged_content_key_nonce FROM sync_artifacts WHERE staged_storage_id IS NOT NULL";

#[test]
fn a_rekeyed_base_returns_its_blob_renames_and_holds_its_rows_under_the_new_key() {
    let (dir, worker, new_dek) = raw_worker();
    attach(&worker, b"a document the base and the vault share");
    worker.initialize_base_image(4).unwrap();
    let (new_db, vault_renames) = rekeyed_vault_and_renames(&worker, &new_dek, &dir);

    let images = worker.prepare_rekeyed_images(&new_dek, &new_db).unwrap();

    let copy = base_image_path(&worker.path).with_extension("db.rekey-new");
    let digest = sha256_file(&copy).unwrap();
    assert_eq!(vault_renames.len(), 1);
    assert_eq!(
        images,
        vec![RekeyedImage {
            file: "base.db",
            new_sha256: Some(digest),
            renames: vault_renames.clone(),
        }]
    );
    let (storage_id, wrapped) = key_row(&keyed(&copy, &new_dek), ROW_KEYS);
    assert_eq!(storage_id, vault_renames[0].new);
    vault_crypto::unwrap_content_key(&new_dek, &wrapped).unwrap();
    assert!(vault_crypto::unwrap_content_key(worker.dek().unwrap(), &wrapped).is_err());
    assert_eq!(
        recorded_in(&new_db, &new_dek),
        (Some(digest.to_vec()), "Ready".to_owned())
    );
}

#[derive(Debug, Clone, Copy)]
enum RowFault {
    WrappedKeyReplaced,
    ContentNonceCut,
    BlobDeleted,
    BlobReplaced,
}

#[test]
fn a_rekeyed_image_holding_a_row_that_cannot_be_moved_is_dropped_and_leaves_no_copy() {
    for fault in [
        RowFault::WrappedKeyReplaced,
        RowFault::ContentNonceCut,
        RowFault::BlobDeleted,
        RowFault::BlobReplaced,
    ] {
        let (dir, worker, new_dek) = raw_worker();
        let (id, transaction) = attach(&worker, b"a document with one broken row");
        worker.initialize_base_image(4).unwrap();
        let path = base_image_path(&worker.path);
        match fault {
            RowFault::WrappedKeyReplaced | RowFault::ContentNonceCut => {
                let conn =
                    crate::open_vault_connection(&path, OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
                crate::key_raw(&conn, worker.dek().unwrap()).unwrap();
                let sql = if matches!(fault, RowFault::WrappedKeyReplaced) {
                    "UPDATE attachments SET wrapped_content_key = zeroblob(48)"
                } else {
                    "UPDATE attachments SET content_nonce = zeroblob(5)"
                };
                assert_eq!(conn.execute(sql, []).unwrap(), 1, "{fault:?}");
                drop(conn);
                worker
                    .lock()
                    .conn
                    .execute(
                        "UPDATE sync_base SET base_digest = ?1",
                        [sha256_file(&path).unwrap().as_slice()],
                    )
                    .unwrap();
            }
            RowFault::BlobDeleted | RowFault::BlobReplaced => {
                // Only the base names the blob, so the copy of the vault does not meet it.
                let (name, _) = key_row(&worker.lock().conn, ROW_KEYS);
                worker
                    .unlink_attachment(id, "transaction", transaction)
                    .unwrap();
                let blob = crate::attachments::blobs_dir(&worker.path).join(name);
                assert!(blob.is_file(), "{fault:?}: the base keeps it");
                if matches!(fault, RowFault::BlobDeleted) {
                    std::fs::remove_file(&blob).unwrap();
                } else {
                    std::fs::write(&blob, b"other bytes under the same name").unwrap();
                }
            }
        }
        let new_db = rekeyed_vault(&worker, &new_dek, &dir);

        let images = worker.prepare_rekeyed_images(&new_dek, &new_db).unwrap();

        assert_eq!(
            images,
            vec![RekeyedImage {
                file: "base.db",
                new_sha256: None,
                renames: Vec::new(),
            }],
            "{fault:?}"
        );
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut name = path.clone().into_os_string();
            name.push(".rekey-new");
            name.push(suffix);
            assert!(!PathBuf::from(name).exists(), "{fault:?}: {suffix}");
        }
        assert_eq!(
            recorded_in(&new_db, &new_dek),
            (None, "NoBase".to_owned()),
            "{fault:?}"
        );
    }
}

#[test]
fn a_rekeyed_base_moves_a_pending_staging_row_and_a_staged_mapping_to_the_new_key() {
    let (dir, worker, new_dek) = raw_worker();
    let mut staged = Vec::new();
    for bytes in [&b"a pending import"[..], &b"a received artifact"[..]] {
        let (id, transaction) = attach(&worker, bytes);
        let fields = worker
            .lock()
            .conn
            .query_row(
                "SELECT storage_id, wrapped_content_key, content_key_nonce, content_nonce,
                        content_alg, plaintext_size
                   FROM attachments WHERE id = ?1",
                [id.as_uuid()],
                |r| {
                    Ok(crate::sync_artifacts::StagedAttachment {
                        storage_id: r.get(0)?,
                        wrapped_content_key: r.get(1)?,
                        content_key_nonce: r.get(2)?,
                        content_nonce: r.get(3)?,
                        content_alg: r.get(4)?,
                        plaintext_size: u64::try_from(r.get::<_, i64>(5)?).unwrap(),
                        mime_type: None,
                    })
                },
            )
            .unwrap();
        staged.push((id, transaction, fields));
    }
    crate::attachments::insert_staging(
        &worker.lock().conn,
        core_ledger::AttachmentId::new(),
        &staged[0].2,
    )
    .unwrap();
    crate::sync_artifacts::record(
        &worker.lock().conn,
        &crate::sync_artifacts::Mapping {
            key_epoch: 1,
            artifact_id: [7; 32],
            ciphertext_sha256: [8; 32],
            kind: crate::sync_artifacts::ArtifactKind::Attachment,
            logical_id: [9; 16],
        },
        &crate::sync_artifacts::Descriptor {
            transport_plaintext_sha256: [6; 32],
            logical_metadata: b"{}".to_vec(),
        },
        Some(&staged[1].2),
    )
    .unwrap();
    // The rows go, so only the staging and the mapping name the two blobs.
    for (id, transaction, _) in &staged {
        worker
            .unlink_attachment(*id, "transaction", *transaction)
            .unwrap();
    }
    worker.initialize_base_image(4).unwrap();
    let image = open_image(&worker, &base_image_path(&worker.path));
    assert_eq!(count_in(&image, "attachment_staging"), 1, "control");
    assert_eq!(
        count_in(&image, "sync_artifacts WHERE staged_storage_id IS NOT NULL"),
        1,
        "control"
    );
    drop(image);
    let new_db = rekeyed_vault(&worker, &new_dek, &dir);

    let images = worker.prepare_rekeyed_images(&new_dek, &new_db).unwrap();

    let copy = base_image_path(&worker.path).with_extension("db.rekey-new");
    for (sql, fields) in [(STAGING_KEYS, &staged[0].2), (STAGED_KEYS, &staged[1].2)] {
        let (in_base, wrapped) = key_row(&keyed(&copy, &new_dek), sql);
        let (in_vault, _) = key_row(&keyed(&new_db, &new_dek), sql);
        assert_eq!(in_base, in_vault);
        vault_crypto::unwrap_content_key(&new_dek, &wrapped).unwrap();
        assert!(vault_crypto::unwrap_content_key(worker.dek().unwrap(), &wrapped).is_err());
        assert!(images[0]
            .renames
            .iter()
            .any(|r| r.old == fields.storage_id && r.new == in_base));
    }
}

#[test]
fn a_leftover_image_rekey_copy_is_refused_not_overwritten() {
    let (dir, worker, new_dek) = raw_worker();
    worker.initialize_base_image(4).unwrap();
    let new_db = rekeyed_vault(&worker, &new_dek, &dir);
    let leftover = base_image_path(&worker.path).with_extension("db.rekey-new");
    std::fs::write(&leftover, b"previous attempt").unwrap();

    assert!(matches!(
        worker.prepare_rekeyed_images(&new_dek, &new_db),
        Err(DbError::Io(_))
    ));
    assert_eq!(std::fs::read(&leftover).unwrap(), b"previous attempt");
}

#[test]
fn a_passphrase_vault_cannot_be_rekeyed_so_its_images_are_left_alone() {
    let (_dir, worker) = worker();
    worker.initialize_base_image(4).unwrap();
    let new_dek = vault_crypto::generate_dek().unwrap();
    assert!(matches!(
        worker.prepare_rekeyed_images(&new_dek, std::path::Path::new("unused")),
        Err(DbError::KeyUnavailable)
    ));
}

#[test]
fn a_reader_that_pins_an_old_snapshot_refuses_the_copy_instead_of_missing_frames() {
    let (_dir, worker) = worker();
    worker.initialize_base_image(1).unwrap();
    let path = base_image_path(&worker.path);
    let before = std::fs::read(&path).unwrap();

    // Frames committed after the reader's snapshot cannot be folded into the main file, so a copy
    // of that file would silently lack them. The capture says so instead.
    let reader = worker.read_connection().unwrap();
    reader.execute_batch("BEGIN;").unwrap();
    let _: i64 = reader
        .query_row("SELECT COUNT(*) FROM accounts", [], |r| r.get(0))
        .unwrap();
    worker
        .set_device_setting("device.after_reader", "v")
        .unwrap();

    let error = worker.advance_base_image(2).unwrap_err();

    assert!(
        matches!(error, BaseImageError::Db(DbError::CheckpointBusy)),
        "{error:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(base_row(&worker).0, 1);
    assert_eq!(files_in_sync_dir(&worker), vec!["base.db".to_owned()]);
}

/// The per-push cost of keeping the base current, for bxsbz.7's perf budget. Not a check:
/// `cargo test -p db-worker --lib measure_the_base_copy_cost -- --ignored --nocapture`.
#[test]
#[ignore = "a measurement, not a check"]
fn measure_the_base_copy_cost() {
    for megabytes in [10_i64, 50, 200] {
        let (_dir, worker) = worker();
        {
            let guard = worker.lock();
            guard
                .conn
                .execute_batch("CREATE TABLE perf_filler (id INTEGER PRIMARY KEY, payload BLOB);")
                .unwrap();
            let tx = guard.conn.unchecked_transaction().unwrap();
            for _ in 0..megabytes * 1024 {
                tx.execute(
                    "INSERT INTO perf_filler (payload) VALUES (randomblob(1024))",
                    [],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        let first = worker.initialize_base_image(1).unwrap();
        let started = std::time::Instant::now();
        let steady = worker.advance_base_image(2).unwrap();
        let wall = started.elapsed();
        println!(
            "vault ~{megabytes} MB -> base {} bytes | first: writer held {:?}, strip+hash {:?} | \
             steady: writer held {:?} (copy {:?} + seal {:?}), strip+hash {:?}, wall {:?}",
            steady.image_bytes,
            first.writer_held(),
            first.strip,
            steady.writer_held(),
            steady.copy,
            steady.seal,
            steady.strip,
            wall,
        );
    }
}

#[test]
fn a_base_record_that_moves_during_the_capture_abandons_it_and_leaves_no_file() {
    let (_dir, worker) = worker();
    let worker = Arc::new(worker);
    worker.initialize_base_image(1).unwrap();
    let path = base_image_path(&worker.path);
    let before = std::fs::read(&path).unwrap();
    {
        let worker = Arc::clone(&worker);
        observe::install(move |label| {
            if label == "stripping" {
                // The record moves while the copy is being stripped with the writer free.
                worker
                    .lock()
                    .conn
                    .execute("UPDATE sync_base SET base_seq = 50", [])
                    .unwrap();
            }
        });
    }
    let error = worker.advance_base_image(2).unwrap_err();
    observe::clear();

    assert!(
        matches!(error, BaseImageError::Db(DbError::Io(_))),
        "{error:?}"
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "the base is untouched"
    );
    assert_eq!(files_in_sync_dir(&worker), vec!["base.db".to_owned()]);
    assert_eq!(base_row(&worker).0, 50);
}

/// What a capture that died before its strip leaves: a full copy of the vault, secrets in it.
fn plant_crashed_capture(worker: &DbWorker) -> Vec<PathBuf> {
    std::fs::create_dir_all(crate::base_image::sync_dir(&worker.path)).unwrap();
    let temp = base_image_temp_path(&worker.path);
    std::fs::write(&temp, worker.snapshot_bytes().unwrap()).unwrap();
    let journal = PathBuf::from(format!("{}-journal", temp.display()));
    std::fs::write(&journal, b"half a vacuum").unwrap();
    vec![temp, journal]
}

#[test]
fn a_capture_that_died_before_its_strip_is_removed_on_every_open() {
    for sync_on in [false, true] {
        let (_dir, worker) = worker();
        connection(&worker, "tok-in-the-crashed-copy");
        if sync_on {
            worker.initialize_base_image(1).unwrap();
        }
        let leftovers = plant_crashed_capture(&worker);
        let path = worker.path.clone();
        drop(worker);

        let reopened = DbWorker::open(&path, KEY).unwrap();

        for leftover in leftovers {
            assert!(
                !leftover.exists(),
                "sync_on={sync_on}: {}",
                leftover.display()
            );
        }
        assert_eq!(
            files_in_sync_dir(&reopened),
            if sync_on {
                vec!["base.db".to_owned()]
            } else {
                Vec::new()
            }
        );
    }
}

#[test]
fn a_rotation_prepare_removes_a_capture_that_died_before_its_strip() {
    let (dir, worker, new_dek) = raw_worker();
    connection(&worker, "tok-in-the-crashed-copy");
    worker.initialize_base_image(4).unwrap();
    let leftovers = plant_crashed_capture(&worker);
    let new_db = rekeyed_vault(&worker, &new_dek, &dir);

    worker.prepare_rekeyed_images(&new_dek, &new_db).unwrap();

    for leftover in leftovers {
        assert!(!leftover.exists(), "{}", leftover.display());
    }
}

#[test]
fn vouching_for_the_existing_base_does_not_hold_the_writer() {
    let (_dir, worker) = worker();
    let worker = Arc::new(worker);
    worker.initialize_base_image(1).unwrap();

    // The existing base is hashed in full before the writer lock is taken, so a command can land
    // meanwhile. (It then makes the outbox non-empty, and the capture correctly refuses.)
    let landed = Arc::new(AtomicBool::new(false));
    let seen_landed = Arc::new(AtomicBool::new(false));
    let writer: Arc<Mutex<Option<std::thread::JoinHandle<()>>>> = Arc::new(Mutex::new(None));
    {
        let (worker, landed, seen_landed, writer) = (
            Arc::clone(&worker),
            Arc::clone(&landed),
            Arc::clone(&seen_landed),
            Arc::clone(&writer),
        );
        observe::install(move |label| {
            if label != "verifying" {
                return;
            }
            let (worker, flag) = (Arc::clone(&worker), Arc::clone(&landed));
            *writer.lock().unwrap() = Some(std::thread::spawn(move || {
                worker.dispatch(meta(), create_account_cmd()).unwrap();
                flag.store(true, Ordering::SeqCst);
            }));
            std::thread::sleep(Duration::from_millis(300));
            seen_landed.store(landed.load(Ordering::SeqCst), Ordering::SeqCst);
        });
    }
    let error = worker.advance_base_image(2).unwrap_err();
    observe::clear();
    writer.lock().unwrap().take().unwrap().join().unwrap();

    assert!(
        seen_landed.load(Ordering::SeqCst),
        "a writer was kept waiting while the base was hashed"
    );
    assert!(
        matches!(error, BaseImageError::OutboxNotEmpty { pending: 1 }),
        "{error:?}"
    );
}

// ---- the rebase swap's rules for the base image (personal-cfo-bxsbz.7) ----

use crate::base_image::{
    rebase_journal_path, rebase_scratch_path, remove_rebase_artifacts, REBASE_SCRATCH_FILE,
};

fn set_state(worker: &DbWorker, state: &str) {
    worker
        .lock()
        .conn
        .execute("UPDATE sync_base SET state = ?1", [state])
        .unwrap();
}

/// What an unfinished rebase leaves under `sync/`: the scratch vault, the new base image, a trial
/// copy and the runner-lock sidecars, beside the files that are not the rebase's.
fn plant_rebase_files(vault: &std::path::Path) -> Vec<PathBuf> {
    let sync = crate::base_image::sync_dir(vault);
    std::fs::create_dir_all(sync.join("snapshots")).unwrap();
    std::fs::write(sync.join("snapshots").join("a.snapshot"), b"sealed").unwrap();
    let files: Vec<PathBuf> = [
        REBASE_SCRATCH_FILE,
        "rebase-scratch.db.runner.lock",
        "rebase-scratch.post-pull.db",
        "rebase-scratch.trial-1.db",
        "rebase-scratch.trial-1.db-wal",
    ]
    .iter()
    .map(|name| sync.join(name))
    .collect();
    for file in &files {
        std::fs::write(file, b"a copy of the vault").unwrap();
    }
    files
}

#[test]
fn a_rebasing_record_with_no_journal_goes_back_to_ready_and_the_working_files_go() {
    let (_dir, worker) = worker();
    worker.initialize_base_image(7).unwrap();
    let path = worker.path.clone();
    let leftovers = plant_rebase_files(&path);
    let pre_rebase = pre_rebase_path(&path);
    std::fs::write(&pre_rebase, b"the previous vault").unwrap();
    let base_before = sha256_file(&base_image_path(&path)).unwrap();
    set_state(&worker, "Rebasing");
    drop(worker);

    let reopened = DbWorker::open(&path, KEY).unwrap();

    assert_eq!(base_row(&reopened).2, "Ready");
    assert_eq!(
        reopened.base_image_status().unwrap(),
        BaseImageStatus::Ready { base_seq: 7 }
    );
    for leftover in leftovers {
        assert!(!leftover.exists(), "{}", leftover.display());
    }
    // Never the base, the kept previous vault or the saved snapshots.
    assert_eq!(
        sha256_file(&base_image_path(&path)).unwrap(),
        base_before,
        "base.db"
    );
    assert!(pre_rebase.exists());
    assert!(crate::base_image::sync_dir(&path)
        .join("snapshots")
        .join("a.snapshot")
        .exists());
}

#[test]
fn a_rebasing_record_whose_base_no_longer_matches_becomes_no_base() {
    let (_dir, worker) = worker();
    worker.initialize_base_image(7).unwrap();
    let path = worker.path.clone();
    set_state(&worker, "Rebasing");
    drop(worker);
    std::fs::write(base_image_path(&path), b"not the base").unwrap();

    let reopened = DbWorker::open(&path, KEY).unwrap();

    assert_eq!(base_row(&reopened).2, "NoBase");
    assert_eq!(base_row(&reopened).1, None);
    assert_eq!(
        reopened.base_image_status().unwrap(),
        BaseImageStatus::NoBase
    );
}

#[test]
fn an_open_with_a_rebase_journal_present_touches_no_rebase_file_and_keeps_the_record() {
    let (_dir, worker) = worker();
    worker.initialize_base_image(7).unwrap();
    let path = worker.path.clone();
    let leftovers = plant_rebase_files(&path);
    std::fs::write(rebase_journal_path(&path), b"{}").unwrap();
    set_state(&worker, "Rebasing");
    drop(worker);

    let reopened = DbWorker::open(&path, KEY).unwrap();

    // The kernel's recovery settles a journal before anything opens; a direct open that finds one
    // still must not delete what the journal names or reset the intent it recorded.
    assert_eq!(base_row(&reopened).2, "Rebasing");
    for leftover in leftovers {
        assert!(leftover.exists(), "{}", leftover.display());
    }
}

#[test]
fn only_a_rebases_own_files_are_removed_and_a_scratch_path_is_under_sync() {
    let (_dir, worker) = worker();
    worker.initialize_base_image(7).unwrap();
    let path = worker.path.clone();
    let leftovers = plant_rebase_files(&path);
    std::fs::write(pre_rebase_path(&path), b"the previous vault").unwrap();

    assert_eq!(remove_rebase_artifacts(&path).unwrap(), leftovers.len());

    assert_eq!(
        files_in_sync_dir(&worker),
        vec![
            "base.db".to_owned(),
            "pre-rebase.db".to_owned(),
            "snapshots".to_owned()
        ]
    );
    assert_eq!(
        rebase_scratch_path(&path),
        crate::base_image::sync_dir(&path).join(REBASE_SCRATCH_FILE)
    );
}

#[test]
fn a_rotation_while_rebasing_re_records_the_re_encrypted_bases_digest() {
    // A vault left `Rebasing` had a base it could vouch for; re-encrypting it must keep vouching
    // (the same rule as `Ready`), so the recovery that follows never meets a digest the rotation
    // made stale.
    let (dir, worker, new_dek) = raw_worker();
    worker.initialize_base_image(4).unwrap();
    set_state(&worker, "Rebasing");
    let new_db = rekeyed_vault(&worker, &new_dek, &dir);

    let images = worker.prepare_rekeyed_images(&new_dek, &new_db).unwrap();

    let digest = images[0].new_sha256.expect("the base was re-encrypted");
    assert_eq!(
        recorded_in(&new_db, &new_dek),
        (Some(digest.to_vec()), "Rebasing".to_owned())
    );
}

#[test]
fn a_rotation_prepare_removes_the_working_files_of_a_rebase_that_was_never_swapped() {
    let (dir, worker, new_dek) = raw_worker();
    worker.initialize_base_image(4).unwrap();
    let leftovers = plant_rebase_files(&worker.path);
    let new_db = rekeyed_vault(&worker, &new_dek, &dir);

    worker.prepare_rekeyed_images(&new_dek, &new_db).unwrap();

    for leftover in leftovers {
        assert!(!leftover.exists(), "{}", leftover.display());
    }
    assert!(base_image_path(&worker.path).exists());
}

#[test]
fn the_status_check_and_the_copy_of_a_rollback_are_one_hold_of_the_base_gate() {
    // 04b's #291 F3: the Sync loop cannot advance the base between a rollback's check and its
    // copy. A capture started at the pause between the two must wait for the copy to finish, so
    // the scratch vault is the base the check vouched for.
    let (dir, worker) = worker();
    let worker = Arc::new(worker);
    worker.initialize_base_image(1).unwrap();
    let advanced = Arc::new(AtomicBool::new(false));
    let capture: Arc<Mutex<Option<std::thread::JoinHandle<()>>>> = Arc::new(Mutex::new(None));
    let seen: Arc<Mutex<Vec<(String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let (worker, advanced, capture, seen) = (
            Arc::clone(&worker),
            Arc::clone(&advanced),
            Arc::clone(&capture),
            Arc::clone(&seen),
        );
        observe::install(move |label| {
            if label != "rollback-checked" && label != "rollback-copied" {
                return;
            }
            let mut slot = capture.lock().unwrap();
            if slot.is_none() {
                let (worker, advanced) = (Arc::clone(&worker), Arc::clone(&advanced));
                *slot = Some(std::thread::spawn(move || {
                    worker.advance_base_image(2).unwrap();
                    advanced.store(true, Ordering::SeqCst);
                }));
            }
            // The capture must still be waiting for the gate here; a pause is the right tool for
            // that direction (a capture wrongly let through finishes well inside it).
            std::thread::sleep(Duration::from_millis(150));
            seen.lock()
                .unwrap()
                .push((label.to_owned(), !advanced.load(Ordering::SeqCst)));
        });
    }

    let scratch = worker
        .rollback_to(1, &dir.path().join("rebase").join("scratch.db"))
        .unwrap();
    observe::clear();

    assert_eq!(
        seen.lock().unwrap().clone(),
        vec![
            ("rollback-checked".to_owned(), true),
            ("rollback-copied".to_owned(), true)
        ]
    );
    capture.lock().unwrap().take().unwrap().join().unwrap();
    assert!(advanced.load(Ordering::SeqCst), "the capture then ran");
    drop(scratch);
    assert_eq!(base_row(&worker).0, 2, "and the base advanced afterwards");
}

// ---- a capture and a key rotation never overlap (personal-cfo-bxsbz.7, rule 1) ----

fn base_seq_in(new_db: &std::path::Path, new_dek: &Dek) -> i64 {
    let conn = crate::open_vault_connection(new_db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    crate::key_raw(&conn, new_dek).unwrap();
    conn.query_row("SELECT base_seq FROM sync_base", [], |r| r.get(0))
        .unwrap()
}

fn rekey_copy_of(worker: &DbWorker) -> PathBuf {
    crate::base_image::base_image_path(&worker.path).with_extension("db.rekey-new")
}

#[test]
fn a_capture_that_starts_during_a_rotations_prepare_waits_and_the_copies_are_of_one_state() {
    let (dir, worker, new_dek) = raw_worker();
    let worker = Arc::new(worker);
    worker.initialize_base_image(1).unwrap();
    let new_db = dir.path().join("vault.db.rekey-new");

    // The rotation takes the gate before it copies the vault.
    let hold = worker.hold_base_gate();
    let advanced = Arc::new(AtomicBool::new(false));
    let capture = {
        let (worker, advanced) = (Arc::clone(&worker), Arc::clone(&advanced));
        std::thread::spawn(move || {
            worker.advance_base_image(2).unwrap();
            advanced.store(true, Ordering::SeqCst);
        })
    };
    // A pause is the right tool for "still waiting": a capture wrongly let through finishes well
    // inside it, and a slow machine can only make the pause too short to notice.
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        !advanced.load(Ordering::SeqCst),
        "the capture ran in the copy"
    );
    worker.prepare_rekeyed_copy(&new_dek, &new_db).unwrap();
    let images = worker
        .prepare_rekeyed_images_held(&new_dek, &new_db, &hold)
        .unwrap();
    assert!(
        !advanced.load(Ordering::SeqCst),
        "the capture ran between the copies"
    );
    drop(hold);
    capture.join().unwrap();

    // The copy of the vault and the copy of the image are of one state: the base at seq 1, and the
    // digest the rekeyed vault records is the one of the re-encrypted image on disk.
    let digest = sha256_file(&rekey_copy_of(&worker)).unwrap();
    assert_eq!(images[0].new_sha256, Some(digest));
    assert_eq!(base_seq_in(&new_db, &new_dek), 1);
    assert_eq!(
        recorded_in(&new_db, &new_dek),
        (Some(digest.to_vec()), "Ready".to_owned())
    );
    assert_eq!(base_row(&worker).0, 2, "and the capture ran afterwards");
}

#[test]
fn a_rotation_that_starts_during_a_capture_waits_for_it_and_copies_the_advanced_base() {
    let (dir, worker, new_dek) = raw_worker();
    let worker = Arc::new(worker);
    let new_dek = Arc::new(new_dek);
    worker.initialize_base_image(1).unwrap();
    let new_db = dir.path().join("vault.db.rekey-new");
    let finished = Arc::new(AtomicBool::new(false));
    let rotation: Arc<Mutex<Option<std::thread::JoinHandle<()>>>> = Arc::new(Mutex::new(None));
    let still_waiting: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let (worker, finished, rotation, still_waiting, new_db, key) = (
            Arc::clone(&worker),
            Arc::clone(&finished),
            Arc::clone(&rotation),
            Arc::clone(&still_waiting),
            new_db.clone(),
            Arc::clone(&new_dek),
        );
        observe::install(move |label| {
            if label != "copied" {
                return;
            }
            // The capture holds the gate here. A rotation that starts now must wait for it.
            let mut slot = rotation.lock().unwrap();
            if slot.is_none() {
                let (worker, finished, new_db, key) = (
                    Arc::clone(&worker),
                    Arc::clone(&finished),
                    new_db.clone(),
                    Arc::clone(&key),
                );
                *slot = Some(std::thread::spawn(move || {
                    let hold = worker.hold_base_gate();
                    worker.prepare_rekeyed_copy(&key, &new_db).unwrap();
                    worker
                        .prepare_rekeyed_images_held(&key, &new_db, &hold)
                        .unwrap();
                    finished.store(true, Ordering::SeqCst);
                }));
            }
            std::thread::sleep(Duration::from_millis(150));
            still_waiting
                .lock()
                .unwrap()
                .push(!finished.load(Ordering::SeqCst));
        });
    }

    worker.advance_base_image(2).unwrap();
    observe::clear();
    rotation.lock().unwrap().take().unwrap().join().unwrap();

    assert_eq!(still_waiting.lock().unwrap().clone(), vec![true]);
    // The rotation copied the vault and the image after the capture: both are the base at seq 2,
    // and the rekeyed vault vouches for the re-encrypted image that is on disk.
    let digest = sha256_file(&rekey_copy_of(&worker)).unwrap();
    assert_eq!(base_seq_in(&new_db, &new_dek), 2);
    assert_eq!(
        recorded_in(&new_db, &new_dek),
        (Some(digest.to_vec()), "Ready".to_owned())
    );
}

// ---- a cutover export beside a rotation and an abandoned rebase (personal-cfo-bxsbz.7) ----

/// The bound on every wait below, so a deadlock is a failed test and not a hung run.
const BOUNDED_WAIT: Duration = Duration::from_secs(60);

type Exported = Result<u64, String>;

fn export_on_a_thread(worker: &Arc<DbWorker>) -> mpsc::Receiver<Exported> {
    let (exported_tx, exported_rx) = mpsc::channel();
    let worker = Arc::clone(worker);
    std::thread::spawn(move || {
        let result = worker.export_at_head(5, &[], &ExportInput::default());
        exported_tx
            .send(result.map(|e| e.head).map_err(|e| format!("{e:?}")))
            .unwrap();
    });
    exported_rx
}

/// An export stopped just after its rollback copied the base image to its scratch, so it is in
/// flight until the returned sender is used.
fn paused_export(worker: &Arc<DbWorker>) -> (mpsc::Sender<()>, mpsc::Receiver<Exported>) {
    let (paused_tx, paused_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel::<()>();
    let (exported_tx, exported_rx) = mpsc::channel();
    let worker = Arc::clone(worker);
    std::thread::spawn(move || {
        observe::install(move |label| {
            if label == "rollback-copied" {
                paused_tx.send(()).unwrap();
                resume_rx.recv_timeout(BOUNDED_WAIT).unwrap();
            }
        });
        let result = worker.export_at_head(5, &[], &ExportInput::default());
        observe::clear();
        exported_tx
            .send(result.map(|e| e.head).map_err(|e| format!("{e:?}")))
            .unwrap();
    });
    paused_rx
        .recv_timeout(BOUNDED_WAIT)
        .expect("the export reaches its pause");
    (resume_tx, exported_rx)
}

#[test]
fn an_export_that_starts_inside_a_rotations_hold_does_not_deadlock_it() {
    let (dir, worker, new_dek) = raw_worker();
    let worker = Arc::new(worker);
    worker.initialize_base_image(5).unwrap();
    let new_db = dir.path().join("vault.db.rekey-new");

    let (held_tx, held_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let (rotated_tx, rotated_rx) = mpsc::channel();
    {
        let worker = Arc::clone(&worker);
        std::thread::spawn(move || {
            let hold = worker.hold_base_gate();
            held_tx.send(()).unwrap();
            go_rx.recv_timeout(BOUNDED_WAIT).unwrap();
            worker.prepare_rekeyed_copy(&new_dek, &new_db).unwrap();
            worker
                .prepare_rekeyed_images_held(&new_dek, &new_db, &hold)
                .unwrap();
            drop(hold);
            rotated_tx.send(()).unwrap();
        });
    }
    held_rx.recv_timeout(BOUNDED_WAIT).unwrap();

    // No rotation file exists yet, so only the gates can stop the export here. An export removes
    // a stale scratch after its rotation check and before it asks for the base gate, so a planted
    // one shows how far the export got.
    let hold_excludes_exports = worker.cutover_gate.try_lock().is_err();
    let scratch = cutover_scratch_path(&worker.path);
    std::fs::write(&scratch, b"stale").unwrap();
    let exported_rx = export_on_a_thread(&worker);
    if !hold_excludes_exports {
        // The export can get inside the hold: the rotation goes on only once it has, so a late
        // thread cannot hide the two waiting on each other.
        let deadline = std::time::Instant::now() + BOUNDED_WAIT;
        while scratch.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the export never passed its rotation check"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    go_tx.send(()).unwrap();

    rotated_rx
        .recv_timeout(BOUNDED_WAIT)
        .expect("the rotation finishes");
    let exported = exported_rx
        .recv_timeout(BOUNDED_WAIT)
        .expect("the export returns");
    assert_eq!(exported, Err("RotationInFlight".to_owned()));
    assert!(!cutover_scratch_path(&worker.path).exists());
}

#[test]
fn a_rotation_that_starts_during_an_export_waits_for_it() {
    let (dir, worker, new_dek) = raw_worker();
    let worker = Arc::new(worker);
    worker.initialize_base_image(5).unwrap();
    let new_db = dir.path().join("vault.db.rekey-new");
    let (resume, exported_rx) = paused_export(&worker);

    let (rotated_tx, rotated_rx) = mpsc::channel();
    {
        let worker = Arc::clone(&worker);
        std::thread::spawn(move || {
            let hold = worker.hold_base_gate();
            worker.prepare_rekeyed_copy(&new_dek, &new_db).unwrap();
            worker
                .prepare_rekeyed_images_held(&new_dek, &new_db, &hold)
                .unwrap();
            drop(hold);
            rotated_tx.send(()).unwrap();
        });
    }
    std::thread::sleep(Duration::from_millis(150));
    assert!(rotated_rx.try_recv().is_err(), "the rotation did not wait");
    resume.send(()).unwrap();

    assert_eq!(exported_rx.recv_timeout(BOUNDED_WAIT).unwrap(), Ok(5));
    rotated_rx
        .recv_timeout(BOUNDED_WAIT)
        .expect("the rotation finishes");
    assert!(!cutover_scratch_path(&worker.path).exists());
}

/// The sweep `Kernel::abandon_rebase` runs on an open worker.
fn abandon_as_the_kernel_does(worker: &DbWorker) -> std::io::Result<usize> {
    worker.abandon_rebase_files()
}

#[derive(Debug, PartialEq)]
enum Abandon {
    Waiting,
    Returned(Result<(), String>),
}

fn observed_abandon(worker: &Arc<DbWorker>) -> mpsc::Receiver<Abandon> {
    let (abandoned_tx, abandoned_rx) = mpsc::channel();
    {
        let worker = Arc::clone(worker);
        std::thread::spawn(move || {
            let at_gate = abandoned_tx.clone();
            observe::install(move |label| {
                if label == "abandon-waiting" {
                    at_gate.send(Abandon::Waiting).unwrap();
                }
            });
            let result = abandon_as_the_kernel_does(&worker);
            observe::clear();
            abandoned_tx
                .send(Abandon::Returned(
                    result.map(|_| ()).map_err(|e| e.to_string()),
                ))
                .unwrap();
        });
    }
    abandoned_rx
}

#[test]
fn abandoning_a_rebase_recovers_a_poisoned_cutover_gate_without_waiting() {
    let (_dir, worker) = worker();
    let worker = Arc::new(worker);
    let scratch = cutover_scratch_path(&worker.path);
    std::fs::create_dir_all(crate::base_image::sync_dir(&worker.path)).unwrap();
    std::fs::write(&scratch, b"abandoned export").unwrap();

    let owner = Arc::clone(&worker);
    let poisoned = std::thread::spawn(move || {
        let _gate = owner.cutover_gate.try_lock().unwrap();
        panic!("unwind while holding the cutover gate");
    });
    assert!(poisoned.join().is_err());
    assert!(worker.cutover_gate.is_poisoned());

    // No exporter remains. A Waiting event means abandon tried to lock its own guard again.
    assert_eq!(
        observed_abandon(&worker)
            .recv_timeout(BOUNDED_WAIT)
            .unwrap(),
        Abandon::Returned(Ok(()))
    );
    assert!(!scratch.exists());
}

#[test]
fn abandoning_a_rebase_waits_for_an_export_and_leaves_its_scratch_alone() {
    let (_dir, worker) = worker();
    let worker = Arc::new(worker);
    worker.initialize_base_image(5).unwrap();
    let (resume, exported_rx) = paused_export(&worker);
    let scratch = cutover_scratch_path(&worker.path);
    assert!(scratch.exists());

    let abandoned_rx = observed_abandon(&worker);
    // The first message says which happened: it found the gate held, or it ran to the end.
    let first = abandoned_rx
        .recv_timeout(BOUNDED_WAIT)
        .expect("the abandon reaches the gate or returns");
    assert_eq!(first, Abandon::Waiting, "the abandon did not wait");
    assert!(scratch.exists(), "removed under the export");
    resume.send(()).unwrap();

    assert_eq!(exported_rx.recv_timeout(BOUNDED_WAIT).unwrap(), Ok(5));
    assert_eq!(
        abandoned_rx
            .recv_timeout(BOUNDED_WAIT)
            .expect("the abandon returns"),
        Abandon::Returned(Ok(()))
    );
    assert!(!scratch.exists());
}
