//! The planner and the file layer over the cross-device identity (`personal-cfo-0g528.3`, ADR 0074
//! Addendum J items 2, 3 and 6; S3b part 3b): what a staged row claims, when no command is sent, and what
//! the file check reads from class 1. Apply's own rule is tested in `import_identity`.

use core_ledger::{AccountId, SourceBatchId, SourceRecordId, StagedTransactionId};
use uuid::Uuid;

use super::{liquid_subtype_cmd, meta};
use crate::staged_import::StagedDecision;
use crate::{AccountSubtype, DbWorker, WriteCommand};

const CONNECTION: u128 = 0x0198_c2c1_5f0a_7c3d_8a4e_9b1d_0000_0c02;
const FINGERPRINT: &str = "sha256:2c30d6d4f9c6954bfc4f2e31460da5660e8d4aa9d893b6228eddc467516a6830";

fn worker() -> (tempfile::TempDir, DbWorker) {
    super::worker()
}

fn account(worker: &DbWorker, name: &str) -> AccountId {
    let id = AccountId::new();
    worker
        .dispatch(
            meta(),
            liquid_subtype_cmd(id, name, Some(AccountSubtype::Checking), 0),
        )
        .unwrap();
    id
}

fn key(worker: &DbWorker) -> core_ids::DerivedIdKey {
    core_ids::DerivedIdKey::for_vault(&worker.vault_id().unwrap())
}

/// A staged row of a batch: the batch and the record go in as commands, the staged row directly.
#[allow(clippy::too_many_arguments)]
fn stage(
    worker: &DbWorker,
    account: AccountId,
    source_type: &str,
    fingerprint: Option<&str>,
    connection: Option<Uuid>,
    external_id: Option<&str>,
    normalized: &str,
    row_fingerprint: &str,
    ordinal: i64,
    minor: i64,
) -> (SourceBatchId, StagedTransactionId) {
    let batch = SourceBatchId::new();
    let record = SourceRecordId::new();
    worker
        .dispatch(
            meta(),
            WriteCommand::CreateSourceBatch {
                id: batch,
                source_type: source_type.to_owned(),
                source_name: None,
                file_fingerprint: fingerprint.map(str::to_owned),
                parser_version: None,
                connector_connection_id: connection,
            },
        )
        .unwrap();
    worker
        .dispatch(
            meta(),
            WriteCommand::AttachSourceRecord {
                id: record,
                batch_id: batch,
                external_id: external_id.map(str::to_owned),
                source_hash: format!("sha256:{}", record.as_uuid()),
                normalized_json: normalized.to_owned(),
                parse_confidence_bps: None,
            },
        )
        .unwrap();
    let conn = worker.read_connection().unwrap();
    let staged = crate::ingestion::stage_transaction(
        &conn,
        &crate::ingestion::NewStagedTransaction {
            source_record_id: record.as_uuid(),
            proposed_account_id: Some(account.as_uuid()),
            posted_at: "2026-03-04",
            transaction_date: None,
            amount_minor: minor,
            currency: "USD",
            normalized_merchant: Some("merchant"),
            description: Some("COFFEE"),
            imported_category: None,
            txn_fingerprint: row_fingerprint,
            row_ordinal: ordinal,
        },
    )
    .unwrap();
    (batch, StagedTransactionId::from_uuid(staged))
}

