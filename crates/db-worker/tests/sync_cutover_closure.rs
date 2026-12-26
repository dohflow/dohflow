//! Re-addressing the live closure for a key-changing epoch (`db_worker::sync_cutover_closure`,
//! personal-cfo-1cltt.6, C3): every live artifact is re-addressed from its epoch-`e` id and re-sealed
//! under a fresh `K_{e+1}`, from the local copy when it is the published object and from the service
//! otherwise; an artifact neither holds is a typed refusal that names it before anything is sealed;
//! one attempt's rows are keyed by its key's commitment, promoted on install, and never collide with
//! the next attempt's.

#![allow(dead_code)]

#[path = "support/artifacts.rs"]
mod artifacts;
mod common;

use artifacts::{key_of, opened, publish_attachment, publish_batch, FakeService};
use db_worker::sync_artifacts::{
    create_attachment_from_staged, lookup, record, ArtifactKind as MappedKind, Descriptor, Mapping,
    Origin,
};
use db_worker::sync_cutover_closure::{
    attempt_rows, lookup_attempt_row, CutoverClosureError, LostArtifact,
};
use db_worker::sync_live_closure::{entries, LiveEntry};
use db_worker::sync_materialize::BatchPartRef;
use db_worker::DbWorker;
use sync_core::artifact::{ArtifactId, MAX_ARTIFACT_CONTAINER};
use sync_core::artifact_closure::{LiveClosure, LogicalRef};
use sync_core::artifact_transport::ArtifactTransport;
use sync_core::source_batch::{BatchRow, RecordRow, RunRow, SourceBatch};
use vault_crypto::sync_artifact::{open_artifact, readdress_id};

const PDF: &[u8] = b"%PDF-1.4\nthe first attachment\n%%EOF\n";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\nthe second attachment";
const BATCH: [u8; 16] = [0xb1; 16];

struct Vault {
    _dir: tempfile::TempDir,
    worker: DbWorker,
}

impl Vault {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let worker = DbWorker::open_with_raw_key(
            dir.path().join("vault.db"),
            vault_crypto::generate_dek().unwrap(),
        )
        .unwrap();
        Self { _dir: dir, worker }
    }

    fn attach(&self, bytes: &[u8]) -> [u8; 16] {
        let id = self
            .worker
            .import_attachment(bytes, Some("application/pdf"), None)
            .unwrap();
        *id.as_uuid().as_bytes()
    }

    fn put_batch(&self, batch: &SourceBatch) {
        let conn = self.worker.read_connection().unwrap();
        let b = &batch.batch;
        conn.execute(
            "INSERT INTO source_batches (id, source_type, source_name, file_fingerprint,
                 parser_version, summary_json, imported_at, created_at, updated_at,
                 connector_connection_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?9)",
            rusqlite::params![
                b.id.as_slice(),
                b.source_type,
                b.source_name,
                b.file_fingerprint,
                b.parser_version,
                b.summary_json,
                b.imported_at,
                b.created_at,
                b.connector_connection_id.as_ref().map(|c| c.as_slice()),
            ],
        )
        .unwrap();
        for r in &batch.runs {
            conn.execute(
                "INSERT INTO parser_runs (id, source_batch_id, parser_name, parser_version,
                     bytes_in, records_out, status, limit_hit, started_at, finished_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                rusqlite::params![
                    r.id.as_slice(),
                    r.source_batch_id.as_slice(),
                    r.parser_name,
                    r.parser_version,
                    r.bytes_in,
                    r.records_out,
                    r.status,
                    r.limit_hit,
                    r.started_at,
                    r.finished_at,
                ],
            )
            .unwrap();
        }
        for r in &batch.records {
            conn.execute(
                "INSERT INTO source_records (id, source_batch_id, external_id, source_hash,
                     normalized_json, parse_confidence_bps, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                rusqlite::params![
                    r.id.as_slice(),
                    r.source_batch_id.as_slice(),
                    r.external_id,
                    r.source_hash,
                    r.normalized_json,
                    r.parse_confidence_bps,
                    r.created_at,
                ],
            )
            .unwrap();
        }
    }

    /// The epoch-1 live closure these entries make: what a snapshot at the head carries.
    fn seed(&self, live: &[LiveEntry]) {
        self.worker.seed_live_closure(1, live).unwrap();
    }

    fn mapping_rows(&self, epoch: u64) -> i64 {
        self.worker
            .read_connection()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM sync_artifacts WHERE key_epoch = ?1",
                [i64::try_from(epoch).unwrap()],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn staged_rows(&self) -> i64 {
        self.worker
            .read_connection()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM sync_cutover_artifacts", [], |r| {
                r.get(0)
            })
            .unwrap()
    }
}

