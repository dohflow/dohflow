//! The read-only restore preview on the derived `restore_question` payload (`personal-cfo-0g528.3`,
//! S3c part 3a): the destination accounts and the row counts that a restore and an import would
//! produce, derived on read from the rows the two actions read, with a status that keeps "not
//! known" apart from "known zero". Fixtures are synthetic. States the app cannot produce are built
//! with direct SQL on the shipped fixtures of `restore_question.rs`.

use std::time::{Duration, Instant};

use core_ledger::{AccountId, SourceBatchId, SourceRecordId, TransactionId};
use core_money::{Currency, Money};
use rusqlite::params;
use serde_json::{json, Value};
use uuid::Uuid;

use super::import_identity::{account, when};
use super::restore_question::{confirm, imported, question_id, raise, upload, void, Upload};
use super::{liquid_subtype_cmd, meta, worker};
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

/// `count` rows committed into `target` from one upload of no particular file (a batch with no file
/// fingerprint, so no row of it is a copy of the file's rows), each with the staging row a commit
/// leaves behind.
fn commit_history(worker: &DbWorker, target: AccountId, count: u32) {
    let batch = SourceBatchId::new();
    worker
        .dispatch(
            meta(),
            WriteCommand::CreateSourceBatch {
                id: batch,
                source_type: "csv".to_owned(),
                source_name: None,
                file_fingerprint: None,
                parser_version: None,
                connector_connection_id: None,
            },
        )
        .unwrap();
    let mut committed = Vec::new();
    for ordinal in 1..=count {
        let record = SourceRecordId::new();
        let ledger = Uuid::now_v7();
        let minor = -i64::from(ordinal) - 100_000;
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
        worker
            .dispatch(
                meta(),
                WriteCommand::CommitImportedTransaction {
                    transaction_id: TransactionId::from_uuid(ledger),
                    account_id: target,
                    source_record_id: record,
                    occurred_at: when(),
                    amount: Money::new(minor, Currency::Usd),
                    counterparty: None,
                    memo: None,
                    transaction_date: None,
                    category_id: None,
                    forced: false,
                    identity: None,
                    authorization: None,
                },
            )
            .unwrap();
        committed.push((record, ledger, minor, ordinal));
    }
    let conn = worker.read_connection().unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    for (record, ledger, minor, ordinal) in committed {
        let fingerprint = format!("history|{ordinal}");
        let staged = crate::ingestion::stage_transaction(
            &tx,
            &crate::ingestion::NewStagedTransaction {
                source_record_id: record.as_uuid(),
                proposed_account_id: Some(target.as_uuid()),
                posted_at: "2026-02-10",
                transaction_date: None,
                amount_minor: minor,
                currency: "USD",
                normalized_merchant: None,
                description: None,
                imported_category: None,
                txn_fingerprint: &fingerprint,
                row_ordinal: i64::from(ordinal),
            },
        )
        .unwrap();
        tx.execute(
            "UPDATE staged_transactions SET commit_status = 'committed',
                    committed_transaction_id = ?1
              WHERE id = ?2",
            params![ledger, staged],
        )
        .unwrap();
    }
    tx.commit().unwrap();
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

    // The shipped keys keep their name, value and position, byte for byte.
    let shipped = format!(
        "{{\"question_id\":\"{}\",\"generation\":1,\"file_name\":null,\"voided_rows\":2,\
         \"state\":\"pending\",\"outcome\":null,\"claimed_batch_id\":null,\
         \"own_answer_lost\":false,\"held_batches\":[{{\"batch_id\":\"{}\",\
         \"source_name\":null,\"held_rows\":2,",
        question_id(&f.worker),
        f.held.batch.as_uuid(),
    );
    assert!(
        raw.starts_with(&shipped),
        "the shipped prefix changed: {raw}"
    );
    // The new keys are only appended inside their objects.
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
/// One file of 2,000 rows imported into account A, all voided, and the same file held for account
/// B, which already holds 3,000 committed rows of other uploads of the same source type. On one
/// read connection opened before timing, after one warm-up of each, nine alternating runs of the
/// shipped derivation (`restore_questions_on`) and of the Money Inbox generator (shipped plus the
/// previews). The overhead is the difference of the medians, and the stop is 100 ms.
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

    let file_rows: Vec<(u32, i64)> = (1..=ROWS).map(|n| (n, -i64::from(n) - 100)).collect();
    let original = imported(&worker, a, &file_rows);
    void_all(&worker, &original);
    raise(&worker);

    // Account B's history: committed rows of another upload, so the dedupe layers have something
    // to read.
    commit_history(&worker, b, HISTORY);

    // The same file, held for account B.
    hold(&worker, b, &file_rows);

    let conn = worker.read_connection().unwrap();

    // Both previews verified at this size, before any time is read.
    let items = crate::money_inbox::restore_question_items(&conn).unwrap();
    assert_eq!(items.len(), 1);
    let payload: Value = serde_json::from_str(&items[0].payload_json).unwrap();
    let restore = &payload["restore_preview"];
    assert_eq!(restore["status"], "verified", "{restore}");
    assert_eq!(restore["rows"].as_u64(), Some(u64::from(ROWS)));
    let import = &payload["held_batches"][0]["import_preview"];
    assert_eq!(import["status"], "verified", "{import}");
    assert_eq!(import["rows"].as_u64(), Some(u64::from(ROWS)));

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