fn json(description: &str) -> String {
    format!(r#"{{"account_key":"ACT-9","posted":1772625600,"description":"{description}"}}"#)
}

fn provider(
    worker: &DbWorker,
    account: AccountId,
    txn: &str,
    minor: i64,
    description: &str,
) -> StagedTransactionId {
    stage(
        worker,
        account,
        "simplefin",
        None,
        Some(Uuid::from_u128(CONNECTION)),
        Some(txn),
        &json(description),
        &format!("sfin:{txn}"),
        1,
        minor,
    )
    .1
}

fn file(
    worker: &DbWorker,
    account: AccountId,
    ordinal: i64,
    minor: i64,
) -> (SourceBatchId, StagedTransactionId) {
    // A fingerprint per upload keeps the local fingerprint layer out of the way: this tests identity.
    let unique = Uuid::now_v7();
    stage(
        worker,
        account,
        "csv",
        Some(FINGERPRINT),
        None,
        None,
        "{}",
        &format!("file|{ordinal}|{unique}"),
        ordinal,
        minor,
    )
}

fn count(worker: &DbWorker, sql: &str) -> i64 {
    worker
        .read_connection()
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

fn ops(worker: &DbWorker) -> i64 {
    count(worker, "SELECT COUNT(*) FROM operation_log")
}

fn imported(worker: &DbWorker) -> i64 {
    count(
        worker,
        "SELECT COUNT(*) FROM ledger_transactions lt WHERE EXISTS (
             SELECT 1 FROM source_provenance_links pl
              WHERE pl.entity_id = lt.id AND pl.relationship = 'created_from')",
    )
}

fn staged_status(worker: &DbWorker, staged: StagedTransactionId) -> (String, Option<String>) {
    worker
        .read_connection()
        .unwrap()
        .query_row(
            "SELECT commit_status, flag_reason FROM staged_transactions WHERE id = ?1",
            [staged.as_uuid()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
}

fn committed_to(worker: &DbWorker, staged: StagedTransactionId) -> Option<Uuid> {
    worker
        .read_connection()
        .unwrap()
        .query_row(
            "SELECT committed_transaction_id FROM staged_transactions WHERE id = ?1",
            [staged.as_uuid()],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn a_simplefin_row_commits_under_its_derived_id_and_records_its_identity() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let staged = provider(&worker, account, "TXN-1", -1_234, "COFFEE");
    assert!(matches!(
        worker.commit_staged(meta(), staged, false).unwrap(),
        StagedDecision::Committed(_)
    ));
    let derived = key(&worker)
        .provider_txn_id(&Uuid::from_u128(CONNECTION), "ACT-9", "TXN-1")
        .unwrap();
    assert_eq!(committed_to(&worker, staged), Some(derived));
    assert_eq!(
        count(
            &worker,
            "SELECT COUNT(*) FROM ledger_transactions WHERE voided_at IS NULL AND id IN
                 (SELECT transaction_id FROM import_identities WHERE kind = 'provider')"
        ),
        1,
        "the identity names the transaction, whose ledger id is the derived id"
    );
    assert_eq!(
        count(
            &worker,
            "SELECT COUNT(*) FROM dedupe_decisions WHERE decision = 'committed'
                AND identity_id IS NOT NULL AND transaction_id IS NOT NULL"
        ),
        1
    );
}

#[test]
fn an_equal_refresh_sends_no_command_and_is_bookkept_against_the_held_transaction() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let first = provider(&worker, account, "TXN-1", -1_234, "COFFEE");
    worker.commit_staged(meta(), first, false).unwrap();
    // The next refresh (this device's, or another device's, once it has the rows): the same provider
    // transaction in a new batch.
    let again = provider(&worker, account, "TXN-1", -1_234, "COFFEE");
    let before = ops(&worker);
    assert_eq!(
        worker.commit_staged(meta(), again, false).unwrap(),
        StagedDecision::AlreadyCommitted
    );
    assert_eq!(ops(&worker), before, "no command was sent");
    assert_eq!(imported(&worker), 1);
    assert_eq!(
        committed_to(&worker, again),
        committed_to(&worker, first),
        "both staged rows name the one transaction"
    );
    assert_eq!(
        count(
            &worker,
            "SELECT COUNT(*) FROM dedupe_decisions WHERE decision = 'merged'"
        ),
        0,
        "apply reaches `merged` only when two commits meet"
    );
}

#[test]
fn a_voided_transaction_is_never_resurrected_by_a_refresh() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let first = provider(&worker, account, "TXN-1", -1_234, "COFFEE");
    worker.commit_staged(meta(), first, false).unwrap();
    let held = committed_to(&worker, first).unwrap();
    worker
        .dispatch(
            meta(),
            WriteCommand::VoidTransaction {
                transaction_id: core_ledger::TransactionId::from_uuid(held),
            },
        )
        .unwrap();
    let before = count(&worker, "SELECT COUNT(*) FROM ledger_transactions");
    let again = provider(&worker, account, "TXN-1", -1_234, "COFFEE");
    assert_eq!(
        worker.commit_staged(meta(), again, false).unwrap(),
        StagedDecision::AlreadyCommitted
    );
    assert_eq!(
        count(&worker, "SELECT COUNT(*) FROM ledger_transactions"),
        before
    );
}

/// A voided identity's row is never imported again, whatever the refresh says: a refresh that
/// DIFFERS from what the identity held is settled against the voided transaction too (not flagged, no
/// revision command), so the voided rule does not lean on the equality check.
#[test]
fn a_voided_transaction_refreshed_with_a_differing_row_is_settled_not_flagged_or_revised() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let first = provider(&worker, account, "TXN-1", -1_234, "COFFEE");
    worker.commit_staged(meta(), first, false).unwrap();
    let held = committed_to(&worker, first).unwrap();
    worker
        .dispatch(
            meta(),
            WriteCommand::VoidTransaction {
                transaction_id: core_ledger::TransactionId::from_uuid(held),
            },
        )
        .unwrap();
    for (label, minor, description) in [
        ("a different amount", -1_300, "COFFEE"),
        ("a different description", -1_234, "COFFEE SHOP"),
    ] {
        let refreshed = provider(&worker, account, "TXN-1", minor, description);
        let (before_ops, before_ledger) = (
            ops(&worker),
            count(&worker, "SELECT COUNT(*) FROM ledger_transactions"),
        );
        assert_eq!(
            worker.commit_staged(meta(), refreshed, false).unwrap(),
            StagedDecision::AlreadyCommitted,
            "{label}"
        );
        assert_eq!(ops(&worker), before_ops, "{label}: no command was sent");
        assert_eq!(
            count(&worker, "SELECT COUNT(*) FROM ledger_transactions"),
            before_ledger,
            "{label}"
        );
        assert_eq!(
            staged_status(&worker, refreshed),
            ("committed".to_owned(), None),
            "{label}: no flag is recorded"
        );
        assert_eq!(committed_to(&worker, refreshed), Some(held), "{label}");
    }
    assert_eq!(
        count(&worker, "SELECT COUNT(*) FROM import_dispositions"),
        0,
        "and no revision is recorded for a voided identity"
    );
}

/// The same rule for a refresh the ledger cannot accept: it is not flagged for the Money Inbox as an
/// unimportable row, because a voided identity's row is never imported again.
#[test]
fn a_voided_transaction_refreshed_with_a_row_the_ledger_cannot_accept_is_settled_not_flagged() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let first = provider(&worker, account, "TXN-1", -1_234, "COFFEE");
    worker.commit_staged(meta(), first, false).unwrap();
    let held = committed_to(&worker, first).unwrap();
    worker
        .dispatch(
            meta(),
            WriteCommand::VoidTransaction {
                transaction_id: core_ledger::TransactionId::from_uuid(held),
            },
        )
        .unwrap();
    for (label, update) in [
        (
            "no account",
            "UPDATE staged_transactions SET proposed_account_id = NULL WHERE id = ?1",
        ),
        (
            "an unreadable date",
            "UPDATE staged_transactions SET posted_at = 'garbled' WHERE id = ?1",
        ),
        (
            "a date outside the accepted years",
            "UPDATE staged_transactions SET posted_at = '1000-01-01' WHERE id = ?1",
        ),
    ] {
        let refreshed = provider(&worker, account, "TXN-1", -1_300, "COFFEE");
        worker
            .read_connection()
            .unwrap()
            .execute(update, [refreshed.as_uuid()])
            .unwrap();
        let before_ops = ops(&worker);
        assert_eq!(
            worker.commit_staged(meta(), refreshed, false).unwrap(),
            StagedDecision::AlreadyCommitted,
            "{label}"
        );
        assert_eq!(ops(&worker), before_ops, "{label}: no command was sent");
        assert_eq!(
            staged_status(&worker, refreshed),
            ("committed".to_owned(), None),
            "{label}: no flag is recorded"
        );
        assert_eq!(committed_to(&worker, refreshed), Some(held), "{label}");
    }
}

