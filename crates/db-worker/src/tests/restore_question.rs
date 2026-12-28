//! The restore question and its answers, at the command level (`personal-cfo-0g528.3`, S3c part 1;
//! ADR 0074 Addendum J items 5 and 9; `dohflow-engine-6`): the raise and its generation, a confirm's
//! copies, a dismiss, the claim and the row gate, the interim repoint, and a replica that pulls the
//! commands. The file layer that issues them is S3c-2's.

use std::sync::Arc;

use core_ledger::{AccountId, SourceBatchId, SourceRecordId, TagId, TransactionId};
use core_money::{Currency, Money};
use sync_core::snapshot::verify;
use uuid::Uuid;

use super::import_identity::{
    account, count, engine, imported_transactions, key, provider_row, rejected, when, FINGERPRINT,
};
use super::{meta, seed_golden_vault, worker};
use crate::logical_export::{export_genesis_plaintext, ExportInput};
use crate::rebase::StepContext;
use crate::sync_bootstrap::{bootstrap_replica, ReplicaSource};
use crate::{
    DbWorker, ImportIdentityClaim, ImportIdentityComponents, RejectCode, RestoreAuthorization,
    SplitLineInput, WriteCommand,
};

pub(super) fn fingerprint() -> core_ids::FileFingerprint {
    core_ids::FileFingerprint::parse(FINGERPRINT).unwrap()
}

pub(super) fn question_id(worker: &DbWorker) -> Uuid {
    key(worker)
        .content_id(
            "import.restore-question",
            &[fingerprint().as_bytes().as_slice()],
        )
        .unwrap()
}

/// One upload of the file: a batch of its own and a record per row.
pub(super) struct Upload {
    pub(super) batch: SourceBatchId,
    pub(super) account: AccountId,
    pub(super) rows: Vec<Row>,
}

pub(super) struct Row {
    pub(super) ordinal: u32,
    pub(super) minor: i64,
    pub(super) record: SourceRecordId,
}

impl Upload {
    pub(super) fn ledger_id(&self, worker: &DbWorker, ordinal: u32) -> Uuid {
        key(worker)
            .content_id(
                "txn.import",
                &[
                    self.batch.as_uuid().as_bytes().as_slice(),
                    i64::from(ordinal).to_be_bytes().as_slice(),
                ],
            )
            .unwrap()
    }

    fn identity_id(&self, worker: &DbWorker, ordinal: u32) -> Uuid {
        key(worker).file_row_id(&fingerprint(), ordinal).unwrap()
    }

    fn row(&self, ordinal: u32) -> &Row {
        self.rows.iter().find(|r| r.ordinal == ordinal).unwrap()
    }

    /// The commit of row `ordinal`: claiming its identity unless `identity` is false.
    pub(super) fn commit(
        &self,
        worker: &DbWorker,
        ordinal: u32,
        identity: bool,
        authorization: Option<RestoreAuthorization>,
    ) -> WriteCommand {
        let row = self.row(ordinal);
        WriteCommand::CommitImportedTransaction {
            transaction_id: TransactionId::from_uuid(self.ledger_id(worker, ordinal)),
            account_id: self.account,
            source_record_id: row.record,
            occurred_at: when(),
            amount: Money::new(row.minor, Currency::Usd),
            counterparty: Some("corner shop".to_owned()),
            memo: Some(format!("ROW {ordinal}")),
            transaction_date: None,
            category_id: None,
            forced: false,
            identity: identity.then(|| ImportIdentityClaim {
                identity_id: self.identity_id(worker, ordinal),
                components: ImportIdentityComponents::File {
                    file_fingerprint: FINGERPRINT.to_owned(),
                    row_ordinal: ordinal,
                },
            }),
            authorization,
        }
    }
}

/// Create a batch of the file (`FINGERPRINT`) with one record per `(ordinal, minor)`.
pub(super) fn upload(worker: &DbWorker, account: AccountId, rows: &[(u32, i64)]) -> Upload {
    let batch = SourceBatchId::new();
    worker
        .dispatch(
            meta(),
            WriteCommand::CreateSourceBatch {
                id: batch,
                source_type: "csv".to_owned(),
                source_name: None,
                file_fingerprint: Some(FINGERPRINT.to_owned()),
                parser_version: None,
                connector_connection_id: None,
            },
        )
        .unwrap();
    let rows = rows
        .iter()
        .map(|(ordinal, minor)| {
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
            Row {
                ordinal: *ordinal,
                minor: *minor,
                record,
            }
        })
        .collect();
    Upload {
        batch,
        account,
        rows,
    }
}

/// An upload whose every row is committed with its identity.
pub(super) fn imported(worker: &DbWorker, account: AccountId, rows: &[(u32, i64)]) -> Upload {
    let up = upload(worker, account, rows);
    for (ordinal, _) in rows {
        worker
            .dispatch(meta(), up.commit(worker, *ordinal, true, None))
            .unwrap();
    }
    up
}

pub(super) fn void(worker: &DbWorker, transaction: Uuid) {
    worker
        .dispatch(
            meta(),
            WriteCommand::VoidTransaction {
                transaction_id: TransactionId::from_uuid(transaction),
            },
        )
        .unwrap();
}

pub(super) fn raise(worker: &DbWorker) {
    worker
        .dispatch(
            meta(),
            WriteCommand::RaiseRestoreQuestion {
                file_fingerprint: FINGERPRINT.to_owned(),
            },
        )
        .unwrap();
}

pub(super) fn confirm(
    worker: &DbWorker,
    generation: u32,
) -> Result<crate::Outcome, crate::DbError> {
    worker.dispatch(
        meta(),
        WriteCommand::ConfirmRestore {
            question_id: question_id(worker),
            file_fingerprint: FINGERPRINT.to_owned(),
            generation,
        },
    )
}

pub(super) fn dismiss(worker: &DbWorker, generation: u32) {
    worker
        .dispatch(
            meta(),
            WriteCommand::DismissRestore {
                question_id: question_id(worker),
                generation,
            },
        )
        .unwrap();
}

pub(super) fn claim(worker: &DbWorker, generation: u32, by: &Upload) {
    worker
        .dispatch(
            meta(),
            WriteCommand::ClaimImportAnyway {
                question_id: question_id(worker),
                generation,
                source_record_id: by.rows[0].record,
            },
        )
        .unwrap();
}

/// `(status, generation, outcome, claimed batch, decided_at is set)` of the file's question.
pub(super) type QuestionState = (String, i64, Option<String>, Option<Uuid>, bool);

pub(super) fn question(worker: &DbWorker) -> Option<QuestionState> {
    worker
        .read_connection()
        .unwrap()
        .query_row(
            "SELECT status, generation, outcome, claimed_source_batch_id, decided_at IS NOT NULL
               FROM import_dispositions WHERE kind = 'restore_question'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .ok()
}

fn questions(worker: &DbWorker) -> i64 {
    count(
        worker,
        "SELECT COUNT(*) FROM import_dispositions WHERE kind = 'restore_question'",
    )
}

pub(super) fn pending(generation: i64) -> Option<QuestionState> {
    Some(("pending".to_owned(), generation, None, None, false))
}

pub(super) fn identity_target(worker: &DbWorker, ordinal: u32) -> Uuid {
    worker
        .read_connection()
        .unwrap()
        .query_row(
            "SELECT transaction_id FROM import_identities
              WHERE kind = 'file' AND row_ordinal = ?1",
            [i64::from(ordinal)],
            |r| r.get(0),
        )
        .unwrap()
}

pub(super) fn is_voided(worker: &DbWorker, transaction: Uuid) -> bool {
    worker
        .read_connection()
        .unwrap()
        .query_row(
            "SELECT voided_at IS NOT NULL FROM ledger_transactions WHERE id = ?1",
            [transaction],
            |r| r.get(0),
        )
        .unwrap()
}

/// At any time exactly one `committed` decision carries each identity (C2).
fn assert_one_committed_decision_per_identity(worker: &DbWorker) {
    let identities = count(worker, "SELECT COUNT(*) FROM import_identities");
    assert!(identities > 0);
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM import_identities i
              WHERE (SELECT COUNT(*) FROM dedupe_decisions d
                      WHERE d.identity_id = i.identity_id AND d.decision = 'committed') != 1"
        ),
        0,
        "every identity has exactly one committed decision"
    );
}

pub(super) fn copy_id(worker: &DbWorker, ordinal: i64, generation: i64) -> Uuid {
    key(worker)
        .content_id(
            "import.restore-copy",
            &[
                fingerprint().as_bytes().as_slice(),
                ordinal.to_be_bytes().as_slice(),
                generation.to_be_bytes().as_slice(),
            ],
        )
        .unwrap()
}

/// The decoded payload of every logged command of `kind`, oldest first.
fn logged(worker: &DbWorker, kind: &str) -> Vec<WriteCommand> {
    let conn = worker.read_connection().unwrap();
    let mut stmt = conn
        .prepare("SELECT payload FROM operation_log WHERE operation_type = ?1 ORDER BY op_seq")
        .unwrap();
    stmt.query_map([kind], |r| r.get::<_, Vec<u8>>(0))
        .unwrap()
        .map(|bytes| {
            crate::payload::decode_payload(crate::payload::PAYLOAD_SCHEMA_VERSION, &bytes.unwrap())
                .unwrap()
        })
        .collect()
}