fn small_batch() -> SourceBatch {
    SourceBatch {
        batch: BatchRow {
            id: BATCH,
            source_type: "csv".to_owned(),
            source_name: Some("statement.csv".to_owned()),
            file_fingerprint: Some("fp".to_owned()),
            parser_version: Some("1".to_owned()),
            summary_json: Some("{}".to_owned()),
            imported_at: Some("2026-11-01T00:00:00Z".to_owned()),
            created_at: "2026-11-01T00:00:00Z".to_owned(),
            connector_connection_id: None,
        },
        runs: vec![RunRow {
            id: [0xc1; 16],
            source_batch_id: BATCH,
            parser_name: "csv".to_owned(),
            parser_version: "1".to_owned(),
            bytes_in: 10,
            records_out: 2,
            status: "ok".to_owned(),
            limit_hit: None,
            started_at: "2026-11-01T00:00:00Z".to_owned(),
            finished_at: None,
        }],
        records: (1..=2_u8)
            .map(|n| RecordRow {
                id: [n; 16],
                source_batch_id: BATCH,
                external_id: Some(format!("ext-{n}")),
                source_hash: format!("hash-{n}"),
                normalized_json: format!("{{\"n\":{n}}}"),
                parse_confidence_bps: Some(9000),
                created_at: "2026-11-01T00:00:00Z".to_owned(),
            })
            .collect(),
    }
}

/// Produce the vault's attachment at epoch 1 and seed the live closure with it.
fn produced_attachment(
    vault: &Vault,
    service: &FakeService,
    bytes: &[u8],
) -> ([u8; 16], LiveEntry) {
    let id = vault.attach(bytes);
    let produced = vault
        .worker
        .produce_attachment_artifact(service, &key_of(1, 1), &id)
        .unwrap();
    (
        id,
        LiveEntry {
            id: produced.id,
            ciphertext_sha256: produced.ciphertext_sha256,
            logical: LogicalRef::Attachment(id),
        },
    )
}

fn open_at_two(
    service: &FakeService,
    key: &vault_crypto::sync_envelope::EpochKey,
    id: &ArtifactId,
) -> Vec<u8> {
    let container = service.get(&artifacts::VAULT, 2, id).unwrap();
    open_artifact(key, id, &container, MAX_ARTIFACT_CONTAINER)
        .unwrap()
        .plaintext()
        .blob
        .to_vec()
}

#[test]
fn a_local_copy_that_is_the_published_object_is_re_addressed_without_a_fetch() {
    let vault = Vault::new();
    let service = FakeService::default();
    let (_, first) = produced_attachment(&vault, &service, PDF);
    let (_, second) = produced_attachment(&vault, &service, PNG);
    vault.seed(&[first, second]);
    let old = key_of(1, 1);
    let new = key_of(2, 0x40);
    let fetches = service.gets.get();

    let closure = vault
        .worker
        .readdress_closure(&service, &old, &new)
        .unwrap();

    assert_eq!(service.gets.get(), fetches, "nothing was fetched");
    assert_eq!(closure.len(), 2);
    assert!(closure
        .windows(2)
        .all(|w| w[0].id.as_bytes() < w[1].id.as_bytes()));
    let mut expected = vec![
        readdress_id(&new, &first.id),
        readdress_id(&new, &second.id),
    ];
    expected.sort_by_key(|id| *id.as_bytes());
    assert_eq!(closure.iter().map(|e| e.id).collect::<Vec<_>>(), expected);
    // Each object opens under K_{e+1} at its new address, with the bytes that were attached.
    let blobs: Vec<Vec<u8>> = closure
        .iter()
        .map(|entry| open_at_two(&service, &new, &entry.id))
        .collect();
    assert!(blobs.contains(&PDF.to_vec()) && blobs.contains(&PNG.to_vec()));
    for entry in &closure {
        assert_eq!(entry.ciphertext_sha256, service.bound_hash(2, &entry.id));
    }
    // The attempt's rows are under its key's commitment, with a receipt; sync_artifacts is untouched.
    let commitment = new.commitment();
    let rows = attempt_rows(&vault.worker.read_connection().unwrap(), &commitment).unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.receipt_at.is_some()));
    assert_eq!(
        vault.mapping_rows(2),
        0,
        "nothing is promoted before the install"
    );
}

#[test]
fn an_artifact_the_device_does_not_hold_is_fetched_re_opened_and_re_sealed() {
    let vault = Vault::new();
    let service = FakeService::default();
    let old = key_of(1, 1);
    // A peer's attachment: the vault holds no row for it, only the live closure names it.
    let id = [0x77; 16];
    let published = publish_attachment(&service, &old, 0x31, id, PDF, "application/pdf");
    vault.seed(&[LiveEntry {
        id: published.id,
        ciphertext_sha256: published.hash,
        logical: LogicalRef::Attachment(id),
    }]);
    let new = key_of(2, 0x40);

    let closure = vault
        .worker
        .readdress_closure(&service, &old, &new)
        .unwrap();

    assert!(service.gets.get() > 0, "the epoch-e object was fetched");
    assert_eq!(closure.len(), 1);
    assert_eq!(closure[0].id, readdress_id(&new, &published.id));
    assert_eq!(open_at_two(&service, &new, &closure[0].id), PDF);
}

#[test]
fn a_local_copy_that_is_not_the_published_object_is_never_used() {
    let vault = Vault::new();
    let service = FakeService::default();
    let old = key_of(1, 1);
    // The vault holds an attachment under this id, but the service's object at the address was
    // published from other bytes: the local copy does not seal to the bound hash.
    let id = vault.attach(PDF);
    let published = publish_attachment(&service, &old, 0x32, id, PNG, "application/pdf");
    vault.seed(&[LiveEntry {
        id: published.id,
        ciphertext_sha256: published.hash,
        logical: LogicalRef::Attachment(id),
    }]);
    let new = key_of(2, 0x40);

    let closure = vault
        .worker
        .readdress_closure(&service, &old, &new)
        .unwrap();

    assert!(service.gets.get() > 0);
    assert_eq!(
        open_at_two(&service, &new, &closure[0].id),
        PNG,
        "the published bytes, not this device's"
    );
}

