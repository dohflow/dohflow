//! The commit rule of `CommitImportedTransaction` for a row that claims a cross-device identity
//! (`personal-cfo-0g528.3`, ADR 0074 Addendum J items 3 and 4; `dohflow-engine-5`): what apply
//! refuses, what it records, and what two commits of one identity make of each other.

use std::sync::Arc;

use chrono::{DateTime, TimeZone, Utc};
use core_ledger::{AccountId, SourceBatchId, SourceRecordId, TransactionId};
use core_money::{Currency, Money};
use sync_core::snapshot::verify;
use sync_core::status::EngineVersion;
use uuid::Uuid;

use super::{liquid_subtype_cmd, meta, seed_golden_vault, worker};
use crate::logical_export::{export_genesis_plaintext, ExportInput};
use crate::rebase::StepContext;
use crate::sync_bootstrap::{bootstrap_replica, ReplicaSource};
use crate::{
    AccountSubtype, DbError, DbWorker, ImportIdentityClaim, ImportIdentityComponents, RejectCode,
    WriteCommand,
};

mod direct;

const CONNECTION: u128 = 0x0198_c2c1_5f0a_7c3d_8a4e_9b1d_0000_0c01;
pub(super) const FINGERPRINT: &str =
    "sha256:2c30d6d4f9c6954bfc4f2e31460da5660e8d4aa9d893b6228eddc467516a6830";

pub(super) fn when() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 3, 4, 12, 0, 0).unwrap()
}

pub(super) fn key(worker: &DbWorker) -> core_ids::DerivedIdKey {
    core_ids::DerivedIdKey::for_vault(&worker.vault_id().unwrap())
}

pub(super) fn account(worker: &DbWorker, name: &str) -> AccountId {
    let id = AccountId::new();
    worker
        .dispatch(
            meta(),
            liquid_subtype_cmd(id, name, Some(AccountSubtype::Checking), 0),
        )
        .unwrap();
    id
}

/// A batch and one source record in it, dispatched as commands (so a replica can pull them).
fn stage(
    worker: &DbWorker,
    source_type: &str,
    fingerprint: Option<&str>,
    connection: Option<Uuid>,
    external_id: Option<&str>,
    normalized: &str,
) -> (SourceBatchId, SourceRecordId, Vec<WriteCommand>) {
    let batch = SourceBatchId::new();
    let record = SourceRecordId::new();
    let commands = vec![
        WriteCommand::CreateSourceBatch {
            id: batch,
            source_type: source_type.to_owned(),
            source_name: None,
            file_fingerprint: fingerprint.map(str::to_owned),
            parser_version: None,
            connector_connection_id: connection,
        },
        WriteCommand::AttachSourceRecord {
            id: record,
            batch_id: batch,
            external_id: external_id.map(str::to_owned),
            source_hash: format!("sha256:{}", record.as_uuid()),
            normalized_json: normalized.to_owned(),
            parse_confidence_bps: Some(10_000),
        },
    ];
    for command in &commands {
        worker.dispatch(meta(), command.clone()).unwrap();
    }
    (batch, record, commands)
}

/// The posted epoch every provider test record carries (2026-03-04 12:00 UTC).
const POSTED: i64 = 1_772_625_600;

fn simplefin_json(description: &str) -> String {
    simplefin_json_at(description, POSTED)
}

