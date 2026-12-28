//! The restore question end to end through the kernel (`personal-cfo-0g528.3`, S3c part 2; ADR 0074
//! Addendum J items 5 and 9): a re-uploaded voided file is held, the person's answer restores,
//! dismisses or imports it anyway, and condition C ties a claim to its rows.

use chrono::NaiveDate;
use importer_core::{
    ImporterPlugin, ParseError, ParsedBatch, ParsedRecord, ParsedTransaction, ParserHints,
    ParserInput, ParserLimits,
};
use semver::Version;
use tempfile::TempDir;
use uuid::Uuid;

use super::*;

const PW: &[u8] = b"restore question correct horse";

fn meta() -> CommandMeta {
    CommandMeta {
        command_id: Uuid::now_v7(),
        correlation_id: Uuid::now_v7(),
        causation_id: None,
        actor_type: ActorType::User,
        actor_id: "tester".to_owned(),
        idempotency_key: Uuid::new_v4().to_string(),
        issued_at: IssuedAt::now(),
    }
}

/// A test importer whose rows are `(row fingerprint, amount in minor units)`.
struct Rows(&'static [(&'static str, i64)]);

impl ImporterPlugin for Rows {
    fn id(&self) -> &'static str {
        "rows-csv"
    }
    fn display_name(&self) -> &'static str {
        "Rows CSV"
    }
    fn version(&self) -> Version {
        Version::new(1, 0, 0)
    }
    fn supported_extensions(&self) -> &'static [&'static str] {
        &["csv"]
    }
    fn detect_confidence(&self, _: &ParserInput) -> u16 {
        10_000
    }
    fn parse(&self, _: &ParserInput, _: &ParserHints) -> Result<ParsedBatch, ParseError> {
        Ok(ParsedBatch {
            source_format: "csv".to_owned(),
            accounts: vec![],
            records: self
                .0
                .iter()
                .enumerate()
                .map(|(row, (fingerprint, minor))| ParsedRecord {
                    external_id: None,
                    source_hash: format!("row-{row}-{fingerprint}"),
                    normalized_json: "{}".to_owned(),
                    parse_confidence_bps: Some(10_000),
                    transaction: Some(ParsedTransaction {
                        posted_date: NaiveDate::from_ymd_opt(2026, 6, 20).unwrap(),
                        transaction_date: None,
                        raw_date: "2026-06-20".to_owned(),
                        date_confidence_bps: 10_000,
                        amount: Money::new(*minor, Currency::Usd),
                        description: Some(format!("row {row}")),
                        category: None,
                        normalized_merchant: Some(format!("merchant {row}")),
                        external_account: None,
                        txn_fingerprint: (*fingerprint).to_owned(),
                    }),
                    balance: None,
                })
                .collect(),
            warnings: vec![],
            skipped: Vec::new(),
        })
    }
}

fn kernel() -> (TempDir, Kernel, AccountId) {
    let dir = TempDir::new().unwrap();
    let kernel = Kernel::create_vault(dir.path().join("vault.db"), PW).unwrap();
    let account = Account::new(
        AccountId::new(),
        LedgerAccountId::new(),
        "Checking",
        CashflowRole::LiquidCash,
        Currency::Usd,
        AccountFlags::default(),
    );
    let id = account.id();
    kernel
        .dispatch(CommandEnvelope::new(meta(), CreateAccount::new(account)))
        .unwrap();
    (dir, kernel, id)
}

/// The file's bytes decide its fingerprint: `tag` picks the file.
fn input(tag: &str) -> ParserInput {
    ParserInput::new(format!("file {tag}\n").into_bytes()).with_filename("statement.csv")
}

fn ingest(
    kernel: &Kernel,
    plugin: &'static Rows,
    tag: &str,
    account: AccountId,
) -> Result<BatchResult, KernelError> {
    kernel.ingest_batch(
        plugin,
        input(tag),
        &ParserHints::default(),
        account,
        &ParserLimits::default(),
        &meta(),
    )
}

/// Void every active imported transaction.
fn void_all(kernel: &Kernel) {
    for row in kernel.transactions(100).unwrap() {
        kernel
            .dispatch(CommandEnvelope::new(
                meta(),
                VoidTransaction::new(row.transaction_id),
            ))
            .unwrap();
    }
}

fn balance(kernel: &Kernel, account: AccountId) -> i64 {
    kernel
        .account_balance(account)
        .unwrap()
        .map_or(0, |money| money.minor_units())
}

static TWO_ROWS: Rows = Rows(&[("fp-a", -1299), ("fp-b", -4200)]);
static THREE_ROWS: Rows = Rows(&[("fp-a", -1299), ("fp-b", -4200), ("fp-a", -1299)]);

/// A file imported, every row voided, then uploaded again: the upload is held and one question is
/// pending at generation 1.
fn voided_and_uploaded_again(
    plugin: &'static Rows,
) -> (TempDir, Kernel, AccountId, BatchResult, RestoreQuestionInfo) {
    let (dir, kernel, account) = kernel();
    let first = ingest(&kernel, plugin, "a", account).unwrap();
    assert!(first.committed >= 2);
    void_all(&kernel);
    let again = ingest(&kernel, plugin, "a", account).unwrap();
    let questions = kernel.restore_questions().unwrap();
    assert_eq!(questions.len(), 1);
    let question = questions.into_iter().next().unwrap();
    (dir, kernel, account, again, question)
}

// D.3: the log payload identifies the file, not the upload. Check every Raise in
// issue order, including an applied no-op, against the actual batch returned by ingest.
fn assert_raise_uploads(kernel: &Kernel, question: Uuid, expected: &[(Uuid, i64)]) {
    let conn = kernel.worker.read_connection().unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT m.batch_id, m.question_generation,
                    m.question_id=?1 AND m.originating_command_id=l.command_id
                    AND m.result='applied' AND m.correlation_id=l.correlation_id
                    AND m.cause_id=l.causation_id AND p.qualifying_member_id IS NULL
                    AND COUNT(*) OVER (PARTITION BY l.command_id)=1
               FROM operation_log l
               JOIN private_import_members m ON m.member_id=l.command_id AND m.kind='command'
               JOIN private_imports p ON p.batch_id=m.batch_id AND p.vault_id=m.vault_id
              WHERE l.operation_type='raise_restore_question' ORDER BY l.op_seq",
        )
        .unwrap();
    let actual: Vec<(Uuid, i64, bool)> = stmt
        .query_map([question], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        actual,
        expected
            .iter()
            .map(|&(id, generation)| (id, generation, true))
            .collect::<Vec<_>>()
    );
}

#[test]
fn private_import_pending_raise_belongs_only_to_the_new_upload() {
    let (_dir, kernel, account, first, question) = voided_and_uploaded_again(&TWO_ROWS);
    let second = ingest(&kernel, &TWO_ROWS, "a", account).unwrap();
    assert_eq!(second.status, "restore_question");
    let a = first.source_batch_id.unwrap().parse::<Uuid>().unwrap();
    let b = second.source_batch_id.unwrap().parse::<Uuid>().unwrap();
    assert_ne!(a, b);
    let pending = kernel.restore_questions().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].question_id, question.question_id);
    assert_eq!(pending[0].generation, 1);
    assert_eq!(pending[0].state, RestoreQuestionState::Pending);
    assert_eq!(logged(&kernel, "raise_restore_question"), 2);
    assert_raise_uploads(&kernel, question.question_id, &[(a, 1), (b, 1)]);
}

#[test]
fn private_import_reopened_raise_preserves_the_previous_upload_generation() {
    let (_dir, kernel, account, first, question) = voided_and_uploaded_again(&TWO_ROWS);
    let dismissed = kernel
        .answer_restore_question(meta(), question.question_id, 1, RestoreAnswer::Dismiss)
        .unwrap();
    assert!(dismissed.won);
    let second = ingest(&kernel, &TWO_ROWS, "a", account).unwrap();
    assert_eq!(second.status, "restore_question");
    let reopened = kernel.restore_questions().unwrap().remove(0);
    assert_eq!(reopened.question_id, question.question_id);
    assert_eq!(reopened.generation, 2);
    assert_eq!(logged(&kernel, "raise_restore_question"), 2);
    let a = first.source_batch_id.unwrap().parse::<Uuid>().unwrap();
    let b = second.source_batch_id.unwrap().parse::<Uuid>().unwrap();
    assert_ne!(a, b);
    assert_raise_uploads(&kernel, question.question_id, &[(a, 1), (b, 2)]);
}