#[test]
fn a_batch_part_is_re_addressed_from_the_local_rows_and_from_the_service() {
    let vault = Vault::new();
    let service = FakeService::default();
    let old = key_of(1, 1);
    let batch = small_batch();
    vault.put_batch(&batch);
    let parts = vault
        .worker
        .produce_batch_artifacts(&service, &old, &BATCH)
        .unwrap();
    let live: Vec<LiveEntry> = parts
        .iter()
        .map(|p| LiveEntry {
            id: p.id,
            ciphertext_sha256: p.ciphertext_sha256,
            logical: LogicalRef::Batch(BATCH),
        })
        .collect();
    vault.seed(&live);
    let new = key_of(2, 0x40);
    let fetches = service.gets.get();

    let closure = vault
        .worker
        .readdress_closure(&service, &old, &new)
        .unwrap();

    assert_eq!(
        service.gets.get(),
        fetches,
        "the local rows are the published part"
    );
    assert_eq!(closure.len(), parts.len());
    let rows = attempt_rows(&vault.worker.read_connection().unwrap(), &new.commitment()).unwrap();
    assert!(rows
        .iter()
        .all(|row| matches!(row.kind, MappedKind::BatchPart { .. }) && row.logical_id == BATCH));

    // The same batch published by a peer that this vault does not hold is fetched.
    let other_vault = Vault::new();
    let peer = FakeService::default();
    let published = publish_batch(&peer, &old, 0x50, &batch);
    other_vault.seed(
        &published
            .iter()
            .map(|p| LiveEntry {
                id: p.id,
                ciphertext_sha256: p.hash,
                logical: LogicalRef::Batch(BATCH),
            })
            .collect::<Vec<_>>(),
    );
    let fetched = other_vault
        .worker
        .readdress_closure(&peer, &old, &new)
        .unwrap();
    assert_eq!(fetched.len(), published.len());
    assert!(peer.gets.get() > 0);
}

#[test]
fn an_artifact_gone_from_the_service_and_from_the_device_is_named_before_anything_is_put() {
    let vault = Vault::new();
    let service = FakeService::default();
    let (_, kept) = produced_attachment(&vault, &service, PDF);
    let old = key_of(1, 1);
    let lost_id = [0x78; 16];
    let lost = publish_attachment(&service, &old, 0x33, lost_id, PNG, "image/png");
    service.lose(1, &lost.id);
    vault.seed(&[
        kept,
        LiveEntry {
            id: lost.id,
            ciphertext_sha256: lost.hash,
            logical: LogicalRef::Attachment(lost_id),
        },
    ]);
    let new = key_of(2, 0x40);

    let error = vault
        .worker
        .readdress_closure(&service, &old, &new)
        .unwrap_err();

    match error {
        CutoverClosureError::CutoverArtifactsLost(named) => assert_eq!(
            named,
            vec![LostArtifact {
                artifact_id: lost.id,
                logical: LogicalRef::Attachment(lost_id),
            }],
            "only the artifact neither holds"
        ),
        other => panic!("{other:?}"),
    }
    assert_eq!(vault.staged_rows(), 0, "nothing was sealed or recorded");
    assert!(
        service
            .get(&artifacts::VAULT, 2, &readdress_id(&new, &kept.id))
            .is_err(),
        "nothing was put at the new epoch, not even the artifact that could be"
    );
}

#[test]
fn a_service_that_does_not_deliver_is_a_fault_to_retry_and_judges_nothing_lost() {
    let vault = Vault::new();
    let service = FakeService::default();
    let old = key_of(1, 1);
    let published = publish_attachment(&service, &old, 0x34, [0x79; 16], PDF, "application/pdf");
    service.corrupt(1, &published.id);
    vault.seed(&[LiveEntry {
        id: published.id,
        ciphertext_sha256: published.hash,
        logical: LogicalRef::Attachment([0x79; 16]),
    }]);

    let error = vault
        .worker
        .readdress_closure(&service, &old, &key_of(2, 0x40))
        .unwrap_err();

    assert!(
        matches!(error, CutoverClosureError::ArtifactMissing(id) if id == published.id),
        "{error:?}"
    );
}

#[test]
fn a_retry_with_the_same_key_is_an_exact_retry() {
    let vault = Vault::new();
    let service = FakeService::default();
    let (_, entry) = produced_attachment(&vault, &service, PDF);
    vault.seed(&[entry]);
    let old = key_of(1, 1);
    let new = key_of(2, 0x40);

    let first = vault
        .worker
        .readdress_closure(&service, &old, &new)
        .unwrap();
    let again = vault
        .worker
        .readdress_closure(&service, &old, &new)
        .unwrap();

    assert_eq!(first, again);
    assert_eq!(vault.staged_rows(), 1, "one row, not two");
}