fn simplefin_json_at(description: &str, posted: i64) -> String {
    format!(r#"{{"account_key":"ACT-9","posted":{posted},"description":"{description}"}}"#)
}

/// A provider row: its batch, its record and the commit that claims the identity of
/// (connection, "ACT-9", `txn`). The commit's ledger id is the derived id.
pub(super) fn provider_row(
    worker: &DbWorker,
    account: AccountId,
    txn: &str,
    minor: i64,
    description: &str,
) -> (Vec<WriteCommand>, WriteCommand) {
    provider_row_posted(worker, account, txn, minor, description, POSTED)
}

/// [`provider_row`] for a record whose `posted` epoch is the given one.
fn provider_row_posted(
    worker: &DbWorker,
    account: AccountId,
    txn: &str,
    minor: i64,
    description: &str,
    posted: i64,
) -> (Vec<WriteCommand>, WriteCommand) {
    let connection = Uuid::from_u128(CONNECTION);
    let (_, record, staged) = stage(
        worker,
        "simplefin",
        None,
        Some(connection),
        Some(txn),
        &simplefin_json_at(description, posted),
    );
    let id = key(worker)
        .provider_txn_id(&connection, "ACT-9", txn)
        .unwrap();
    let commit = WriteCommand::CommitImportedTransaction {
        transaction_id: TransactionId::from_uuid(id),
        account_id: account,
        source_record_id: record,
        occurred_at: when(),
        amount: Money::new(minor, Currency::Usd),
        counterparty: None,
        memo: Some(description.to_owned()),
        transaction_date: None,
        category_id: None,
        forced: false,
        identity: Some(ImportIdentityClaim {
            identity_id: id,
            components: ImportIdentityComponents::Provider {
                connection_id: connection,
                provider_account_key: "ACT-9".to_owned(),
                provider_txn_id: txn.to_owned(),
            },
        }),
        authorization: None,
    };
    (staged, commit)
}

/// A file row: the commit for ordinal `ordinal` of the file `FINGERPRINT`, in a batch of its own (an
/// upload), with the ledger id of that batch and ordinal.
fn file_row(
    worker: &DbWorker,
    account: AccountId,
    ordinal: u32,
    minor: i64,
) -> (SourceBatchId, WriteCommand) {
    file_row_at(worker, account, ordinal, minor, when())
}

/// [`file_row`] for a row that commits as the given instant (its date is that instant's UTC day).
fn file_row_at(
    worker: &DbWorker,
    account: AccountId,
    ordinal: u32,
    minor: i64,
    occurred_at: DateTime<Utc>,
) -> (SourceBatchId, WriteCommand) {
    let (batch, record, _) = stage(worker, "csv", Some(FINGERPRINT), None, None, "{}");
    let fingerprint = core_ids::FileFingerprint::parse(FINGERPRINT).unwrap();
    let key = key(worker);
    let ledger_id = key
        .content_id(
            "txn.import",
            &[
                batch.as_uuid().as_bytes(),
                i64::from(ordinal).to_be_bytes().as_slice(),
            ],
        )
        .unwrap();
    let commit = WriteCommand::CommitImportedTransaction {
        transaction_id: TransactionId::from_uuid(ledger_id),
        account_id: account,
        source_record_id: record,
        occurred_at,
        amount: Money::new(minor, Currency::Usd),
        counterparty: None,
        memo: None,
        transaction_date: None,
        category_id: None,
        forced: false,
        identity: Some(ImportIdentityClaim {
            identity_id: key.file_row_id(&fingerprint, ordinal).unwrap(),
            components: ImportIdentityComponents::File {
                file_fingerprint: FINGERPRINT.to_owned(),
                row_ordinal: ordinal,
            },
        }),
        authorization: None,
    };
    (batch, commit)
}

pub(super) fn count(worker: &DbWorker, sql: &str) -> i64 {
    worker
        .read_connection()
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

pub(super) fn imported_transactions(worker: &DbWorker) -> i64 {
    count(
        worker,
        "SELECT COUNT(*) FROM ledger_transactions lt WHERE EXISTS (
             SELECT 1 FROM source_provenance_links pl
              WHERE pl.entity_id = lt.id AND pl.relationship = 'created_from')",
    )
}

pub(super) fn rejected(result: Result<crate::Outcome, DbError>) -> RejectCode {
    match result {
        Err(DbError::Rejected { code, .. }) => code,
        other => panic!("expected a deterministic rejection, got {other:?}"),
    }
}

#[test]
fn private_import_tracks_the_effective_record_and_direct_run_across_reopen() {
    let (dir, worker) = worker();
    let vault = worker.vault_id().unwrap();
    let (batch, record, _) = stage(&worker, "csv", Some(FINGERPRINT), None, None, "{}");
    let requested = SourceRecordId::new();
    let alias = meta();
    let attach = WriteCommand::AttachSourceRecord {
        id: requested,
        batch_id: batch,
        external_id: None,
        source_hash: format!("sha256:{}", record.as_uuid()),
        normalized_json: "{}".to_owned(),
        parse_confidence_bps: Some(10_000),
    };
    worker.dispatch(alias.clone(), attach.clone()).unwrap();
    worker
        .record_parser_run(
            batch.as_uuid(),
            &importer_core::ParserRunReport {
                plugin_id: "generic-csv",
                plugin_version: "1.0.0".into(),
                status: importer_core::RunStatus::Ok,
                bytes_in: 128,
                records_out: 1,
                limit_hit: None,
                duration_ms: 1,
            },
        )
        .unwrap();
    drop(worker);
    let worker = DbWorker::open(dir.path().join("test.vault"), super::KEY).unwrap();
    let conn = worker.read_connection().unwrap();
    let revision = || {
        conn.query_row(
            "SELECT p.revision FROM private_imports p
         JOIN private_import_epoch e ON e.vault_id=p.vault_id
         JOIN private_import_members c ON c.vault_id=p.vault_id AND c.batch_id=p.batch_id
         WHERE p.vault_id=?1 AND p.batch_id=?2 AND e.boundary_op_seq=0
           AND p.phase='open' AND p.qualifying_member_id IS NULL
           AND c.kind='command' AND c.member_id=p.create_command_id AND c.result='applied'",
            [vault, batch.as_uuid()],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
    };
    let before = revision();
    assert!(matches!(
        worker.dispatch(alias.clone(), attach).unwrap(),
        crate::Outcome::Replayed { .. }
    ));
    assert_eq!(revision(), before, "memo retry must not advance history");
    assert_eq!(count(&worker, "SELECT COUNT(*) FROM source_records"), 1);
    assert_eq!(
        count(
            &worker,
            "SELECT COUNT(*) FROM private_import_members WHERE kind='record'"
        ),
        1
    );
    let effective: Uuid = conn
        .query_row(
            "SELECT r.member_id FROM private_import_members c
         JOIN private_import_members r USING (vault_id,batch_id)
         WHERE c.kind='command' AND c.member_id=?1 AND c.requested_id=?2
           AND c.result='applied' AND c.owner_id=r.member_id AND r.kind='record'",
            [alias.command_id, requested.as_uuid()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(effective, record.as_uuid());
    assert_eq!(
        count(
            &worker,
            "SELECT COUNT(*) FROM private_import_members m
        JOIN parser_runs r ON r.id=m.member_id AND r.source_batch_id=m.batch_id
        WHERE m.kind='parser_run' AND m.direct_writer='record_parser_run'"
        ),
        1
    );
}

#[test]
fn private_import_keeps_each_original_match_even_when_the_merged_decision_already_exists() {
    type Decision = (
        String,
        Option<Uuid>,
        Option<String>,
        Option<Uuid>,
        Option<Uuid>,
    );
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    for (minor, result, qualifies) in [
        (-1234, "new_transaction", true),
        (-1234, "merged", true),
        (-1234, "merged", true),
        (-1300, "conflict", false),
        (-1234, "voided", false),
    ] {
        let (_, commit) = provider_row(&worker, account, "TXN-1", minor, "COFFEE");
        let WriteCommand::CommitImportedTransaction {
            transaction_id,
            source_record_id,
            ..
        } = &commit
        else {
            unreachable!()
        };
        if result == "voided" {
            worker
                .dispatch(
                    meta(),
                    WriteCommand::VoidTransaction {
                        transaction_id: *transaction_id,
                    },
                )
                .unwrap();
        }
        let issued = meta();
        worker.dispatch(issued.clone(), commit.clone()).unwrap();
        let conn = worker.read_connection().unwrap();
        let decision = || -> Decision {
            conn.query_row(
                "SELECT m.result,p.qualifying_member_id,p.qualifying_outcome,
                    p.qualifying_record_id,p.qualifying_transaction_id
               FROM private_imports p JOIN private_import_members m USING (vault_id,batch_id)
               JOIN source_records r ON r.source_batch_id=p.batch_id
              WHERE m.kind='command' AND m.member_id=?1 AND m.correlation_id=?2
                AND r.id=?3 AND p.phase='open'",
                [
                    issued.command_id,
                    issued.correlation_id,
                    source_record_id.as_uuid(),
                ],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap()
        };
        let actual = decision();
        assert!(matches!(
            worker.dispatch(issued.clone(), commit.clone()).unwrap(),
            crate::Outcome::Replayed { .. }
        ));
        assert_eq!(decision(), actual);
        assert_eq!(
            actual,
            (
                result.to_owned(),
                qualifies.then_some(issued.command_id),
                qualifies.then(|| result.to_owned()),
                qualifies.then_some(source_record_id.as_uuid()),
                qualifies.then_some(transaction_id.as_uuid())
            )
        );
    }
    assert_eq!(imported_transactions(&worker), 1);
    assert_eq!(
        count(
            &worker,
            "SELECT COUNT(*) FROM dedupe_decisions WHERE decision='merged'"
        ),
        1
    );
}

// Compare whole rows, including revision, qualification and the original evidence.
type ImportRow = Vec<rusqlite::types::Value>;

pub(super) fn import_image(worker: &DbWorker) -> [Vec<ImportRow>; 9] {
    let guard = worker.lock();
    [
        "SELECT * FROM source_batches ORDER BY id",
        "SELECT * FROM source_records ORDER BY id",
        "SELECT * FROM parser_runs ORDER BY id",
        "SELECT * FROM private_imports ORDER BY batch_id",
        "SELECT * FROM private_import_members ORDER BY batch_id,ordinal",
        "SELECT * FROM private_import_discards ORDER BY action_id",
        "SELECT * FROM operation_log ORDER BY op_seq",
        "SELECT * FROM command_idempotency_keys ORDER BY 1,2",
        "SELECT * FROM sync_outbox ORDER BY op_seq",
    ]
    .map(|sql| {
        let mut stmt = guard.conn.prepare(sql).unwrap();
        let rows = stmt
            .query_map([], |row| {
                (0..row.as_ref().column_count())
                    .map(|i| row.get(i))
                    .collect::<rusqlite::Result<ImportRow>>()
            })
            .unwrap();
        rows.collect::<rusqlite::Result<Vec<_>>>().unwrap()
    })
}

#[test]
fn private_import_errors_are_not_command_refusals_during_rebase() {
    for error in [
        DbError::PrivateImportHistory,
        DbError::PrivateImportInvariant,
        DbError::PrivateImportClosed,
        DbError::PrivateImportRetired,
    ] {
        assert!(!crate::rebase::is_command_refusal(&error), "{error:?}");
    }
    assert!(crate::rebase::is_command_refusal(
        &DbError::InvalidIdempotencyKey
    ));
}

#[test]
fn private_import_alias_digest_mismatch_rolls_back_the_command_member() {
    let (_dir, worker) = worker();
    // Exercise the existing outbox writer too, not only an always-empty table.
    worker
        .lock()
        .conn
        .execute_batch(
            "INSERT INTO sync_base (singleton,base_seq,base_digest,state,updated_at)
         VALUES (1,7,zeroblob(32),'Ready','2026-11-04T00:00:00Z')",
        )
        .unwrap();
    let (_, _, mut commands) = stage(&worker, "csv", Some(FINGERPRINT), None, None, "{}");
    let mut alias = commands.pop().unwrap();
    let WriteCommand::AttachSourceRecord { id, .. } = &mut alias else {
        unreachable!()
    };
    *id = SourceRecordId::new();
    worker.dispatch(meta(), alias.clone()).unwrap();
    assert!(count(&worker, "SELECT COUNT(*) FROM sync_outbox") > 0);
    assert_eq!(
        worker
            .lock()
            .conn
            .execute(
                "UPDATE private_import_members SET content_digest=zeroblob(32) WHERE kind='record'",
                [],
            )
            .unwrap(),
        1
    );
    let before = import_image(&worker);
    let error = worker.dispatch(meta(), alias).unwrap_err();
    assert_eq!(import_image(&worker), before);
    assert_eq!(error.apply_failure_code(), None);
    assert!(matches!(error, DbError::PrivateImportHistory), "{error:?}");
}

fn workflow_update(batch_id: SourceBatchId) -> WriteCommand {
    WriteCommand::UpdateBatchState {
        batch_id,
        status: "staged".to_owned(),
        staged_count: 1,
        committed_count: 0,
        skipped_count: 0,
    }
}

#[test]
fn private_import_closed_input_rolls_back_parser_run_but_allows_workflow() {
    for close in [
        "UPDATE private_imports SET phase='finished',input_digest=zeroblob(32),
         record_count=1,run_count=1",
        "UPDATE private_imports SET phase='failed'",
    ] {
        let (_dir, worker) = worker();
        let (batch, _, _) = stage(&worker, "csv", Some(FINGERPRINT), None, None, "{}");
        let report = importer_core::ParserRunReport {
            plugin_id: "generic-csv",
            plugin_version: "1.0.0".into(),
            status: importer_core::RunStatus::Ok,
            bytes_in: 128,
            records_out: 1,
            limit_hit: None,
            duration_ms: 1,
        };
        worker.record_parser_run(batch.as_uuid(), &report).unwrap();
        assert_eq!(worker.lock().conn.execute(close, []).unwrap(), 1);
        let before = import_image(&worker);
        let error = worker
            .record_parser_run(batch.as_uuid(), &report)
            .unwrap_err();
        assert_eq!(import_image(&worker), before);
        assert_eq!(error.apply_failure_code(), None);
        assert!(matches!(error, DbError::PrivateImportClosed), "{error:?}");
        let update = meta();
        worker
            .dispatch(update.clone(), workflow_update(batch))
            .unwrap();
        let result: String = worker
            .lock()
            .conn
            .query_row(
                "SELECT result FROM private_import_members WHERE member_id=?1 AND kind='command'",
                [update.command_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(result, "applied");
    }
}

#[test]
fn private_import_retirement_rolls_back_even_a_workflow_update() {
    let (_dir, worker) = worker();
    let (batch, _, _) = stage(&worker, "csv", Some(FINGERPRINT), None, None, "{}");
    // Keep the domain batch present so the update reaches the local retirement check.
    assert_eq!(
        worker
            .lock()
            .conn
            .execute(
                "INSERT INTO private_import_discards
         (vault_id,local_origin,batch_id,action_id,cause,captured_revision,member_digest,
          command_count,record_count,run_count,staged_count,removed_count,discarded_at)
         SELECT vault_id,local_origin,batch_id,?1,'explicit',revision,zeroblob(32),
                2,1,0,0,0,'2026-11-04T00:00:00Z' FROM private_imports",
                [meta().command_id],
            )
            .unwrap(),
        1
    );
    let before = import_image(&worker);
    let error = worker.dispatch(meta(), workflow_update(batch)).unwrap_err();
    assert_eq!(import_image(&worker), before);
    assert_eq!(error.apply_failure_code(), None);
    assert!(matches!(error, DbError::PrivateImportRetired), "{error:?}");
}

#[test]
fn private_import_member_failure_rolls_back_the_qualifying_effect_and_memo() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let (_, commit) = provider_row(&worker, account, "TXN-1", -1234, "COFFEE");
    let keys = worker.idempotency_key_count().unwrap();
    let log = count(&worker, "SELECT COUNT(*) FROM operation_log");
    worker
        .lock()
        .conn
        .execute_batch(
            "CREATE TEMP TRIGGER fail_member BEFORE INSERT ON private_import_members
         WHEN NEW.result='new_transaction' BEGIN SELECT RAISE(ABORT,'member fault'); END;",
        )
        .unwrap();
    let error = worker.dispatch(meta(), commit).unwrap_err();
    assert!(error.to_string().contains("member fault"), "{error:?}");
    assert_eq!(imported_transactions(&worker), 0);
    assert_eq!(worker.idempotency_key_count().unwrap(), keys);
    assert_eq!(count(&worker, "SELECT COUNT(*) FROM operation_log"), log);
    assert_eq!(
        count(
            &worker,
            "SELECT COUNT(*) FROM private_imports WHERE qualifying_member_id IS NOT NULL"
        ),
        0
    );
}

#[test]
fn a_provider_commit_records_its_identity_and_the_decision_names_it() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let (_, commit) = provider_row(&worker, account, "TXN-1", -1_234, "COFFEE");
    let WriteCommand::CommitImportedTransaction { transaction_id, .. } = &commit else {
        unreachable!()
    };
    let id = transaction_id.as_uuid();
    worker.dispatch(meta(), commit).unwrap();

    let conn = worker.read_connection().unwrap();
    let identity: (Uuid, String, Uuid, i64, String, String, Option<String>) = conn
        .query_row(
            "SELECT transaction_id, kind, account_id, amount_minor, currency, posted_date,
                    provider_description
               FROM import_identities WHERE identity_id = ?1",
            [id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        identity,
        (
            id,
            "provider".to_owned(),
            account.as_uuid(),
            -1_234,
            "USD".to_owned(),
            "2026-03-04".to_owned(),
            Some("COFFEE".to_owned())
        ),
        "a provider row's ledger id IS its derived id, and the snapshot is what was committed"
    );
    let decision: (Option<Uuid>, Option<Uuid>, String) = conn
        .query_row(
            "SELECT transaction_id, identity_id, decision FROM dedupe_decisions",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        decision,
        (Some(id), Some(id), "committed".to_owned()),
        "the committed decision carries the identity in the same apply"
    );
}

#[test]
fn two_commits_of_one_provider_identity_meet_as_a_no_op_and_one_merged_decision() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let (_, first) = provider_row(&worker, account, "TXN-1", -1_234, "COFFEE");
    // Another device's refresh (or this device's next one): its own batch and record, one provider
    // transaction.
    let (_, second) = provider_row(&worker, account, "TXN-1", -1_234, "COFFEE");
    let (_, third) = provider_row(&worker, account, "TXN-1", -1_234, "COFFEE");
    worker.dispatch(meta(), first).unwrap();
    assert_eq!(imported_transactions(&worker), 1);
    worker.dispatch(meta(), second).unwrap();
    worker.dispatch(meta(), third).unwrap();

    assert_eq!(imported_transactions(&worker), 1, "no second transaction");
    assert_eq!(
        count(
            &worker,
            "SELECT COUNT(*) FROM dedupe_decisions WHERE decision = 'merged'"
        ),
        1,
        "one merged decision, whose id derives from the identity, so a repeat writes nothing"
    );
    assert_eq!(
        count(
            &worker,
            "SELECT COUNT(*) FROM audit_events WHERE event_type = 'import.identity_merged'"
        ),
        2,
        "one audit line per meeting"
    );
    assert_eq!(count(&worker, "SELECT COUNT(*) FROM import_identities"), 1);
    assert_eq!(
        count(&worker, "SELECT COUNT(*) FROM import_dispositions"),
        0,
        "equal fields raise nothing"
    );
}

#[test]
fn a_differing_provider_commit_records_one_revision_and_commits_nothing() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let (_, first) = provider_row(&worker, account, "TXN-1", -1_234, "COFFEE");
    let (_, revised) = provider_row(&worker, account, "TXN-1", -1_300, "COFFEE");
    let (_, revised_again) = provider_row(&worker, account, "TXN-1", -1_300, "COFFEE SHOP");
    worker.dispatch(meta(), first).unwrap();
    worker.dispatch(meta(), revised).unwrap();

    assert_eq!(imported_transactions(&worker), 1, "nothing is committed");
    let disposition = |worker: &DbWorker| -> (String, String, String, i64, Option<String>) {
        worker
            .read_connection()
            .unwrap()
            .query_row(
                "SELECT kind, status, detail, generation, outcome FROM import_dispositions",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(2).map(|d: Option<String>| d.unwrap_or_default())?,
                        r.get(1)?,
                        r.get(3)?,
                        r.get(4)?,
                    ))
                },
            )
            .map(
                |(kind, detail, status, generation, outcome): (
                    String,
                    String,
                    String,
                    i64,
                    Option<String>,
                )| { (kind, status, detail, generation, outcome) },
            )
            .unwrap()
    };
    assert_eq!(
        disposition(&worker),
        (
            "provider_revision".to_owned(),
            "pending".to_owned(),
            "amount".to_owned(),
            1,
            None
        )
    );
    // A second differing revision updates the one pending disposition's detail, in command order.
    worker.dispatch(meta(), revised_again).unwrap();
    assert_eq!(
        count(&worker, "SELECT COUNT(*) FROM import_dispositions"),
        1
    );
    assert_eq!(disposition(&worker).2, "amount,description");
    // The identity still holds what was committed first: a revision is recorded, never applied.
    assert_eq!(
        count(
            &worker,
            "SELECT amount_minor FROM import_identities LIMIT 1"
        ),
        -1_234
    );
    assert_eq!(
        count(
            &worker,
            "SELECT COUNT(*) FROM dedupe_decisions WHERE decision = 'merged'"
        ),
        0
    );
}

#[test]
fn a_voided_identitys_transaction_is_never_resurrected_by_a_refresh() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let (_, first) = provider_row(&worker, account, "TXN-1", -1_234, "COFFEE");
    let (_, again) = provider_row(&worker, account, "TXN-1", -1_234, "COFFEE");
    let WriteCommand::CommitImportedTransaction { transaction_id, .. } = &first else {
        unreachable!()
    };
    let id = *transaction_id;
    worker.dispatch(meta(), first).unwrap();
    worker
        .dispatch(meta(), WriteCommand::VoidTransaction { transaction_id: id })
        .unwrap();
    let before = count(&worker, "SELECT COUNT(*) FROM ledger_transactions");
    worker.dispatch(meta(), again).unwrap();
    assert_eq!(
        count(&worker, "SELECT COUNT(*) FROM ledger_transactions"),
        before,
        "nothing is committed again"
    );
    assert_eq!(
        count(
            &worker,
            "SELECT COUNT(*) FROM dedupe_decisions WHERE decision = 'merged'"
        ),
        0,
        "and it is not even a merge"
    );
    assert_eq!(
        count(&worker, "SELECT COUNT(*) FROM import_dispositions"),
        0
    );
}

