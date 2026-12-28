//! Original direct writers must leave the same ownership evidence as dispatch.

use super::{account, count, import_image, stage, when, worker, CONNECTION, FINGERPRINT};
use crate::{DbError, DbWorker};
use core_money::{Currency, Money};
use importer_core::{ParsedAccount, ParsedBalance, ParsedBatch, ParsedRecord, ParsedTransaction};
use std::collections::BTreeMap;
use uuid::Uuid;

#[test]
fn producer_finish_requires_the_exact_revision_and_binds_the_complete_input() {
    let (_dir, worker) = worker();
    let batch = connector(&worker).0;
    let update = super::workflow_update(batch);
    worker.dispatch(super::meta(), update.clone()).unwrap();
    let old = worker.import_revision(batch.as_uuid()).unwrap();
    worker
        .record_connector_run(batch.as_uuid(), "simplefin", "1", 1)
        .unwrap();
    let before = import_image(&worker);
    let finish = super::meta();
    assert!(matches!(
        worker.finish_import(finish.clone(), update.clone(), old),
        Err(DbError::PrivateImportHistory)
    ));
    assert_eq!(before, import_image(&worker));
    let revision = worker.import_revision(batch.as_uuid()).unwrap();
    worker
        .finish_import(finish.clone(), update.clone(), revision)
        .unwrap();
    assert_eq!(count(&worker,"SELECT count(*) FROM private_imports WHERE phase='finished' AND record_count=1 AND run_count=1 AND length(input_digest)=32 AND qualifying_member_id IS NULL"),1);
    assert!(matches!(
        worker.finish_import(finish, update.clone(), revision),
        Ok(crate::Outcome::Replayed { .. })
    ));
    assert!(matches!(
        worker.record_connector_run(batch.as_uuid(), "simplefin", "1", 1),
        Err(DbError::PrivateImportClosed)
    ));
    worker.dispatch(super::meta(), update).unwrap();
}

fn late_attach(batch_id: core_ledger::SourceBatchId) -> crate::WriteCommand {
    crate::WriteCommand::AttachSourceRecord {
        id: core_ledger::SourceRecordId::new(),
        batch_id,
        external_id: Some("late".into()),
        source_hash: "sha256:late".into(),
        normalized_json: "{}".into(),
        parse_confidence_bps: Some(10_000),
    }
}

#[test]
fn missing_finished_parent_holds_run_and_attach_atomically() {
    let (_dir, worker) = worker();
    let batch = connector(&worker).0;
    let revision = worker.import_revision(batch.as_uuid()).unwrap();
    worker
        .finish_import(super::meta(), super::workflow_update(batch), revision)
        .unwrap();
    let removed = worker
        .lock()
        .conn
        .execute(
            "DELETE FROM private_imports WHERE batch_id=?1 AND phase='finished'",
            [batch.as_uuid()],
        )
        .unwrap();
    assert_eq!(removed, 1);
    assert!(count(&worker, "SELECT count(*) FROM private_import_members") > 0);
    let before = import_image(&worker);
    assert!(matches!(
        worker.record_connector_run(batch.as_uuid(), "simplefin", "1", 1),
        Err(DbError::PrivateImportHistory)
    ));
    assert_eq!(import_image(&worker), before);
    assert!(matches!(
        worker.dispatch(super::meta(), late_attach(batch)),
        Err(DbError::PrivateImportHistory)
    ));
    assert_eq!(import_image(&worker), before);
}

#[test]
fn untracked_batch_accepts_run_and_attach_without_acquiring_local_history() {
    let (_dir, worker) = worker();
    let batch = core_ledger::SourceBatchId::new();
    worker
        .lock()
        .conn
        .execute(
            "INSERT INTO source_batches (id, source_type, created_at, updated_at)
             VALUES (?1, 'simplefin', '2026-03-04T12:00:00Z', '2026-03-04T12:00:00Z')",
            [batch.as_uuid()],
        )
        .unwrap();
    worker
        .record_connector_run(batch.as_uuid(), "simplefin", "1", 1)
        .unwrap();
    worker.dispatch(super::meta(), late_attach(batch)).unwrap();
    assert_eq!(count(&worker, "SELECT count(*) FROM parser_runs"), 1);
    assert_eq!(count(&worker, "SELECT count(*) FROM source_records"), 1);
    assert_eq!(count(&worker, "SELECT count(*) FROM private_imports"), 0);
    assert_eq!(
        count(&worker, "SELECT count(*) FROM private_import_members"),
        0
    );
}