#[test]
fn an_abandoned_attempt_and_the_retry_do_not_collide_and_the_retry_discards_the_first() {
    let vault = Vault::new();
    let service = FakeService::default();
    let (_, entry) = produced_attachment(&vault, &service, PDF);
    vault.seed(&[entry]);
    let old = key_of(1, 1);
    let first_key = key_of(2, 0x40);
    let retry_key = key_of(2, 0x60);
    assert_ne!(first_key.commitment(), retry_key.commitment());

    let first = vault
        .worker
        .readdress_closure(&service, &old, &first_key)
        .unwrap();
    let retry = vault
        .worker
        .readdress_closure(&service, &old, &retry_key)
        .unwrap();

    assert_ne!(
        first[0].id, retry[0].id,
        "a fresh key gives fresh addresses"
    );
    assert_eq!(
        vault.staged_rows(),
        2,
        "both attempts' rows coexist by commitment"
    );
    let attempts = vault.worker.cutover_attempts().unwrap();
    assert_eq!(attempts.len(), 2);

    // The retry starts: every earlier attempt is superseded.
    let removed = vault
        .worker
        .discard_cutover_attempts_except(2, &retry_key.commitment())
        .unwrap();
    assert_eq!(removed, 1);
    let conn = vault.worker.read_connection().unwrap();
    assert!(
        lookup_attempt_row(&conn, &first_key.commitment(), &first[0].id)
            .unwrap()
            .is_none()
    );
    assert!(
        lookup_attempt_row(&conn, &retry_key.commitment(), &retry[0].id)
            .unwrap()
            .is_some()
    );
}

#[test]
fn promoting_an_attempt_moves_its_rows_and_rebuilds_the_live_closure_in_one_step() {
    let vault = Vault::new();
    let service = FakeService::default();
    let (_, entry) = produced_attachment(&vault, &service, PDF);
    vault.seed(&[entry]);
    let old = key_of(1, 1);
    let new = key_of(2, 0x40);
    let other = key_of(2, 0x60);
    let closure = vault
        .worker
        .readdress_closure(&service, &old, &new)
        .unwrap();
    vault
        .worker
        .readdress_closure(&service, &old, &other)
        .unwrap();

    let moved = vault
        .worker
        .promote_cutover_attempt(&new.commitment(), 2)
        .unwrap();

    assert_eq!(moved, 1);
    assert_eq!(vault.mapping_rows(2), 1);
    let conn = vault.worker.read_connection().unwrap();
    let stored = lookup(&conn, 2, closure[0].id.as_bytes()).unwrap().unwrap();
    assert_eq!(
        stored.mapping.ciphertext_sha256,
        closure[0].ciphertext_sha256
    );
    assert!(stored.descriptor.is_some() && stored.receipt_at.is_some());
    assert_eq!(entries(&conn, 2).unwrap(), closure);
    assert!(
        entries(&conn, 1).unwrap().is_empty(),
        "no other epoch's row remains"
    );
    assert_eq!(
        lookup_attempt_row(&conn, &new.commitment(), &closure[0].id).unwrap(),
        None,
        "the promoted rows left the attempt table"
    );
    assert_eq!(
        vault.staged_rows(),
        1,
        "the other attempt's rows are not touched by a promotion"
    );
}

/// A second promotion of a consumed attempt (two settlements that both enumerated it, then both
/// promote) finds no row and must not rebuild the live closure from nothing.
#[test]
fn a_second_promotion_of_a_consumed_attempt_changes_nothing() {
    let vault = Vault::new();
    let service = FakeService::default();
    let (_, entry) = produced_attachment(&vault, &service, PDF);
    vault.seed(&[entry]);
    let old = key_of(1, 1);
    let new = key_of(2, 0x40);
    let closure = vault
        .worker
        .readdress_closure(&service, &old, &new)
        .unwrap();
    vault
        .worker
        .promote_cutover_attempt(&new.commitment(), 2)
        .unwrap();

    let moved = vault
        .worker
        .promote_cutover_attempt(&new.commitment(), 2)
        .unwrap();

    assert_eq!(moved, 0);
    let conn = vault.worker.read_connection().unwrap();
    assert_eq!(entries(&conn, 2).unwrap(), closure);
    assert_eq!(vault.mapping_rows(2), 1);
}

#[test]
fn a_pending_outbox_row_does_not_block_the_promotion() {
    let vault = Vault::new();
    let service = FakeService::default();
    let (_, entry) = produced_attachment(&vault, &service, PDF);
    vault.seed(&[entry]);
    let old = key_of(1, 1);
    let new = key_of(2, 0x40);
    let closure = vault
        .worker
        .readdress_closure(&service, &old, &new)
        .unwrap();
    // A stuck local command: a row in the outbox (AC7: it never blocks a revocation).
    vault
        .worker
        .read_connection()
        .unwrap()
        .execute(
            "INSERT INTO sync_outbox (command_id, op_seq, state, write_set_keys, created_at)
             VALUES (?1, 1, 'Pending', x'00', '2026-12-05T00:00:00Z')",
            [[0x99_u8; 16].as_slice()],
        )
        .unwrap();

    vault
        .worker
        .promote_cutover_attempt(&new.commitment(), 2)
        .unwrap();

    let conn = vault.worker.read_connection().unwrap();
    assert_eq!(entries(&conn, 2).unwrap(), closure);
    let pending: i64 = conn
        .query_row("SELECT COUNT(*) FROM sync_outbox", [], |r| r.get(0))
        .unwrap();
    assert_eq!(pending, 1, "the outbox is untouched");
}