/// The batch the claim audit line leads to: the audit row's command id, the logged claim with that id,
/// its record, that record's batch.
fn claimed_batch_by_audit_join(worker: &DbWorker) -> Uuid {
    let conn = worker.read_connection().unwrap();
    let command_id: Uuid = conn
        .query_row(
            "SELECT command_id FROM audit_events WHERE event_type = 'import.restore_claimed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let payload: Vec<u8> = conn
        .query_row(
            "SELECT payload FROM operation_log WHERE command_id = ?1",
            [command_id],
            |r| r.get(0),
        )
        .unwrap();
    let WriteCommand::ClaimImportAnyway {
        source_record_id, ..
    } = crate::payload::decode_payload(crate::payload::PAYLOAD_SCHEMA_VERSION, &payload).unwrap()
    else {
        panic!("the audit row's command is not a claim");
    };
    conn.query_row(
        "SELECT source_batch_id FROM source_records WHERE id = ?1",
        [source_record_id.as_uuid()],
        |r| r.get(0),
    )
    .unwrap()
}

#[test]
fn a_question_is_raised_only_over_a_file_whose_rows_are_all_voided_and_the_raise_computes_its_generation(
) {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    raise(&worker);
    assert_eq!(questions(&worker), 0, "a file nothing was imported from");

    let up = imported(&worker, account, &[(1, -700), (2, -300)]);
    raise(&worker);
    assert_eq!(questions(&worker), 0, "an active file asks nothing");

    void(&worker, up.ledger_id(&worker, 1));
    raise(&worker);
    assert_eq!(questions(&worker), 0, "a partial void asks nothing");

    void(&worker, up.ledger_id(&worker, 2));
    let rows_before = imported_transactions(&worker);
    raise(&worker);
    assert_eq!(question(&worker), pending(1));
    assert_eq!(
        imported_transactions(&worker),
        rows_before,
        "nothing commits"
    );

    raise(&worker);
    assert_eq!(
        (questions(&worker), question(&worker)),
        (1, pending(1)),
        "a re-upload while the question is pending does not raise the generation"
    );

    dismiss(&worker, 1);
    assert_eq!(
        question(&worker),
        Some((
            "resolved".to_owned(),
            1,
            Some("dismissed".to_owned()),
            None,
            true
        ))
    );
    raise(&worker);
    assert_eq!(
        question(&worker),
        pending(2),
        "a resolved question reopens at the next generation, clearing what the answer recorded"
    );
}

#[test]
fn a_confirmed_restore_commits_copies_that_carry_everything_but_attachments_and_obligations() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let up = imported(&worker, account, &[(1, -700)]);
    let original = up.ledger_id(&worker, 1);
    let txn = TransactionId::from_uuid(original);

    // What a person did to the row after the import.
    let category: Uuid = worker
        .read_connection()
        .unwrap()
        .query_row("SELECT id FROM categories LIMIT 1", [], |r| r.get(0))
        .unwrap();
    let category = core_ledger::CategoryId::from_uuid(category);
    let tag = TagId::new();
    for command in [
        WriteCommand::RecategorizeTransaction {
            transaction_id: txn,
            category_id: Some(category),
        },
        WriteCommand::CreateTag {
            id: tag,
            name: "trip".to_owned(),
            color: None,
        },
        WriteCommand::SetTags {
            transaction_id: txn,
            tag_ids: vec![tag],
        },
        WriteCommand::SetNote {
            transaction_id: txn,
            note: Some("split the cab".to_owned()),
        },
        WriteCommand::MarkReviewed {
            transaction_id: txn,
            reviewed: true,
        },
        WriteCommand::SetSplits {
            transaction_id: txn,
            lines: vec![
                SplitLineInput {
                    amount: Money::new(-500, Currency::Usd),
                    category_id: Some(category),
                    note: Some("mine".to_owned()),
                    tag_ids: vec![tag],
                },
                SplitLineInput {
                    amount: Money::new(-200, Currency::Usd),
                    category_id: None,
                    note: None,
                    tag_ids: vec![],
                },
            ],
        },
    ] {
        worker.dispatch(meta(), command).unwrap();
    }
    let original_split_ids: Vec<Uuid> = {
        let conn = worker.read_connection().unwrap();
        let mut stmt = conn
            .prepare("SELECT id FROM split_lines WHERE transaction_id = ?1 ORDER BY sort_order")
            .unwrap();
        stmt.query_map([original], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(original_split_ids.len(), 2);

    void(&worker, original);
    raise(&worker);
    confirm(&worker, 1).unwrap();

    let copy = copy_id(&worker, 1, 1);
    assert_eq!(
        identity_target(&worker, 1),
        copy,
        "the identity follows the copy"
    );
    assert!(is_voided(&worker, original), "the original stays voided");
    assert!(!is_voided(&worker, copy), "the copy is active");
    assert_eq!(
        question(&worker),
        Some((
            "resolved".to_owned(),
            1,
            Some("restored".to_owned()),
            None,
            true
        ))
    );

    let conn = worker.read_connection().unwrap();
    let (memo, counterparty, note): (Option<String>, Option<String>, Option<String>) = conn
        .query_row(
            "SELECT memo, counterparty, note FROM transaction_details WHERE transaction_id = ?1",
            [copy],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        (memo.as_deref(), counterparty.as_deref(), note.as_deref()),
        (Some("ROW 1"), Some("corner shop"), Some("split the cab"))
    );
    let (source, confidence, cat): (String, i64, Uuid) = conn
        .query_row(
            "SELECT source, confidence_bps, category_id FROM transaction_categorizations
              WHERE transaction_id = ?1",
            [copy],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        (source.as_str(), confidence, cat),
        ("user", 10_000, category.as_uuid()),
        "the category with the source and confidence it really had, never import_alias"
    );
    assert_eq!(
        count(
            &worker,
            &format!(
                "SELECT COUNT(*) FROM transaction_reviews WHERE reviewed = 1
                    AND transaction_id = x'{}'",
                copy.simple()
            )
        ),
        1,
        "the review state comes back"
    );
    assert_eq!(
        count(
            &worker,
            &format!(
                "SELECT COUNT(*) FROM transaction_tags WHERE tag_id = x'{}'
                    AND transaction_id = x'{}'",
                tag.as_uuid().simple(),
                copy.simple()
            )
        ),
        1
    );
    let copy_splits: Vec<(Uuid, i64, Option<String>)> = {
        let mut stmt = conn
            .prepare(
                "SELECT id, amount_minor, note FROM split_lines WHERE transaction_id = ?1
                  ORDER BY sort_order",
            )
            .unwrap();
        stmt.query_map([copy], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(
        copy_splits
            .iter()
            .map(|(_, minor, note)| (*minor, note.as_deref()))
            .collect::<Vec<_>>(),
        vec![(-500, Some("mine")), (-200, None)]
    );
    assert!(
        copy_splits
            .iter()
            .all(|(id, _, _)| !original_split_ids.contains(id)),
        "the lines are the copy's own"
    );
    assert_eq!(
        count(
            &worker,
            &format!(
                "SELECT COUNT(*) FROM split_line_tags WHERE split_line_id = x'{}'",
                copy_splits[0].0.simple()
            )
        ),
        1,
        "and so are their tags"
    );
    let linked: Uuid = conn
        .query_row(
            "SELECT source_record_id FROM source_provenance_links
              WHERE entity_id = ?1 AND relationship = 'created_from'",
            [copy],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        linked,
        up.rows[0].record.as_uuid(),
        "linked to the original's record"
    );
    drop(conn);
    assert_one_committed_decision_per_identity(&worker);
    assert_eq!(
        count(
            &worker,
            &format!(
                "SELECT COUNT(*) FROM dedupe_decisions WHERE transaction_id = x'{}'
                    AND identity_id IS NULL",
                original.simple()
            )
        ),
        1,
        "the superseded decision keeps its transaction, so the trail of the original survives"
    );

    // A second void and restore works: a new generation is a new copy.
    void(&worker, copy);
    raise(&worker);
    assert_eq!(question(&worker), pending(2));
    confirm(&worker, 2).unwrap();
    let second = copy_id(&worker, 1, 2);
    assert_ne!(second, copy);
    assert_eq!(identity_target(&worker, 1), second);
    assert!(is_voided(&worker, copy) && !is_voided(&worker, second));
    assert_one_committed_decision_per_identity(&worker);
}

#[test]
fn a_stale_answer_is_a_no_op_and_a_wrong_one_is_refused() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let up = imported(&worker, account, &[(1, -700)]);
    void(&worker, up.ledger_id(&worker, 1));
    raise(&worker);

    // The wrong generation, and a question nothing raised: nothing changes.
    let ledger_rows = count(&worker, "SELECT COUNT(*) FROM ledger_transactions");
    confirm(&worker, 2).unwrap();
    dismiss(&worker, 2);
    assert_eq!(question(&worker), pending(1));
    assert_eq!(
        count(&worker, "SELECT COUNT(*) FROM ledger_transactions"),
        ledger_rows,
        "a stale confirm restored nothing"
    );

    // Refused: another file's question id, a malformed fingerprint, generation zero.
    for (label, command) in [
        (
            "another file's question id",
            WriteCommand::ConfirmRestore {
                question_id: Uuid::from_u128(1),
                file_fingerprint: FINGERPRINT.to_owned(),
                generation: 1,
            },
        ),
        (
            "a malformed fingerprint",
            WriteCommand::RaiseRestoreQuestion {
                file_fingerprint: "sha256:ABC".to_owned(),
            },
        ),
        (
            "generation zero",
            WriteCommand::DismissRestore {
                question_id: question_id(&worker),
                generation: 0,
            },
        ),
    ] {
        assert_eq!(
            rejected(worker.dispatch(meta(), command)),
            RejectCode::PayloadInvalid,
            "{label}"
        );
    }
    assert_eq!(question(&worker), pending(1));

    // A claim whose record is in a batch of ANOTHER file: the batch does not carry the question's
    // fingerprint, so the claim is refused and the question stays as it was.
    let other_batch = SourceBatchId::new();
    let other_record = SourceRecordId::new();
    for command in [
        WriteCommand::CreateSourceBatch {
            id: other_batch,
            source_type: "csv".to_owned(),
            source_name: None,
            file_fingerprint: Some(
                "sha256:0000000000000000000000000000000000000000000000000000000000000002"
                    .to_owned(),
            ),
            parser_version: None,
            connector_connection_id: None,
        },
        WriteCommand::AttachSourceRecord {
            id: other_record,
            batch_id: other_batch,
            external_id: None,
            source_hash: "sha256:other-file".to_owned(),
            normalized_json: "{}".to_owned(),
            parse_confidence_bps: None,
        },
    ] {
        worker.dispatch(meta(), command).unwrap();
    }
    assert_eq!(
        rejected(worker.dispatch(
            meta(),
            WriteCommand::ClaimImportAnyway {
                question_id: question_id(&worker),
                generation: 1,
                source_record_id: other_record,
            },
        )),
        RejectCode::PayloadInvalid,
        "a claim through another file's batch"
    );
    assert_eq!(question(&worker), pending(1));

    // A confirm that answers, then a second confirm at the same generation: the question is no longer
    // pending, so it restores nothing again.
    confirm(&worker, 1).unwrap();
    let after = count(&worker, "SELECT COUNT(*) FROM ledger_transactions");
    confirm(&worker, 1).unwrap();
    dismiss(&worker, 1);
    assert_eq!(
        count(&worker, "SELECT COUNT(*) FROM ledger_transactions"),
        after
    );
    assert_eq!(
        question(&worker).map(|q| q.2),
        Some(Some("restored".to_owned())),
        "the first answer won"
    );
}

#[test]
fn a_dismissed_question_leaves_the_rows_voided() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let up = imported(&worker, account, &[(1, -700), (2, -300)]);
    let originals = [up.ledger_id(&worker, 1), up.ledger_id(&worker, 2)];
    originals.iter().for_each(|t| void(&worker, *t));
    raise(&worker);
    dismiss(&worker, 1);
    let ledger_rows = count(&worker, "SELECT COUNT(*) FROM ledger_transactions");
    confirm(&worker, 1).unwrap();
    assert_eq!(
        count(&worker, "SELECT COUNT(*) FROM ledger_transactions"),
        ledger_rows,
        "a confirm after a dismiss restores nothing"
    );
    assert!(originals.iter().all(|t| is_voided(&worker, *t)));
    assert_eq!(identity_target(&worker, 1), originals[0]);
}

#[test]
fn a_claimed_upload_commits_over_the_voided_identities_and_nothing_else_does() {
    let (_dir, worker) = worker();
    let checking = account(&worker, "Checking");
    let savings = account(&worker, "Savings");
    let first = imported(&worker, checking, &[(1, -700), (2, -300)]);
    [1, 2]
        .iter()
        .for_each(|o| void(&worker, first.ledger_id(&worker, *o)));
    raise(&worker);

    // The same file uploaded again to another account; its map routes ordinals 1 and 3 only.
    let second = upload(&worker, savings, &[(1, -700), (3, -450)]);
    let authorization = |generation: u32| {
        Some(RestoreAuthorization {
            question_id: question_id(&worker),
            generation,
        })
    };
    let active_before = imported_transactions(&worker);

    // Before any claim, a row commits nothing over a voided identity, with or without the member.
    for authorization in [None, authorization(1)] {
        worker
            .dispatch(meta(), second.commit(&worker, 1, true, authorization))
            .unwrap();
    }
    assert_eq!(identity_target(&worker, 1), first.ledger_id(&worker, 1));
    assert_eq!(imported_transactions(&worker), active_before);

    claim(&worker, 1, &second);
    assert_eq!(
        question(&worker),
        Some((
            "resolved".to_owned(),
            1,
            Some("import_anyway".to_owned()),
            Some(second.batch.as_uuid()),
            true
        ))
    );
    // The audit line names no batch itself: its command id joins to the logged claim, and the claim's
    // record to the claimed batch.
    assert_eq!(
        claimed_batch_by_audit_join(&worker),
        second.batch.as_uuid(),
        "the audit row's command id joins to the claim that won"
    );

    // A row without the member, with another generation, and a row of another batch: no-ops.
    let third = upload(&worker, checking, &[(1, -700)]);
    for command in [
        second.commit(&worker, 1, true, None),
        second.commit(&worker, 1, true, authorization(2)),
        third.commit(&worker, 1, true, authorization(1)),
    ] {
        worker.dispatch(meta(), command).unwrap();
    }
    assert_eq!(identity_target(&worker, 1), first.ledger_id(&worker, 1));

    // The claimed batch's rows commit: ordinal 1's identity moves, ordinal 3 gets one, ordinal 2 (the
    // map left it out) stays on its voided row.
    for ordinal in [1, 3] {
        worker
            .dispatch(
                meta(),
                second.commit(&worker, ordinal, true, authorization(1)),
            )
            .unwrap();
    }
    assert_eq!(identity_target(&worker, 1), second.ledger_id(&worker, 1));
    assert_eq!(identity_target(&worker, 3), second.ledger_id(&worker, 3));
    assert_eq!(identity_target(&worker, 2), first.ledger_id(&worker, 2));
    assert!(is_voided(&worker, first.ledger_id(&worker, 2)));
    let (account, minor): (Uuid, i64) = worker
        .read_connection()
        .unwrap()
        .query_row(
            "SELECT account_id, amount_minor FROM import_identities WHERE row_ordinal = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        (account, minor),
        (savings.as_uuid(), -700),
        "the identity's snapshot is the new row's: the new account"
    );
    assert_eq!(imported_transactions(&worker), active_before + 2);
    assert_one_committed_decision_per_identity(&worker);

    // The file is now "already imported": two identities are active, so a raise asks nothing, and a
    // second claim finds the question resolved.
    raise(&worker);
    assert_eq!(
        question(&worker).map(|q| (q.0, q.1)),
        Some(("resolved".to_owned(), 1))
    );
    claim(&worker, 1, &third);
    assert_eq!(question(&worker).unwrap().3, Some(second.batch.as_uuid()));
}

#[test]
fn a_question_resolved_import_anyway_reopens_once_the_claimed_rows_are_voided_and_clears_the_claim()
{
    let (_dir, worker) = worker();
    let checking = account(&worker, "Checking");
    let savings = account(&worker, "Savings");
    let first = imported(&worker, checking, &[(1, -700), (2, -300)]);
    [1, 2]
        .iter()
        .for_each(|o| void(&worker, first.ledger_id(&worker, *o)));
    raise(&worker);
    let second = upload(&worker, savings, &[(1, -700), (2, -300)]);
    claim(&worker, 1, &second);
    let authorization = Some(RestoreAuthorization {
        question_id: question_id(&worker),
        generation: 1,
    });
    for ordinal in [1, 2] {
        worker
            .dispatch(
                meta(),
                second.commit(&worker, ordinal, true, authorization.clone()),
            )
            .unwrap();
    }
    let resolved = question(&worker).unwrap();
    assert_eq!(
        (resolved.0.as_str(), resolved.2.as_deref(), resolved.3),
        (
            "resolved",
            Some("import_anyway"),
            Some(second.batch.as_uuid())
        )
    );

    // While the claimed rows are active the file is "already imported": a raise asks nothing.
    raise(&worker);
    assert_eq!(question(&worker), Some(resolved));

    // The person voids the claimed rows; a later re-upload reopens the question at the next
    // generation, and the answer's outcome and claimed batch do not outlive it.
    [1, 2]
        .iter()
        .for_each(|o| void(&worker, second.ledger_id(&worker, *o)));
    raise(&worker);
    assert_eq!(question(&worker), pending(2));
    assert_eq!(questions(&worker), 1);
    assert_eq!(
        count(
            &worker,
            "SELECT COUNT(*) FROM import_dispositions
              WHERE kind = 'restore_question'
                AND outcome IS NULL AND claimed_source_batch_id IS NULL AND detail IS NULL"
        ),
        1
    );
}

#[test]
fn a_raise_after_a_claim_whose_rows_have_partly_landed_and_are_active_is_a_no_op() {
    let (_dir, worker) = worker();
    let checking = account(&worker, "Checking");
    let savings = account(&worker, "Savings");
    let first = imported(&worker, checking, &[(1, -700), (2, -300)]);
    [1, 2]
        .iter()
        .for_each(|o| void(&worker, first.ledger_id(&worker, *o)));
    raise(&worker);
    let second = upload(&worker, savings, &[(1, -700), (2, -300)]);
    claim(&worker, 1, &second);
    let authorization = Some(RestoreAuthorization {
        question_id: question_id(&worker),
        generation: 1,
    });

    // Only ordinal 1 of the claimed batch has landed; ordinal 2 is still on its voided original.
    worker
        .dispatch(
            meta(),
            second.commit(&worker, 1, true, authorization.clone()),
        )
        .unwrap();
    let state = question(&worker);
    raise(&worker);
    assert_eq!(
        question(&worker),
        state,
        "the question is still the claim that won"
    );
    assert_eq!(identity_target(&worker, 1), second.ledger_id(&worker, 1));
    assert_eq!(identity_target(&worker, 2), first.ledger_id(&worker, 2));

    // The rest lands afterward, through the row gate, at the generation the claim won.
    worker
        .dispatch(meta(), second.commit(&worker, 2, true, authorization))
        .unwrap();
    assert_eq!(identity_target(&worker, 2), second.ledger_id(&worker, 2));
    assert_eq!(question(&worker), state);
}

#[test]
fn a_restore_that_wins_makes_the_claim_and_every_row_a_no_op_and_a_claim_that_wins_makes_a_restore_one(
) {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let first = imported(&worker, account, &[(1, -700)]);
    void(&worker, first.ledger_id(&worker, 1));
    raise(&worker);
    let second = upload(&worker, account, &[(1, -700)]);

    // Restore wins: the claim and the authorized row do nothing.
    confirm(&worker, 1).unwrap();
    let restored = copy_id(&worker, 1, 1);
    claim(&worker, 1, &second);
    assert_eq!(question(&worker).unwrap().2.as_deref(), Some("restored"));
    let rows = count(&worker, "SELECT COUNT(*) FROM ledger_transactions");
    worker
        .dispatch(
            meta(),
            second.commit(
                &worker,
                1,
                true,
                Some(RestoreAuthorization {
                    question_id: question_id(&worker),
                    generation: 1,
                }),
            ),
        )
        .unwrap();
    assert_eq!(identity_target(&worker, 1), restored);
    assert_eq!(
        count(&worker, "SELECT COUNT(*) FROM ledger_transactions"),
        rows,
        "the row committed nothing: the question is not resolved import_anyway"
    );

    // Claim wins (generation 2): a restore is then a no-op and the original claimant's row commits.
    void(&worker, restored);
    raise(&worker);
    claim(&worker, 2, &second);
    let rows = count(&worker, "SELECT COUNT(*) FROM ledger_transactions");
    confirm(&worker, 2).unwrap();
    assert_eq!(
        count(&worker, "SELECT COUNT(*) FROM ledger_transactions"),
        rows
    );
    worker
        .dispatch(
            meta(),
            second.commit(
                &worker,
                1,
                true,
                Some(RestoreAuthorization {
                    question_id: question_id(&worker),
                    generation: 2,
                }),
            ),
        )
        .unwrap();
    assert_eq!(identity_target(&worker, 1), second.ledger_id(&worker, 1));
    assert_one_committed_decision_per_identity(&worker);
}

#[test]
fn an_authorization_is_refused_when_it_is_not_for_a_file_identity_of_its_own_question() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let up = upload(&worker, account, &[(1, -700)]);
    // No identity at all, and another file's question.
    for (label, command) in [
        (
            "an authorization with no identity",
            up.commit(
                &worker,
                1,
                false,
                Some(RestoreAuthorization {
                    question_id: question_id(&worker),
                    generation: 1,
                }),
            ),
        ),
        (
            "an authorization naming another question",
            up.commit(
                &worker,
                1,
                true,
                Some(RestoreAuthorization {
                    question_id: Uuid::from_u128(7),
                    generation: 1,
                }),
            ),
        ),
    ] {
        assert_eq!(
            rejected(worker.dispatch(meta(), command)),
            RejectCode::PayloadInvalid,
            "{label}"
        );
    }
    assert_eq!(count(&worker, "SELECT COUNT(*) FROM import_identities"), 0);

    // Only a file row has a question: a provider claim that carries an authorization is refused.
    let (_, provider) = provider_row(&worker, account, "TXN-1", -1_234, "COFFEE");
    let WriteCommand::CommitImportedTransaction {
        transaction_id,
        account_id,
        source_record_id,
        occurred_at,
        amount,
        counterparty,
        memo,
        transaction_date,
        category_id,
        forced,
        identity,
        ..
    } = provider
    else {
        unreachable!()
    };
    let authorized_provider = WriteCommand::CommitImportedTransaction {
        transaction_id,
        account_id,
        source_record_id,
        occurred_at,
        amount,
        counterparty,
        memo,
        transaction_date,
        category_id,
        forced,
        identity,
        authorization: Some(RestoreAuthorization {
            question_id: question_id(&worker),
            generation: 1,
        }),
    };
    assert_eq!(
        rejected(worker.dispatch(meta(), authorized_provider)),
        RejectCode::PayloadInvalid
    );
    assert_eq!(count(&worker, "SELECT COUNT(*) FROM import_identities"), 0);
}

/// The state of a vault that re-imported a voided file silently under #359: the identities still
/// point at the voided originals, and the same rows are active under another batch, identity-less.
fn silently_restored(worker: &DbWorker, account: AccountId) -> (Upload, Upload) {
    let first = imported(worker, account, &[(1, -700), (2, -300)]);
    [1, 2]
        .iter()
        .for_each(|o| void(worker, first.ledger_id(worker, *o)));
    let silent = upload(worker, account, &[(1, -700), (2, -300)]);
    for ordinal in [1, 2] {
        worker
            .dispatch(meta(), silent.commit(worker, ordinal, false, None))
            .unwrap();
    }
    (first, silent)
}

fn repoint(worker: &DbWorker) {
    worker
        .dispatch(
            meta(),
            WriteCommand::RepointImportIdentities {
                file_fingerprint: FINGERPRINT.to_owned(),
            },
        )
        .unwrap();
}

#[test]
fn private_repoint_records_only_the_batch_that_supplied_the_copies() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let (_, silent) = silently_restored(&worker, account);
    let _unrelated = upload(&worker, account, &[(1, -700)]);
    repoint(&worker);
    repoint(&worker);
    let conn = worker.read_connection().unwrap();
    let mut stmt=conn.prepare("SELECT m.batch_id FROM private_import_members m JOIN operation_log l ON l.command_id=m.member_id WHERE m.kind='command' AND m.result='applied' AND l.operation_type='repoint_import_identities'").unwrap();
    let batches: Vec<Uuid> = stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(batches, vec![silent.batch.as_uuid()]);
}