#[test]
fn a_revised_provider_row_on_the_device_that_staged_it_is_flagged_as_before_and_the_revision_is_recorded(
) {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let first = provider(&worker, account, "TXN-1", -1_234, "COFFEE");
    worker.commit_staged(meta(), first, false).unwrap();
    let revised = provider(&worker, account, "TXN-1", -1_300, "COFFEE");
    assert_eq!(
        worker.commit_staged(meta(), revised, false).unwrap(),
        StagedDecision::Flagged,
        "this device still flags it, as it always did"
    );
    let reason: Option<String> = worker
        .read_connection()
        .unwrap()
        .query_row(
            "SELECT flag_reason FROM staged_transactions WHERE id = ?1",
            [revised.as_uuid()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        reason.as_deref(),
        Some("duplicate of an already-committed transaction")
    );
    assert_eq!(imported(&worker), 1);
    assert_eq!(
        count(
            &worker,
            "SELECT COUNT(*) FROM import_dispositions
              WHERE kind = 'provider_revision' AND status = 'pending'"
        ),
        1,
        "and the revision is recorded for every device, not surfaced"
    );
}

#[test]
fn a_revised_row_on_a_device_with_no_staged_counterpart_records_the_revision_and_commits_nothing() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let first = provider(&worker, account, "TXN-1", -1_234, "COFFEE");
    worker.commit_staged(meta(), first, false).unwrap();
    // A replica holds the committed row and its identity but never staged the first refresh.
    worker
        .read_connection()
        .unwrap()
        .execute(
            "DELETE FROM staged_transactions WHERE id = ?1",
            [first.as_uuid()],
        )
        .unwrap();
    let revised = provider(&worker, account, "TXN-1", -1_300, "COFFEE");
    assert_eq!(
        worker.commit_staged(meta(), revised, false).unwrap(),
        StagedDecision::AlreadyCommitted,
        "nothing was committed, so an import counts no new row"
    );
    assert_eq!(imported(&worker), 1, "nothing was committed");
    assert_eq!(
        committed_to(&worker, revised),
        Some(
            key(&worker)
                .provider_txn_id(&Uuid::from_u128(CONNECTION), "ACT-9", "TXN-1")
                .unwrap()
        )
    );
    assert_eq!(
        count(
            &worker,
            "SELECT COUNT(*) FROM import_dispositions WHERE kind = 'provider_revision'"
        ),
        1
    );
}