#[test]
fn a_promotion_that_conflicts_changes_nothing() {
    let vault = Vault::new();
    let service = FakeService::default();
    let (_, entry) = produced_attachment(&vault, &service, PDF);
    vault.seed(&[entry]);
    let old = key_of(1, 1);
    let new = key_of(2, 0x40);
    let closure = vault
        .worker
        .readdress_closure(&service, &old, &new)
        .unwrap();
    vault
        .worker
        .read_connection()
        .unwrap()
        .execute(
            "INSERT INTO sync_artifacts (key_epoch, sync_artifact_id, ciphertext_sha256, kind, logical_id)
             VALUES (2, ?1, ?2, 1, ?3)",
            rusqlite::params![
                closure[0].id.as_bytes().as_slice(),
                [0_u8; 32].as_slice(),
                [1_u8; 16].as_slice()
            ],
        )
        .unwrap();

    let error = vault
        .worker
        .promote_cutover_attempt(&new.commitment(), 2)
        .unwrap_err();

    assert!(
        matches!(error, CutoverClosureError::Mapping(_)),
        "{error:?}"
    );
    assert_eq!(vault.staged_rows(), 1, "the attempt's rows are still there");
    assert_eq!(
        entries(&vault.worker.read_connection().unwrap(), 1)
            .unwrap()
            .len(),
        1,
        "the live closure is untouched"
    );
}

#[test]
fn keys_that_are_not_consecutive_epochs_are_refused() {
    let vault = Vault::new();
    let service = FakeService::default();
    let error = vault
        .worker
        .readdress_closure(&service, &key_of(1, 1), &key_of(3, 0x40))
        .unwrap_err();
    assert!(matches!(error, CutoverClosureError::NotTheNextEpoch));
}

// ---- the local copy is judged by digest, never by sealing it under K_e (H1, C.9) ------------------------

/// The metadata the epoch-2 object carries, opened under `K_{e+1}`.
fn metadata_at_two(
    service: &FakeService,
    key: &vault_crypto::sync_envelope::EpochKey,
    id: &ArtifactId,
) -> String {
    let container = service.get(&artifacts::VAULT, 2, id).unwrap();
    String::from_utf8(
        open_artifact(key, id, &container, MAX_ARTIFACT_CONTAINER)
            .unwrap()
            .plaintext()
            .logical_metadata
            .to_vec(),
    )
    .unwrap()
}

/// Receive a peer's attachment at epoch 1 as a receiver does: fetch, open, materialize, and let the
/// attach command's apply create the row. Returns the live entry for it.
fn received_attachment(
    vault: &Vault,
    service: &FakeService,
    address: u8,
    attachment: [u8; 16],
    bytes: &[u8],
) -> LiveEntry {
    let old = key_of(1, 1);
    let published =
        publish_attachment(service, &old, address, attachment, bytes, "application/pdf");
    vault
        .worker
        .materialize_attachment(1, &published.hash, &opened(service, &old, &published))
        .unwrap();
    create_attachment_from_staged(
        &vault.worker.read_connection().unwrap(),
        1,
        published.id.as_bytes(),
        core_ledger::AttachmentId::from_uuid(uuid::Uuid::from_bytes(attachment)),
        Some("one.pdf"),
        "2026-11-08T00:00:00Z",
    )
    .unwrap();
    LiveEntry {
        id: published.id,
        ciphertext_sha256: published.hash,
        logical: LogicalRef::Attachment(attachment),
    }
}

/// A batch of more than one part: eight records of about 600 KB each pass the 4 MiB part bound.
fn two_part_batch() -> SourceBatch {
    let mut batch = small_batch();
    batch.records = (1..=8_u8)
        .map(|n| RecordRow {
            id: [n; 16],
            source_batch_id: BATCH,
            external_id: Some(format!("ext-{n}")),
            source_hash: format!("hash-{n}"),
            normalized_json: format!("{{\"pad\":\"{}\"}}", "x".repeat(600_000)),
            parse_confidence_bps: Some(9000),
            created_at: "2026-11-01T00:00:00Z".to_owned(),
        })
        .collect();
    batch
}

/// R5 (a): a receiver's attachment whose MIME type was later edited (a replicated update) and whose
/// epoch-e object the service no longer holds is NOT offered as lost, and its re-sealed object carries
/// the metadata it was published with, not the edit.
#[test]
fn a_received_attachment_with_an_edited_mime_type_is_not_lost_and_keeps_its_published_metadata() {
    let vault = Vault::new();
    let service = FakeService::default();
    let attachment = [0x71; 16];
    let entry = received_attachment(&vault, &service, 0x35, attachment, PDF);
    vault
        .worker
        .read_connection()
        .unwrap()
        .execute(
            "UPDATE attachments SET mime_type = 'image/png' WHERE id = ?1",
            [attachment.as_slice()],
        )
        .unwrap();
    service.lose(1, &entry.id);
    vault.seed(&[entry]);
    let new = key_of(2, 0x40);
    let fetches = service.gets.get();

    let closure = vault
        .worker
        .readdress_closure(&service, &key_of(1, 1), &new)
        .unwrap();

    assert_eq!(service.gets.get(), fetches, "the local copy was used");
    assert_eq!(open_at_two(&service, &new, &closure[0].id), PDF);
    let metadata = metadata_at_two(&service, &new, &closure[0].id);
    assert!(
        metadata.contains("application/pdf") && !metadata.contains("image/png"),
        "the published metadata, never the edit: {metadata}"
    );
}

