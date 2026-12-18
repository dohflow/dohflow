//! The deterministic sample of every `WriteCommand` variant (personal-cfo-t2s4b part 3b),
//! shared by the payload-schema tests and the write-set oracle (personal-cfo-vpza7).

use chrono::{NaiveDate, TimeZone, Utc};
use core_ledger::{
    Account, AccountFlags, AccountId, AccountSubtype, BillContractId, CashflowRole, CategoryId,
    IncomeSourceId, LedgerAccountId, RecurringEventId, RecurringTransferId, SourceBatchId,
    SourceRecordId, StagedTransactionId, TagId, TransactionId,
};
use core_money::{Currency, Money};
use db_worker::{
    AssumptionKind, AssumptionSource, DebtTermsInput, MerchantAnchor, MerchantAssignment,
    NewAssumptionEvent, NewScenario, RepaymentPhilosophy, ScenarioStatus, SplitLineInput,
    WriteCommand,
};
use pay_schedule::Frequency;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Deterministic sample values
// ---------------------------------------------------------------------------

/// The vault id the engine pin gives its vault (`engine_pin.rs`), which the identity sample derives under.
pub const PIN_VAULT_ID: u128 = 0x0198_c2c1_5f0a_7c3d_8a4e_9b1d_f000_0001;
/// The file fingerprint of the batch the oracle's setup stages.
pub const ORACLE_FINGERPRINT: &str =
    "sha256:2c30d6d4f9c6954bfc4f2e31460da5660e8d4aa9d893b6228eddc467516a6830";

/// The fingerprint of the file the restore-question samples import: their own, so they depend on
/// nothing the import commit's setup stages (personal-cfo-0g528.3, S3c part 1).
pub const RESTORE_FINGERPRINT: &str =
    "sha256:0000000000000000000000000000000000000000000000000000000000000f01";
/// The fingerprint of the file the repoint sample's interim state is built on.
pub const REPOINT_FINGERPRINT: &str =
    "sha256:0000000000000000000000000000000000000000000000000000000000000f02";

/// The key a vault derives ids under.
pub fn key_of(vault: Uuid) -> core_ids::DerivedIdKey {
    core_ids::DerivedIdKey::for_vault(&vault)
}

/// The key the engine pin's vault derives ids under.
pub fn pin_key() -> core_ids::DerivedIdKey {
    key_of(Uuid::from_u128(PIN_VAULT_ID))
}

/// The restore question of a file: a content id of its decoded fingerprint.
pub fn question_id_of(key: &core_ids::DerivedIdKey, fingerprint: &str) -> Uuid {
    let fingerprint = core_ids::FileFingerprint::parse(fingerprint).unwrap();
    key.content_id(
        "import.restore-question",
        &[fingerprint.as_bytes().as_slice()],
    )
    .unwrap()
}

/// The ledger id of an upload's row: a content id of its batch and ordinal.
pub fn file_ledger_id(key: &core_ids::DerivedIdKey, batch: Uuid, ordinal: i64) -> TransactionId {
    TransactionId::from_uuid(
        key.content_id(
            "txn.import",
            &[
                batch.as_bytes().as_slice(),
                ordinal.to_be_bytes().as_slice(),
            ],
        )
        .unwrap(),
    )
}

/// The ledger id of a restore's copy of a file's row at `ordinal`, at `generation`.
pub fn restore_copy_id(
    key: &core_ids::DerivedIdKey,
    fingerprint: &str,
    ordinal: i64,
    generation: i64,
) -> TransactionId {
    let fingerprint = core_ids::FileFingerprint::parse(fingerprint).unwrap();
    TransactionId::from_uuid(
        key.content_id(
            "import.restore-copy",
            &[
                fingerprint.as_bytes().as_slice(),
                ordinal.to_be_bytes().as_slice(),
                generation.to_be_bytes().as_slice(),
            ],
        )
        .unwrap(),
    )
}

