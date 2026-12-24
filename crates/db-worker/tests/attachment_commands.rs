//! The attachment commands (`personal-cfo-5ymg8.6`; ADR 0074 Addendum L, ADR 0073 Addendum P):
//! `CreateAttachment`, `LinkAttachment` and `UnlinkAttachment` apply from the device's own staging,
//! keep it while a rebase could still replay the Create, and are refused or retried exactly as the
//! disposition says. The rejection sites are proved in `apply_rejections.rs`; this file covers the
//! staging lifecycle, the infrastructure-side failure and the key-rotation and sweep interplay.

#[path = "support/artifacts.rs"]
mod artifacts;
mod common;

use std::fs;
use std::path::PathBuf;

use artifacts::{key_of, opened, publish_attachment, FakeService};
use common::{meta, plant_transaction};
use core_ledger::AttachmentId;
use db_worker::sync_genesis;
use db_worker::{verify_rekeyed_copy, DbError, DbWorker, WriteCommand};
use rusqlite::Connection;
use vault_crypto::{derive_kek, generate_dek, generate_salt, unwrap_dek, wrap_dek, Dek, Profile};

const PDF: &[u8] = b"%PDF-1.4\nattachment commands\n%%EOF\n";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\nattachment commands two";

fn duplicate(dek: &Dek) -> Dek {
    let salt = generate_salt().unwrap();
    let kek = derive_kek(
        b"test-duplicate",
        &salt,
        &Profile::LegacyCompatibility.params(),
    )
    .unwrap();
    unwrap_dek(&kek, &wrap_dek(&kek, dek).unwrap()).unwrap()
}

struct Vault {
    dir: tempfile::TempDir,
    path: PathBuf,
    dek: Dek,
    worker: DbWorker,
}

impl Vault {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.db");
        let dek = generate_dek().unwrap();
        let worker = DbWorker::open_with_raw_key(&path, duplicate(&dek)).unwrap();
        Self {
            dir,
            path,
            dek,
            worker,
        }
    }

    fn blobs(&self) -> PathBuf {
        self.dir.path().join("blobs")
    }

    fn blob_count(&self) -> usize {
        fs::read_dir(self.blobs()).map_or(0, Iterator::count)
    }

    fn conn(&self) -> Connection {
        self.worker.read_connection().unwrap()
    }

    fn count(&self, sql: &str) -> i64 {
        self.conn().query_row(sql, [], |r| r.get(0)).unwrap()
    }

    /// The `(create_applied)` of every staging row.
    fn staging(&self) -> Vec<i64> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT create_applied FROM attachment_staging ORDER BY attachment_id")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }
}

/// On a vault with no `sync_base` nothing can replay a Create, so the staging is deleted in the
/// apply's own transaction and the `attachments` row is the only copy of the key material.
#[test]
fn an_unarmed_vault_deletes_the_staging_in_the_apply() {
    let vault = Vault::new();
    let transaction = plant_transaction(&vault.worker);
    let id = vault
        .worker
        .attach_document(
            PDF,
            Some("application/pdf"),
            Some("a.pdf"),
            "transaction",
            transaction,
        )
        .unwrap();
    assert_eq!(vault.count("SELECT COUNT(*) FROM attachments"), 1);
    assert_eq!(vault.count("SELECT COUNT(*) FROM attachment_links"), 1);
    assert_eq!(vault.count("SELECT ref_count FROM attachments"), 1);
    assert!(vault.staging().is_empty(), "nothing replays the Create");
    assert_eq!(vault.worker.read_attachment_bytes(id).unwrap(), PDF);
}

/// A Create whose bytes have not reached this device is an infrastructure failure: it is not a
/// verdict (no apply-failure code, so a void can never name it), and it writes nothing.
#[test]
fn a_create_with_no_staging_is_not_a_verdict_and_writes_nothing() {
    let vault = Vault::new();
    let operations = vault.count("SELECT COUNT(*) FROM operation_log");
    let outcome = vault.worker.dispatch(
        meta(),
        WriteCommand::CreateAttachment {
            attachment_id: AttachmentId::new(),
            original_filename: None,
            mime_type: None,
            size_bytes: 3,
        },
    );
    let error = outcome.expect_err("no staging, no row");
    assert!(matches!(error, DbError::ArtifactMissing), "{error:?}");
    assert_eq!(
        error.apply_failure_code(),
        None,
        "a missing artifact is retried, never a verdict"
    );
    assert_eq!(vault.count("SELECT COUNT(*) FROM attachments"), 0);
    assert_eq!(
        vault.count("SELECT COUNT(*) FROM operation_log"),
        operations,
        "a failed apply logs nothing"
    );
}