/// R5 (b): a multi-part batch held locally, with the service holding none of its parts, offers no
/// part as lost, and nothing is sealed or put under `K_e` while the copies are judged. The module
/// never names the seal function, which is the structural half of that guarantee: a seal under `K_e`
/// to test a copy is the keystream reuse the fixed-plaintext rule forbids.
#[test]
fn a_multi_part_batch_held_locally_is_matched_part_by_part_and_nothing_is_sealed_under_the_old_key()
{
    let vault = Vault::new();
    let service = FakeService::default();
    let old = key_of(1, 1);
    let batch = two_part_batch();
    let published = publish_batch(&service, &old, 0x50, &batch);
    assert!(published.len() >= 2, "the fixture is a multi-part batch");
    let opened_parts: Vec<_> = published
        .iter()
        .map(|p| opened(&service, &old, p))
        .collect();
    let refs: Vec<BatchPartRef> = published
        .iter()
        .zip(&opened_parts)
        .zip(batch.split().unwrap())
        .map(|((p, artifact), part)| BatchPartRef {
            artifact_id: *p.id.as_bytes(),
            ciphertext_sha256: p.hash,
            index: part.index,
            count: part.count,
            plaintext_sha256: artifact.plaintext_digest(),
            logical_metadata: artifact.plaintext().logical_metadata.to_vec(),
        })
        .collect();
    vault
        .worker
        .materialize_batch(1, &refs, &batch, &LiveClosure::new())
        .unwrap();
    for p in &published {
        service.lose(1, &p.id);
    }
    vault.seed(
        &published
            .iter()
            .map(|p| LiveEntry {
                id: p.id,
                ciphertext_sha256: p.hash,
                logical: LogicalRef::Batch(BATCH),
            })
            .collect::<Vec<_>>(),
    );
    let new = key_of(2, 0x40);
    let (fetches, puts) = (service.gets.get(), service.put_epochs.borrow().len());

    let closure = vault
        .worker
        .readdress_closure(&service, &old, &new)
        .unwrap();

    assert_eq!(closure.len(), published.len(), "no part is offered as lost");
    assert_eq!(service.gets.get(), fetches, "every part came from the rows");
    let new_puts = service.put_epochs.borrow()[puts..].to_vec();
    assert_eq!(new_puts, vec![2; published.len()], "only epoch-2 puts");
    let rows = attempt_rows(&vault.worker.read_connection().unwrap(), &new.commitment()).unwrap();
    let mut indexes: Vec<u32> = rows
        .iter()
        .map(|row| match row.kind {
            MappedKind::BatchPart { index, .. } => index,
            MappedKind::Attachment => panic!("a part"),
        })
        .collect();
    indexes.sort_unstable();
    assert_eq!(indexes, (0..published.len() as u32).collect::<Vec<_>>());
    assert!(
        !include_str!("../src/sync_cutover_closure.rs").contains("seal_artifact"),
        "the module never seals under K_e to test a copy"
    );
}

/// A produced attachment whose local bytes cannot be read: the key that wraps its content key is
/// overwritten, so reading fails and the copy is damaged.
fn damage_local_copy(vault: &Vault, attachment: [u8; 16]) {
    vault
        .worker
        .read_connection()
        .unwrap()
        .execute(
            "UPDATE attachments SET wrapped_content_key = zeroblob(length(wrapped_content_key))
              WHERE id = ?1",
            [attachment.as_slice()],
        )
        .unwrap();
}

/// R5 (c): a damaged local blob with the object still on the service is fetched, and the epoch-2
/// object is the published plaintext.
#[test]
fn a_damaged_local_blob_with_the_object_on_the_service_is_fetched() {
    let vault = Vault::new();
    let service = FakeService::default();
    let (id, entry) = produced_attachment(&vault, &service, PDF);
    damage_local_copy(&vault, id);
    vault.seed(&[entry]);
    let new = key_of(2, 0x40);
    let fetches = service.gets.get();

    let closure = vault
        .worker
        .readdress_closure(&service, &key_of(1, 1), &new)
        .unwrap();

    assert!(
        service.gets.get() > fetches,
        "the service's object was used"
    );
    assert_eq!(open_at_two(&service, &new, &closure[0].id), PDF);
}

/// R5 (d): a damaged local blob with the object gone from the service is offered as lost, which is
/// correct: the local copy is not the artifact.
#[test]
fn a_damaged_local_blob_with_the_object_gone_is_offered_as_lost() {
    let vault = Vault::new();
    let service = FakeService::default();
    let (id, entry) = produced_attachment(&vault, &service, PDF);
    damage_local_copy(&vault, id);
    service.lose(1, &entry.id);
    vault.seed(&[entry]);

    let error = vault
        .worker
        .readdress_closure(&service, &key_of(1, 1), &key_of(2, 0x40))
        .unwrap_err();

    assert!(
        matches!(&error, CutoverClosureError::CutoverArtifactsLost(named)
            if named.iter().map(|l| l.artifact_id).collect::<Vec<_>>() == vec![entry.id]),
        "{error:?}"
    );
}