/// The commit of a file row of `batch` (whose record is `record`), claiming its identity when
/// `identity` is set, under `authorization` when one is given.
pub fn file_commit(
    key: &core_ids::DerivedIdKey,
    fingerprint: &str,
    batch: u128,
    record: u128,
    ordinal: u32,
    identity: bool,
    authorization: Option<db_worker::RestoreAuthorization>,
) -> WriteCommand {
    let parsed = core_ids::FileFingerprint::parse(fingerprint).unwrap();
    WriteCommand::CommitImportedTransaction {
        transaction_id: file_ledger_id(key, u(batch), i64::from(ordinal)),
        account_id: account(1),
        source_record_id: SourceRecordId::from_uuid(u(record)),
        occurred_at: instant(),
        amount: usd(-2_450),
        counterparty: Some("corner shop".into()),
        memo: Some("CORNER SHOP 7".into()),
        transaction_date: None,
        category_id: None,
        forced: false,
        identity: identity.then(|| db_worker::ImportIdentityClaim {
            identity_id: key.file_row_id(&parsed, ordinal).unwrap(),
            components: db_worker::ImportIdentityComponents::File {
                file_fingerprint: fingerprint.to_owned(),
                row_ordinal: ordinal,
            },
        }),
        authorization,
    }
}

pub fn u(n: u128) -> Uuid {
    Uuid::from_u128(0x0198_c2c1_5f0a_7c3d_8a4e_9b1d_0000_0000 + n)
}
pub fn account(n: u128) -> AccountId {
    AccountId::from_uuid(u(n))
}
pub fn category(n: u128) -> CategoryId {
    CategoryId::from_uuid(u(n))
}
pub fn tag(n: u128) -> TagId {
    TagId::from_uuid(u(n))
}
pub fn txn(n: u128) -> TransactionId {
    TransactionId::from_uuid(u(n))
}
pub fn event(n: u128) -> RecurringEventId {
    RecurringEventId::from_uuid(u(n))
}
pub fn date(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}
pub fn instant() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 17, 12, 30, 45).unwrap()
}
pub fn usd(minor: i64) -> Money {
    Money::new(minor, Currency::Usd)
}

/// 2^53 + 1: the first integer a double cannot hold. A JSON number would corrupt it.
pub const BEYOND_DOUBLE: i64 = 9_007_199_254_740_993;