#[test]
fn a_failed_producer_is_terminal_without_a_finished_inventory() {
    let (_dir, worker) = worker();
    let batch = connector(&worker).0;
    let mut update = super::workflow_update(batch);
    let crate::WriteCommand::UpdateBatchState { status, .. } = &mut update else {
        unreachable!()
    };
    *status = "failed".into();
    let revision = worker.import_revision(batch.as_uuid()).unwrap();
    worker
        .finish_import(super::meta(), update, revision)
        .unwrap();
    assert_eq!(
        count(
            &worker,
            "SELECT count(*) FROM private_imports WHERE phase='failed'
        AND input_digest IS NULL AND qualifying_member_id IS NULL"
        ),
        1
    );
    assert!(matches!(
        worker.record_connector_run(batch.as_uuid(), "simplefin", "1", 1),
        Err(DbError::PrivateImportClosed)
    ));
}

#[test]
fn finish_refuses_changed_input_and_rolls_back_the_status_and_memo() {
    for sql in [
        "UPDATE source_records SET normalized_json='changed'",
        "UPDATE source_batches SET source_name='changed'",
        "CREATE TEMP TRIGGER stop_finish BEFORE UPDATE OF phase ON private_imports
         BEGIN SELECT RAISE(ABORT,'finish fault'); END;",
    ] {
        let (_dir, worker) = worker();
        let batch = connector(&worker).0;
        let revision = worker.import_revision(batch.as_uuid()).unwrap();
        worker.lock().conn.execute_batch(sql).unwrap();
        let before = import_image(&worker);
        let err = worker
            .finish_import(super::meta(), super::workflow_update(batch), revision)
            .unwrap_err();
        if sql.starts_with("CREATE") {
            assert!(err.to_string().contains("finish fault"));
        } else {
            assert!(matches!(err, DbError::PrivateImportHistory));
        }
        assert_eq!(before, import_image(&worker));
        assert_eq!(
            count(
                &worker,
                "SELECT count(*) FROM source_batches WHERE status='parsing'"
            ),
            1
        );
    }
}

#[test]
fn direct_dedupe_preserves_the_requested_to_effective_record_edge() {
    let (_dir, worker) = worker();
    let target = account(&worker, "Checking").as_uuid();
    let (batch, prior, _) = stage(&worker, "csv", Some(FINGERPRINT), None, Some("prior"), "{}");
    worker
        .stage_parsed_batch(batch.as_uuid(), &parsed("csv", prior.as_uuid()), target)
        .unwrap();
    let effective: Uuid = worker.read_connection().unwrap().query_row(
        "SELECT owner_id FROM private_import_members WHERE kind='operation' AND batch_id=?1
           AND requested_id=member_id AND member_id<>owner_id AND direct_writer='stage_parsed_batch'",
        [batch.as_uuid()], |r|r.get(0)).unwrap();
    assert_eq!(effective, prior.as_uuid());
}

#[test]
fn raise_refuses_a_valid_append_between_the_upload_and_dispatch() {
    let (_dir, worker) = worker();
    let target = account(&worker, "Checking").as_uuid();
    let (batch, prior, _) = stage(&worker, "csv", Some(FINGERPRINT), None, Some("prior"), "{}");
    worker.lock().after_sync_staging = Some(|worker, batch| {
        worker
            .record_connector_run(batch, "simplefin", "1", 1)
            .unwrap();
    });
    let result = worker.stage_file_batch(
        batch.as_uuid(),
        &parsed("csv", prior.as_uuid()),
        &crate::FileImportTarget::Single(target),
        Some((super::meta(), FINGERPRINT.to_owned())),
    );
    assert!(matches!(result, Err(DbError::PrivateImportHistory)));
    assert_eq!(count(&worker, "SELECT count(*) FROM parser_runs"), 1);
    assert_eq!(
        count(&worker, "SELECT count(*) FROM staged_transactions"),
        1
    );
    assert_eq!(
        count(
            &worker,
            "SELECT count(*) FROM operation_log WHERE operation_type='raise_restore_question'"
        ),
        0
    );
}