#[test]
fn private_raise_fault_rolls_back_the_transition_and_answer_fault_preserves_money() {
    let (_dir, worker) = worker();
    let target = account(&worker, "Checking");
    let first = imported(&worker, target, &[(1, -700)]);
    void(&worker, first.ledger_id(&worker, 1));
    let held = upload(&worker, target, &[(1, -700)]);
    let route = std::collections::BTreeMap::new();
    let stage = || {
        worker.stage_file_batch(
            held.batch.as_uuid(),
            &importer_core::ParsedBatch {
                source_format: "csv".into(),
                accounts: vec![],
                records: vec![],
                warnings: vec![],
                skipped: vec![],
            },
            &crate::FileImportTarget::Routed(&route),
            Some((meta(), FINGERPRINT.to_owned())),
        )
    };
    worker.lock().conn.execute_batch("CREATE TEMP TRIGGER fail_evidence BEFORE INSERT ON private_import_members WHEN NEW.question_id IS NOT NULL BEGIN SELECT RAISE(ABORT,'question fault'); END;").unwrap();
    let before = super::import_identity::import_image(&worker);
    assert!(stage().unwrap_err().to_string().contains("question fault"));
    assert_eq!(super::import_identity::import_image(&worker), before);
    assert_eq!(question(&worker), None);
    assert_eq!(
        count(
            &worker,
            "SELECT COUNT(*) FROM audit_events WHERE event_type='import.restore_question_raised'"
        ),
        0
    );
    worker
        .lock()
        .conn
        .execute_batch("DROP TRIGGER fail_evidence")
        .unwrap();
    stage().unwrap();
    assert_eq!(question(&worker), pending(1));
    let before = super::import_identity::import_image(&worker);
    let money = imported_transactions(&worker);
    worker.lock().conn.execute_batch("CREATE TEMP TRIGGER fail_answer BEFORE INSERT ON private_import_members WHEN NEW.question_id IS NOT NULL BEGIN SELECT RAISE(ABORT,'answer fault'); END;").unwrap();
    assert!(confirm(&worker, 1)
        .unwrap_err()
        .to_string()
        .contains("answer fault"));
    assert_eq!(question(&worker), pending(1));
    assert_eq!(imported_transactions(&worker), money);
    assert_eq!(identity_target(&worker, 1), first.ledger_id(&worker, 1));
    assert_eq!(super::import_identity::import_image(&worker), before);
}