/// One sample per variant, named by the variant's wire key (its snake-case name).
pub fn samples() -> Vec<(&'static str, WriteCommand)> {
    let flags = AccountFlags {
        retirement: false,
        tax_advantaged: true,
        joint: false,
        business: true,
        active: true,
    };
    let checking = Account::new(
        account(1),
        LedgerAccountId::from_uuid(u(2)),
        "Checking \u{e9}",
        CashflowRole::LiquidCash,
        Currency::Usd,
        flags,
    );
    let terms = DebtTermsInput {
        apr_bps: Some(2_499),
        statement_close_day: Some(15),
        payment_due_day: Some(10),
        grace_period_days: Some(25),
        credit_limit_minor: Some(BEYOND_DOUBLE),
        repayment_philosophy: RepaymentPhilosophy::PayStatementBalance,
        fixed_amount_minor: None,
        min_payment_percent_bps: Some(200),
        min_payment_floor_minor: Some(2_500),
        paying_source_account_id: Some(account(3)),
        original_principal_minor: Some(i64::MAX),
    };
    vec![
        (
            "create_account",
            WriteCommand::CreateAccount {
                account: Box::new(checking.clone()),
                opening_balance: Some(usd(-150_000)),
            },
        ),
        (
            "update_account",
            WriteCommand::UpdateAccount {
                id: account(1),
                name: "Joint \"main\"".into(),
            },
        ),
        ("archive_account", WriteCommand::ArchiveAccount(account(1))),
        (
            "reinstate_account",
            WriteCommand::ReinstateAccount(account(1)),
        ),
        (
            "set_account_subtype",
            WriteCommand::SetAccountSubtype {
                id: account(1),
                subtype: Some(AccountSubtype::Savings),
            },
        ),
        (
            "set_account_note",
            WriteCommand::SetAccountNote {
                id: account(1),
                note: Some("line one\nline two \u{1f4b0}".into()),
            },
        ),
        (
            "set_account_link",
            WriteCommand::SetAccountLink {
                asset_id: account(4),
                liability_id: Some(account(5)),
            },
        ),
        (
            "set_debt_terms",
            WriteCommand::SetDebtTerms {
                account_id: account(5),
                terms,
            },
        ),
        (
            "set_card_statement_balance",
            WriteCommand::SetCardStatementBalance {
                account_id: account(5),
                cycle_close: date(2026, 9, 15),
                statement_balance_minor: Some(i64::MIN),
            },
        ),
        (
            "record_transaction",
            WriteCommand::RecordTransaction {
                transaction_id: txn(10),
                account_id: account(1),
                amount: usd(-1),
                occurred_at: instant(),
            },
        ),
        (
            "confirm_obligation_early",
            WriteCommand::ConfirmObligationEarly {
                recurring_event_id: event(11),
                scheduled_date: date(2026, 11, 1),
                actual_amount: Money::new(-BEYOND_DOUBLE, Currency::Eur),
                actual_date: instant(),
                paying_account_id: account(1),
            },
        ),
        (
            "unconfirm_obligation",
            WriteCommand::UnconfirmObligation {
                recurring_event_id: event(11),
                scheduled_date: date(2026, 11, 1),
            },
        ),
        (
            "convert_unexplained_to_transaction",
            WriteCommand::ConvertUnexplainedToTransaction {
                account_id: account(1),
            },
        ),
        (
            "transfer",
            WriteCommand::Transfer {
                source_account_id: account(1),
                dest_account_id: account(4),
                amount: usd(0),
                occurred_at: instant(),
            },
        ),
        (
            "create_recurring_transfer",
            WriteCommand::CreateRecurringTransfer {
                id: RecurringTransferId::from_uuid(u(12)),
                source_account_id: account(1),
                dest_account_id: account(4),
                amount: usd(50_000),
                frequency: Frequency::EveryNWeeks(6),
                anchor: date(2026, 1, 31),
            },
        ),
        (
            "delete_recurring_transfer",
            WriteCommand::DeleteRecurringTransfer(RecurringTransferId::from_uuid(u(12))),
        ),
        (
            "reinstate_recurring_transfer",
            WriteCommand::ReinstateRecurringTransfer(RecurringTransferId::from_uuid(u(12))),
        ),
        (
            "create_income_source",
            WriteCommand::CreateIncomeSource {
                id: IncomeSourceId::from_uuid(u(13)),
                name: "Paycheck".into(),
                net_amount: usd(312_345),
                frequency: Frequency::SemiMonthly,
                anchor: date(2026, 2, 15),
                deposit_account_id: Some(account(1)),
            },
        ),
        (
            "update_income_source",
            WriteCommand::UpdateIncomeSource {
                id: IncomeSourceId::from_uuid(u(13)),
                name: "Paycheck (raise)".into(),
                net_amount: usd(330_000),
                frequency: Frequency::Biweekly,
                anchor: date(2026, 2, 13),
                deposit_account_id: None,
            },
        ),
        (
            "delete_income_source",
            WriteCommand::DeleteIncomeSource(IncomeSourceId::from_uuid(u(13))),
        ),
        (
            "reinstate_income_source",
            WriteCommand::ReinstateIncomeSource(IncomeSourceId::from_uuid(u(13))),
        ),
        (
            "archive_income_source",
            WriteCommand::ArchiveIncomeSource(IncomeSourceId::from_uuid(u(13))),
        ),
        (
            "restore_income_source",
            WriteCommand::RestoreIncomeSource(IncomeSourceId::from_uuid(u(13))),
        ),
        (
            "create_recurring_bill",
            WriteCommand::CreateRecurringBill {
                event_id: event(14),
                contract_id: BillContractId::from_uuid(u(15)),
                name: "Rent".into(),
                amount: usd(-215_000),
                bill_type: "rent".into(),
                frequency: Frequency::Monthly,
                anchor: date(2026, 3, 1),
                autopay_account_id: Some(account(1)),
                description: Some("Lease #12".into()),
                source_merchant_key: Some("landlord llc".into()),
                category_id: Some(category(16)),
                tag_ids: vec![tag(17), tag(18)],
            },
        ),
        (
            "set_bill_autopay",
            WriteCommand::SetBillAutopay {
                event_id: event(14),
                autopay: true,
            },
        ),
        (
            "update_recurring_bill",
            WriteCommand::UpdateRecurringBill {
                event_id: event(14),
                name: "Rent".into(),
                amount: usd(-220_000),
                bill_type: "rent".into(),
                frequency: Frequency::EveryNMonths(3),
                anchor: date(2026, 3, 1),
                autopay_account_id: None,
                description: None,
            },
        ),
        (
            "delete_recurring_bill",
            WriteCommand::DeleteRecurringBill {
                event_id: event(14),
            },
        ),
        (
            "reinstate_recurring_bill",
            WriteCommand::ReinstateRecurringBill {
                event_id: event(14),
            },
        ),
        (
            "archive_recurring_bill",
            WriteCommand::ArchiveRecurringBill(event(14)),
        ),
        (
            "restore_recurring_bill",
            WriteCommand::RestoreRecurringBill(event(14)),
        ),
        (
            "link_bill_to_loan",
            WriteCommand::LinkBillToLoan {
                event_id: event(14),
                loan_account_id: account(1),
            },
        ),
        (
            "unlink_bill_from_loan",
            WriteCommand::UnlinkBillFromLoan {
                event_id: event(14),
            },
        ),
        (
            "set_bill_not_loan_payment",
            WriteCommand::SetBillNotLoanPayment {
                event_id: event(14),
                loan_account_id: Some(account(1)),
            },
        ),
        (
            "create_connector_connection",
            WriteCommand::CreateConnectorConnection {
                id: u(40),
                adapter_id: "simplefin".into(),
                display_hint: Some("Primary bank \u{e9}".into()),
            },
        ),
        (
            "upsert_connector_link",
            WriteCommand::UpsertConnectorLink {
                connection_id: u(40),
                external_id: "ACT-1".into(),
                external_name: Some("Checking".into()),
                currency: Some("USD".into()),
            },
        ),
        (
            "set_connector_link_account",
            WriteCommand::SetConnectorLinkAccount {
                connection_id: u(40),
                external_id: "ACT-1".into(),
                account_id: Some(account(1)),
            },
        ),
        (
            "delete_connector_connection",
            WriteCommand::DeleteConnectorConnection { id: u(40) },
        ),
        (
            "create_source_batch",
            WriteCommand::CreateSourceBatch {
                id: SourceBatchId::from_uuid(u(19)),
                source_type: "csv".into(),
                source_name: Some("export.csv".into()),
                file_fingerprint: Some("sha256:ab".into()),
                parser_version: Some("csv-v1".into()),
                connector_connection_id: Some(u(20)),
            },
        ),
        (
            "attach_source_record",
            WriteCommand::AttachSourceRecord {
                id: SourceRecordId::from_uuid(u(21)),
                batch_id: SourceBatchId::from_uuid(u(19)),
                external_id: Some("ext-1".into()),
                source_hash: "sha256:cd".into(),
                normalized_json: "{\"amount\":-1299,\"memo\":\"caf\u{e9}\"}".into(),
                parse_confidence_bps: Some(10_000),
            },
        ),
        (
            "update_batch_state",
            WriteCommand::UpdateBatchState {
                batch_id: SourceBatchId::from_uuid(u(19)),
                status: "committed".into(),
                staged_count: 12,
                committed_count: 10,
                skipped_count: 2,
            },
        ),
        (
            "commit_staged",
            WriteCommand::CommitStaged {
                staged_transaction_id: StagedTransactionId::from_uuid(u(22)),
                force: false,
            },
        ),
        (
            "skip_staged",
            WriteCommand::SkipStaged {
                staged_transaction_id: StagedTransactionId::from_uuid(u(22)),
            },
        ),
        (
            "commit_imported_transaction",
            WriteCommand::CommitImportedTransaction {
                transaction_id: txn(24),
                account_id: account(1),
                source_record_id: SourceRecordId::from_uuid(u(18)),
                occurred_at: instant(),
                amount: usd(-1_299),
                counterparty: Some("caf\u{e9} corner".into()),
                memo: Some("CAFE CORNER #4".into()),
                transaction_date: Some(date(2026, 10, 15)),
                category_id: Some(category(25)),
                forced: true,
                identity: None,
                authorization: None,
            },
        ),
        (
            "snooze_inbox_item",
            WriteCommand::SnoozeInboxItem {
                item_id: u(23),
                until: date(2026, 12, 25),
            },
        ),
        (
            "dismiss_inbox_item",
            WriteCommand::DismissInboxItem {
                item_id: u(23),
                reason: "not mine".into(),
            },
        ),
        (
            "dismiss_recurring_suggestion",
            WriteCommand::DismissRecurringSuggestion {
                merchant_key: "coffee shop".into(),
                currency: "USD".into(),
                amount_minor: -450,
                frequency: "weekly".into(),
                reason: None,
            },
        ),
        (
            "create_category",
            WriteCommand::CreateCategory {
                id: category(16),
                parent_id: Some(category(24)),
                name: "Groceries".into(),
                category_type: "expense".into(),
                color: Some("#00aa55".into()),
                icon: None,
            },
        ),
        (
            "update_category",
            WriteCommand::UpdateCategory {
                id: category(16),
                name: "Food".into(),
                color: None,
                icon: Some("apple".into()),
            },
        ),
        (
            "move_category",
            WriteCommand::MoveCategory {
                id: category(16),
                new_parent_id: None,
            },
        ),
        (
            "archive_category",
            WriteCommand::ArchiveCategory(category(16)),
        ),
        (
            "reinstate_category",
            WriteCommand::ReinstateCategory(category(16)),
        ),
        (
            "recategorize_transaction",
            WriteCommand::RecategorizeTransaction {
                transaction_id: txn(10),
                category_id: Some(category(16)),
            },
        ),
        (
            "void_transaction",
            WriteCommand::VoidTransaction {
                transaction_id: txn(10),
            },
        ),
        (
            "mark_reviewed",
            WriteCommand::MarkReviewed {
                transaction_id: txn(10),
                reviewed: true,
            },
        ),
        (
            "apply_scenario",
            WriteCommand::ApplyScenario { scenario_id: u(25) },
        ),
        (
            "revert_scenario_apply",
            WriteCommand::RevertScenarioApply { scenario_id: u(25) },
        ),
        (
            "revert_scenario_apply_confirmed",
            WriteCommand::RevertScenarioApplyConfirmed {
                scenario_id: u(25),
                confirmed_descendants: vec![u(26), u(27)],
            },
        ),
        (
            "create_tag",
            WriteCommand::CreateTag {
                id: tag(17),
                name: "trip".into(),
                color: Some("#123456".into()),
            },
        ),
        (
            "set_tags",
            WriteCommand::SetTags {
                transaction_id: txn(10),
                tag_ids: vec![tag(17), tag(18)],
            },
        ),
        (
            "set_note",
            WriteCommand::SetNote {
                transaction_id: txn(10),
                note: None,
            },
        ),
        (
            "set_splits",
            WriteCommand::SetSplits {
                transaction_id: txn(10),
                lines: vec![
                    SplitLineInput {
                        amount: usd(-700),
                        category_id: Some(category(16)),
                        note: Some("part".into()),
                        tag_ids: vec![tag(17)],
                    },
                    SplitLineInput {
                        amount: usd(-300),
                        category_id: None,
                        note: None,
                        tag_ids: vec![],
                    },
                ],
            },
        ),
        (
            "mint_merchant_anchors",
            WriteCommand::MintMerchantAnchors {
                anchors: vec![
                    MerchantAnchor {
                        key: "RITUAL COFFEE".into(),
                        display_name: "Ritual Coffee".into(),
                    },
                    MerchantAnchor {
                        key: "SHELL OIL".into(),
                        display_name: "Shell Oil".into(),
                    },
                ],
            },
        ),
        (
            "apply_merchant_memory",
            WriteCommand::ApplyMerchantMemory {
                assignments: vec![
                    MerchantAssignment {
                        transaction_id: txn(10),
                        category_id: category(16),
                        confidence_bps: 10_000,
                    },
                    MerchantAssignment {
                        transaction_id: txn(11),
                        category_id: category(16),
                        confidence_bps: 6_000,
                    },
                ],
            },
        ),
        (
            "set_user_setting",
            WriteCommand::SetUserSetting {
                key: "user.minimum_cash_floor_minor".into(),
                value: "250000".into(),
            },
        ),
        (
            "set_household_timezone",
            WriteCommand::SetHouseholdTimezone {
                timezone: "America/Chicago".into(),
            },
        ),
        (
            "record_balance_assertion",
            WriteCommand::RecordBalanceAssertion {
                id: u(70),
                account_id: account(1),
                amount: Money::new(123_456, Currency::Usd),
                as_of: chrono::NaiveDate::from_ymd_opt(2026, 10, 1).unwrap(),
            },
        ),
        (
            "record_connector_balance",
            WriteCommand::RecordConnectorBalance {
                account_id: account(1),
                observed_at: chrono::NaiveDate::from_ymd_opt(2026, 10, 1).unwrap(),
                amount: Money::new(125_000, Currency::Usd),
            },
        ),
        (
            "set_household_name",
            WriteCommand::SetHouseholdName {
                name: "The Garcia household".into(),
            },
        ),
        (
            "add_household_member",
            WriteCommand::AddHouseholdMember {
                member_id: u(60),
                display_name: "Sam".into(),
            },
        ),
        (
            "rename_household_member",
            WriteCommand::RenameHouseholdMember {
                member_id: u(60),
                display_name: "Samuel".into(),
            },
        ),
        (
            "set_member_profile",
            WriteCommand::SetMemberProfile {
                member_id: u(60),
                initials: Some("SG".into()),
                color: Some("#3366CC".into()),
            },
        ),
        // The primary's id is derived from the vault; the oracle fills it in.
        (
            "transfer_primary",
            WriteCommand::TransferPrimary {
                from_member_id: u(0),
                to_member_id: u(60),
            },
        ),
        (
            "remove_household_member",
            WriteCommand::RemoveHouseholdMember { member_id: u(0) },
        ),
        (
            "restore_household_member",
            WriteCommand::RestoreHouseholdMember { member_id: u(0) },
        ),
        (
            "record_assumption_event",
            WriteCommand::RecordAssumptionEvent {
                event: assumption_event(80, AssumptionKind::OneTimeEvent),
            },
        ),
        (
            "supersede_assumption_event",
            WriteCommand::SupersedeAssumptionEvent {
                id: u(80),
                replacement: assumption_event(81, AssumptionKind::OneTimeEvent),
            },
        ),
        (
            "clear_assumption_event",
            WriteCommand::ClearAssumptionEvent { id: u(81) },
        ),
        (
            "create_scenario",
            WriteCommand::CreateScenario {
                scenario: NewScenario {
                    id: u(90),
                    name: "Move to a smaller place".to_owned(),
                    description: Some("Rent drops after the lease ends".to_owned()),
                },
            },
        ),
        (
            "set_scenario_status",
            WriteCommand::SetScenarioStatus {
                id: u(90),
                status: ScenarioStatus::Active,
            },
        ),
        (
            "rename_scenario",
            WriteCommand::RenameScenario {
                id: u(90),
                name: "Smaller place".to_owned(),
            },
        ),
        (
            "set_scenario_expiry",
            WriteCommand::SetScenarioExpiry {
                id: u(90),
                expires_on: Some(NaiveDate::from_ymd_opt(2027, 6, 30).unwrap()),
            },
        ),
        (
            "clone_scenario",
            WriteCommand::CloneScenario {
                source_id: u(90),
                new_id: u(91),
                name: "Smaller place, second try".to_owned(),
                event_ids: vec![u(92), u(93)],
            },
        ),
        (
            "delete_scenario",
            WriteCommand::DeleteScenario { id: u(90) },
        ),
        (
            "reinstate_scenario",
            WriteCommand::ReinstateScenario { id: u(90) },
        ),
        // The restore question (personal-cfo-0g528.3, S3c part 1): each runs, in `ORDER`, on the
        // state the one before it left. The generation each carries is the one the pin vault's
        // question has when the sample applies (the harness's `before` brings it there).
        (
            "raise_restore_question",
            WriteCommand::RaiseRestoreQuestion {
                file_fingerprint: RESTORE_FINGERPRINT.to_owned(),
            },
        ),
        (
            "confirm_restore",
            WriteCommand::ConfirmRestore {
                question_id: question_id_of(&pin_key(), RESTORE_FINGERPRINT),
                file_fingerprint: RESTORE_FINGERPRINT.to_owned(),
                generation: 1,
            },
        ),
        (
            "dismiss_restore",
            WriteCommand::DismissRestore {
                question_id: question_id_of(&pin_key(), RESTORE_FINGERPRINT),
                generation: 2,
            },
        ),
        (
            "claim_import_anyway",
            WriteCommand::ClaimImportAnyway {
                question_id: question_id_of(&pin_key(), RESTORE_FINGERPRINT),
                generation: 3,
                source_record_id: SourceRecordId::from_uuid(u(951)),
            },
        ),
        (
            "repoint_import_identities",
            WriteCommand::RepointImportIdentities {
                file_fingerprint: REPOINT_FINGERPRINT.to_owned(),
            },
        ),
        (
            "create_attachment",
            WriteCommand::CreateAttachment {
                attachment_id: core_ledger::AttachmentId::from_uuid(u(0xa77)),
                original_filename: Some("receipt.pdf".to_owned()),
                mime_type: Some("application/pdf".to_owned()),
                size_bytes: 2048,
            },
        ),
        (
            "link_attachment",
            WriteCommand::LinkAttachment {
                attachment_id: core_ledger::AttachmentId::from_uuid(u(0xa77)),
                entity_kind: "transaction".to_owned(),
                entity_id: u(10),
            },
        ),
        (
            "unlink_attachment",
            WriteCommand::UnlinkAttachment {
                attachment_id: core_ledger::AttachmentId::from_uuid(u(0xa77)),
                entity_kind: "transaction".to_owned(),
                entity_id: u(10),
            },
        ),
    ]
}