#[test]
fn an_import_anyway_commits_the_row_without_claiming_an_identity() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let first = provider(&worker, account, "TXN-1", -1_234, "COFFEE");
    worker.commit_staged(meta(), first, false).unwrap();
    let revised = provider(&worker, account, "TXN-1", -1_300, "COFFEE");
    worker.commit_staged(meta(), revised, false).unwrap();
    assert!(matches!(
        worker.commit_staged(meta(), revised, true).unwrap(),
        StagedDecision::Committed(_)
    ));
    assert_eq!(imported(&worker), 2, "the person's override commits it");
    assert_eq!(count(&worker, "SELECT COUNT(*) FROM import_identities"), 1);
}

#[test]
fn a_lunchflow_row_keeps_the_heuristic_path_and_gets_no_identity() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let (_, staged) = stage(
        &worker,
        account,
        "lunchflow",
        None,
        Some(Uuid::from_u128(CONNECTION)),
        Some("LF-1"),
        &json("COFFEE"),
        "lflow:LF-1",
        1,
        -1_234,
    );
    assert!(matches!(
        worker.commit_staged(meta(), staged, false).unwrap(),
        StagedDecision::Committed(_)
    ));
    assert_eq!(count(&worker, "SELECT COUNT(*) FROM import_identities"), 0);
    assert_eq!(imported(&worker), 1);
}

#[test]
fn a_file_rows_claim_takes_its_ordinal_from_the_staged_row_the_ledger_id_derives_from() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let (batch, staged) = file(&worker, account, 3, -700);
    worker.commit_staged(meta(), staged, false).unwrap();
    let (ordinal, transaction): (i64, Uuid) = worker
        .read_connection()
        .unwrap()
        .query_row(
            "SELECT row_ordinal, transaction_id FROM import_identities WHERE kind = 'file'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(ordinal, 3, "the staged row's own ordinal");
    let expected = key(&worker)
        .content_id(
            "txn.import",
            &[batch.as_uuid().as_bytes(), 3_i64.to_be_bytes().as_slice()],
        )
        .unwrap();
    assert_eq!(
        transaction, expected,
        "the ledger id derives from the same ordinal"
    );
    assert_eq!(committed_to(&worker, staged), Some(expected));
}