/// On an armed vault the applied staging is kept (`create_applied = 1`): a rebase rolls back to the
/// base and replays the Create, a push seals the artifact from it, and a pulled re-apply over a
/// lagging base must find it again. Advancing the base past the Create clears it.
#[test]
fn an_armed_vault_keeps_the_applied_staging_until_the_base_passes_the_create() {
    let vault = Vault::new();
    let transaction = plant_transaction(&vault.worker);
    vault.worker.initialize_base_image(0).unwrap();
    vault
        .worker
        .attach_document(PDF, None, None, "transaction", transaction)
        .unwrap();
    assert_eq!(vault.staging(), vec![1], "kept, and marked applied");
    assert_eq!(vault.count("SELECT COUNT(*) FROM attachments"), 1);

    // A base that includes the Create no longer needs the rows; the blob stays, a row names it.
    // The push of both commands was accepted: the outbox is empty and the base may advance.
    vault.conn().execute("DELETE FROM sync_outbox", []).unwrap();
    vault.worker.advance_base_image(1).unwrap();
    assert!(
        vault.staging().is_empty(),
        "the new base includes the Create"
    );
    assert_eq!(vault.blob_count(), 1, "the attachments row still names it");
}

/// The last unlink removes the `attachments` row (the crypto-shred) but a blob that a retained staging
/// still names stays, and the sweep agrees (B4: the sweep and the unlink use one predicate).
#[test]
fn a_blob_a_retained_staging_names_survives_the_last_unlink_and_the_sweep() {
    let vault = Vault::new();
    let transaction = plant_transaction(&vault.worker);
    vault.worker.initialize_base_image(0).unwrap();
    let id = vault
        .worker
        .attach_document(PNG, None, None, "transaction", transaction)
        .unwrap();
    vault
        .worker
        .unlink_attachment(id, "transaction", transaction)
        .unwrap();
    assert_eq!(
        vault.count("SELECT COUNT(*) FROM attachments"),
        0,
        "shredded"
    );
    assert_eq!(vault.staging(), vec![1], "the staging is still there");
    assert_eq!(
        vault.blob_count(),
        1,
        "a rebase replaying the Create needs the bytes"
    );
    assert_eq!(
        vault.worker.sweep_orphan_blobs().unwrap(),
        0,
        "the sweep agrees"
    );
}

/// B4: a key rotation re-wraps and re-addresses the staging too, so nothing stays wrapped under the
/// retired key; the rotated copy verifies against the new key.
#[test]
fn a_rotation_rewraps_and_readdresses_a_retained_staging() {
    let vault = Vault::new();
    let transaction = plant_transaction(&vault.worker);
    vault.worker.initialize_base_image(0).unwrap();
    vault
        .worker
        .attach_document(PDF, None, None, "transaction", transaction)
        .unwrap();
    assert_eq!(vault.staging(), vec![1]);

    let copy = {
        let mut os = vault.path.as_os_str().to_owned();
        os.push(".rekey-new");
        PathBuf::from(os)
    };
    let new_dek = generate_dek().unwrap();
    let user_version = vault.worker.user_version().unwrap();
    let renames = vault.worker.prepare_rekeyed_copy(&new_dek, &copy).unwrap();
    assert_eq!(renames.len(), 1, "the row and its staging name one blob");
    let blobs = vault.blobs();
    for rename in &renames {
        fs::hard_link(blobs.join(&rename.old), blobs.join(&rename.new)).unwrap();
    }
    verify_rekeyed_copy(&copy, &new_dek, &blobs, user_version).unwrap();
    // The old key no longer verifies the copy: the staging was re-wrapped too.
    assert!(verify_rekeyed_copy(&copy, &vault.dek, &blobs, user_version).is_err());
}

/// A link needs a real, attachable target: a kind the engine does not list, an attachment that does
/// not exist and a transaction that does not exist are each refused, and nothing is written.
#[test]
fn a_link_needs_an_existing_attachable_target() {
    let vault = Vault::new();
    let transaction = plant_transaction(&vault.worker);
    let id = vault.worker.import_attachment(PDF, None, None).unwrap();
    let before = vault.count("SELECT COUNT(*) FROM operation_log");

    for (kind, attachment, entity) in [
        ("bill", id, transaction),
        ("transaction", AttachmentId::new(), transaction),
        ("transaction", id, uuid::Uuid::from_u128(0xdead)),
    ] {
        let error = vault
            .worker
            .dispatch(
                meta(),
                WriteCommand::LinkAttachment {
                    attachment_id: attachment,
                    entity_kind: kind.to_owned(),
                    entity_id: entity,
                },
            )
            .expect_err("refused");
        assert!(
            matches!(error, DbError::Rejected { .. }),
            "{kind}: {error:?}"
        );
    }
    assert_eq!(vault.count("SELECT COUNT(*) FROM operation_log"), before);
    assert_eq!(vault.count("SELECT COUNT(*) FROM attachment_links"), 0);
}