#[test]
fn a_claim_that_is_not_its_rows_own_is_refused_and_writes_nothing() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let connection = Uuid::from_u128(CONNECTION);
    let key = key(&worker);
    let (_, record, _) = stage(
        &worker,
        "simplefin",
        None,
        Some(connection),
        Some("TXN-1"),
        &simplefin_json("COFFEE"),
    );
    let derived = |conn: &Uuid, account_key: &str, txn: &str| {
        key.provider_txn_id(conn, account_key, txn).unwrap()
    };
    let claim = |id: Uuid, conn: Uuid, account_key: &str, txn: &str| ImportIdentityClaim {
        identity_id: id,
        components: ImportIdentityComponents::Provider {
            connection_id: conn,
            provider_account_key: account_key.to_owned(),
            provider_txn_id: txn.to_owned(),
        },
    };
    let commit =
        |ledger: Uuid, identity: ImportIdentityClaim| WriteCommand::CommitImportedTransaction {
            transaction_id: TransactionId::from_uuid(ledger),
            account_id: account,
            source_record_id: record,
            occurred_at: when(),
            amount: Money::new(-500, Currency::Usd),
            counterparty: None,
            memo: None,
            transaction_date: None,
            category_id: None,
            forced: false,
            identity: Some(identity),
            authorization: None,
        };
    let own = derived(&connection, "ACT-9", "TXN-1");
    let other_row = derived(&connection, "ACT-9", "TXN-2");
    let other_connection = Uuid::from_u128(CONNECTION + 1);
    for (label, command) in [
        (
            "an id that is not the components' derived id",
            commit(own, claim(other_row, connection, "ACT-9", "TXN-1")),
        ),
        (
            "another row's identity (consistent, but not this record's)",
            commit(other_row, claim(other_row, connection, "ACT-9", "TXN-2")),
        ),
        (
            "another connection's identity",
            commit(
                derived(&other_connection, "ACT-9", "TXN-1"),
                claim(
                    derived(&other_connection, "ACT-9", "TXN-1"),
                    other_connection,
                    "ACT-9",
                    "TXN-1",
                ),
            ),
        ),
        (
            "another account's key",
            commit(
                derived(&connection, "ACT-1", "TXN-1"),
                claim(
                    derived(&connection, "ACT-1", "TXN-1"),
                    connection,
                    "ACT-1",
                    "TXN-1",
                ),
            ),
        ),
        (
            "a ledger id that is not the derived id",
            commit(Uuid::now_v7(), claim(own, connection, "ACT-9", "TXN-1")),
        ),
        (
            "a component that fails the byte rules",
            commit(own, claim(own, connection, "ACT\u{1}", "TXN-1")),
        ),
    ] {
        assert_eq!(
            rejected(worker.dispatch(meta(), command)),
            RejectCode::PayloadInvalid,
            "{label}"
        );
    }
    assert_eq!(count(&worker, "SELECT COUNT(*) FROM import_identities"), 0);
    assert_eq!(imported_transactions(&worker), 0);

    // Only a SimpleFIN transaction has a provider identity: a LunchFlow row (or any other source)
    // that claims one is refused, however consistent its claim is.
    for source_type in ["lunchflow", "csv"] {
        let (_, record, _) = stage(
            &worker,
            source_type,
            None,
            Some(connection),
            Some("TXN-1"),
            &simplefin_json("COFFEE"),
        );
        let command = WriteCommand::CommitImportedTransaction {
            transaction_id: TransactionId::from_uuid(own),
            account_id: account,
            source_record_id: record,
            occurred_at: when(),
            amount: Money::new(-500, Currency::Usd),
            counterparty: None,
            memo: None,
            transaction_date: None,
            category_id: None,
            forced: false,
            identity: Some(claim(own, connection, "ACT-9", "TXN-1")),
            authorization: None,
        };
        assert_eq!(
            rejected(worker.dispatch(meta(), command)),
            RejectCode::PayloadInvalid,
            "a provider claim on a {source_type} row"
        );
    }
    assert_eq!(count(&worker, "SELECT COUNT(*) FROM import_identities"), 0);

    // A file row's claim is bound the same way: the batch's own fingerprint, and the (batch, ordinal) id.
    let (batch, record, _) = stage(&worker, "csv", Some(FINGERPRINT), None, None, "{}");
    let fingerprint = core_ids::FileFingerprint::parse(FINGERPRINT).unwrap();
    let id = key.file_row_id(&fingerprint, 1).unwrap();
    let file_commit = |ledger: Uuid, fingerprint_text: &str, ordinal: u32, identity: Uuid| {
        WriteCommand::CommitImportedTransaction {
            transaction_id: TransactionId::from_uuid(ledger),
            account_id: account,
            source_record_id: record,
            occurred_at: when(),
            amount: Money::new(-500, Currency::Usd),
            counterparty: None,
            memo: None,
            transaction_date: None,
            category_id: None,
            forced: false,
            identity: Some(ImportIdentityClaim {
                identity_id: identity,
                components: ImportIdentityComponents::File {
                    file_fingerprint: fingerprint_text.to_owned(),
                    row_ordinal: ordinal,
                },
            }),
            authorization: None,
        }
    };
    let other = "sha256:0000000000000000000000000000000000000000000000000000000000000001";
    let other_id = key
        .file_row_id(&core_ids::FileFingerprint::parse(other).unwrap(), 1)
        .unwrap();
    // The batch's own (batch, ordinal) ledger id, so the case below is wrong in its fingerprint alone.
    let batch_ledger_id = key
        .content_id(
            "txn.import",
            &[
                batch.as_uuid().as_bytes(),
                i64::from(1_u32).to_be_bytes().as_slice(),
            ],
        )
        .unwrap();
    for (label, command) in [
        (
            "another file's fingerprint (its identity consistent, its ledger id the batch's own)",
            file_commit(batch_ledger_id, other, 1, other_id),
        ),
        (
            "a ledger id that is not the batch's and the ordinal's",
            file_commit(Uuid::now_v7(), FINGERPRINT, 1, id),
        ),
        (
            "a malformed fingerprint",
            file_commit(Uuid::now_v7(), "sha256:ABC", 1, id),
        ),
        (
            "ordinal zero",
            file_commit(Uuid::now_v7(), FINGERPRINT, 0, id),
        ),
    ] {
        assert_eq!(
            rejected(worker.dispatch(meta(), command)),
            RejectCode::PayloadInvalid,
            "{label}"
        );
    }
    assert_eq!(count(&worker, "SELECT COUNT(*) FROM import_identities"), 0);
}