/// Alternate samples for the engine pin (personal-cfo-0g528.2 AC7 L1): the same variants with the
/// optional fields that `samples()` leaves at `None` set to `Some`, so the pin covers the write
/// path of the `Some` value and not only the `None` one. `(variant name, label, command)`; each is
/// applied right after its variant's base sample, on the state that sample left, and pinned under
/// `<variant>+<label>`. They are not payload fixtures: `payload_v1.rs` freezes `samples()` alone.
pub fn alternates() -> Vec<(&'static str, &'static str, WriteCommand)> {
    vec![
        (
            // The raise while the question is pending: nothing changes (a re-upload does not raise
            // the generation).
            "raise_restore_question",
            "while_pending",
            WriteCommand::RaiseRestoreQuestion {
                file_fingerprint: RESTORE_FINGERPRINT.to_owned(),
            },
        ),
        (
            // A row of the claimed batch (`u(950)`), committed under the claim's authorization over
            // the identity that points at a voided row: the row commits and the identity moves
            // (`dohflow-engine-6`). It runs after the claim, so it is pinned under the claim.
            "claim_import_anyway",
            "then_a_row_of_the_claimed_batch",
            file_commit(
                &pin_key(),
                RESTORE_FINGERPRINT,
                950,
                951,
                1,
                true,
                Some(db_worker::RestoreAuthorization {
                    question_id: question_id_of(&pin_key(), RESTORE_FINGERPRINT),
                    generation: 3,
                }),
            ),
        ),
        (
            // A file row that claims its cross-device identity (`dohflow-engine-5`): on the batch the
            // pin vault stages (`u(920)`, with `ORACLE_FINGERPRINT`), its second source record, with
            // the ledger id and the identity id both derived under the pin vault's key.
            "commit_imported_transaction",
            "with_a_file_identity",
            {
                let key = core_ids::DerivedIdKey::for_vault(&Uuid::from_u128(PIN_VAULT_ID));
                let fingerprint = core_ids::FileFingerprint::parse(ORACLE_FINGERPRINT).unwrap();
                WriteCommand::CommitImportedTransaction {
                    transaction_id: TransactionId::from_uuid(
                        key.content_id(
                            "txn.import",
                            &[u(920).as_bytes(), 2_i64.to_be_bytes().as_slice()],
                        )
                        .unwrap(),
                    ),
                    account_id: account(1),
                    source_record_id: SourceRecordId::from_uuid(u(922)),
                    occurred_at: instant(),
                    amount: usd(-2_450),
                    counterparty: Some("corner shop".into()),
                    memo: Some("CORNER SHOP 7".into()),
                    transaction_date: None,
                    category_id: None,
                    forced: false,
                    identity: Some(db_worker::ImportIdentityClaim {
                        identity_id: key.file_row_id(&fingerprint, 2).unwrap(),
                        components: db_worker::ImportIdentityComponents::File {
                            file_fingerprint: ORACLE_FINGERPRINT.to_owned(),
                            row_ordinal: 2,
                        },
                    }),
                    authorization: None,
                }
            },
        ),
        (
            "set_debt_terms",
            "fixed_amount",
            WriteCommand::SetDebtTerms {
                account_id: account(5),
                terms: DebtTermsInput {
                    apr_bps: Some(1_999),
                    statement_close_day: Some(20),
                    payment_due_day: Some(12),
                    grace_period_days: Some(21),
                    credit_limit_minor: Some(500_000),
                    repayment_philosophy: RepaymentPhilosophy::PayFixedAmount,
                    fixed_amount_minor: Some(7_500),
                    min_payment_percent_bps: Some(150),
                    min_payment_floor_minor: Some(2_000),
                    paying_source_account_id: Some(account(3)),
                    original_principal_minor: Some(1_000_000),
                },
            },
        ),
        (
            "create_category",
            "icon_without_color",
            WriteCommand::CreateCategory {
                id: category(600),
                parent_id: Some(category(24)),
                name: "Utilities".into(),
                category_type: "expense".into(),
                color: None,
                icon: Some("bolt".into()),
            },
        ),
        (
            "update_category",
            "color_without_icon",
            WriteCommand::UpdateCategory {
                id: category(16),
                name: "Food and drink".into(),
                color: Some("#112233".into()),
                icon: None,
            },
        ),
        (
            "move_category",
            "under_a_parent",
            WriteCommand::MoveCategory {
                id: category(16),
                new_parent_id: Some(category(24)),
            },
        ),
        (
            "set_note",
            "some",
            WriteCommand::SetNote {
                transaction_id: txn(10),
                note: Some("Dinner with Sam".into()),
            },
        ),
        (
            "update_income_source",
            "deposit_account",
            WriteCommand::UpdateIncomeSource {
                id: IncomeSourceId::from_uuid(u(13)),
                name: "Paycheck (second raise)".into(),
                net_amount: usd(340_000),
                frequency: Frequency::Weekly,
                anchor: date(2026, 2, 6),
                deposit_account_id: Some(account(1)),
            },
        ),
        (
            "update_recurring_bill",
            "autopay_and_description",
            WriteCommand::UpdateRecurringBill {
                event_id: event(14),
                name: "Rent (quarterly)".into(),
                amount: usd(-225_000),
                bill_type: "rent".into(),
                frequency: Frequency::EveryNMonths(3),
                anchor: date(2026, 4, 1),
                autopay_account_id: Some(account(1)),
                description: Some("Paid on the first".into()),
            },
        ),
        (
            "dismiss_recurring_suggestion",
            "with_reason",
            WriteCommand::DismissRecurringSuggestion {
                merchant_key: "coffee shop".into(),
                currency: "USD".into(),
                amount_minor: -451,
                frequency: "weekly".into(),
                reason: Some("too small to track".into()),
            },
        ),
    ]
}

/// A sample assumption event: a base `one_time_event` override.
fn assumption_event(n: u128, kind: AssumptionKind) -> NewAssumptionEvent {
    NewAssumptionEvent {
        id: u(n),
        kind,
        target_entity_type: None,
        target_entity_id: None,
        params_json:
            r#"{"amount_minor":"50000","currency":"USD","label":"Bonus","occurs_on":"2026-11-15"}"#
                .to_owned(),
        source: AssumptionSource::UserOverride,
        scenario_id: None,
    }
}