#[test]
fn replay_pending_to_reopened_binds_the_answer_to_the_upload() {
    changed_raise_replay(true, false);
}

#[test]
fn replay_reopened_to_pending_keeps_the_peer_answer_independent_despite_old_audit() {
    changed_raise_replay(false, false);
}

#[test]
fn replay_with_damaged_upload_ownership_holds_the_answer_atomically() {
    changed_raise_replay(true, true);
}

fn stage_held_raise(w: &DbWorker, target: AccountId) -> (Uuid, Uuid) {
    let held = upload(w, target, &[(1, -700)]);
    let original = meta();
    let command = original.command_id;
    w.stage_file_batch(
        held.batch.as_uuid(),
        &importer_core::ParsedBatch {
            source_format: "csv".into(),
            accounts: vec![],
            records: vec![],
            warnings: vec![],
            skipped: vec![],
        },
        &crate::FileImportTarget::Single(target.as_uuid()),
        Some((original, FINGERPRINT.into())),
    )
    .unwrap();
    (held.batch.as_uuid(), command)
}

fn assert_dismiss_held(w: &DbWorker, generation: u32) {
    let before = super::import_identity::import_image(w);
    let money = imported_transactions(w);
    let audit = count(w, "SELECT count(*) FROM audit_events");
    let result = w.dispatch(
        meta(),
        WriteCommand::DismissRestore {
            question_id: question_id(w),
            generation,
        },
    );
    assert!(matches!(result, Err(crate::DbError::PrivateImportHistory)));
    assert_eq!(question(w), pending(i64::from(generation)));
    assert_eq!(super::import_identity::import_image(w), before);
    assert_eq!(imported_transactions(w), money);
    assert_eq!(count(w, "SELECT count(*) FROM audit_events"), audit);
}

#[test]
fn missing_original_raise_member_does_not_prove_independence() {
    let (_dir, w) = worker();
    let target = account(&w, "Checking");
    let first = imported(&w, target, &[(1, -700)]);
    void(&w, first.ledger_id(&w, 1));
    let (batch, command) = stage_held_raise(&w, target);
    assert_eq!(question(&w), pending(1));
    assert_eq!(w.lock().conn.execute(
        "DELETE FROM private_import_members WHERE kind='command' AND batch_id=?1 AND member_id=?2",
        [batch, command],
    ).unwrap(), 1);
    assert_dismiss_held(&w, 1);
}

#[test]
fn swapped_pending_uploads_cannot_reparent_a_replayed_raise() {
    changed_raise_replay_case(true, false, true);
}

fn changed_raise_replay(was_pending: bool, damage: bool) {
    changed_raise_replay_case(was_pending, damage, false);
}