#[test]
fn two_uploads_of_one_file_row_meet_and_a_different_row_is_a_conflict_not_a_silent_drop() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let (_, first) = file_row(&worker, account, 1, -700);
    let (_, same) = file_row(&worker, account, 1, -700);
    worker.dispatch(meta(), first).unwrap();
    worker.dispatch(meta(), same).unwrap();
    assert_eq!(imported_transactions(&worker), 1, "the same row, once");
    assert_eq!(
        count(
            &worker,
            "SELECT COUNT(*) FROM dedupe_decisions WHERE decision = 'merged'"
        ),
        1
    );

    // A routed import: another device imported the same file under a different account map, so the
    // ordinal names a different row. Neither a silent drop nor a second transaction.
    let other_account = self::account(&worker, "Savings");
    let (_, routed) = file_row(&worker, other_account, 1, -700);
    worker.dispatch(meta(), routed).unwrap();
    assert_eq!(imported_transactions(&worker), 1);
    assert_eq!(count(&worker, "SELECT COUNT(*) FROM import_identities"), 1);
    // The account is the only field that differs: it is a conflict of its own, not a second merge.
    assert_eq!(
        count(
            &worker,
            "SELECT COUNT(*) FROM dedupe_decisions WHERE decision = 'merged'"
        ),
        1,
        "the routed row did not merge"
    );
    let (kind, detail): (String, String) = worker
        .read_connection()
        .unwrap()
        .query_row("SELECT kind, detail FROM import_dispositions", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(
        (kind.as_str(), detail.as_str()),
        ("file_row_conflict", "account")
    );
    let (_, changed_amount) = file_row(&worker, account, 1, -999);
    worker.dispatch(meta(), changed_amount).unwrap();
    assert_eq!(imported_transactions(&worker), 1);
    assert_eq!(
        count(
            &worker,
            "SELECT COUNT(*) FROM import_dispositions WHERE kind = 'file_row_conflict'
                AND status = 'pending'"
        ),
        1,
        "one pending conflict per identity, never surfaced"
    );
    let detail: String = worker
        .read_connection()
        .unwrap()
        .query_row("SELECT detail FROM import_dispositions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(detail, "amount", "the latest differing commit's fields");
}

/// The posted date is compared for both kinds: a meeting that differs in it alone is a conflict
/// (provider: a revision), never a silent merge.
#[test]
fn a_meeting_that_differs_only_in_its_posted_date_is_a_conflict_for_both_kinds() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");

    // A provider record whose posted epoch is a day later; amount, currency and description equal.
    let (_, first) = provider_row(&worker, account, "TXN-1", -1_234, "COFFEE");
    let (_, later) =
        provider_row_posted(&worker, account, "TXN-1", -1_234, "COFFEE", POSTED + 86_400);
    worker.dispatch(meta(), first).unwrap();
    worker.dispatch(meta(), later).unwrap();
    assert_eq!(imported_transactions(&worker), 1, "nothing is committed");
    let disposition = |worker: &DbWorker, kind: &str| -> (i64, String) {
        let conn = worker.read_connection().unwrap();
        let rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM import_dispositions WHERE kind = ?1",
                [kind],
                |r| r.get(0),
            )
            .unwrap();
        let detail: String = conn
            .query_row(
                "SELECT detail FROM import_dispositions WHERE kind = ?1",
                [kind],
                |r| r.get(0),
            )
            .unwrap();
        (rows, detail)
    };
    assert_eq!(
        disposition(&worker, "provider_revision"),
        (1, "posted_date".to_owned())
    );
    assert_eq!(
        count(
            &worker,
            "SELECT COUNT(*) FROM dedupe_decisions WHERE decision = 'merged'"
        ),
        0,
        "a revision is not a merge"
    );

    // A file row that commits as an instant on another UTC day; account, amount and currency equal.
    let (_, first) = file_row(&worker, account, 1, -700);
    let next_day = when() + chrono::Duration::days(1);
    let (_, later) = file_row_at(&worker, account, 1, -700, next_day);
    worker.dispatch(meta(), first).unwrap();
    worker.dispatch(meta(), later).unwrap();
    assert_eq!(imported_transactions(&worker), 2, "only the two firsts");
    assert_eq!(
        disposition(&worker, "file_row_conflict"),
        (1, "posted_date".to_owned())
    );
    assert_eq!(
        count(
            &worker,
            "SELECT COUNT(*) FROM dedupe_decisions WHERE decision = 'merged'"
        ),
        0,
        "a conflict is not a merge"
    );
}