#[test]
fn staged_commit_refuses_a_changed_plan_input_before_qualification() {
    let (_dir, worker) = worker();
    let target = account(&worker, "Checking").as_uuid();
    let (batch, prior, _) = stage(&worker, "csv", Some(FINGERPRINT), None, Some("prior"), "{}");
    let ids = worker
        .stage_parsed_batch(batch.as_uuid(), &parsed("csv", prior.as_uuid()), target)
        .unwrap();
    worker
        .lock()
        .conn
        .execute_batch("UPDATE staged_transactions SET amount_minor=amount_minor+1")
        .unwrap();
    let before = import_image(&worker);
    assert!(matches!(
        worker.commit_staged(
            super::meta(),
            core_ledger::StagedTransactionId::from_uuid(ids[0]),
            true
        ),
        Err(DbError::PrivateImportHistory)
    ));
    assert_eq!(before, import_image(&worker));
}

#[test]
fn generic_staged_dispatch_records_flags_skips_and_only_qualifies_the_insert() {
    use crate::WriteCommand::{CommitStaged, SkipStaged};
    let (_dir, worker) = worker();
    let target = account(&worker, "Checking").as_uuid();
    for (force, skip, status, result) in [
        (true, false, "committed", "new_transaction"),
        (false, false, "flagged", "applied"),
        (false, true, "skipped", "applied"),
    ] {
        let (batch, prior, _) = stage(&worker, "csv", Some(FINGERPRINT), None, Some("prior"), "{}");
        let batch = batch.as_uuid();
        let staged = worker
            .stage_parsed_batch(batch, &parsed("csv", prior.as_uuid()), target)
            .unwrap()[0];
        let staged_transaction_id = core_ledger::StagedTransactionId::from_uuid(staged);
        let command = if skip {
            SkipStaged {
                staged_transaction_id,
            }
        } else {
            CommitStaged {
                staged_transaction_id,
                force,
            }
        };
        let meta = super::meta();
        let revision = worker.import_revision(batch).unwrap();
        worker.dispatch(meta.clone(), command.clone()).unwrap();
        let recorded: bool = worker.read_connection().unwrap().query_row(
            "SELECT EXISTS(SELECT 1 FROM private_imports p JOIN private_import_members m USING(vault_id,batch_id)
             JOIN staged_transactions s ON s.source_record_id=m.owner_id
             WHERE p.batch_id=?1 AND m.kind='command' AND m.member_id=?2 AND s.id=?3 AND m.owner_id=?4
               AND s.commit_status=?5 AND m.result=?6 AND m.ordinal=p.revision AND p.revision=?7
               AND json_extract(CAST(m.pre_effect_image AS TEXT),'$.staged_id')=?8
               AND json_extract(CAST(m.pre_effect_image AS TEXT),'$.outcome')=?5
               AND CASE WHEN ?5='committed' THEN p.qualifying_member_id=m.member_id
                 AND p.qualifying_record_id=m.owner_id AND p.qualifying_transaction_id=s.committed_transaction_id
                 AND p.qualifying_outcome=m.result ELSE p.qualifying_member_id IS NULL END)",
            rusqlite::params![batch,meta.command_id,staged,prior.as_uuid(),status,result,revision+1,staged.to_string()], |r|r.get(0)).unwrap();
        assert!(recorded, "{status}");
        let before = import_image(&worker);
        assert!(matches!(
            worker.dispatch(meta, command),
            Ok(crate::Outcome::Replayed { .. })
        ));
        assert_eq!(before, import_image(&worker));
    }
    assert_eq!(
        count(
            &worker,
            "SELECT count(*) FROM source_provenance_links WHERE relationship='created_from'"
        ),
        1
    );
}