fn changed_raise_replay_case(was_pending: bool, damage: bool, swap: bool) {
    let (dir, live) = worker();
    let target = account(&live, "Checking");
    let first = imported(&live, target, &[(1, -700)]);
    void(&live, first.ledger_id(&live, 1));
    let peer_raise = WriteCommand::RaiseRestoreQuestion {
        file_fingerprint: FINGERPRINT.into(),
    };
    pulled(&live, 4, peer_raise.clone());
    if !was_pending {
        pulled_dismiss(&live, 5, 1);
    }
    live.initialize_base_image(5).unwrap();
    let held = upload(&live, target, &[(1, -700)]);
    let original = meta();
    live.stage_file_batch(
        held.batch.as_uuid(),
        &importer_core::ParsedBatch {
            source_format: "csv".into(),
            accounts: vec![],
            records: vec![],
            warnings: vec![],
            skipped: vec![],
        },
        &crate::FileImportTarget::Single(target.as_uuid()),
        Some((original.clone(), FINGERPRINT.into())),
    )
    .unwrap();
    let evidence = |w: &DbWorker| {
        w.read_connection().unwrap().query_row(
        "SELECT question_generation,pre_effect_image FROM private_import_members WHERE kind='command' AND member_id=?1 AND batch_id=?2",
        [original.command_id,held.batch.as_uuid()],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,Vec<u8>>(1)?))).unwrap()
    };
    let saved = evidence(&live);
    assert_eq!(saved.0, if was_pending { 1 } else { 2 });
    let other = swap.then(|| stage_held_raise(&live, target));
    let image = live.capture_preservation().unwrap();
    let mut scratch = live
        .rollback_to(5, &dir.path().join("trial-raise.db"))
        .unwrap();
    if was_pending {
        pulled_dismiss(scratch.worker(), 6, 1);
    } else {
        pulled(scratch.worker(), 6, peer_raise);
    }
    let done = scratch.rebase_local(image.local()).unwrap();
    assert_eq!(done.plan.queued().count(), 0);
    scratch.overlay_class3(&image).unwrap();
    let w = scratch.worker();
    assert_eq!(question(w), pending(2));
    assert_eq!(evidence(w), saved);
    if let Some((second, other_command)) = other {
        let first = held.batch.as_uuid();
        for (command, from, to) in [
            (original.command_id, first, second),
            (other_command, second, first),
        ] {
            assert_eq!(
                w.lock()
                    .conn
                    .execute(
                        "UPDATE private_import_members SET batch_id=?3,owner_id=?3
                 WHERE kind='command' AND member_id=?1 AND batch_id=?2 AND owner_id=?2",
                        [command, from, to],
                    )
                    .unwrap(),
                1
            );
        }
        assert_dismiss_held(w, 2);
        return;
    }
    assert_eq!(w.read_connection().unwrap().query_row("SELECT count(*) FROM audit_events WHERE event_type='import.restore_question_raised' AND command_id=?1",[original.command_id],|r|r.get::<_,i64>(0)).unwrap(),1);
    if damage {
        w.lock().conn.execute("UPDATE private_import_members SET owner_id=NULL WHERE kind='command' AND member_id=?1",[original.command_id]).unwrap();
    }
    let before = super::import_identity::import_image(w);
    let answer = meta();
    let result = w.dispatch(
        answer.clone(),
        WriteCommand::DismissRestore {
            question_id: question_id(w),
            generation: 2,
        },
    );
    if damage {
        assert!(matches!(result, Err(crate::DbError::PrivateImportHistory)));
        assert_eq!(before, super::import_identity::import_image(w));
        assert_eq!(question(w), pending(2));
        return;
    }
    result.unwrap();
    assert_eq!(question(w).unwrap().2.as_deref(), Some("dismissed"));
    assert_eq!(evidence(w), saved);
    let conn = w.read_connection().unwrap();
    let mut stmt = conn.prepare("SELECT batch_id,question_generation FROM private_import_members WHERE kind='command' AND member_id=?1").unwrap();
    let parents = stmt
        .query_map([answer.command_id], |r| {
            Ok((r.get::<_, Uuid>(0)?, r.get::<_, i64>(1)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        parents,
        if was_pending {
            vec![(held.batch.as_uuid(), 2)]
        } else {
            vec![]
        }
    );
}

#[test]
fn private_pending_upload_does_not_own_an_answer_to_a_pulled_question() {
    let (_dir, worker) = worker();
    let target = account(&worker, "Checking");
    let first = imported(&worker, target, &[(1, -700)]);
    void(&worker, first.ledger_id(&worker, 1));
    worker.initialize_base_image(5).unwrap();
    pulled(
        &worker,
        6,
        WriteCommand::RaiseRestoreQuestion {
            file_fingerprint: FINGERPRINT.into(),
        },
    );
    let held = upload(&worker, target, &[(1, -700)]);
    worker
        .stage_file_batch(
            held.batch.as_uuid(),
            &importer_core::ParsedBatch {
                source_format: "csv".into(),
                accounts: vec![],
                records: vec![],
                warnings: vec![],
                skipped: vec![],
            },
            &crate::FileImportTarget::Single(target.as_uuid()),
            Some((meta(), FINGERPRINT.to_owned())),
        )
        .unwrap();
    dismiss(&worker, 1);
    assert_eq!(question(&worker).unwrap().2.as_deref(), Some("dismissed"));
    assert_eq!(count(&worker,"SELECT count(*) FROM private_import_members m JOIN operation_log l ON m.member_id=l.command_id WHERE l.operation_type='raise_restore_question' AND m.question_generation=1"),1);
    assert_eq!(count(&worker,"SELECT count(*) FROM private_import_members m JOIN operation_log l ON m.member_id=l.command_id WHERE l.operation_type='dismiss_restore'"),0);
}

#[test]
fn the_interim_repoint_moves_each_identity_to_its_active_copy_once() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let (first, silent) = silently_restored(&worker, account);

    // C4(c): a question is never raised over rows the person already re-imported.
    raise(&worker);
    assert_eq!(questions(&worker), 0);

    let repointed_audits = |worker: &DbWorker| {
        count(
            worker,
            "SELECT COUNT(*) FROM audit_events WHERE event_type = 'import.identities_repointed'",
        )
    };
    assert_eq!(repointed_audits(&worker), 0);
    repoint(&worker);
    assert_eq!(
        repointed_audits(&worker),
        1,
        "a repoint that moved something leaves its audit line"
    );
    for ordinal in [1, 2] {
        assert_eq!(
            identity_target(&worker, ordinal),
            silent.ledger_id(&worker, ordinal),
            "ordinal {ordinal}"
        );
        assert!(is_voided(&worker, first.ledger_id(&worker, ordinal)));
    }
    assert_one_committed_decision_per_identity(&worker);
    // The decision that carries the identity is the active copy's.
    assert_eq!(
        count(
            &worker,
            "SELECT COUNT(*) FROM dedupe_decisions d JOIN import_identities i
               ON i.identity_id = d.identity_id AND i.transaction_id = d.transaction_id
              WHERE d.decision = 'committed'"
        ),
        2
    );

    // A second apply is a no-op, and now the file is active, so a raise still asks nothing.
    let digest = |worker: &DbWorker| -> String {
        worker
            .read_connection()
            .unwrap()
            .query_row(
                "SELECT group_concat(hex(identity_id) || hex(transaction_id) || posted_date ||
                                     hex(account_id), ',')
                   FROM (SELECT * FROM import_identities ORDER BY identity_id)",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    let (before, decisions) = (
        digest(&worker),
        count(&worker, "SELECT COUNT(*) FROM dedupe_decisions"),
    );
    repoint(&worker);
    raise(&worker);
    assert_eq!(
        repointed_audits(&worker),
        1,
        "the idempotent second apply leaves no audit line"
    );
    assert_eq!(digest(&worker), before);
    assert_eq!(
        count(&worker, "SELECT COUNT(*) FROM dedupe_decisions"),
        decisions
    );
    assert_eq!(questions(&worker), 0);
}

#[test]
fn the_interim_repoint_picks_the_lowest_ledger_id_and_ignores_what_is_not_this_files() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let (_, silent) = silently_restored(&worker, account);
    // A second silent re-import of the same file: two active copies for each ordinal.
    let another = upload(&worker, account, &[(1, -700), (2, -300)]);
    for ordinal in [1, 2] {
        worker
            .dispatch(meta(), another.commit(&worker, ordinal, false, None))
            .unwrap();
    }
    // Another file's batch with an active identity-less row at the same ordinal: not eligible.
    let other = SourceBatchId::new();
    let other_record = SourceRecordId::new();
    for command in [
        WriteCommand::CreateSourceBatch {
            id: other,
            source_type: "csv".to_owned(),
            source_name: None,
            file_fingerprint: Some(
                "sha256:0000000000000000000000000000000000000000000000000000000000000001"
                    .to_owned(),
            ),
            parser_version: None,
            connector_connection_id: None,
        },
        WriteCommand::AttachSourceRecord {
            id: other_record,
            batch_id: other,
            external_id: None,
            source_hash: "sha256:other".to_owned(),
            normalized_json: "{}".to_owned(),
            parse_confidence_bps: None,
        },
    ] {
        worker.dispatch(meta(), command).unwrap();
    }
    // An active transaction at content(another, 1) can only be this file's; one at a batch of the
    // other file, and one with the right id but no created_from link, must not qualify.
    let unlinked = upload(&worker, account, &[(1, -700)]);
    worker
        .dispatch(
            meta(),
            WriteCommand::RecordTransaction {
                transaction_id: TransactionId::from_uuid(unlinked.ledger_id(&worker, 1)),
                account_id: account,
                amount: Money::new(-700, Currency::Usd),
                occurred_at: when(),
            },
        )
        .unwrap();
    worker
        .dispatch(
            meta(),
            WriteCommand::CommitImportedTransaction {
                transaction_id: TransactionId::from_uuid(
                    key(&worker)
                        .content_id(
                            "txn.import",
                            &[
                                other.as_uuid().as_bytes().as_slice(),
                                1_i64.to_be_bytes().as_slice(),
                            ],
                        )
                        .unwrap(),
                ),
                account_id: account,
                source_record_id: other_record,
                occurred_at: when(),
                amount: Money::new(-700, Currency::Usd),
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

    repoint(&worker);
    for ordinal in [1, 2] {
        let lowest = [
            silent.ledger_id(&worker, ordinal),
            another.ledger_id(&worker, ordinal),
        ]
        .into_iter()
        .min_by_key(|id| *id.as_bytes())
        .unwrap();
        assert_eq!(
            identity_target(&worker, ordinal),
            lowest,
            "ordinal {ordinal}"
        );
    }
    assert_one_committed_decision_per_identity(&worker);
}

#[test]
fn the_repoint_snapshot_is_the_one_the_backfill_derives_for_the_same_row() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    // A file row committed without an identity, with the staging row a commit leaves behind.
    let up = upload(&worker, account, &[(1, -1_299)]);
    let commit = up.commit(&worker, 1, false, None);
    worker.dispatch(meta(), commit).unwrap();
    let ledger = up.ledger_id(&worker, 1);
    {
        let conn = worker.read_connection().unwrap();
        crate::ingestion::stage_transaction(
            &conn,
            &crate::ingestion::NewStagedTransaction {
                source_record_id: up.rows[0].record.as_uuid(),
                proposed_account_id: Some(account.as_uuid()),
                posted_at: "2026-03-04",
                transaction_date: None,
                amount_minor: -1_299,
                currency: "USD",
                normalized_merchant: None,
                description: None,
                imported_category: None,
                txn_fingerprint: "file|1",
                row_ordinal: 1,
            },
        )
        .unwrap();
        conn.execute(
            "UPDATE staged_transactions SET commit_status = 'committed',
                    committed_transaction_id = ?1",
            [ledger],
        )
        .unwrap();
    }
    // The backfill's own derivation, from the staging row.
    let conn = worker.read_connection().unwrap();
    crate::import_identity_backfill::backfill(&conn).unwrap();
    let backfilled: (Uuid, i64, String, String) = conn
        .query_row(
            "SELECT account_id, amount_minor, currency, posted_date FROM import_identities",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    // The repoint's derivation, from the ledger rows alone.
    let snapshot = crate::apply::import_identity::Snapshot::of_transaction(&conn, ledger)
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            snapshot.account_id,
            snapshot.amount_minor,
            snapshot.currency,
            snapshot.posted_date
        ),
        backfilled
    );
}