pub(super) fn engine() -> EngineVersion {
    EngineVersion::new("dohflow-engine-1").unwrap()
}

/// N6: a second device whose class-1 state came from the first one's snapshot, with no staging of its
/// own, meets the same provider transaction through its own refresh: apply finds the identity the
/// snapshot carried and does nothing but record the meeting.
#[test]
fn a_replica_bootstrapped_from_a_snapshot_meets_the_same_provider_transaction_as_a_no_op() {
    let (_dir, origin) = worker();
    seed_golden_vault(&origin);
    let account = account(&origin, "Checking");
    let (batch_commands, commit) = provider_row(&origin, account, "TXN-1", -1_234, "COFFEE");
    let WriteCommand::CommitImportedTransaction { transaction_id, .. } = &commit else {
        unreachable!()
    };
    let id = transaction_id.as_uuid();
    // The snapshot a replica is born from, taken before the origin imports.
    let verified = verify(
        &export_genesis_plaintext(&origin.read_connection().unwrap(), &ExportInput::default())
            .unwrap(),
    )
    .unwrap();
    origin.dispatch(meta(), commit.clone()).unwrap();

    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("vault.db");
    let dek = Arc::new(vault_crypto::generate_dek().unwrap());
    let (version, own) = (engine(), engine());
    let replica = bootstrap_replica(
        &path,
        &dek,
        &ReplicaSource {
            vault_id: *origin.vault_id().unwrap().as_bytes(),
            root: 4,
            snapshot: &verified,
            engine_version: &version,
            own_engine_version: &own,
            held_voids: &[],
            closure: None,
        },
    )
    .unwrap()
    .worker;
    // The replica pulls what the origin did (its batch, its record and the commit), as envelopes.
    let mut base = 4;
    for command in batch_commands.iter().chain(std::iter::once(&commit)) {
        base += 1;
        replica
            .dispatch_rebase_step(
                meta(),
                command,
                StepContext {
                    applied_base_seq: Some(base),
                    rebased_from: None,
                    record_outbox: false,
                },
            )
            .unwrap();
    }
    assert_eq!(imported_transactions(&replica), 1);
    assert_eq!(
        count(&replica, "SELECT COUNT(*) FROM import_identities"),
        1,
        "the identity arrived with the commit"
    );

    // The replica's own refresh of the same provider transaction: its own batch and record.
    let (_, own_commit) = provider_row(&replica, account, "TXN-1", -1_234, "COFFEE");
    replica.dispatch(meta(), own_commit).unwrap();
    assert_eq!(imported_transactions(&replica), 1, "no second transaction");
    assert_eq!(
        count(
            &replica,
            "SELECT COUNT(*) FROM dedupe_decisions WHERE decision = 'merged'"
        ),
        1
    );
    let held: Uuid = replica
        .read_connection()
        .unwrap()
        .query_row("SELECT transaction_id FROM import_identities", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(held, id, "both devices name one ledger transaction");
    assert_eq!(
        count(&replica, "SELECT COUNT(*) FROM import_dispositions"),
        0,
        "and no revision is recorded for an unchanged provider transaction"
    );
}

/// A provider row's posted date and description are the record's own (the backfill's parser), not the
/// instant the commit carries, so a commit dated a day later is the same provider transaction.
#[test]
fn a_provider_snapshot_takes_its_date_from_the_record_not_from_the_commit() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let (_, mut commit) = provider_row(&worker, account, "TXN-1", -1_234, "COFFEE");
    if let WriteCommand::CommitImportedTransaction { occurred_at, .. } = &mut commit {
        *occurred_at = Utc.with_ymd_and_hms(2026, 3, 9, 15, 0, 0).unwrap();
    }
    worker.dispatch(meta(), commit).unwrap();
    let date: String = worker
        .read_connection()
        .unwrap()
        .query_row("SELECT posted_date FROM import_identities", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(date, "2026-03-04", "the record's posted epoch, as UTC");
    // The same transaction again, dated as the record dates it: equal, not a revision.
    let (_, again) = provider_row(&worker, account, "TXN-1", -1_234, "COFFEE");
    worker.dispatch(meta(), again).unwrap();
    assert_eq!(
        count(&worker, "SELECT COUNT(*) FROM import_dispositions"),
        0
    );
}
