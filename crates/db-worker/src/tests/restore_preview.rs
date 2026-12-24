//! The read-only restore preview on the derived `restore_question` payload (`personal-cfo-0g528.3`,
//! S3c part 3a): the destination accounts and the row counts that a restore and an import would
//! produce, derived on read from the rows the two actions read, with a status that keeps "not
//! known" apart from "known zero". Fixtures are synthetic. States the app cannot produce are built
//! with direct SQL on the shipped fixtures of `restore_question.rs`.

use std::time::{Duration, Instant};

use core_ledger::{AccountId, SourceBatchId, SourceRecordId, StagedTransactionId};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use uuid::Uuid;

use super::import_identity::{account, FINGERPRINT};
use super::restore_question::{confirm, imported, question_id, raise, upload, void, Upload};
use super::{liquid_subtype_cmd, meta, worker};
use crate::staged_import::StagedDecision;
use crate::{AccountSubtype, DbWorker, WriteCommand};

/// A savings account, which `import_identity::account` (a checking account) does not make.
fn savings(worker: &DbWorker, name: &str) -> AccountId {
    let id = AccountId::new();
    worker
        .dispatch(
            meta(),
            liquid_subtype_cmd(id, name, Some(AccountSubtype::Savings), 0),
        )
        .unwrap();
    id
}

/// Run one statement on a fresh connection to the vault, for the states the app cannot produce.
fn exec(worker: &DbWorker, sql: &str, args: impl rusqlite::Params) {
    worker
        .read_connection()
        .unwrap()
        .execute(sql, args)
        .unwrap();
}

/// Void every row of `up`.
fn void_all(worker: &DbWorker, up: &Upload) {
    for row in &up.rows {
        void(worker, up.ledger_id(worker, row.ordinal));
    }
}

/// An upload of the file this device holds: a batch with one staged row per `(ordinal, minor)`,
/// every row proposed against `target`. Returns the upload and its staged row ids, in row order.
fn hold(worker: &DbWorker, target: AccountId, rows: &[(u32, i64)]) -> (Upload, Vec<Uuid>) {
    let up = upload(worker, target, rows);
    let conn = worker.read_connection().unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    let mut staged = Vec::new();
    for row in &up.rows {
        let posted = format!(
            "2026-{:02}-{:02}",
            1 + row.ordinal % 9,
            1 + row.ordinal % 28
        );
        let fingerprint = format!("held|{}|{}", up.batch.as_uuid(), row.ordinal);
        let id = crate::ingestion::stage_transaction(
            &tx,
            &crate::ingestion::NewStagedTransaction {
                source_record_id: row.record.as_uuid(),
                proposed_account_id: Some(target.as_uuid()),
                posted_at: &posted,
                transaction_date: None,
                amount_minor: row.minor,
                currency: "USD",
                normalized_merchant: None,
                description: None,
                imported_category: None,
                txn_fingerprint: &fingerprint,
                row_ordinal: i64::from(row.ordinal),
            },
        )
        .unwrap();
        staged.push(id);
    }
    tx.commit().unwrap();
    (up, staged)
}

/// One row of a file of the cost fixture: what is staged for it, and what its commit leaves.
#[derive(Debug, Clone)]
struct CostRow {
    ordinal: u32,
    minor: i64,
    fingerprint: String,
    posted: String,
}

/// The day of the `n`th row (from 0) of a cost file: 324 distinct days of 2026, twelve months of 27
/// days, walked in a cycle, so a long file repeats each day 6 or 7 times.
fn cost_day(n: u32) -> String {
    format!("2026-{:02}-{:02}", 1 + (n % 324) / 27, 1 + n % 27)
}

/// `count` rows of one file, the rows of the whole fixture numbered from `first`: the ordinal
/// restarts at 1 in each file, while the amount (`-(base + n)`), the fingerprint (`prefix-n`, one
/// per row and independent of the batch) and the day follow `n`.
fn cost_rows(first: u32, count: u32, base: i64, prefix: &str) -> Vec<CostRow> {
    (first..first + count)
        .map(|n| CostRow {
            ordinal: n - first + 1,
            minor: -(base + i64::from(n)),
            fingerprint: format!("{prefix}-{n}"),
            posted: cost_day(n),
        })
        .collect()
}

/// One file of the cost fixture, staged for `account`.
struct CostFile {
    batch: SourceBatchId,
    fingerprint: String,
    account: AccountId,
    rows: Vec<CostRow>,
}