/// Rewrite one column of the producer's row at (epoch 1, `entry`): the row exists, binds the
/// published hash and the blob reads, so only the rebuilt-plaintext check (d) can reject it.
fn rewrite_stored_descriptor(vault: &Vault, entry: &LiveEntry, set: &str) {
    let changed = vault
        .worker
        .read_connection()
        .unwrap()
        .execute(
            &format!(
                "UPDATE sync_artifacts SET {set} WHERE key_epoch = 1 AND sync_artifact_id = ?1"
            ),
            [entry.id.as_bytes().as_slice()],
        )
        .unwrap();
    assert_eq!(changed, 1, "the producer's row is there to rewrite");
}

/// R5 (d), judged at the last step: (a) the row exists, (b) it binds the published hash and (c) the
/// blob reads, but the plaintext rebuilt from the stored metadata is not the one the stored digest
/// names. The copy is no local copy: the service's object is fetched and re-addressed, and with the
/// object gone the artifact is offered as lost.
#[test]
fn a_local_copy_whose_rebuilt_plaintext_is_not_the_stored_digest_is_no_local_copy() {
    for set in [
        // The digest is not the one this blob and metadata rebuild to.
        "transport_plaintext_sha256 = zeroblob(32)",
        // The metadata is not the one the digest was taken over (a different, well-formed JSON).
        "logical_metadata = CAST('{\"mime_type\":\"text/plain\"}' AS BLOB)",
    ] {
        let vault = Vault::new();
        let service = FakeService::default();
        let (_, entry) = produced_attachment(&vault, &service, PDF);
        rewrite_stored_descriptor(&vault, &entry, set);
        vault.seed(&[entry]);
        let new = key_of(2, 0x40);
        let fetches = service.gets.get();

        let closure = vault
            .worker
            .readdress_closure(&service, &key_of(1, 1), &new)
            .unwrap();

        assert!(
            service.gets.get() > fetches,
            "{set}: the service's object was used, not the local copy"
        );
        assert_eq!(
            open_at_two(&service, &new, &closure[0].id),
            PDF,
            "{set}: epoch e+1 opens to the published plaintext"
        );

        // The same row with the object gone from the service is lost, not re-sealed from the copy.
        let vault = Vault::new();
        let service = FakeService::default();
        let (_, entry) = produced_attachment(&vault, &service, PDF);
        rewrite_stored_descriptor(&vault, &entry, set);
        service.lose(1, &entry.id);
        vault.seed(&[entry]);
        let error = vault
            .worker
            .readdress_closure(&service, &key_of(1, 1), &key_of(2, 0x40))
            .unwrap_err();
        assert!(
            matches!(&error, CutoverClosureError::CutoverArtifactsLost(named)
                if named.iter().map(|l| l.artifact_id).collect::<Vec<_>>() == vec![entry.id]),
            "{set}: {error:?}"
        );
        assert_eq!(vault.staged_rows(), 0, "{set}: nothing was sealed");
    }
}