#[test]
fn generic_staged_member_fault_rolls_back_the_row_money_and_memo() {
    let (_dir, worker) = worker();
    let target = account(&worker, "Checking").as_uuid();
    let (batch, prior, _) = stage(&worker, "csv", Some(FINGERPRINT), None, Some("prior"), "{}");
    let id = worker
        .stage_parsed_batch(batch.as_uuid(), &parsed("csv", prior.as_uuid()), target)
        .unwrap()[0];
    let staged_transaction_id = core_ledger::StagedTransactionId::from_uuid(id);
    let status = || {
        worker
            .read_connection()
            .unwrap()
            .query_row(
                "SELECT commit_status FROM staged_transactions WHERE id=?1",
                [id],
                |r| r.get::<_, String>(0),
            )
            .unwrap()
    };
    let old = status();
    let before = import_image(&worker);
    let money = count(&worker, "SELECT count(*) FROM ledger_transactions");
    worker.lock().conn.execute_batch("CREATE TEMP TRIGGER staged_fault BEFORE INSERT ON private_import_members BEGIN SELECT RAISE(ABORT,'staged fault'); END;").unwrap();
    for cmd in [
        crate::WriteCommand::CommitStaged {
            staged_transaction_id,
            force: true,
        },
        crate::WriteCommand::SkipStaged {
            staged_transaction_id,
        },
    ] {
        assert!(worker
            .dispatch(super::meta(), cmd)
            .unwrap_err()
            .to_string()
            .contains("staged fault"));
        assert_eq!(old, status());
        assert_eq!(before, import_image(&worker));
        assert_eq!(
            money,
            count(&worker, "SELECT count(*) FROM ledger_transactions")
        );
        assert_eq!(
            count(&worker, "SELECT count(*) FROM source_provenance_links"),
            0
        );
        assert_eq!(count(&worker, "SELECT count(*) FROM dedupe_decisions"), 0);
    }
}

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

fn promote(worker: &DbWorker, pair: bool) -> Result<(), DbError> {
    let map = BTreeMap::from([("A".to_owned(), account(worker, "Checking").as_uuid())]);
    let (batch, prior) = connector(worker);
    let mut input = parsed("simplefin", prior.as_uuid());
    input.records[1].balance.as_mut().unwrap().amount = Money::new(500, Currency::Usd);
    if pair {
        let mut second = input.records[1].clone();
        second.external_id = Some("second".into());
        second.source_hash = "sha256:second".into();
        let balance = second.balance.as_mut().unwrap();
        balance.observed_at = balance.observed_at.pred_opt().unwrap();
        balance.amount = Money::new(700, Currency::Usd);
        input.records.push(second);
    }
    let (ids, skipped) = worker.stage_sync_batch(batch.as_uuid(), &input, &map)?;
    assert_eq!((ids.len(), skipped), (1, 0));
    Ok(())
}

#[test]
fn promotions_bind_each_consumed_balance_in_order_without_qualifying() {
    let (_dir, worker) = worker();
    promote(&worker, true).unwrap();
    assert_eq!(count(&worker, "SELECT count(*) FROM staged_balances"), 0);
    assert_eq!(
        count(
            &worker,
            "SELECT count(*) FROM balance_observations
        WHERE source='connector_sync' AND source_record_id IS NULL"
        ),
        2
    );
    // The replicated observation cannot name local staging. Walk the local
    // command -> consumed balance -> effective record path instead.
    assert_eq!(
        count(
            &worker,
            "WITH promotions AS (
        SELECT *, row_number() OVER (ORDER BY op_seq) AS n FROM operation_log
        WHERE operation_type='record_connector_balance'
    ) SELECT count(*) FROM promotions l
      JOIN private_import_members c ON c.kind='command' AND c.member_id=l.command_id
      JOIN private_imports p USING(vault_id,batch_id)
      JOIN private_import_members s USING(vault_id,batch_id)
      JOIN source_records r ON r.id=s.owner_id AND r.source_batch_id=p.batch_id
      WHERE c.originating_command_id=l.command_id AND c.result='applied'
        AND c.correlation_id=l.correlation_id AND c.cause_id IS l.causation_id
        AND c.owner_id=s.member_id AND s.kind='staged_balance'
        AND s.direct_writer='stage_sync_batch' AND s.ordinal<c.ordinal
        AND c.ordinal=p.revision-2+l.n AND p.qualifying_member_id IS NULL AND p.phase='open'
        AND r.external_id=CASE l.n WHEN 1 THEN 'balance' WHEN 2 THEN 'second' END"
        ),
        2
    );
}