/// A csv batch of the file `fingerprint`, a source record per row, and the row each record is read
/// as, staged for `account` and not committed. Returns the file and its staged rows in row order.
fn stage_file(
    worker: &DbWorker,
    fingerprint: &str,
    account: AccountId,
    rows: Vec<CostRow>,
) -> (CostFile, Vec<StagedTransactionId>) {
    let batch = SourceBatchId::new();
    worker
        .dispatch(
            meta(),
            WriteCommand::CreateSourceBatch {
                id: batch,
                source_type: "csv".to_owned(),
                source_name: None,
                file_fingerprint: Some(fingerprint.to_owned()),
                parser_version: None,
                connector_connection_id: None,
            },
        )
        .unwrap();
    let mut records = Vec::with_capacity(rows.len());
    for _ in &rows {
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
                    parse_confidence_bps: Some(10_000),
                },
            )
            .unwrap();
        records.push(record);
    }
    let conn = worker.read_connection().unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    let mut staged = Vec::with_capacity(rows.len());
    for (row, record) in rows.iter().zip(&records) {
        let id = crate::ingestion::stage_transaction(
            &tx,
            &crate::ingestion::NewStagedTransaction {
                source_record_id: record.as_uuid(),
                proposed_account_id: Some(account.as_uuid()),
                posted_at: &row.posted,
                transaction_date: None,
                amount_minor: row.minor,
                currency: "USD",
                normalized_merchant: None,
                description: None,
                imported_category: None,
                txn_fingerprint: &row.fingerprint,
                row_ordinal: i64::from(row.ordinal),
            },
        )
        .unwrap();
        staged.push(StagedTransactionId::from_uuid(id));
    }
    tx.commit().unwrap();
    let file = CostFile {
        batch,
        fingerprint: fingerprint.to_owned(),
        account,
        rows,
    };
    (file, staged)
}

/// Commit every staged row through the shipped planner and commit command, as an import does: each
/// row is committed, never forced and never written to the ledger directly.
fn commit_file(worker: &DbWorker, staged: &[StagedTransactionId]) {
    for id in staged {
        let decision = worker.commit_staged(meta(), *id, false).unwrap();
        assert!(
            matches!(decision, StagedDecision::Committed(_)),
            "a row of the fixture commits through the planner: {decision:?}"
        );
    }
}

/// Void every transaction the rows of `file` committed.
fn void_file(worker: &DbWorker, file: &CostFile) {
    let ids: Vec<Uuid> = {
        let conn = worker.read_connection().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT st.committed_transaction_id
                   FROM staged_transactions st
                   JOIN source_records sr ON sr.id = st.source_record_id
                  WHERE sr.source_batch_id = ?1 AND st.committed_transaction_id IS NOT NULL
                  ORDER BY st.row_ordinal",
            )
            .unwrap();
        let ids = stmt
            .query_map([file.batch.as_uuid()], |r| r.get::<_, Uuid>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        ids
    };
    assert_eq!(
        ids.len(),
        file.rows.len(),
        "every row of the file committed"
    );
    for id in ids {
        void(worker, id);
    }
}

/// A staged row as persisted: ordinal, amount, fingerprint, posted day, currency, status, proposed
/// account, committed transaction.
type StagedRead = (
    i64,
    i64,
    String,
    String,
    String,
    String,
    Option<Uuid>,
    Option<Uuid>,
);