#[test]
fn a_second_upload_of_a_file_row_sends_no_command_and_a_routed_one_records_a_conflict() {
    let (_dir, worker) = worker();
    let checking = account(&worker, "Checking");
    let savings = account(&worker, "Savings");
    let (_, first) = file(&worker, checking, 1, -700);
    worker.commit_staged(meta(), first, false).unwrap();
    let held = committed_to(&worker, first).unwrap();

    // The same row from another upload (another device, with the rows): nothing to send, and the
    // staged row is bookkept against the transaction the identity holds (not the one its own batch
    // would have derived).
    let (_, same) = file(&worker, checking, 1, -700);
    let before = ops(&worker);
    assert_eq!(
        worker.commit_staged(meta(), same, false).unwrap(),
        StagedDecision::AlreadyCommitted
    );
    assert_eq!(ops(&worker), before);
    assert_eq!(committed_to(&worker, same), Some(held));

    // Imported under another account map, the ordinal names a different row: no silent drop and no
    // second transaction, a conflict recorded.
    let (_, routed) = file(&worker, savings, 1, -700);
    assert_eq!(
        worker.commit_staged(meta(), routed, false).unwrap(),
        StagedDecision::AlreadyCommitted,
        "the revision command committed nothing, so an import counts no new row"
    );
    assert_eq!(
        committed_to(&worker, routed),
        Some(held),
        "bookkept against the held transaction, read after the command ran"
    );
    assert_eq!(imported(&worker), 1);
    assert_eq!(
        count(
            &worker,
            "SELECT COUNT(*) FROM import_dispositions WHERE kind = 'file_row_conflict'"
        ),
        1
    );
}

#[test]
fn a_re_uploaded_voided_file_is_held_not_restored_and_not_dropped() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let (_, first) = file(&worker, account, 1, -700);
    worker.commit_staged(meta(), first, false).unwrap();
    let held = committed_to(&worker, first).unwrap();
    worker
        .dispatch(
            meta(),
            WriteCommand::VoidTransaction {
                transaction_id: core_ledger::TransactionId::from_uuid(held),
            },
        )
        .unwrap();
    assert_eq!(
        worker.batch_with_fingerprint(FINGERPRINT).unwrap(),
        None,
        "an all-voided file is not 'already imported'"
    );
    assert_eq!(
        worker.file_import_check(FINGERPRINT).unwrap(),
        crate::FileImportCheck::RestoreQuestion,
        "an all-voided file asks the restore question"
    );
    let (_, again) = file(&worker, account, 1, -700);
    assert_eq!(
        worker.commit_staged(meta(), again, false).unwrap(),
        StagedDecision::Held,
        "the row waits for the question: nothing is sent"
    );
    assert_eq!(
        imported(&worker),
        1,
        "no second copy, and the original stays voided"
    );
    assert_eq!(
        committed_to(&worker, again),
        None,
        "the staged row is left staged, not marked committed or skipped"
    );
}

#[test]
fn the_file_check_reads_class_one_so_a_device_with_no_staging_sees_an_active_file() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    assert_eq!(worker.batch_with_fingerprint(FINGERPRINT).unwrap(), None);
    let (batch, staged) = file(&worker, account, 1, -700);
    worker.commit_staged(meta(), staged, false).unwrap();
    assert_eq!(
        worker.batch_with_fingerprint(FINGERPRINT).unwrap(),
        Some(batch.as_uuid())
    );
    // A replica never staged the file: only the replicated rows remain.
    let conn = worker.read_connection().unwrap();
    conn.execute("DELETE FROM staged_transactions", []).unwrap();
    assert_eq!(
        worker.batch_with_fingerprint(FINGERPRINT).unwrap(),
        Some(batch.as_uuid()),
        "the identity and its transaction say it"
    );
}

#[test]
fn a_file_whose_rows_are_all_flagged_still_counts_as_imported_on_this_device() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let (batch, staged) = file(&worker, account, 1, -700);
    // The local, staging-only check beside the class-1 one: no identity, no committed row.
    let conn = worker.read_connection().unwrap();
    crate::ingestion::flag_staged_for_review(&conn, staged.as_uuid(), "needs a look", None)
        .unwrap();
    conn.execute(
        "UPDATE source_batches SET status = 'committed' WHERE id = ?1",
        [batch.as_uuid()],
    )
    .unwrap();
    assert_eq!(
        worker.batch_with_fingerprint(FINGERPRINT).unwrap(),
        Some(batch.as_uuid())
    );
}