#[test]
fn a_voided_copy_is_no_interim_and_the_question_is_asked_over_it() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let (first, silent) = silently_restored(&worker, account);
    // The person voids the silent re-import too: there is no active row left.
    for ordinal in [1, 2] {
        void(&worker, silent.ledger_id(&worker, ordinal));
    }
    repoint(&worker);
    for ordinal in [1, 2] {
        assert_eq!(
            identity_target(&worker, ordinal),
            first.ledger_id(&worker, ordinal),
            "a voided copy is not a place to repoint to"
        );
    }
    raise(&worker);
    assert_eq!(question(&worker), pending(1), "so the file asks");
}

#[test]
fn a_transaction_at_a_batchs_row_id_but_made_from_another_batch_is_no_interim_copy() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let first = imported(&worker, account, &[(1, -700)]);
    void(&worker, first.ledger_id(&worker, 1));
    // Two more uploads of the file. A transaction with the ledger id of `b`'s row 1 is committed from
    // a record of `c`: its created_from link says another batch, so it is not b's copy.
    let b = upload(&worker, account, &[(1, -700)]);
    let c = upload(&worker, account, &[(1, -700)]);
    let WriteCommand::CommitImportedTransaction {
        account_id,
        source_record_id,
        occurred_at,
        amount,
        counterparty,
        memo,
        transaction_date,
        category_id,
        forced,
        ..
    } = c.commit(&worker, 1, false, None)
    else {
        unreachable!()
    };
    worker
        .dispatch(
            meta(),
            WriteCommand::CommitImportedTransaction {
                transaction_id: TransactionId::from_uuid(b.ledger_id(&worker, 1)),
                account_id,
                source_record_id,
                occurred_at,
                amount,
                counterparty,
                memo,
                transaction_date,
                category_id,
                forced,
                identity: None,
                authorization: None,
            },
        )
        .unwrap();
    repoint(&worker);
    assert_eq!(
        identity_target(&worker, 1),
        first.ledger_id(&worker, 1),
        "nothing is repointed"
    );
}

/// A device whose answer lost its race still has the command in its log, with the question id and
/// generation it answered, and no restore copy exists: what a later "answered elsewhere" state reads.
#[test]
fn a_confirm_that_loses_to_a_dismiss_stays_in_the_log_and_restores_nothing() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let up = imported(&worker, account, &[(1, -700)]);
    void(&worker, up.ledger_id(&worker, 1));
    raise(&worker);
    dismiss(&worker, 1);
    let rows = count(&worker, "SELECT COUNT(*) FROM ledger_transactions");
    confirm(&worker, 1).unwrap();

    let confirms = logged(&worker, "confirm_restore");
    assert_eq!(confirms.len(), 1, "the loser is in the log");
    let WriteCommand::ConfirmRestore {
        question_id: logged_question,
        generation,
        ..
    } = &confirms[0]
    else {
        unreachable!()
    };
    assert_eq!(
        (*logged_question, *generation),
        (question_id(&worker), 1),
        "with the question id and the generation it answered"
    );
    assert_eq!(
        count(&worker, "SELECT COUNT(*) FROM ledger_transactions"),
        rows
    );
    assert_eq!(
        count(
            &worker,
            &format!(
                "SELECT COUNT(*) FROM ledger_transactions WHERE id = x'{}'",
                copy_id(&worker, 1, 1).simple()
            )
        ),
        0,
        "no restore copy exists"
    );
    assert_eq!(
        question(&worker).and_then(|q| q.2).as_deref(),
        Some("dismissed"),
        "the answer that won is on the question row"
    );
}

#[test]
fn private_import_only_the_winning_claim_qualifies_before_any_row_commits() {
    let (_dir, worker) = voided_and_raised();
    let account = account(&worker, "Other");
    let winner = upload(&worker, account, &[(1, -700), (2, -900)]);
    let other = upload(&worker, account, &[(1, -700)]);
    let q = question_id(&worker);
    let transactions = count(&worker, "SELECT COUNT(*) FROM ledger_transactions");
    let winning = meta();
    let record = winner.rows[1].record;
    let command = WriteCommand::ClaimImportAnyway {
        question_id: q,
        generation: 1,
        source_record_id: record,
    };
    worker.dispatch(winning.clone(), command.clone()).unwrap();
    assert_eq!(claimed_batch_by_audit_join(&worker), winner.batch.as_uuid());
    let before = super::import_identity::import_image(&worker);
    assert!(matches!(
        worker.dispatch(winning.clone(), command.clone()).unwrap(),
        crate::Outcome::Replayed { .. }
    ));
    assert_eq!(super::import_identity::import_image(&worker), before);

    // A new command with the identical payload sees the winning batch in the
    // disposition too, but did not make the transition. Neither did another upload.
    let repeat = meta();
    worker.dispatch(repeat.clone(), command).unwrap();
    let losing = meta();
    worker
        .dispatch(
            losing.clone(),
            WriteCommand::ClaimImportAnyway {
                question_id: q,
                generation: 1,
                source_record_id: other.rows[0].record,
            },
        )
        .unwrap();
    assert_eq!(
        count(&worker, "SELECT COUNT(*) FROM ledger_transactions"),
        transactions
    );
    let conn = worker.read_connection().unwrap();
    for (issued, batch, owner, result, first) in [
        (
            &winning,
            winner.batch,
            record,
            "claim",
            Some(winning.command_id),
        ),
        (
            &repeat,
            winner.batch,
            record,
            "stale",
            Some(winning.command_id),
        ),
        (&losing, other.batch, other.rows[0].record, "stale", None),
    ] {
        let matches: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM private_import_members m
             JOIN private_imports p USING (vault_id,batch_id)
             WHERE m.kind='command' AND m.member_id=?1 AND m.originating_command_id=?1
               AND m.batch_id=?2 AND m.owner_id=?3 AND m.result=?4
               AND m.question_id=?5 AND m.question_generation=1 AND m.correlation_id=?6
               AND p.phase='open' AND p.qualifying_member_id IS ?7
               AND p.qualifying_transaction_id IS NULL
               AND (?7 IS NULL OR (p.qualifying_outcome='claim' AND p.qualifying_record_id=?3
                    AND p.qualifying_question_id=?5 AND p.qualifying_generation=1))",
                rusqlite::params![
                    issued.command_id,
                    batch.as_uuid(),
                    owner.as_uuid(),
                    result,
                    q,
                    issued.correlation_id,
                    first
                ],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(matches, 1, "expected {result} for {}", issued.command_id);
    }
}

#[test]
fn private_import_wrong_generation_claim_records_the_request_without_qualifying() {
    let (_dir, worker) = voided_and_raised();
    let up = upload(&worker, account(&worker, "Other"), &[(1, -700)]);
    claim(&worker, 2, &up);
    assert_eq!(question(&worker), pending(1));
    let stale: i64 = worker.read_connection().unwrap().query_row(
        "SELECT COUNT(*) FROM private_import_members m JOIN private_imports p USING (vault_id,batch_id)
         WHERE m.batch_id=?1 AND m.kind='command' AND m.owner_id=?2 AND m.result='stale'
           AND m.question_id=?3 AND m.question_generation=2 AND p.qualifying_member_id IS NULL",
        [up.batch.as_uuid(), up.rows[0].record.as_uuid(), question_id(&worker)],
        |r| r.get(0),
    ).unwrap();
    assert_eq!(stale, 1);
}

#[test]
fn private_import_claim_member_fault_rolls_back_the_answer_and_audit() {
    let (_dir, worker) = voided_and_raised();
    let up = upload(&worker, account(&worker, "Other"), &[(1, -700)]);
    let before = super::import_identity::import_image(&worker);
    let audit = count(&worker, "SELECT COUNT(*) FROM audit_events");
    worker
        .lock()
        .conn
        .execute_batch(
            "CREATE TEMP TRIGGER fail_claim BEFORE INSERT ON private_import_members
         WHEN NEW.result='claim' BEGIN SELECT RAISE(ABORT,'claim member fault'); END;",
        )
        .unwrap();
    let error = worker
        .dispatch(
            meta(),
            WriteCommand::ClaimImportAnyway {
                question_id: question_id(&worker),
                generation: 1,
                source_record_id: up.rows[0].record,
            },
        )
        .unwrap_err();
    assert!(
        error.to_string().contains("claim member fault"),
        "{error:?}"
    );
    assert_eq!(question(&worker), pending(1));
    assert_eq!(count(&worker, "SELECT COUNT(*) FROM audit_events"), audit);
    assert_eq!(super::import_identity::import_image(&worker), before);
}

/// The claim names a record, and any record of the batch gives the same stored claim.
#[test]
fn a_claim_through_any_record_of_its_batch_stores_the_same_claim() {
    let claimed_by = |record_index: usize| -> (QuestionState, Uuid) {
        let (_dir, worker) = worker();
        let account = account(&worker, "Checking");
        let first = imported(&worker, account, &[(1, -700)]);
        void(&worker, first.ledger_id(&worker, 1));
        raise(&worker);
        let second = upload(&worker, account, &[(1, -700), (2, -300), (3, -50)]);
        worker
            .dispatch(
                meta(),
                WriteCommand::ClaimImportAnyway {
                    question_id: question_id(&worker),
                    generation: 1,
                    source_record_id: second.rows[record_index].record,
                },
            )
            .unwrap();
        let state = question(&worker).unwrap();
        assert_eq!(state.3, Some(second.batch.as_uuid()));
        (state, claimed_batch_by_audit_join(&worker))
    };
    let (by_first, join_first) = claimed_by(0);
    let (by_last, join_last) = claimed_by(2);
    // The states differ only in which batch id the run minted; what each recorded is its own batch.
    assert_eq!(
        (by_first.0, by_first.1, by_first.2, by_first.4),
        (by_last.0, by_last.1, by_last.2, by_last.4)
    );
    assert_eq!(by_first.3, Some(join_first));
    assert_eq!(by_last.3, Some(join_last));
}

