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
fn an_answer_on_another_device_is_derived_on_read_with_this_devices_own_lost_answer() {
    let (_dir, kernel, _account, _again, question) = voided_and_uploaded_again(&TWO_ROWS);
    // Another device dismisses first (its command reaches this vault through the log): then this
    // device's own restore, sent at the same generation, applies as a no-op.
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
    let result = kernel
        .answer_restore_question(meta(), question.question_id, 1, RestoreAnswer::Restore)
        .unwrap();
    assert!(!result.won, "the dismissal applied first");
    assert_eq!(
        result.skipped, 0,
        "a lost race leaves the held rows to be shown"
    );
    let state = kernel.restore_questions().unwrap().remove(0).state;
    assert_eq!(
        state,
        RestoreQuestionState::Answered {
            outcome: RestoreOutcome::Dismissed,
            claimed_batch: None,
            own_answer_lost: true,
        }
    );
    // Settling the answered question skips the held upload.
    assert_eq!(
        kernel
            .settle_answered_restore_question(question.question_id)
            .unwrap(),
        2
    );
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