fn staged_rows_of(conn: &Connection, batch: SourceBatchId) -> Vec<StagedRead> {
    let mut stmt = conn
        .prepare(
            "SELECT st.row_ordinal, st.amount_minor, st.txn_fingerprint, st.posted_at, st.currency,
                    st.commit_status, st.proposed_account_id, st.committed_transaction_id
               FROM staged_transactions st
               JOIN source_records sr ON sr.id = st.source_record_id
              WHERE sr.source_batch_id = ?1
              ORDER BY st.row_ordinal",
        )
        .unwrap();
    let rows = stmt
        .query_map([batch.as_uuid()], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    rows
}

/// The rows persisted for `file` are exactly the rows it was built from, in the status given: the
/// same ordinals, amounts, fingerprints, days and currency, on the file's account, and committed
/// to a transaction if and only if the status is `committed`.
fn assert_staged(conn: &Connection, file: &CostFile, status: &str) -> Vec<StagedRead> {
    let actual = staged_rows_of(conn, file.batch);
    assert_eq!(
        actual.len(),
        file.rows.len(),
        "rows staged for {}",
        file.fingerprint
    );
    for (got, want) in actual.iter().zip(&file.rows) {
        assert_eq!(
            (
                got.0,
                got.1,
                got.2.as_str(),
                got.3.as_str(),
                got.4.as_str(),
                got.5.as_str(),
                got.6
            ),
            (
                i64::from(want.ordinal),
                want.minor,
                want.fingerprint.as_str(),
                want.posted.as_str(),
                "USD",
                status,
                Some(file.account.as_uuid())
            ),
            "staged row {} of {}",
            want.ordinal,
            file.fingerprint
        );
        assert_eq!(
            got.7.is_some(),
            status == "committed",
            "committed transaction of row {} of {}",
            want.ordinal,
            file.fingerprint
        );
    }
    actual
}

/// Every row of the committed `file` joins to its ledger transaction (voided or active as given),
/// to the posting on its account (the day and amount of the row), to the file identity of its
/// fingerprint and ordinal (the account, amount and day of the row), and to the `created_from`
/// link of its own source record.
fn assert_landed(conn: &Connection, file: &CostFile, voided: bool) {
    let fingerprint = core_ids::FileFingerprint::parse(&file.fingerprint).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT st.row_ordinal, lt.voided_at IS NOT NULL, lp.posting_date, lp.minor_units,
                    (i.kind = 'file' AND i.row_ordinal = st.row_ordinal
                     AND i.file_fingerprint = ?3 AND i.account_id = ?2
                     AND i.amount_minor = st.amount_minor AND i.posted_date = st.posted_at)
               FROM staged_transactions st
               JOIN source_records sr ON sr.id = st.source_record_id
               JOIN ledger_transactions lt ON lt.id = st.committed_transaction_id
               JOIN ledger_postings lp ON lp.transaction_id = lt.id
                    AND lp.ledger_account_id = (SELECT ledger_account_id FROM accounts
                                                 WHERE id = ?2)
               JOIN import_identities i ON i.transaction_id = lt.id
               JOIN source_provenance_links pl ON pl.entity_type = 'ledger_transaction'
                    AND pl.entity_id = lt.id AND pl.source_record_id = st.source_record_id
                    AND pl.relationship = 'created_from'
              WHERE sr.source_batch_id = ?1
              ORDER BY st.row_ordinal",
        )
        .unwrap();
    let landed = stmt
        .query_map(
            params![
                file.batch.as_uuid(),
                file.account.as_uuid(),
                fingerprint.as_bytes().as_slice()
            ],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, bool>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, bool>(4)?,
                ))
            },
        )
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        landed.len(),
        file.rows.len(),
        "rows of {} that join to a transaction, a posting, an identity and a link",
        file.fingerprint
    );
    for (got, want) in landed.iter().zip(&file.rows) {
        assert_eq!(
            got,
            &(
                i64::from(want.ordinal),
                voided,
                want.posted.clone(),
                want.minor,
                true
            ),
            "ledger rows of row {} of {}",
            want.ordinal,
            file.fingerprint
        );
    }
}

fn count_of(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

/// How many rows fall on each day.
fn day_counts<'a>(days: impl Iterator<Item = &'a str>) -> std::collections::BTreeMap<&'a str, u32> {
    let mut counts = std::collections::BTreeMap::new();
    for day in days {
        *counts.entry(day).or_insert(0) += 1;
    }
    counts
}

/// How many days occur `times` times.
fn days_occurring(counts: &std::collections::BTreeMap<&str, u32>, times: u32) -> usize {
    counts.values().filter(|n| **n == times).count()
}