/// A batch of the file that exists only locally (staged, nothing committed from it) is no place to
/// repoint to, and it does not stop the question being asked.
#[test]
fn a_locally_staged_batch_of_the_file_changes_nothing_for_the_repoint() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let first = imported(&worker, account, &[(1, -700)]);
    void(&worker, first.ledger_id(&worker, 1));
    let _staged_only = upload(&worker, account, &[(1, -700)]);
    repoint(&worker);
    assert_eq!(identity_target(&worker, 1), first.ledger_id(&worker, 1));
    raise(&worker);
    assert_eq!(
        question(&worker),
        pending(1),
        "a batch nothing was committed from is not an interim copy"
    );
}

/// The class-1 rows an answer moves, in a canonical order.
fn digest(worker: &DbWorker) -> String {
    let conn = worker.read_connection().unwrap();
    let rows = |sql: &str| -> String {
        conn.query_row(sql, [], |r| r.get::<_, Option<String>>(0))
            .unwrap()
            .unwrap_or_default()
    };
    [
        rows(
            "SELECT group_concat(hex(identity_id) || hex(transaction_id) || account_id_hex, ',')
               FROM (SELECT *, hex(account_id) AS account_id_hex FROM import_identities
                      ORDER BY identity_id)",
        ),
        rows(
            "SELECT group_concat(hex(disposition_id) || status || generation ||
                                 coalesce(outcome, '-') ||
                                 coalesce(hex(claimed_source_batch_id), '-'), ',')
               FROM (SELECT * FROM import_dispositions ORDER BY disposition_id)",
        ),
        rows(
            "SELECT group_concat(hex(id) || coalesce(hex(identity_id), '-') ||
                                 coalesce(hex(transaction_id), '-') || decision, ',')
               FROM (SELECT * FROM dedupe_decisions ORDER BY id)",
        ),
        // The imported transactions only: a void's reversal has a keyed id that depends on the
        // command that made it, which differs between the two devices of this test.
        rows(
            "SELECT group_concat(hex(id) || coalesce(voided_at IS NOT NULL, 0), ',')
               FROM (SELECT * FROM ledger_transactions lt
                      WHERE EXISTS (SELECT 1 FROM source_provenance_links pl
                                     WHERE pl.entity_id = lt.id)
                      ORDER BY id)",
        ),
    ]
    .join("|")
}