/// Links are set-like: a link that is already there is a no-op that does not count twice, and an
/// unlink of a link that is not there is a no-op.
#[test]
fn links_are_set_like_and_the_last_unlink_removes_the_attachment() {
    let vault = Vault::new();
    let first = plant_transaction(&vault.worker);
    let second = plant_transaction(&vault.worker);
    let id = vault
        .worker
        .attach_document(PDF, None, None, "transaction", first)
        .unwrap();
    vault
        .worker
        .link_attachment(id, "transaction", first)
        .unwrap();
    assert_eq!(
        vault.count("SELECT ref_count FROM attachments"),
        1,
        "no double count"
    );
    vault
        .worker
        .link_attachment(id, "transaction", second)
        .unwrap();
    assert_eq!(vault.count("SELECT ref_count FROM attachments"), 2);

    vault
        .worker
        .unlink_attachment(id, "transaction", first)
        .unwrap();
    vault
        .worker
        .unlink_attachment(id, "transaction", first)
        .unwrap();
    assert_eq!(
        vault.count("SELECT ref_count FROM attachments"),
        1,
        "a second unlink is a no-op"
    );
    vault
        .worker
        .unlink_attachment(id, "transaction", second)
        .unwrap();
    assert_eq!(vault.count("SELECT COUNT(*) FROM attachments"), 0);
    assert_eq!(
        vault.blob_count(),
        0,
        "an unarmed vault removes the bytes with the last link"
    );
}