#[test]
fn a_fallback_fingerprint_feeds_no_identity() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let (_, staged) = stage(
        &worker,
        account,
        "csv",
        Some("fallback:abc"),
        None,
        None,
        "{}",
        "file|fallback",
        1,
        -700,
    );
    assert!(matches!(
        worker.commit_staged(meta(), staged, false).unwrap(),
        StagedDecision::Committed(_)
    ));
    assert_eq!(count(&worker, "SELECT COUNT(*) FROM import_identities"), 0);
}

// ---- S3c part 2: the file layer over the restore question (`personal-cfo-0g528.3`) ----

/// One upload of the file with several rows: one batch, a record and a staged row per `(ordinal, minor)`.
fn file_rows(
    worker: &DbWorker,
    account: AccountId,
    rows: &[(i64, i64)],
) -> (SourceBatchId, Vec<StagedTransactionId>) {
    let (first_ordinal, first_minor) = rows[0];
    let (batch, first) = file(worker, account, first_ordinal, first_minor);
    let mut staged = vec![first];
    for (ordinal, minor) in &rows[1..] {
        let record = SourceRecordId::new();
        worker
            .dispatch(
                meta(),
                WriteCommand::AttachSourceRecord {
                    id: record,
                    batch_id: batch,
                    external_id: None,
                    source_hash: format!("sha256:{}", record.as_uuid()),
                    normalized_json: "{}".to_owned(),
                    parse_confidence_bps: None,
                },
            )
            .unwrap();
        let conn = worker.read_connection().unwrap();
        let id = crate::ingestion::stage_transaction(
            &conn,
            &crate::ingestion::NewStagedTransaction {
                source_record_id: record.as_uuid(),
                proposed_account_id: Some(account.as_uuid()),
                posted_at: "2026-03-04",
                transaction_date: None,
                amount_minor: *minor,
                currency: "USD",
                normalized_merchant: Some("merchant"),
                description: Some("COFFEE"),
                imported_category: None,
                txn_fingerprint: &format!("file|{ordinal}|{}", Uuid::now_v7()),
                row_ordinal: *ordinal,
            },
        )
        .unwrap();
        staged.push(StagedTransactionId::from_uuid(id));
    }
    (batch, staged)
}

fn void_committed(worker: &DbWorker, staged: StagedTransactionId) {
    let held = committed_to(worker, staged).unwrap();
    worker
        .dispatch(
            meta(),
            WriteCommand::VoidTransaction {
                transaction_id: core_ledger::TransactionId::from_uuid(held),
            },
        )
        .unwrap();
}

fn raise_question(worker: &DbWorker) {
    worker
        .dispatch(
            meta(),
            WriteCommand::RaiseRestoreQuestion {
                file_fingerprint: FINGERPRINT.to_owned(),
            },
        )
        .unwrap();
}

fn question_id(worker: &DbWorker) -> Uuid {
    let parsed = core_ids::FileFingerprint::parse(FINGERPRINT).unwrap();
    key(worker)
        .content_id("import.restore-question", &[parsed.as_bytes().as_slice()])
        .unwrap()
}