/// The all-lost decision is made up front and names every lost artifact in one error: with an
/// artifact that could be re-addressed sorting before a lost one, nothing is sealed, recorded or
/// put at e+1, and the per-artifact path never gets to name just one.
#[test]
fn every_lost_artifact_is_named_in_one_error_before_any_available_one_is_sealed() {
    let vault = Vault::new();
    let service = FakeService::default();
    let old = key_of(1, 1);
    let mut lost = Vec::new();
    for (i, bytes) in [
        (0x41_u8, PNG),
        (0x42, b"%PDF-1.4\nthird\n%%EOF\n".as_slice()),
    ] {
        let id = [0x78 + i; 16];
        let published = publish_attachment(&service, &old, i, id, bytes, "image/png");
        service.lose(1, &published.id);
        lost.push(LiveEntry {
            id: published.id,
            ciphertext_sha256: published.hash,
            logical: LogicalRef::Attachment(id),
        });
    }
    let last_lost = lost.iter().map(|e| *e.id.as_bytes()).max().unwrap();
    // Available artifacts, until one sorts before a lost one: the closure is walked in id order, so
    // that one is sealed first unless the lost set is decided up front.
    let mut available = Vec::new();
    for n in 0..64_u8 {
        let (_, entry) = produced_attachment(&vault, &service, &[b'a', n, 1, 2, 3]);
        let before = *entry.id.as_bytes() < last_lost;
        available.push(entry);
        if before {
            break;
        }
    }
    assert!(
        available.iter().any(|e| *e.id.as_bytes() < last_lost),
        "an available artifact sorts before a lost one"
    );
    let mut live: Vec<LiveEntry> = available.clone();
    live.extend(lost.iter().cloned());
    vault.seed(&live);
    let new = key_of(2, 0x40);

    let error = vault
        .worker
        .readdress_closure(&service, &old, &new)
        .unwrap_err();

    match error {
        CutoverClosureError::CutoverArtifactsLost(mut named) => {
            named.sort_by_key(|l| *l.artifact_id.as_bytes());
            let mut expected: Vec<LostArtifact> = lost
                .iter()
                .map(|e| LostArtifact {
                    artifact_id: e.id,
                    logical: e.logical,
                })
                .collect();
            expected.sort_by_key(|l| *l.artifact_id.as_bytes());
            assert_eq!(named, expected, "every lost artifact, in one error");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(vault.staged_rows(), 0, "nothing was sealed or recorded");
    for entry in &available {
        assert!(
            service
                .get(&artifacts::VAULT, 2, &readdress_id(&new, &entry.id))
                .is_err(),
            "nothing was put at the new epoch"
        );
    }
}

/// R5 (e): a producer's row whose ciphertext hash is not the one the live closure binds (an id
/// someone else squatted) is no local copy, so the service's object is used and, if it is gone, the
/// artifact is offered as lost.
#[test]
fn a_producer_row_that_does_not_bind_the_published_hash_is_no_local_copy() {
    let vault = Vault::new();
    let service = FakeService::default();
    let (_, mut entry) = produced_attachment(&vault, &service, PDF);
    entry.ciphertext_sha256 = [0xee; 32];
    vault.seed(&[entry]);

    let error = vault
        .worker
        .readdress_closure(&service, &key_of(1, 1), &key_of(2, 0x40))
        .unwrap_err();

    // The service's object at the address is the producer's own, not the bound one: it does not
    // match the bound hash, so it is a fault to retry, never a local copy.
    assert!(
        matches!(error, CutoverClosureError::ArtifactMissing(id) if id == entry.id),
        "{error:?}"
    );
    service.lose(1, &entry.id);
    let error = vault
        .worker
        .readdress_closure(&service, &key_of(1, 1), &key_of(2, 0x41))
        .unwrap_err();
    assert!(matches!(
        error,
        CutoverClosureError::CutoverArtifactsLost(_)
    ));
}

/// H1-A: another object materialized at an address this device produced replaces the row's hash,
/// digest, metadata and origin together, so the row is `received` and pairs the squatter's hash with
/// the squatter's descriptor, never mine with theirs. The live closure binds MY published hash, so
/// the row is no local copy: the service's object (mine) is fetched and re-addressed, and when it is
/// gone the artifact is offered as lost, never re-sealed from the squatter's pair.
#[test]
fn an_object_squatting_a_produced_address_is_no_local_copy_and_the_fetch_serves_mine() {
    let vault = Vault::new();
    let service = FakeService::default();
    let (id, entry) = produced_attachment(&vault, &service, PDF);
    vault.seed(&[entry]);
    let squatter = Descriptor {
        transport_plaintext_sha256: [0x5a; 32],
        logical_metadata: br#"{"attachment_id":"squatter"}"#.to_vec(),
    };
    record(
        &vault.worker.read_connection().unwrap(),
        &Mapping {
            key_epoch: 1,
            artifact_id: *entry.id.as_bytes(),
            ciphertext_sha256: [0xee; 32],
            kind: MappedKind::Attachment,
            logical_id: id,
        },
        &squatter,
        None,
    )
    .unwrap();
    let row = lookup(
        &vault.worker.read_connection().unwrap(),
        1,
        entry.id.as_bytes(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(row.origin, Origin::Received);
    assert_eq!(row.descriptor.as_ref(), Some(&squatter));
    assert_eq!(row.mapping.ciphertext_sha256, [0xee; 32]);
    assert_eq!(row.receipt_at, None);

    let fetches = service.gets.get();
    let closure = vault
        .worker
        .readdress_closure(&service, &key_of(1, 1), &key_of(2, 0x40))
        .unwrap();
    assert_eq!(closure.len(), 1);
    assert!(
        service.gets.get() > fetches,
        "the service's object was fetched"
    );
    assert_eq!(
        open_at_two(&service, &key_of(2, 0x40), &closure[0].id),
        PDF.to_vec(),
        "what is re-addressed is my plaintext, not the squatter's"
    );

    // With the service's object gone and no local copy that is the published one, the artifact is
    // offered as lost.
    service.lose(1, &entry.id);
    let error = vault
        .worker
        .readdress_closure(&service, &key_of(1, 1), &key_of(2, 0x41))
        .unwrap_err();
    assert!(matches!(
        error,
        CutoverClosureError::CutoverArtifactsLost(_)
    ));
}

/// R5 (f): materializing writes the digest, the metadata and origin `received` in the mapping's own
/// transaction, for an attachment and for the parts of a batch; a producer's row is `produced`.
#[test]
fn materialization_records_the_digest_the_metadata_and_a_received_origin() {
    let vault = Vault::new();
    let service = FakeService::default();
    let old = key_of(1, 1);
    let published = publish_attachment(&service, &old, 0x36, [0x72; 16], PDF, "application/pdf");
    let artifact = opened(&service, &old, &published);
    vault
        .worker
        .materialize_attachment(1, &published.hash, &artifact)
        .unwrap();
    let stored = lookup(
        &vault.worker.read_connection().unwrap(),
        1,
        published.id.as_bytes(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(stored.origin, Origin::Received);
    let descriptor = stored.descriptor.expect("stored at materialization");
    assert_eq!(
        descriptor.transport_plaintext_sha256,
        artifact.plaintext_digest()
    );
    assert_eq!(
        descriptor.logical_metadata,
        artifact.plaintext().logical_metadata
    );

    let (_, produced) = produced_attachment(&vault, &service, PNG);
    let mine = lookup(
        &vault.worker.read_connection().unwrap(),
        1,
        produced.id.as_bytes(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(mine.origin, Origin::Produced);
}
