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

use artifacts::{key_of, publish_attachment, publish_batch, FakeService};
use db_worker::sync_artifacts::{lookup, ArtifactKind as MappedKind};
use db_worker::sync_cutover_closure::{
    attempt_rows, lookup_attempt_row, CutoverClosureError, LostArtifact,
};
use db_worker::sync_live_closure::{entries, LiveEntry};
use db_worker::DbWorker;
use sync_core::artifact::{ArtifactId, MAX_ARTIFACT_CONTAINER};
use sync_core::artifact_closure::LogicalRef;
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
        .discard_cutover_attempts_except(&retry_key.commitment())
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