/// The cost fixture is the signed one, read back from the vault and not from the vectors it was
/// built from: file F committed to account A and all voided (distinct fingerprints and amounts,
/// 324 days); account B's 3,000 active rows from two other files (other fingerprints, ordinals
/// from 1 in each); and F held, uncommitted, for account B with the rows of A's, one for one.
fn assert_cost_vault(conn: &Connection, a: &CostFile, history: &[CostFile], held: &CostFile) {
    // A: committed through the planner, all voided, each row with its identity and its link.
    let a_rows = assert_staged(conn, a, "committed");
    assert_landed(conn, a, true);
    let a_days = day_counts(a_rows.iter().map(|row| row.3.as_str()));
    assert_eq!(a_days.len(), 324, "A spreads over 324 distinct days");
    assert_eq!(days_occurring(&a_days, 7), 56, "56 days occur 7 times");
    assert_eq!(days_occurring(&a_days, 6), 268, "268 days occur 6 times");
    let a_amounts: std::collections::HashSet<i64> = a_rows.iter().map(|row| row.1).collect();
    let a_prints: std::collections::HashSet<&str> =
        a_rows.iter().map(|row| row.2.as_str()).collect();
    assert_eq!(a_amounts.len(), a_rows.len(), "A has distinct amounts");
    assert_eq!(a_prints.len(), a_rows.len(), "A has distinct fingerprints");

    // B's history: two other files, committed and active, with ordinals from 1 in each.
    assert_eq!(history.len(), 2);
    let mut b_rows: Vec<StagedRead> = Vec::new();
    for file in history {
        assert_ne!(file.fingerprint, a.fingerprint, "another file than A's");
        assert_eq!(
            file.account.as_uuid(),
            held.account.as_uuid(),
            "history is in the held account"
        );
        b_rows.extend(assert_staged(conn, file, "committed"));
        assert_landed(conn, file, false);
    }
    let b_days = day_counts(b_rows.iter().map(|row| row.3.as_str()));
    assert_eq!(b_days.len(), 324, "B's history covers the same 324 days");
    assert_eq!(days_occurring(&b_days, 10), 84);
    assert_eq!(days_occurring(&b_days, 9), 240);
    let b_amounts: std::collections::HashSet<i64> = b_rows.iter().map(|row| row.1).collect();
    let b_prints: std::collections::HashSet<&str> =
        b_rows.iter().map(|row| row.2.as_str()).collect();
    assert_eq!(
        b_amounts.len(),
        b_rows.len(),
        "B's history has distinct amounts"
    );
    assert_eq!(
        b_prints.len(),
        b_rows.len(),
        "B's history has distinct fingerprints"
    );
    assert!(
        a_amounts.is_disjoint(&b_amounts) && a_prints.is_disjoint(&b_prints),
        "no row of B's history repeats a row of the file"
    );

    // The held upload: the rows of A's one for one, staged and not committed, nothing landed.
    let held_rows = assert_staged(conn, held, "staged");
    assert_eq!(a.fingerprint, held.fingerprint, "the same file");
    for (was, now) in a_rows.iter().zip(&held_rows) {
        assert_eq!(
            (&was.0, &was.1, &was.2, &was.3, &was.4),
            (&now.0, &now.1, &now.2, &now.3, &now.4),
            "the held row repeats the row of A with its ordinal"
        );
    }
    let landed_from_held = conn
        .query_row(
            "SELECT COUNT(*) FROM source_provenance_links pl
               JOIN source_records sr ON sr.id = pl.source_record_id
              WHERE sr.source_batch_id = ?1",
            [held.batch.as_uuid()],
            |r| r.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(
        landed_from_held, 0,
        "no transaction was made from the held upload"
    );

    // The vault as a whole: four csv batches, one identity per committed row, A all voided.
    assert_eq!(
        count_of(
            conn,
            "SELECT COUNT(*) FROM source_batches WHERE source_type = 'csv'"
        ),
        4
    );
    let of_file = conn
        .query_row(
            "SELECT COUNT(*) FROM source_batches WHERE file_fingerprint = ?1",
            [a.fingerprint.as_str()],
            |r| r.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(of_file, 2, "the file was uploaded twice");
    let rows = i64::try_from(a.rows.len() + b_rows.len()).unwrap();
    let created = "SELECT COUNT(*) FROM ledger_transactions lt
                     WHERE EXISTS (SELECT 1 FROM source_provenance_links pl
                                    WHERE pl.entity_id = lt.id
                                      AND pl.relationship = 'created_from')";
    assert_eq!(count_of(conn, created), rows);
    assert_eq!(
        count_of(conn, &format!("{created} AND lt.voided_at IS NOT NULL")),
        i64::try_from(a.rows.len()).unwrap()
    );
    assert_eq!(
        count_of(
            conn,
            "SELECT COUNT(*) FROM import_identities WHERE kind = 'file'"
        ),
        rows
    );
}

/// A vault whose file was imported into account A, voided and asked about, with the same rows held
/// here as an upload to account B.
struct Fixture {
    _dir: tempfile::TempDir,
    worker: DbWorker,
    a: AccountId,
    b: AccountId,
    held: Upload,
    staged: Vec<Uuid>,
}

fn fixture(rows: &[(u32, i64)]) -> Fixture {
    let (dir, worker) = worker();
    let a = account(&worker, "Account A");
    let b = account(&worker, "Account B");
    let original = imported(&worker, a, rows);
    void_all(&worker, &original);
    raise(&worker);
    let (held, staged) = hold(&worker, b, rows);
    Fixture {
        _dir: dir,
        worker,
        a,
        b,
        held,
        staged,
    }
}

/// The one restore question the Money Inbox lists: its payload as stored and as parsed.
fn restore_item(worker: &DbWorker) -> (String, Value) {
    let mut items: Vec<_> = worker
        .money_inbox_list()
        .unwrap()
        .into_iter()
        .filter(|item| item.item_kind == "restore_question")
        .collect();
    assert_eq!(items.len(), 1, "one restore question is listed");
    let raw = items.remove(0).payload_json;
    let parsed: Value = serde_json::from_str(&raw).expect("the payload is JSON");
    (raw, parsed)
}

/// The only held batch of a payload.
fn only_batch(payload: &Value) -> &Value {
    let held = payload["held_batches"]
        .as_array()
        .expect("held_batches is an array");
    assert_eq!(held.len(), 1, "one held batch");
    &held[0]
}

/// `(account id, rows)` of every target of a verified preview, in the order listed.
fn targets(preview: &Value) -> Vec<(String, u64)> {
    preview["targets"]
        .as_array()
        .expect("a verified preview lists its targets")
        .iter()
        .map(|target| {
            (
                target["account_id"]
                    .as_str()
                    .expect("account_id")
                    .to_owned(),
                target["rows"].as_u64().expect("rows"),
            )
        })
        .collect()
}

/// A preview that was computed and could not be verified: a machine reason, and no number, no
/// account.
fn assert_unavailable(preview: &Value, reason: &str) {
    assert_eq!(preview["status"], "unavailable", "{preview}");
    assert_eq!(preview["reason"], reason, "{preview}");
    assert!(preview["rows"].is_null(), "{preview}");
    assert!(preview["targets"].is_null(), "{preview}");
}

/// The only held batch's import preview is unavailable as `unverifiable_rows`, while the restore
/// preview of the same item is still verified.
fn assert_import_unavailable(worker: &DbWorker, held_rows: u64) {
    let (_raw, payload) = restore_item(worker);
    let held = only_batch(&payload);
    assert_eq!(held["held_rows"].as_u64(), Some(held_rows));
    assert_unavailable(&held["import_preview"], "unverifiable_rows");
    assert!(
        held["import_preview"]["not_imported_rows"].is_null(),
        "{held}"
    );
    assert_eq!(payload["restore_preview"]["status"], "verified");
}

#[test]
fn a_voided_row_with_no_single_account_makes_the_restore_unavailable() {
    let rows: [(u32, i64); 2] = [(1, -700), (2, -900)];
    let f = fixture(&rows);
    // A voided row whose posting is on no account: the account that took it no longer owns that
    // ledger account. The app cannot produce this.
    exec(
        &f.worker,
        "UPDATE accounts SET ledger_account_id = ?1 WHERE id = ?2",
        params![Uuid::now_v7(), f.a.as_uuid()],
    );

    // Control: the shipped Restore rejects this vault, so an unverifiable preview is one the
    // action would refuse too.
    assert!(
        confirm(&f.worker, 1).is_err(),
        "the shipped Restore rejects a voided row with no posting on an account"
    );

    let (_raw, payload) = restore_item(&f.worker);
    assert_unavailable(&payload["restore_preview"], "unplaced_rows");
    // The import preview of the same item does not depend on the restore's rows.
    let held = only_batch(&payload);
    assert_eq!(held["import_preview"]["status"], "verified", "{held}");
    assert_eq!(held["import_preview"]["rows"].as_u64(), Some(2));
    assert_eq!(
        held["import_preview"]["not_imported_rows"].as_u64(),
        Some(0)
    );
    assert_eq!(
        targets(&held["import_preview"]),
        vec![(f.b.as_uuid().to_string(), 2)]
    );
}

#[test]
fn a_held_row_the_commit_order_cannot_be_read_for_makes_the_import_unavailable() {
    let rows: [(u32, i64); 3] = [(1, -700), (2, -900), (3, -1_100)];

    // A row without an ordinal.
    let f = fixture(&rows);
    exec(
        &f.worker,
        "UPDATE staged_transactions SET row_ordinal = NULL WHERE id = ?1",
        params![f.staged[2]],
    );
    assert_import_unavailable(&f.worker, 3);

    // Two rows that share one ordinal.
    let f = fixture(&rows);
    exec(
        &f.worker,
        "UPDATE staged_transactions SET row_ordinal = 1 WHERE id = ?1",
        params![f.staged[1]],
    );
    assert_import_unavailable(&f.worker, 3);

    // An upload a transaction was already created from: its rows have landed, and the commit
    // order is no longer the one a fresh import would walk. The transaction is voided again, as a
    // voided copy is no interim copy and the file stays all voided, so the question stays asked.
    let f = fixture(&rows);
    let landed = f.held.commit(&f.worker, 1, false, None);
    f.worker.dispatch(meta(), landed).unwrap();
    void(&f.worker, f.held.ledger_id(&f.worker, 1));
    assert_import_unavailable(&f.worker, 3);
}

#[test]
fn a_held_row_with_no_account_or_an_unknown_one_is_not_counted() {
    let rows: [(u32, i64); 3] = [(1, -700), (2, -900), (3, -1_100)];
    let f = fixture(&rows);
    // Row 2 names no account and row 3 an account the vault does not hold.
    exec(
        &f.worker,
        "UPDATE staged_transactions SET proposed_account_id = NULL WHERE id = ?1",
        params![f.staged[1]],
    );
    exec(
        &f.worker,
        "UPDATE staged_transactions SET proposed_account_id = ?1 WHERE id = ?2",
        params![Uuid::now_v7(), f.staged[2]],
    );

    let (_raw, payload) = restore_item(&f.worker);
    let held = only_batch(&payload);
    assert_eq!(held["held_rows"].as_u64(), Some(3));
    let preview = &held["import_preview"];
    assert_eq!(preview["status"], "verified", "{preview}");
    assert!(preview["reason"].is_null(), "{preview}");
    assert_eq!(preview["rows"].as_u64(), Some(1), "{preview}");
    assert_eq!(preview["not_imported_rows"].as_u64(), Some(2), "{preview}");
    assert_eq!(targets(preview), vec![(f.b.as_uuid().to_string(), 1)]);
}

/// The target of `listed` for `id`.
fn target_of(listed: &[Value], id: AccountId) -> &Value {
    let wanted = id.as_uuid().to_string();
    listed
        .iter()
        .find(|target| target["account_id"] == wanted.as_str())
        .expect("the account is a target")
}

#[test]
fn same_named_accounts_are_listed_with_their_types() {
    let (_dir, worker) = worker();
    let first = account(&worker, "Account A");
    let second = savings(&worker, "Account A");
    let third = account(&worker, "ACCOUNT A");
    let lone = account(&worker, "Account D");
    // The other two spell the name with other case and outer spaces, and one is archived after the
    // upload: the preview shows the account as it is now.
    exec(
        &worker,
        "UPDATE accounts SET name = ?1 WHERE id = ?2",
        params![" account a ", second.as_uuid()],
    );
    let imports = [
        (
            first,
            vec![(1_u32, -100_i64), (2, -200), (3, -300), (4, -400)],
        ),
        (second, vec![(5, -500), (6, -600), (7, -700)]),
        (third, vec![(8, -800), (9, -900)]),
        (lone, vec![(10, -1_000)]),
    ];
    for (target, rows) in &imports {
        let up = imported(&worker, *target, rows);
        void_all(&worker, &up);
    }
    raise(&worker);
    exec(
        &worker,
        "UPDATE accounts SET active = 0 WHERE id = ?1",
        params![third.as_uuid()],
    );

    let (_raw, payload) = restore_item(&worker);
    assert!(payload["held_batches"].as_array().unwrap().is_empty());
    let preview = &payload["restore_preview"];
    assert_eq!(preview["status"], "verified", "{preview}");
    assert_eq!(preview["rows"].as_u64(), Some(10));
    let listed = preview["targets"].as_array().unwrap();
    assert_eq!(
        targets(preview),
        [(first, 4_u64), (second, 3), (third, 2), (lone, 1)]
            .map(|(id, rows)| (id.as_uuid().to_string(), rows))
            .to_vec(),
        "rows descending"
    );

    // Each of the three that share a name lists the other two, with their type, role and state,
    // sorted by account id. The account with a name of its own lists none.
    let facts = [
        (first, "checking", true),
        (second, "savings", true),
        (third, "checking", false),
    ];
    for (id, _, _) in &facts {
        let own = id.as_uuid().to_string();
        let mut others: Vec<(String, &str, bool)> = facts
            .iter()
            .map(|(other, subtype, active)| (other.as_uuid().to_string(), *subtype, *active))
            .filter(|(other, _, _)| *other != own)
            .collect();
        others.sort();
        let expected: Vec<Value> = others
            .iter()
            .map(|(other, subtype, active)| {
                json!({
                    "account_id": other,
                    "account_subtype": subtype,
                    "account_cashflow_role": "liquid_cash",
                    "account_active": active,
                })
            })
            .collect();
        assert_eq!(
            target_of(listed, *id)["same_name_accounts"],
            Value::Array(expected),
            "the other accounts that share {own}'s name"
        );
    }
    assert_eq!(
        target_of(listed, lone)["same_name_accounts"],
        json!([]),
        "a unique name lists no other account"
    );

    // A target carries the account as it is now, in the shipped vocabulary.
    let renamed = target_of(listed, second);
    assert_eq!(renamed["account_name"], " account a ");
    assert_eq!(renamed["account_subtype"], "savings");
    assert_eq!(renamed["account_cashflow_role"], "liquid_cash");
    assert_eq!(renamed["account_active"].as_bool(), Some(true));
    let archived = target_of(listed, third);
    assert_eq!(archived["account_name"], "ACCOUNT A");
    assert_eq!(archived["account_active"].as_bool(), Some(false));
}

/// The byte span of the one member `,"key":<value>` of `raw` that sits `depth` objects or arrays
/// deep (the payload's own object is depth 1; the one held batch's object is depth 3): the comma
/// that opens the member, the key, and exactly one complete value after it. `raw` is scanned as
/// text and never parsed into another shape, so nothing but the span is judged. A member that is
/// missing, repeated or at another depth is a failure.
fn member_span(raw: &str, key: &str, depth: usize) -> std::ops::Range<usize> {
    let token = format!(",\"{key}\":");
    let mut found: Vec<(usize, usize)> = Vec::new();
    let mut level = 0_usize;
    let mut in_string = false;
    let mut escaped = false;
    for (at, byte) in raw.bytes().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' | b'[' => level += 1,
            b'}' | b']' => level -= 1,
            b',' if raw[at..].starts_with(&token) => found.push((at, level)),
            _ => {}
        }
    }
    assert_eq!(
        found.len(),
        1,
        "exactly one `{key}` member is in the payload: {raw}"
    );
    let (start, level) = found[0];
    assert_eq!(level, depth, "`{key}` is in the wrong object: {raw}");
    let value = start + token.len();
    let mut values = serde_json::Deserializer::from_str(&raw[value..]).into_iter::<Value>();
    values
        .next()
        .expect("a value follows the key")
        .expect("the value is complete JSON");
    start..value + values.byte_offset()
}

#[test]
fn names_are_escaped_and_the_shipped_keys_keep_their_order() {
    let rows: [(u32, i64); 2] = [(1, -700), (2, -900)];
    let f = fixture(&rows);
    let name = "A \"quoted\" back\\slash\nnew line é";
    exec(
        &f.worker,
        "UPDATE accounts SET name = ?1 WHERE id = ?2",
        params![name, f.a.as_uuid()],
    );

    let (raw, payload) = restore_item(&f.worker);
    assert!(
        !raw.contains('\n'),
        "a newline in a name is escaped, never written raw: {raw}"
    );
    assert_eq!(
        payload["restore_preview"]["targets"][0]["account_name"], name,
        "the name survives the round trip"
    );

    // The shipped payload of this vault, from the generator's format before the preview: every
    // field in its place, the one held batch ending `"held_rows":2}` and the payload `]}`.
    let shipped = format!(
        "{{\"question_id\":\"{}\",\"generation\":1,\"file_name\":null,\"voided_rows\":2,\
         \"state\":\"pending\",\"outcome\":null,\"claimed_batch_id\":null,\
         \"own_answer_lost\":false,\"held_batches\":[{{\"batch_id\":\"{}\",\
         \"source_name\":null,\"held_rows\":2}}]}}",
        question_id(&f.worker),
        f.held.batch.as_uuid(),
    );

    // Take the three new members out of the raw payload, each one with its leading comma and its
    // one complete value, and nothing else: what is left must be the shipped payload to the byte,
    // so a field added after a new member, a reordered or repeated member, or a changed delimiter
    // is a difference.
    let uploaded_at = member_span(&raw, "uploaded_at", 3);
    let import_preview = member_span(&raw, "import_preview", 3);
    let restore_preview = member_span(&raw, "restore_preview", 1);
    assert!(raw[uploaded_at.clone()].starts_with(",\"uploaded_at\":\""));
    assert!(raw[import_preview.clone()].starts_with(",\"import_preview\":{"));
    assert!(raw[restore_preview.clone()].starts_with(",\"restore_preview\":{"));
    let mut spans = [uploaded_at, import_preview, restore_preview];
    spans.sort_by_key(|span| std::cmp::Reverse(span.start));
    let mut residual = raw.clone();
    for span in spans {
        residual.replace_range(span, "");
    }
    assert_eq!(
        residual, shipped,
        "without the new members the payload is the shipped one, byte for byte"
    );

    // The new members are only appended: after the shipped fields of their own object, in order.
    let at = |key: &str| {
        raw.find(key)
            .unwrap_or_else(|| panic!("{key} is in the payload: {raw}"))
    };
    let appended = [
        "\"held_rows\":",
        "\"uploaded_at\":",
        "\"import_preview\":",
        "\"restore_preview\":",
    ]
    .map(at);
    assert!(
        appended.windows(2).all(|pair| pair[0] < pair[1]),
        "new keys come after the shipped ones: {raw}"
    );
}

/// The read cost of the two previews on one question at 2,000 rows: a measurement, not a check.
/// One file F of 2,000 rows imported into account A through the shipped planner and commit (a
/// distinct fingerprint and amount per row, posted over 324 days), all voided; account B's 3,000
/// active rows from two other files, committed the same way; and F held for account B with the
/// same 2,000 rows, uncommitted. The fixture is read back from the vault before any time is taken.
/// On one read connection opened before timing, after one warm-up of each, nine alternating runs
/// of the shipped derivation (`restore_questions_on`) and of the Money Inbox generator (shipped
/// plus the previews). The overhead is the difference of the medians, and the stop is 100 ms.
/// `cargo test -p db-worker --lib -- --ignored --nocapture --test-threads=1
/// the_restore_preview_read_cost_at_2000_rows`
#[test]
#[ignore = "a measurement, not a check"]
fn the_restore_preview_read_cost_at_2000_rows() {
    const ROWS: u32 = 2_000;
    const HISTORY: u32 = 3_000;
    let (_dir, worker) = worker();
    let a = account(&worker, "Account A");
    let b = account(&worker, "Account B");

    // File F in account A: staged, then committed row by row through the planner, then voided.
    let (original, staged) = stage_file(&worker, FINGERPRINT, a, cost_rows(0, ROWS, 100, "fp"));
    commit_file(&worker, &staged);
    void_file(&worker, &original);
    raise(&worker);

    // Account B's history: two other files of the same source type, each numbered from 1.
    let mut history = Vec::new();
    for (digit, first) in [("1", 0), ("2", HISTORY / 2)] {
        let fingerprint = format!("sha256:{}", digit.repeat(64));
        let rows = cost_rows(first, HISTORY / 2, 100_000, "history");
        let (file, staged) = stage_file(&worker, &fingerprint, b, rows);
        commit_file(&worker, &staged);
        history.push(file);
    }

    // The same file, held for account B: not committed.
    let (held, _) = stage_file(&worker, FINGERPRINT, b, cost_rows(0, ROWS, 100, "fp"));

    let conn = worker.read_connection().unwrap();

    // The fixture is what the comparator names, as persisted.
    assert_cost_vault(&conn, &original, &history, &held);

    // Both previews verified at this size, before any time is read: one pending question, its one
    // held upload, A's 2,000 rows to restore and B's 2,000 to import, none left out.
    let items = crate::money_inbox::restore_question_items(&conn).unwrap();
    assert_eq!(items.len(), 1);
    let payload: Value = serde_json::from_str(&items[0].payload_json).unwrap();
    assert_eq!(payload["state"], "pending", "{payload}");
    assert_eq!(payload["voided_rows"].as_u64(), Some(u64::from(ROWS)));
    let restore = &payload["restore_preview"];
    assert_eq!(restore["status"], "verified", "{restore}");
    assert_eq!(restore["rows"].as_u64(), Some(u64::from(ROWS)));
    assert_eq!(
        targets(restore),
        vec![(a.as_uuid().to_string(), u64::from(ROWS))]
    );
    let held_batch = only_batch(&payload);
    assert_eq!(held_batch["batch_id"], held.batch.as_uuid().to_string());
    assert_eq!(held_batch["held_rows"].as_u64(), Some(u64::from(ROWS)));
    let import = &held_batch["import_preview"];
    assert_eq!(import["status"], "verified", "{import}");
    assert_eq!(import["rows"].as_u64(), Some(u64::from(ROWS)));
    assert_eq!(import["not_imported_rows"].as_u64(), Some(0), "{import}");
    assert_eq!(
        targets(import),
        vec![(b.as_uuid().to_string(), u64::from(ROWS))]
    );

    // One warm-up of each, then nine alternating runs.
    let questions = crate::file_import::restore_questions_on(&conn).unwrap();
    assert_eq!(questions.len(), 1);
    let mut shipped: Vec<Duration> = Vec::new();
    let mut previewed: Vec<Duration> = Vec::new();
    for _ in 0..9 {
        let started = Instant::now();
        let questions = crate::file_import::restore_questions_on(&conn).unwrap();
        shipped.push(started.elapsed());
        assert_eq!(questions.len(), 1);
        let started = Instant::now();
        let items = crate::money_inbox::restore_question_items(&conn).unwrap();
        previewed.push(started.elapsed());
        assert_eq!(items.len(), 1);
    }
    let baseline = median_ms(shipped);
    let with_preview = median_ms(previewed);
    println!(
        "MEASURED restore preview: baseline {baseline:.1} ms, with preview {with_preview:.1} ms, \
         overhead {:.1} ms",
        with_preview - baseline
    );
}

fn median_ms(mut samples: Vec<Duration>) -> f64 {
    samples.sort();
    samples[samples.len() / 2].as_secs_f64() * 1_000.0
}
