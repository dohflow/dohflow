//! Original direct writers must leave the same ownership evidence as dispatch.

use super::{account, count, import_image, stage, when, worker, CONNECTION, FINGERPRINT};
use crate::{DbError, DbWorker};
use core_money::{Currency, Money};
use importer_core::{ParsedAccount, ParsedBalance, ParsedBatch, ParsedRecord, ParsedTransaction};
use std::collections::BTreeMap;
use uuid::Uuid;

fn connector(worker: &DbWorker) -> (core_ledger::SourceBatchId, core_ledger::SourceRecordId) {
    let (batch, prior, _) = stage(
        worker,
        "simplefin",
        None,
        Some(Uuid::from_u128(CONNECTION)),
        Some("prior"),
        "{}",
    );
    (batch, prior)
}

#[test]
fn connector_run_binds_the_actual_parser_row_without_finishing_or_qualifying() {
    let (_dir, worker) = worker();
    let batch = connector(&worker).0.as_uuid();
    worker
        .record_connector_run(batch, "simplefin", "1", 2)
        .unwrap();
    assert_eq!(count(&worker, "SELECT count(*) FROM parser_runs"), 1);
    assert_eq!(
        count(
            &worker,
            "SELECT count(*) FROM private_import_members m
        JOIN private_imports p USING(vault_id,batch_id)
        JOIN parser_runs r ON r.id=m.member_id AND r.source_batch_id=p.batch_id
        WHERE m.kind='parser_run' AND m.direct_writer='record_connector_run'
          AND m.owner_id=p.batch_id AND m.ordinal=p.revision
          AND p.phase='open' AND p.qualifying_member_id IS NULL"
        ),
        1
    );
}

#[test]
fn connector_run_member_fault_rolls_back_the_run_and_revision() {
    let (_dir, worker) = worker();
    let batch = connector(&worker).0.as_uuid();
    let before = import_image(&worker);
    worker
        .lock()
        .conn
        .execute_batch(
            "CREATE TEMP TRIGGER fail_run BEFORE INSERT ON private_import_members
        WHEN NEW.kind='parser_run' BEGIN SELECT RAISE(ABORT,'run fault'); END;",
        )
        .unwrap();
    let error = worker
        .record_connector_run(batch, "simplefin", "1", 2)
        .unwrap_err();
    assert!(error.to_string().contains("run fault"), "{error:?}");
    assert_eq!(import_image(&worker), before);
}

// The first record aliases a prior Attach. The second is new. Keep the EUR
// balance staged on a USD account so promotion is not part of this operation.
fn parsed(format: &str, prior: Uuid) -> ParsedBatch {
    let day = when().date_naive();
    ParsedBatch {
        source_format: format.to_owned(),
        accounts: vec![ParsedAccount {
            external_id: Some("A".into()),
            external_name: Some("Checking".into()),
            external_number_hash: None,
            proposed_subtype: None,
            currency: None,
        }],
        records: vec![
            ParsedRecord {
                external_id: Some("prior".into()),
                source_hash: format!("sha256:{prior}"),
                normalized_json: "{}".into(),
                parse_confidence_bps: Some(10_000),
                transaction: Some(ParsedTransaction {
                    posted_date: day,
                    transaction_date: None,
                    raw_date: day.to_string(),
                    date_confidence_bps: 10_000,
                    amount: Money::new(-120, Currency::Usd),
                    description: None,
                    category: None,
                    normalized_merchant: None,
                    external_account: Some("A".into()),
                    txn_fingerprint: "txn-1".into(),
                }),
                balance: None,
            },
            ParsedRecord {
                external_id: Some("balance".into()),
                source_hash: "sha256:balance".into(),
                normalized_json: "{}".into(),
                parse_confidence_bps: Some(10_000),
                transaction: None,
                balance: Some(ParsedBalance {
                    observed_at: day,
                    amount: Money::new(500, Currency::Eur),
                    external_account: Some("A".into()),
                }),
            },
        ],
        warnings: vec![],
        skipped: vec![],
    }
}