#[test]
fn auto_merchant_work_records_the_producer_and_preserves_the_first_qualification() {
    static TRAIN: Rows = Rows(&[("training", -100)]);
    static NEXT: Rows = Rows(&[("later", -200)]);
    let (_dir, kernel, account) = kernel();
    let first = ingest(&kernel, &TRAIN, "training", account).unwrap();
    assert_eq!(first.committed, 1);
    let category = kernel
        .category_views()
        .unwrap()
        .into_iter()
        .find(|c| c.category_type == "expense" && !c.archived)
        .unwrap();
    let id = kernel.transactions(50).unwrap()[0].transaction_id;
    kernel
        .dispatch(CommandEnvelope::new(
            meta(),
            RecategorizeTransaction::new(id, Some(category.id)),
        ))
        .unwrap();
    let next = ingest(&kernel, &NEXT, "later", account).unwrap();
    assert_eq!(next.auto_categorized, 1);
    let batch = next.source_batch_id.unwrap().parse::<Uuid>().unwrap();
    let linked: i64 = kernel
        .worker
        .read_connection()
        .unwrap()
        .query_row(
            "SELECT count(*) FROM private_import_members m
         JOIN private_imports p USING(vault_id,batch_id)
         JOIN private_import_members c USING(vault_id,batch_id)
         JOIN operation_log l ON l.command_id=m.member_id
         WHERE m.batch_id=?1 AND m.kind='command' AND l.operation_type='apply_merchant_memory'
           AND c.member_id=p.create_command_id AND c.kind='command' AND c.cause_id=m.cause_id
           AND c.correlation_id=m.correlation_id AND p.phase='finished'
           AND p.qualifying_outcome='new_transaction' AND p.qualifying_member_id<>m.member_id",
            [batch],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(linked, 1);
}

#[test]
fn private_import_answers_depend_on_the_transition_not_a_second_pending_upload() {
    for answer in [RestoreAnswer::Restore, RestoreAnswer::Dismiss] {
        let (_dir, kernel, account, first, question) = voided_and_uploaded_again(&TWO_ROWS);
        let second = ingest(&kernel, &TWO_ROWS, "a", account).unwrap();
        let a = first.source_batch_id.unwrap().parse::<Uuid>().unwrap();
        let b = second.source_batch_id.unwrap().parse::<Uuid>().unwrap();
        let issued = meta();
        assert!(
            kernel
                .answer_restore_question(issued.clone(), question.question_id, 1, answer)
                .unwrap()
                .won
        );
        let conn = kernel.worker.read_connection().unwrap();
        let image = |batch| -> serde_json::Value {
            let data: Vec<u8> = conn.query_row(
                "SELECT m.pre_effect_image FROM private_import_members m
                 JOIN operation_log l ON m.member_id=l.command_id
                 JOIN private_imports p ON p.vault_id=m.vault_id AND p.batch_id=m.batch_id
                 WHERE m.batch_id=?1 AND m.kind='command' AND l.operation_type='raise_restore_question'
                   AND p.phase='finished' AND p.run_count=1 AND p.record_count=2 AND p.qualifying_member_id IS NULL",
                [batch], |r| r.get(0),
            ).unwrap();
            serde_json::from_slice(&data).unwrap()
        };
        let opened = image(a);
        let unchanged = image(b);
        assert_eq!(opened["effect"], "raised");
        assert!(opened["before"].is_null());
        assert_eq!(opened["after"]["status"], "pending");
        assert_eq!(unchanged["effect"], "pending");
        assert_eq!(unchanged["before"], opened["after"]);
        assert_eq!(unchanged["after"], opened["after"]);
        let mut stmt=conn.prepare("SELECT batch_id FROM private_import_members WHERE originating_command_id=?1 AND question_generation=1 AND batch_id IN (?2,?3)").unwrap();
        let owners: Vec<Uuid> = stmt
            .query_map([issued.command_id, a, b], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(owners, vec![a]);
    }
}

#[test]
fn private_claim_and_authorized_rows_require_both_uploads_but_qualify_only_the_winner() {
    let (_dir, kernel, account, first, question) = voided_and_uploaded_again(&TWO_ROWS);
    let second = ingest(&kernel, &TWO_ROWS, "a", account).unwrap();
    let parent = first.source_batch_id.unwrap().parse::<Uuid>().unwrap();
    let winner = second.source_batch_id.unwrap().parse::<Uuid>().unwrap();
    let issued = meta();
    let result = kernel
        .answer_restore_question(
            issued.clone(),
            question.question_id,
            1,
            RestoreAnswer::ImportAnyway {
                batch: SourceBatchId::from_uuid(winner),
            },
        )
        .unwrap();
    assert!(result.won);
    assert_eq!(result.committed, 2);
    let conn = kernel.worker.read_connection().unwrap();
    for batch in [parent, winner] {
        let commands: i64 = conn
            .query_row(
                "SELECT count(DISTINCT member_id) FROM private_import_members
             WHERE batch_id=?1 AND kind='command' AND question_generation=1
               AND (member_id=?2 OR cause_id=?2) AND pre_effect_image IS NOT NULL",
                [batch, issued.command_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(commands, 3);
        let qualified: Option<Uuid> = conn
            .query_row(
                "SELECT qualifying_member_id FROM private_imports WHERE batch_id=?1",
                [batch],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(qualified, (batch == winner).then_some(issued.command_id));
    }
}

#[test]
fn private_import_suppressed_raise_does_not_acquire_the_claimed_generation() {
    let (_dir, kernel, account, first, question) = voided_and_uploaded_again(&TWO_ROWS);
    let batch = first.source_batch_id.unwrap().parse::<Uuid>().unwrap();
    let candidate = kernel
        .worker
        .restore_claim_candidates(batch)
        .unwrap()
        .remove(0);
    kernel
        .worker
        .dispatch(
            meta(),
            WriteCommand::ClaimImportAnyway {
                question_id: question.question_id,
                generation: 1,
                source_record_id: candidate.source_record_id,
            },
        )
        .unwrap();
    let again = ingest(&kernel, &TWO_ROWS, "a", account).unwrap();
    let new_batch = again.source_batch_id.unwrap().parse::<Uuid>().unwrap();
    let data:Vec<u8>=kernel.worker.read_connection().unwrap().query_row("SELECT m.pre_effect_image FROM private_import_members m JOIN operation_log l ON m.member_id=l.command_id WHERE m.kind='command' AND m.batch_id=?1 AND l.operation_type='raise_restore_question' AND m.question_generation IS NULL",[new_batch],|r|r.get(0)).unwrap();
    let image: serde_json::Value = serde_json::from_slice(&data).unwrap();
    assert_eq!(image["effect"], "suppressed");
    assert_eq!(image["before"]["outcome"], "import_anyway");
    assert_eq!(image["before"], image["after"]);
}

#[test]
fn a_voided_file_uploaded_again_is_held_and_a_restore_brings_the_rows_back() {
    let (_dir, kernel, account, again, question) = voided_and_uploaded_again(&THREE_ROWS);
    assert_eq!(again.status, "restore_question");
    assert_eq!(
        (again.staged, again.committed, again.flagged),
        (3, 0, 0),
        "staged and held, not committed, not flagged, not dropped"
    );
    assert_eq!(
        balance(&kernel, account),
        0,
        "nothing was silently restored"
    );
    assert_eq!(question.state, RestoreQuestionState::Pending);
    assert_eq!(question.generation, 1);
    assert_eq!(
        question.held_batches,
        vec![again.source_batch_id.unwrap().parse::<Uuid>().unwrap()]
    );

    let result = kernel
        .answer_restore_question(meta(), question.question_id, 1, RestoreAnswer::Restore)
        .unwrap();
    assert!(result.won);
    assert_eq!(
        result.skipped, 3,
        "the held upload is skipped: the restore made its own copies"
    );
    assert_eq!(
        balance(&kernel, account),
        -5499,
        "the two voided rows came back as fresh copies"
    );
    assert!(kernel.restore_questions().unwrap().is_empty());
}

#[test]
fn an_import_anyway_claim_and_its_rows_share_a_correlation_and_each_row_names_the_claim() {
    let (_dir, kernel, account, again, question) = voided_and_uploaded_again(&THREE_ROWS);
    let batch: SourceBatchId =
        SourceBatchId::from_uuid(again.source_batch_id.unwrap().parse().unwrap());
    let claim_meta = meta();
    let result = kernel
        .answer_restore_question(
            claim_meta.clone(),
            question.question_id,
            1,
            RestoreAnswer::ImportAnyway { batch },
        )
        .unwrap();
    assert!(result.won);
    assert_eq!(
        result.committed, 2,
        "rows 1 and 2 commit; row 3 repeats row 1"
    );
    assert_eq!(balance(&kernel, account), -5499);

    // Condition C: the claim and its rows share one correlation id, and each row's causation id is
    // the claim's command id.
    let conn = kernel.worker.read_connection().unwrap();
    let (claim_command, claim_correlation): (Uuid, Uuid) = conn
        .query_row(
            "SELECT command_id, correlation_id FROM operation_log
              WHERE operation_type = 'claim_import_anyway'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(claim_command, claim_meta.command_id);
    let mut stmt = conn
        .prepare(
            "SELECT correlation_id, causation_id FROM operation_log
              WHERE operation_type = 'commit_imported_transaction'
                AND op_seq > (SELECT op_seq FROM operation_log WHERE command_id = ?1)",
        )
        .unwrap();
    let rows: Vec<(Uuid, Option<Uuid>)> = stmt
        .query_map([claim_command], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        rows.len(),
        2,
        "the two rows that commit were sent; row 3 repeats row 1 and is flagged, so no command"
    );
    for (correlation, causation) in rows {
        assert_eq!(correlation, claim_correlation);
        assert_eq!(causation, Some(claim_command));
    }
    drop(stmt);
    drop(conn);

    // The file is imported now, with one set of rows and its identities active: uploading it again
    // asks nothing.
    let third = ingest(&kernel, &THREE_ROWS, "a", account).unwrap();
    assert_eq!(third.status, "already_imported");
    assert!(kernel.restore_questions().unwrap().is_empty());
    assert_eq!(balance(&kernel, account), -5499);
}

#[test]
fn a_claim_is_issued_only_for_an_upload_with_a_row_that_would_commit_and_names_the_lowest_one() {
    static OTHER_ALL: Rows = Rows(&[("fp-a", -1299), ("fp-b", -4200)]);
    static OTHER_A_ONLY: Rows = Rows(&[("fp-a", -1299)]);
    for (other, expected_ordinal) in [(&OTHER_ALL, None), (&OTHER_A_ONLY, Some(2))] {
        let (_dir, kernel, account) = kernel();
        ingest(&kernel, &TWO_ROWS, "a", account).unwrap();
        void_all(&kernel);
        // Another file's rows with the same fingerprints now stand active in the account, so a row of
        // the held upload with one of those fingerprints would be flagged, not committed.
        let elsewhere = ingest(&kernel, other, "b", account).unwrap();
        assert!(elsewhere.committed >= 1);
        let held = ingest(&kernel, &TWO_ROWS, "a", account).unwrap();
        assert_eq!(held.status, "restore_question");
        let question = kernel.restore_questions().unwrap().remove(0);
        let batch = SourceBatchId::from_uuid(held.source_batch_id.unwrap().parse().unwrap());
        let before: i64 = kernel
            .worker
            .read_connection()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM operation_log WHERE operation_type = 'claim_import_anyway'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let answered = kernel.answer_restore_question(
            meta(),
            question.question_id,
            1,
            RestoreAnswer::ImportAnyway { batch },
        );
        match expected_ordinal {
            None => {
                assert!(matches!(answered, Err(KernelError::Validation(_))));
                let after: i64 = kernel
                    .worker
                    .read_connection()
                    .unwrap()
                    .query_row(
                        "SELECT COUNT(*) FROM operation_log
                          WHERE operation_type = 'claim_import_anyway'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(
                    after, before,
                    "no claim was sent for an upload with nothing to import"
                );
                assert_eq!(
                    kernel.restore_questions().unwrap()[0].state,
                    RestoreQuestionState::Pending
                );
            }
            Some(ordinal) => {
                assert!(answered.unwrap().won);
                let record: Uuid = kernel
                    .worker
                    .read_connection()
                    .unwrap()
                    .query_row(
                        &format!(
                            "SELECT sr.id FROM source_records sr
                               JOIN staged_transactions st ON st.source_record_id = sr.id
                              WHERE sr.source_batch_id = x'{}' AND st.row_ordinal = {ordinal}",
                            batch.as_uuid().simple()
                        ),
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                let payload: Vec<u8> = kernel
                    .worker
                    .read_connection()
                    .unwrap()
                    .query_row(
                        "SELECT payload FROM operation_log
                          WHERE operation_type = 'claim_import_anyway'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                let WriteCommand::ClaimImportAnyway {
                    source_record_id, ..
                } = db_worker::payload::decode_payload(
                    db_worker::payload::PAYLOAD_SCHEMA_VERSION,
                    &payload,
                )
                .unwrap()
                else {
                    panic!("not a claim");
                };
                let claimed = source_record_id.as_uuid();
                assert_eq!(
                    claimed, record,
                    "the claim names the lowest row that would commit: ordinal 2 (ordinals start at 1), \
                     since ordinal 1 repeats a row standing active elsewhere"
                );
            }
        }
    }
}

#[test]
fn a_second_answer_at_a_settled_generation_loses_and_a_reopened_question_is_not_poisoned_by_it() {
    let (_dir, kernel, account, _again, question) = voided_and_uploaded_again(&TWO_ROWS);
    // The question is dismissed: the held upload is skipped and its rows stay voided.
    let dismissed = kernel
        .answer_restore_question(meta(), question.question_id, 1, RestoreAnswer::Dismiss)
        .unwrap();
    assert!(dismissed.won);
    assert_eq!(dismissed.skipped, 2);
    // A stale second answer at the same generation is an applied no-op: it does not win, and it
    // restores nothing.
    let stale = kernel
        .answer_restore_question(meta(), question.question_id, 1, RestoreAnswer::Restore)
        .unwrap_err();
    assert!(
        matches!(stale, KernelError::Validation(_)),
        "settled with no held upload and nothing lost: the question is no longer listed"
    );
    // The loser is in the log all the same (an applied no-op), at generation 1.
    kernel
        .worker
        .dispatch(
            meta(),
            WriteCommand::ConfirmRestore {
                question_id: question.question_id,
                file_fingerprint: question.file_fingerprint.clone(),
                generation: 1,
            },
        )
        .unwrap();
    assert_eq!(balance(&kernel, account), 0);

    // Uploading the file again reopens the question at generation 2, and a restore at 2 wins:
    // nothing about generation 1 counts against it (review F2, probe P1).
    let again = ingest(&kernel, &TWO_ROWS, "a", account).unwrap();
    assert_eq!(again.status, "restore_question");
    let reopened = kernel.restore_questions().unwrap().remove(0);
    assert_eq!(reopened.generation, 2);
    assert_eq!(reopened.state, RestoreQuestionState::Pending);
    let result = kernel
        .answer_restore_question(meta(), question.question_id, 2, RestoreAnswer::Restore)
        .unwrap();
    assert!(
        result.won,
        "a generation-2 restore that applied reports a win"
    );
    assert_eq!(result.skipped, 2, "and clears the held upload");
    assert_eq!(balance(&kernel, account), -5499);
    assert!(kernel.restore_questions().unwrap().is_empty());
}

#[test]
fn a_claim_whose_batch_is_not_held_here_reads_as_being_imported_on_another_device() {
    let (_dir, kernel, _account, _again, question) = voided_and_uploaded_again(&TWO_ROWS);
    // Another device's upload of the file: its batch and a record arrive, then its claim.
    let other = SourceBatchId::new();
    let record = SourceRecordId::new();
    kernel
        .worker
        .dispatch(
            meta(),
            WriteCommand::CreateSourceBatch {
                id: other,
                source_type: "csv".to_owned(),
                source_name: None,
                file_fingerprint: Some(content_fingerprint(&input("a").bytes)),
                parser_version: None,
                connector_connection_id: None,
            },
        )
        .unwrap();
    kernel
        .worker
        .dispatch(
            meta(),
            WriteCommand::AttachSourceRecord {
                id: record,
                batch_id: other,
                external_id: None,
                source_hash: "sha256:remote".to_owned(),
                normalized_json: "{}".to_owned(),
                parse_confidence_bps: None,
            },
        )
        .unwrap();
    kernel
        .worker
        .dispatch(
            meta(),
            WriteCommand::ClaimImportAnyway {
                question_id: question.question_id,
                generation: 1,
                source_record_id: record,
            },
        )
        .unwrap();
    assert_eq!(
        kernel.restore_questions().unwrap()[0].state,
        RestoreQuestionState::BeingImportedElsewhere {
            batch: other.as_uuid()
        },
        "resolved import_anyway, and none of its rows has landed here"
    );
}

#[test]
fn an_interim_a_vault_holds_is_settled_by_the_next_upload_and_nothing_is_asked() {
    let (_dir, kernel, account, again, question) = voided_and_uploaded_again(&TWO_ROWS);
    // The person's per-row "import anyway" of the held rows leaves active copies while the identities
    // still name the voided originals (the state a silent restore left before the question existed).
    let batch = again.source_batch_id.unwrap().parse::<Uuid>().unwrap();
    for staged in kernel.worker.held_staged_rows(batch).unwrap() {
        kernel.import_staged_anyway(meta(), staged).unwrap();
    }
    assert_eq!(balance(&kernel, account), -5499);
    let _ = question;
    let third = ingest(&kernel, &TWO_ROWS, "a", account).unwrap();
    assert_eq!(third.status, "already_imported", "nothing is asked");
    assert_eq!(balance(&kernel, account), -5499, "one set of rows");
    assert!(kernel.restore_questions().unwrap().is_empty());
    let active_identities: i64 = kernel
        .worker
        .read_connection()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM import_identities i
               JOIN ledger_transactions lt ON lt.id = i.transaction_id
              WHERE lt.voided_at IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(active_identities, 2, "the identities are active");
}

#[test]
fn a_claim_for_a_batch_held_here_reads_as_importing_here_until_its_rows_land() {
    let (_dir, kernel, _account, again, question) = voided_and_uploaded_again(&TWO_ROWS);
    let batch = again.source_batch_id.unwrap().parse::<Uuid>().unwrap();
    // The claim won, and the process stopped before any row was sent (the lost-claimant window).
    let candidate = kernel
        .worker
        .restore_claim_candidates(batch)
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    kernel
        .worker
        .dispatch(
            meta(),
            WriteCommand::ClaimImportAnyway {
                question_id: question.question_id,
                generation: 1,
                source_record_id: candidate.source_record_id,
            },
        )
        .unwrap();
    assert_eq!(
        kernel.restore_questions().unwrap()[0].state,
        RestoreQuestionState::ImportingHere { batch },
        "resolved import_anyway for a batch this device holds, no row landed yet"
    );
}

#[test]
fn the_money_inbox_carries_a_pending_question_and_drops_it_once_answered() {
    let (_dir, kernel, _account, _again, question) = voided_and_uploaded_again(&TWO_ROWS);
    let kinds = |kernel: &Kernel| -> Vec<String> {
        kernel
            .money_inbox_list()
            .unwrap()
            .into_iter()
            .filter(|item| item.item_kind == "restore_question")
            .map(|item| item.payload_json)
            .collect()
    };
    let pending = kinds(&kernel);
    assert_eq!(pending.len(), 1, "one item per question, read-time");
    let payload: serde_json::Value = serde_json::from_str(&pending[0]).unwrap();
    assert_eq!(payload["state"], "pending");
    assert_eq!(payload["generation"], 1);

    kernel
        .answer_restore_question(meta(), question.question_id, 1, RestoreAnswer::Dismiss)
        .unwrap();
    assert!(
        kinds(&kernel).is_empty(),
        "an answered question is no longer an inbox item"
    );
}

#[test]
fn an_import_anyway_answer_for_a_batch_the_question_is_not_holding_is_refused_and_changes_nothing()
{
    let (_dir, kernel, account, _again, question) = voided_and_uploaded_again(&TWO_ROWS);
    // A different file, imported and left alone: a real staged batch, but not one of this
    // question's held uploads.
    let other = ingest(&kernel, &TWO_ROWS, "b", account).unwrap();
    let other_batch =
        SourceBatchId::from_uuid(other.source_batch_id.unwrap().parse::<Uuid>().unwrap());
    let before = balance(&kernel, account);
    let answered = kernel.answer_restore_question(
        meta(),
        question.question_id,
        1,
        RestoreAnswer::ImportAnyway { batch: other_batch },
    );
    assert!(
        matches!(answered, Err(KernelError::Validation(_))),
        "refused before any command is sent"
    );
    // A batch id that exists nowhere is refused the same way.
    let unknown = kernel.answer_restore_question(
        meta(),
        question.question_id,
        1,
        RestoreAnswer::ImportAnyway {
            batch: SourceBatchId::new(),
        },
    );
    assert!(matches!(unknown, Err(KernelError::Validation(_))));
    assert_eq!(balance(&kernel, account), before);
    let after = kernel.restore_questions().unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(
        after[0].state,
        RestoreQuestionState::Pending,
        "the question is still pending: no claim was written"
    );
}

/// A vault that holds a voided file's rows and a pending question about it but no staging of the file:
/// what a second device sees when it pulls the first device's raise.
fn voided_with_a_pulled_raise() -> (TempDir, Kernel, AccountId) {
    let (dir, kernel, account) = kernel();
    ingest(&kernel, &TWO_ROWS, "a", account).unwrap();
    void_all(&kernel);
    kernel
        .worker
        .dispatch(
            meta(),
            WriteCommand::RaiseRestoreQuestion {
                file_fingerprint: content_fingerprint(&input("a").bytes),
            },
        )
        .unwrap();
    // The staging of the original import is device-local: this device has none left.
    let conn = kernel.worker.read_connection().unwrap();
    let staged: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM staged_transactions WHERE commit_status = 'staged'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(staged, 0, "nothing of the file is held here");
    drop(conn);
    (dir, kernel, account)
}

#[test]
fn a_device_that_never_staged_the_file_lists_the_pending_question_with_its_name_and_count() {
    let (_dir, kernel, _account) = voided_with_a_pulled_raise();
    let questions = kernel.restore_questions().unwrap();
    assert_eq!(questions.len(), 1, "listed from the class-1 question row");
    let question = &questions[0];
    assert_eq!(question.state, RestoreQuestionState::Pending);
    assert_eq!(question.generation, 1);
    assert!(question.held_batches.is_empty());
    assert_eq!(question.file_name.as_deref(), Some("statement.csv"));
    assert_eq!(question.voided_rows, 2);

    let items: Vec<_> = kernel
        .money_inbox_list()
        .unwrap()
        .into_iter()
        .filter(|item| item.item_kind == "restore_question")
        .collect();
    assert_eq!(items.len(), 1, "and it is a Money Inbox item here too");
    let payload: serde_json::Value = serde_json::from_str(&items[0].payload_json).unwrap();
    assert_eq!(payload["state"], "pending");
    assert_eq!(payload["file_name"], "statement.csv");
    assert_eq!(payload["voided_rows"], 2);
}

#[test]
fn a_device_with_no_staging_can_dismiss_or_restore_and_cannot_import_anyway() {
    let (_dir, kernel, account) = voided_with_a_pulled_raise();
    let question = kernel.restore_questions().unwrap().remove(0);
    let refused = kernel.answer_restore_question(
        meta(),
        question.question_id,
        1,
        RestoreAnswer::ImportAnyway {
            batch: SourceBatchId::new(),
        },
    );
    assert!(
        matches!(refused, Err(KernelError::Validation(_))),
        "import anyway needs an upload held here"
    );
    assert_eq!(kernel.restore_questions().unwrap().len(), 1);

    let result = kernel
        .answer_restore_question(meta(), question.question_id, 1, RestoreAnswer::Restore)
        .unwrap();
    assert!(result.won);
    assert_eq!(
        (result.committed, result.skipped),
        (0, 0),
        "nothing was held"
    );
    assert_eq!(
        balance(&kernel, account),
        -5499,
        "the voided rows came back"
    );
    assert!(
        kernel.restore_questions().unwrap().is_empty(),
        "answered, nothing held here and nothing of this device's lost: nothing to tell"
    );

    let (_dir2, kernel2, account2) = voided_with_a_pulled_raise();
    let question2 = kernel2.restore_questions().unwrap().remove(0);
    let dismissed = kernel2
        .answer_restore_question(meta(), question2.question_id, 1, RestoreAnswer::Dismiss)
        .unwrap();
    assert!(dismissed.won);
    assert_eq!(balance(&kernel2, account2), 0, "the rows stay voided");
    assert!(kernel2.restore_questions().unwrap().is_empty());
}

#[test]
fn an_interrupted_import_anyway_is_resumed_without_a_second_claim() {
    let (_dir, kernel, account, again, question) = voided_and_uploaded_again(&TWO_ROWS);
    let batch = again.source_batch_id.unwrap().parse::<Uuid>().unwrap();
    // The claim won and the process stopped before any row was sent.
    let claim_meta = meta();
    let candidate = kernel
        .worker
        .restore_claim_candidates(batch)
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    kernel
        .worker
        .dispatch(
            claim_meta.clone(),
            WriteCommand::ClaimImportAnyway {
                question_id: question.question_id,
                generation: 1,
                source_record_id: candidate.source_record_id,
            },
        )
        .unwrap();
    assert_eq!(
        kernel.restore_questions().unwrap()[0].state,
        RestoreQuestionState::ImportingHere { batch }
    );
    assert_eq!(balance(&kernel, account), 0, "no row was sent");

    let settled = kernel
        .settle_answered_restore_question(question.question_id)
        .unwrap();
    assert_eq!(settled, 2, "the two rows that commit were committed");
    assert_eq!(balance(&kernel, account), -5499);
    assert!(kernel.restore_questions().unwrap().is_empty());

    // One claim in the log, and the rows carry its correlation id and name it as their cause
    // (condition C), exactly as if the answer had not been interrupted.
    let conn = kernel.worker.read_connection().unwrap();
    let claims: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM operation_log WHERE operation_type = 'claim_import_anyway'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(claims, 1, "no second claim");
    let mut stmt = conn
        .prepare(
            "SELECT correlation_id, causation_id FROM operation_log
              WHERE operation_type = 'commit_imported_transaction'
                AND op_seq > (SELECT op_seq FROM operation_log WHERE command_id = ?1)",
        )
        .unwrap();
    let rows: Vec<(Uuid, Option<Uuid>)> = stmt
        .query_map([claim_meta.command_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(rows.len(), 2);
    for (correlation, causation) in rows {
        assert_eq!(correlation, claim_meta.correlation_id);
        assert_eq!(causation, Some(claim_meta.command_id));
    }
}

#[test]
fn settling_a_question_answered_without_this_devices_upload_skips_what_it_held() {
    let (_dir, kernel, account, _again, question) = voided_and_uploaded_again(&TWO_ROWS);
    // The question is answered by a command this call did not send (another device's, in a synced
    // vault): the held upload is still staged and the question reads as answered.
    kernel
        .worker
        .dispatch(
            meta(),
            WriteCommand::DismissRestore {
                question_id: question.question_id,
                generation: 1,
            },
        )
        .unwrap();
    let listed = kernel.restore_questions().unwrap().remove(0);
    assert!(matches!(
        listed.state,
        RestoreQuestionState::Answered {
            outcome: RestoreOutcome::Dismissed,
            ..
        }
    ));
    assert_eq!(
        listed.held_batches.len(),
        1,
        "the held upload is still here"
    );
    assert_eq!(
        kernel
            .settle_answered_restore_question(question.question_id)
            .unwrap(),
        2,
        "its two rows are skipped"
    );
    assert!(kernel.restore_questions().unwrap().is_empty());
    assert_eq!(balance(&kernel, account), 0, "nothing was imported");
}

/// A retry of an answer call: a fresh command id under the key the first call used.
fn retry_of(first: &CommandMeta) -> CommandMeta {
    let mut again = meta();
    again.idempotency_key = first.idempotency_key.clone();
    again
}

/// How many commands of one kind the operation log holds.
fn logged(kernel: &Kernel, operation_type: &str) -> i64 {
    kernel
        .worker
        .read_connection()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM operation_log WHERE operation_type = ?1",
            [operation_type],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn a_retried_restore_reports_the_original_win_and_skips_what_the_first_call_left_held() {
    let (_dir, kernel, account, _again, question) = voided_and_uploaded_again(&TWO_ROWS);
    // The restore applied and the call stopped before the held upload was skipped.
    let first = meta();
    kernel
        .worker
        .dispatch(
            first.clone(),
            WriteCommand::ConfirmRestore {
                question_id: question.question_id,
                file_fingerprint: question.file_fingerprint.clone(),
                generation: 1,
            },
        )
        .unwrap();
    assert_eq!(kernel.restore_questions().unwrap()[0].held_batches.len(), 1);

    let result = kernel
        .answer_restore_question(
            retry_of(&first),
            question.question_id,
            1,
            RestoreAnswer::Restore,
        )
        .unwrap();
    assert!(result.won, "the original command took effect");
    assert_eq!((result.committed, result.skipped), (0, 2));
    assert_eq!(balance(&kernel, account), -5499);
    assert!(kernel.restore_questions().unwrap().is_empty());
    assert_eq!(logged(&kernel, "confirm_restore"), 1, "no second command");
}

#[test]
fn a_retried_dismiss_on_a_device_with_no_staging_is_a_win_not_an_error() {
    let (_dir, kernel, _account) = voided_with_a_pulled_raise();
    let question = kernel.restore_questions().unwrap().remove(0);
    let first = meta();
    kernel
        .worker
        .dispatch(
            first.clone(),
            WriteCommand::DismissRestore {
                question_id: question.question_id,
                generation: 1,
            },
        )
        .unwrap();
    assert!(
        kernel.restore_questions().unwrap().is_empty(),
        "answered with nothing held and nothing lost: no longer listed"
    );
    let result = kernel
        .answer_restore_question(
            retry_of(&first),
            question.question_id,
            1,
            RestoreAnswer::Dismiss,
        )
        .unwrap();
    assert!(result.won);
    assert_eq!((result.committed, result.skipped), (0, 0));
    assert_eq!(logged(&kernel, "dismiss_restore"), 1);
}

#[test]
fn a_retried_import_anyway_commits_the_held_rows_once_under_the_stored_claim() {
    let (_dir, kernel, account, again, question) = voided_and_uploaded_again(&TWO_ROWS);
    let batch = again.source_batch_id.unwrap().parse::<Uuid>().unwrap();
    // The claim applied and the call stopped before any row was sent.
    let first = meta();
    let candidate = kernel
        .worker
        .restore_claim_candidates(batch)
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    kernel
        .worker
        .dispatch(
            first.clone(),
            WriteCommand::ClaimImportAnyway {
                question_id: question.question_id,
                generation: 1,
                source_record_id: candidate.source_record_id,
            },
        )
        .unwrap();
    assert_eq!(balance(&kernel, account), 0);

    let answer = || {
        kernel
            .answer_restore_question(
                retry_of(&first),
                question.question_id,
                1,
                RestoreAnswer::ImportAnyway {
                    batch: SourceBatchId::from_uuid(batch),
                },
            )
            .unwrap()
    };
    let result = answer();
    assert!(result.won);
    assert_eq!(result.committed, 2, "the rows the first call never sent");
    assert_eq!(balance(&kernel, account), -5499);
    assert_eq!(logged(&kernel, "claim_import_anyway"), 1, "no second claim");
    assert_eq!(logged(&kernel, "commit_imported_transaction"), 4);

    // Each row names the stored claim (condition C).
    let conn = kernel.worker.read_connection().unwrap();
    let rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM operation_log
              WHERE operation_type = 'commit_imported_transaction'
                AND correlation_id = ?1 AND causation_id = ?2",
            [first.correlation_id, first.command_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rows, 2);
    drop(conn);

    // A second retry has nothing left to commit.
    let again = answer();
    assert!(again.won);
    assert_eq!((again.committed, again.skipped), (0, 0));
    assert_eq!(logged(&kernel, "commit_imported_transaction"), 4);
}

#[test]
fn an_answer_that_lost_to_another_devices_reports_no_win_and_changes_nothing() {
    for answer in ["restore", "dismiss", "import_anyway"] {
        let (_dir, kernel, account, again, question) = voided_and_uploaded_again(&TWO_ROWS);
        let batch = again.source_batch_id.unwrap().parse::<Uuid>().unwrap();
        // Another device's dismissal is first in the log at generation 1.
        kernel
            .worker
            .dispatch(
                meta(),
                WriteCommand::DismissRestore {
                    question_id: question.question_id,
                    generation: 1,
                },
            )
            .unwrap();
        let transactions_before = kernel.transactions(100).unwrap().len();

        let answered = match answer {
            "restore" => RestoreAnswer::Restore,
            "dismiss" => RestoreAnswer::Dismiss,
            _ => RestoreAnswer::ImportAnyway {
                batch: SourceBatchId::from_uuid(batch),
            },
        };
        let result = kernel
            .answer_restore_question(meta(), question.question_id, 1, answered)
            .unwrap();
        assert!(!result.won, "{answer}: the question was already settled");
        assert_eq!(
            (result.committed, result.skipped),
            (0, 0),
            "{answer}: nothing committed, nothing skipped"
        );
        assert_eq!(balance(&kernel, account), 0, "{answer}: nothing restored");
        assert_eq!(
            kernel.transactions(100).unwrap().len(),
            transactions_before,
            "{answer}: no transaction created"
        );
        let listed = kernel.restore_questions().unwrap();
        assert_eq!(listed.len(), 1, "{answer}: still listed");
        assert!(
            matches!(
                listed[0].state,
                RestoreQuestionState::Answered {
                    outcome: RestoreOutcome::Dismissed,
                    ..
                }
            ),
            "{answer}: answered, as the other device answered it"
        );
        assert_eq!(
            listed[0].held_batches,
            vec![batch],
            "{answer}: the upload is still held"
        );
    }
}

#[test]
fn a_refused_import_anyway_names_the_held_batch_guard_and_not_a_later_check() {
    // The refusal comes from the kernel's own held-batch check: the question is listed and the
    // batch is not among its held uploads, and nothing was dispatched (no claim in the log).
    let (_dir, kernel, _account, _again, question) = voided_and_uploaded_again(&TWO_ROWS);
    let other = SourceBatchId::new();
    let refused = kernel
        .answer_restore_question(
            meta(),
            question.question_id,
            1,
            RestoreAnswer::ImportAnyway { batch: other },
        )
        .unwrap_err();
    match refused {
        KernelError::Validation(message) => assert_eq!(
            message, "that upload is not one this question is holding",
            "the held-batch guard's message, not the claim's own refusal"
        ),
        other => panic!("expected the held-batch refusal, got {other:?}"),
    }
    assert_eq!(logged(&kernel, "claim_import_anyway"), 0);
}

#[test]
fn the_listed_file_name_is_the_basename_of_a_posix_or_a_windows_path() {
    for (path, name) in [
        ("/home/me/Downloads/statement.csv", "statement.csv"),
        ("C:\\Users\\me\\Downloads\\statement.csv", "statement.csv"),
        ("statement.csv", "statement.csv"),
    ] {
        let (_dir, kernel, account) = kernel();
        let named = || ParserInput::new(input("a").bytes.clone()).with_filename(path);
        let ingest_named = || {
            kernel.ingest_batch(
                &TWO_ROWS,
                named(),
                &ParserHints::default(),
                account,
                &ParserLimits::default(),
                &meta(),
            )
        };
        ingest_named().unwrap();
        void_all(&kernel);
        ingest_named().unwrap();
        let questions = kernel.restore_questions().unwrap();
        assert_eq!(questions.len(), 1, "{path}");
        assert_eq!(questions[0].file_name.as_deref(), Some(name), "{path}");
    }
}

#[test]
fn a_late_retry_of_an_older_generations_answer_reports_it_and_leaves_the_reopened_question_alone() {
    let (_dir, kernel, account, _again, question) = voided_and_uploaded_again(&TWO_ROWS);
    let first = meta();
    let dismissed = kernel
        .answer_restore_question(
            first.clone(),
            question.question_id,
            1,
            RestoreAnswer::Dismiss,
        )
        .unwrap();
    assert!(dismissed.won);
    assert_eq!(dismissed.skipped, 2);

    // The file is uploaded again: the same question reopens at generation 2 with its upload held.
    let second = ingest(&kernel, &TWO_ROWS, "a", account).unwrap();
    assert_eq!(second.status, "restore_question");
    let reopened = kernel.restore_questions().unwrap().remove(0);
    assert_eq!(reopened.question_id, question.question_id);
    assert_eq!(reopened.generation, 2);
    assert_eq!(reopened.state, RestoreQuestionState::Pending);
    assert_eq!(reopened.held_batches.len(), 1);

    // The generation-1 call is retried late: it reports its own win and touches nothing.
    let late = kernel
        .answer_restore_question(
            retry_of(&first),
            question.question_id,
            1,
            RestoreAnswer::Dismiss,
        )
        .unwrap();
    assert!(late.won, "the original dismissal took effect");
    assert_eq!((late.committed, late.skipped), (0, 0));
    let still = kernel.restore_questions().unwrap().remove(0);
    assert_eq!(still.generation, 2);
    assert_eq!(still.state, RestoreQuestionState::Pending);
    assert_eq!(
        still.held_batches, reopened.held_batches,
        "the newer upload is still held"
    );
    assert_eq!(logged(&kernel, "dismiss_restore"), 1, "no second command");
}

#[test]
fn a_retried_answer_that_lost_reports_no_win_and_changes_nothing() {
    for answer in ["restore", "import_anyway"] {
        let (_dir, kernel, account, again, question) = voided_and_uploaded_again(&TWO_ROWS);
        let batch = again.source_batch_id.unwrap().parse::<Uuid>().unwrap();
        // Another device's dismissal is first in the log at generation 1.
        kernel
            .worker
            .dispatch(
                meta(),
                WriteCommand::DismissRestore {
                    question_id: question.question_id,
                    generation: 1,
                },
            )
            .unwrap();
        let answered = || match answer {
            "restore" => RestoreAnswer::Restore,
            _ => RestoreAnswer::ImportAnyway {
                batch: SourceBatchId::from_uuid(batch),
            },
        };
        let first = meta();
        let lost = kernel
            .answer_restore_question(first.clone(), question.question_id, 1, answered())
            .unwrap();
        assert!(!lost.won, "{answer}: the first call lost");
        let transactions = kernel.transactions(100).unwrap().len();

        let retried = kernel
            .answer_restore_question(retry_of(&first), question.question_id, 1, answered())
            .unwrap();
        assert!(
            !retried.won,
            "{answer}: the retry reports the original loss"
        );
        assert_eq!((retried.committed, retried.skipped), (0, 0), "{answer}");
        assert_eq!(balance(&kernel, account), 0, "{answer}");
        assert_eq!(kernel.transactions(100).unwrap().len(), transactions);
        let listed = kernel.restore_questions().unwrap();
        assert_eq!(listed.len(), 1, "{answer}: still listed");
        assert_eq!(listed[0].held_batches, vec![batch], "{answer}: upload held");
    }
}

#[test]
fn a_key_reused_for_another_question_or_generation_is_refused_and_changes_nothing() {
    let (_dir, kernel, account, _again, question) = voided_and_uploaded_again(&TWO_ROWS);
    let first = meta();
    // A restore applied with a key; its call stopped before the held upload was skipped.
    kernel
        .worker
        .dispatch(
            first.clone(),
            WriteCommand::ConfirmRestore {
                question_id: question.question_id,
                file_fingerprint: question.file_fingerprint.clone(),
                generation: 1,
            },
        )
        .unwrap();
    let before = kernel.restore_questions().unwrap();

    for (id, generation, what) in [
        (Uuid::now_v7(), 1, "another question"),
        (question.question_id, 2, "another generation"),
    ] {
        let refused = kernel
            .answer_restore_question(retry_of(&first), id, generation, RestoreAnswer::Restore)
            .unwrap_err();
        assert!(
            matches!(&refused, KernelError::Validation(message)
                if message == "that idempotency key was used for a different answer"),
            "{what}: {refused:?}"
        );
        assert_eq!(kernel.restore_questions().unwrap(), before, "{what}");
        assert_eq!(logged(&kernel, "confirm_restore"), 1, "{what}");
        assert_eq!(
            balance(&kernel, account),
            -5499,
            "{what}: the restore stands"
        );
    }
    // Nothing was skipped by the refused calls: the upload is still held.
    assert_eq!(before[0].held_batches.len(), 1);
}

// ---- The read-only restore preview (`personal-cfo-0g528.3`, S3c part 3a) ---------------------------
//
// A pending question's payload carries `restore_preview` on the item, `import_preview` on each held
// batch, and `uploaded_at` on every held batch. The tests below compare each preview with what the
// answer then does on the same fixture, on a vault of its own for each answer. Fixtures are synthetic.

use std::collections::BTreeMap;

/// A row of a routed test file: its fingerprint, its amount in minor units, the source account label
/// that routes it, and its currency.
#[derive(Clone)]
struct RoutedRow {
    fingerprint: String,
    minor: i64,
    label: &'static str,
    currency: Currency,
}

/// A test importer whose rows carry a source account label, so one file can span several accounts,
/// and whose source format is chosen, so a second source type can stand in the vault.
struct Routed {
    format: &'static str,
    rows: Vec<RoutedRow>,
}

impl ImporterPlugin for Routed {
    fn id(&self) -> &'static str {
        "routed-csv"
    }
    fn display_name(&self) -> &'static str {
        "Routed CSV"
    }
    fn version(&self) -> Version {
        Version::new(1, 0, 0)
    }
    fn supported_extensions(&self) -> &'static [&'static str] {
        &["csv"]
    }
    fn detect_confidence(&self, _: &ParserInput) -> u16 {
        10_000
    }
    fn parse(&self, _: &ParserInput, _: &ParserHints) -> Result<ParsedBatch, ParseError> {
        Ok(ParsedBatch {
            source_format: self.format.to_owned(),
            accounts: vec![],
            records: self
                .rows
                .iter()
                .enumerate()
                .map(|(row, parsed)| ParsedRecord {
                    external_id: None,
                    source_hash: format!("row-{row}-{}", parsed.fingerprint),
                    normalized_json: "{}".to_owned(),
                    parse_confidence_bps: Some(10_000),
                    transaction: Some(ParsedTransaction {
                        posted_date: NaiveDate::from_ymd_opt(2026, 6, 20).unwrap(),
                        transaction_date: None,
                        raw_date: "2026-06-20".to_owned(),
                        date_confidence_bps: 10_000,
                        amount: Money::new(parsed.minor, parsed.currency),
                        description: Some(format!("row {row}")),
                        category: None,
                        normalized_merchant: Some(format!("merchant {row}")),
                        external_account: Some(parsed.label.to_owned()),
                        txn_fingerprint: parsed.fingerprint.clone(),
                    }),
                    balance: None,
                })
                .collect(),
            warnings: vec![],
            skipped: Vec::new(),
        })
    }
}

/// One dollar-denominated row.
fn row(fingerprint: &str, minor: i64, label: &'static str) -> RoutedRow {
    RoutedRow {
        fingerprint: fingerprint.to_owned(),
        minor,
        label,
        currency: Currency::Usd,
    }
}

/// `count` rows with distinct fingerprints and amounts, numbered from `start`, all under one label.
fn distinct_rows(count: usize, label: &'static str, start: usize) -> Vec<RoutedRow> {
    (start..start + count)
        .map(|n| row(&format!("fp-{n}"), -i64::try_from(1000 + n).unwrap(), label))
        .collect()
}

/// A test file's plugin, which the ingest takes as `'static`: leaked, a few bytes per test.
fn leaked(format: &'static str, rows: Vec<RoutedRow>) -> &'static Routed {
    Box::leak(Box::new(Routed { format, rows }))
}

/// A vault with no account in it.
fn empty_vault() -> (TempDir, Kernel) {
    let dir = TempDir::new().unwrap();
    let kernel = Kernel::create_vault(dir.path().join("vault.db"), PW).unwrap();
    (dir, kernel)
}

fn open_account(kernel: &Kernel, name: &str, subtype: AccountSubtype) -> AccountId {
    let account = Account::new(
        AccountId::new(),
        LedgerAccountId::new(),
        name,
        CashflowRole::LiquidCash,
        Currency::Usd,
        AccountFlags::default(),
    )
    .with_subtype(Some(subtype));
    let id = account.id();
    kernel
        .dispatch(CommandEnvelope::new(meta(), CreateAccount::new(account)))
        .unwrap();
    id
}

/// An upload of the file `tag` through `plugin`, each source account label sent to the account the
/// routes name.
fn upload_routed(
    kernel: &Kernel,
    plugin: &'static Routed,
    tag: &str,
    routes: &[(&str, AccountId)],
) -> BatchResult {
    let map: BTreeMap<String, Uuid> = routes
        .iter()
        .map(|(label, account)| ((*label).to_owned(), account.as_uuid()))
        .collect();
    kernel
        .ingest_batch_routed(
            plugin,
            input(tag),
            &ParserHints::default(),
            &map,
            &ParserLimits::default(),
            &meta(),
        )
        .unwrap()
}

fn batch_of(result: &BatchResult) -> Uuid {
    result.source_batch_id.as_ref().unwrap().parse().unwrap()
}

/// The payload text of the one restore question the vault lists.
fn restore_payload_text(kernel: &Kernel) -> String {
    let items: Vec<_> = kernel
        .money_inbox_list()
        .unwrap()
        .into_iter()
        .filter(|item| item.item_kind == "restore_question")
        .collect();
    assert_eq!(items.len(), 1, "one item per question");
    items.into_iter().next().unwrap().payload_json
}

fn restore_payload(kernel: &Kernel) -> serde_json::Value {
    serde_json::from_str(&restore_payload_text(kernel)).unwrap()
}

/// How many active transactions each account has a posting on.
fn active_by_account(kernel: &Kernel) -> BTreeMap<String, i64> {
    let conn = kernel.worker.read_connection().unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT a.id, COUNT(DISTINCT lt.id) FROM accounts a
               JOIN ledger_postings lp ON lp.ledger_account_id = a.ledger_account_id
               JOIN ledger_transactions lt ON lt.id = lp.transaction_id
              WHERE lt.voided_at IS NULL
              GROUP BY a.id",
        )
        .unwrap();
    let counts: BTreeMap<String, i64> = stmt
        .query_map([], |r| {
            Ok((r.get::<_, Uuid>(0)?.to_string(), r.get::<_, i64>(1)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    drop(stmt);
    counts
}

/// What an answer added to each account: the accounts whose count of active transactions moved.
fn gained(before: &BTreeMap<String, i64>, after: &BTreeMap<String, i64>) -> BTreeMap<String, i64> {
    after
        .iter()
        .filter_map(|(account, count)| {
            let added = count - before.get(account).copied().unwrap_or(0);
            if added == 0 {
                None
            } else {
                Some((account.clone(), added))
            }
        })
        .collect()
}

/// A preview's targets as `(account id, rows)`, in the order the payload lists them.
fn target_rows(preview: &serde_json::Value) -> Vec<(String, i64)> {
    preview["targets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|target| {
            (
                target["account_id"].as_str().unwrap().to_owned(),
                target["rows"].as_i64().unwrap(),
            )
        })
        .collect()
}

/// A target's account facts are the account's current ones.
fn assert_account_facts(kernel: &Kernel, target: &serde_json::Value) {
    let id: Uuid = target["account_id"].as_str().unwrap().parse().unwrap();
    let (name, active): (String, i64) = kernel
        .worker
        .read_connection()
        .unwrap()
        .query_row(
            "SELECT name, active FROM accounts WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(target["account_name"], name.as_str());
    assert_eq!(target["account_active"], active != 0);
}

/// A vault of one fixture: its accounts and the held uploads, oldest first.
struct Case {
    dir: TempDir,
    kernel: Kernel,
    accounts: Vec<AccountId>,
    batches: Vec<Uuid>,
}

/// What a fixture's preview must say: the restore's targets as `(account index, rows)`, and for each
/// held upload its import targets, the rows that will not import, and its staged rows.
struct Expect {
    restore: Vec<(usize, i64)>,
    imports: Vec<Imp>,
}

struct Imp {
    targets: Vec<(usize, i64)>,
    not_imported: i64,
    held: i64,
}

fn imp(targets: &[(usize, i64)], not_imported: i64, held: i64) -> Imp {
    Imp {
        targets: targets.to_vec(),
        not_imported,
        held,
    }
}

/// The preview of a pending question is what the fixture's `Expect` says, and every target carries
/// its account as it is now.
fn assert_preview(name: &str, case: &Case, payload: &serde_json::Value, expect: &Expect) {
    let ids = |targets: &[(usize, i64)]| -> Vec<(String, i64)> {
        targets
            .iter()
            .map(|(account, rows)| (case.accounts[*account].as_uuid().to_string(), *rows))
            .collect()
    };
    assert_eq!(payload["state"], "pending", "{name}");
    let restore = &payload["restore_preview"];
    let restore_rows: i64 = expect.restore.iter().map(|(_, rows)| rows).sum();
    assert_eq!(restore["status"], "verified", "{name}");
    assert!(restore["reason"].is_null(), "{name}");
    assert_eq!(restore["rows"], restore_rows, "{name}");
    assert_eq!(payload["voided_rows"], restore_rows, "{name}");
    assert_eq!(target_rows(restore), ids(&expect.restore), "{name}");
    for target in restore["targets"].as_array().unwrap() {
        assert_account_facts(&case.kernel, target);
    }

    let held = payload["held_batches"].as_array().unwrap();
    assert_eq!(held.len(), expect.imports.len(), "{name}: held uploads");
    for (n, (batch, want)) in held.iter().zip(&expect.imports).enumerate() {
        assert_eq!(
            batch["batch_id"],
            case.batches[n].to_string().as_str(),
            "{name}"
        );
        assert_eq!(batch["held_rows"], want.held, "{name}: held_rows");
        assert!(batch["uploaded_at"].is_string(), "{name}: uploaded_at");
        let preview = &batch["import_preview"];
        let rows: i64 = want.targets.iter().map(|(_, rows)| rows).sum();
        assert_eq!(preview["status"], "verified", "{name}");
        assert!(preview["reason"].is_null(), "{name}");
        assert_eq!(preview["rows"], rows, "{name}");
        assert_eq!(preview["not_imported_rows"], want.not_imported, "{name}");
        assert_eq!(
            rows + want.not_imported,
            want.held,
            "{name}: rows reconcile"
        );
        assert_eq!(target_rows(preview), ids(&want.targets), "{name}");
        for target in preview["targets"].as_array().unwrap() {
            assert_account_facts(&case.kernel, target);
        }
    }
}

/// F1: twelve rows in A, all voided, uploaded again to B.
fn f1_one_account_each_way() -> (Case, Expect) {
    let (dir, kernel) = empty_vault();
    let a = open_account(&kernel, "Account A", AccountSubtype::Checking);
    let b = open_account(&kernel, "Account B", AccountSubtype::Savings);
    let file = leaked("csv", distinct_rows(12, "x", 0));
    upload_routed(&kernel, file, "a", &[("x", a)]);
    void_all(&kernel);
    let again = upload_routed(&kernel, file, "a", &[("x", b)]);
    assert_eq!(again.status, "restore_question");
    let case = Case {
        dir,
        kernel,
        accounts: vec![a, b],
        batches: vec![batch_of(&again)],
    };
    let expect = Expect {
        restore: vec![(0, 12)],
        imports: vec![imp(&[(1, 12)], 0, 12)],
    };
    (case, expect)
}

/// F2: five rows in A, all voided, uploaded again to A.
fn f2_the_same_account() -> (Case, Expect) {
    let (dir, kernel) = empty_vault();
    let a = open_account(&kernel, "Account A", AccountSubtype::Checking);
    let file = leaked("csv", distinct_rows(5, "x", 0));
    upload_routed(&kernel, file, "a", &[("x", a)]);
    void_all(&kernel);
    let again = upload_routed(&kernel, file, "a", &[("x", a)]);
    assert_eq!(again.status, "restore_question");
    let case = Case {
        dir,
        kernel,
        accounts: vec![a],
        batches: vec![batch_of(&again)],
    };
    let expect = Expect {
        restore: vec![(0, 5)],
        imports: vec![imp(&[(0, 5)], 0, 5)],
    };
    (case, expect)
}

/// F3: two accounts with one name, a checking and a savings. The original routed 8 and 4. The upload
/// again is the same file read with other rows (the test importer decides the rows, as a different
/// mapping would): rows 7 and 8 repeat row 1's fingerprint, and row 12 is in a currency its account
/// does not hold.
fn f3_two_accounts_with_one_name() -> (Case, Expect) {
    let (dir, kernel) = empty_vault();
    let checking = open_account(&kernel, "Account A", AccountSubtype::Checking);
    let savings = open_account(&kernel, "Account A", AccountSubtype::Savings);
    let mut original = distinct_rows(8, "chk", 0);
    original.extend(distinct_rows(4, "sav", 8));
    let mut read_again = original.clone();
    read_again[6].fingerprint = read_again[0].fingerprint.clone();
    read_again[7].fingerprint = read_again[0].fingerprint.clone();
    read_again[11].currency = Currency::Eur;
    let routes = [("chk", checking), ("sav", savings)];
    upload_routed(&kernel, leaked("csv", original), "a", &routes);
    void_all(&kernel);
    let again = upload_routed(&kernel, leaked("csv", read_again), "a", &routes);
    assert_eq!(again.status, "restore_question");
    let case = Case {
        dir,
        kernel,
        accounts: vec![checking, savings],
        batches: vec![batch_of(&again)],
    };
    let expect = Expect {
        restore: vec![(0, 8), (1, 4)],
        imports: vec![imp(&[(0, 6), (1, 3)], 3, 12)],
    };
    (case, expect)
}

/// F5: one fingerprint routed to A, B, A. The third row repeats the first, in the same account.
fn f5_one_fingerprint_in_two_accounts() -> (Case, Expect) {
    let (dir, kernel) = empty_vault();
    let a = open_account(&kernel, "Account A", AccountSubtype::Checking);
    let b = open_account(&kernel, "Account B", AccountSubtype::Checking);
    let file = leaked(
        "csv",
        vec![
            row("fp-x", -500, "a"),
            row("fp-x", -500, "b"),
            row("fp-x", -500, "a"),
        ],
    );
    let routes = [("a", a), ("b", b)];
    upload_routed(&kernel, file, "a", &routes);
    void_all(&kernel);
    let again = upload_routed(&kernel, file, "a", &routes);
    assert_eq!(again.status, "restore_question");
    let case = Case {
        dir,
        kernel,
        accounts: vec![a, b],
        batches: vec![batch_of(&again)],
    };
    let expect = Expect {
        restore: vec![(0, 1), (1, 1)],
        imports: vec![imp(&[(0, 1), (1, 1)], 1, 3)],
    };
    (case, expect)
}

/// F8: four rows in A, all voided. A committed row of another source type matches row 1, and an
/// entry with no provenance matches row 2.
fn f8_other_source_and_no_provenance() -> (Case, Expect) {
    let (dir, kernel) = empty_vault();
    let a = open_account(&kernel, "Account A", AccountSubtype::Checking);
    let file = leaked("csv", distinct_rows(4, "x", 0));
    upload_routed(&kernel, file, "a", &[("x", a)]);
    void_all(&kernel);
    let bank = leaked("ofx", vec![row("bank-1", -1000, "x")]);
    let landed = upload_routed(&kernel, bank, "b", &[("x", a)]);
    assert_eq!(landed.committed, 1);
    kernel
        .dispatch(CommandEnvelope::new(
            meta(),
            RecordTransaction::new(
                TransactionId::new(),
                a,
                Money::new(-1001, Currency::Usd),
                "2026-06-20T12:00:00Z".parse().unwrap(),
            ),
        ))
        .unwrap();
    let again = upload_routed(&kernel, file, "a", &[("x", a)]);
    assert_eq!(again.status, "restore_question");
    let case = Case {
        dir,
        kernel,
        accounts: vec![a],
        batches: vec![batch_of(&again)],
    };
    let expect = Expect {
        restore: vec![(0, 4)],
        imports: vec![imp(&[(0, 2)], 2, 4)],
    };
    (case, expect)
}

/// F9: A is renamed and archived, and B is archived, after the upload.
fn f9_renamed_and_archived() -> (Case, Expect) {
    let (dir, kernel) = empty_vault();
    let a = open_account(&kernel, "Account A", AccountSubtype::Checking);
    let b = open_account(&kernel, "Account B", AccountSubtype::Checking);
    let file = leaked("csv", distinct_rows(3, "x", 0));
    upload_routed(&kernel, file, "a", &[("x", a)]);
    void_all(&kernel);
    let again = upload_routed(&kernel, file, "a", &[("x", b)]);
    assert_eq!(again.status, "restore_question");
    kernel
        .dispatch(CommandEnvelope::new(
            meta(),
            UpdateAccount::new(a, "Renamed A"),
        ))
        .unwrap();
    for account in [a, b] {
        kernel
            .dispatch(CommandEnvelope::new(meta(), ArchiveAccount::new(account)))
            .unwrap();
    }
    let case = Case {
        dir,
        kernel,
        accounts: vec![a, b],
        batches: vec![batch_of(&again)],
    };
    let expect = Expect {
        restore: vec![(0, 3)],
        imports: vec![imp(&[(1, 3)], 0, 3)],
    };
    (case, expect)
}

/// F10: two held uploads of the file, to B and then to C.
fn f10_two_held_uploads() -> (Case, Expect) {
    let (dir, kernel) = empty_vault();
    let a = open_account(&kernel, "Account A", AccountSubtype::Checking);
    let b = open_account(&kernel, "Account B", AccountSubtype::Checking);
    let c = open_account(&kernel, "Account C", AccountSubtype::Checking);
    let file = leaked("csv", distinct_rows(4, "x", 0));
    upload_routed(&kernel, file, "a", &[("x", a)]);
    void_all(&kernel);
    let to_b = upload_routed(&kernel, file, "a", &[("x", b)]);
    let to_c = upload_routed(&kernel, file, "a", &[("x", c)]);
    assert_eq!(
        (to_b.status.as_str(), to_c.status.as_str()),
        ("restore_question", "restore_question")
    );
    let case = Case {
        dir,
        kernel,
        accounts: vec![a, b, c],
        batches: vec![batch_of(&to_b), batch_of(&to_c)],
    };
    let expect = Expect {
        restore: vec![(0, 4)],
        imports: vec![imp(&[(1, 4)], 0, 4), imp(&[(2, 4)], 0, 4)],
    };
    (case, expect)
}

/// F12: six rows held for A, of which one is skipped and one flagged before the read.
fn f12_a_skipped_and_a_flagged_row() -> (Case, Expect) {
    let (dir, kernel) = empty_vault();
    let a = open_account(&kernel, "Account A", AccountSubtype::Checking);
    let file = leaked("csv", distinct_rows(6, "x", 0));
    upload_routed(&kernel, file, "a", &[("x", a)]);
    void_all(&kernel);
    let again = upload_routed(&kernel, file, "a", &[("x", a)]);
    assert_eq!(again.status, "restore_question");
    let batch = batch_of(&again);
    let staged = kernel.worker.held_staged_rows(batch).unwrap();
    assert_eq!(staged.len(), 6);
    kernel.skip_staged(staged[0]).unwrap();
    kernel
        .worker
        .read_connection()
        .unwrap()
        .execute(
            "UPDATE staged_transactions SET commit_status = 'flagged' WHERE id = ?1",
            [staged[1].as_uuid()],
        )
        .unwrap();
    let case = Case {
        dir,
        kernel,
        accounts: vec![a],
        batches: vec![batch],
    };
    let expect = Expect {
        restore: vec![(0, 6)],
        imports: vec![imp(&[(0, 4)], 0, 4)],
    };
    (case, expect)
}

/// F18: the original routed A 3 and B 2, and the upload again maps only B's label.
fn f18_an_upload_that_maps_one_label() -> (Case, Expect) {
    let (dir, kernel) = empty_vault();
    let a = open_account(&kernel, "Account A", AccountSubtype::Checking);
    let b = open_account(&kernel, "Account B", AccountSubtype::Checking);
    let mut rows = distinct_rows(3, "a", 0);
    rows.extend(distinct_rows(2, "b", 3));
    let file = leaked("csv", rows);
    upload_routed(&kernel, file, "a", &[("a", a), ("b", b)]);
    void_all(&kernel);
    let again = upload_routed(&kernel, file, "a", &[("b", b)]);
    assert_eq!(again.status, "restore_question");
    let case = Case {
        dir,
        kernel,
        accounts: vec![a, b],
        batches: vec![batch_of(&again)],
    };
    let expect = Expect {
        restore: vec![(0, 3), (1, 2)],
        imports: vec![imp(&[(1, 2)], 0, 2)],
    };
    (case, expect)
}

const FIXTURES: [&str; 9] = ["F1", "F2", "F3", "F5", "F8", "F9", "F10", "F12", "F18"];

fn fixture(name: &str) -> (Case, Expect) {
    match name {
        "F1" => f1_one_account_each_way(),
        "F2" => f2_the_same_account(),
        "F3" => f3_two_accounts_with_one_name(),
        "F5" => f5_one_fingerprint_in_two_accounts(),
        "F8" => f8_other_source_and_no_provenance(),
        "F9" => f9_renamed_and_archived(),
        "F10" => f10_two_held_uploads(),
        "F12" => f12_a_skipped_and_a_flagged_row(),
        "F18" => f18_an_upload_that_maps_one_label(),
        other => panic!("no fixture {other}"),
    }
}

#[test]
fn the_preview_is_what_restore_and_import_then_do() {
    for name in FIXTURES {
        // The preview, read from the fixture as it stands.
        let (case, expect) = fixture(name);
        let payload = restore_payload(&case.kernel);
        assert_preview(name, &case, &payload, &expect);

        // Restore, on this vault: the copies it creates are the preview's rows, in its accounts.
        let question = case.kernel.restore_questions().unwrap().remove(0);
        let before = active_by_account(&case.kernel);
        let restored = case
            .kernel
            .answer_restore_question(
                meta(),
                question.question_id,
                question.generation,
                RestoreAnswer::Restore,
            )
            .unwrap();
        assert!(restored.won, "{name}");
        let promised: BTreeMap<String, i64> = target_rows(&payload["restore_preview"])
            .into_iter()
            .collect();
        assert_eq!(
            gained(&before, &active_by_account(&case.kernel)),
            promised,
            "{name}: restore destinations"
        );
        assert_eq!(
            promised.values().sum::<i64>(),
            payload["restore_preview"]["rows"].as_i64().unwrap(),
            "{name}: restore rows"
        );

        // Import, on another instance of the fixture for each held upload.
        for n in 0..expect.imports.len() {
            let (other, _) = fixture(name);
            let payload = restore_payload(&other.kernel);
            let preview = &payload["held_batches"][n]["import_preview"];
            let question = other.kernel.restore_questions().unwrap().remove(0);
            let before = active_by_account(&other.kernel);
            let imported = other
                .kernel
                .answer_restore_question(
                    meta(),
                    question.question_id,
                    question.generation,
                    RestoreAnswer::ImportAnyway {
                        batch: SourceBatchId::from_uuid(other.batches[n]),
                    },
                )
                .unwrap();
            assert!(imported.won, "{name} upload {n}");
            assert_eq!(
                i64::from(imported.committed),
                preview["rows"].as_i64().unwrap(),
                "{name} upload {n}: committed"
            );
            let promised: BTreeMap<String, i64> = target_rows(preview).into_iter().collect();
            assert_eq!(
                gained(&before, &active_by_account(&other.kernel)),
                promised,
                "{name} upload {n}: import destinations"
            );
        }
    }

    // F3: each of the two same-named accounts lists the other with its type, and the shipped dry run
    // counts 11 where the preview counts 9.
    let (case, _) = fixture("F3");
    let payload = restore_payload(&case.kernel);
    let ids: Vec<String> = case
        .accounts
        .iter()
        .map(|account| account.as_uuid().to_string())
        .collect();
    let targets = payload["restore_preview"]["targets"].as_array().unwrap();
    for (n, (own, other, subtype)) in [(0, 1, "savings"), (1, 0, "checking")]
        .into_iter()
        .enumerate()
    {
        assert_eq!(targets[n]["account_id"], ids[own].as_str());
        let listed = targets[n]["same_name_accounts"].as_array().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["account_id"], ids[other].as_str());
        assert_eq!(listed[0]["account_subtype"], subtype);
        assert_eq!(listed[0]["account_cashflow_role"], "liquid_cash");
        assert_eq!(listed[0]["account_active"], true);
    }
    assert_eq!(targets[0]["account_subtype"], "checking");
    assert_eq!(targets[1]["account_subtype"], "savings");
    assert_eq!(
        case.kernel
            .worker
            .restore_claim_candidates(case.batches[0])
            .unwrap()
            .len(),
        11,
        "the shipped dry run plans each row alone"
    );

    // F9: the destinations are listed under their names now, archived.
    let (case, _) = fixture("F9");
    let payload = restore_payload(&case.kernel);
    let restore = &payload["restore_preview"]["targets"][0];
    assert_eq!(restore["account_name"], "Renamed A");
    assert_eq!(restore["account_active"], false);
    let import = &payload["held_batches"][0]["import_preview"]["targets"][0];
    assert_eq!(import["account_name"], "Account B");
    assert_eq!(import["account_active"], false);

    // F10: the uploads are listed oldest first, each with its own time and preview.
    let (case, _) = fixture("F10");
    let payload = restore_payload(&case.kernel);
    let held = payload["held_batches"].as_array().unwrap();
    assert_eq!(held.len(), 2);
    assert_eq!(held[0]["batch_id"], case.batches[0].to_string().as_str());
    assert_eq!(held[1]["batch_id"], case.batches[1].to_string().as_str());
    assert!(held[0]["uploaded_at"].as_str().unwrap() <= held[1]["uploaded_at"].as_str().unwrap());
}

#[test]
fn the_preview_is_not_the_staged_or_the_dry_run_count() {
    let (_dir, kernel, _account, again, question) = voided_and_uploaded_again(&THREE_ROWS);
    let batch = again.source_batch_id.unwrap().parse::<Uuid>().unwrap();
    let payload = restore_payload(&kernel);
    let held = &payload["held_batches"][0];
    // Control: the staged count and the shipped dry run both say 3.
    assert_eq!(held["held_rows"], 3);
    assert_eq!(
        kernel.worker.restore_claim_candidates(batch).unwrap().len(),
        3
    );
    // Row 3 repeats row 1, so only two rows are imported.
    assert_eq!(held["import_preview"]["status"], "verified");
    assert_eq!(held["import_preview"]["rows"], 2);
    assert_eq!(held["import_preview"]["not_imported_rows"], 1);
    let result = kernel
        .answer_restore_question(
            meta(),
            question.question_id,
            1,
            RestoreAnswer::ImportAnyway {
                batch: SourceBatchId::from_uuid(batch),
            },
        )
        .unwrap();
    assert_eq!(result.committed, 2);
}

#[test]
fn a_known_zero_is_a_verified_zero_and_the_answer_is_refused() {
    // Every row repeats an active row of another file; every row is in a currency its account lacks.
    for other_file in [true, false] {
        let (_dir, kernel) = empty_vault();
        let a = open_account(&kernel, "Account A", AccountSubtype::Checking);
        let e = open_account(&kernel, "Account E", AccountSubtype::Checking);
        let file = leaked("csv", distinct_rows(3, "x", 0));
        upload_routed(&kernel, file, "a", &[("x", a)]);
        void_all(&kernel);
        let held = if other_file {
            let elsewhere = leaked("csv", distinct_rows(3, "x", 0));
            upload_routed(&kernel, elsewhere, "b", &[("x", a)]);
            upload_routed(&kernel, file, "a", &[("x", a)])
        } else {
            let euros = distinct_rows(3, "x", 0)
                .into_iter()
                .map(|parsed| RoutedRow {
                    currency: Currency::Eur,
                    ..parsed
                })
                .collect();
            upload_routed(&kernel, leaked("csv", euros), "a", &[("x", e)])
        };
        assert_eq!(held.status, "restore_question");

        let payload = restore_payload(&kernel);
        assert_eq!(payload["restore_preview"]["status"], "verified");
        assert_eq!(payload["restore_preview"]["rows"], 3);
        let batch = &payload["held_batches"][0];
        assert_eq!(batch["held_rows"], 3);
        let preview = &batch["import_preview"];
        assert_eq!(preview["status"], "verified");
        assert!(preview["reason"].is_null());
        assert_eq!(preview["rows"], 0);
        assert_eq!(preview["not_imported_rows"], 3);
        assert!(preview["targets"].as_array().unwrap().is_empty());

        // Control: the answer is refused as it is today.
        let question = kernel.restore_questions().unwrap().remove(0);
        let refused = kernel.answer_restore_question(
            meta(),
            question.question_id,
            1,
            RestoreAnswer::ImportAnyway {
                batch: SourceBatchId::from_uuid(batch_of(&held)),
            },
        );
        assert!(matches!(refused, Err(KernelError::Validation(_))));
    }
}

#[test]
fn the_preview_is_the_same_after_the_vault_is_reopened() {
    let (case, _) = fixture("F3");
    let before = restore_payload_text(&case.kernel);
    assert!(before.contains("\"restore_preview\""));
    assert!(before.contains("\"import_preview\""));
    let Case { dir, kernel, .. } = case;
    drop(kernel);
    let reopened = Kernel::unlock_vault(dir.path().join("vault.db"), PW).unwrap();
    assert_eq!(restore_payload_text(&reopened), before);
}

#[test]
fn a_device_without_the_upload_previews_the_restore_only() {
    let (_dir, kernel, account) = voided_with_a_pulled_raise();
    let payload = restore_payload(&kernel);
    assert_eq!(payload["state"], "pending");
    assert!(payload["held_batches"].as_array().unwrap().is_empty());
    let restore = &payload["restore_preview"];
    assert_eq!(restore["status"], "verified");
    assert_eq!(restore["rows"], 2);
    assert_eq!(
        target_rows(restore),
        vec![(account.as_uuid().to_string(), 2)]
    );
    assert_eq!(restore["targets"][0]["account_name"], "Checking");
}

#[test]
fn a_reopened_question_previews_at_its_new_generation() {
    let (_dir, kernel, account) = kernel();
    let b = open_account(&kernel, "Account B", AccountSubtype::Checking);
    let file = leaked("csv", distinct_rows(3, "x", 0));
    upload_routed(&kernel, file, "a", &[("x", account)]);
    void_all(&kernel);
    upload_routed(&kernel, file, "a", &[("x", b)]);
    let question = kernel.restore_questions().unwrap().remove(0);
    assert_eq!(question.generation, 1);
    let restored = kernel
        .answer_restore_question(meta(), question.question_id, 1, RestoreAnswer::Restore)
        .unwrap();
    assert!(restored.won);

    // The copies are voided and the file is uploaded again: the question reopens at generation 2.
    void_all(&kernel);
    let again = upload_routed(&kernel, file, "a", &[("x", b)]);
    assert_eq!(again.status, "restore_question");
    let payload = restore_payload(&kernel);
    assert_eq!(payload["generation"], 2);
    assert_eq!(payload["state"], "pending");
    assert_eq!(payload["restore_preview"]["status"], "verified");
    assert_eq!(
        target_rows(&payload["restore_preview"]),
        vec![(account.as_uuid().to_string(), 3)]
    );
    let held = payload["held_batches"].as_array().unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0]["batch_id"], batch_of(&again).to_string().as_str());
    assert_eq!(
        target_rows(&held[0]["import_preview"]),
        vec![(b.as_uuid().to_string(), 3)]
    );

    // Control: an answer at generation 1 loses and changes nothing.
    let transactions = kernel.transactions(100).unwrap().len();
    let shown = restore_payload_text(&kernel);
    let stale = kernel
        .answer_restore_question(meta(), question.question_id, 1, RestoreAnswer::Restore)
        .unwrap();
    assert!(!stale.won);
    assert_eq!(kernel.transactions(100).unwrap().len(), transactions);
    assert_eq!(restore_payload_text(&kernel), shown);
}

#[test]
fn an_answered_question_carries_no_preview() {
    // Answered by another device's command, with this device's upload still held.
    let (_dir1, answered, _, _, question) = voided_and_uploaded_again(&TWO_ROWS);
    answered
        .worker
        .dispatch(
            meta(),
            WriteCommand::DismissRestore {
                question_id: question.question_id,
                generation: 1,
            },
        )
        .unwrap();

    // Claimed for a batch this device holds, no row landed yet.
    let (_dir2, importing, _, again, question) = voided_and_uploaded_again(&TWO_ROWS);
    let candidate = importing
        .worker
        .restore_claim_candidates(batch_of(&again))
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    importing
        .worker
        .dispatch(
            meta(),
            WriteCommand::ClaimImportAnyway {
                question_id: question.question_id,
                generation: 1,
                source_record_id: candidate.source_record_id,
            },
        )
        .unwrap();

    // Claimed for another device's upload.
    let (_dir3, elsewhere, _, _, question) = voided_and_uploaded_again(&TWO_ROWS);
    let other = SourceBatchId::new();
    let record = SourceRecordId::new();
    elsewhere
        .worker
        .dispatch(
            meta(),
            WriteCommand::CreateSourceBatch {
                id: other,
                source_type: "csv".to_owned(),
                source_name: None,
                file_fingerprint: Some(content_fingerprint(&input("a").bytes)),
                parser_version: None,
                connector_connection_id: None,
            },
        )
        .unwrap();
    elsewhere
        .worker
        .dispatch(
            meta(),
            WriteCommand::AttachSourceRecord {
                id: record,
                batch_id: other,
                external_id: None,
                source_hash: "sha256:remote".to_owned(),
                normalized_json: "{}".to_owned(),
                parse_confidence_bps: None,
            },
        )
        .unwrap();
    elsewhere
        .worker
        .dispatch(
            meta(),
            WriteCommand::ClaimImportAnyway {
                question_id: question.question_id,
                generation: 1,
                source_record_id: record,
            },
        )
        .unwrap();

    for (kernel, state) in [
        (&answered, "answered"),
        (&importing, "importing_here"),
        (&elsewhere, "being_imported_elsewhere"),
    ] {
        let payload = restore_payload(kernel);
        assert_eq!(payload["state"], state);
        assert!(payload.get("restore_preview").is_none(), "{state}");
        let held = payload["held_batches"].as_array().unwrap();
        assert!(!held.is_empty(), "{state}: this device's upload is held");
        for batch in held {
            assert!(batch.get("import_preview").is_none(), "{state}");
            assert!(batch["uploaded_at"].is_string(), "{state}");
        }
    }
}