fn assert_only_staging_survives(worker: &DbWorker, revision_gap: i64) {
    assert_eq!(count(worker, "SELECT count(*) FROM staged_balances"), 1);
    assert_eq!(
        count(
            worker,
            "SELECT count(*) FROM balance_observations WHERE source='connector_sync'"
        ),
        0
    );
    assert_eq!(
        count(
            worker,
            "SELECT count(*) FROM operation_log WHERE operation_type='record_connector_balance'"
        ),
        0
    );
    assert_eq!(
        count(
            worker,
            "SELECT count(*) FROM command_idempotency_keys
        WHERE command_type='record_connector_balance'"
        ),
        0
    );
    assert_eq!(
        count(
            worker,
            "SELECT revision - (SELECT max(ordinal) FROM private_import_members)
        FROM private_imports"
        ),
        revision_gap
    );
    check_inventory(
        worker,
        worker
            .read_connection()
            .unwrap()
            .query_row(
                "SELECT id FROM source_records WHERE external_id='prior'",
                [],
                |r| r.get(0),
            )
            .unwrap(),
        "stage_sync_batch",
    );
    assert_eq!(
        count(
            worker,
            "SELECT count(*) FROM private_import_members WHERE kind='command'"
        ),
        2
    );
}

#[test]
fn consumption_fault_rolls_back_balance_command_but_not_staging() {
    let (_dir, worker) = worker();
    worker
        .lock()
        .conn
        .execute_batch(
            "CREATE TEMP TRIGGER fail_consume BEFORE DELETE ON staged_balances
         BEGIN SELECT RAISE(ABORT,'consume fault'); END;",
        )
        .unwrap();
    let error = promote(&worker, false).unwrap_err();
    assert!(error.to_string().contains("consume fault"), "{error:?}");
    assert_only_staging_survives(&worker, 0);
}

#[test]
fn promotion_rechecks_the_staged_content_binding() {
    let (_dir, worker) = worker();
    worker
        .lock()
        .conn
        .execute_batch(
            "CREATE TEMP TRIGGER changed_input AFTER INSERT ON private_import_members
         WHEN NEW.kind='staged_balance' BEGIN
           UPDATE staged_balances SET balance_minor=501 WHERE id=NEW.member_id;
         END;",
        )
        .unwrap();
    assert!(matches!(
        promote(&worker, false),
        Err(DbError::PrivateImportHistory)
    ));
    assert_only_staging_survives(&worker, 0);
    assert_eq!(
        count(&worker, "SELECT balance_minor FROM staged_balances"),
        501
    );
}

#[test]
fn promotion_refuses_a_revision_gap_after_the_last_staged_member() {
    let (_dir, worker) = worker();
    worker
        .lock()
        .conn
        .execute_batch(
            "CREATE TEMP TRIGGER revision_gap AFTER INSERT ON private_import_members
         WHEN NEW.kind='staged_balance' BEGIN
           UPDATE private_imports SET revision=revision+1 WHERE batch_id=NEW.batch_id;
         END;",
        )
        .unwrap();
    assert!(matches!(
        promote(&worker, false),
        Err(DbError::PrivateImportHistory)
    ));
    assert_only_staging_survives(&worker, 1);
}

#[test]
fn promotion_refuses_a_valid_append_between_staging_and_dispatch() {
    let (_dir, worker) = worker();
    let map = BTreeMap::from([("A".to_owned(), account(&worker, "Checking").as_uuid())]);
    let (batch, prior) = connector(&worker);
    let batch = batch.as_uuid();
    let mut input = parsed("simplefin", prior.as_uuid());
    input.records[1].balance.as_mut().unwrap().amount = Money::new(500, Currency::Usd);
    // A real second writer acquires the released lock. Its append leaves a
    // consistent tail, so comparing revision to max(ordinal) alone won't do.
    worker.lock().after_sync_staging = Some(|worker, batch| {
        worker
            .record_connector_run(batch, "simplefin", "1", 2)
            .unwrap();
    });
    let result = worker.stage_sync_batch(batch, &input, &map);
    assert!(matches!(result, Err(DbError::PrivateImportHistory)));
    assert_only_staging_survives(&worker, 0);
    assert_eq!(
        count(
            &worker,
            "SELECT count(*) FROM parser_runs r
        JOIN private_import_members m ON m.kind='parser_run' AND m.member_id=r.id
        JOIN private_imports p USING(vault_id,batch_id) WHERE m.ordinal=p.revision"
        ),
        1
    );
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