fn check_inventory(worker: &DbWorker, prior: Uuid, writer: &str) {
    assert_eq!(count(worker, "SELECT count(*) FROM source_records"), 2);
    assert_eq!(count(worker, "SELECT count(*) FROM staged_transactions"), 1);
    assert_eq!(count(worker, "SELECT count(*) FROM staged_balances"), 1);
    assert_eq!(count(worker, "SELECT count(*) FROM staged_accounts"), 1);
    let guard = worker.lock();
    let owned: i64 = guard.conn.query_row(
        "WITH expected(kind,id,parent) AS (
           SELECT 'staged_account',id,source_batch_id FROM staged_accounts
           UNION ALL SELECT 'staged_transaction',id,source_record_id FROM staged_transactions WHERE source_record_id=?1
           UNION ALL SELECT 'record',id,source_batch_id FROM source_records WHERE id<>?1
           UNION ALL SELECT 'staged_balance',id,source_record_id FROM staged_balances WHERE source_record_id<>?1
         ) SELECT count(*) FROM expected e JOIN private_import_members m
           ON m.kind=e.kind AND m.member_id=e.id AND m.owner_id=e.parent
         JOIN private_imports p USING(vault_id,batch_id)
         JOIN private_import_members original USING(vault_id,batch_id)
         WHERE original.kind='record' AND original.member_id=?1
           AND original.originating_command_id IS NOT NULL AND original.owner_id=p.batch_id
           AND m.direct_writer=?2 AND p.phase='open' AND p.qualifying_member_id IS NULL
           AND m.ordinal>original.ordinal AND m.ordinal<=p.revision",
        rusqlite::params![prior, writer],
        |row| row.get(0),
    ).unwrap();
    assert_eq!(owned, 4, "{writer}");
}

#[test]
fn file_staging_tracks_direct_children_and_preserves_the_attach_owner() {
    for routed in [false, true] {
        let (_dir, worker) = worker();
        let target = account(&worker, "Checking").as_uuid();
        let (batch, prior, _) = stage(&worker, "csv", Some(FINGERPRINT), None, Some("prior"), "{}");
        let input = parsed("csv", prior.as_uuid());
        if routed {
            let map = BTreeMap::from([("A".to_owned(), target)]);
            let (ids, skipped) = worker
                .stage_parsed_batch_routed(batch.as_uuid(), &input, &map)
                .unwrap();
            assert_eq!((ids.len(), skipped), (1, 0));
        } else {
            assert_eq!(
                worker
                    .stage_parsed_batch(batch.as_uuid(), &input, target)
                    .unwrap()
                    .len(),
                1
            );
        }
        check_inventory(&worker, prior.as_uuid(), "stage_parsed_batch");
    }
}

#[test]
fn sync_staging_tracks_direct_children_and_preserves_the_attach_owner() {
    let (_dir, worker) = worker();
    let map = BTreeMap::from([("A".to_owned(), account(&worker, "Checking").as_uuid())]);
    let (batch, prior) = connector(&worker);
    let input = parsed("simplefin", prior.as_uuid());
    let (ids, skipped) = worker
        .stage_sync_batch(batch.as_uuid(), &input, &map)
        .unwrap();
    assert_eq!((ids.len(), skipped), (1, 0));
    check_inventory(&worker, prior.as_uuid(), "stage_sync_batch");
}

#[test]
fn late_staging_member_fault_rolls_back_the_whole_file_pass() {
    let (_dir, worker) = worker();
    let target = account(&worker, "Checking").as_uuid();
    let (batch, prior, _) = stage(&worker, "csv", Some(FINGERPRINT), None, Some("prior"), "{}");
    let before = import_image(&worker);
    worker
        .lock()
        .conn
        .execute_batch(
            "CREATE TEMP TRIGGER fail_balance BEFORE INSERT ON private_import_members
        WHEN NEW.kind='staged_balance' BEGIN SELECT RAISE(ABORT,'balance fault'); END;",
        )
        .unwrap();
    let error = worker
        .stage_parsed_batch(batch.as_uuid(), &parsed("csv", prior.as_uuid()), target)
        .unwrap_err();
    assert!(error.to_string().contains("balance fault"), "{error:?}");
    assert_eq!(import_image(&worker), before);
    assert_eq!(count(&worker, "SELECT count(*) FROM staged_accounts"), 0);
    assert_eq!(
        count(&worker, "SELECT count(*) FROM staged_transactions"),
        0
    );
    assert_eq!(count(&worker, "SELECT count(*) FROM staged_balances"), 0);
}

#[test]
fn failed_input_refuses_both_direct_connector_writers() {
    let (_dir, worker) = worker();
    let map = BTreeMap::from([("A".to_owned(), account(&worker, "Checking").as_uuid())]);
    let (batch, prior) = connector(&worker);
    worker
        .lock()
        .conn
        .execute("UPDATE private_imports SET phase='failed'", [])
        .unwrap();
    let before = import_image(&worker);
    assert!(matches!(
        worker.record_connector_run(batch.as_uuid(), "simplefin", "1", 2),
        Err(DbError::PrivateImportClosed)
    ));
    assert!(matches!(
        worker.stage_sync_batch(batch.as_uuid(), &parsed("simplefin", prior.as_uuid()), &map),
        Err(DbError::PrivateImportClosed)
    ));
    assert_eq!(import_image(&worker), before);
    assert_eq!(count(&worker, "SELECT count(*) FROM staged_accounts"), 0);
}