fn identity_target(worker: &DbWorker, ordinal: i64) -> Uuid {
    worker
        .read_connection()
        .unwrap()
        .query_row(
            "SELECT transaction_id FROM import_identities WHERE kind = 'file' AND row_ordinal = ?1",
            [ordinal],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn the_file_check_tells_new_imported_voided_and_interim_files_apart() {
    use crate::FileImportCheck;
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    assert_eq!(
        worker.file_import_check(FINGERPRINT).unwrap(),
        FileImportCheck::New
    );
    // A fingerprint with no section-12 form has no identity: the local check alone decides.
    assert_eq!(
        worker.file_import_check("fallback:abc").unwrap(),
        FileImportCheck::New
    );

    let (first_batch, first) = file(&worker, account, 1, -700);
    worker.commit_staged(meta(), first, false).unwrap();
    assert_eq!(
        worker.file_import_check(FINGERPRINT).unwrap(),
        FileImportCheck::AlreadyImported(first_batch.as_uuid())
    );

    void_committed(&worker, first);
    assert_eq!(
        worker.file_import_check(FINGERPRINT).unwrap(),
        FileImportCheck::RestoreQuestion,
        "every row voided: the question is asked"
    );

    // The person's "import anyway" of the re-upload leaves an active copy under another batch while the
    // identity still points at the voided original: the interim to settle first.
    let (second_batch, second) = file(&worker, account, 1, -700);
    worker.commit_staged(meta(), second, true).unwrap();
    assert_eq!(
        worker.file_import_check(FINGERPRINT).unwrap(),
        FileImportCheck::SettleInterim
    );
    worker
        .dispatch(
            meta(),
            WriteCommand::RepointImportIdentities {
                file_fingerprint: FINGERPRINT.to_owned(),
            },
        )
        .unwrap();
    assert_eq!(
        worker.file_import_check(FINGERPRINT).unwrap(),
        FileImportCheck::AlreadyImported(second_batch.as_uuid()),
        "settled: one set of rows and the identities active"
    );
}

#[test]
fn a_held_batch_commits_only_after_it_wins_the_question_and_a_lost_claim_changes_nothing() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let (_, first) = file_rows(&worker, account, &[(1, -700), (2, -300)]);
    for staged in &first {
        worker.commit_staged(meta(), *staged, false).unwrap();
    }
    for staged in &first {
        void_committed(&worker, *staged);
    }
    let originals = [identity_target(&worker, 1), identity_target(&worker, 2)];
    raise_question(&worker);

    // The re-upload of the same two rows.
    let (second, again) = file_rows(&worker, account, &[(1, -700), (2, -300)]);
    let (again_one, again_two) = (again[0], again[1]);
    let before = ops(&worker);
    for staged in [again_one, again_two] {
        assert_eq!(
            worker.commit_staged(meta(), staged, false).unwrap(),
            StagedDecision::Held
        );
    }
    assert_eq!(ops(&worker), before, "a held row sends nothing");
    assert_eq!(staged_status(&worker, again_one).0, "staged");

    // The dry run: every row would commit if the batch won, so the issuer rule is met.
    let candidates = worker.restore_claim_candidates(second.as_uuid()).unwrap();
    assert_eq!(
        candidates.iter().map(|c| c.ordinal).collect::<Vec<_>>(),
        vec![1, 2]
    );

    // A claim for the batch's lowest row: the rows then carry the authorization and replace the
    // voided ones.
    worker
        .dispatch(
            meta(),
            WriteCommand::ClaimImportAnyway {
                question_id: question_id(&worker),
                generation: 1,
                source_record_id: candidates[0].source_record_id,
            },
        )
        .unwrap();
    for staged in [again_one, again_two] {
        assert!(matches!(
            worker.commit_staged(meta(), staged, false).unwrap(),
            StagedDecision::Committed(_)
        ));
    }
    for (ordinal, original) in [(1, originals[0]), (2, originals[1])] {
        assert_ne!(identity_target(&worker, ordinal), original);
    }
    assert_eq!(
        committed_to(&worker, again_one),
        Some(identity_target(&worker, 1))
    );

    // A third upload of the file after the claim won is held: the question names another batch.
    let (third, held_again) = file(&worker, account, 1, -700);
    assert_eq!(
        worker.file_import_check(FINGERPRINT).unwrap(),
        crate::FileImportCheck::AlreadyImported(second.as_uuid()),
        "the claimed rows are active now: the file is already imported"
    );
    assert_eq!(
        worker.commit_staged(meta(), held_again, false).unwrap(),
        StagedDecision::AlreadyCommitted,
        "the identity is active and equal to the row, so nothing is sent"
    );
    let _ = third;
}

#[test]
fn a_row_the_planner_never_authorized_is_a_no_op_through_the_row_gate_alone() {
    // A device that lost the claim (the question names another batch) could still send its rows with
    // the authorization it computed before the loss: apply drops them, because the stored row says the
    // claimed batch is not theirs.
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let (_, one) = file(&worker, account, 1, -700);
    worker.commit_staged(meta(), one, false).unwrap();
    void_committed(&worker, one);
    let original = identity_target(&worker, 1);
    raise_question(&worker);
    let (winner, winner_row) = file(&worker, account, 1, -700);
    let (loser, loser_row) = file(&worker, account, 1, -700);
    let _ = (winner, loser);
    let winning = worker
        .restore_claim_candidates(winner.as_uuid())
        .unwrap()
        .remove(0);
    worker
        .dispatch(
            meta(),
            WriteCommand::ClaimImportAnyway {
                question_id: question_id(&worker),
                generation: 1,
                source_record_id: winning.source_record_id,
            },
        )
        .unwrap();
    // The losing device's row: the planner holds it (the question names the winner)...
    assert_eq!(
        worker.commit_staged(meta(), loser_row, false).unwrap(),
        StagedDecision::Held
    );
    // ... and a command sent anyway with the pre-loss authorization commits nothing.
    let record: Uuid = worker
        .read_connection()
        .unwrap()
        .query_row(
            "SELECT source_record_id FROM staged_transactions WHERE id = ?1",
            [loser_row.as_uuid()],
            |r| r.get(0),
        )
        .unwrap();
    let before = imported(&worker);
    worker
        .dispatch(
            meta(),
            WriteCommand::CommitImportedTransaction {
                transaction_id: core_ledger::TransactionId::from_uuid(
                    crate::apply::ingestion_cmds::import_transaction_id(
                        &worker.vault_id().unwrap(),
                        loser.as_uuid(),
                        1,
                    )
                    .unwrap(),
                ),
                account_id: account,
                source_record_id: SourceRecordId::from_uuid(record),
                occurred_at: chrono::Utc::now(),
                amount: core_money::Money::new(-700, core_money::Currency::Usd),
                counterparty: None,
                memo: None,
                transaction_date: None,
                category_id: None,
                forced: false,
                identity: Some(crate::ImportIdentityClaim {
                    identity_id: key(&worker)
                        .file_row_id(&core_ids::FileFingerprint::parse(FINGERPRINT).unwrap(), 1)
                        .unwrap(),
                    components: crate::ImportIdentityComponents::File {
                        file_fingerprint: FINGERPRINT.to_owned(),
                        row_ordinal: 1,
                    },
                }),
                authorization: Some(crate::RestoreAuthorization {
                    question_id: question_id(&worker),
                    generation: 1,
                }),
            },
        )
        .unwrap();
    assert_eq!(imported(&worker), before, "no transaction");
    assert_eq!(
        identity_target(&worker, 1),
        original,
        "the identity did not move"
    );
    let _ = winner_row;
}

#[test]
fn a_staged_row_marked_committed_against_a_transaction_that_never_exists_is_reset_to_skipped() {
    // What a claim that won here and lost on a rebase leaves: rows marked committed, with the id of a
    // transaction the rebase never creates (the replayed claim and rows no-op through the row gate).
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let (_, rows) = file_rows(&worker, account, &[(1, -700), (2, -900), (3, -1100)]);
    let dangling = Uuid::now_v7();
    worker
        .lock()
        .conn
        .execute(
            "UPDATE staged_transactions
                SET commit_status = 'committed', committed_transaction_id = ?2
              WHERE id = ?1",
            rusqlite::params![rows[0].as_uuid(), dangling],
        )
        .unwrap();
    // A row that really committed, and one still waiting.
    worker.commit_staged(meta(), rows[1], false).unwrap();
    let real = committed_to(&worker, rows[1]).expect("the second row committed to a transaction");

    assert_eq!(worker.skip_dangling_staged_rows(FINGERPRINT).unwrap(), 1);
    assert_eq!(staged_status(&worker, rows[0]).0, "skipped");
    assert_eq!(
        staged_status(&worker, rows[1]).0,
        "committed",
        "a committed row whose transaction exists is left alone"
    );
    assert_eq!(committed_to(&worker, rows[1]), Some(real));
    assert_eq!(
        staged_status(&worker, rows[2]).0,
        "staged",
        "a waiting row is not touched"
    );
    assert_eq!(
        worker.skip_dangling_staged_rows(FINGERPRINT).unwrap(),
        0,
        "once reset there is nothing left to reset"
    );
    assert_eq!(
        worker
            .skip_dangling_staged_rows("sha256:other-file")
            .unwrap(),
        0,
        "only the file's own rows"
    );
}