/// Replicas converge: the origin's logged Create and Link, applied on a peer that has the
/// materialized artifact (and not the origin's staging), write the same rows, byte for byte, as they
/// did on the origin. The peer wraps the content key under its own DEK, so the two `attachments` rows
/// differ in their receiver-local columns and agree in the write set (which carries logical fields).
#[test]
fn a_peer_applies_the_origins_create_and_link_to_the_same_write_set() {
    let origin = Vault::new();
    let transaction = plant_transaction(&origin.worker);
    origin.worker.checkpoint_truncate().unwrap();
    // The peer starts as a copy of the origin's vault (one vault id, one set of class-1 rows), under
    // its own device key for the blobs it will write.
    let peer_dir = tempfile::tempdir().unwrap();
    let peer_path = peer_dir.path().join("vault.db");
    fs::copy(&origin.path, &peer_path).unwrap();
    let peer = DbWorker::open_with_raw_key(&peer_path, duplicate(&origin.dek)).unwrap();

    // Armed, so the origin's commands wait in the outbox with their metadata.
    origin.worker.initialize_base_image(0).unwrap();
    let id = origin
        .worker
        .attach_document(
            PDF,
            Some("application/pdf"),
            Some("a.pdf"),
            "transaction",
            transaction,
        )
        .unwrap();
    let local = origin.worker.read_local_commands().unwrap();
    assert_eq!(local.len(), 2, "a Create and a Link");

    // The peer receives the artifact first (the closure delivers it ahead of the Create).
    let (service, key) = (FakeService::default(), key_of(1, 0));
    let published = publish_attachment(
        &service,
        &key,
        0x51,
        *id.as_uuid().as_bytes(),
        PDF,
        "application/pdf",
    );
    let artifact = opened(&service, &key, &published);
    peer.materialize_attachment(1, &published.hash, &artifact)
        .unwrap();

    let staged_fields = |worker: &DbWorker| -> i64 {
        worker
            .read_connection()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM sync_artifacts WHERE staged_storage_id IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(
        staged_fields(&peer),
        1,
        "the materialized artifact is staged"
    );

    for command in &local {
        let logged: Vec<u8> = origin
            .conn()
            .query_row(
                "SELECT write_set_hash FROM operation_log WHERE command_id = ?1",
                [command.meta.command_id],
                |r| r.get(0),
            )
            .unwrap();
        peer.dispatch(command.meta.clone(), command.cmd.clone())
            .unwrap();
        assert_eq!(
            peer.last_write_set().unwrap().hash.to_vec(),
            logged,
            "the peer's write set is the origin's"
        );
    }
    assert_eq!(peer.read_attachment_bytes(id).unwrap(), PDF);
    assert_eq!(
        staged_fields(&peer),
        0,
        "the Create consumed the peer's staged fields: they live in the attachments row now"
    );
    let key_material = |worker: &DbWorker| -> (String, Vec<u8>) {
        worker
            .read_connection()
            .unwrap()
            .query_row(
                "SELECT storage_id, wrapped_content_key FROM attachments",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    };
    assert_ne!(
        key_material(&origin.worker).1,
        key_material(&peer).1,
        "each device wraps the content key under its own DEK"
    );
}

/// A push can follow the removal of a document whose attach was never pushed: the log still carries
/// the Create, so the artifact is produced from the retained staging, which names the blob the
/// removal kept (ADR 0074 Addendum L).
#[test]
fn a_producer_seals_the_artifact_of_an_attach_whose_document_was_removed_before_its_push() {
    let vault = Vault::new();
    let transaction = plant_transaction(&vault.worker);
    vault.worker.initialize_base_image(0).unwrap();
    let id = vault
        .worker
        .attach_document(
            PDF,
            Some("application/pdf"),
            None,
            "transaction",
            transaction,
        )
        .unwrap();
    vault
        .worker
        .unlink_attachment(id, "transaction", transaction)
        .unwrap();
    assert_eq!(
        vault.count("SELECT COUNT(*) FROM attachments"),
        0,
        "the row is gone and only the staging remains"
    );

    let (service, key) = (FakeService::default(), key_of(1, 0));
    vault
        .worker
        .produce_attachment_artifact(&service, &key, id.as_uuid().as_bytes())
        .expect("the retained staging is the producer's source");
    assert_eq!(
        vault.count("SELECT COUNT(*) FROM sync_artifacts WHERE kind = 1"),
        1,
        "the artifact is recorded under its mapping"
    );
}

/// A capture that fails after it took the applied staging puts the rows back: the old base is still
/// the rollback target and still needs them.
#[test]
fn a_failed_capture_puts_the_applied_staging_back() {
    let vault = Vault::new();
    let transaction = plant_transaction(&vault.worker);
    vault.worker.initialize_base_image(0).unwrap();
    vault
        .worker
        .attach_document(PDF, None, None, "transaction", transaction)
        .unwrap();
    assert_eq!(vault.staging(), vec![1]);
    vault.conn().execute("DELETE FROM sync_outbox", []).unwrap();

    // The capture's temporary copy cannot be written: a directory stands where the file goes. The
    // refusal comes after the staging was taken and before the copy.
    let temp = db_worker::base_image::base_image_temp_path(&vault.path);
    fs::create_dir_all(&temp).unwrap();
    assert!(
        vault.worker.advance_base_image(1).is_err(),
        "the capture fails"
    );
    assert_eq!(
        vault.staging(),
        vec![1],
        "the old base still needs the rows, so they are back"
    );

    // Once the obstacle is gone the same capture succeeds and clears them for good.
    fs::remove_dir_all(&temp).unwrap();
    vault.worker.advance_base_image(1).unwrap();
    assert!(vault.staging().is_empty());
}

/// A staging whose Create was never issued (a crash between the import's two steps) names a blob no
/// row will ever claim; the unlock sweep deletes it, and leaves one that a row names.
#[test]
fn the_sweep_deletes_a_staging_no_create_ever_claimed_and_keeps_an_applied_one() {
    let vault = Vault::new();
    let transaction = plant_transaction(&vault.worker);
    vault.worker.initialize_base_image(0).unwrap();
    vault
        .worker
        .attach_document(PDF, None, None, "transaction", transaction)
        .unwrap();
    vault
        .conn()
        .execute(
            "INSERT INTO attachment_staging
               (attachment_id, storage_id, wrapped_content_key, content_key_nonce, content_nonce,
                content_alg, plaintext_size, mime_type, create_applied)
             SELECT randomblob(16), storage_id, wrapped_content_key, content_key_nonce,
                    content_nonce, content_alg, plaintext_size, mime_type, 0
               FROM attachment_staging",
            [],
        )
        .unwrap();
    let mut before = vault.staging();
    before.sort_unstable();
    assert_eq!(before, vec![0, 1], "an orphan and an applied row");

    vault.worker.sweep_orphan_blobs().unwrap();
    assert_eq!(
        vault.staging(),
        vec![1],
        "the orphan went, the applied row stays"
    );
}

/// An import whose Create fails to apply names nothing: its staging goes and so does the blob it
/// pinned, so the next import of the same bytes starts clean.
#[test]
fn an_import_whose_create_fails_leaves_no_staging_and_no_blob() {
    let vault = Vault::new();
    vault
        .conn()
        .execute_batch(
            "CREATE TRIGGER refuse_attachments BEFORE INSERT ON attachments
             BEGIN SELECT RAISE(ABORT, 'refused for the test'); END;",
        )
        .unwrap();
    let result = vault.worker.import_attachment(PDF, None, None);
    assert!(result.is_err(), "the Create did not apply");
    assert_eq!(vault.count("SELECT COUNT(*) FROM attachments"), 0);
    assert!(
        vault.staging().is_empty(),
        "nothing names the staging the import wrote"
    );
    assert_eq!(vault.blob_count(), 0, "and nothing names the blob");
}

/// Bytes whose blob only the base image names are stored again under the base image's row: the new
/// attachment reuses its key material and the file is never overwritten under a new key, so a
/// rollback to the base stays readable.
#[test]
fn an_import_of_bytes_only_the_base_image_names_reuses_its_key_material() {
    let vault = Vault::new();
    let transaction = plant_transaction(&vault.worker);
    let first = vault.worker.import_attachment(PDF, None, None).unwrap();
    vault
        .worker
        .link_attachment(first, "transaction", transaction)
        .unwrap();
    let wrapped = |vault: &Vault| -> Vec<u8> {
        vault
            .conn()
            .query_row("SELECT wrapped_content_key FROM attachments", [], |r| {
                r.get(0)
            })
            .unwrap()
    };
    let original = wrapped(&vault);
    vault.worker.initialize_base_image(0).unwrap();
    vault
        .worker
        .unlink_attachment(first, "transaction", transaction)
        .unwrap();
    assert_eq!(vault.count("SELECT COUNT(*) FROM attachments"), 0);
    assert_eq!(vault.blob_count(), 1, "the base image still names the blob");

    let second = vault.worker.import_attachment(PDF, None, None).unwrap();
    assert_ne!(first.as_uuid(), second.as_uuid());
    assert_eq!(
        wrapped(&vault),
        original,
        "the base image's row is the holder: its key material, not a new one"
    );
    assert_eq!(vault.worker.read_attachment_bytes(second).unwrap(), PDF);
}

/// Where a vault keeps the staging of an applied Create is decided by what can still use it: an armed
/// vault (a `sync_base` row) or a genesis that is persisted and not terminal. A vault with neither, or
/// whose genesis ended without arming, deletes it at apply.
#[test]
fn the_staging_is_kept_while_a_genesis_is_live_and_deleted_otherwise() {
    for (state, kept) in [
        (None, false),
        (Some("Persisted"), true),
        (Some("Installed"), true),
        (Some("Published"), true),
        (Some("VaultKnown"), false),
        (Some("GenesisResumeLost"), false),
    ] {
        let vault = Vault::new();
        if let Some(state) = state {
            insert_genesis(&vault, state);
        }
        let transaction = plant_transaction(&vault.worker);
        vault
            .worker
            .attach_document(PDF, None, None, "transaction", transaction)
            .unwrap();
        assert_eq!(
            vault.staging(),
            if kept { vec![1] } else { vec![] },
            "genesis state {state:?}"
        );
        assert_eq!(vault.count("SELECT COUNT(*) FROM attachments"), 1);
    }
}

/// A genesis that ends without the vault arming (the service already knows the vault, or holds a
/// snapshot this device can no longer send) leaves nothing that can replay a Create or seal its
/// artifact: the staging kept for the gap goes with the state, in the same transaction.
#[test]
fn a_genesis_that_ends_terminal_clears_the_staging_it_kept() {
    for terminal in [
        sync_genesis::GenesisState::VaultKnown,
        sync_genesis::GenesisState::GenesisResumeLost,
    ] {
        let vault = Vault::new();
        insert_genesis(&vault, "Installed");
        let transaction = plant_transaction(&vault.worker);
        vault
            .worker
            .attach_document(PDF, None, None, "transaction", transaction)
            .unwrap();
        assert_eq!(vault.staging(), vec![1], "kept under a live genesis");

        vault
            .worker
            .write_sync_state(|tx| sync_genesis::advance(tx, terminal, "2026-12-07T00:00:00Z"))
            .unwrap();
        assert!(vault.staging().is_empty(), "{terminal:?} clears the rows");
        assert_eq!(
            vault.count("SELECT COUNT(*) FROM attachments"),
            1,
            "the attachment row itself is untouched"
        );
    }
}

/// A `sync_genesis` row in `state`, with records the staging rule never reads.
fn insert_genesis(vault: &Vault, state: &str) {
    vault
        .conn()
        .execute(
            "INSERT INTO sync_genesis
               (singleton, vault_id, membership_record, epoch_record, state, persisted_at, updated_at)
             VALUES (1, randomblob(16), x'01', x'01', ?1, 'now', 'now')",
            [state],
        )
        .unwrap();
}