/// A replica holds neither the claimant's batch nor its records until the delta that carries the claim
/// delivers them, then applies the claim and the claimed rows, and ends in the origin's class-1 state.
#[test]
fn a_replica_that_receives_the_claimant_batch_and_the_claim_converges_with_the_origin() {
    let (_dir, origin) = worker();
    seed_golden_vault(&origin);
    let checking = account(&origin, "Checking");
    let savings = account(&origin, "Savings");
    let verified = verify(
        &export_genesis_plaintext(&origin.read_connection().unwrap(), &ExportInput::default())
            .unwrap(),
    )
    .unwrap();

    let first = upload(&origin, checking, &[(1, -700), (2, -300)]);
    let second = upload(&origin, savings, &[(1, -700), (2, -300)]);
    let authorization = RestoreAuthorization {
        question_id: question_id(&origin),
        generation: 1,
    };
    let mut commands = batch_commands(&first);
    for ordinal in [1, 2] {
        commands.push(first.commit(&origin, ordinal, true, None));
    }
    for ordinal in [1, 2] {
        commands.push(WriteCommand::VoidTransaction {
            transaction_id: TransactionId::from_uuid(first.ledger_id(&origin, ordinal)),
        });
    }
    commands.push(WriteCommand::RaiseRestoreQuestion {
        file_fingerprint: FINGERPRINT.to_owned(),
    });
    // The delta of the claim: the claimant's batch and records, then the claim, which names a record.
    let claim_at = commands.len() + batch_commands(&second).len();
    commands.extend(batch_commands(&second));
    commands.push(WriteCommand::ClaimImportAnyway {
        question_id: question_id(&origin),
        generation: 1,
        source_record_id: second.rows[1].record,
    });
    for ordinal in [1, 2] {
        commands.push(second.commit(&origin, ordinal, true, Some(authorization.clone())));
    }
    // `upload` dispatched both batches on the origin already; dispatch the rest in order.
    let (first_batch, second_batch) = (batch_commands(&first).len(), batch_commands(&second).len());
    for (index, command) in commands.iter().enumerate() {
        let is_batch_command =
            index < first_batch || (claim_at - second_batch..claim_at).contains(&index);
        if !is_batch_command {
            origin.dispatch(meta(), command.clone()).unwrap();
        }
    }

    let dir = tempfile::TempDir::new().unwrap();
    let dek = Arc::new(vault_crypto::generate_dek().unwrap());
    let (version, own) = (engine(), engine());
    let replica = bootstrap_replica(
        &dir.path().join("vault.db"),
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
    let mut base = 4;
    for (index, command) in commands.iter().enumerate() {
        if index == claim_at {
            // Before the claim the replica holds the claimant's batch and records, and no row of it.
            assert_eq!(
                count(
                    &replica,
                    &format!(
                        "SELECT COUNT(*) FROM source_records WHERE id = x'{}'",
                        second.rows[1].record.as_uuid().simple()
                    )
                ),
                1
            );
        }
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
    assert_eq!(question(&replica), question(&origin));
    assert_eq!(
        question(&replica).and_then(|q| q.3),
        Some(second.batch.as_uuid())
    );
    assert_eq!(digest(&replica), digest(&origin), "the same class-1 state");
    for ordinal in [1, 2] {
        assert_eq!(
            identity_target(&replica, ordinal),
            second.ledger_id(&replica, ordinal)
        );
    }
}

/// A raise sequenced between a won claim and the claimant's rows reopens nothing (ADR 0074 Addendum J
/// item 9(d): a claim closes the question everywhere): the rows then commit and supersede, and two
/// replicas that apply the same envelopes in that order end in the same state.
#[test]
fn a_raise_between_a_won_claim_and_its_rows_is_a_no_op_and_the_rows_still_supersede() {
    let (_dir, origin) = worker();
    seed_golden_vault(&origin);
    let checking = account(&origin, "Checking");
    let savings = account(&origin, "Savings");
    let verified = verify(
        &export_genesis_plaintext(&origin.read_connection().unwrap(), &ExportInput::default())
            .unwrap(),
    )
    .unwrap();
    let first = upload(&origin, checking, &[(1, -700), (2, -300)]);
    let second = upload(&origin, savings, &[(1, -700), (2, -300)]);
    let raise_command = WriteCommand::RaiseRestoreQuestion {
        file_fingerprint: FINGERPRINT.to_owned(),
    };
    let authorization = RestoreAuthorization {
        question_id: question_id(&origin),
        generation: 1,
    };
    let mut commands = batch_commands(&first);
    commands.extend((1..=2).map(|o| first.commit(&origin, o, true, None)));
    commands.extend((1..=2).map(|o| WriteCommand::VoidTransaction {
        transaction_id: TransactionId::from_uuid(first.ledger_id(&origin, o)),
    }));
    commands.push(raise_command.clone());
    commands.extend(batch_commands(&second));
    commands.push(WriteCommand::ClaimImportAnyway {
        question_id: question_id(&origin),
        generation: 1,
        source_record_id: second.rows[0].record,
    });
    // The window: another device's re-upload raise is sequenced before the claimant's rows.
    let rows_at = commands.len() + 1;
    commands.push(raise_command);
    commands.extend((1..=2).map(|o| second.commit(&origin, o, true, Some(authorization.clone()))));

    let replica = |own: &str| {
        let dir = tempfile::TempDir::new().unwrap();
        let dek = Arc::new(vault_crypto::generate_dek().unwrap());
        let (version, own_version) = (engine(), engine());
        let replica = bootstrap_replica(
            &dir.path().join("vault.db"),
            &dek,
            &ReplicaSource {
                vault_id: *origin.vault_id().unwrap().as_bytes(),
                root: 4,
                snapshot: &verified,
                engine_version: &version,
                own_engine_version: &own_version,
                held_voids: &[],
                closure: None,
            },
        )
        .unwrap()
        .worker;
        let mut base = 4;
        for (index, command) in commands.iter().enumerate() {
            if index == rows_at {
                // The raise changed nothing: the question is still the claim that won.
                assert_eq!(
                    question(&replica).map(|q| (q.0, q.1, q.2, q.3)),
                    Some((
                        "resolved".to_owned(),
                        1,
                        Some("import_anyway".to_owned()),
                        Some(second.batch.as_uuid())
                    )),
                    "{own}: the raise after the claim reopens nothing"
                );
            }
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
        (dir, replica)
    };
    let (_a_dir, a) = replica("replica a");
    let (_b_dir, b) = replica("replica b");
    for device in [&a, &b] {
        assert_eq!(
            question(device).map(|q| (q.0, q.1, q.2, q.3)),
            Some((
                "resolved".to_owned(),
                1,
                Some("import_anyway".to_owned()),
                Some(second.batch.as_uuid())
            ))
        );
        for ordinal in [1, 2] {
            assert_eq!(
                identity_target(device, ordinal),
                second.ledger_id(device, ordinal),
                "the claimant's row superseded the voided one"
            );
        }
        assert_one_committed_decision_per_identity(device);
        assert_eq!(
            count(
                device,
                "SELECT COUNT(*) FROM audit_events WHERE event_type = 'import.restore_question_raised'"
            ),
            1,
            "only the first raise left a line"
        );
    }
    assert_eq!(
        digest(&a),
        digest(&b),
        "the same class-1 state on both replicas"
    );
}

/// The commands that create an upload's batch and its records, as another device pulls them.
fn batch_commands(up: &Upload) -> Vec<WriteCommand> {
    let mut commands = vec![WriteCommand::CreateSourceBatch {
        id: up.batch,
        source_type: "csv".to_owned(),
        source_name: None,
        file_fingerprint: Some(FINGERPRINT.to_owned()),
        parser_version: None,
        connector_connection_id: None,
    }];
    commands.extend(up.rows.iter().map(|row| WriteCommand::AttachSourceRecord {
        id: row.record,
        batch_id: up.batch,
        external_id: None,
        source_hash: format!("sha256:{}", row.record.as_uuid()),
        normalized_json: "{}".to_owned(),
        parse_confidence_bps: Some(10_000),
    }));
    commands
}

/// A replica born from a snapshot pulls the import, the void, the raise and the restore as envelopes,
/// and reaches the same question, the same identities and the same copies as the device that issued
/// them (N6).
#[test]
fn a_replica_pulls_the_raise_and_the_restore_and_reaches_the_same_state() {
    let (_dir, origin) = worker();
    seed_golden_vault(&origin);
    let account = account(&origin, "Checking");
    // The snapshot a replica is born from, taken before the origin imports (as the provider test).
    let verified = verify(
        &export_genesis_plaintext(&origin.read_connection().unwrap(), &ExportInput::default())
            .unwrap(),
    )
    .unwrap();

    // What the origin does, in order: import a file, void both rows, raise the question, restore.
    let up = upload(&origin, account, &[(1, -700), (2, -300)]);
    let mut commands = batch_commands(&up);
    for ordinal in [1, 2] {
        commands.push(up.commit(&origin, ordinal, true, None));
    }
    for ordinal in [1, 2] {
        commands.push(WriteCommand::VoidTransaction {
            transaction_id: TransactionId::from_uuid(up.ledger_id(&origin, ordinal)),
        });
    }
    commands.push(WriteCommand::RaiseRestoreQuestion {
        file_fingerprint: FINGERPRINT.to_owned(),
    });
    commands.push(WriteCommand::ConfirmRestore {
        question_id: question_id(&origin),
        file_fingerprint: FINGERPRINT.to_owned(),
        generation: 1,
    });
    // `upload` already dispatched the batch; dispatch the rest on the origin.
    for command in commands.iter().skip(1 + up.rows.len()) {
        origin.dispatch(meta(), command.clone()).unwrap();
    }

    let dir = tempfile::TempDir::new().unwrap();
    let dek = Arc::new(vault_crypto::generate_dek().unwrap());
    let (version, own) = (engine(), engine());
    let replica = bootstrap_replica(
        &dir.path().join("vault.db"),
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
    assert_eq!(question(&replica), None, "the snapshot carries no question");
    let mut base = 4;
    for command in &commands {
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
    assert_eq!(question(&replica), question(&origin));
    assert_eq!(
        question(&replica).map(|q| q.2),
        Some(Some("restored".to_owned()))
    );
    let state = |worker: &DbWorker| -> Vec<(Uuid, Uuid, String)> {
        let conn = worker.read_connection().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT identity_id, transaction_id, posted_date FROM import_identities
                  ORDER BY identity_id",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(state(&replica), state(&origin), "the same identities");
    for ordinal in [1_i64, 2] {
        assert_eq!(
            identity_target(&replica, u32::try_from(ordinal).unwrap()),
            copy_id(&replica, ordinal, 1),
            "the same copies, by content id"
        );
    }
}

/// A command another device sequenced, applied as a rebase applies a pulled envelope: not this
/// device's own (`rebased_from` NULL, no outbox row, an `applied_base_seq`).
fn pulled(worker: &DbWorker, base: i64, command: WriteCommand) {
    worker
        .dispatch_rebase_step(
            meta(),
            &command,
            StepContext {
                applied_base_seq: Some(base),
                rebased_from: None,
                record_outbox: false,
            },
        )
        .unwrap();
}

fn pulled_dismiss(worker: &DbWorker, base: i64, generation: u32) {
    pulled(
        worker,
        base,
        WriteCommand::DismissRestore {
            question_id: question_id(worker),
            generation,
        },
    );
}

fn pulled_confirm(worker: &DbWorker, base: i64, generation: u32) {
    pulled(
        worker,
        base,
        WriteCommand::ConfirmRestore {
            question_id: question_id(worker),
            file_fingerprint: FINGERPRINT.to_owned(),
            generation,
        },
    );
}

/// Whether this device's own answer to the file's question lost, as the file layer derives it.
pub(super) fn own_answer_lost(worker: &DbWorker) -> bool {
    let conn = worker.read_connection().unwrap();
    let ids = crate::file_import::derived_ids(&conn).unwrap();
    let row = crate::apply::restore_question::question_row(&conn, &ids, &fingerprint())
        .unwrap()
        .expect("the question row exists");
    crate::file_import::own_answer_lost(&conn, &row).unwrap()
}

/// A vault with a voided file and a pending question, **with Sync on** (a base image at server seq 5),
/// so a command issued here writes a `sync_outbox` row.
pub(super) fn voided_and_raised() -> (tempfile::TempDir, DbWorker) {
    let (dir, worker) = worker();
    let account = account(&worker, "Checking");
    let up = imported(&worker, account, &[(1, -700), (2, -900)]);
    void(&worker, up.ledger_id(&worker, 1));
    void(&worker, up.ledger_id(&worker, 2));
    raise(&worker);
    worker.initialize_base_image(5).unwrap();
    (dir, worker)
}

#[test]
fn an_answer_another_device_sequenced_and_lost_does_not_read_as_this_devices_own() {
    let (_dir, worker) = voided_and_raised();
    // Device B's dismiss wins; device C's confirm, at the same generation, is a pulled no-op: both
    // arrive with no `rebased_from` and no outbox row.
    pulled_dismiss(&worker, 5, 1);
    pulled_confirm(&worker, 6, 1);
    assert_eq!(
        question(&worker).and_then(|q| q.2).as_deref(),
        Some("dismissed")
    );
    assert!(
        !own_answer_lost(&worker),
        "a loser in the log is another device's: nothing of this device's lost"
    );
}

#[test]
fn this_devices_unpushed_answer_sent_after_the_winner_was_pulled_reads_as_lost() {
    // Marker (a): the answer has a `sync_outbox` row, the rebase's own test for a local command.
    let (_dir, worker) = voided_and_raised();
    pulled_dismiss(&worker, 5, 1);
    confirm(&worker, 1).unwrap();
    assert_eq!(
        count(&worker, "SELECT COUNT(*) FROM sync_outbox"),
        1,
        "the local answer is in the outbox"
    );
    assert!(own_answer_lost(&worker), "the winner is not this device's");
}

#[test]
fn an_answer_a_rebase_re_applied_as_this_devices_own_reads_as_lost() {
    // Marker (b): a rebase re-applies the device's own command after the pulled base with
    // `rebased_from` set. (This is the unit-level proof; a real pull and rebase that leaves the loser
    // in the log needs the rebase plan to stop queueing these commands, which is its own bead.)
    let (_dir, worker) = voided_and_raised();
    pulled_dismiss(&worker, 5, 1);
    worker
        .dispatch_rebase_step(
            meta(),
            &WriteCommand::ConfirmRestore {
                question_id: question_id(&worker),
                file_fingerprint: FINGERPRINT.to_owned(),
                generation: 1,
            },
            StepContext {
                applied_base_seq: Some(6),
                rebased_from: Some(3),
                record_outbox: false,
            },
        )
        .unwrap();
    assert_eq!(count(&worker, "SELECT COUNT(*) FROM sync_outbox"), 0);
    assert!(own_answer_lost(&worker));
}

#[test]
fn a_winner_of_this_device_is_not_a_loss_whatever_follows_it() {
    let (_dir, worker) = voided_and_raised();
    dismiss(&worker, 1);
    confirm(&worker, 1).unwrap();
    assert!(!own_answer_lost(&worker), "its own answer won");
}

#[test]
fn with_sync_off_nothing_reads_as_this_devices_loss() {
    let (_dir, worker) = worker();
    let account = account(&worker, "Checking");
    let up = imported(&worker, account, &[(1, -700)]);
    void(&worker, up.ledger_id(&worker, 1));
    raise(&worker);
    pulled_dismiss(&worker, 5, 1);
    confirm(&worker, 1).unwrap();
    assert_eq!(count(&worker, "SELECT COUNT(*) FROM sync_outbox"), 0);
    assert!(!own_answer_lost(&worker));
}

#[test]
fn an_answer_that_lost_at_an_earlier_generation_does_not_count_at_the_next() {
    let (_dir, worker) = voided_and_raised();
    pulled_dismiss(&worker, 5, 1);
    confirm(&worker, 1).unwrap();
    assert!(own_answer_lost(&worker));
    // The file is uploaded again: the raise reopens the question at generation 2, and this device's
    // own dismissal wins it.
    raise(&worker);
    assert_eq!(question(&worker).map(|q| q.1), Some(2));
    dismiss(&worker, 2);
    assert!(
        !own_answer_lost(&worker),
        "generation 1's loser says nothing about generation 2"
    );
}

#[test]
fn a_device_with_no_staging_lists_an_answered_question_only_while_its_own_answer_lost() {
    use crate::{RestoreOutcome, RestoreQuestionState};
    // Answered by another device, and nothing of this device's lost: nothing to tell.
    let (_dir, worker) = voided_and_raised();
    assert_eq!(
        worker.restore_questions().unwrap().len(),
        1,
        "pending: listed"
    );
    pulled_dismiss(&worker, 5, 1);
    assert!(worker.restore_questions().unwrap().is_empty());

    // This device also answered, and lost: the question is listed with the winning outcome.
    let (_dir2, worker2) = voided_and_raised();
    pulled_dismiss(&worker2, 5, 1);
    confirm(&worker2, 1).unwrap();
    let listed = worker2.restore_questions().unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].held_batches.is_empty());
    assert_eq!(
        listed[0].state,
        RestoreQuestionState::Answered {
            outcome: RestoreOutcome::Dismissed,
            claimed_batch: None,
            own_answer_lost: true,
        }
    );
    assert_eq!(listed[0].voided_rows, 2);
}
