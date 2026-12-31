//! The db-worker: sole owner of the SQLCipher connection (plan §2.6, §3.2,
//! §9.1.2; ADR 0011).
//!
//! Responsibilities:
//! - **Single writer.** One `rusqlite::Connection` for writes, serialized behind
//!   a mutex. Reads use separate connections so long reads never block writes
//!   (WAL mode).
//! - **Atomic op-log.** Every successful [`WriteCommand`] commits its domain
//!   mutation *and* its [`operation_log`](operation_log) row in a single SQLite
//!   transaction. A panic between the two rolls back both — no partial state.
//! - **Fail safe, not silent.** A writer panic marks the worker
//!   [`WorkerState::CorruptNeedsRecovery`] and refuses further writes, rather
//!   than risking silent corruption.
//! - **Required provenance.** Every command carries §9.1.2 metadata; missing
//!   metadata is rejected.
//! - **Exclusive unlocked owner.** A process holds an OS advisory lock for the
//!   worker lifetime, so durable-job recovery cannot race another opener.
//!
//! This crate is the **only** one that may depend on `rusqlite` (CI-enforced).
//! The full domain schema and command set arrive via the schema beads and the
//! Finance Kernel; db-worker provides the mechanism plus a minimal representative
//! command (`CreateAccount`) used to prove the invariants.

use std::fs::{File, OpenOptions};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use chrono::{DateTime, NaiveDate, Utc};
pub use core_ledger::IssuedAt;
use core_ledger::{
    Account, AccountId, AccountKind, AccountSubtype, AttachmentId, BillContractId, CashTier,
    CategoryId, IncomeSourceId, LedgerAccountId, LedgerTransaction, OperationId, Posting,
    RecurringEventId, RecurringTransferId, SourceBatchId, SourceRecordId, SplitLineId,
    StagedTransactionId, TagId, TransactionId,
};
use core_money::{Currency, Money, MoneyError};
use fs2::FileExt;
use importer_core::{ParsedBatch, ParserRunReport};
use pay_schedule::{Frequency, PaySchedule};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use thiserror::Error;
use uuid::Uuid;
use vault_crypto::Dek;
use zeroize::Zeroizing;

mod apply;
mod assumptions;
mod attachments;
mod backup_history;
mod band_drift;
pub mod base_image;
mod categories;
mod column_manifest;
mod connectors;
pub mod households;
pub mod payload;
pub mod reject;
pub use reject::RejectCode;
pub mod write_set;
#[cfg(test)]
mod write_set_tests;
pub use connectors::{ConnectorConnectionRow, ConnectorFeed, ConnectorLinkRow};
mod commitments;
mod debt;
mod dedupe_reshape;
mod file_import;
mod forecast;
mod forecast_actualize;
mod forecast_backtest;
mod forecast_events;
mod forecast_overrides;
mod forecast_persist;
mod import_identity;
mod import_identity_backfill;
mod ingestion;
mod jobs;
pub mod logical_export;
mod wal_guard;
pub use jobs::{
    DurableJobView, JobStoreError, CONNECTOR_REFRESH_JOB_KIND, LOCK_RELEASING_JOB_KINDS,
};
mod loan_overlap;
mod manual_entry;
mod merchant_grouping;
mod merchant_identity;
mod merchant_memory;
mod migrations;
mod money_inbox;
pub mod owned_dir;
mod private_import;
mod projection;
pub mod rebase;
mod recurring_debt;
mod recurring_detection;
mod recurring_instances;
mod rekey;
pub use rekey::{available_space, verify_rekeyed_copy, BlobRename};
mod scenarios;
mod schedule_sources;
pub mod snapshot_install;
mod spend_by_category;
mod staged_import;
pub mod sync_artifacts;
pub mod sync_bootstrap;
pub mod sync_bootstrap_artifacts;
pub mod sync_chain_refresh;
pub mod sync_cutover;
pub mod sync_cutover_closure;
pub mod sync_cutover_source;
mod sync_delta;
pub mod sync_enable;
pub mod sync_epoch_map;
pub mod sync_genesis;
pub mod sync_genesis_gap;
pub mod sync_join;
pub mod sync_live_closure;
pub mod sync_loop;
pub mod sync_materialize;
pub mod sync_produce;
pub mod sync_push;
pub mod sync_rebase;
pub mod sync_receive;
pub mod sync_references;
pub mod sync_register;
pub mod sync_state;
pub mod sync_switch;

pub use assumptions::{
    AssumptionEventView, AssumptionKind, AssumptionSource, AssumptionStatus, DependencyEdge,
    DirtyRange, DirtyReason, EdgeType, NewAssumptionEvent,
};
pub use attachments::AttachmentMeta;
pub use backup_history::{BackupHistoryEntry, BackupHistoryKind};
pub use categories::CategoryView;
pub use commitments::CommitmentView;
pub use file_import::{
    FileImportCheck, ReplayedAnswer, RestoreOutcome, RestoreQuestionInfo, RestoreQuestionState,
};
pub use import_identity::{ImportIdentityClaim, ImportIdentityComponents, RestoreAuthorization};
pub use money_inbox::MoneyInboxItem;
pub use staged_import::{ClaimCandidate, StagedDecision};

/// The schema version a fully-migrated vault is at — the highest migration this
/// build knows. Newer backups and ordinary existing-vault version witnesses
/// cannot be opened by this build (ADR 0024, personal-cfo-g3m.4).
pub const CURRENT_SCHEMA_VERSION: i64 = migrations::CURRENT_VERSION;

/// The apply-semantics generation recorded in every operation-log row (`engine_version`,
/// vault-format.md C.5; ADR 0074 R40). It names *what `apply` does* for a given payload and base
/// state, not the app release: two builds with the same value must produce the same rows and the
/// same write-set hash from the same command, which is what lets a replica verify a write set.
/// It is bumped by hand, in the same change, whenever a change makes `apply` write something
/// different for an unchanged payload; a mismatch tells a client to update before it continues.
pub const ENGINE_VERSION: &str = "dohflow-engine-9";
pub use forecast::{
    AccountAvailability, AccountHistoryView, AccountSeriesView, CapabilityUnlock, CardCycleView,
    CardStatementForecastView, CardStatementHistoryView, CashAvailability, CashFlowHistory,
    DayBalance, ForecastDayView, ForecastEventView, ForecastReadiness, ForecastView,
    GroupSeriesView, HistoryDay, MultiSeriesForecast, PayoffDebtSeries, PayoffPlanView,
    ReadinessFactor, StoredStatementView,
};

/// The `settings` key holding the household minimum-cash-floor in minor units — the
/// buffer the user wants to keep (ADR 0029, personal-cfo-fqbm). Default `0`. This is the
/// comfort band's LOWER edge (ADR 0018 addendum 915.1 wraps, not replaces, the floor).
pub const MINIMUM_CASH_FLOOR_KEY: &str = "user.minimum_cash_floor_minor";
/// The `settings` key holding the comfort band's UPPER edge in minor units — cash above it
/// is excess the user may choose to deploy (ADR 0018 addendum 915.1, personal-cfo-3v6d).
/// Absent means no upper edge is set.
pub const COMFORT_BAND_UPPER_KEY: &str = "user.comfort_band_upper_minor";
/// The `settings` key gating auto-apply of merchant memory after an import (ADR 0030
/// addendum, personal-cfo-5n4.2). `"true"`/`"false"`; **absent means on** (default ON).
pub const AUTO_CATEGORIZE_ON_IMPORT_KEY: &str = "user.auto_categorize_on_import";
/// The `settings` key holding the Future Cash chart's series-selection preference
/// (personal-cfo-4d8.25.26): an opaque JSON array of series keys the frontend
/// serializes. Absent means the default (the three aggregate tiers).
pub const FUTURE_CASH_SERIES_KEY: &str = "user.future_cash_series_selection";
/// The `settings` key holding the household's reporting (base) currency code, canonical upper case.
/// Absent means USD.
pub const REPORTING_CURRENCY_KEY: &str = "user.reporting_currency";
/// The longest `settings.key`, in UTF-8 bytes. Settings keys are application-defined names
/// (`device.*` and `user.*`); the key is a replicated primary key whose canonical encoding is
/// capped at 256 bytes (vault-format.md C.1.5), so the writer bounds it well inside that.
pub const MAX_SETTING_KEY_BYTES: usize = 128;
/// Every household setting a build writes, all `user.*` (class 1, written only by
/// [`WriteCommand::SetUserSetting`]). A new key is a new row of the registry in
/// `apply/settings_cmds.rs` and, once the engine version is pinned, an engine-version bump.
pub const PERSISTED_SETTING_KEYS: &[&str] = &[
    REPORTING_CURRENCY_KEY,
    MINIMUM_CASH_FLOOR_KEY,
    COMFORT_BAND_UPPER_KEY,
    AUTO_CATEGORIZE_ON_IMPORT_KEY,
    FUTURE_CASH_SERIES_KEY,
];
pub use apply::ingestion_cmds::{FIRST_IMPORT_YEAR, LAST_IMPORT_YEAR, MAX_IMPORT_TEXT_BYTES};
pub use apply::merchant_cmds::{MAX_MERCHANT_COMMAND_ENTRIES, MAX_MERCHANT_DISPLAY_NAME_BYTES};
pub use apply::settings_cmds::MAX_USER_SETTING_VALUE_BYTES;
pub use categorization::RecurringCandidate;
pub use connectors::MAX_LINK_EXTERNAL_ID_BYTES;
pub use debt::{DebtTermsInput, DebtTermsView, RepaymentPhilosophy};
pub use forecast_engine::{AssumptionBasis, Band};
pub use forecast_events::{AssumptionParams, ForecastAssumptionSpec};
pub use forecast_persist::{
    ForecastDiffView, InputSnapshotView, ModelRegistryView, NewForecastDiff,
};
pub use loan_overlap::{
    LoanDoubleCount, LoanOverlapDraft, LoanPaymentMatch, MatchStrength, MatchedBy,
};
pub use manual_entry::ManualEntry;
pub use merchant_identity::{MerchantIdentity, MAX_ALIAS_KEY_BYTES};
pub use projection::{
    project_transaction_display, CategorySource, ReviewStatus, TransactionDisplayInput,
    TransactionDisplayRow,
};
pub use recurring_detection::{CandidateObservation, RecurringCandidateView};
pub use recurring_instances::{RecurringInstanceRow, UnconfirmedOccurrence};
pub use scenarios::{
    NewScenario, RevertBlocker, RevertChange, RevertLine, RevertPreview, ScenarioStatus,
    ScenarioView,
};
pub use spend_by_category::{CategorySpend, SpendBreakdown, SpendFilters};

/// 64 MiB cap on the WAL so it cannot grow without bound (plan §3.2).
const JOURNAL_SIZE_LIMIT: i64 = 64 * 1024 * 1024;
/// How long a blocked connection waits on a lock before erroring.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
/// Suffix for the process-exclusive advisory lock held while a vault is open.
/// The file is intentionally empty metadata; its OS lock, not its contents,
/// is the ownership marker (personal-cfo-ati, ADR 0070 addendum).
const RUNNER_LOCK_SUFFIX: &str = ".runner.lock";
// The schema version stamped into `PRAGMA user_version` and each op-log row is
// `migrations::CURRENT_VERSION` (the highest applied migration). The version
// history now lives in `migrations::MIGRATIONS` (personal-cfo-wkn).
/// How long an idempotency key is honoured before it may be reaped.
const IDEMPOTENCY_TTL_DAYS: i64 = 30;

/// Health of the worker's writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerState {
    /// Normal operation.
    Healthy,
    /// A backup restore is in progress; writes are refused.
    RestoringBackup,
    /// A rebase swap has begun (personal-cfo-bxsbz.7): every operation is refused until the swap
    /// finishes, rolls back, or the vault is closed and recovered.
    Swapping,
    /// A writer panic left the worker in an unknown state; writes are refused
    /// until recovery.
    CorruptNeedsRecovery,
}

/// Who issued a command (plan §9.1.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ActorType {
    /// A human user.
    User,
    /// The system itself (migrations, maintenance).
    System,
    /// An importer pipeline.
    Importer,
    /// An AI agent.
    Agent,
}

fn actor_type_str(actor: ActorType) -> &'static str {
    match actor {
        ActorType::User => "user",
        ActorType::System => "system",
        ActorType::Importer => "importer",
        ActorType::Agent => "agent",
    }
}

/// Provenance + idempotency metadata required on every command (plan §9.1.2).
#[derive(Debug, Clone)]
pub struct CommandMeta {
    /// Unique id of this command instance (op-log primary identity).
    pub command_id: Uuid,
    /// Groups commands belonging to one logical user action.
    pub correlation_id: Uuid,
    /// The command that caused this one, if any.
    pub causation_id: Option<Uuid>,
    /// Who issued the command.
    pub actor_type: ActorType,
    /// Stable id of the actor.
    pub actor_id: String,
    /// Key for idempotent retries.
    pub idempotency_key: String,
    /// The instant this command was issued, set where the metadata is built (the command
    /// boundary), never inside `apply`. `apply` reads this, not the wall clock, so
    /// replaying the command elsewhere reads the same instant (ADR 0013 Addendum A).
    pub issued_at: IssuedAt,
}

impl CommandMeta {
    fn validate(&self) -> Result<(), DbError> {
        if self.actor_id.trim().is_empty() {
            return Err(DbError::MissingMetadata("actor_id"));
        }
        if self.idempotency_key.trim().is_empty() {
            return Err(DbError::MissingMetadata("idempotency_key"));
        }
        apply::require_issued_at(self)
    }
}

/// Mint an idempotency key: a UUID version 4 from the operating system's CSPRNG,
/// in canonical lowercase hyphenated form, with no prefix. Every backend site that
/// needs a fresh key uses this one function (ADR 0077, C.5; personal-cfo-g3m.6).
///
/// `command_id` may stay a UUIDv7; only the idempotency key must be unpredictable,
/// because the Sync tag secret limits a revoked device to recognizing only tags of
/// keys it already saw.
#[must_use]
pub fn new_idempotency_key() -> String {
    Uuid::new_v4().to_string()
}

/// Whether `key` is a canonical hyphenated UUID version 4: 36 characters,
/// lowercase hexadecimal digits, hyphens at positions 8, 13, 18 and 23, version
/// nibble `4` and RFC 4122 variant (`8`, `9`, `a` or `b`). Uppercase, braced,
/// URN, unhyphenated, prefixed and other-version keys are rejected.
///
/// # Errors
/// Returns [`DbError::InvalidIdempotencyKey`] for any other string.
pub fn validate_idempotency_key(key: &str) -> Result<(), DbError> {
    let bytes = key.as_bytes();
    let canonical = bytes.len() == 36
        && bytes.iter().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => *b == b'-',
            14 => *b == b'4',
            19 => matches!(*b, b'8' | b'9' | b'a' | b'b'),
            _ => matches!(*b, b'0'..=b'9' | b'a'..=b'f'),
        });
    if canonical {
        Ok(())
    } else {
        Err(DbError::InvalidIdempotencyKey)
    }
}

/// One line of a [`WriteCommand::SetSplits`] (ADR 0034, personal-cfo-e7i): a slice of
/// a transaction's amount with its own category / note / tags. A plain data carrier —
/// the apply mints the [`SplitLineId`], assigns `sort_order` from the vec position, and
/// validates that the lines' amounts sum to the transaction amount.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SplitLineInput {
    /// The slice amount (same sign + currency as the transaction).
    pub amount: Money,
    /// The line's category (`None` = uncategorized).
    pub category_id: Option<CategoryId>,
    /// The line's note (`None` = no note).
    pub note: Option<String>,
    /// The line's tags.
    pub tag_ids: Vec<TagId>,
}

/// One earned merchant brand of a [`WriteCommand::MintMerchantAnchors`] (personal-cfo-5ymg8.5): the
/// outcome of the grouping heuristic, computed by the issuing device. Apply derives the identity id
/// from `key` (`v5("merchant-auto:{key}")`, frozen) and runs no heuristic of its own.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MerchantAnchor {
    /// The normalized brand key, which becomes a `prefix` alias.
    pub key: String,
    /// The identity's display name, chosen by the issuing device. The first one sequenced wins.
    pub display_name: String,
}

/// One learned category of a [`WriteCommand::ApplyMerchantMemory`] (personal-cfo-5ymg8.5): the
/// outcome of merchant memory for one uncategorized transaction, computed by the issuing device.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MerchantAssignment {
    /// The uncategorized transaction to fill.
    pub transaction_id: TransactionId,
    /// The learned category.
    pub category_id: CategoryId,
    /// The agreement ratio behind the choice, in basis points (0 to 10000).
    pub confidence_bps: i64,
}

/// A mutating command. The enum is the exhaustive write surface, so the worker's
/// dispatch is compile-checked. More variants arrive with their feature beads.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum WriteCommand {
    /// Create a user account (with its backing ledger account). An optional
    /// opening balance is recorded as a balanced equity posting, never a column.
    CreateAccount {
        /// The account to create.
        account: Box<Account>,
        /// Optional opening balance, posted against opening-balance equity.
        opening_balance: Option<Money>,
    },
    /// Rename an account.
    UpdateAccount {
        /// The account to update.
        id: AccountId,
        /// The new display name.
        name: String,
    },
    /// Archive (soft-hide) an account. Non-destructive: postings are preserved.
    ArchiveAccount(AccountId),
    /// Reinstate a previously archived account.
    ReinstateAccount(AccountId),
    /// Set (or clear) an account's subtype (ADR 0028). `None` clears it.
    SetAccountSubtype {
        /// The account to classify.
        id: AccountId,
        /// The new subtype, or `None` to clear it.
        subtype: Option<AccountSubtype>,
    },
    /// Set (or clear) an account's free-text note (ADR 0044). `None` clears it.
    SetAccountNote {
        /// The account to annotate.
        id: AccountId,
        /// The new note, or `None` to clear it.
        note: Option<String>,
    },
    /// Set (or clear, with `None`) a real asset's link to the liability that finances it
    /// (ADR 0044 §5). The source must be a real-asset account and the target a liability
    /// (validated on apply); the link is stored on the asset row. Display-only.
    SetAccountLink {
        /// The real-asset account that owns the link.
        asset_id: AccountId,
        /// The financing liability, or `None` to clear the link.
        liability_id: Option<AccountId>,
    },
    /// Upsert a liability account's debt terms (ADR 0035 §5, personal-cfo-6wk.6). The target
    /// must be a liability account and any paying source a liquid account (validated on apply).
    SetDebtTerms {
        /// The liability account these terms apply to.
        account_id: AccountId,
        /// The settable attributes (an upsert replaces the row).
        terms: DebtTermsInput,
    },
    /// Record a card statement's REAL balance for one cycle (feedback 2026-07-03): the user
    /// knows the actual statement, so the forecast stops estimating that cycle and carries
    /// forward from the asserted number. `None` clears the assertion back to the estimate.
    SetCardStatementBalance {
        /// The credit-card account the statement belongs to (must be a `credit_facility`).
        account_id: AccountId,
        /// The statement close date identifying the cycle.
        cycle_close: chrono::NaiveDate,
        /// The actual statement balance owed (≥ 0), or `None` to clear the assertion.
        statement_balance_minor: Option<i64>,
    },
    /// Record a manual transaction: a signed money movement against an account,
    /// balanced by a system income/expense counter-account.
    RecordTransaction {
        /// The caller-minted id the new transaction is persisted under
        /// (personal-cfo-4d8.24.2.1).
        transaction_id: TransactionId,
        /// The user account the money moves against.
        account_id: AccountId,
        /// Signed amount — positive is money in (income), negative is money out
        /// (expense). Currency must match the account.
        amount: Money,
        /// When the transaction occurred.
        occurred_at: DateTime<Utc>,
    },
    /// Confirm a recurring bill occurrence paid early (personal-cfo-5ie.9, ADR 5ie.7):
    /// post a real outflow from `paying_account_id` dated `actual_date` and record the
    /// occurrence as fulfilled, so the forecast stops projecting it. Idempotent on
    /// `(recurring_event_id, scheduled_date)`. v1 = liquid-paid bill path only.
    ConfirmObligationEarly {
        /// The recurring bill whose occurrence is being confirmed.
        recurring_event_id: RecurringEventId,
        /// The occurrence's scheduled due date.
        scheduled_date: NaiveDate,
        /// The positive amount actually paid.
        actual_amount: Money,
        /// When it was actually paid.
        actual_date: DateTime<Utc>,
        /// The liquid account the payment came from.
        paying_account_id: AccountId,
    },
    /// Reverse an early confirm (personal-cfo-5ie.9): void the posted transaction and drop
    /// the fulfillment record, so the forecast projects the occurrence again. Idempotent —
    /// a no-op when the occurrence was never confirmed.
    UnconfirmObligation {
        /// The recurring bill whose confirmed occurrence is being reversed.
        recurring_event_id: RecurringEventId,
        /// The occurrence's scheduled due date.
        scheduled_date: NaiveDate,
    },
    /// Convert an account's unexplained balance adjustment (the additive-balance
    /// "plug", ADR 0027 §8, personal-cfo-dyy4) into one real transaction dated at
    /// the latest assertion, so the plug goes to zero. No-op when already explained.
    ConvertUnexplainedToTransaction {
        /// The account whose residual plug is converted.
        account_id: AccountId,
    },
    /// Record a one-off transfer between two of the user's own accounts
    /// (personal-cfo-npoe): a balanced ledger transaction debiting the source and
    /// crediting the destination — no system counter-account, aggregate cash
    /// unchanged. v1 is liquid-cash ↔ liquid-cash.
    Transfer {
        /// The account money moves out of.
        source_account_id: AccountId,
        /// The account money moves into.
        dest_account_id: AccountId,
        /// The (positive) amount moved; currency must match both accounts.
        amount: Money,
        /// When the transfer occurred.
        occurred_at: DateTime<Utc>,
    },
    /// Create a recurring account-to-account transfer (ADR 0026 §14,
    /// personal-cfo-npoe): a scheduled money movement projected in the per-account
    /// forecast (source −, destination +). v1 is liquid-cash ↔ liquid-cash.
    CreateRecurringTransfer {
        /// Caller-minted id.
        id: RecurringTransferId,
        /// The account money moves out of.
        source_account_id: AccountId,
        /// The account money moves into.
        dest_account_id: AccountId,
        /// The (positive) amount moved each occurrence.
        amount: Money,
        /// Transfer cadence.
        frequency: Frequency,
        /// The schedule anchor (a known occurrence date).
        anchor: NaiveDate,
    },
    /// Delete a recurring transfer (personal-cfo-npoe). Stops future projection;
    /// any already-posted one-off transfers are untouched. A **tombstone**
    /// (`deleted_at = issued_at`, personal-cfo-egn67), not a row delete; reversed by
    /// [`WriteCommand::ReinstateRecurringTransfer`].
    DeleteRecurringTransfer(RecurringTransferId),
    /// Reinstate a deleted recurring transfer (personal-cfo-egn67): clear the tombstone.
    /// A transfer that is not deleted is an accepted, logged no-op.
    ReinstateRecurringTransfer(RecurringTransferId),
    /// Create a recurring net-pay income source (personal-cfo-le79).
    CreateIncomeSource {
        /// The new income source's id.
        id: IncomeSourceId,
        /// Display name (e.g. the employer).
        name: String,
        /// Net (take-home) pay per occurrence, in minor units.
        net_amount: Money,
        /// Pay cadence.
        frequency: Frequency,
        /// A known pay date the cadence is anchored on.
        anchor: NaiveDate,
        /// Optional account the pay is deposited into (currency must match).
        deposit_account_id: Option<AccountId>,
    },
    /// Edit an existing net-pay income source (personal-cfo-tch0): rewrite its
    /// `income_sources` row by id.
    UpdateIncomeSource {
        /// The income source to edit.
        id: IncomeSourceId,
        /// New display name.
        name: String,
        /// New net pay per occurrence, in minor units (positive).
        net_amount: Money,
        /// New pay cadence.
        frequency: Frequency,
        /// New schedule anchor (a known pay date).
        anchor: NaiveDate,
        /// New optional deposit account (currency must match).
        deposit_account_id: Option<AccountId>,
    },
    /// Delete a net-pay income source (personal-cfo-tch0): a **tombstone**
    /// (`deleted_at = issued_at`, personal-cfo-egn67) that drops it from every list and the
    /// forecast; reversed by [`WriteCommand::ReinstateIncomeSource`]. Distinct from archiving.
    DeleteIncomeSource(IncomeSourceId),
    /// Reinstate a deleted income source (personal-cfo-egn67): clear the tombstone (the
    /// archive flag is untouched). A source that is not deleted is an accepted, logged no-op.
    ReinstateIncomeSource(IncomeSourceId),
    /// Archive a net-pay income source (personal-cfo-tch0): set `active = 0` +
    /// `archived_at`, dropping it from the forecast while keeping its history.
    ArchiveIncomeSource(IncomeSourceId),
    /// Restore a previously archived income source (personal-cfo-tch0): set
    /// `active = 1` + clear `archived_at`, returning it to the forecast.
    RestoreIncomeSource(IncomeSourceId),
    /// Create a manual recurring bill (plan §9.8, personal-cfo-esmy): a
    /// `recurring_event` (the schedule) plus a linked `bill_contract` (its type
    /// and due rule). The commitments projection is refreshed in the same write.
    CreateRecurringBill {
        /// The new recurring event's id (also the derived commitment id).
        event_id: RecurringEventId,
        /// The new bill contract's id.
        contract_id: BillContractId,
        /// Display name (e.g. the merchant).
        name: String,
        /// Expected outflow per occurrence, in minor units (positive).
        amount: Money,
        /// Bill-contract type token (validated at the IPC boundary).
        bill_type: String,
        /// Pay cadence.
        frequency: Frequency,
        /// A known due date the cadence is anchored on.
        anchor: NaiveDate,
        /// Optional autopay account (currency must match).
        autopay_account_id: Option<AccountId>,
        /// Optional free-text description.
        description: Option<String>,
        /// The normalized merchant key of the recurring candidate this bill was promoted
        /// from, if any (personal-cfo-5n4.8). Persisted so the suggestion is durably
        /// suppressed even after the bill is renamed — the exclusion keys on this, not
        /// the (mutable) name. `None` for a manually-created bill.
        source_merchant_key: Option<String>,
        /// The bill's category, set when promoting (personal-cfo-4d8.24.5); `None` if
        /// uncategorized. Written to `recurring_events.category_id`.
        category_id: Option<CategoryId>,
        /// Tags to apply to the bill, set when promoting (personal-cfo-4d8.24.5.1);
        /// written to `recurring_event_tags`. Empty for an untagged bill.
        tag_ids: Vec<TagId>,
    },
    /// Set whether a recurring bill autopays (ADR 0041, personal-cfo-mc7f). Intent metadata only —
    /// it does not change the projection; it drives the autopay-vs-manual UI distinction.
    SetBillAutopay {
        /// The recurring bill to flag.
        event_id: RecurringEventId,
        /// `true` = autopay, `false` = manual.
        autopay: bool,
    },
    /// Edit an existing manual recurring bill (personal-cfo-zl1l): rewrite its
    /// `recurring_event` + `bill_contract` rows by recurring-event id, then refresh
    /// the commitments projection in the same write.
    UpdateRecurringBill {
        /// The recurring event id identifying the bill to edit.
        event_id: RecurringEventId,
        /// New display name.
        name: String,
        /// New expected outflow per occurrence, in minor units (positive).
        amount: Money,
        /// New bill-contract type token (validated at the IPC boundary).
        bill_type: String,
        /// New pay cadence.
        frequency: Frequency,
        /// New schedule anchor (a known due date).
        anchor: NaiveDate,
        /// New optional autopay account (currency must match).
        autopay_account_id: Option<AccountId>,
        /// New optional free-text description.
        description: Option<String>,
    },
    /// Delete a manual recurring bill (personal-cfo-zl1l): a **tombstone** on its
    /// `recurring_event` and `bill_contract` rows (`deleted_at = issued_at`,
    /// personal-cfo-egn67), keyed by recurring-event id, then a refresh of the commitments
    /// projection. Only the forward-looking schedule is removed; reversed by
    /// [`WriteCommand::ReinstateRecurringBill`].
    DeleteRecurringBill {
        /// The recurring event id identifying the bill to delete.
        event_id: RecurringEventId,
    },
    /// Reinstate a deleted recurring bill (personal-cfo-egn67): clear the tombstone on the
    /// schedule and its contract and refresh the commitments projection. A bill that is not
    /// deleted is an accepted, logged no-op.
    ReinstateRecurringBill {
        /// The recurring event id identifying the bill to reinstate.
        event_id: RecurringEventId,
    },
    /// Archive a manual recurring bill (personal-cfo-4d8.2): set `is_active = 0` +
    /// `archived_at`, dropping it from the commitments projection / forecast while
    /// keeping the bill and its history. Keyed by recurring-event id.
    ArchiveRecurringBill(RecurringEventId),
    /// Restore a previously archived recurring bill (personal-cfo-4d8.2): set
    /// `is_active = 1` + clear `archived_at`, returning it to the forecast.
    RestoreRecurringBill(RecurringEventId),
    /// Link a recurring bill to the loan it pays (personal-cfo-6wk.22; ADR 0035 addendum
    /// 2026-10-25). While the link is in force the forecast counts the bill's cash (the observed
    /// debit, escrow included) once and suppresses the loan's own due-date row; the loan still
    /// amortizes by its own terms. Refused unless the bill is active and the loan is an active
    /// `loan_liability` in the bill's currency with a recurring payment (never a pay-in-full
    /// loan), and refused if another active bill is already linked to that loan. Only the user
    /// links; nothing is deleted or merged.
    LinkBillToLoan {
        /// The recurring event id identifying the bill.
        event_id: RecurringEventId,
        /// The `loan_liability` account whose payment the bill is.
        loan_account_id: AccountId,
    },
    /// Remove a bill's link to its loan (personal-cfo-6wk.22): the loan's own due-date row
    /// returns to the forecast. A bill that is not linked is an accepted, logged no-op.
    UnlinkBillFromLoan {
        /// The recurring event id identifying the bill.
        event_id: RecurringEventId,
    },
    /// Remember that a bill is NOT a given loan's payment, or forget it (personal-cfo-6wk.22):
    /// `Some(loan)` records the user's "No, it's a different bill" (the overlap detector then
    /// skips that bill for that loan), `None` clears it. Recording it for the loan the bill is
    /// linked to also unlinks it (the two answers contradict).
    SetBillNotLoanPayment {
        /// The recurring event id identifying the bill.
        event_id: RecurringEventId,
        /// The loan the bill is not the payment of, or `None` to clear the answer.
        loan_account_id: Option<AccountId>,
    },
    /// Create a connector connection's IDENTITY (personal-cfo-5ymg8.2; ADR 0074 Addendum B): which
    /// provider and what it is called. Class 1: it replicates. The credential is class 3 and is
    /// never in a payload; it is stored on this device afterwards. The same id and adapter again
    /// is an accepted no-op.
    CreateConnectorConnection {
        /// The connection id, minted by the caller.
        id: Uuid,
        /// The provider's registry token (for example `simplefin`).
        adapter_id: String,
        /// A name to recognize the connection by, if the provider gave one.
        display_hint: Option<String>,
    },
    /// Record an external account a connection exposes, or refresh it (personal-cfo-5ymg8.2): the
    /// name, and the currency when the provider states one. Never clobbers the user's mapping or
    /// a known currency. On a deleted connection it is an accepted no-op.
    UpsertConnectorLink {
        /// The connection.
        connection_id: Uuid,
        /// The provider's stable account key.
        external_id: String,
        /// The provider's name for the account.
        external_name: Option<String>,
        /// An uppercase three-letter ISO code, when the provider states one.
        currency: Option<String>,
    },
    /// Map an external account onto a DohFlow account, or unmap it with `None`
    /// (personal-cfo-5ymg8.2). Also clears this device's refresh watermark for the account.
    SetConnectorLinkAccount {
        /// The connection.
        connection_id: Uuid,
        /// The provider's account key.
        external_id: String,
        /// The DohFlow account to feed, or `None` to unmap.
        account_id: Option<AccountId>,
    },
    /// Forget a connection (personal-cfo-5ymg8.2; ADR 0073 Addendum C and D): tombstone its
    /// identity (never a hard delete) and remove this device's credential, watermarks and notice
    /// for it. There is no reinstate: a new connection needs a new setup token and a new id.
    DeleteConnectorConnection {
        /// The connection.
        id: Uuid,
    },
    /// Open an ingestion source batch (ADR 0008, personal-cfo-3bb). Status starts
    /// at `parsing`; importers stage records under it, then advance its state.
    CreateSourceBatch {
        /// The caller-minted batch id (so the importer knows it up front).
        id: SourceBatchId,
        /// Source type token (`csv`/`ofx`/`manual`/…, CHECK-constrained).
        source_type: String,
        /// Display name (e.g. the filename), if any.
        source_name: Option<String>,
        /// Whole-file content fingerprint for file-level dedupe, if any.
        file_fingerprint: Option<String>,
        /// Parser version, if known at open time.
        parser_version: Option<String>,
        /// The connector connection a sync batch came from (personal-cfo-6evt,
        /// ADR 0014 §3 addendum 2026-10-04); `None` for file imports.
        connector_connection_id: Option<Uuid>,
    },
    /// Attach a parsed `source_record` to a batch (ADR 0008, personal-cfo-3bb).
    /// Idempotent on `(batch, source_hash)`: re-attaching the same content adds no
    /// new record (shred-after-parse keeps the hash + normalized fields, not bytes).
    AttachSourceRecord {
        /// The caller-minted record id (used only if the content is new).
        id: SourceRecordId,
        /// The batch this record belongs to.
        batch_id: SourceBatchId,
        /// Provider/external id, when the source carries one.
        external_id: Option<String>,
        /// Content fingerprint of the record (the dedupe key).
        source_hash: String,
        /// The extracted, normalized fields as JSON (never the raw bytes).
        normalized_json: String,
        /// Parser confidence in basis points (0..=10000), if scored.
        parse_confidence_bps: Option<i64>,
    },
    /// Advance a source batch's lifecycle status + progress counts (ADR 0008,
    /// personal-cfo-3bb): `parsing → staged → committed | partially_committed |
    /// discarded | failed`, plus `superseded`.
    UpdateBatchState {
        /// The batch to advance.
        batch_id: SourceBatchId,
        /// The new lifecycle status (CHECK-constrained).
        status: String,
        /// Records staged so far.
        staged_count: i64,
        /// Records committed to the ledger so far.
        committed_count: i64,
        /// Records skipped (duplicates, etc.) so far.
        skipped_count: i64,
    },
    /// RETIRED (personal-cfo-0g528.1): commit one staged transaction to the ledger (ADR 0008/0014,
    /// personal-cfo-cmx). It names a device-local staging row and decides its outcome from class-3
    /// state, so it cannot replicate; it stays in the enum, applying exactly as it did, so an
    /// operation log written before the change decodes and replays. Nothing produces it any more:
    /// the commit is [`WriteCommand::CommitImportedTransaction`].
    CommitStaged {
        /// The staged transaction to commit.
        staged_transaction_id: StagedTransactionId,
        /// Skip the transaction-level dedupe check and commit unconditionally —
        /// the Money Inbox "import anyway" resolution for a flagged row (ADR 0014
        /// §7, personal-cfo-asqy). The pipeline always passes `false`.
        force: bool,
    },
    /// RETIRED (personal-cfo-0g528.1): skip a staged transaction without committing it — the Money
    /// Inbox "skip" resolution (ADR 0014 §7, personal-cfo-asqy). The skip touches only device-local
    /// state, so it is a plain worker method now ([`DbWorker::skip_staged`]); the variant stays so an
    /// operation log written before the change decodes and replays.
    SkipStaged {
        /// The staged transaction to skip.
        staged_transaction_id: StagedTransactionId,
    },
    /// Commit one imported transaction to the ledger (ADR 0008/0014; personal-cfo-0g528.1, SYNC-2c).
    /// Carries the MATERIALIZED transaction the issuing device decided on and the LOGICAL id of the
    /// source record it came from; it names no staging row and no file digest. The dedupe and row
    /// checks ran on the issuing device, in a read-only planner, before the command existed: apply
    /// validates this payload and writes it, and never runs a heuristic. A transaction that already
    /// exists is left alone (a re-delivery, or one the person voided). **Engine-version rule:** once
    /// the engine version is pinned (personal-cfo-32fmp.4), a change to the checks apply makes, or to
    /// the rows it writes, changes what a logged command does and MUST bump `engine_version`.
    CommitImportedTransaction {
        /// The ledger transaction's id: a content id of (source batch, row ordinal), derived by the
        /// issuing device and carried, so every replica writes the same row.
        transaction_id: TransactionId,
        /// The user account the transaction posts to.
        account_id: AccountId,
        /// The source record (class 1b, by its logical id) the transaction was created from.
        source_record_id: SourceRecordId,
        /// When the transaction occurred (the posted date at noon UTC, or the source's instant).
        occurred_at: DateTime<Utc>,
        /// The signed amount, non-zero, in the account's currency.
        amount: Money,
        /// The source's merchant, kept as the counterparty.
        counterparty: Option<String>,
        /// The source's description, kept as the memo.
        memo: Option<String>,
        /// The secondary date the source carried (ADR 0045), if any.
        transaction_date: Option<NaiveDate>,
        /// The category the source's own column named, resolved by the issuing device; written as a
        /// reduced-confidence `import_alias` categorization.
        category_id: Option<CategoryId>,
        /// The person's "import anyway" override of a flagged row, recorded in the decision trail.
        forced: bool,
        /// The cross-device identity the row claims (`personal-cfo-0g528.3`, ADR 0074 Addendum J
        /// item 3), or `None` for a row without one (a LunchFlow row, or a row from before identity),
        /// which keeps the path it always had. **Engine-version rule:** a command with an identity
        /// applies under `dohflow-engine-5`: apply recomputes the id, binds it to the row, and
        /// decides by what `import_identities` holds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        identity: Option<ImportIdentityClaim>,
        /// The restore question's answer this row commits under (`personal-cfo-0g528.3`, S3c part 1,
        /// ADR 0074 Addendum J item 9(b)): set only on a row of a batch that claimed the question
        /// (`ClaimImportAnyway`). When the row's identity exists and points at a voided transaction,
        /// apply commits the row and replaces the identity's transaction **only if** the question is
        /// resolved `import_anyway` at this generation for this row's own batch; otherwise it is a
        /// no-op. `None` (the member is then absent from the payload) is exactly the engine-5 path.
        /// **Engine-version rule:** a command with an authorization applies under `dohflow-engine-6`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        authorization: Option<RestoreAuthorization>,
    },
    /// RETIRED (personal-cfo-5ymg8.6, ADR 0073 Addendum O): nothing produces this command any
    /// more. A snooze is device-local bookkeeping about a staging-backed inbox item, so it is a
    /// plain worker method ([`DbWorker::snooze_inbox_item`]); the variant stays so an operation
    /// log written before the change decodes and replays as it did.
    ///
    /// It was: snooze a Money Inbox item until `until` (ADR 0014 §7, personal-cfo-ci71), recorded
    /// in `change_journal_entries` (class 3 now) and re-applied to the read model on rebuild.
    SnoozeInboxItem {
        /// The inbox item id (`money_inbox_read_model.item_id`).
        item_id: Uuid,
        /// Hide the item until this date (`YYYY-MM-DD`).
        until: NaiveDate,
    },
    /// RETIRED (personal-cfo-5ymg8.6, ADR 0073 Addendum O): nothing produces this command any
    /// more; it is the plain worker method [`DbWorker::dismiss_inbox_item`], and the variant stays
    /// so an operation log written before the change decodes and replays as it did.
    ///
    /// It was: dismiss a Money Inbox item with a typed `reason` (ADR 0014 §7, personal-cfo-ci71),
    /// recorded in `change_journal_entries`; the item stays hidden across rebuilds.
    DismissInboxItem {
        /// The inbox item id (`money_inbox_read_model.item_id`).
        item_id: Uuid,
        /// Why it was dismissed (a token: `not_relevant` / `already_handled` /
        /// `incorrect` / `other`).
        reason: String,
    },
    /// Dismiss a recurring-bill SUGGESTION (ADR 0046, personal-cfo-4d8.24.6): upsert a
    /// suppression keyed on `(merchant_key, currency)` so detection stops offering it
    /// until the pattern materially changes (amount outside the band / different cadence).
    DismissRecurringSuggestion {
        /// The suggestion's normalized merchant key (detection's grouping key).
        merchant_key: String,
        /// The suggestion's currency (part of the suppression key).
        currency: String,
        /// The dismissed amount (positive magnitude) — the re-surface band anchors on it.
        amount_minor: i64,
        /// The dismissed cadence token — a different inferred cadence re-surfaces it.
        frequency: String,
        /// Optional free-text reason.
        reason: Option<String>,
    },
    /// Create a user category in the taxonomy (ADR 0030, personal-cfo-bac). Always
    /// a user category (`is_system = 0`); the forecast behavior is derived from the
    /// type.
    CreateCategory {
        /// Caller-minted id.
        id: CategoryId,
        /// Parent category, or `None` for a top-level group.
        parent_id: Option<CategoryId>,
        /// Display name.
        name: String,
        /// `income` / `expense` / `transfer` / `adjustment`.
        category_type: String,
        /// Optional display color.
        color: Option<String>,
        /// Optional display icon (an emoji).
        icon: Option<String>,
    },
    /// Rename and/or recolor a category (ADR 0030). A *user* category updates
    /// name + color + icon. A *system* ("Default") category updates its APPEARANCE
    /// (color + icon) only — its name is preserved and any submitted name is ignored,
    /// keeping identity immutable (ADR 0030 amendment, personal-cfo-kogu).
    UpdateCategory {
        /// The category to edit.
        id: CategoryId,
        /// New display name (must be non-empty). Ignored for a system category.
        name: String,
        /// New display color, or `None` to clear it.
        color: Option<String>,
        /// New display icon (an emoji), or `None` to clear it (personal-cfo-4d8.24.10).
        icon: Option<String>,
    },
    /// Re-parent a *user* category, or make it a top-level group (`new_parent_id`
    /// `None`) (ADR 0030). A system category cannot be re-parented (its identity is
    /// fixed); re-parenting cycles are pre-checked for a clean error and blocked by the
    /// `categories_no_parent_cycle` trigger as the hard backstop.
    MoveCategory {
        /// The category to move.
        id: CategoryId,
        /// New parent, or `None` for a top-level group.
        new_parent_id: Option<CategoryId>,
    },
    /// Archive (soft-delete / hide) a category — system or user (ADR 0030). Keeps
    /// historical assignments valid; the category drops from pickers.
    ArchiveCategory(CategoryId),
    /// Un-archive a previously hidden category (ADR 0030).
    ReinstateCategory(CategoryId),
    /// Set or clear a transaction's category (ADR 0030, personal-cfo-bac). A manual
    /// assignment: `source = user`, `confidence = 100%`. `category_id` `None` clears
    /// it (uncategorize). Latest assignment wins (upsert on `transaction_id`).
    RecategorizeTransaction {
        /// The transaction to (re)categorize.
        transaction_id: TransactionId,
        /// The category to assign, or `None` to clear the assignment.
        category_id: Option<CategoryId>,
    },
    /// Delete a transaction by voiding it (personal-cfo-4d8.11, ADR 0007 §9): post a
    /// reversing entry and hide both the original and the reversal from every view, so
    /// balances + forecast update as if it never happened while the ledger stays
    /// append-only and auditable.
    VoidTransaction {
        /// The transaction to void.
        transaction_id: TransactionId,
    },
    /// Mark a transaction reviewed or unreviewed (personal-cfo-4d8.7, ADR 0032 §2):
    /// records the user's explicit override in `transaction_reviews`. The default (no
    /// override) is derived from import provenance — imported = unreviewed, manual =
    /// reviewed.
    MarkReviewed {
        /// The transaction to (un)review.
        transaction_id: TransactionId,
        /// `true` = reviewed, `false` = unreviewed.
        reviewed: bool,
    },
    /// Promote a scenario's active assumption events into base (ADR 0055 §1).
    ///
    /// On the command bus, exceptionally: assumption events are normally forecast inputs
    /// written outside it, but apply is the one that changes what the household's real
    /// forecast says, and this command's `command_id` is stored as the reversal handle
    /// (ADR 0055 §3).
    ApplyScenario {
        /// The scenario whose active events become base events.
        scenario_id: Uuid,
    },
    /// Undo an [`WriteCommand::ApplyScenario`] (ADR 0055 §5).
    ///
    /// Retired (personal-cfo-5ie.12): it leaves an edit made after the apply active next to the
    /// restored base event. It stays decodable so an operation log written before the fix replays
    /// as it did, and no producer builds it any more; [`WriteCommand::RevertScenarioApplyConfirmed`]
    /// replaces it.
    RevertScenarioApply {
        /// The applied scenario to roll back.
        scenario_id: Uuid,
    },
    /// Undo an [`WriteCommand::ApplyScenario`] and everything done to its promoted items since
    /// (ADR 0055 §5 as amended by personal-cfo-5ie.12).
    ///
    /// The person confirmed a list of changes; the command clears exactly those and refuses, with
    /// no write, if the active changes on the base are no longer that list.
    RevertScenarioApplyConfirmed {
        /// The applied scenario to roll back.
        scenario_id: Uuid,
        /// The active changes made to the promoted items since the apply, strictly ascending.
        confirmed_descendants: Vec<Uuid>,
    },
    /// Create a user-defined tag (ADR 0033, personal-cfo-2ryf).
    CreateTag {
        /// Caller-minted tag id.
        id: TagId,
        /// Tag name (unique among non-archived tags).
        name: String,
        /// Optional display color.
        color: Option<String>,
    },
    /// Replace a transaction's tag set (ADR 0033, personal-cfo-hmt).
    SetTags {
        /// The transaction to tag.
        transaction_id: TransactionId,
        /// The full desired tag set.
        tag_ids: Vec<TagId>,
    },
    /// Set or clear a transaction's free-text note (ADR 0033 §3).
    SetNote {
        /// The transaction to annotate.
        transaction_id: TransactionId,
        /// The note, or `None` to clear it.
        note: Option<String>,
    },
    /// Replace a transaction's split set (ADR 0034, personal-cfo-e7i).
    SetSplits {
        /// The transaction to split (empty `lines` un-splits it).
        transaction_id: TransactionId,
        /// The full desired set of split lines (sum must equal the txn amount).
        lines: Vec<SplitLineInput>,
    },
    /// Mint earned merchant identities (ADR 0030 addendum, personal-cfo-5n4.4; routed onto the bus
    /// by personal-cfo-5ymg8.5). Carries the grouping heuristic's outcome; apply runs no heuristic.
    /// A key that already has an alias is skipped whole.
    MintMerchantAnchors {
        /// The brands to mint, strictly ascending by key, at most 5,000.
        anchors: Vec<MerchantAnchor>,
    },
    /// Fill uncategorized transactions with the category merchant memory learned (ADR 0030 addendum,
    /// personal-cfo-7yh0; routed onto the bus by personal-cfo-5ymg8.5). Carries the outcome; apply
    /// skips a voided or already-categorized transaction and never overwrites.
    ApplyMerchantMemory {
        /// The fills, strictly ascending by transaction id, at most 5,000.
        assignments: Vec<MerchantAssignment>,
    },
    /// Set one household preference (ADR 0074 Decision 5, personal-cfo-5ymg8.7). Class 1: it
    /// follows the person to another device. `key` is the full stored key (`user.<name>`), one of
    /// the closed registry in `apply/settings_cmds.rs`; `value` is stored verbatim after that key's
    /// validator accepts it. **Engine-version rule:** once the engine version is pinned
    /// (personal-cfo-32fmp.4), any change to the registry or a validator (a new key, a newly
    /// supported currency, a different size cap) changes what a logged command writes and MUST bump
    /// `engine_version`. `device.*` settings are class 3 and never use this command.
    SetUserSetting {
        /// The stored key, `user.<name>`.
        key: String,
        /// The value, in the form the writers already produce (the empty string clears the comfort
        /// band's upper edge).
        value: String,
    },
    /// Open the restore question of a file whose committed rows are all voided (`personal-cfo-0g528.3`,
    /// ADR 0074 Addendum J item 5). Carries the file's fingerprint **only**: apply derives the question
    /// id, acts only when the file has identities and none is active (and no interim active copy
    /// stands), and computes the generation itself: 1 when there is no question, nothing while it is
    /// pending, `stored + 1` when it is resolved (clearing `outcome`, `claimed_source_batch_id` and
    /// `decided_at`). **Engine-version rule:** applies under `dohflow-engine-6`.
    RaiseRestoreQuestion {
        /// The file's content fingerprint, `sha256:` plus 64 lowercase hex characters.
        file_fingerprint: String,
    },
    /// Restore a file's voided rows as fresh copies (`personal-cfo-0g528.3`, Addendum J item 5): a
    /// no-op unless the question is pending at exactly `generation`. The originals stay voided.
    /// `file_fingerprint` is carried because the question row names no file; apply derives the question
    /// id from it and refuses a mismatch. **Engine-version rule:** `dohflow-engine-6`.
    ConfirmRestore {
        /// The question's id (a content id of the fingerprint), recomputed and checked by apply.
        question_id: Uuid,
        /// The file's content fingerprint.
        file_fingerprint: String,
        /// The generation answered.
        generation: u32,
    },
    /// Dismiss a restore question (`personal-cfo-0g528.3`): a no-op unless it is pending at exactly
    /// `generation`; the voided rows stay voided. **Engine-version rule:** `dohflow-engine-6`.
    DismissRestore {
        /// The question's id.
        question_id: Uuid,
        /// The generation answered.
        generation: u32,
    },
    /// The third answer, "import this upload instead" (`personal-cfo-0g528.3`, Addendum J item 9): a
    /// no-op unless the question is pending at exactly `generation`; then it resolves `import_anyway`
    /// and records the claimant's batch. The batch is derived from `source_record_id` (a record of it,
    /// so the artifact closure carries the batch ahead of the claim) and must carry the question's
    /// fingerprint. **Engine-version rule:** `dohflow-engine-6`.
    ClaimImportAnyway {
        /// The question's id.
        question_id: Uuid,
        /// The generation answered.
        generation: u32,
        /// A source record (class 1b, by its logical id) of the claimant's batch.
        source_record_id: SourceRecordId,
    },
    /// Point a file's identities at the active rows of a silent re-import (`personal-cfo-0g528.3`,
    /// Addendum J item 7's "the identity points at the active one"): an identity on a voided row whose
    /// ordinal has an active copy in a batch of the same fingerprint moves to the copy (the lowest
    /// ledger id across batches), with the copy's own snapshot. Checks every condition itself;
    /// idempotent. **Engine-version rule:** applies under `dohflow-engine-6`.
    RepointImportIdentities {
        /// The file's content fingerprint.
        file_fingerprint: String,
    },
    /// Create the metadata row of an attachment this device just imported or received
    /// (`personal-cfo-5ymg8.6`, ADR 0074 Addendum L; vault-format.md C.9). The id is minted by the
    /// origin and carried here, never minted by apply. The payload carries only the class-1
    /// logical fields: the file name, the media type and the plaintext length. The storage id and
    /// every crypto field are receiver-local and come from this device's staging
    /// (`attachment_staging` for an attachment it imported, `sync_artifacts` for one a peer sent),
    /// never from the payload, so a replica wraps the content key under its own DEK. `created_at`
    /// is `issued_at`. A media type or length that disagrees with the staged bytes, or a row with
    /// this id and other logical fields, is a deterministic refusal; a row with this id and the
    /// same fields is a redelivery and a no-op. With no staging and no row the command cannot run
    /// yet: that is an infrastructure fault ([`DbError::ArtifactMissing`]), retried once the
    /// artifact arrives, never a queued choice. **Engine-version rule:** a new command; every
    /// earlier command applies as before.
    CreateAttachment {
        /// The attachment's id, minted by the origin.
        attachment_id: AttachmentId,
        /// The file's original name, if the import supplied one.
        original_filename: Option<String>,
        /// The media type, if the import supplied one.
        mime_type: Option<String>,
        /// The plaintext length in bytes.
        size_bytes: u64,
    },
    /// Link an attachment to a domain entity (`personal-cfo-5ymg8.6`): inserts the link and counts
    /// it in `ref_count`, in one transaction. Set-like: a link that is already there is a no-op. The
    /// attachment (class 1) and the entity (a transaction, the one attachable kind today) must
    /// exist, so a link whose target a pulled command removed is `ReferenceMissing` and queues for
    /// the person. `created_at` is `issued_at`.
    LinkAttachment {
        /// The attachment.
        attachment_id: AttachmentId,
        /// The kind of entity linked; `"transaction"` is the only registered kind.
        entity_kind: String,
        /// The entity's id.
        entity_id: Uuid,
    },
    /// Remove one link between an attachment and an entity (`personal-cfo-5ymg8.6`): deletes the link
    /// and decrements `ref_count`, and when the last link goes deletes the attachment row, which
    /// drops its wrapped content key (the crypto-shred). Toggle-like: no such link is a no-op. The
    /// blob file is not touched here (a file effect is not part of apply): the worker unlinks it
    /// after the commit once nothing else names it, and the blob sweep reclaims the rest.
    UnlinkAttachment {
        /// The attachment.
        attachment_id: AttachmentId,
        /// The kind of entity unlinked.
        entity_kind: String,
        /// The entity's id.
        entity_id: Uuid,
    },
    /// Set the household's IANA timezone (`personal-cfo-g3m.8`, ADR 0021 section 1).
    /// It sets the calendar boundary of the forecast horizon, so it is a class-1 logical
    /// field that changes only through this logged command (`vault-format.md` B.2 rule 6),
    /// never by a direct write. Validated against the IANA database on apply; each change
    /// writes an `operation_log` row and an `audit_events` row.
    SetHouseholdTimezone {
        /// The IANA zone name, for example `America/Chicago`.
        timezone: String,
    },
    /// Record a manual balance assertion (personal-cfo-5ymg8.3; ADR 0027): "account = `amount`
    /// as of `as_of`", stored as a `manual` observation. Never last-wins: two assertions for one
    /// account and day are both kept. The id is minted by the caller. Not a ledger posting.
    RecordBalanceAssertion {
        /// The observation's id, minted by the caller.
        id: Uuid,
        /// The account.
        account_id: AccountId,
        /// The asserted balance; its currency is the account's.
        amount: Money,
        /// The day it is asserted for.
        as_of: NaiveDate,
    },
    /// Record the balance a connector reported (personal-cfo-5ymg8.3; ADR 0027 addendum): an
    /// UPSERT on (account, day, connector) that updates the row in place and only when this
    /// command is newer than the stored one. `observed_at` is already clamped to the household's
    /// today by the producer; the row carries no source record (that is device-local).
    RecordConnectorBalance {
        /// The account the provider balance belongs to.
        account_id: AccountId,
        /// The day observed.
        observed_at: NaiveDate,
        /// The provider's balance; its currency is the account's.
        amount: Money,
    },
    /// Rename the household (personal-cfo-339). A name that is already set is an accepted no-op.
    SetHouseholdName {
        /// The new name: 1 to 100 characters after trimming.
        name: String,
    },
    /// Add a household member as a PARTNER (personal-cfo-339). The id is minted by the caller,
    /// never in apply. The primary seat exists from the start and moves only through
    /// [`WriteCommand::TransferPrimary`]. A role is DISPLAY and ownership metadata, not access
    /// control: every device holds the vault key and can issue any command. There is no viewer
    /// role in v1 (owner decision 2026-10-30), so the payload has no role field.
    AddHouseholdMember {
        /// The new member's id.
        member_id: Uuid,
        /// The display name: 1 to 100 characters after trimming.
        display_name: String,
    },
    /// Rename a live member (personal-cfo-339).
    RenameHouseholdMember {
        /// The member.
        member_id: Uuid,
        /// The new display name.
        display_name: String,
    },
    /// Move the primary seat from the live primary to another live member in one atomic step,
    /// so exactly one live primary exists at every point (personal-cfo-339). The old primary
    /// becomes a partner. Validated against STATE: `from_member_id` must be the live primary.
    TransferPrimary {
        /// The current live primary.
        from_member_id: Uuid,
        /// The live partner who becomes primary.
        to_member_id: Uuid,
    },
    /// Remove a member by tombstone (`deleted_at` = the command's `issued_at`), never a hard
    /// delete (personal-cfo-339). The live primary cannot be removed.
    RemoveHouseholdMember {
        /// The member.
        member_id: Uuid,
    },
    /// Restore a tombstoned member (personal-cfo-339).
    RestoreHouseholdMember {
        /// The member.
        member_id: Uuid,
    },
    /// Set a live member's non-secret display preferences (personal-cfo-339). Clearing both
    /// fields keeps the row with empty values (a replicated row is never deleted).
    SetMemberProfile {
        /// The member.
        member_id: Uuid,
        /// One to four characters, or none.
        initials: Option<String>,
        /// A `#RRGGBB` color, or none.
        color: Option<String>,
    },
    /// Record a forecast assumption event (personal-cfo-5ymg8.4; ADR 0026 section 4): an `active`
    /// override or scenario overlay with a caller-minted id. It carries no forecast run.
    RecordAssumptionEvent {
        /// The event to record.
        event: NewAssumptionEvent,
    },
    /// Replace an `active` assumption event with a new one, atomically (personal-cfo-5ymg8.4): the
    /// "edit" of a manual entry. One command, so a replica never applies the replacement and the
    /// supersession apart.
    SupersedeAssumptionEvent {
        /// The event being replaced; it must still be `active`.
        id: Uuid,
        /// The replacement, with its own caller-minted id.
        replacement: NewAssumptionEvent,
    },
    /// Clear (deactivate) an `active` assumption event and keep the row (personal-cfo-5ymg8.4).
    ClearAssumptionEvent {
        /// The event; it must still be `active`.
        id: Uuid,
    },
    /// Create a `draft` scenario with a caller-minted id (personal-cfo-5ymg8.4; ADR 0051). It
    /// carries no forecast run.
    CreateScenario {
        /// The scenario to create.
        scenario: NewScenario,
    },
    /// Set a live scenario's lifecycle status (personal-cfo-5ymg8.4).
    SetScenarioStatus {
        /// The scenario.
        id: Uuid,
        /// The new status.
        status: ScenarioStatus,
    },
    /// Rename a live scenario (personal-cfo-5ymg8.4).
    RenameScenario {
        /// The scenario.
        id: Uuid,
        /// The new name, 1 to 100 characters after trimming.
        name: String,
    },
    /// Set or clear a live scenario's expiry date (personal-cfo-5ymg8.4; ADR 0051 section 3).
    SetScenarioExpiry {
        /// The scenario.
        id: Uuid,
        /// The last day the scenario applies, or none; a year from 1900 to 9999.
        expires_on: Option<NaiveDate>,
    },
    /// Clone a live scenario into a new draft carrying a copy of the named events
    /// (personal-cfo-5ymg8.4; ADR 0051 section 2). The producer reads the active events it shows
    /// the user, so the copied set is a function of the payload and not of the base.
    CloneScenario {
        /// The scenario being cloned.
        source_id: Uuid,
        /// The clone's caller-minted id.
        new_id: Uuid,
        /// The clone's name, 1 to 100 characters after trimming.
        name: String,
        /// The source's events to copy, strictly ascending.
        event_ids: Vec<Uuid>,
    },
    /// Delete a scenario by tombstone (personal-cfo-5ymg8.4; ADR 0074 Addendum H): its events stay
    /// where they are and are ignored while it is deleted.
    DeleteScenario {
        /// The scenario.
        id: Uuid,
    },
    /// Reinstate a deleted scenario with its events and prior status (personal-cfo-5ymg8.4).
    ReinstateScenario {
        /// The scenario.
        id: Uuid,
    },
}

impl WriteCommand {
    fn kind(&self) -> &'static str {
        match self {
            WriteCommand::CreateAccount { .. } => "create_account",
            WriteCommand::UpdateAccount { .. } => "update_account",
            WriteCommand::ArchiveAccount(_) => "archive_account",
            WriteCommand::ReinstateAccount(_) => "reinstate_account",
            WriteCommand::SetAccountSubtype { .. } => "set_account_subtype",
            WriteCommand::SetAccountNote { .. } => "set_account_note",
            WriteCommand::SetAccountLink { .. } => "set_account_link",
            WriteCommand::SetDebtTerms { .. } => "set_debt_terms",
            WriteCommand::SetCardStatementBalance { .. } => "set_card_statement_balance",
            WriteCommand::RecordTransaction { .. } => "record_transaction",
            WriteCommand::ConfirmObligationEarly { .. } => "confirm_obligation_early",
            WriteCommand::UnconfirmObligation { .. } => "unconfirm_obligation",
            WriteCommand::ConvertUnexplainedToTransaction { .. } => {
                "convert_unexplained_to_transaction"
            }
            WriteCommand::Transfer { .. } => "transfer",
            WriteCommand::CreateRecurringTransfer { .. } => "create_recurring_transfer",
            WriteCommand::DeleteRecurringTransfer(_) => "delete_recurring_transfer",
            WriteCommand::ReinstateRecurringTransfer(_) => "reinstate_recurring_transfer",
            WriteCommand::CreateIncomeSource { .. } => "create_income_source",
            WriteCommand::UpdateIncomeSource { .. } => "update_income_source",
            WriteCommand::DeleteIncomeSource(_) => "delete_income_source",
            WriteCommand::ReinstateIncomeSource(_) => "reinstate_income_source",
            WriteCommand::ArchiveIncomeSource(_) => "archive_income_source",
            WriteCommand::RestoreIncomeSource(_) => "restore_income_source",
            WriteCommand::CreateRecurringBill { .. } => "create_recurring_bill",
            WriteCommand::SetBillAutopay { .. } => "set_bill_autopay",
            WriteCommand::UpdateRecurringBill { .. } => "update_recurring_bill",
            WriteCommand::DeleteRecurringBill { .. } => "delete_recurring_bill",
            WriteCommand::ReinstateRecurringBill { .. } => "reinstate_recurring_bill",
            WriteCommand::ArchiveRecurringBill(_) => "archive_recurring_bill",
            WriteCommand::LinkBillToLoan { .. } => "link_bill_to_loan",
            WriteCommand::UnlinkBillFromLoan { .. } => "unlink_bill_from_loan",
            WriteCommand::SetBillNotLoanPayment { .. } => "set_bill_not_loan_payment",
            WriteCommand::CreateConnectorConnection { .. } => "create_connector_connection",
            WriteCommand::UpsertConnectorLink { .. } => "upsert_connector_link",
            WriteCommand::SetConnectorLinkAccount { .. } => "set_connector_link_account",
            WriteCommand::DeleteConnectorConnection { .. } => "delete_connector_connection",
            WriteCommand::RestoreRecurringBill(_) => "restore_recurring_bill",
            WriteCommand::CreateSourceBatch { .. } => "create_source_batch",
            WriteCommand::AttachSourceRecord { .. } => "attach_source_record",
            WriteCommand::UpdateBatchState { .. } => "update_batch_state",
            WriteCommand::CommitStaged { .. } => "commit_staged",
            WriteCommand::SkipStaged { .. } => "skip_staged",
            WriteCommand::CommitImportedTransaction { .. } => "commit_imported_transaction",
            WriteCommand::SnoozeInboxItem { .. } => "snooze_inbox_item",
            WriteCommand::DismissInboxItem { .. } => "dismiss_inbox_item",
            WriteCommand::DismissRecurringSuggestion { .. } => "dismiss_recurring_suggestion",
            WriteCommand::CreateCategory { .. } => "create_category",
            WriteCommand::UpdateCategory { .. } => "update_category",
            WriteCommand::MoveCategory { .. } => "move_category",
            WriteCommand::SetHouseholdTimezone { .. } => "set_household_timezone",
            WriteCommand::RecordBalanceAssertion { .. } => "record_balance_assertion",
            WriteCommand::RecordConnectorBalance { .. } => "record_connector_balance",
            WriteCommand::SetHouseholdName { .. } => "set_household_name",
            WriteCommand::AddHouseholdMember { .. } => "add_household_member",
            WriteCommand::RenameHouseholdMember { .. } => "rename_household_member",
            WriteCommand::TransferPrimary { .. } => "transfer_primary",
            WriteCommand::RemoveHouseholdMember { .. } => "remove_household_member",
            WriteCommand::RestoreHouseholdMember { .. } => "restore_household_member",
            WriteCommand::SetMemberProfile { .. } => "set_member_profile",
            WriteCommand::RecordAssumptionEvent { .. } => "record_assumption_event",
            WriteCommand::SupersedeAssumptionEvent { .. } => "supersede_assumption_event",
            WriteCommand::ClearAssumptionEvent { .. } => "clear_assumption_event",
            WriteCommand::CreateScenario { .. } => "create_scenario",
            WriteCommand::SetScenarioStatus { .. } => "set_scenario_status",
            WriteCommand::RenameScenario { .. } => "rename_scenario",
            WriteCommand::SetScenarioExpiry { .. } => "set_scenario_expiry",
            WriteCommand::CloneScenario { .. } => "clone_scenario",
            WriteCommand::DeleteScenario { .. } => "delete_scenario",
            WriteCommand::ReinstateScenario { .. } => "reinstate_scenario",
            WriteCommand::ArchiveCategory(_) => "archive_category",
            WriteCommand::ReinstateCategory(_) => "reinstate_category",
            WriteCommand::RecategorizeTransaction { .. } => "recategorize_transaction",
            WriteCommand::VoidTransaction { .. } => "void_transaction",
            WriteCommand::MarkReviewed { .. } => "mark_reviewed",
            WriteCommand::ApplyScenario { .. } => "apply_scenario",
            WriteCommand::RevertScenarioApply { .. } => "revert_scenario_apply",
            WriteCommand::RevertScenarioApplyConfirmed { .. } => "revert_scenario_apply_confirmed",
            WriteCommand::CreateTag { .. } => "create_tag",
            WriteCommand::SetTags { .. } => "set_tags",
            WriteCommand::SetNote { .. } => "set_note",
            WriteCommand::SetSplits { .. } => "set_splits",
            WriteCommand::MintMerchantAnchors { .. } => "mint_merchant_anchors",
            WriteCommand::ApplyMerchantMemory { .. } => "apply_merchant_memory",
            WriteCommand::SetUserSetting { .. } => "set_user_setting",
            WriteCommand::RaiseRestoreQuestion { .. } => "raise_restore_question",
            WriteCommand::ConfirmRestore { .. } => "confirm_restore",
            WriteCommand::DismissRestore { .. } => "dismiss_restore",
            WriteCommand::ClaimImportAnyway { .. } => "claim_import_anyway",
            WriteCommand::RepointImportIdentities { .. } => "repoint_import_identities",
            WriteCommand::CreateAttachment { .. } => "create_attachment",
            WriteCommand::LinkAttachment { .. } => "link_attachment",
            WriteCommand::UnlinkAttachment { .. } => "unlink_attachment",
        }
    }
}

/// The result of a dispatched command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The command was applied; carries its op-log sequence number.
    Applied {
        /// Monotonic op-log sequence number.
        op_seq: i64,
    },
    /// A command with this `idempotency_key` was already applied; no new rows
    /// were written. Carries the original op-log sequence number.
    Replayed {
        /// Op-log sequence number of the original application.
        op_seq: i64,
    },
}

/// A read-model row for a user account, rebuildable from canonical tables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountView {
    /// The account id.
    pub id: AccountId,
    /// Display name.
    pub name: String,
    /// Cashflow-role storage token.
    pub cashflow_role: String,
    /// Optional finer-subtype storage token (ADR 0028); `None` when unspecified.
    pub subtype: Option<String>,
    /// Whether the account is active (not archived).
    pub active: bool,
    /// Balance, summed from the account's ledger postings (canonical).
    pub balance: Money,
    /// Free-text note (ADR 0044); `None` when unset.
    pub notes: Option<String>,
    /// The real-asset -> financing-liability link stored on THIS row (ADR 0044 §5).
    /// Only ever set on a real-asset account (it points at its mortgage/auto-loan);
    /// `None` otherwise. Display-only — net-worth math is unaffected.
    pub linked_account_id: Option<AccountId>,
    /// The display name of this account's link partner (ADR 0044 §5), resolved for
    /// BOTH sides: for a real asset it's the liability it points at; for a liability
    /// it's the asset that points at it (reverse lookup). `None` when unlinked.
    pub linked_account_name: Option<String>,
}

/// Type-based cash-tier rollups (ADR 0028): liquid balances bucketed into
/// spendable vs reserve, plus their net. Single-currency like the forecast
/// (`personal-cfo-4n3x`). Derived on read from account subtype + assertion-anchored
/// balances; nothing is persisted. Consumed by the per-account/group forecast
/// (`personal-cfo-l8oh`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CashTiers {
    /// Spendable now: checking + cash + any unclassified liquid account.
    pub spendable: Money,
    /// Set aside: savings + money market.
    pub reserve: Money,
    /// Net cash = spendable + reserve = every liquid account.
    pub net: Money,
}

/// A recent transaction as seen from one user account (personal-cfo-idsd). Read
/// directly from the canonical ledger (always fresh), one row per user-account
/// posting; the signed amount is from that account's perspective.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransactionRow {
    /// The ledger transaction id.
    pub transaction_id: TransactionId,
    /// The user account the money moved against.
    pub account_id: AccountId,
    /// The account's display name (denormalized for the list).
    pub account_name: String,
    /// The far side of a two-account movement (personal-cfo-4d8.27.8.1): a transfer's
    /// other account. `None` for an ordinary income/expense, which touches one user
    /// account and a system counter-account. Read with `amount`'s sign to render a
    /// direction — negative means money left `account_name` FOR this one.
    pub counter_account_id: Option<AccountId>,
    pub counter_account_name: Option<String>,
    /// When the transaction occurred — the POSTED date (primary, ADR 0045).
    pub occurred_at: DateTime<Utc>,
    /// The secondary transaction / authorization date an import carried, when distinct
    /// from the posted date (ADR 0045, personal-cfo-4d8.24.1); `None` otherwise.
    pub transaction_date: Option<NaiveDate>,
    /// The account's balance immediately after this transaction, over the **full ledger**
    /// (personal-cfo-ttuy).
    ///
    /// `None` when the caller did not ask for it — see [`TransactionPageQuery::with_balances`].
    /// Deliberately not derivable from the page: filtering the list must never change what
    /// an account held at a moment, so this is a cumulative sum at the transaction's
    /// position in the whole ledger, not a running total over the returned rows.
    pub balance_after_minor: Option<i64>,
    /// Signed amount: positive is money in, negative is money out.
    pub amount: Money,
    /// Free-text detail (personal-cfo-byxe): an import's original description, or a
    /// user memo. `None` for a bare transaction.
    pub memo: Option<String>,
    /// The merchant / payee (normalized), when known. `None` for a bare transaction.
    pub counterparty: Option<String>,
    /// The assigned category (ADR 0030, personal-cfo-bac), or `None` if
    /// uncategorized. The frontend resolves the display name from the taxonomy.
    pub category_id: Option<CategoryId>,
    /// Whether the user has reviewed this transaction (ADR 0032, personal-cfo-4d8.7).
    /// Defaults by source: imported = unreviewed, manual = reviewed.
    pub reviewed: bool,
    /// The user's free-text note (ADR 0033, personal-cfo-hmt), or `None`.
    pub note: Option<String>,
    /// The assigned tag ids (ADR 0033, personal-cfo-2ryf); empty when untagged.
    pub tag_ids: Vec<TagId>,
    /// Number of split lines (ADR 0034); `0` when the transaction is not split. Lets the
    /// list show an expand affordance without fetching the lines.
    pub split_count: i64,
    /// How the category was assigned (ADR 0030 merchant-memory addendum, personal-cfo-5n4.1):
    /// one of `user` / `rule` / `model` / `import_alias`, or `None` when uncategorized. Drives
    /// the row's provenance badge ("you" vs. auto-categorized) so learned tags are visible.
    pub category_source: Option<String>,
    /// The categorizer's confidence in basis points (0..=10000), or `None` when uncategorized.
    /// For `rule` rows this is the merchant-memory agreement ratio.
    pub category_confidence_bps: Option<i64>,
}

/// A recurring net-pay income source (personal-cfo-le79), with its next pay date
/// computed from the schedule at read time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomeSourceView {
    /// The income source id.
    pub id: IncomeSourceId,
    /// Display name (e.g. the employer).
    pub name: String,
    /// Net (take-home) pay per occurrence.
    pub net_amount: Money,
    /// Pay cadence.
    pub frequency: Frequency,
    /// The schedule anchor date.
    pub anchor: NaiveDate,
    /// Optional deposit account id.
    pub deposit_account_id: Option<AccountId>,
    /// The deposit account's name, if one is linked.
    pub deposit_account_name: Option<String>,
    /// The next pay date on or after today, if representable.
    pub next_pay_date: Option<NaiveDate>,
    /// Whether the source is active (archived sources are excluded from the
    /// forecast). personal-cfo-tch0.
    pub active: bool,
    /// When the source was created (RFC 3339).
    pub created_at: String,
    /// When the source was archived (RFC 3339), if it is archived.
    pub archived_at: Option<String>,
}

/// The household liquid-cash comfort band (ADR 0018 addendum 915.1, personal-cfo-3v6d): the
/// target range projected cash should sit within, in the reporting currency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComfortBand {
    /// The currency both edges are in.
    pub currency: Currency,
    /// The lower edge — the shipped minimum-cash floor (default `0`).
    pub lower: Money,
    /// The upper edge — excess above it the user may choose to deploy. `None` until set.
    pub upper: Option<Money>,
}

/// A contributing category in a band drift (personal-cfo-5ie.8), enriched with its display name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriftFactorView {
    /// The category id (UUID string).
    pub category_id: String,
    /// The category's display name.
    pub category_name: String,
    /// The category's recent monthly spend.
    pub recent_monthly: Money,
    /// How much that is up versus the preceding window (positive).
    pub delta: Money,
}

/// The descriptive comfort-band drift signal for the UI (personal-cfo-5ie.8, ADR 0018 §915.1): why
/// the projection is set to cross below the band, with the rising-spend categories that attribute
/// it. Facts only — the descriptive copy that renders it lives in the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BandDriftView {
    /// The first far-horizon day the projection closes below the lower edge.
    pub crossing_date: NaiveDate,
    /// How far below the edge the projection reaches at its worst.
    pub magnitude: Money,
    /// The rising-spend categories, largest rise first.
    pub factors: Vec<DriftFactorView>,
}

/// A manual recurring bill (personal-cfo-esmy): a `recurring_event` joined to its
/// `bill_contract`, with the next due date computed from the schedule at read
/// time (the same way income computes its next pay date).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecurringBillView {
    /// The recurring event id.
    pub id: RecurringEventId,
    /// Display name (e.g. the merchant).
    pub name: String,
    /// Bill-contract type token (e.g. `subscription`).
    pub bill_type: String,
    /// Expected outflow per occurrence.
    pub amount: Money,
    /// Pay cadence.
    pub frequency: Frequency,
    /// The schedule anchor (a known due date).
    pub anchor: NaiveDate,
    /// Optional autopay account id.
    pub autopay_account_id: Option<AccountId>,
    /// The autopay account's name, if one is linked.
    pub autopay_account_name: Option<String>,
    /// Whether the bill is marked autopay (ADR 0041, personal-cfo-mc7f). Legacy bills read `false`.
    pub autopay_enabled: bool,
    /// The next due date on or after today, if representable.
    pub next_due_date: Option<NaiveDate>,
    /// Optional free-text description.
    pub description: Option<String>,
    /// Whether the bill is active (archived bills are excluded from the forecast).
    pub active: bool,
    /// When the bill was created (RFC 3339).
    pub created_at: String,
    /// When the bill was archived (RFC 3339), if it is archived.
    pub archived_at: Option<String>,
    /// The bill's category, set when promoting (personal-cfo-4d8.24.5); `None` if
    /// uncategorized. The frontend resolves the display name from the taxonomy.
    pub category_id: Option<CategoryId>,
    /// The bill's tags (personal-cfo-4d8.24.5.1); empty when untagged.
    pub tag_ids: Vec<TagId>,
    /// The loan this bill is linked to as its payment, with how the link stands
    /// (personal-cfo-6wk.22); `None` when not linked.
    pub loan_link: Option<BillLoanLinkView>,
    /// The loan the user said this bill is NOT the payment of (personal-cfo-6wk.22), so the
    /// answer can be shown and cleared from the bill's detail; `None` when unanswered.
    pub not_loan_payment: Option<BillNotLoanPaymentView>,
}

/// A bill's link to the loan it pays, and whether the forecast is counting the obligation once
/// (personal-cfo-6wk.22; ADR 0035 addendum 2026-10-25).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BillLoanLinkView {
    /// The loan account the bill is linked to.
    pub loan_account_id: AccountId,
    /// That loan's name.
    pub loan_name: String,
    /// The loan's own payment is currently carried by this bill (one outflow, the observed debit).
    pub in_force: bool,
    /// The bill no longer repeats like the loan's payment, so BOTH now count.
    pub cadence_changed: bool,
    /// The bill is below 95% of the loan's scheduled payment (the link stays; the user is warned).
    pub below_scheduled: bool,
    /// The payment the forecast derives for the loan, when it projects a recurring one.
    pub scheduled_payment: Option<Money>,
    /// The part of the bill beyond the loan's scheduled payment (escrow, fees, extra principal),
    /// when the link is in force and the bill is larger.
    pub other: Option<Money>,
}

/// The loan the user said a bill is NOT the payment of (personal-cfo-6wk.22).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BillNotLoanPaymentView {
    /// The loan account.
    pub loan_account_id: AccountId,
    /// That loan's name.
    pub loan_name: String,
}

/// A recurring account-to-account transfer (ADR 0026 §14, personal-cfo-npoe), with
/// its next occurrence computed from the schedule at read time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecurringTransferView {
    /// The recurring transfer id.
    pub id: RecurringTransferId,
    /// The account money moves out of.
    pub source_account_id: AccountId,
    /// The source account's display name.
    pub source_account_name: String,
    /// The account money moves into.
    pub dest_account_id: AccountId,
    /// The destination account's display name.
    pub dest_account_name: String,
    /// The amount moved each occurrence.
    pub amount: Money,
    /// Transfer cadence.
    pub frequency: Frequency,
    /// The schedule anchor (a known occurrence date).
    pub anchor: NaiveDate,
    /// The next occurrence on or after today, if representable.
    pub next_date: Option<NaiveDate>,
    /// When the recurring transfer was created (RFC 3339).
    pub created_at: String,
}

/// Vault-level identity and configuration (plan §9.2, personal-cfo-2lm).
///
/// The KDF fields hold the Argon2id parameters used to derive the vault key.
/// In a freshly created vault these are placeholder defaults; the vault module
/// (`personal-cfo-vhv`) writes the real values at vault creation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultMetadata {
    /// Stable identity of this vault (UUIDv7).
    pub vault_id: Uuid,
    /// The schema version the vault was last written at.
    pub schema_version: i64,
    /// The on-disk crypto envelope version (ADR 0002).
    pub envelope_version: i64,
    /// KDF algorithm token (e.g. `"argon2id"`).
    pub kdf_algorithm: String,
    /// Argon2id memory cost in KiB.
    pub kdf_memory_kib: i64,
    /// Argon2id time cost (iterations).
    pub kdf_time_cost: i64,
    /// Argon2id parallelism (lanes).
    pub kdf_parallelism: i64,
    /// IANA household timezone (consumed by `personal-cfo-rr0`).
    pub household_timezone: String,
    /// Optional pointer to the encrypted attachment manifest.
    pub manifest_pointer: Option<String>,
}

/// What the startup self-test observed.
#[derive(Debug, Clone)]
pub struct SelfTestReport {
    /// Effective journal mode (must be `wal`).
    pub journal_mode: String,
    /// Effective busy timeout in milliseconds.
    pub busy_timeout_ms: i64,
    /// Effective WAL size limit in bytes.
    pub journal_size_limit: i64,
}

/// The result of [`DbWorker::integrity_check_with_raw_key`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntegrityOutcome {
    /// `PRAGMA integrity_check` reported `ok`.
    Intact,
    /// It reported problems; the count is capped at 100 by the pragma's own limit.
    Damaged {
        /// How many problems were reported.
        problems: usize,
    },
    /// The key does not open the file. This is not corruption.
    WrongKey,
}

/// Errors from the db-worker.
#[derive(Debug, Error)]
pub enum DbError {
    /// SQLCipher did not finish starting up within the wait in `ensure_cipher_ready`
    /// (personal-cfo-g3m.20), so no connection was keyed.
    #[error("the encryption library did not finish starting up")]
    CipherUnavailable,
    /// A `-wal` file beside the database was written with a page size this app never uses
    /// (personal-cfo-5vto5, RUSTSEC-2026-0459). Nothing was opened and the file was not touched: a real
    /// log can hold committed work that has not been checkpointed yet. The sizes are all that is
    /// reported (no path crosses the boundary).
    #[error(
        "DohFlow did not open the vault. The write-ahead log reports a page size of \
         {found_page_size} bytes, but the vault requires {expected_page_size} bytes per page. \
         Neither file was changed or deleted."
    )]
    WalHeaderMismatch {
        /// The page size the file's header names.
        found_page_size: u32,
        /// The page size every vault uses.
        expected_page_size: u32,
    },
    /// The write-ahead log could not be fully truncated because a reader still holds the
    /// database open (`wal_checkpoint(TRUNCATE)` reported busy).
    #[error("the write-ahead log could not be fully checkpointed: a reader is still open")]
    CheckpointBusy,
    /// A required metadata field was empty.
    #[error("missing required command metadata: {0}")]
    MissingMetadata(&'static str),
    /// The idempotency key is not a canonical hyphenated UUID version 4. Every key
    /// that can enter a Sync envelope is a CSPRNG UUIDv4 (ADR 0077, C.5).
    #[error("the idempotency key must be a canonical UUID version 4")]
    InvalidIdempotencyKey,
    /// Another process already owns the unlocked-vault runner.
    #[error("vault is already unlocked by another process")]
    VaultInUse,
    /// A newer build has written a schema marker this build cannot interpret.
    #[error("vault schema {observed} is newer than supported schema {supported}")]
    NewerSchema {
        /// Observed schema marker; safe to expose without vault contents.
        observed: i64,
        /// Highest schema this build knows.
        supported: i64,
    },
    /// An existing vault does not match a proven supported migration layout.
    #[error("existing vault schema is unsupported or incomplete")]
    UnsupportedSchema,
    /// A migration refused to run because Sync is armed on this vault (a `sync_base` or a
    /// `sync_genesis` row exists): it writes class-1 rows outside a command, which no other device
    /// would receive (ADR 0074 Addendum J item 7). The migration rolled back and the vault is at its
    /// previous schema.
    #[error("migration {version} is refused: {case}, so this vault cannot take a migration that writes shared rows outside a command")]
    MigrationRefusedSyncArmed {
        /// The migration that refused.
        version: i64,
        /// What armed the vault.
        case: &'static str,
    },
    /// A batch that has committed rows was asked to be discarded: its committed decision and its
    /// provenance links name the batch, so discarding it would leave them dangling.
    #[error("a batch with committed rows cannot be discarded")]
    BatchHasCommittedRows,
    /// Evidence needed for a local import write is missing or inconsistent (D.3).
    #[error("private import history needs recovery")]
    PrivateImportHistory,
    /// The local writer supplied an unsupported input kind or omitted its outcome.
    #[error("private import bookkeeping failed")]
    PrivateImportInvariant,
    /// A finished or failed import cannot acquire more inputs.
    #[error("private import input is closed")]
    PrivateImportClosed,
    /// A retired local incarnation cannot acquire any more members.
    #[error("private import has been retired")]
    PrivateImportRetired,
    /// The worker is not in a state that accepts writes.
    #[error("worker unavailable for writes: {0:?}")]
    WorkerUnavailable(WorkerState),
    /// A panic occurred mid-write; the transaction rolled back and the worker is
    /// marked for recovery.
    #[error("writer panicked; transaction rolled back and worker marked for recovery")]
    WriterPanicked,
    /// The startup self-test found a misconfigured connection.
    #[error("startup self-test failed: {0}")]
    SelfTestFailed(String),
    /// A command was structurally invalid (e.g. unbalanced opening posting,
    /// unknown currency, missing system account).
    #[error("invalid command: {0}")]
    InvalidCommand(String),
    /// A command rejected DETERMINISTICALLY (personal-cfo-g3m.26): a pure function of the
    /// payload, the metadata and the class-1 base state, raised only by audited validators
    /// through [`DbError::reject`]. A Sync replica that meets one stops at the command's
    /// position and a void can name it; no other error variant ever does.
    #[error("invalid command: {message}")]
    #[non_exhaustive]
    Rejected {
        /// The stable registry code.
        code: RejectCode,
        /// The text for the person; not part of the verdict.
        message: String,
        /// Where in the source the rejection was raised (the call of [`DbError::reject`]); the
        /// behavioral proof requires every listed site to be reached by a scenario. Not part of
        /// the verdict.
        site: &'static std::panic::Location<'static>,
    },
    /// A rebase queued this command for the person's decision (personal-cfo-bxsbz.4, ADR 0074
    /// decision 2): it was not applied, and an ordinary retry of it neither applies it nor
    /// succeeds as a no-op. It is resolved by the choice the person makes, emitted as a new
    /// command; the queued one stays as audit evidence.
    #[error("this change is waiting for your decision after a sync")]
    QueuedForDisposition {
        /// The queued command.
        command_id: Uuid,
    },
    /// At most one bill is linked to a loan (personal-cfo-6wk.22): linking a second is refused
    /// and names the first so the user can unlink it. The Display text is fixed (bill names are
    /// user data and stay out of logs); the fields carry the name for the interface.
    #[error("this loan already has a linked bill")]
    LoanAlreadyLinked {
        /// The bill that already carries the link.
        bill_id: Uuid,
        /// That bill's display name.
        bill_name: String,
    },
    /// An underlying SQLite/SQLCipher error.
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    /// Blob filesystem I/O failed (attachment store, ADR 0023). The message is
    /// deliberately generic — it never embeds plaintext or key material (§6.6).
    #[error("attachment blob I/O failed")]
    Io(#[from] std::io::Error),
    /// Attachment cryptography failed (wrap/unwrap/encrypt/decrypt). Generic
    /// message — never embeds key bytes (§6.6).
    #[error("attachment cryptography failed")]
    Crypto(#[from] vault_crypto::VaultCryptoError),
    /// An operation needs the raw DEK, but the worker was opened in passphrase
    /// mode. Attachments require a raw-key vault (ADR 0002 / ADR 0023).
    #[error("operation requires an unlocked raw vault key")]
    KeyUnavailable,
    /// The referenced attachment id does not exist.
    #[error("attachment not found")]
    AttachmentNotFound,
    /// A `CreateAttachment` has nothing to create the row from: this device holds no staged crypto
    /// fields for the attachment (a peer's bytes that have not been materialized yet, or a staging
    /// a crash left unrecorded) and no row. It is a failure of this device's local state, not a
    /// verdict on the command: a replica stops at the envelope and retries once the artifact
    /// arrives, and a rebase aborts and retries. It is never queued as a choice (vault-format.md C.9).
    #[error("the attachment's bytes have not arrived on this device yet")]
    ArtifactMissing,
    /// A key rotation was refused because Sync is being enabled on this vault: the genesis is
    /// persisted and not yet published, and a rotation re-addresses every attachment. Finish the
    /// enable (or let it end) first; nothing was changed.
    #[error("a key rotation cannot start while Sync is being enabled")]
    RekeyRefusedGenesisInFlight,
    /// A replicated table's primary key would exceed the 256-byte limit of the canonical row
    /// encoding (vault-format.md C.1.5). The key is rejected, never truncated. The message
    /// names the table only, not the key.
    #[error("a key for {table} exceeds the maximum replicated key width")]
    ReplicatedKeyTooLong {
        /// The table whose key was too wide.
        table: &'static str,
    },
    /// `set_device_setting` was given a key that is not a `device.*` key: a household preference
    /// (`user.*`) is class 1 and is set through `SetUserSetting` (ADR 0074 Decision 5).
    #[error("only device.* settings are written directly; a household setting goes through SetUserSetting")]
    SettingScope,
}

impl DbError {
    /// A deterministic rejection. The only constructor of [`DbError::Rejected`] in this crate and
    /// crate-private on purpose: a ratchet test (`deterministic_sites.toml`) lists the modules that
    /// may call it, and another crate must not mint a verdict.
    #[must_use]
    #[track_caller]
    pub(crate) fn reject(code: RejectCode, message: impl Into<String>) -> Self {
        DbError::Rejected {
            code,
            message: message.into(),
            site: std::panic::Location::caller(),
        }
    }

    /// The apply-failure code Sync records, when this error is a deterministic rejection and
    /// `None` for everything else (transient errors, unclassified `InvalidCommand`, SQLite errors).
    #[must_use]
    pub fn apply_failure_code(&self) -> Option<sync_core::status::ApplyFailureCode> {
        match self {
            DbError::Rejected { code, .. } => Some(code.apply_failure_code()),
            _ => None,
        }
    }
}

impl From<core_ids::DerivedIdError> for DbError {
    /// A derived-id failure is a function of the payload (the 4,096th mint of one command, an
    /// invalid tag): it is raised before the row it would name is written.
    fn from(error: core_ids::DerivedIdError) -> Self {
        DbError::InvalidCommand(error.to_string())
    }
}

impl From<MoneyError> for DbError {
    fn from(error: MoneyError) -> Self {
        DbError::InvalidCommand(error.to_string())
    }
}

#[derive(Clone, Copy)]
enum Fault {
    None,
    #[cfg_attr(not(test), allow(dead_code))]
    PanicAt(FaultPoint),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FaultPoint {
    AfterMutation,
    AfterOpLog,
}

impl Fault {
    fn maybe_panic(self, point: FaultPoint) {
        if let Fault::PanicAt(p) = self {
            if p == point {
                panic!("injected fault at {point:?}");
            }
        }
    }
}

struct Inner {
    /// One-shot interleave for this worker, invoked only after staging releases the lock.
    #[cfg(test)]
    after_sync_staging: Option<fn(&DbWorker, Uuid)>,
    conn: Connection,
    state: WorkerState,
    /// Monotonic hybrid-logical-clock counter (sync-readiness, §9.1.2).
    last_hlc: i64,
    /// The write set of the last command this writer applied (vault-format.md C.4). The
    /// operation-log write that stores it is a later part of personal-cfo-t2s4b.
    last_write_set: Option<write_set::WriteSet>,
    /// How the NEXT command is applied by a rebase (personal-cfo-bxsbz.4); set and taken inside one
    /// hold of the writer lock by [`rebase`], and `None` for every ordinary command.
    rebase: Option<rebase::StepContext>,
}

impl Inner {
    /// Next monotonic HLC value: never less than wall-clock millis, always
    /// strictly increasing within the process.
    fn next_hlc(&mut self) -> i64 {
        let wall = Utc::now().timestamp_millis();
        self.last_hlc = (self.last_hlc + 1).max(wall);
        self.last_hlc
    }
}

/// How the SQLCipher connection is keyed. `Passphrase` is SQLCipher's own
/// KDF path (used by tests and any passphrase-mode vault); `Raw` feeds a
/// pre-derived 256-bit key (the DEK from `personal-cfo-vhv`) directly. Both
/// forms are held in zeroizing storage so the key is scrubbed when the worker
/// is dropped (lock zeroizes the DEK, ADR 0002).
enum KeyMaterial {
    Passphrase(Zeroizing<String>),
    /// Shared so a rebase's scratch vault (personal-cfo-bxsbz.4) is keyed with the same DEK
    /// without copying the key bytes; the key is scrubbed when the last holder drops.
    Raw(std::sync::Arc<Dek>),
}

/// How [`DbWorker::bootstrap_with`] treats the vault it opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenMode {
    /// An ordinary open or creation: a new vault is seeded, and the base image is reconciled.
    Normal,
    /// A rebase's scratch vault: a copy of the base image, which has no base image of its own.
    Scratch,
    /// A replica being born from a snapshot: its rows are installed, so nothing is seeded.
    Replica,
}

/// Where the rows of a parsed file land.
pub enum FileImportTarget<'a> {
    /// Every row goes to one account.
    Single(Uuid),
    /// Unmapped source labels are counted and left unstaged.
    Routed(&'a std::collections::BTreeMap<String, Uuid>),
}

/// The database worker. Cheap to share across threads behind an `Arc`.
pub struct DbWorker {
    inner: Mutex<Inner>,
    /// Serializes scheduler sweeps made through this worker. The advisory file
    /// lock below prevents a second process; this gate prevents two unlock
    /// callbacks in the same process from recovering/claiming concurrently.
    runner_gate: Mutex<()>,
    /// Serializes base image captures (personal-cfo-bxsbz.3): one at a time owns the temp file.
    base_gate: Mutex<()>,
    /// Serializes cutover exports (personal-cfo-1cltt.6): one at a time owns the scratch vault, and a
    /// key rotation takes the gate to remove a scratch before it re-encrypts the Sync images.
    cutover_gate: Mutex<()>,
    path: PathBuf,
    key: KeyMaterial,
    /// Held for the worker's lifetime so the OS releases vault ownership on a
    /// clean lock, process exit, or crash. The lock file's contents are unused.
    _runner_lock: File,
    /// Stable per-vault node identity (UUIDv7) stamped on every op-log row
    /// (§9.1.2; stored as a BLOB per ADR 0011).
    node_id: Uuid,
    /// Schema version stamped on every op-log row (§9.1.2).
    schema_version: i64,
    /// Names this open of the vault, so that a verified epoch map does not outlive it.
    session: Uuid,
}

impl DbWorker {
    /// Open (or create) the encrypted vault at `path`, configure it, bootstrap
    /// the schema, and run the startup self-test.
    ///
    /// # Errors
    /// Returns [`DbError`] if the connection cannot be opened/keyed/configured,
    /// the schema cannot be created, the self-test fails, or another process
    /// already has this vault unlocked.
    pub fn open(path: impl AsRef<Path>, key: &str) -> Result<Self, DbError> {
        let path = path.as_ref().to_path_buf();
        let runner_lock = acquire_runner_lock(&path)?;
        let conn = if path.try_exists()? {
            open_existing_keyed(&path, key)?
        } else {
            open_keyed(&path, key)?
        };
        Self::bootstrap(
            path,
            conn,
            KeyMaterial::Passphrase(Zeroizing::new(key.to_owned())),
            runner_lock,
        )
    }

    /// Open (or create) the encrypted vault at `path`, keyed directly from the
    /// 256-bit `dek` — the raw SQLCipher key that `vault-crypto` unwraps from
    /// the envelope (`personal-cfo-vhv`). This is the production vault path; the
    /// passphrase [`open`](Self::open) is for tests and passphrase-mode vaults.
    ///
    /// The `dek` is moved into the worker and zeroized when the worker is
    /// dropped, so locking the vault (dropping the worker) scrubs the key
    /// (ADR 0002).
    ///
    /// # Errors
    /// Returns [`DbError`] if the connection cannot be opened/keyed/configured,
    /// the schema cannot be created, the self-test fails, or another process
    /// already has this vault unlocked.
    pub fn open_with_raw_key(path: impl AsRef<Path>, dek: Dek) -> Result<Self, DbError> {
        let path = path.as_ref().to_path_buf();
        let runner_lock = acquire_runner_lock(&path)?;
        let conn = if path.try_exists()? {
            open_existing_keyed_raw(&path, &dek)?
        } else {
            open_keyed_raw(&path, &dek)?
        };
        Self::bootstrap(
            path,
            conn,
            KeyMaterial::Raw(std::sync::Arc::new(dek)),
            runner_lock,
        )
    }

    /// Open an existing envelope-backed vault. Unlike creation, a missing DB
    /// must never be silently initialized during unlock.
    ///
    /// # Errors
    /// Returns [`DbError::NewerSchema`] for a newer version marker,
    /// [`DbError::UnsupportedSchema`] for an unverified/missing layout, or the
    /// normal keying, filesystem and exclusive-owner errors.
    pub fn open_existing_with_raw_key(path: impl AsRef<Path>, dek: Dek) -> Result<Self, DbError> {
        let lease = VaultLease::acquire(path.as_ref())?;
        Self::open_existing_with_raw_key_leased(lease.path.clone(), dek, lease)
    }

    /// [`DbWorker::open_existing_with_raw_key`] for a caller that already holds the vault's
    /// [`VaultLease`]: the worker takes over that lock rather than locking again, so the lock is
    /// never released between the caller's file work and the worker's first open. A lease for a
    /// different vault is refused.
    ///
    /// # Errors
    /// [`DbError::Io`] (invalid input) if the lease is for another vault path, otherwise as
    /// [`DbWorker::open_existing_with_raw_key`] (the exclusive-owner error cannot occur).
    pub fn open_existing_with_raw_key_leased(
        path: impl AsRef<Path>,
        dek: Dek,
        lease: VaultLease,
    ) -> Result<Self, DbError> {
        let path = path.as_ref().to_path_buf();
        if lease.path != path {
            // A caller bug, not a rejected command: it stays out of the command-rejection ledger.
            return Err(DbError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "the lease is for a different vault",
            )));
        }
        let conn = open_existing_keyed_raw(&path, &dek)?;
        Self::bootstrap(
            path,
            conn,
            KeyMaterial::Raw(std::sync::Arc::new(dek)),
            lease.file,
        )
    }

    /// Close this worker (its connections, and its key is zeroized) and keep the vault's lock:
    /// the returned [`VaultLease`] is held until it is dropped or handed to a new worker. The
    /// steps that rename or remove vault files outside a running worker (key rotation's swap,
    /// delete, a rebase swap) run under it, so a second process never sees the vault unowned in
    /// between (personal-cfo-bxsbz.2).
    #[must_use]
    pub fn close_into_lease(self) -> VaultLease {
        let Self {
            inner,
            path,
            _runner_lock,
            ..
        } = self;
        // The connections close before the lock is released or handed on; the key (the rest of
        // `self`) is zeroized as it drops here.
        drop(inner);
        VaultLease {
            path,
            file: _runner_lock,
        }
    }

    /// A handle on this worker's vault key for a rebase swap, taken before
    /// [`DbWorker::close_into_lease`] so the swapped-in vault can be reopened without the password
    /// (personal-cfo-bxsbz.7). The key never leaves the process, shares the worker's zeroizing
    /// storage, and is scrubbed when the last holder (this worker, a scratch vault, the returned
    /// [`SwapKey`]) drops.
    ///
    /// # Errors
    /// [`DbError::KeyUnavailable`] for a passphrase-keyed worker (the swap is for DEK vaults).
    pub fn swap_key(&self) -> Result<SwapKey, DbError> {
        match &self.key {
            KeyMaterial::Raw(dek) => Ok(SwapKey(std::sync::Arc::clone(dek))),
            KeyMaterial::Passphrase(_) => Err(DbError::KeyUnavailable),
        }
    }

    /// Reopen the vault at `path` after a rebase swap, under the lease the swap held and with the
    /// key [`DbWorker::swap_key`] took. As
    /// [`DbWorker::open_existing_with_raw_key_leased`]: the lock is never released in between.
    ///
    /// # Errors
    /// As [`DbWorker::open_existing_with_raw_key_leased`].
    pub fn reopen_after_swap(
        path: impl AsRef<Path>,
        key: SwapKey,
        lease: VaultLease,
    ) -> Result<Self, DbError> {
        let path = path.as_ref().to_path_buf();
        if lease.path != path {
            return Err(DbError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "the lease is for a different vault",
            )));
        }
        let conn = open_existing_keyed_raw(&path, &key.0)?;
        Self::bootstrap(path, conn, KeyMaterial::Raw(key.0), lease.file)
    }

    /// Probe the SQLCipher database at `path` with `dek` without opening a worker, migrating
    /// or writing anything (it holds the runner lock only for the probe). A handle is keyed and the
    /// vault's `vault_id` is read: `Ok(None)` means SQLCipher answered "file is not a
    /// database", the signature of a wrong key; `Ok(Some(id))` means the key fits. Any other
    /// failure is an error. A caller holding a key from a platform keystore can therefore
    /// tell a key that no longer fits from a damaged or unsupported vault, and compare the
    /// vault's identity, before bootstrap writes anything, and a wrong key is never mistaken
    /// for corruption (personal-cfo-7ie.10).
    ///
    /// # Errors
    /// [`DbError::Sqlite`] for a failure other than a wrong key (including a vault with no
    /// `vault_metadata` row), [`DbError::Io`] if the file cannot be inspected.
    pub fn probe_raw_key(path: impl AsRef<Path>, dek: &Dek) -> Result<Option<Uuid>, DbError> {
        // The exclusive runner lock keeps another process from using the vault meanwhile. The
        // handle is opened read-write (and never written through) rather than read-only: a
        // vault is in WAL mode, and a read-only connection leaves `-wal` and `-shm` files
        // behind that only a read-write close removes. Holding the lock makes that close safe.
        let _runner_lock = acquire_runner_lock(path.as_ref())?;
        let conn = open_vault_connection(path.as_ref(), OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        key_raw(&conn, dek)?;
        match conn.query_row(
            "SELECT vault_id FROM vault_metadata WHERE singleton = 1",
            [],
            |row| row.get::<_, Uuid>(0),
        ) {
            Ok(id) => Ok(Some(id)),
            Err(rusqlite::Error::SqliteFailure(error, _))
                if error.code == rusqlite::ErrorCode::NotADatabase =>
            {
                Ok(None)
            }
            Err(error) => Err(DbError::Sqlite(error)),
        }
    }

    /// The vault's Sync `vault_id`, from `vault_metadata`.
    ///
    /// # Errors
    /// [`DbError::Sqlite`] if the singleton row cannot be read.
    pub fn vault_id(&self) -> Result<Uuid, DbError> {
        let guard = self.lock();
        Ok(guard.conn.query_row(
            "SELECT vault_id FROM vault_metadata WHERE singleton = 1",
            [],
            |row| row.get(0),
        )?)
    }

    /// Shared post-keying bootstrap: migrate, seed a NEW vault, self-test. Run
    /// before the worker is usable so no domain query ever touches a
    /// half-migrated vault (personal-cfo-wkn).
    ///
    /// The vault's seed rows (household, system ledger accounts, default categories, seed
    /// merchants) are written ONLY in the transaction that creates the `vault_metadata` row,
    /// together with that row, so a crash cannot leave a vault that is never seeded, and no
    /// later open writes a class-1 row (personal-cfo-32fmp.3; ADR 0074 Addendum G). A seed change
    /// after a vault exists ships as a migration, never as a new check on open.
    fn bootstrap(
        path: PathBuf,
        conn: Connection,
        key: KeyMaterial,
        runner_lock: File,
    ) -> Result<Self, DbError> {
        Self::bootstrap_with(path, conn, key, runner_lock, OpenMode::Normal)
    }

    /// [`DbWorker::bootstrap`] for a rebase's scratch vault (personal-cfo-bxsbz.4): a copy of the
    /// base image has no base image of its own, so the open does not reconcile one.
    fn bootstrap_scratch(
        path: PathBuf,
        conn: Connection,
        key: KeyMaterial,
        runner_lock: File,
    ) -> Result<Self, DbError> {
        Self::bootstrap_with(path, conn, key, runner_lock, OpenMode::Scratch)
    }

    /// [`DbWorker::bootstrap`] for the vault of a replica being born from a snapshot
    /// (`personal-cfo-1cltt.5`): the snapshot's rows, identity included, are already installed, so
    /// no seed is written, and a database with no identity is refused rather than given one.
    pub(crate) fn bootstrap_replica_vault(
        path: PathBuf,
        conn: Connection,
        key: KeyMaterial,
        runner_lock: File,
    ) -> Result<Self, DbError> {
        Self::bootstrap_with(path, conn, key, runner_lock, OpenMode::Replica)
    }

    fn bootstrap_with(
        path: PathBuf,
        mut conn: Connection,
        key: KeyMaterial,
        runner_lock: File,
        mode: OpenMode,
    ) -> Result<Self, DbError> {
        let reconcile_base = mode != OpenMode::Scratch;
        migrations::run_migrations(&mut conn)?;
        let node_id = ensure_node_id(&conn)?;
        if mode == OpenMode::Replica {
            let has_identity: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM vault_metadata WHERE singleton = 1)",
                [],
                |r| r.get(0),
            )?;
            if !has_identity {
                return Err(DbError::UnsupportedSchema);
            }
            advance_schema_stamp(&conn, migrations::CURRENT_VERSION)?;
        } else {
            create_vault_rows_if_new(&mut conn)?;
        }
        if mode != OpenMode::Scratch {
            private_import::bind_epoch(&conn)?;
        }
        // The write-set capture (vault-format.md C.1.5): temp triggers on the writer
        // connection, installed after the migrations and the seed writes so neither is captured.
        write_set::install(&conn)?;
        let last_hlc = current_max_hlc(&conn)?;
        let worker = Self {
            inner: Mutex::new(Inner {
                #[cfg(test)]
                after_sync_staging: None,
                conn,
                state: WorkerState::Healthy,
                last_hlc,
                last_write_set: None,
                rebase: None,
            }),
            runner_gate: Mutex::new(()),
            base_gate: Mutex::new(()),
            cutover_gate: Mutex::new(()),
            path,
            key,
            _runner_lock: runner_lock,
            node_id,
            schema_version: migrations::CURRENT_VERSION,
            session: Uuid::new_v4(),
        };
        worker.self_test()?;
        // A base image the vault cannot vouch for is recorded as lost (bxsbz.3). A failure here
        // never blocks the unlock: `base_image_status` re-checks the file on every read, so the
        // recorded state only has to catch up on a later open.
        if reconcile_base {
            let _ = worker.reconcile_base_image();
        }
        Ok(worker)
    }

    /// The write set of the last command this worker applied: the write-set hash and the
    /// `(table, primary_key)` of every replicated row it changed (vault-format.md C.4).
    #[must_use]
    pub fn last_write_set(&self) -> Option<write_set::WriteSet> {
        self.lock().last_write_set.clone()
    }

    /// The current writer health.
    #[must_use]
    pub fn state(&self) -> WorkerState {
        self.lock().state
    }

    /// Open a fresh read-only-style connection to the same vault. Reads through
    /// these never block the single writer (WAL).
    ///
    /// # Errors
    /// Returns [`DbError`] if the connection cannot be opened or keyed.
    pub fn read_connection(&self) -> Result<Connection, DbError> {
        // A worker already owns a supported vault. Reads must never create a
        // replacement if its path disappears during that lifetime.
        let conn = open_vault_connection(&self.path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        match &self.key {
            KeyMaterial::Passphrase(passphrase) => key_passphrase(&conn, passphrase.as_str())?,
            KeyMaterial::Raw(dek) => key_raw(&conn, dek)?,
        }
        configure_conn(&conn)?;
        Ok(conn)
    }

    /// A consistent snapshot of the encrypted `vault.db` bytes, for backup
    /// (personal-cfo-ef3, ADR 0024). Takes the writer lock so no write
    /// interleaves, folds the WAL into the main database
    /// (`wal_checkpoint(TRUNCATE)` — the checkpoint copies every committed frame
    /// into the main file regardless of whether the truncate step can run), then
    /// reads the file. The bytes are SQLCipher ciphertext, safe to copy into a
    /// backup as-is.
    ///
    /// # Errors
    /// [`DbError::WorkerUnavailable`] if the worker is not healthy, or
    /// [`DbError`] if the checkpoint or file read fails.
    pub fn snapshot_bytes(&self) -> Result<Vec<u8>, DbError> {
        let guard = self.lock();
        if guard.state != WorkerState::Healthy {
            return Err(DbError::WorkerUnavailable(guard.state));
        }
        guard
            .conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        Ok(std::fs::read(&self.path)?)
    }

    /// Fold the write-ahead log into the main database file and truncate it
    /// (`wal_checkpoint(TRUNCATE)`), so the vault on disk is one consistent file with no `-wal`
    /// content (personal-cfo-7ie.14). Takes the writer lock, so no write interleaves.
    ///
    /// A reader that holds the database open blocks the truncate: SQLite then reports the
    /// checkpoint as busy, and this returns [`DbError::CheckpointBusy`] instead of claiming a
    /// clean file. Every committed frame is still copied into the main file in that case.
    ///
    /// # Errors
    /// [`DbError::WorkerUnavailable`] if the worker is not healthy, [`DbError::CheckpointBusy`]
    /// if the log could not be fully truncated, or [`DbError::Sqlite`].
    pub fn checkpoint_truncate(&self) -> Result<(), DbError> {
        let guard = self.lock();
        if guard.state != WorkerState::Healthy {
            return Err(DbError::WorkerUnavailable(guard.state));
        }
        let busy: i64 = guard
            .conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
        if busy == 0 {
            Ok(())
        } else {
            Err(DbError::CheckpointBusy)
        }
    }

    /// Run `f` in one transaction on the writer connection, under the writer lock, and commit it if
    /// `f` returns `Ok`. This is how the device-local Sync state (`sync_register`, `sync_genesis`)
    /// is read and written: under the same lock as every other write, so a backup restore rolls it
    /// back with the vault, which is what the independent witness detects. A register advance is
    /// always a transaction of its own through here, never part of a command's transaction
    /// (`vault-format.md` C.4 "The counter is reserved at the seal").
    ///
    /// `f` runs while the writer lock is held, so it must not call another method of this worker
    /// that takes the lock (`vault_id`, a dispatch): read what it needs first.
    ///
    /// # Errors
    /// `f`'s error (the transaction is rolled back), or [`DbError::WorkerUnavailable`] /
    /// [`DbError::Sqlite`] as `E` when the worker is not healthy or the transaction cannot start or
    /// commit.
    pub fn write_sync_state<R, E: From<DbError>>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<R, E>,
    ) -> Result<R, E> {
        let guard = self.lock();
        if guard.state != WorkerState::Healthy {
            return Err(DbError::WorkerUnavailable(guard.state).into());
        }
        let tx = guard
            .conn
            .unchecked_transaction()
            .map_err(|e| E::from(DbError::from(e)))?;
        let out = f(&tx)?;
        tx.commit().map_err(|e| E::from(DbError::from(e)))?;
        Ok(out)
    }

    /// Run `PRAGMA integrity_check` on the vault at `path` with `dek`, **before** the worker is
    /// opened, migrated or written (personal-cfo-7ie.14). For a host that has reason to doubt the
    /// file (a restored install): the caller learns the vault is damaged before anything touches
    /// it. The result is the count of problems only; the messages name tables and indexes, and
    /// stay out of the error. A key that does not open the file is [`IntegrityOutcome::WrongKey`],
    /// never corruption.
    ///
    /// Takes the exclusive runner lock for the duration, as [`DbWorker::probe_raw_key`] does, and
    /// opens read-write (never created) so a hot `-wal` is recovered and the close leaves no side
    /// files.
    ///
    /// # Errors
    /// [`DbError::VaultInUse`] if another process owns the vault, [`DbError::Io`] or
    /// [`DbError::Sqlite`] for a failure that is neither a wrong key nor an integrity problem.
    pub fn integrity_check_with_raw_key(
        path: impl AsRef<Path>,
        dek: &Dek,
    ) -> Result<IntegrityOutcome, DbError> {
        let _runner_lock = acquire_runner_lock(path.as_ref())?;
        let conn = open_vault_connection(path.as_ref(), OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        key_raw(&conn, dek)?;
        // Step 1, the key: read page 1 only (`PRAGMA schema_version` reads the database header and
        // parses no schema, which would touch further pages once it grows past page 1). A key that
        // does not open the file fails here, and a damaged page 1 fails the same way: the header
        // cannot be told apart from a key that does not fit, so both are `WrongKey`, and the caller
        // handles both as "this vault will not open".
        match conn.query_row("PRAGMA schema_version", [], |row| row.get::<_, i64>(0)) {
            Ok(_) => {}
            Err(rusqlite::Error::SqliteFailure(failure, _))
                if matches!(
                    failure.code,
                    rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt
                ) =>
            {
                return Ok(IntegrityOutcome::WrongKey)
            }
            Err(error) => return Err(DbError::Sqlite(error)),
        }
        // Step 2, the check. The key has now been shown good, so a failure partway through is
        // damage to a later page, whichever of SQLite's codes it surfaces as (a page that fails its
        // HMAC can come back as CORRUPT, NOTADB or a bare SQL logic error, depending on what the
        // page holds), and is reported as `Damaged`; it never reaches the caller as a persistence
        // error. Other failures (I/O, busy) are not damage and stay errors.
        let damaged = |error: rusqlite::Error| -> Result<IntegrityOutcome, DbError> {
            match &error {
                rusqlite::Error::SqliteFailure(failure, _)
                    if matches!(
                        failure.code,
                        rusqlite::ErrorCode::DatabaseCorrupt
                            | rusqlite::ErrorCode::NotADatabase
                            | rusqlite::ErrorCode::Unknown
                    ) =>
                {
                    Ok(IntegrityOutcome::Damaged { problems: 1 })
                }
                _ => Err(DbError::Sqlite(error)),
            }
        };
        let lines: Vec<String> =
            match conn
                .prepare("PRAGMA integrity_check(100)")
                .and_then(|mut stmt| {
                    stmt.query_map([], |row| row.get::<_, String>(0))
                        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
                }) {
                Ok(lines) => lines,
                Err(error) => return damaged(error),
            };
        Ok(match lines.as_slice() {
            [only] if only == "ok" => IntegrityOutcome::Intact,
            _ => IntegrityOutcome::Damaged {
                problems: lines.len(),
            },
        })
    }

    /// Run a synchronous, non-escaping operation with the unlocked raw DEK.
    ///
    /// This narrow borrowing seam lets the Finance Kernel derive backup keys
    /// without cloning or exporting the worker-owned key. The higher-ranked
    /// closure result cannot borrow the DEK beyond this call.
    ///
    /// # Errors
    /// [`DbError::KeyUnavailable`] if this worker was opened in passphrase mode.
    pub fn with_dek<R>(
        &self,
        operation: impl for<'dek> FnOnce(&'dek Dek) -> R,
    ) -> Result<R, DbError> {
        Ok(operation(self.dek()?))
    }

    /// The vault database path (`vault.db`). Used by the backup module to locate
    /// the envelope sidecar and blob store (personal-cfo-ef3).
    #[must_use]
    pub fn db_path(&self) -> &Path {
        &self.path
    }

    /// The attachment blob directory (`<vault>/blobs/`, ADR 0023).
    #[must_use]
    pub fn blobs_dir(&self) -> PathBuf {
        attachments::blobs_dir(&self.path)
    }

    /// Total number of accounts. Typed read view so callers (e.g. the Finance
    /// Kernel) never need to touch a `rusqlite::Connection`.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read connection cannot be opened or the query
    /// fails.
    pub fn account_count(&self) -> Result<u64, DbError> {
        self.read_connection()?.count_accounts()
    }

    /// Whether an account with `id` exists.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read connection cannot be opened or the query
    /// fails.
    pub fn account_exists(&self, id: AccountId) -> Result<bool, DbError> {
        self.read_connection()?.account_exists(id)
    }

    /// The balance of an account (ADR 0027): the latest manual balance assertion
    /// plus postings after it, or the plain posting sum when none. `None` if the
    /// account does not exist.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn account_balance(&self, id: AccountId) -> Result<Option<Money>, DbError> {
        read_account_balance(&self.read_connection()?, id)
    }

    /// Record a manual balance assertion (ADR 0027, personal-cfo-ueg6): "account =
    /// `amount` as of `as_of`", stored as a `manual` balance observation. It is
    /// **not** a ledger posting — the assertion anchors the balance, and any
    /// transactions stay optional. The currency must match the account's.
    ///
    /// # Errors
    /// [`DbError::InvalidCommand`] if the account does not exist or the currency
    /// mismatches; [`DbError::Sqlite`] on a write failure.
    pub fn record_balance_assertion(
        &self,
        id: Uuid,
        account_id: AccountId,
        amount: Money,
        as_of: NaiveDate,
    ) -> Result<(), DbError> {
        self.record_balance_assertion_keyed(&new_idempotency_key(), id, account_id, amount, as_of)
    }

    /// [`Self::record_balance_assertion`] under a caller-supplied idempotency key. Assertions are
    /// append-only, so a retry of the same key must not append a second observation: the bus
    /// already answers a repeated key with the original result and writes nothing
    /// (ADR 0012), which is what makes the retry safe once the caller reuses the key.
    ///
    /// # Errors
    /// [`DbError::InvalidIdempotencyKey`] if `idempotency_key` is not a canonical UUID version 4,
    /// otherwise as [`Self::record_balance_assertion`].
    pub fn record_balance_assertion_keyed(
        &self,
        idempotency_key: &str,
        id: Uuid,
        account_id: AccountId,
        amount: Money,
        as_of: NaiveDate,
    ) -> Result<(), DbError> {
        validate_idempotency_key(idempotency_key)?;
        let mut meta = connectors::local_meta(ActorType::User, "user");
        idempotency_key.clone_into(&mut meta.idempotency_key);
        self.dispatch(
            meta,
            WriteCommand::RecordBalanceAssertion {
                id,
                account_id,
                amount,
                as_of,
            },
        )?;
        Ok(())
    }

    /// The derived auto-reconciling adjustment ("plug", ADR 0027) for an account:
    /// the still-unexplained amount of its latest assertion, or `None` if it has no
    /// assertion. Recomputed on read; shrinks as real postings explain the gap.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn account_unexplained(&self, account_id: AccountId) -> Result<Option<Money>, DbError> {
        let conn = self.read_connection()?;
        let row: Option<(Uuid, String)> = conn
            .query_row(
                "SELECT ledger_account_id, currency FROM accounts WHERE id = ?1",
                [account_id.as_uuid()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((ledger_account_id, currency_code)) = row else {
            return Ok(None);
        };
        let currency = currency_from_code(&currency_code)?;
        Ok(
            unexplained_adjustment(&conn, account_id.as_uuid(), ledger_account_id)?
                .map(|minor| Money::new(minor, currency)),
        )
    }

    /// The read-model row for an account, rebuilt from canonical tables. `None`
    /// if the account does not exist.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn account_view(&self, id: AccountId) -> Result<Option<AccountView>, DbError> {
        read_account_view(&self.read_connection()?, id)
    }

    /// Every account's read-model row, ordered by name. Backs the accounts list
    /// UI (personal-cfo-0eft).
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn account_views(&self) -> Result<Vec<AccountView>, DbError> {
        read_account_views(&self.read_connection()?)
    }

    /// The type-based cash-tier rollups (ADR 0028, personal-cfo-9dgg): spendable /
    /// reserve / net cash derived from liquid accounts' subtypes and their
    /// assertion-anchored balances. No user setup — it works off account type out
    /// of the box.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails or liquid accounts span currencies.
    pub fn cash_tiers(&self) -> Result<CashTiers, DbError> {
        cash_tier_rollups(&self.read_connection()?)
    }

    /// The household cash-availability snapshot (ADR 0029, personal-cfo-fqbm):
    /// ledger / available / pending / committed / headroom per liquid account, plus
    /// the net rollup and the minimum-cash-floor status. The wall clock is read here
    /// (the impure boundary) and passed to the deterministic computation.
    ///
    /// # Errors
    /// Returns [`DbError`] on a read failure, mixed-currency liquid accounts, or a
    /// forecast arithmetic failure.
    pub fn cash_availability(&self) -> Result<CashAvailability, DbError> {
        let floor_minor = self
            .get_setting(MINIMUM_CASH_FLOOR_KEY)?
            .and_then(|raw| raw.trim().parse::<i64>().ok())
            .unwrap_or(0);
        forecast::compute_cash_availability(&self.read_connection()?, Utc::now(), floor_minor)
    }

    /// The household liquid-cash comfort band (ADR 0018 addendum 915.1, personal-cfo-3v6d): the
    /// target range projected cash should sit within. The LOWER edge is the shipped
    /// minimum-cash-floor (wrapped, not replaced); the UPPER edge is a separate setting, absent
    /// until the user sets one. Both are interpreted in the reporting currency. Pure settings read.
    pub fn comfort_band(&self) -> Result<ComfortBand, DbError> {
        let conn = self.read_connection()?;
        let currency = forecast::reporting_currency(&conn)?.unwrap_or(Currency::Usd);
        let read = |key: &str| -> Result<Option<i64>, DbError> {
            Ok(self
                .get_setting(key)?
                .and_then(|raw| raw.trim().parse::<i64>().ok()))
        };
        Ok(ComfortBand {
            currency,
            lower: Money::new(read(MINIMUM_CASH_FLOOR_KEY)?.unwrap_or(0), currency),
            upper: read(COMFORT_BAND_UPPER_KEY)?.map(|m| Money::new(m, currency)),
        })
    }

    /// The current comfort-band drift signal (personal-cfo-5ie.8, ADR 0018 §915.1): why the Future
    /// Cash projection is set to cross **below** the band, if it is — the rising-spend categories
    /// that attribute it (within-run). `None` when there's no far-horizon below-band crossing
    /// attributable to a spending rise (the plain crossing signal covers those). The clock is read
    /// here and passed down, keeping the underlying attribution deterministic.
    pub fn band_drift(
        &self,
        as_of: DateTime<Utc>,
        horizon_days: u32,
    ) -> Result<Option<BandDriftView>, DbError> {
        let conn = self.read_connection()?;
        let band = self.comfort_band()?;
        let forecast = forecast::compute(&conn, as_of, horizon_days, &[])?;
        let today = as_of.date_naive();
        // 180 days back covers the engine's recent + preceding attribution windows.
        let window_start = today - chrono::Duration::days(180);
        let spend = forecast::variable_spend_points(&conn, window_start, today)?;
        let days: Vec<(NaiveDate, i64)> = forecast
            .days
            .iter()
            .map(|d| (d.date, d.closing.p50.minor_units()))
            .collect();

        let Some(signal) =
            band_drift::compute_band_drift_signal(&days, band.lower.minor_units(), &spend, today)
        else {
            return Ok(None);
        };

        let currency = band.currency;
        let factors = signal
            .contributing_factors
            .iter()
            .map(|f| {
                Ok(DriftFactorView {
                    category_name: category_display_name(&conn, &f.category_id)?,
                    category_id: f.category_id.clone(),
                    recent_monthly: Money::new(f.recent_monthly_minor, currency),
                    delta: Money::new(f.delta_minor, currency),
                })
            })
            .collect::<Result<Vec<_>, DbError>>()?;
        Ok(Some(BandDriftView {
            crossing_date: signal.crossing_date,
            magnitude: Money::new(signal.magnitude_minor, currency),
            factors,
        }))
    }

    /// The R1 Forecast Readiness score (ADR 0026 §13, personal-cfo-6vj9): a 0–100
    /// data-maturity indicator (coverage + balance freshness + explained ratio) with
    /// a per-factor breakdown. The wall clock is read here and passed to the
    /// deterministic computation.
    ///
    /// # Errors
    /// Returns [`DbError`] on a read failure or a malformed stored schedule.
    pub fn forecast_readiness(&self) -> Result<ForecastReadiness, DbError> {
        forecast::compute_forecast_readiness(&self.read_connection()?, Utc::now())
    }

    /// Forecast capabilities that have self-activated but whose one-time unlock notice the
    /// user has not yet acknowledged (ADR 0026 §10, personal-cfo-egon).
    ///
    /// # Errors
    /// Returns [`DbError`] on a read failure or a malformed stored schedule.
    pub fn pending_capability_unlocks(&self) -> Result<Vec<CapabilityUnlock>, DbError> {
        forecast::pending_capability_unlocks(&self.read_connection()?, Utc::now())
    }

    /// Record the user's acknowledgement of a capability-unlock notice, so it fires exactly
    /// once (an append-only `audit_events` row, mirroring the no-reset-warning ack).
    /// Rejects unknown capability keys so only real capabilities can be acknowledged.
    ///
    /// # Errors
    /// [`DbError::InvalidCommand`] for an unknown `key`; [`DbError::Sqlite`] on a write
    /// failure.
    pub fn acknowledge_capability(&self, meta: &CommandMeta, key: &str) -> Result<(), DbError> {
        if !forecast::is_known_capability(key) {
            return Err(DbError::InvalidCommand(format!(
                "unknown forecast capability: {key}"
            )));
        }
        self.record_audit_event(meta, &forecast::capability_ack_event_type(key))
    }

    /// Apply merchant-memory auto-categorization (ADR 0030 addendum, personal-cfo-7yh0):
    /// learn merchant→category from the user's manual categorizations and fill
    /// **uncategorized** transactions of the same normalized merchant (`source = 'rule'`,
    /// never overwriting a user assignment). Returns the number newly categorized.
    ///
    /// Earned brands are minted first (the plan must see them). The heuristics run here, on a read
    /// connection; what they decide travels in [`WriteCommand::MintMerchantAnchors`] and
    /// [`WriteCommand::ApplyMerchantMemory`] (personal-cfo-5ymg8.5), chunked to the per-command bound.
    ///
    /// # Errors
    /// [`DbError`] on a read/write failure.
    pub fn apply_merchant_memory(&self) -> Result<u32, DbError> {
        self.apply_merchant_memory_caused_by(None)
    }

    /// [`DbWorker::apply_merchant_memory`] for a run another command triggered (an import commit):
    /// the commands it dispatches carry that command's correlation and `causation_id`, so they queue
    /// with it if it queues (ADR 0073).
    ///
    /// # Errors
    /// [`DbError`] on a read/write failure.
    pub fn apply_merchant_memory_caused_by(
        &self,
        cause: Option<&CommandMeta>,
    ) -> Result<u32, DbError> {
        self.run_merchant_memory(cause, None)
    }

    /// Apply the merchant work of this exact producer, not every operation
    /// sharing a correlation or reusing its seed.
    ///
    /// # Errors
    /// Refuses changed ownership or a dispatch failure.
    pub fn apply_import_merchant_memory(
        &self,
        cause: &CommandMeta,
        batch: Uuid,
    ) -> Result<u32, DbError> {
        self.run_merchant_memory(Some(cause), Some(batch))
    }

    fn run_merchant_memory(
        &self,
        cause: Option<&CommandMeta>,
        batch: Option<Uuid>,
    ) -> Result<u32, DbError> {
        let dispatch = |meta, cmd, revision| {
            self.dispatch_with_effect(
                meta,
                cmd,
                Fault::None,
                batch
                    .zip(revision)
                    .map(|(id, rev)| LocalEffect::Merchant(id, rev)),
            )
        };
        let mut revision = batch.map(|id| self.import_revision(id)).transpose()?;
        let meta = || {
            let mut meta = connectors::local_meta(ActorType::User, "user");
            if let Some(cause) = cause {
                meta.correlation_id = cause.correlation_id;
                meta.causation_id = Some(cause.command_id);
                meta.actor_type = cause.actor_type;
                meta.actor_id.clone_from(&cause.actor_id);
            }
            meta
        };
        for chunk in self
            .plan_merchant_anchors()?
            .chunks(apply::merchant_cmds::MAX_MERCHANT_COMMAND_ENTRIES)
        {
            dispatch(
                meta(),
                WriteCommand::MintMerchantAnchors {
                    anchors: chunk.to_vec(),
                },
                revision,
            )?;
            if let Some(r) = &mut revision {
                *r += 1;
            }
        }
        let mut applied = 0u32;
        for chunk in self
            .plan_merchant_assignments()?
            .chunks(apply::merchant_cmds::MAX_MERCHANT_COMMAND_ENTRIES)
        {
            let meta = meta();
            let assigned_at = apply::issued_at_text(&meta);
            dispatch(
                meta,
                WriteCommand::ApplyMerchantMemory {
                    assignments: chunk.to_vec(),
                },
                revision,
            )?;
            if let Some(r) = &mut revision {
                *r += 1;
            }
            // What the command wrote, not what it was asked to: it skips a transaction that was
            // voided or categorized between the plan and the apply.
            let written: i64 = self.read_connection()?.query_row(
                "SELECT COUNT(*) FROM transaction_categorizations
                  WHERE source = 'rule' AND assigned_at = ?1",
                [assigned_at],
                |r| r.get(0),
            )?;
            applied += u32::try_from(written).unwrap_or(0);
        }
        Ok(applied)
    }

    /// The earned merchant brands the grouping heuristic would mint now (ADR 0030 addendum,
    /// personal-cfo-5n4.4), ascending by key. Read-only.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn plan_merchant_anchors(&self) -> Result<Vec<MerchantAnchor>, DbError> {
        merchant_grouping::plan_anchors(&self.read_connection()?)
    }

    /// The fills merchant memory would make now, ascending by transaction id. Read-only; plan after
    /// the anchors are minted.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn plan_merchant_assignments(&self) -> Result<Vec<MerchantAssignment>, DbError> {
        merchant_memory::plan_assignments(&self.read_connection()?)
    }

    /// Resolve a normalized merchant key to its canonical identity, if mapped (ADR 0030
    /// addendum, personal-cfo-zrpg) — the read seam for read-model population + grouping.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn resolve_merchant_identity(
        &self,
        normalized_key: &str,
    ) -> Result<Option<MerchantIdentity>, DbError> {
        merchant_identity::resolve(&self.read_connection()?, normalized_key)
    }

    /// Number of canonical merchant identities (ADR 0030 addendum) — observability seam.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn merchant_identity_count(&self) -> Result<u64, DbError> {
        merchant_identity::identity_count(&self.read_connection()?)
    }

    /// The most recent transactions (newest first, capped at `limit`), read
    /// directly from canonical tables so the list is always current regardless
    /// of read-model rebuild state. Backs the transactions list UI
    /// (personal-cfo-idsd).
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn recent_transactions(&self, limit: u32) -> Result<Vec<TransactionRow>, DbError> {
        read_recent_transactions(&self.read_connection()?, limit)
    }

    /// The row DTOs for an explicit id set, newest first (personal-cfo-4d8.25.15) —
    /// resolves Money Inbox items that fall outside the recent-window list. Unknown or
    /// voided ids are absent from the result.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn transactions_by_ids(
        &self,
        ids: &[TransactionId],
    ) -> Result<Vec<TransactionRow>, DbError> {
        let uuids: Vec<Uuid> = ids.iter().map(|id| id.as_uuid()).collect();
        read_transactions_by_ids(&self.read_connection()?, &uuids)
    }

    /// One filtered, ordered page of transactions plus the total match count
    /// (personal-cfo-3fdd.1): the server-side search / filter / sort / paging read
    /// behind the Transactions tab and the global search palette, replacing the
    /// client-side scan of a 200-row window so all history is reachable.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn transaction_page(
        &self,
        query: &TransactionPageQuery,
    ) -> Result<TransactionPage, DbError> {
        read_transaction_page(&self.read_connection()?, query)
    }

    /// The committed ledger transactions that look like duplicates of a flagged staged
    /// transaction (same fingerprint, already committed) — the counterpart(s) for the
    /// duplicate Review panel (ADR 0032 §4, personal-cfo-4d8.20).
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn duplicate_candidates(
        &self,
        staged_transaction_id: StagedTransactionId,
    ) -> Result<Vec<TransactionRow>, DbError> {
        read_duplicate_candidates(&self.read_connection()?, staged_transaction_id)
    }

    /// Every income source, with its next pay date computed from the schedule.
    /// Backs the income list UI (personal-cfo-le79).
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn income_source_views(&self) -> Result<Vec<IncomeSourceView>, DbError> {
        read_income_source_views(&self.read_connection()?)
    }

    /// Every manual recurring bill, with its next due date computed from the
    /// schedule. Backs the bills list UI (personal-cfo-esmy / -apso).
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn recurring_bill_views(&self) -> Result<Vec<RecurringBillView>, DbError> {
        read_recurring_bill_views(&self.read_connection()?)
    }

    /// An account's debt terms (ADR 0035 §5, personal-cfo-6wk.6), or `None` if unset.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn debt_terms(&self, account_id: AccountId) -> Result<Option<DebtTermsView>, DbError> {
        debt::read_debt_terms(&self.read_connection()?, account_id)
    }

    /// Debt terms for every account that has them, optionally scoped to an account set
    /// (personal-cfo-4d17). Accounts without terms are omitted — see the db-worker doc for
    /// why that is not the same as returning them empty.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn debt_terms_list(&self, account_ids: &[Uuid]) -> Result<Vec<DebtTermsView>, DbError> {
        debt::read_debt_terms_list(&self.read_connection()?, account_ids)
    }

    /// Every recurring transfer, with its next occurrence computed from the
    /// schedule (ADR 0026 §14, personal-cfo-npoe). Backs the transfers list UI.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn recurring_transfer_views(&self) -> Result<Vec<RecurringTransferView>, DbError> {
        read_recurring_transfer_views(&self.read_connection()?)
    }

    /// Every tag, ordered by name (ADR 0033, personal-cfo-2ryf). Backs the tag picker.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn tag_views(&self) -> Result<Vec<TagView>, DbError> {
        read_tag_views(&self.read_connection()?)
    }

    /// A transaction's split lines, ordered (ADR 0034, personal-cfo-kr9). Empty when the
    /// transaction is not split. Backs the expandable parent row.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn transaction_splits(
        &self,
        transaction_id: TransactionId,
    ) -> Result<Vec<SplitLineView>, DbError> {
        read_transaction_splits(&self.read_connection()?, transaction_id)
    }

    /// Rebuild the commitments projection from the canonical `recurring_events`
    /// and `bill_contracts` tables, returning the number of commitments written
    /// (plan §9.8, personal-cfo-rxw).
    ///
    /// # Errors
    /// Returns [`DbError`] if the projection fails.
    pub fn rebuild_commitments(&self) -> Result<u64, DbError> {
        let mut conn = self.read_connection()?;
        commitments::rebuild(&mut conn)
    }

    /// Every commitment (the forecast-facing obligation projection), ordered by
    /// name. (personal-cfo-rxw.)
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn commitment_views(&self) -> Result<Vec<CommitmentView>, DbError> {
        commitments::read_rows(&self.read_connection()?)
    }

    /// The full category taxonomy (plan §9.6, ADR 0030, personal-cfo-bac) — the
    /// seeded defaults plus any user categories, for the management UI + pickers.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn category_views(&self) -> Result<Vec<CategoryView>, DbError> {
        categories::read_views(&self.read_connection()?)
    }

    /// Every active Money Inbox item (the triage surface), in default sort order
    /// (ADR 0014 §7, personal-cfo-dsq). Derived; written only by the projection.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn money_inbox_list(&self) -> Result<Vec<MoneyInboxItem>, DbError> {
        let conn = self.read_connection()?;
        // Household-local "today" (ADR 0021 §1), not UTC's — the snooze expiry
        // below is a calendar-boundary comparison (personal-cfo-m8x2r).
        let today = forecast::household_today(&conn)?.to_string();
        // The materialized event-driven items, minus those snoozed until a future
        // date (the snooze *expiry* is evaluated here, at read time, so the rebuild
        // checksum stays clock-independent; personal-cfo-ci71), plus the
        // time-derived items computed on read (stale balances, personal-cfo-r52x).
        let mut items: Vec<MoneyInboxItem> = money_inbox::read_rows(&conn)?
            .into_iter()
            .filter(|item| {
                item.snoozed_until
                    .as_deref()
                    .is_none_or(|until| until <= today.as_str())
            })
            .collect();
        items.extend(money_inbox::connector_error_items(&conn)?);
        items.extend(money_inbox::restore_question_items(&conn)?);
        // Durable jobs are canonical local state (class 3), so a terminal
        // failure can be derived into the same triage surface without a
        // second hand-written queue.  The payload contains only the safe job
        // kind and sanitized reason; no opaque job configuration is selected.
        items.extend(money_inbox::failed_job_items(&conn)?);
        items.extend(money_inbox::stale_balance_items(&conn, Utc::now())?);
        // The low-confidence-category review items (ADR 0030 addendum, personal-cfo-j5ij/
        // -uc95): auto-categorized below the confidence threshold + unreviewed, computed on
        // read from canonical state so accepting/recategorizing one drops it next read.
        let low_confidence = money_inbox::low_confidence_category_items(
            &conn,
            money_inbox::LOW_CONFIDENCE_CATEGORY_THRESHOLD_BPS,
        )?;
        // One item per transaction: a low-confidence row is also unreviewed, so suppress its
        // generic unreviewed item — the more actionable category card wins.
        let low_confidence_targets: std::collections::HashSet<Uuid> =
            low_confidence.iter().map(|item| item.target_id).collect();
        // The unreviewed-transaction review items (ADR 0032 §3, personal-cfo-4d8.7), also
        // computed on read from canonical state so reviewing one simply drops it next read.
        items.extend(
            money_inbox::unreviewed_transaction_items(&conn)?
                .into_iter()
                .filter(|item| !low_confidence_targets.contains(&item.target_id)),
        );
        items.extend(low_confidence);
        Ok(items)
    }

    /// The transaction ids in the low-confidence-category review queue (ADR 0030 addendum,
    /// personal-cfo-j5ij). The kernel's bulk-accept marks each reviewed via the command path.
    ///
    /// # Errors
    /// Returns [`DbError`] on a read failure.
    pub fn low_confidence_category_transaction_ids(&self) -> Result<Vec<Uuid>, DbError> {
        money_inbox::low_confidence_category_transaction_ids(
            &self.read_connection()?,
            money_inbox::LOW_CONFIDENCE_CATEGORY_THRESHOLD_BPS,
        )
    }

    /// Whether `item_id` names an item the Money Inbox read model stores on this device. Only the
    /// staging-backed imported item is ever stored; every other kind is computed on read, so a
    /// snooze or dismiss of one matches nothing. The one place that answers it, so the refusal of
    /// an unstored item (personal-cfo-g3m.32) has a single function to call.
    ///
    /// # Errors
    /// Returns [`DbError`] on a read failure.
    pub fn inbox_item_is_stored(&self, item_id: Uuid) -> Result<bool, DbError> {
        money_inbox::item_is_stored(&self.read_connection()?, item_id)
    }

    /// Snooze a Money Inbox item until `until` (ADR 0014 §7, personal-cfo-ci71): a soft action
    /// recorded in `change_journal_entries` and re-applied to the read model on every rebuild. It is
    /// device-local (personal-cfo-5ymg8.6): the item is a staging row's, which no other device has,
    /// so it writes no operation-log entry and nothing replicates.
    ///
    /// # Errors
    /// [`DbError`] if the worker is unavailable or the write fails.
    pub fn snooze_inbox_item(&self, item_id: Uuid, until: NaiveDate) -> Result<(), DbError> {
        let mut guard = self.lock();
        if guard.state != WorkerState::Healthy {
            return Err(DbError::WorkerUnavailable(guard.state));
        }
        let at = Utc::now().to_rfc3339();
        let tx = guard.conn.transaction()?;
        money_inbox::record_snooze(&tx, Uuid::now_v7(), item_id, &until.to_string(), &at)?;
        money_inbox::rebuild_in(&tx, &at)?;
        tx.commit()?;
        Ok(())
    }

    /// Dismiss a Money Inbox item with a typed `reason` (ADR 0014 §7, personal-cfo-ci71). Device-local
    /// like [`DbWorker::snooze_inbox_item`]; the item stays hidden across rebuilds. The caller
    /// validates `reason` against the accepted tokens.
    ///
    /// # Errors
    /// [`DbError`] if the worker is unavailable or the write fails.
    pub fn dismiss_inbox_item(&self, item_id: Uuid, reason: &str) -> Result<(), DbError> {
        let mut guard = self.lock();
        if guard.state != WorkerState::Healthy {
            return Err(DbError::WorkerUnavailable(guard.state));
        }
        let at = Utc::now().to_rfc3339();
        let tx = guard.conn.transaction()?;
        money_inbox::record_dismiss(&tx, Uuid::now_v7(), item_id, reason, &at)?;
        money_inbox::rebuild_in(&tx, &at)?;
        tx.commit()?;
        Ok(())
    }

    /// Rebuild the Money Inbox read model from canonical state (the repair path;
    /// the commit pipeline refreshes it incrementally per staged-row change).
    /// Returns the number of items written (personal-cfo-dsq).
    ///
    /// # Errors
    /// Returns [`DbError`] if the projection fails.
    pub fn rebuild_money_inbox(&self) -> Result<u64, DbError> {
        let mut conn = self.read_connection()?;
        money_inbox::rebuild(&mut conn)
    }

    /// Rebuild the recurring-instance read model (ADR 0026 §9, personal-cfo-5ie.4/
    /// -5ie.5): project one instance per scheduled occurrence of an active recurring
    /// schedule over the window, then link each to the realized liquid-account
    /// posting that satisfies it. Rebuilt on demand by its consumer (the
    /// actualization loop, `46jq`); deterministic given today's date. Returns the
    /// number of instances written.
    ///
    /// # Errors
    /// Returns [`DbError`] if the projection fails or a schedule is malformed.
    /// Obligations whose scheduled date has passed with nothing recorded against them
    /// (personal-cfo-4d8.27.7.6, ADR 0058). Refreshes the instance projection first so the
    /// answer reflects today rather than whenever it was last rebuilt.
    ///
    /// # Errors
    /// Returns [`DbError`] if the rebuild or the read fails.
    pub fn unconfirmed_past_due(&self) -> Result<Vec<UnconfirmedOccurrence>, DbError> {
        let mut conn = self.read_connection()?;
        let today = forecast::household_today(&conn)?;
        recurring_instances::rebuild(&mut conn, today)?;
        recurring_instances::read_unconfirmed_past_due(&conn, today)
    }

    pub fn rebuild_recurring_instances(&self) -> Result<u64, DbError> {
        let mut conn = self.read_connection()?;
        let today = forecast::household_today(&conn)?;
        recurring_instances::rebuild(&mut conn, today)
    }

    /// One recurring bill's projected instances after refreshing the linking seam — the
    /// retro-attach surface (ADR 0047 §1, personal-cfo-4d8.25.8): right after a bill is
    /// created/approved, the caller shows which historical transactions matched its
    /// schedule (status `paid` + a `linked_transaction_id`). The rebuild is idempotent
    /// and deterministic, so refreshing on read is safe.
    ///
    /// # Errors
    /// Returns [`DbError`] if the rebuild or read fails.
    pub fn recurring_bill_history(
        &self,
        event_id: RecurringEventId,
    ) -> Result<Vec<RecurringInstanceRow>, DbError> {
        let mut conn = self.read_connection()?;
        let today = forecast::household_today(&conn)?;
        recurring_instances::rebuild(&mut conn, today)?;
        recurring_instances::read_rows_for_event(&conn, event_id.as_uuid())
    }

    /// Read the projected recurring instances (ADR 0026 §9). Caller is responsible
    /// for rebuilding first when fresh data is required.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn recurring_instances(
        &self,
    ) -> Result<Vec<recurring_instances::RecurringInstanceRow>, DbError> {
        recurring_instances::read_rows(&self.read_connection()?)
    }

    /// Actualize the persisted forecast runs (ADR 0026 §9/§17, personal-cfo-46jq):
    /// refresh the recurring-instance seam, then score every actualizable forecast
    /// row dated on or before today against the linked instances, recomputing
    /// `forecast_actuals` (exact / matched / missed / superseded). Idempotent.
    /// Returns the number of actuals written.
    ///
    /// # Errors
    /// Returns [`DbError`] if the projection or scoring fails.
    pub fn actualize_forecasts(&self) -> Result<u64, DbError> {
        let mut conn = self.read_connection()?;
        let today = forecast::household_today(&conn)?;
        recurring_instances::rebuild(&mut conn, today)?;
        let tx = conn.transaction()?;
        let count = forecast_actualize::actualize(&tx, today)?;
        tx.commit()?;
        Ok(count)
    }

    /// Number of `forecast_actuals` rows (ADR 0026 §9) — the observability seam for
    /// actualization and the input the readiness factors (A3) read.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn forecast_actuals_count(&self) -> Result<u64, DbError> {
        forecast_actualize::count(&self.read_connection()?)
    }

    /// Backtest the persisted forecast runs against realized actuals (ADR 0026 §18,
    /// personal-cfo-nxgx): aggregate the predicted↔realized pairs in `forecast_actuals`
    /// into a per-vault MAPE, plus the card statement estimator's walk-forward error
    /// (ADR 0039 addendum 2026-07-10 §2, personal-cfo-4d8.25.6), recording each in
    /// `forecast_backtest_results` when there's enough history. Returns the number of
    /// rows written (0..=2). Call after [`Self::actualize_forecasts`].
    ///
    /// # Errors
    /// Returns [`DbError`] if the read/write fails.
    pub fn backtest_forecasts(&self) -> Result<u64, DbError> {
        let conn = self.read_connection()?;
        let today = forecast::household_today(&conn)?;
        forecast_backtest::run_backtest(&conn, today, Self::DAILY_PERSIST_HORIZON_DAYS)
    }

    /// The deterministic Future Cash forecast over the next `horizon_days`
    /// (plan §13.3, personal-cfo-164u): the liquid-cash opening balance folded
    /// with the income + recurring-obligation event stream, one row per day.
    ///
    /// `scenario` selects the overlay: `None` is the base forecast (base
    /// assumption events only); `Some(id)` layers that scenario's scoped events
    /// (additions, modifications, removals) over the base (personal-cfo-6zep). The
    /// engine honors override/exclusion events via [`forecast::compute`].
    ///
    /// The wall clock is read here (the impure boundary) and passed to the pure
    /// engine as the horizon's "as of" instant, so the engine stays clock-free.
    ///
    /// # Errors
    /// Returns [`DbError`] on a read failure, a malformed stored schedule,
    /// mixed-currency liquid accounts, or a forecast arithmetic failure.
    pub fn future_cash_forecast(
        &self,
        horizon_days: u32,
        scenarios: &[Uuid],
    ) -> Result<ForecastView, DbError> {
        forecast::compute(
            &self.read_connection()?,
            Utc::now(),
            horizon_days,
            scenarios,
        )
    }

    /// The per-account and per-group Future Cash projection (ADR 0026 §12,
    /// personal-cfo-l8oh): one running-balance series per liquid account (plus an
    /// "Unallocated cash" series for un-attributable flows) and the cash-tier
    /// group rollups, reconciling to [`future_cash_forecast`]. Backs the
    /// multi-series chart + spreadsheet table.
    ///
    /// # Errors
    /// Returns [`DbError`] on a read failure, a malformed stored schedule,
    /// mixed-currency liquid accounts, or a forecast arithmetic failure.
    pub fn future_cash_by_account(
        &self,
        horizon_days: u32,
        scenarios: &[Uuid],
    ) -> Result<MultiSeriesForecast, DbError> {
        forecast::compute_by_account(
            &self.read_connection()?,
            Utc::now(),
            horizon_days,
            scenarios,
        )
    }

    /// The realized cash-flow HISTORY over the trailing `lookback_days` (cf-history,
    /// personal-cfo-4d8.27.5.2): each liquid account's actual daily closing balance,
    /// folded backward from today over the ledger postings and clamped to its
    /// earliest real data. Backs the Account Detail chart's realized line.
    ///
    /// # Errors
    /// Returns [`DbError`] on a read failure or mixed-currency liquid accounts.
    pub fn cash_flow_history(&self, lookback_days: u32) -> Result<CashFlowHistory, DbError> {
        forecast::compute_cash_flow_history(&self.read_connection()?, Utc::now(), lookback_days)
    }

    /// The per-card credit-card statement + payment forecast (ADR 0039 §2,
    /// personal-cfo-4lhm): each card's upcoming cycles with the projected statement
    /// balance (known card-charged bills + projected ordinary variable card spend),
    /// minimum due, full-pay amount, and the payment its repayment philosophy selects.
    ///
    /// # Errors
    /// Returns [`DbError`] on a read failure or a malformed stored schedule.
    pub fn card_statement_forecast(&self) -> Result<Vec<CardStatementForecastView>, DbError> {
        self.card_statement_forecast_at(Utc::now())
    }

    /// [`Self::card_statement_forecast`] evaluated at an explicit `as_of` instant — the clock
    /// seam for deterministic tests. The cycle layout depends on where `as_of` falls in the
    /// billing month (e.g. the grace window between statement close and payment due, ADR 0039
    /// §2, personal-cfo-4d8.23.1), so pinning `as_of` keeps those tests stable across run dates.
    pub fn card_statement_forecast_at(
        &self,
        as_of: DateTime<Utc>,
    ) -> Result<Vec<CardStatementForecastView>, DbError> {
        forecast::card_statement_forecast(&self.read_connection()?, as_of)
    }

    /// The past billing-cycle windows for one card with derived-from-imports charge totals
    /// and any user-recorded actual statements — the statement-history capture surface
    /// (ADR 0039 addendum 2026-07-10 §2, personal-cfo-4d8.25.4).
    ///
    /// # Errors
    /// Returns [`DbError`] on a read failure or malformed stored dates.
    pub fn card_statement_history(
        &self,
        account_id: AccountId,
    ) -> Result<Vec<CardStatementHistoryView>, DbError> {
        self.card_statement_history_at(account_id, Utc::now())
    }

    /// [`Self::card_statement_history`] evaluated at an explicit `as_of` instant — the
    /// clock seam for deterministic tests.
    pub fn card_statement_history_at(
        &self,
        account_id: AccountId,
        as_of: DateTime<Utc>,
    ) -> Result<Vec<CardStatementHistoryView>, DbError> {
        forecast::card_statement_history(&self.read_connection()?, account_id.as_uuid(), as_of)
    }

    /// Compare debt-paydown strategies (minimum-only / snowball / avalanche) for the current
    /// debts at `extra_budget_minor` extra per month (ADR 0036 debt_payoff, personal-cfo-od07):
    /// each plan's debt-free month + total interest, for the Debt sub-view's descriptive compare.
    ///
    /// # Errors
    /// Returns [`DbError`] on a read failure.
    pub fn debt_payoff_comparison(
        &self,
        extra_budget_minor: i64,
        account_ids: &[Uuid],
    ) -> Result<Vec<PayoffPlanView>, DbError> {
        forecast::debt_payoff_comparison(&self.read_connection()?, extra_budget_minor, account_ids)
    }

    /// Suspected loan double-counts: loans tracked as both a `loan_liability` account
    /// with payment terms AND an active recurring `loan_payment` bill, which
    /// double-counts the payment in the liquid forecast (personal-cfo-6wk.11). A
    /// heuristic, descriptive warning (ADR 0018); the app never auto-removes either.
    ///
    /// # Errors
    /// Returns [`DbError`] if a read fails.
    pub fn loan_double_count_warnings(&self) -> Result<Vec<LoanDoubleCount>, DbError> {
        loan_overlap::detect_loan_double_counts(&self.read_connection()?)
    }

    /// Does a bill the user is about to create look like a loan's payment (personal-cfo-6wk.20)?
    /// Read-only: nothing is created, changed or linked, and the answer is descriptive (ADR 0018).
    ///
    /// # Errors
    /// Returns [`DbError`] if a read fails.
    pub fn check_loan_overlap(
        &self,
        draft: &LoanOverlapDraft,
    ) -> Result<Option<LoanPaymentMatch>, DbError> {
        loan_overlap::check_draft(&self.read_connection()?, draft)
    }

    /// Candidate recurring bills detected from realized outflows (personal-cfo-98ql):
    /// merchants that recur at a consistent cadence within a stable amount band, with an
    /// inferred amount/frequency/next-date + confidence. Suggestions only — the user
    /// confirms before any recurring event is created; already-tracked merchants are excluded.
    ///
    /// # Errors
    /// Returns [`DbError`] if a read fails.
    pub fn recurring_candidates(&self) -> Result<Vec<RecurringCandidateView>, DbError> {
        let conn = self.read_connection()?;
        // Household-local "today" (ADR 0021 §1), not UTC's — the detector's next-date
        // projection and cadence window are calendar-boundary comparisons (personal-cfo-m8x2r).
        let today = forecast::household_today(&conn)?;
        recurring_detection::recurring_candidates(&conn, today)
    }

    /// Recurring inbound deposits not yet modeled as income sources
    /// (personal-cfo-gmnk): the same detector and suppression store as bills.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn income_candidates(&self) -> Result<Vec<RecurringCandidateView>, DbError> {
        let conn = self.read_connection()?;
        // Household-local "today" (ADR 0021 §1), not UTC's — same reasoning as
        // `recurring_candidates` (personal-cfo-m8x2r).
        let today = forecast::household_today(&conn)?;
        recurring_detection::income_candidates(&conn, today)
    }

    /// Compute the Future Cash forecast and persist it as a **reproducible run**
    /// (ADR 0026 §3, personal-cfo-eqfw): in one transaction, capture a
    /// content-addressed input snapshot, fold the deterministic Layer-1 forecast,
    /// and write the `forecast_run` + its `forecast_rows`. Returns the run id.
    ///
    /// Reproducible by construction: the same vault state + `as_of` dedups to the
    /// same snapshot and writes byte-identical row data (only the run/row ids and
    /// `generated_at` differ). Today's dashboard still reads the on-demand
    /// [`Self::future_cash_forecast`]; the persisted runs feed the reproducibility
    /// guarantee + later consumers (the chart, backtest, invalidation).
    ///
    /// # Errors
    /// [`DbError`] on a read/write failure or a forecast arithmetic failure.
    pub fn generate_and_persist_forecast(&self, horizon_days: u32) -> Result<Uuid, DbError> {
        self.persist_forecast_at(Utc::now(), horizon_days)
    }

    /// [`Self::generate_and_persist_forecast`] with an explicit `as_of` — the
    /// reproducibility seam (a fixed instant gives a deterministic run).
    fn persist_forecast_at(
        &self,
        as_of: DateTime<Utc>,
        horizon_days: u32,
    ) -> Result<Uuid, DbError> {
        let mut guard = self.lock();
        let tx = guard.conn.transaction()?;
        let (snapshot_id, content_hash) = forecast_persist::capture_snapshot(&tx)?;
        let view = forecast::compute(&tx, as_of, horizon_days, &[])?;
        let run_id = forecast_persist::persist_run_and_rows(
            &tx,
            &as_of.to_rfc3339(),
            horizon_days,
            snapshot_id,
            &content_hash,
            "layer1_deterministic",
            &view,
        )?;
        tx.commit()?;
        Ok(run_id)
    }

    /// The horizon for the daily-on-open persisted run (ADR 0026 §15): the maximum
    /// user-facing horizon (1Y), so the snapshot holds the fullest forward record
    /// for actualization to score any sub-window against. Independent of the
    /// dashboard default (90d) and not part of the dedup key.
    const DAILY_PERSIST_HORIZON_DAYS: u32 = 365;

    /// Activate the persisted forecast pipeline on vault open (ADR 0026 §15,
    /// personal-cfo-5ie.3). Persists at most **one** run per `(input content_hash,
    /// calendar day)`: if a run already exists today for the current input state it
    /// is a no-op. Returns the new run id, or `None` when deduped. Called once after
    /// unlock so the actualization loop (§9, `46jq`) accrues the time-spanning run
    /// history it scores against; the on-demand dashboard forecast is untouched.
    ///
    /// # Errors
    /// [`DbError`] on a read/write failure or a forecast arithmetic failure.
    pub fn persist_daily_forecast(&self) -> Result<Option<Uuid>, DbError> {
        self.persist_daily_forecast_at(Utc::now(), Self::DAILY_PERSIST_HORIZON_DAYS)
    }

    /// Count persisted forecast runs (ADR 0026 §3/§15). The observability seam for
    /// the daily-on-open activation and the read entry point the actualization loop
    /// (`46jq`) builds on.
    ///
    /// # Errors
    /// [`DbError`] on a read failure.
    pub fn persisted_forecast_run_count(&self) -> Result<u64, DbError> {
        let conn = self.read_connection()?;
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM forecast_runs", [], |r| r.get(0))?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    /// [`Self::persist_daily_forecast`] with an explicit `as_of` + horizon — the
    /// deterministic test seam. The dedup guard and the write share one transaction
    /// so a concurrent open cannot slip a duplicate run between the check and insert.
    fn persist_daily_forecast_at(
        &self,
        as_of: DateTime<Utc>,
        horizon_days: u32,
    ) -> Result<Option<Uuid>, DbError> {
        let mut guard = self.lock();
        let tx = guard.conn.transaction()?;
        let (snapshot_id, content_hash) = forecast_persist::capture_snapshot(&tx)?;
        // Run-level dedup: skip when a run for this input-state already exists today.
        // `generated_at` is RFC 3339, so its first 10 chars are the `YYYY-MM-DD` day.
        let today = as_of.format("%Y-%m-%d").to_string();
        let already: bool = tx.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM forecast_runs
                 WHERE assumptions_hash = ?1 AND substr(generated_at, 1, 10) = ?2
             )",
            params![content_hash, today],
            |r| r.get(0),
        )?;
        if already {
            return Ok(None);
        }
        let view = forecast::compute(&tx, as_of, horizon_days, &[])?;
        let run_id = forecast_persist::persist_run_and_rows(
            &tx,
            &as_of.to_rfc3339(),
            horizon_days,
            snapshot_id,
            &content_hash,
            "layer1_deterministic",
            &view,
        )?;
        tx.commit()?;
        Ok(Some(run_id))
    }

    /// Import `bytes` as an encrypted attachment (ADR 0023; `personal-cfo-5ymg8.6`): derive the keyed
    /// storage id, encrypt under a fresh per-blob key wrapped by the DEK, write the ciphertext to
    /// `<vault>/blobs/` (never the OS temp dir), stage the crypto fields in `attachment_staging`, and
    /// create the metadata row by issuing `CreateAttachment` (class 1: it replicates). Identical
    /// bytes dedup to the existing attachment, and a blob this device already keeps for these bytes
    /// (a retained staging, a staged peer artifact, or only the base image) is reused under its own
    /// key, never overwritten. The bytes are not linked to any entity yet: call
    /// [`link_attachment`](Self::link_attachment), or use
    /// [`attach_document`](Self::attach_document), which does both in one correlation group.
    ///
    /// # Errors
    /// [`DbError::KeyUnavailable`] in passphrase mode; [`DbError::Crypto`] /
    /// [`DbError::Io`] / [`DbError::Sqlite`] on encrypt / write / insert; whatever the command
    /// refuses with.
    pub fn import_attachment(
        &self,
        bytes: &[u8],
        mime_type: Option<&str>,
        original_filename: Option<&str>,
    ) -> Result<core_ledger::AttachmentId, DbError> {
        Ok(self
            .import_attachment_as(
                bytes,
                mime_type,
                original_filename,
                connectors::local_meta(ActorType::User, "user"),
            )?
            .0)
    }

    /// Import `bytes` as an attachment and link it to the entity in one user action: the
    /// `CreateAttachment` and the `LinkAttachment` share one correlation id and the link is caused by
    /// the create, so a rebase queues or replays them together. Bytes this device already stores
    /// (live) need no Create and are only linked.
    ///
    /// # Errors
    /// As [`import_attachment`](Self::import_attachment) and [`link_attachment`](Self::link_attachment).
    pub fn attach_document(
        &self,
        bytes: &[u8],
        mime_type: Option<&str>,
        original_filename: Option<&str>,
        entity_kind: &str,
        entity_id: uuid::Uuid,
    ) -> Result<core_ledger::AttachmentId, DbError> {
        let create_meta = connectors::local_meta(ActorType::User, "user");
        let correlation_id = create_meta.correlation_id;
        let (id, created_by) =
            self.import_attachment_as(bytes, mime_type, original_filename, create_meta)?;
        let mut link_meta = connectors::local_meta(ActorType::User, "user");
        link_meta.correlation_id = correlation_id;
        link_meta.causation_id = created_by;
        self.dispatch(
            link_meta,
            WriteCommand::LinkAttachment {
                attachment_id: id,
                entity_kind: entity_kind.to_owned(),
                entity_id,
            },
        )?;
        Ok(id)
    }

    /// [`import_attachment`](Self::import_attachment) with the metadata of the Create supplied.
    /// Returns the attachment id and, when a Create was issued, its command id (`None` for bytes
    /// already stored by a live attachment).
    fn import_attachment_as(
        &self,
        bytes: &[u8],
        mime_type: Option<&str>,
        original_filename: Option<&str>,
        meta: CommandMeta,
    ) -> Result<(core_ledger::AttachmentId, Option<Uuid>), DbError> {
        let dek = self.dek()?;
        let storage_id = vault_crypto::storage_id(dek, bytes);
        let dir = attachments::blobs_dir(&self.path);
        let id = core_ledger::AttachmentId::new();
        let to_db = |error: sync_materialize::MaterializeError| match error {
            sync_materialize::MaterializeError::Local(error) => error,
            _ => DbError::SelfTestFailed(
                "the blob this device stores for these bytes does not match them".to_owned(),
            ),
        };
        {
            let guard = self.lock();
            if guard.state != WorkerState::Healthy {
                return Err(DbError::WorkerUnavailable(guard.state));
            }
            // Live dedup is decided on metadata (not file existence) under the writer lock, so the
            // check and the staging insert cannot race.
            if let Some(existing) =
                attachments::find_id_by_storage_id(&guard.conn, storage_id.as_str())?
            {
                return Ok((existing, None));
            }
            let sid = storage_id.as_str();
            // A file under this name that a staging or the base image still names is the same bytes
            // under another key: reuse it, never overwrite it (a rebase rolls back to rows that
            // hold that key).
            let holder = if dir.join(sid).exists() {
                match sync_materialize::holder_of(&guard.conn, sid, 0, &[0; 32]).map_err(to_db)? {
                    Some(holder) => Some(holder),
                    None => self.image_holder(sid).map_err(to_db)?,
                }
            } else {
                None
            };
            let fields = if let Some(holder) = holder {
                holder.check_blob(dek, &dir, sid, bytes).map_err(to_db)?;
                holder.staged_copy(sid, bytes.len() as u64, mime_type.map(str::to_owned))
            } else {
                let content_key = vault_crypto::generate_content_key()?;
                let blob = vault_crypto::encrypt_blob(&content_key, bytes)?;
                let wrapped = vault_crypto::wrap_content_key(dek, &content_key)?;
                attachments::write_blob(&dir, &storage_id, &blob.ciphertext)?;
                sync_artifacts::StagedAttachment {
                    storage_id: sid.to_owned(),
                    wrapped_content_key: wrapped.ciphertext,
                    content_key_nonce: wrapped.nonce.to_vec(),
                    content_nonce: blob.nonce.to_vec(),
                    content_alg: attachments::CONTENT_ALG.to_owned(),
                    plaintext_size: bytes.len() as u64,
                    mime_type: mime_type.map(str::to_owned),
                }
            };
            if let Err(error) = attachments::insert_staging(&guard.conn, id, &fields) {
                self.discard_unnamed_blob(&dir, &guard.conn, sid);
                return Err(error);
            }
        }
        let command_id = meta.command_id;
        let issued = self.dispatch(
            meta,
            WriteCommand::CreateAttachment {
                attachment_id: id,
                original_filename: original_filename.map(str::to_owned),
                mime_type: mime_type.map(str::to_owned),
                size_bytes: bytes.len() as u64,
            },
        );
        if let Err(error) = issued {
            // The command did not apply, so nothing names the staging: drop it and the blob it
            // pinned (best effort: the unlock sweeps reclaim what a crash leaves).
            let guard = self.lock();
            let _ = attachments::delete_staging(&guard.conn, id);
            self.discard_unnamed_blob(&dir, &guard.conn, storage_id.as_str());
            return Err(error);
        }
        Ok((id, Some(command_id)))
    }

    /// Remove the blob `name` if nothing names it (best effort, after a failed import). The caller
    /// holds the writer lock.
    fn discard_unnamed_blob(&self, dir: &Path, conn: &rusqlite::Connection, name: &str) {
        if let Ok(keep) = self.blob_keep() {
            let _ = attachments::remove_if_unnamed(dir, conn, &keep, name);
        }
    }

    /// Remove the blob files that nothing names (D7): no `attachments` row and no staged mapping.
    /// They are the ciphertext of a blob whose key was never committed, left by a crash between
    /// writing the file and recording the row. Called once when a vault unlocks, after rotation
    /// recovery. It takes the writer lock, so an import or materialization cannot be between its
    /// file and its row. It does **nothing** while a swap or a rebase is in progress
    /// ([`base_image::swap_or_rebase_in_progress`], the one shared predicate): the new-name blobs
    /// of an interrupted rotation, and any blob that only a rebase's scratch vault, the base image
    /// or the pre-rebase copy names, are not named by the database. It also keeps every blob that the
    /// base image (`sync/base.db`, the rebase rollback target) names, read read-only, and removes
    /// nothing if that image exists and cannot be read. Returns how many files it removed.
    ///
    /// # Errors
    /// [`DbError`] if the worker is unavailable or a file cannot be read or removed.
    pub fn sweep_orphan_blobs(&self) -> Result<usize, DbError> {
        let dir = attachments::blobs_dir(&self.path);
        let guard = self.lock();
        if guard.state != WorkerState::Healthy {
            return Err(DbError::WorkerUnavailable(guard.state));
        }
        let keep = self.blob_keep()?;
        if !keep.hold_all {
            // No import is in flight at unlock: a staging whose Create was never issued (a crash
            // between the import's two steps) names a blob no row will ever claim.
            attachments::clear_orphan_staging(&guard.conn)?;
        }
        attachments::sweep_orphans(&dir, &guard.conn, &keep)
    }

    /// What keeps a blob besides the rows and stagings of this database (see
    /// [`attachments::BlobKeep`]): a swap or a rebase in progress, and the blobs the base image
    /// (the rollback target of a rebase, `bxsbz.7`) names. A blob that only the base image names (an
    /// attachment deleted here after the base was taken) must survive. If the image exists and
    /// cannot be read, the error stops the removal: it fails closed. The caller holds the writer lock.
    pub(crate) fn blob_keep(&self) -> Result<attachments::BlobKeep, DbError> {
        if base_image::swap_or_rebase_in_progress(&self.path) {
            return Ok(attachments::BlobKeep {
                hold_all: true,
                ..attachments::BlobKeep::default()
            });
        }
        let base = base_image::base_image_path(&self.path);
        let image = if base.exists() {
            let image = self
                .key
                .open_image(&base, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            attachments::names_in_image(&image)?
        } else {
            std::collections::HashSet::new()
        };
        Ok(attachments::BlobKeep {
            hold_all: false,
            image,
        })
    }

    /// The holder of the blob `storage_id` in the base image, if the image exists and names it: the
    /// crypto fields of its row or staging, read-only, for a reuse of a blob only the image keeps.
    /// If the image exists and cannot be read this fails (it never answers "no holder" for an image
    /// it could not read, which would let a caller overwrite the blob under a new key). The caller
    /// holds the writer lock.
    pub(crate) fn image_holder(
        &self,
        storage_id: &str,
    ) -> Result<Option<sync_materialize::Holder>, sync_materialize::MaterializeError> {
        let base = base_image::base_image_path(&self.path);
        if !base.exists() {
            return Ok(None);
        }
        let image = self
            .key
            .open_image(&base, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        sync_materialize::image_holder_of(&image, storage_id)
    }

    /// Link an imported attachment to a domain entity (many-to-many), bumping its reference count,
    /// by issuing `LinkAttachment` (class 1).
    ///
    /// # Errors
    /// [`DbError`] if the worker is unavailable or the write fails; the command's refusal when the
    /// attachment or the entity does not exist or the entity kind cannot carry one.
    pub fn link_attachment(
        &self,
        attachment_id: core_ledger::AttachmentId,
        entity_kind: &str,
        entity_id: uuid::Uuid,
    ) -> Result<(), DbError> {
        self.dispatch(
            connectors::local_meta(ActorType::User, "user"),
            WriteCommand::LinkAttachment {
                attachment_id,
                entity_kind: entity_kind.to_owned(),
                entity_id,
            },
        )?;
        Ok(())
    }

    /// The attachments linked to a domain entity (metadata only — no bytes).
    ///
    /// # Errors
    /// [`DbError`] if the read fails.
    pub fn attachments_for(
        &self,
        entity_kind: &str,
        entity_id: uuid::Uuid,
    ) -> Result<Vec<AttachmentMeta>, DbError> {
        attachments::list_for(&self.read_connection()?, entity_kind, entity_id)
    }

    /// The raw imported source fields behind a committed transaction (ADR 0045 §2):
    /// every column the importer captured, resolved through the `created_from`
    /// provenance link to its `source_record`'s `normalized_json`. `None` for a
    /// manually-entered transaction (no import provenance). Fields are key-sorted
    /// (the `normalized_json` object is deserialized into a `BTreeMap`).
    pub fn imported_transaction_fields(
        &self,
        transaction_id: uuid::Uuid,
    ) -> Result<Option<ImportedTransactionFields>, DbError> {
        let conn = self.read_connection()?;
        let row = conn
            .query_row(
                "SELECT sr.normalized_json, sb.source_type, sb.imported_at
                   FROM source_provenance_links spl
                   JOIN source_records sr ON sr.id = spl.source_record_id
                   JOIN source_batches sb ON sb.id = sr.source_batch_id
                  WHERE spl.entity_type = 'ledger_transaction'
                    AND spl.entity_id = ?1
                    AND spl.relationship = 'created_from'
                  ORDER BY spl.id
                  LIMIT 1",
                params![transaction_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((normalized_json, source_type, imported_at)) = row else {
            return Ok(None);
        };
        Ok(Some(ImportedTransactionFields {
            source_type,
            imported_at,
            fields: parse_normalized_fields(&normalized_json),
        }))
    }

    /// Decrypt and return an attachment's plaintext bytes **in memory** — the
    /// plaintext never touches disk outside the vault (ADR 0023).
    ///
    /// # Errors
    /// [`DbError::KeyUnavailable`] in passphrase mode;
    /// [`DbError::AttachmentNotFound`] if the id is unknown; [`DbError::Crypto`] /
    /// [`DbError::Io`] on unwrap / read / decrypt.
    pub fn read_attachment_bytes(
        &self,
        attachment_id: core_ledger::AttachmentId,
    ) -> Result<Vec<u8>, DbError> {
        let dek = self.dek()?;
        let dir = attachments::blobs_dir(&self.path);
        let fields = attachments::crypto_fields(&self.read_connection()?, attachment_id)?
            .ok_or(DbError::AttachmentNotFound)?;
        let content_key = vault_crypto::unwrap_content_key(dek, &fields.wrapped)?;
        let blob = attachments::read_blob(&dir, &fields.storage_id, fields.content_nonce)?;
        Ok(vault_crypto::decrypt_blob(&content_key, &blob)?)
    }

    /// The plaintext of attachment `attachment_id` for a producer sealing its artifact: from the live
    /// row, or from the retained `attachment_staging` row when the row is gone
    /// ([`attachments::crypto_fields_retained`]). In memory only, like
    /// [`read_attachment_bytes`](Self::read_attachment_bytes).
    pub(crate) fn read_attachment_bytes_retained(
        &self,
        attachment_id: core_ledger::AttachmentId,
    ) -> Result<Vec<u8>, DbError> {
        let dek = self.dek()?;
        let dir = attachments::blobs_dir(&self.path);
        let (fields, _) =
            attachments::crypto_fields_retained(&self.read_connection()?, attachment_id)?
                .ok_or(DbError::AttachmentNotFound)?;
        let content_key = vault_crypto::unwrap_content_key(dek, &fields.wrapped)?;
        let blob = attachments::read_blob(&dir, &fields.storage_id, fields.content_nonce)?;
        Ok(vault_crypto::decrypt_blob(&content_key, &blob)?)
    }

    /// Remove one link from a domain entity to an attachment, by issuing `UnlinkAttachment`. When
    /// the **last** link is removed the attachment is crypto-shredded: the metadata row (its wrapped
    /// content key) is deleted by the command, and the file is unlinked after the commit once no
    /// other row or staging, no base image and no swap or rebase still names it (two attachments
    /// may share one blob, AC9: it is unreadable only when the last name is gone).
    ///
    /// # Errors
    /// [`DbError`] if the worker is unavailable or a write fails.
    pub fn unlink_attachment(
        &self,
        attachment_id: core_ledger::AttachmentId,
        entity_kind: &str,
        entity_id: uuid::Uuid,
    ) -> Result<(), DbError> {
        let dir = attachments::blobs_dir(&self.path);
        let storage_id: Option<String> = {
            let guard = self.lock();
            if guard.state != WorkerState::Healthy {
                return Err(DbError::WorkerUnavailable(guard.state));
            }
            guard
                .conn
                .query_row(
                    "SELECT storage_id FROM attachments WHERE id = ?1",
                    params![attachment_id.as_uuid()],
                    |r| r.get(0),
                )
                .optional()?
        };
        self.dispatch(
            connectors::local_meta(ActorType::User, "user"),
            WriteCommand::UnlinkAttachment {
                attachment_id,
                entity_kind: entity_kind.to_owned(),
                entity_id,
            },
        )?;
        // After the row (and its wrapped key) is gone the blob is already undecryptable; unlink the
        // ciphertext once no other row, staging or base image names it, checked after the commit and
        // under the writer lock.
        if let Some(storage_id) = storage_id {
            let guard = self.lock();
            if !attachments::row_exists(&guard.conn, attachment_id)? {
                let keep = self.blob_keep()?;
                attachments::remove_if_unnamed(&dir, &guard.conn, &keep, &storage_id)?;
            }
        }
        Ok(())
    }

    /// The raw DEK as a shared handle, for building another vault keyed like this one (the genesis
    /// reconciliation's throwaway replica), or fail if the vault was opened in passphrase mode.
    pub(crate) fn raw_dek(&self) -> Result<std::sync::Arc<Dek>, DbError> {
        match &self.key {
            KeyMaterial::Raw(dek) => Ok(std::sync::Arc::clone(dek)),
            KeyMaterial::Passphrase(_) => Err(DbError::KeyUnavailable),
        }
    }

    /// Borrow the raw DEK, or fail if the vault was opened in passphrase mode —
    /// attachments require the raw key (ADR 0002 / ADR 0023).
    fn dek(&self) -> Result<&Dek, DbError> {
        match &self.key {
            KeyMaterial::Raw(dek) => Ok(dek.as_ref()),
            KeyMaterial::Passphrase(_) => Err(DbError::KeyUnavailable),
        }
    }

    /// A stable content checksum of the commitments projection (proves the
    /// rebuild is deterministic).
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn commitments_checksum(&self) -> Result<u64, DbError> {
        commitments::checksum(&self.read_connection()?)
    }

    /// The vault's identity + configuration (plan §9.2, personal-cfo-2lm).
    ///
    /// # Errors
    /// Returns [`DbError`] if the read connection cannot be opened, or the
    /// singleton `vault_metadata` row is missing or unreadable (a corrupt-vault
    /// signal the state machine, `personal-cfo-tg5`, will consume).
    pub fn vault_metadata(&self) -> Result<VaultMetadata, DbError> {
        read_vault_metadata(&self.read_connection()?)
    }

    /// Number of entries in the operation log.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read connection cannot be opened or the query
    /// fails.
    pub fn operation_count(&self) -> Result<u64, DbError> {
        self.read_connection()?.operation_count()
    }

    /// Full rebuild of the transaction-display read model from canonical tables.
    /// Returns the number of rows written.
    ///
    /// # Errors
    /// Returns [`DbError`] if the projection fails.
    pub fn rebuild_transaction_display(&self) -> Result<u64, DbError> {
        let mut conn = self.read_connection()?;
        projection::rebuild(&mut conn)
    }

    /// Rebuild every class-2 read model that has a full-rebuild entry point (the commitments, the
    /// Money Inbox, the recurring instances and the transaction display) from class-1 state, in
    /// that order. No rebuild reads the operation log to decide which rows exist, so this is the
    /// one definition for an origin, a rebase, and a replica's bootstrap (ADR 0074 section 5,
    /// personal-cfo-1cltt.8). Each model's cursor is set to this device's own `MAX(op_seq)`.
    ///
    /// # Errors
    /// Returns [`DbError`] if a rebuild fails.
    pub(crate) fn rebuild_class_2(&self) -> Result<(), DbError> {
        self.rebuild_commitments()?;
        self.rebuild_money_inbox()?;
        self.rebuild_recurring_instances()?;
        self.rebuild_transaction_display()?;
        Ok(())
    }

    /// Incrementally project new operations into the transaction-display read
    /// model. Returns the number of rows upserted.
    ///
    /// # Errors
    /// Returns [`DbError`] if the projection fails.
    pub fn project_transaction_display_incremental(&self) -> Result<u64, DbError> {
        let mut conn = self.read_connection()?;
        projection::incremental(&mut conn)
    }

    /// All transaction-display rows in deterministic order.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn transaction_display_rows(&self) -> Result<Vec<TransactionDisplayRow>, DbError> {
        projection::read_rows(&self.read_connection()?)
    }

    /// A stable content checksum of the transaction-display read model.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn transaction_display_checksum(&self) -> Result<u64, DbError> {
        projection::checksum(&self.read_connection()?)
    }

    /// The transaction-display projection cursor (last applied op-log sequence).
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn transaction_projection_cursor(&self) -> Result<i64, DbError> {
        projection::cursor(&self.read_connection()?)
    }

    /// Verify the writer connection is configured per policy.
    ///
    /// # Errors
    /// Returns [`DbError::SelfTestFailed`] if journal mode is not WAL, or a
    /// SQLite error if a pragma cannot be read.
    pub fn self_test(&self) -> Result<SelfTestReport, DbError> {
        let guard = self.lock();
        let journal_mode: String = guard
            .conn
            .pragma_query_value(None, "journal_mode", |r| r.get(0))?;
        let busy_timeout_ms: i64 = guard
            .conn
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))?;
        let journal_size_limit: i64 =
            guard
                .conn
                .pragma_query_value(None, "journal_size_limit", |r| r.get(0))?;
        let report = SelfTestReport {
            journal_mode,
            busy_timeout_ms,
            journal_size_limit,
        };
        if !report.journal_mode.eq_ignore_ascii_case("wal") {
            return Err(DbError::SelfTestFailed(format!(
                "journal_mode is {}, expected wal",
                report.journal_mode
            )));
        }
        Ok(report)
    }

    /// Whether `PRAGMA integrity_check` reports `ok` — the vault database is not
    /// corrupt. Part of the vault health check (personal-cfo-n9w); the strongest
    /// signal for a vault holding real data. A query failure reads as not-ok.
    #[must_use]
    pub fn integrity_ok(&self) -> bool {
        let guard = self.lock();
        guard
            .conn
            .query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
            .map(|result| result.eq_ignore_ascii_case("ok"))
            .unwrap_or(false)
    }

    /// Whether every stored attachment's encrypted blob is present under `blobs/` —
    /// the attachment manifest matches the blob store (personal-cfo-n9w). A missing
    /// blob (deleted/lost file) means an attachment can no longer be decrypted.
    ///
    /// # Errors
    /// Returns [`DbError`] on a read failure.
    pub fn attachments_consistent(&self) -> Result<bool, DbError> {
        let dir = self.blobs_dir();
        let guard = self.lock();
        let mut stmt = guard.conn.prepare("SELECT storage_id FROM attachments")?;
        let storage_ids: Vec<String> = stmt
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        drop(stmt);
        Ok(storage_ids.iter().all(|sid| dir.join(sid).exists()))
    }

    /// The schema version this worker migrated the vault to (the highest applied
    /// migration). Used by the vault health check to assert schema coherence.
    #[must_use]
    pub fn schema_version(&self) -> i64 {
        self.schema_version
    }

    /// The linked SQLCipher version string (`PRAGMA cipher_version`), e.g.
    /// `"4.20.0 community"`. Pinned in `docs/architecture/stack.md`; the
    /// cross-version vault test (personal-cfo-7igv) asserts it so a silent
    /// SQLCipher upgrade that could break vault compatibility (risk
    /// personal-cfo-aia0) fails CI instead of shipping.
    ///
    /// # Errors
    /// [`DbError::SelfTestFailed`] if the pragma returns no row (a non-SQLCipher
    /// SQLite build), or [`DbError::Sqlite`] if it cannot be read.
    pub fn cipher_version(&self) -> Result<String, DbError> {
        let guard = self.lock();
        let version: Option<String> = guard
            .conn
            .query_row("PRAGMA cipher_version", [], |r| r.get(0))
            .optional()?;
        version.ok_or_else(|| {
            DbError::SelfTestFailed(
                "PRAGMA cipher_version returned no row (not a SQLCipher build)".to_owned(),
            )
        })
    }

    /// Append an immutable audit event (personal-cfo-n7bo). For non-financial
    /// security/compliance events — e.g. the onboarding no-reset-warning
    /// acknowledgement — which do not belong in the entity-scoped financial
    /// `operation_log`. Carries the command + correlation provenance from `meta`
    /// and a timestamp; the table is append-only (UPDATE/DELETE abort).
    ///
    /// # Errors
    /// [`DbError::Sqlite`] on a write failure.
    pub fn record_audit_event(&self, meta: &CommandMeta, event_type: &str) -> Result<(), DbError> {
        let guard = self.lock();
        guard.conn.execute(
            "INSERT INTO audit_events (id, event_type, command_id, correlation_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                Uuid::now_v7(),
                event_type,
                meta.command_id,
                meta.correlation_id,
                Utc::now().to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    /// The number of recorded audit events of `event_type`. Lets onboarding (and
    /// tests) confirm the no-reset-warning acknowledgement was persisted.
    ///
    /// # Errors
    /// [`DbError::Sqlite`] on a read failure.
    pub fn audit_event_count(&self, event_type: &str) -> Result<u64, DbError> {
        let n: i64 = self.read_connection()?.query_row(
            "SELECT COUNT(*) FROM audit_events WHERE event_type = ?1",
            [event_type],
            |r| r.get(0),
        )?;
        Ok(u64::try_from(n).unwrap_or(0))
    }

    /// Set one household preference through [`WriteCommand::SetUserSetting`] (ADR 0074 Decision 5,
    /// personal-cfo-5ymg8.7): `key` is a `user.*` key of the registry (the `*_KEY` constants) and
    /// `value` is in the form its writer produces. This is the only way a `user.*` row is written.
    ///
    /// # Errors
    /// [`DbError::Rejected`] (`PayloadInvalid`) for a key outside the registry or a value it does
    /// not accept.
    pub fn set_user_setting(&self, key: &str, value: &str) -> Result<(), DbError> {
        self.dispatch(
            connectors::local_meta(ActorType::User, "user"),
            WriteCommand::SetUserSetting {
                key: key.to_owned(),
                value: value.to_owned(),
            },
        )?;
        Ok(())
    }

    /// Upsert a DEVICE setting (personal-cfo-p5g; ADR 0074 Decision 5). `device.*` settings are
    /// class 3: node-local configuration that never replicates, so — like `vault_metadata` and
    /// `audit_events` — they bypass the `WriteCommand` bus. A household preference (`user.*`) is
    /// class 1 and goes through [`DbWorker::set_user_setting`]; this refuses any key that does not
    /// begin with `device.`.
    ///
    /// # Errors
    /// [`DbError::SettingScope`] if `key` does not begin with `device.`;
    /// [`DbError::SettingScope`] if it begins with `device.sync_`, which only
    /// [`crate::sync_switch`] writes;
    /// [`DbError::ReplicatedKeyTooLong`] if `key` is longer than [`MAX_SETTING_KEY_BYTES`]
    /// (the key is the table's primary key, so its width is bounded; it is never truncated), or
    /// [`DbError::Sqlite`] on a write failure.
    pub fn set_device_setting(&self, key: &str, value: &str) -> Result<(), DbError> {
        if !key.starts_with("device.") {
            return Err(DbError::SettingScope);
        }
        if key.starts_with("device.sync_") {
            return Err(DbError::SettingScope);
        }
        if key.len() > MAX_SETTING_KEY_BYTES {
            return Err(DbError::ReplicatedKeyTooLong { table: "settings" });
        }
        let guard = self.lock();
        guard.conn.execute(
            "INSERT INTO settings (key, value, value_schema_version, updated_at)
             VALUES (?1, ?2, 1, ?3)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value,
                 updated_at = excluded.updated_at",
            params![key, value, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    /// File-level dedupe (ADR 0014 §3): the id of an already-imported batch with
    /// this whole-file `fingerprint`, if any — an exact re-upload can be skipped.
    ///
    /// A batch counts while one of its committed rows survives in the ledger
    /// (not voided). It also counts while a row is still flagged for review in
    /// the Money Inbox, unless the user has voided any of its committed rows
    /// (personal-cfo-yl5): re-uploading a file whose rows are all awaiting
    /// review must not flag them all again, but voiding an import's rows means
    /// the user deleted it, and re-uploading the same file is then a deliberate
    /// restore, not an accidental duplicate (feedback 2026-07-03). Skipped rows
    /// keep nothing counted. ADR 0008 §5 addendum.
    pub fn batch_with_fingerprint(&self, fingerprint: &str) -> Result<Option<Uuid>, DbError> {
        let conn = self.read_connection()?;
        // The class-1 check, which every device holds: a file-row identity of this file whose
        // transaction is still active (`personal-cfo-0g528.3`, ADR 0074 Addendum J item 6). A fallback
        // fingerprint has no section-12 form and so no identity. A voided identity does not count
        // here: a re-upload of an all-voided file keeps today's behavior until the restore question.
        if let Ok(parsed) = core_ids::FileFingerprint::parse(fingerprint) {
            let held: Option<Uuid> = conn
                .query_row(
                    "SELECT sr.source_batch_id
                       FROM import_identities i
                       JOIN ledger_transactions lt ON lt.id = i.transaction_id
                       JOIN source_provenance_links pl
                         ON pl.entity_type = 'ledger_transaction' AND pl.entity_id = lt.id
                        AND pl.relationship = 'created_from'
                       JOIN source_records sr ON sr.id = pl.source_record_id
                      WHERE i.kind = 'file' AND i.file_fingerprint = ?1 AND lt.voided_at IS NULL
                      ORDER BY i.row_ordinal, i.identity_id
                      LIMIT 1",
                    [parsed.as_bytes().as_slice()],
                    |r| r.get(0),
                )
                .optional()?;
            if held.is_some() {
                return Ok(held);
            }
        }
        // The local check, over the staging this device holds, beside it: a file whose rows are all
        // flagged counts as already imported here, which no identity records.
        conn.query_row(
            "SELECT sb.id FROM source_batches sb
                  WHERE sb.file_fingerprint = ?1
                    AND sb.status IN ('committed', 'partially_committed')
                    AND (
                      EXISTS (
                        SELECT 1 FROM staged_transactions st
                        JOIN source_records sr ON sr.id = st.source_record_id
                        JOIN ledger_transactions lt ON lt.id = st.committed_transaction_id
                         WHERE sr.source_batch_id = sb.id
                           AND st.commit_status = 'committed'
                           AND lt.voided_at IS NULL
                      )
                      OR (
                        EXISTS (
                          SELECT 1 FROM staged_transactions st
                          JOIN source_records sr ON sr.id = st.source_record_id
                           WHERE sr.source_batch_id = sb.id
                             AND st.commit_status = 'flagged'
                        )
                        AND NOT EXISTS (
                          SELECT 1 FROM staged_transactions st
                          JOIN source_records sr ON sr.id = st.source_record_id
                          JOIN ledger_transactions lt ON lt.id = st.committed_transaction_id
                           WHERE sr.source_batch_id = sb.id
                             AND st.commit_status = 'committed'
                             AND lt.voided_at IS NOT NULL
                        )
                      )
                    )
                  LIMIT 1",
            params![fingerprint],
            |r| r.get::<_, Uuid>(0),
        )
        .optional()
        .map_err(DbError::from)
    }

    /// Persist a parser run for `batch_id` from a [`ParserRunReport`]
    /// (personal-cfo-hs9). Scratch metadata — like settings/audit events it
    /// bypasses the command bus.
    pub fn record_parser_run(
        &self,
        batch_id: Uuid,
        report: &ParserRunReport,
    ) -> Result<(), DbError> {
        let now = Utc::now().to_rfc3339();
        let mut guard = self.lock();
        if guard.state != WorkerState::Healthy {
            return Err(DbError::WorkerUnavailable(guard.state));
        }
        let tx = guard.conn.transaction()?;
        let run_id = ingestion::record_parser_run(
            &tx,
            &ingestion::NewParserRun {
                source_batch_id: batch_id,
                parser_name: report.plugin_id,
                parser_version: &report.plugin_version,
                bytes_in: i64::try_from(report.bytes_in).unwrap_or(i64::MAX),
                records_out: i64::try_from(report.records_out).unwrap_or(i64::MAX),
                status: report.status.as_str(),
                limit_hit: report.limit_hit.as_deref(),
                finished_at: Some(&now),
            },
        )?;
        let input = private_import::DirectInput::begin(&tx, batch_id, "record_parser_run")?;
        input.child("parser_run", batch_id, run_id)?;
        tx.commit()?;
        Ok(())
    }

    /// Bulk-stage a parsed batch (personal-cfo-cmx): insert its source_records +
    /// staged transactions/accounts/balances in one transaction, all proposed
    /// against `target_account`. Returns the new staged-transaction ids (commit
    /// them with `CommitStaged`). Staging is scratch, so this bypasses the command
    /// bus; the audited writes are the per-transaction commits.
    pub fn stage_parsed_batch(
        &self,
        batch_id: Uuid,
        batch: &ParsedBatch,
        target_account: Uuid,
    ) -> Result<Vec<Uuid>, DbError> {
        self.stage_file_batch(
            batch_id,
            batch,
            &FileImportTarget::Single(target_account),
            None,
        )
        .map(|(staged, _)| staged)
    }

    /// Bulk-stage a parsed file whose rows span several accounts
    /// (personal-cfo-tulv, e.g. a YNAB register export): each row lands in
    /// the real account `account_map` gives its source account label
    /// (`ParsedTransaction::external_account`), the file-import sibling of
    /// [`Self::stage_sync_batch`]. A row whose label is absent from the map
    /// — the user chose not to import that account — is **not staged**, and
    /// its count is returned so the caller reports it rather than silently
    /// dropping it (ADR 0014 §3); it never falls into some other account.
    /// Staged accounts carry the map's answer as `matched_account_id`
    /// (`None` = in the file, not imported).
    ///
    /// # Errors
    /// [`DbError::Sqlite`] on a write failure.
    pub fn stage_parsed_batch_routed(
        &self,
        batch_id: Uuid,
        batch: &ParsedBatch,
        account_map: &std::collections::BTreeMap<String, Uuid>,
    ) -> Result<(Vec<Uuid>, usize), DbError> {
        self.stage_file_batch(
            batch_id,
            batch,
            &FileImportTarget::Routed(account_map),
            None,
        )
    }

    /// Stage the file, counting unmapped rows. For a held upload, dispatch
    /// Raise after staging commits, bound to this exact batch and member tail.
    ///
    /// # Errors
    /// Staging or dispatch errors, including a changed upload at dispatch.
    pub fn stage_file_batch(
        &self,
        batch_id: Uuid,
        batch: &ParsedBatch,
        target: &FileImportTarget<'_>,
        raise: Option<(CommandMeta, String)>,
    ) -> Result<(Vec<Uuid>, usize), DbError> {
        let route = |label: Option<&str>| match target {
            FileImportTarget::Single(account) => Some(*account),
            FileImportTarget::Routed(map) => label.and_then(|key| map.get(key)).copied(),
        };
        let mut guard = self.lock();
        if guard.state != WorkerState::Healthy {
            return Err(DbError::WorkerUnavailable(guard.state));
        }
        let tx = guard.conn.transaction()?;
        let input = private_import::DirectInput::begin(&tx, batch_id, "stage_parsed_batch")?;
        for acct in &batch.accounts {
            let id = ingestion::stage_account(
                &tx,
                &ingestion::NewStagedAccount {
                    source_batch_id: batch_id,
                    external_name: acct.external_name.as_deref(),
                    external_number_hash: acct.external_number_hash.as_deref(),
                    proposed_subtype: acct.proposed_subtype.as_deref(),
                    matched_account_id: route(acct.external_id.as_deref()),
                },
            )?;
            input.child("staged_account", batch_id, id)?;
        }
        let mut staged = Vec::new();
        let mut not_routed = 0_usize;
        let mut ordinal = ingestion::last_row_ordinal(&tx, batch_id)?;
        for rec in &batch.records {
            let txn_account = rec
                .transaction
                .as_ref()
                .map(|t| route(t.external_account.as_deref()));
            let bal_account = rec
                .balance
                .as_ref()
                .map(|b| route(b.external_account.as_deref()));
            if matches!(txn_account, Some(None)) || matches!(bal_account, Some(None)) {
                not_routed += 1;
                continue;
            }
            // insert_source_record dedupes on (batch, source_hash) and returns
            // the EFFECTIVE id — staged rows must reference that, never a
            // freshly-minted id that was not inserted.
            let requested = Uuid::now_v7();
            let record_id = ingestion::insert_source_record(
                &tx,
                requested,
                &ingestion::NewSourceRecord {
                    source_batch_id: batch_id,
                    external_id: rec.external_id.as_deref(),
                    source_hash: &rec.source_hash,
                    normalized_json: &rec.normalized_json,
                    parse_confidence_bps: rec.parse_confidence_bps.map(i64::from),
                },
                &Utc::now().to_rfc3339(),
            )?;
            input.record(requested, record_id)?;
            if let (Some(txn), Some(Some(account))) = (&rec.transaction, txn_account) {
                let posted = txn.posted_date.to_string();
                let transaction_date = txn.transaction_date.map(|d| d.to_string());
                ordinal += 1;
                let id = ingestion::stage_transaction(
                    &tx,
                    &ingestion::NewStagedTransaction {
                        source_record_id: record_id,
                        proposed_account_id: Some(account),
                        posted_at: &posted,
                        transaction_date: transaction_date.as_deref(),
                        amount_minor: txn.amount.minor_units(),
                        currency: txn.amount.currency().code(),
                        normalized_merchant: txn.normalized_merchant.as_deref(),
                        description: txn.description.as_deref(),
                        imported_category: txn.category.as_deref(),
                        txn_fingerprint: &txn.txn_fingerprint,
                        row_ordinal: ordinal,
                    },
                )?;
                input.child("staged_transaction", record_id, id)?;
                staged.push(id);
            }
            if let (Some(bal), Some(Some(account))) = (&rec.balance, bal_account) {
                let observed = bal.observed_at.to_string();
                let id = ingestion::stage_balance(
                    &tx,
                    &ingestion::NewStagedBalance {
                        source_record_id: record_id,
                        account_ref: Some(account),
                        observed_at: &observed,
                        balance_minor: bal.amount.minor_units(),
                        currency: bal.amount.currency().code(),
                    },
                )?;
                input.child("staged_balance", record_id, id)?;
            }
        }
        let held = if let Some((meta, fingerprint)) = raise {
            let cursor = input.cursor()?.ok_or(DbError::PrivateImportHistory)?;
            Some((meta, fingerprint, cursor))
        } else {
            None
        };
        tx.commit()?;
        #[cfg(test)]
        let interleave = guard.after_sync_staging.take();
        drop(guard);
        if let Some((meta, file_fingerprint, cursor)) = held {
            #[cfg(test)]
            if let Some(append) = interleave {
                append(self, batch_id);
            }
            self.dispatch_with_effect(
                meta,
                WriteCommand::RaiseRestoreQuestion { file_fingerprint },
                Fault::None,
                Some(LocalEffect::Raise(batch_id, cursor)),
            )?;
        }
        Ok((staged, not_routed))
    }

    /// Bulk-stage a connector sync batch (personal-cfo-gglk): like
    /// [`Self::stage_parsed_batch`], but each record resolves its account
    /// through `account_map` — connector-core account key → real account —
    /// instead of a single target. Records whose external account is unmapped
    /// (or absent) are **not staged**; their count is returned so the caller
    /// surfaces them rather than silently dropping data (ADR 0014 §3 ethos).
    /// Staged accounts carry the map's answer as `matched_account_id`
    /// (`None` = discovered but unmapped).
    ///
    /// # Errors
    /// [`DbError::Sqlite`] on a write failure.
    pub fn stage_sync_batch(
        &self,
        batch_id: Uuid,
        batch: &ParsedBatch,
        account_map: &std::collections::BTreeMap<String, Uuid>,
    ) -> Result<(Vec<connectors::StagedSyncTxn>, usize), DbError> {
        let mut guard = self.lock();
        if guard.state != WorkerState::Healthy {
            return Err(DbError::WorkerUnavailable(guard.state));
        }
        let tx = guard.conn.transaction()?;
        let input = private_import::DirectInput::begin(&tx, batch_id, "stage_sync_batch")?;
        for acct in &batch.accounts {
            let mapped = acct
                .external_id
                .as_deref()
                .and_then(|key| account_map.get(key))
                .copied();
            let id = ingestion::stage_account(
                &tx,
                &ingestion::NewStagedAccount {
                    source_batch_id: batch_id,
                    external_name: acct.external_name.as_deref(),
                    external_number_hash: acct.external_number_hash.as_deref(),
                    proposed_subtype: acct.proposed_subtype.as_deref(),
                    matched_account_id: mapped,
                },
            )?;
            input.child("staged_account", batch_id, id)?;
        }
        let mut staged = Vec::new();
        let mut skipped_unmapped = 0_usize;
        let mut ordinal = ingestion::last_row_ordinal(&tx, batch_id)?;
        let mut promotions = Vec::new();
        for rec in &batch.records {
            // Resolve the record's account up front: a record with no mapped
            // account cannot be staged (the commit path requires one).
            let record_account =
                |external: Option<&str>| external.and_then(|key| account_map.get(key)).copied();
            let txn_account = rec
                .transaction
                .as_ref()
                .and_then(|t| record_account(t.external_account.as_deref()));
            let bal_account = rec
                .balance
                .as_ref()
                .and_then(|b| record_account(b.external_account.as_deref()));
            if rec.transaction.as_ref().is_some() && txn_account.is_none()
                || rec.balance.as_ref().is_some() && bal_account.is_none()
            {
                skipped_unmapped += 1;
                continue;
            }

            let requested = Uuid::now_v7();
            let record_id = ingestion::insert_source_record(
                &tx,
                requested,
                &ingestion::NewSourceRecord {
                    source_batch_id: batch_id,
                    external_id: rec.external_id.as_deref(),
                    source_hash: &rec.source_hash,
                    normalized_json: &rec.normalized_json,
                    parse_confidence_bps: rec.parse_confidence_bps.map(i64::from),
                },
                &Utc::now().to_rfc3339(),
            )?;
            input.record(requested, record_id)?;
            if let (Some(txn), Some(account)) = (&rec.transaction, txn_account) {
                let posted = txn.posted_date.to_string();
                let transaction_date = txn.transaction_date.map(|d| d.to_string());
                ordinal += 1;
                let id = ingestion::stage_transaction(
                    &tx,
                    &ingestion::NewStagedTransaction {
                        source_record_id: record_id,
                        proposed_account_id: Some(account),
                        posted_at: &posted,
                        transaction_date: transaction_date.as_deref(),
                        amount_minor: txn.amount.minor_units(),
                        currency: txn.amount.currency().code(),
                        normalized_merchant: txn.normalized_merchant.as_deref(),
                        description: txn.description.as_deref(),
                        imported_category: txn.category.as_deref(),
                        txn_fingerprint: &txn.txn_fingerprint,
                        row_ordinal: ordinal,
                    },
                )?;
                input.child("staged_transaction", record_id, id)?;
                staged.push(connectors::StagedSyncTxn {
                    staged_id: id,
                    txn_fingerprint: txn.txn_fingerprint.clone(),
                    account_id: account,
                });
            }
            if let (Some(bal), Some(account)) = (&rec.balance, bal_account) {
                // Stage, then promote in a command transaction (ADR 0027
                // addendum, personal-cfo-yl53): a mapped account's provider
                // balance becomes a balance_observation immediately —
                // last-wins per (account, day), local provenance via the
                // consumed staged row. Provider balances commit
                // regardless of how the batch's transactions later triage.
                // The provider's epoch collapses to a UTC date upstream; an
                // evening sync west of UTC lands "tomorrow". A balance cannot
                // be observed in the household's future, so clamp to the
                // local today — keeping the same-day tie honest (a manual
                // assertion recorded later still wins on created_at). The
                // command's metadata is built here and the clamp reads ITS
                // instant, so the producer and apply judge the same day.
                let meta = connectors::local_meta(ActorType::Importer, "connector");
                let local_today = forecast::household_today_at(&tx, apply::issued_at(&meta))
                    .unwrap_or_else(|_| apply::issued_at(&meta).date_naive());
                let observed = bal.observed_at.min(local_today);
                let staged_bal_id = ingestion::stage_balance(
                    &tx,
                    &ingestion::NewStagedBalance {
                        source_record_id: record_id,
                        account_ref: Some(account),
                        observed_at: &bal.observed_at.to_string(),
                        balance_minor: bal.amount.minor_units(),
                        currency: bal.amount.currency().code(),
                    },
                )?;
                input.child("staged_balance", record_id, staged_bal_id)?;
                // Currency guard (parity with record_balance_assertion and the
                // txn commit path): a cross-currency provider balance must not
                // silently anchor the account. It stays staged, un-promoted.
                let account_currency: Option<String> = tx
                    .query_row(
                        "SELECT currency FROM accounts WHERE id = ?1",
                        [account],
                        |r| r.get(0),
                    )
                    .optional()?;
                if account_currency.as_deref() != Some(bal.amount.currency().code()) {
                    continue;
                }
                // The promotion is a COMMAND on the bus (RecordConnectorBalance), which opens its
                // own transaction, so it runs after this staging transaction commits.
                promotions.push((
                    record_id,
                    staged_bal_id,
                    account,
                    observed,
                    bal.amount,
                    meta,
                ));
            }
        }
        let mut cursor = if promotions.is_empty() {
            None
        } else {
            input.cursor()?
        };
        tx.commit()?;
        #[cfg(test)]
        let after_staging = guard.after_sync_staging.take();
        drop(guard);
        #[cfg(test)]
        if let Some(interleave) = after_staging {
            interleave(self, batch_id);
        }
        // Each command consumes its own staged row atomically. Count only our
        // successful appends; never refresh the plan over an intervening writer.
        for (record, staged, account, observed_at, amount, meta) in promotions {
            let command = WriteCommand::RecordConnectorBalance {
                account_id: AccountId::from_uuid(account),
                observed_at,
                amount,
            };
            let effect = LocalEffect::Promote(private_import::Promotion {
                batch: batch_id,
                record,
                staged,
                cursor,
            });
            match self.dispatch_with_effect(meta, command, Fault::None, Some(effect)) {
                Ok(Outcome::Applied { .. }) => {
                    if let Some(position) = &mut cursor {
                        position.applied();
                    }
                }
                Ok(Outcome::Replayed { .. }) | Err(DbError::Rejected { .. }) => continue,
                Err(other) => return Err(other),
            }
        }
        Ok((staged, skipped_unmapped))
    }

    /// Whether an exact `txn_fingerprint` is already committed (non-voided) at
    /// `account`, excluding `staged_id` itself — the connector re-sync
    /// pre-check (personal-cfo-gglk): a provider-id fingerprint match on an
    /// overlap re-fetch is a CERTAIN duplicate, silently skipped rather than
    /// flagged into the Money Inbox.
    ///
    /// # Errors
    /// [`DbError::Sqlite`] on a read failure.
    pub fn txn_fingerprint_already_committed(
        &self,
        txn_fingerprint: &str,
        account: Uuid,
        excluding_staged_id: Uuid,
    ) -> Result<bool, DbError> {
        let conn = self.read_connection()?;
        ingestion::fingerprint_already_committed(
            &conn,
            txn_fingerprint,
            Some(account),
            excluding_staged_id,
        )
    }

    /// Like [`Self::txn_fingerprint_already_committed`], but also true for a
    /// fingerprint sitting flagged or skipped from an earlier batch — the
    /// connector pre-check (tevp): a rewind re-fetch of an UNRESOLVED (or
    /// deliberately skipped) collision must not mint a fresh inbox item on
    /// every sync. `connection` scopes the certainty to that connection's own
    /// history (personal-cfo-6evt); `None` keeps the type-wide check.
    pub fn txn_fingerprint_already_tracked(
        &self,
        txn_fingerprint: &str,
        account: Uuid,
        excluding_staged_id: Uuid,
        connection: Option<Uuid>,
    ) -> Result<bool, DbError> {
        let conn = self.read_connection()?;
        ingestion::fingerprint_already_tracked(
            &conn,
            txn_fingerprint,
            Some(account),
            excluding_staged_id,
            connection,
        )
    }

    /// `(total, committed, flagged)` staged-transaction counts for a batch
    /// (personal-cfo-cmx) — used to set the batch's terminal state + the result.
    pub fn staged_commit_tally(&self, batch_id: Uuid) -> Result<(u32, u32, u32), DbError> {
        let conn = self.read_connection()?;
        let (total, committed, flagged): (i64, i64, i64) = conn.query_row(
            "SELECT COUNT(*),
                    COALESCE(SUM(CASE WHEN t.commit_status = 'committed' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN t.commit_status = 'flagged' THEN 1 ELSE 0 END), 0)
               FROM staged_transactions t
               JOIN source_records r ON r.id = t.source_record_id
              WHERE r.source_batch_id = ?1",
            params![batch_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        Ok((
            u32::try_from(total).unwrap_or(u32::MAX),
            u32::try_from(committed).unwrap_or(u32::MAX),
            u32::try_from(flagged).unwrap_or(u32::MAX),
        ))
    }

    /// Read an app-level setting's value, or `None` when it has never been set
    /// (personal-cfo-p5g).
    ///
    /// # Errors
    /// [`DbError::Sqlite`] on a read failure.
    pub fn get_setting(&self, key: &str) -> Result<Option<String>, DbError> {
        Ok(self
            .read_connection()?
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    // ===== Forecast assumption events (ADR 0026 §4, personal-cfo-5u2) =====
    // Forecast inputs, not ledger mutations — written directly (the `settings`
    // shape), bypassing the `WriteCommand` bus. Events are run-independent: they
    // persist across recomputes, gated by `status`, so a user override survives
    // a re-run until explicitly cleared or superseded. See [`assumptions`].

    /// Record a new assumption event (status `active`) through the command bus
    /// ([`WriteCommand::RecordAssumptionEvent`]).
    ///
    /// # Errors
    /// [`DbError`] from the command.
    pub fn record_assumption_event(&self, ev: &NewAssumptionEvent) -> Result<(), DbError> {
        self.dispatch(
            connectors::local_meta(ActorType::User, "user"),
            WriteCommand::RecordAssumptionEvent { event: ev.clone() },
        )?;
        Ok(())
    }

    /// Record a typed forecast assumption event (personal-cfo-6zep) — the
    /// generalized creator behind `create_forecast_assumption`. Builds the
    /// canonical `params_json` for the [`ForecastAssumptionSpec`]'s shape
    /// (additions, amount/date modifications, removals) and records it as a
    /// `user_override` event, base or scenario-scoped.
    ///
    /// # Errors
    /// [`DbError::Sqlite`] on a write failure.
    pub fn record_forecast_assumption(&self, spec: &ForecastAssumptionSpec) -> Result<(), DbError> {
        self.record_assumption_event(&spec.as_event())
    }

    /// List the `active` assumption events for a scenario: `None` returns the
    /// base assumptions (`scenario_id IS NULL`); `Some(id)` returns exactly that
    /// scenario's events. Composing base + scenario overlays is the caller's job.
    ///
    /// # Errors
    /// [`DbError`] on a read failure or an unrecognized stored token.
    pub fn active_assumption_events(
        &self,
        scenario: Option<Uuid>,
    ) -> Result<Vec<AssumptionEventView>, DbError> {
        let conn = self.read_connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, kind, target_entity_type, target_entity_id, params_json,
                    source, scenario_id, status, superseded_by, origin_run_id,
                    created_at, updated_at, promoted_from_scenario_id
             FROM forecast_assumption_events
             WHERE status = 'active'
               AND ((?1 IS NULL AND scenario_id IS NULL)
                    OR (scenario_id = ?1
                        AND EXISTS (SELECT 1 FROM scenarios s
                                     WHERE s.id = scenario_id AND s.deleted_at IS NULL)))
             ORDER BY created_at, id",
        )?;
        let mut out = Vec::new();
        let mut rows = stmt.query(params![scenario])?;
        while let Some(row) = rows.next()? {
            out.push(AssumptionEventView::from_row(row)?);
        }
        Ok(out)
    }

    /// For each adding kind (a one-off, a recurring extra debt payment, a category spend cut, an
    /// amount override), the number of base events an earlier apply retired that are still
    /// superseded by a row promoted from an applied scenario (`personal-cfo-5ie.13`). Read-only;
    /// the counts are all it returns.
    ///
    /// # Errors
    /// [`DbError`] on a read failure.
    pub fn count_events_wrongly_superseded_by_apply(
        &self,
    ) -> Result<Vec<(AssumptionKind, u64)>, DbError> {
        assumptions::count_events_wrongly_superseded_by_apply(&self.read_connection()?)
    }

    /// Supersede an `active` assumption event with a replacement, atomically
    /// ([`WriteCommand::SupersedeAssumptionEvent`]; status `superseded`, the row is retained for
    /// history and `superseded_by` points at the replacement).
    ///
    /// # Errors
    /// [`DbError::Rejected`] when the event is missing or no longer active; other [`DbError`]s
    /// from the command.
    pub fn supersede_assumption_event(
        &self,
        id: Uuid,
        replacement: &NewAssumptionEvent,
    ) -> Result<(), DbError> {
        self.dispatch(
            connectors::local_meta(ActorType::User, "user"),
            WriteCommand::SupersedeAssumptionEvent {
                id,
                replacement: replacement.clone(),
            },
        )?;
        Ok(())
    }

    /// Clear (deactivate) an `active` assumption event without deleting it
    /// ([`WriteCommand::ClearAssumptionEvent`]).
    ///
    /// # Errors
    /// [`DbError::Rejected`] when the event is missing or no longer active; other [`DbError`]s
    /// from the command.
    pub fn clear_assumption_event(&self, id: Uuid) -> Result<(), DbError> {
        self.dispatch(
            connectors::local_meta(ActorType::User, "user"),
            WriteCommand::ClearAssumptionEvent { id },
        )?;
        Ok(())
    }

    /// Record per-run attribution edges (assumption event → forecast row).
    ///
    /// # Errors
    /// [`DbError::Sqlite`] on a write failure.
    pub fn record_dependency_edges(&self, edges: &[DependencyEdge]) -> Result<(), DbError> {
        let now = Utc::now().to_rfc3339();
        let guard = self.lock();
        for e in edges {
            guard.conn.execute(
                "INSERT INTO forecast_dependency_edges
                    (id, forecast_run_id, from_event_id, to_row_id, edge_type, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    e.id,
                    e.forecast_run_id,
                    e.from_event_id,
                    e.to_row_id,
                    e.edge_type.as_token(),
                    now,
                ],
            )?;
        }
        Ok(())
    }

    /// The dependency edges pointing at a forecast row — the assumption events
    /// that shaped it (the join behind per-row explanation).
    ///
    /// # Errors
    /// [`DbError`] on a read failure or an unrecognized stored token.
    pub fn dependency_edges_for_row(&self, row_id: Uuid) -> Result<Vec<DependencyEdge>, DbError> {
        let conn = self.read_connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, forecast_run_id, from_event_id, to_row_id, edge_type
             FROM forecast_dependency_edges WHERE to_row_id = ?1 ORDER BY id",
        )?;
        let mut out = Vec::new();
        let mut rows = stmt.query(params![row_id])?;
        while let Some(row) = rows.next()? {
            out.push(DependencyEdge::from_row(row)?);
        }
        Ok(out)
    }

    /// Enqueue a date range for recompute.
    ///
    /// # Errors
    /// [`DbError::Sqlite`] on a write failure.
    pub fn enqueue_dirty_range(&self, range: &DirtyRange) -> Result<(), DbError> {
        self.lock().conn.execute(
            "INSERT INTO forecast_dirty_ranges
                (id, from_date, to_date, reason, triggering_event_id, created_at, resolved_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)",
            params![
                range.id,
                range.from_date.to_string(),
                range.to_date.to_string(),
                range.reason.as_token(),
                range.triggering_event_id,
                Utc::now().to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    /// The open (unresolved) dirty ranges, oldest first.
    ///
    /// # Errors
    /// [`DbError`] on a read failure or an unrecognized stored token.
    pub fn open_dirty_ranges(&self) -> Result<Vec<DirtyRange>, DbError> {
        let conn = self.read_connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, from_date, to_date, reason, triggering_event_id
             FROM forecast_dirty_ranges WHERE resolved_at IS NULL
             ORDER BY created_at, id",
        )?;
        let mut out = Vec::new();
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            out.push(DirtyRange::from_row(row)?);
        }
        Ok(out)
    }

    /// Mark a dirty range resolved (recomputed); it leaves the open set.
    ///
    /// # Errors
    /// [`DbError::Sqlite`] on a write failure.
    pub fn resolve_dirty_range(&self, id: Uuid) -> Result<(), DbError> {
        self.lock().conn.execute(
            "UPDATE forecast_dirty_ranges SET resolved_at = ?2 WHERE id = ?1",
            params![id, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    // ===== Reproducible forecast persistence (ADR 0026 §3, personal-cfo-eqfw) =====
    // Content-addressed input snapshots, the model registry, and run diffs — the
    // storage layer beneath persisted, reproducible forecasts. See
    // [`forecast_persist`].

    /// Capture a content-addressed snapshot of the current forecast inputs and
    /// return its id. **Idempotent by content:** if a snapshot with the same
    /// content hash already exists, its id is returned and no new row is written —
    /// so identical inputs map to the same snapshot id.
    ///
    /// # Errors
    /// [`DbError`] on a read/write failure.
    pub fn capture_input_snapshot(&self) -> Result<Uuid, DbError> {
        let guard = self.lock();
        Ok(forecast_persist::capture_snapshot(&guard.conn)?.0)
    }

    /// Read a captured input snapshot by id (its content-addressed fields).
    ///
    /// # Errors
    /// [`DbError`] on a read failure.
    pub fn input_snapshot(&self, id: Uuid) -> Result<Option<InputSnapshotView>, DbError> {
        let conn = self.read_connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, content_hash, created_at, ledger_cutoff_op_seq,
                    recurring_events_snapshot_json, income_sources_snapshot_json,
                    manual_assumption_events_json, scenario_overlay_ids_json
             FROM forecast_input_snapshots WHERE id = ?1",
        )?;
        let mut rows = stmt.query(params![id])?;
        match rows.next()? {
            Some(row) => Ok(Some(InputSnapshotView::from_row(row)?)),
            None => Ok(None),
        }
    }

    /// Register (idempotent upsert) a forecast model version. Re-registering the
    /// same `model_id` updates its version + parameters in place.
    ///
    /// # Errors
    /// [`DbError::Sqlite`] on a write failure.
    pub fn register_model(
        &self,
        model_id: &str,
        version: &str,
        parameters_json: Option<&str>,
    ) -> Result<(), DbError> {
        self.lock().conn.execute(
            "INSERT INTO model_registry (model_id, version, parameters_json, created_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(model_id) DO UPDATE SET version = excluded.version,
                 parameters_json = excluded.parameters_json",
            params![model_id, version, parameters_json, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    /// Read a registered model by id.
    ///
    /// # Errors
    /// [`DbError`] on a read failure.
    pub fn model(&self, model_id: &str) -> Result<Option<ModelRegistryView>, DbError> {
        let conn = self.read_connection()?;
        let mut stmt = conn.prepare(
            "SELECT model_id, version, parameters_json, created_at
             FROM model_registry WHERE model_id = ?1",
        )?;
        let mut rows = stmt.query(params![model_id])?;
        match rows.next()? {
            Some(row) => Ok(Some(ModelRegistryView::from_row(row)?)),
            None => Ok(None),
        }
    }

    /// Record a run-to-run forecast diff.
    ///
    /// # Errors
    /// [`DbError::Sqlite`] on a write failure.
    pub fn record_forecast_diff(&self, diff: &NewForecastDiff) -> Result<(), DbError> {
        self.lock().conn.execute(
            "INSERT INTO forecast_diffs
                (id, forecast_run_id, prior_run_id, summary_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                diff.id,
                diff.forecast_run_id,
                diff.prior_run_id,
                diff.summary_json,
                Utc::now().to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    /// The diffs recorded against a forecast run, oldest first.
    ///
    /// # Errors
    /// [`DbError`] on a read failure.
    pub fn forecast_diffs_for_run(&self, run_id: Uuid) -> Result<Vec<ForecastDiffView>, DbError> {
        let conn = self.read_connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, forecast_run_id, prior_run_id, summary_json, created_at
             FROM forecast_diffs WHERE forecast_run_id = ?1 ORDER BY created_at, id",
        )?;
        let mut out = Vec::new();
        let mut rows = stmt.query(params![run_id])?;
        while let Some(row) = rows.next()? {
            out.push(ForecastDiffView::from_row(row)?);
        }
        Ok(out)
    }

    // ===== Scenarios (ADR 0026 §5, personal-cfo-0mg) =====
    // The named scenario definition + lifecycle. A scenario's overlay events are
    // scenario-scoped assumption events (5u2 `scenario_id`), not a separate store —
    // run a scenario via `active_assumption_events(Some(id))`. See [`scenarios`].

    /// Create a scenario (status `draft`) through [`WriteCommand::CreateScenario`].
    ///
    /// # Errors
    /// [`DbError::Rejected`] when the name is blank or too long or the id is in use; other
    /// [`DbError`]s from the command.
    pub fn create_scenario(&self, scenario: &NewScenario) -> Result<(), DbError> {
        self.dispatch(
            connectors::local_meta(ActorType::User, "user"),
            WriteCommand::CreateScenario {
                scenario: scenario.clone(),
            },
        )?;
        Ok(())
    }

    /// Read a scenario by id.
    ///
    /// # Errors
    /// [`DbError`] on a read failure or an unrecognized stored token.
    pub fn scenario(&self, id: Uuid) -> Result<Option<ScenarioView>, DbError> {
        let conn = self.read_connection()?;
        let mut stmt = conn.prepare(
            "SELECT s.id, s.name, s.description, s.status, s.base_run_id, s.created_at,
                    s.updated_at, s.expires_on,
                    (SELECT COUNT(*) FROM forecast_assumption_events e
                      WHERE e.scenario_id = s.id AND e.status = 'active'),
                    s.applied_at
             FROM scenarios s WHERE s.id = ?1 AND s.deleted_at IS NULL",
        )?;
        let mut rows = stmt.query(params![id])?;
        match rows.next()? {
            Some(row) => Ok(Some(ScenarioView::from_row(row)?)),
            None => Ok(None),
        }
    }

    /// All scenarios, oldest first.
    ///
    /// # Errors
    /// [`DbError`] on a read failure or an unrecognized stored token.
    pub fn list_scenarios(&self) -> Result<Vec<ScenarioView>, DbError> {
        let conn = self.read_connection()?;
        let mut stmt = conn.prepare(
            "SELECT s.id, s.name, s.description, s.status, s.base_run_id, s.created_at,
                    s.updated_at, s.expires_on,
                    (SELECT COUNT(*) FROM forecast_assumption_events e
                      WHERE e.scenario_id = s.id AND e.status = 'active'),
                    s.applied_at
             FROM scenarios s WHERE s.deleted_at IS NULL ORDER BY s.created_at, s.id",
        )?;
        let mut out = Vec::new();
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            out.push(ScenarioView::from_row(row)?);
        }
        Ok(out)
    }

    /// The applied scenarios that were deleted afterwards, oldest first. Deleting hides a scenario
    /// but leaves its apply in the real forecast, so these stay listed (marked deleted) for as
    /// long as there is an apply to undo (personal-cfo-5ie.12).
    ///
    /// # Errors
    /// [`DbError`] on a read failure or an unrecognized stored token.
    pub fn deleted_applied_scenarios(&self) -> Result<Vec<ScenarioView>, DbError> {
        let conn = self.read_connection()?;
        let mut stmt = conn.prepare(
            "SELECT s.id, s.name, s.description, s.status, s.base_run_id, s.created_at,
                    s.updated_at, s.expires_on,
                    (SELECT COUNT(*) FROM forecast_assumption_events e
                      WHERE e.scenario_id = s.id AND e.status = 'active'),
                    s.applied_at
             FROM scenarios s
             WHERE s.deleted_at IS NOT NULL AND s.applied_at IS NOT NULL
             ORDER BY s.created_at, s.id",
        )?;
        let mut out = Vec::new();
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            out.push(ScenarioView::from_row(row)?);
        }
        Ok(out)
    }

    /// What undoing an applied scenario would do: the changes made to its promoted items since
    /// (to list in the confirmation), a later apply that has to be undone first, and the ids the
    /// confirmation must send back (personal-cfo-5ie.12).
    ///
    /// A scenario that is missing or not applied has nothing to list: the preview is empty and the
    /// revert command refuses it.
    ///
    /// # Errors
    /// [`DbError::Sqlite`] on a read failure.
    pub fn revert_preview(&self, scenario_id: Uuid) -> Result<RevertPreview, DbError> {
        let conn = self.read_connection()?;
        let applied: Option<Option<String>> = conn
            .query_row(
                "SELECT applied_at FROM scenarios WHERE id = ?1",
                params![scenario_id],
                |row| row.get(0),
            )
            .optional()?;
        // A preview is advice: a scenario that is missing or not applied has nothing to list, and
        // the revert command itself refuses it with the typed reason.
        if !matches!(applied, Some(Some(_))) {
            return Ok(RevertPreview {
                lines: Vec::new(),
                blocker: None,
                confirmed_descendants: Vec::new(),
            });
        }
        let plan = apply::scenario_revert::plan_revert(&conn, scenario_id)?;
        let blocker = match plan.blocker {
            Some(id) => Some(RevertBlocker {
                scenario_id: id,
                scenario_name: conn
                    .query_row(
                        "SELECT name FROM scenarios WHERE id = ?1",
                        params![id],
                        |r| r.get(0),
                    )
                    .optional()?
                    .unwrap_or_default(),
            }),
            None => None,
        };
        Ok(RevertPreview {
            lines: plan.lines,
            blocker,
            confirmed_descendants: plan.descendants.into_iter().collect(),
        })
    }

    /// Update a scenario's lifecycle status (draft → active → archived) through
    /// [`WriteCommand::SetScenarioStatus`].
    ///
    /// # Errors
    /// [`DbError::Rejected`] when the scenario is missing or deleted; other [`DbError`]s from the
    /// command.
    pub fn set_scenario_status(&self, id: Uuid, status: ScenarioStatus) -> Result<(), DbError> {
        self.dispatch(
            connectors::local_meta(ActorType::User, "user"),
            WriteCommand::SetScenarioStatus { id, status },
        )?;
        Ok(())
    }

    /// Rename a scenario (personal-cfo-vru6) through [`WriteCommand::RenameScenario`].
    ///
    /// # Errors
    /// [`DbError::Rejected`] when the trimmed name is empty or too long or the scenario is
    /// missing or deleted; other [`DbError`]s from the command.
    pub fn rename_scenario(&self, id: Uuid, name: &str) -> Result<(), DbError> {
        self.dispatch(
            connectors::local_meta(ActorType::User, "user"),
            WriteCommand::RenameScenario {
                id,
                name: name.to_owned(),
            },
        )?;
        Ok(())
    }

    /// Spend rolled up by category over `[from, to]`, at the children of `parent`
    /// (`None` = the taxonomy roots), narrowed by the transaction list's facets —
    /// ADR 0052, personal-cfo-4d8.27.8.2 / -4d8.27.8.4.
    ///
    /// # Errors
    /// [`DbError`] on a read failure.
    pub fn spend_by_category(
        &self,
        from: NaiveDate,
        to: NaiveDate,
        parent: Option<Uuid>,
        currency: &str,
        filters: &SpendFilters,
    ) -> Result<SpendBreakdown, DbError> {
        spend_by_category::spend_by_category(
            &self.read_connection()?,
            from,
            to,
            parent,
            currency,
            filters,
        )
    }

    /// Archive a scenario, **keeping every event** (ADR 0051 §1).
    ///
    /// Archiving is a filing action, not a destructive one: the scenario drops out of
    /// the selector (so it can never reach a forecast run — a run only loads the
    /// selected scenario's events) but its overlay survives intact, so restoring
    /// returns it whole. This deliberately no longer clears events the way the old
    /// `delete_scenario` did; that clearing was compensating for the absence of a real
    /// delete, which now exists.
    ///
    /// # Errors
    /// [`DbError::Sqlite`] on a write failure.
    pub fn archive_scenario(&self, id: Uuid) -> Result<(), DbError> {
        self.set_scenario_status(id, ScenarioStatus::Archived)
    }

    /// Delete a scenario (ADR 0051 §1) through [`WriteCommand::DeleteScenario`]: a tombstone, so
    /// the scenario and its events leave every reader but stay in the vault, and
    /// [`Self::reinstate_scenario`] restores them whole.
    ///
    /// Scoped to the scenario row: its events are not touched, and a base event never is.
    ///
    /// # Errors
    /// [`DbError::Rejected`] when no such scenario exists; other [`DbError`]s from the command.
    pub fn delete_scenario(&self, id: Uuid) -> Result<(), DbError> {
        self.dispatch(
            connectors::local_meta(ActorType::User, "user"),
            WriteCommand::DeleteScenario { id },
        )?;
        Ok(())
    }

    /// Reinstate a deleted scenario with its events and prior status
    /// ([`WriteCommand::ReinstateScenario`]).
    ///
    /// # Errors
    /// [`DbError::Rejected`] when no such scenario exists; other [`DbError`]s from the command.
    pub fn reinstate_scenario(&self, id: Uuid) -> Result<(), DbError> {
        self.dispatch(
            connectors::local_meta(ActorType::User, "user"),
            WriteCommand::ReinstateScenario { id },
        )?;
        Ok(())
    }

    /// Set (or clear, with `None`) a scenario's expiry date (ADR 0051 §3) through
    /// [`WriteCommand::SetScenarioExpiry`].
    ///
    /// # Errors
    /// [`DbError::InvalidCommand`] when the text is not a `YYYY-MM-DD` date;
    /// [`DbError::Rejected`] when the year is outside 1900 to 9999 or the scenario is missing or
    /// deleted; other [`DbError`]s from the command.
    pub fn set_scenario_expiry(&self, id: Uuid, expires_on: Option<&str>) -> Result<(), DbError> {
        let expires_on = expires_on
            .map(|date| {
                NaiveDate::parse_from_str(date, "%Y-%m-%d").map_err(|_| {
                    DbError::InvalidCommand(format!("expiry must be YYYY-MM-DD: {date}"))
                })
            })
            .transpose()?;
        self.dispatch(
            connectors::local_meta(ActorType::User, "user"),
            WriteCommand::SetScenarioExpiry { id, expires_on },
        )?;
        Ok(())
    }

    /// Clone a scenario into a new draft carrying a fresh copy of its active events
    /// (ADR 0051 §2) through [`WriteCommand::CloneScenario`].
    ///
    /// The active events are read here and carried in the command, so what is copied is what the
    /// caller saw. Copied: name (as given), description, and every ACTIVE event with a fresh
    /// derived id. Deliberately not copied: status (a copy of an active plan is not itself
    /// active), `base_run_id`, expiry, and cleared or superseded events (undo history, not plan).
    ///
    /// # Errors
    /// [`DbError::Rejected`] when the source is missing or deleted, the name is blank or too long,
    /// or the id is in use; other [`DbError`]s from the command.
    pub fn clone_scenario(&self, id: Uuid, new_id: Uuid, name: &str) -> Result<(), DbError> {
        let event_ids: Vec<Uuid> = {
            let conn = self.read_connection()?;
            let mut stmt = conn.prepare(
                "SELECT id FROM forecast_assumption_events
                  WHERE scenario_id = ?1 AND status = 'active' ORDER BY id",
            )?;
            let rows = stmt.query_map(params![id], |row| row.get(0))?;
            rows.collect::<Result<_, _>>()?
        };
        self.dispatch(
            connectors::local_meta(ActorType::User, "user"),
            WriteCommand::CloneScenario {
                source_id: id,
                new_id,
                name: name.to_owned(),
                event_ids,
            },
        )?;
        Ok(())
    }

    // ===== Manual future entries (ADR 0026, personal-cfo-q6gh) =====
    // User-added one-time cash events, stored as `5u2` assumption events
    // (kind = one_time_event, source = user_override). The forecast folds the
    // active base entries in; edit = supersede, delete = clear (never silent
    // mutation). See [`manual_entry`].

    /// Record a manual future entry — a one-time signed cash event on a date
    /// (inflow +, outflow −).
    ///
    /// # Errors
    /// [`DbError::Sqlite`] on a write failure.
    pub fn record_manual_entry(
        &self,
        id: Uuid,
        amount: Money,
        occurs_on: NaiveDate,
        label: &str,
        account_id: Option<Uuid>,
    ) -> Result<(), DbError> {
        self.record_assumption_event(&manual_entry_event(
            id, amount, occurs_on, label, account_id,
        ))
    }

    /// Edit a manual future entry: replace the `active` entry `prior` with a new one in ONE
    /// command, so the edit can never land as a record and a supersession applied apart.
    ///
    /// # Errors
    /// [`DbError::Rejected`] when `prior` is missing or no longer active; other [`DbError`]s from
    /// the command.
    pub fn supersede_manual_entry(
        &self,
        prior: Uuid,
        id: Uuid,
        amount: Money,
        occurs_on: NaiveDate,
        label: &str,
        account_id: Option<Uuid>,
    ) -> Result<(), DbError> {
        self.supersede_assumption_event(
            prior,
            &manual_entry_event(id, amount, occurs_on, label, account_id),
        )
    }

    /// The active base manual future entries, oldest first.
    ///
    /// # Errors
    /// [`DbError`] on a read failure or malformed stored params.
    pub fn manual_entries(&self) -> Result<Vec<ManualEntry>, DbError> {
        manual_entry::active_manual_entries(&self.read_connection()?, &[])
    }

    /// Whether the materialized read models are coherent with the canonical
    /// tables: the stored authoritative checksum matches a freshly computed one.
    ///
    /// Returns `true` when they match, or when no checksum has been recorded yet
    /// (the read model has not been materialized; it rebuilds deterministically
    /// on demand). A `false` means drift was detected — recoverable by a rebuild,
    /// not corruption.
    ///
    /// # Errors
    /// Returns [`DbError`] if the read fails.
    pub fn read_models_current(&self) -> Result<bool, DbError> {
        let conn = self.read_connection()?;
        let stored: Option<i64> = conn
            .query_row(
                "SELECT current_checksum FROM read_model_checksums \
                 WHERE read_model_name = 'transaction_display'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        match stored {
            None => Ok(true),
            Some(stored) => Ok(stored == projection::checksum(&conn)? as i64),
        }
    }

    /// Dispatch a write command. The mutation and its op-log entry commit
    /// atomically.
    ///
    /// # Errors
    /// Returns [`DbError`] if metadata is missing, the worker is unavailable,
    /// the write panics, or a SQLite error occurs.
    pub fn dispatch(&self, meta: CommandMeta, cmd: WriteCommand) -> Result<Outcome, DbError> {
        self.dispatch_inner(meta, cmd, Fault::None)
    }

    /// [`DbWorker::dispatch`] for a command that is the durable effect of a running job: the job's
    /// commit marker is written in the SAME transaction as the command, so the vault either holds
    /// both or neither (personal-cfo-g3m.31). The marker is only set on a row that is `running`; a
    /// replayed command (an idempotency key seen before) writes nothing, marker included.
    ///
    /// # Errors
    /// As [`DbWorker::dispatch`].
    pub fn dispatch_marking_job(
        &self,
        meta: CommandMeta,
        cmd: WriteCommand,
        job_id: Uuid,
    ) -> Result<Outcome, DbError> {
        self.dispatch_inner_marking(meta, cmd, Fault::None, Some(job_id))
    }

    /// Reap idempotency keys whose `expires_at` is strictly before `cutoff`
    /// (RFC 3339). Returns the number removed. Safe to run anytime: it only
    /// removes the memoization, never op-log or domain rows.
    ///
    /// # Errors
    /// Returns [`DbError`] if the delete fails.
    pub fn gc_idempotency_keys_before(&self, cutoff: &str) -> Result<u64, DbError> {
        let guard = self.lock();
        let removed = guard.conn.execute(
            "DELETE FROM command_idempotency_keys WHERE expires_at < ?1",
            [cutoff],
        )?;
        Ok(u64::try_from(removed).unwrap_or(0))
    }

    /// Number of live idempotency keys.
    ///
    /// # Errors
    /// Returns [`DbError`] if the query fails.
    pub fn idempotency_key_count(&self) -> Result<u64, DbError> {
        let guard = self.lock();
        let n: i64 =
            guard
                .conn
                .query_row("SELECT COUNT(*) FROM command_idempotency_keys", [], |r| {
                    r.get(0)
                })?;
        Ok(u64::try_from(n).unwrap_or(0))
    }

    fn dispatch_inner(
        &self,
        meta: CommandMeta,
        cmd: WriteCommand,
        fault: Fault,
    ) -> Result<Outcome, DbError> {
        self.dispatch_inner_marking(meta, cmd, fault, None)
    }

    fn dispatch_inner_marking(
        &self,
        meta: CommandMeta,
        cmd: WriteCommand,
        fault: Fault,
        mark_job: Option<Uuid>,
    ) -> Result<Outcome, DbError> {
        self.dispatch_with_effect(meta, cmd, fault, mark_job.map(LocalEffect::MarkJob))
    }

    fn dispatch_with_effect(
        &self,
        meta: CommandMeta,
        cmd: WriteCommand,
        fault: Fault,
        effect: Option<LocalEffect>,
    ) -> Result<Outcome, DbError> {
        self.dispatch_locked(&mut self.lock(), meta, cmd, fault, effect)
    }

    // Let a staged planner keep writer exclusion through dispatch and marking.
    fn dispatch_locked(
        &self,
        guard: &mut Inner,
        meta: CommandMeta,
        cmd: WriteCommand,
        fault: Fault,
        effect: Option<LocalEffect>,
    ) -> Result<Outcome, DbError> {
        meta.validate()?;
        let node_id = self.node_id;
        let schema_version = self.schema_version;
        if guard.state != WorkerState::Healthy {
            return Err(DbError::WorkerUnavailable(guard.state));
        }

        // Idempotent replay: an existing idempotency key returns the stored
        // result and writes nothing new (plan §9.1.2; bead personal-cfo-02i).
        if let Some(op_seq) = find_by_idempotency_key(&guard.conn, &meta.idempotency_key)? {
            return Ok(Outcome::Replayed { op_seq });
        }

        // The format applies to NEW commands only. It comes after the replay lookup
        // so a key stored before this rule (a UUIDv7, a prefixed string) still
        // dedupes until its 30-day expiry instead of being rejected.
        validate_idempotency_key(&meta.idempotency_key)?;

        // A command a rebase queued for the person's decision is neither replayed nor applied: a
        // retry of it is told so (ADR 0074 decision 2). No memo exists for it by design.
        if rebase::is_queued(&guard.conn, &meta.command_id)? {
            return Err(DbError::QueuedForDisposition {
                command_id: meta.command_id,
            });
        }

        let result = catch_unwind(AssertUnwindSafe(|| {
            apply_command(guard, &meta, &cmd, node_id, schema_version, fault, effect)
        }));

        match result {
            Ok(outcome) => outcome,
            Err(_panic) => {
                // The transaction was dropped during unwind -> rolled back.
                // Mark the worker for recovery instead of risking silent damage.
                guard.state = WorkerState::CorruptNeedsRecovery;
                Err(DbError::WriterPanicked)
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // Recover the guard even if a previous holder panicked; the worker's
        // own `state` field tracks health, so a poisoned mutex is not fatal.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Typed read-only account queries (plan §2.6 read views).
pub trait AccountQuery {
    /// Total number of accounts.
    ///
    /// # Errors
    /// Returns a SQLite error if the query fails.
    fn count_accounts(&self) -> Result<u64, DbError>;

    /// Whether an account with `id` exists.
    ///
    /// # Errors
    /// Returns a SQLite error if the query fails.
    fn account_exists(&self, id: AccountId) -> Result<bool, DbError>;
}

impl AccountQuery for Connection {
    fn count_accounts(&self) -> Result<u64, DbError> {
        let n: i64 = self.query_row("SELECT COUNT(*) FROM accounts", [], |r| r.get(0))?;
        Ok(u64::try_from(n).unwrap_or(0))
    }

    fn account_exists(&self, id: AccountId) -> Result<bool, DbError> {
        let n: i64 = self.query_row(
            "SELECT COUNT(*) FROM accounts WHERE id = ?1",
            [id.as_uuid()],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }
}

/// Typed read-only operation-log queries.
pub trait LedgerQuery {
    /// Number of entries in the operation log.
    ///
    /// # Errors
    /// Returns a SQLite error if the query fails.
    fn operation_count(&self) -> Result<u64, DbError>;
}

impl LedgerQuery for Connection {
    fn operation_count(&self) -> Result<u64, DbError> {
        let n: i64 = self.query_row("SELECT COUNT(*) FROM operation_log", [], |r| r.get(0))?;
        Ok(u64::try_from(n).unwrap_or(0))
    }
}

/// The vault key, kept across a rebase swap so the swapped-in vault reopens without the password
/// ([`DbWorker::swap_key`], [`DbWorker::reopen_after_swap`]). Opaque: it has no
/// accessor, no `Clone` and no `Debug` that shows the key, and the key is scrubbed on drop.
pub struct SwapKey(std::sync::Arc<Dek>);

impl std::fmt::Debug for SwapKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SwapKey(..)")
    }
}

/// Process-exclusive ownership of the vault at one path, held as an operating-system advisory
/// lock on `<vault>.runner.lock` for as long as this value lives (ADR 0070, personal-cfo-bxsbz.2).
///
/// A [`DbWorker`] holds one for its whole life. Anything else that renames or removes the vault's
/// files while no worker is running (startup key-rotation recovery, the swap that applies a
/// committed rotation, deleting the vault, a rebase swap) holds one across the whole step, so a
/// second process gets [`DbError::VaultInUse`] and touches nothing. The OS releases the lock when
/// the file closes, whether by drop, process exit or crash; a lock file left behind never blocks
/// the next open.
#[derive(Debug)]
pub struct VaultLease {
    path: PathBuf,
    file: File,
}

impl VaultLease {
    /// Take the lock without waiting.
    ///
    /// # Errors
    /// [`DbError::VaultInUse`] if another handle, in this or another process, holds it;
    /// [`DbError::Io`] if the lock file cannot be created or locked.
    pub fn acquire(path: impl AsRef<Path>) -> Result<Self, DbError> {
        let path = path.as_ref().to_path_buf();
        let file = acquire_runner_lock(&path)?;
        Ok(Self { path, file })
    }

    /// The vault path this lease is for.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Acquire the process-exclusive ownership lease for the unlocked vault.
///
/// The lock is advisory at the operating-system level and is held by the
/// returned file descriptor for as long as [`DbWorker`] lives. A second
/// opener therefore fails before it can run migrations or recover durable
/// jobs. Because the OS releases the lock when the descriptor disappears,
/// the next opener can safely perform crash recovery after an owner exits.
fn acquire_runner_lock(path: &Path) -> Result<File, DbError> {
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(RUNNER_LOCK_SUFFIX);
    let lock_file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(PathBuf::from(lock_path))?;
    match lock_file.try_lock_exclusive() {
        Ok(()) => Ok(lock_file),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Err(DbError::VaultInUse),
        Err(error) => Err(DbError::Io(error)),
    }
}

/// Hand a key to SQLCipher through its C API (`sqlite3_key_v2`) instead of as SQL text
/// (personal-cfo-7ie.17, owner decision 2026-10-20), so no statement text containing the key ever
/// exists inside SQLite. SQLCipher copies the key into its own key memory, which it always tries
/// to lock (best effort: a refused lock is logged, not fatal) and always overwrites on free,
/// during the call and keeps no pointer into `key`; the caller's buffer is scrubbed by its owner.
/// `key` is the passphrase's UTF-8 bytes (SQLCipher runs its KDF over them), or the raw-key
/// literal `x'<64 hex>'` for a DEK (no KDF), exactly what `PRAGMA key` was given before. An empty
/// key is refused (`SQLITE_MISUSE`), where `PRAGMA key = ''` used to mean "unencrypted".
///
/// **`Ok` means "accepted, or ignored because the target already has a used key".** SQLCipher
/// returns `SQLITE_OK` and logs "disregarding attempt to set key" when the database (or attached
/// schema) has already been read or written under a key, so callers must key **before any
/// access**: right after `open` for `main`, and for an attached schema right after an `ATTACH`
/// with no `KEY` clause, while the file is still empty (`rekey.rs` asserts that, and a test pins
/// the ignored-key behavior).
///
/// `schema` names an attached database (`None` is `main`). SQLCipher's broad wipe of freed
/// memory (`cipher_memory_security`) is never turned on: it cost 4x to 11x and could not be
/// scoped, and the key itself no longer passes through anything that needs it.
fn key_connection(conn: &Connection, schema: Option<&str>, key: &[u8]) -> Result<(), DbError> {
    if !ensure_cipher_ready() {
        return Err(DbError::CipherUnavailable);
    }
    let rc = key_rc(conn, schema, key)?;
    if rc == rusqlite::ffi::SQLITE_OK {
        Ok(())
    } else {
        Err(DbError::from(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rc),
            None,
        )))
    }
}

/// Wait until SQLCipher has finished its own start-up (personal-cfo-g3m.20).
///
/// `sqlite3_initialize` sets SQLite's "initialized" flag **before** it runs SQLCipher's start-up
/// (`SQLITE_EXTRA_INIT`, which sets `sqlcipher_init` and only afterwards registers the
/// `sqlcipher_export` auto-extension) and runs that start-up outside its mutex. A second thread
/// that calls `sqlite3_initialize` in that window returns at once and opens a connection. Keying
/// it then fails with SQLCipher's stale `SQLITE_ERROR` (code 1, no message), and a connection
/// opened in the window never gets `sqlcipher_export` for its whole life. It only affects the
/// first connections of a process, and only when several threads open vaults at the same moment.
///
/// This probes rather than wrapping `sqlite3_initialize` in a lock, because the thread that
/// starts initialization need not be ours: any code in the process that opens a connection (an
/// unkeyed `rusqlite` open, a library) can win the race and leave SQLCipher half started while our
/// thread's `sqlite3_initialize` returns early. Only asking SQLCipher itself tells us it is ready:
/// a fresh in-memory connection must accept a key **and** have `sqlcipher_export`. The probe
/// connection is opened inside the window too, so a half-started answer simply retries.
///
/// Every vault connection is opened through [`open_vault_connection`], which calls this first, and
/// [`key_connection`] calls it again as a backstop. Only success is remembered: after the bounded
/// wait fails, the next call probes again, so a machine that stalled at start-up recovers without
/// a restart. A failure is the typed [`DbError::CipherUnavailable`]; no connection is used unkeyed.
fn ensure_cipher_ready() -> bool {
    // 32 zero bytes as a raw-key literal: no KDF, so the probe is cheap, and it is never used for
    // anything but this check.
    const PROBE_KEY: &[u8] = b"x'0000000000000000000000000000000000000000000000000000000000000000'";
    static READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if READY.load(std::sync::atomic::Ordering::Acquire) {
        return true;
    }
    let ready = wait_until_ready(
        || match Connection::open_in_memory() {
            Ok(conn) => {
                let keyed = key_rc(&conn, None, PROBE_KEY)
                    .map_or(true, |rc| rc != rusqlite::ffi::SQLITE_ERROR);
                keyed && has_export_function(&conn)
            }
            // Not ours to report: the real open reports it with its own error.
            Err(_) => true,
        },
        std::time::Duration::from_secs(10),
    );
    if ready {
        READY.store(true, std::sync::atomic::Ordering::Release);
    }
    ready
}

/// Whether `conn` has the `sqlcipher_export` function. A connection opened before SQLCipher's
/// auto-extension was registered does not, and never will.
fn has_export_function(conn: &Connection) -> bool {
    function_exists(conn, "sqlcipher_export")
}

/// Whether SQL function `name` is defined on `conn`: call it with no arguments and look for SQLite's
/// "no such function" (any other outcome, including an argument error, means it exists).
fn function_exists(conn: &Connection, name: &str) -> bool {
    match conn.query_row(&format!("SELECT {name}()"), [], |_| Ok(())) {
        // SQLite reports a missing function while preparing the statement, which rusqlite
        // surfaces as an input error with the message; at run time it is a plain failure.
        Err(
            rusqlite::Error::SqlInputError { msg: message, .. }
            | rusqlite::Error::SqliteFailure(_, Some(message)),
        ) => !message.contains("no such function"),
        _ => true,
    }
}

/// Open a vault connection, after making sure SQLCipher is ready, so the connection is never
/// opened inside the cold-start window (personal-cfo-g3m.20).
fn open_vault_connection(path: &Path, flags: OpenFlags) -> Result<Connection, DbError> {
    if !ensure_cipher_ready() {
        return Err(DbError::CipherUnavailable);
    }
    // Before SQLite sees the file: a sibling `-wal` with a different page size is refused untouched.
    wal_guard::check_wal_header(path)?;
    Ok(Connection::open_with_flags(path, flags)?)
}

/// Call `probe` until it returns `true` (every millisecond) or `limit` passes. `true` means ready.
fn wait_until_ready(mut probe: impl FnMut() -> bool, limit: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + limit;
    loop {
        if probe() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// The one call into SQLCipher's keying C function; returns its result code.
fn key_rc(conn: &Connection, schema: Option<&str>, key: &[u8]) -> Result<std::ffi::c_int, DbError> {
    let len = std::ffi::c_int::try_from(key.len())
        .map_err(|_| DbError::InvalidCommand("the key is too long".to_owned()))?;
    let schema = schema
        .map(std::ffi::CString::new)
        .transpose()
        .map_err(|_| DbError::InvalidCommand("a schema name holds a NUL".to_owned()))?;
    // SAFETY: `conn.handle()` is the live connection for the duration of the borrow (the
    // `&Connection` keeps it open and nothing else runs on it during the call); `key` points to
    // `len` readable bytes; `schema` is either null (`main`) or a NUL-terminated string that
    // outlives the call; SQLCipher copies the key before returning.
    let rc = unsafe {
        rusqlite::ffi::sqlite3_key_v2(
            conn.handle(),
            schema
                .as_ref()
                .map_or(std::ptr::null(), |name| name.as_ptr()),
            key.as_ptr().cast(),
            len,
        )
    };
    Ok(rc)
}

/// Key a connection with a passphrase (SQLCipher runs its own KDF over it).
fn key_passphrase(conn: &Connection, key: &str) -> Result<(), DbError> {
    key_connection(conn, None, key.as_bytes())
}

/// Open a SQLCipher connection keyed with a **passphrase** (SQLCipher runs its
/// own KDF over it). Used by [`DbWorker::open`].
fn open_keyed(path: &Path, key: &str) -> Result<Connection, DbError> {
    let conn = open_vault_connection(path, OpenFlags::default())?;
    key_passphrase(&conn, key)?;
    configure_conn(&conn)?;
    Ok(conn)
}

fn open_existing_keyed(path: &Path, key: &str) -> Result<Connection, DbError> {
    open_existing(path, |conn| key_passphrase(conn, key))
}

fn open_existing_keyed_raw(path: &Path, dek: &Dek) -> Result<Connection, DbError> {
    open_existing(path, |conn| key_raw(conn, dek))
}

/// The runner lock is held by the caller throughout both checks and bootstrap.
/// Read-only inspection may let SQLite create absent WAL/SHM coordination files,
/// but issues no app-controlled write and sees committed WAL state. The second
/// check is on the writer handle before configure_conn requests WAL.
fn open_existing(
    path: &Path,
    key: impl Fn(&Connection) -> Result<(), DbError>,
) -> Result<Connection, DbError> {
    let source = File::open(path).map_err(|_| DbError::UnsupportedSchema)?;
    let reader = open_vault_connection(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    key(&reader)?;
    reader.execute_batch("BEGIN DEFERRED")?;
    let inspected = migrations::inspect_existing(&reader);
    reader.execute_batch("ROLLBACK")?;
    inspected?;
    drop(reader);
    verify_file_identity(&source, path)?;

    let writer = open_vault_connection(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    key(&writer)?;
    verify_file_identity(&source, path)?;
    migrations::inspect_existing(&writer)?;
    configure_conn(&writer)?;
    Ok(writer)
}

fn verify_file_identity(source: &File, path: &Path) -> Result<(), DbError> {
    let original = source.metadata().map_err(|_| DbError::UnsupportedSchema)?;
    let current = std::fs::metadata(path).map_err(|_| DbError::UnsupportedSchema)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if original.dev() != current.dev() || original.ino() != current.ino() {
            return Err(DbError::UnsupportedSchema);
        }
    }
    #[cfg(not(unix))]
    if original.len() != current.len() || original.modified().ok() != current.modified().ok() {
        return Err(DbError::UnsupportedSchema);
    }
    Ok(())
}

/// Open a SQLCipher connection keyed with a **raw** 256-bit key (no SQLCipher
/// KDF — the DEK is used verbatim). Used by [`DbWorker::open_with_raw_key`].
///
/// SQLCipher recognizes a raw key only from the literal `x'<64 hex>'` PRAGMA
/// text, so this must be issued via `execute_batch` rather than a bound
/// `pragma_update` (which would quote the value and be treated as a passphrase).
/// The PRAGMA string holds the key in hex and is zeroized immediately after use.
fn open_keyed_raw(path: &Path, dek: &Dek) -> Result<Connection, DbError> {
    let conn = open_vault_connection(path, OpenFlags::default())?;
    key_raw(&conn, dek)?;
    configure_conn(&conn)?;
    Ok(conn)
}

/// The raw-key literal `x'<64 hex>'`, in an exactly-sized buffer that is scrubbed on drop.
pub(crate) fn raw_key_bytes(dek: &Dek) -> Zeroizing<Vec<u8>> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut literal = Zeroizing::new(Vec::with_capacity(3 + 2 * dek.expose_bytes().len()));
    literal.extend_from_slice(b"x'");
    for byte in dek.expose_bytes() {
        literal.push(HEX[usize::from(byte >> 4)]);
        literal.push(HEX[usize::from(byte & 0x0f)]);
    }
    literal.push(b'\'');
    literal
}

/// Key a connection from the DEK (no KDF): the raw-key literal goes through `sqlite3_key_v2`.
fn key_raw(conn: &Connection, dek: &Dek) -> Result<(), DbError> {
    key_connection(conn, None, &raw_key_bytes(dek))
}

/// Key an **attached** database from the DEK, after an `ATTACH` with no `KEY` clause.
pub(crate) fn key_raw_schema(conn: &Connection, schema: &str, dek: &Dek) -> Result<(), DbError> {
    key_connection(conn, Some(schema), &raw_key_bytes(dek))
}

/// Apply the non-key connection pragmas shared by both keying paths (WAL,
/// busy-timeout, WAL size cap — plan §3.2).
fn configure_conn(conn: &Connection) -> Result<(), DbError> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.pragma_update(None, "journal_size_limit", JOURNAL_SIZE_LIMIT)?;
    // Keep transient query data (sorts, rebuilds, temp B-trees) in RAM so no temp
    // file is ever written beside the vault (personal-cfo-zxvl, §6.4 WAL/SHM/temp
    // policy). SQLCipher also encrypts any temp file it does create; MEMORY is
    // belt-and-suspenders against a plaintext temp leak.
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    Ok(())
}

/// The bundled SQLite version string (`rusqlite::version()`), e.g. `"3.54.1"`.
/// Pinned in `docs/architecture/stack.md` and asserted by the cross-version vault
/// test (personal-cfo-7igv); see also [`DbWorker::cipher_version`].
#[must_use]
pub fn sqlite_version() -> &'static str {
    rusqlite::version()
}

/// The baseline schema (migration `0001`, personal-cfo-wkn). Defined as a `&str`
/// const consumed by [`migrations::MIGRATIONS`]. `CREATE TABLE IF NOT EXISTS`
/// supports known migration prefixes; it is not evidence that an unverified
/// existing no-tracker layout is compatible.
///
/// operation_log (ADR 0011, personal-cfo-0s0): immutable append-only audit
/// trail. Provenance UUIDs are 16-byte BLOBs; idempotency_key stays TEXT (an
/// arbitrary caller string, not a UUID) and hlc_timestamp stays INTEGER
/// (single-device HLC is a counter; BLOB encoding is deferred).
/// affected_entities is a JSON list of {table, id} stored as a BLOB; the
/// normalized per-entity index lives in provenance_links (both coexist per
/// ADR 0011). UPDATE/DELETE are blocked by the triggers below.
pub(crate) const BASELINE_UP: &str = "CREATE TABLE IF NOT EXISTS operation_log (
            op_seq               INTEGER PRIMARY KEY AUTOINCREMENT,
            command_id           BLOB NOT NULL UNIQUE,
            correlation_id       BLOB NOT NULL,
            causation_id         BLOB,
            actor_type           TEXT NOT NULL,
            actor_id             TEXT NOT NULL,
            idempotency_key      TEXT NOT NULL,
            operation_type       TEXT NOT NULL,
            affected_entities    BLOB NOT NULL,
            metadata             BLOB,
            node_id              BLOB NOT NULL,
            vault_schema_version INTEGER NOT NULL,
            hlc_timestamp        INTEGER NOT NULL,
            created_at           TEXT NOT NULL
        );
        -- The operation log is immutable history (ADR 0011): only INSERT is
        -- permitted. These triggers make UPDATE/DELETE hard errors.
        CREATE TRIGGER IF NOT EXISTS operation_log_no_update
        BEFORE UPDATE ON operation_log
        BEGIN
            SELECT RAISE(ABORT, 'operation_log is append-only');
        END;
        CREATE TRIGGER IF NOT EXISTS operation_log_no_delete
        BEFORE DELETE ON operation_log
        BEGIN
            SELECT RAISE(ABORT, 'operation_log is append-only');
        END;
        CREATE TABLE IF NOT EXISTS ledger_accounts (
            id             BLOB PRIMARY KEY,
            kind           TEXT NOT NULL,
            normal_balance TEXT NOT NULL,
            currency       TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS accounts (
            id                BLOB PRIMARY KEY,
            ledger_account_id BLOB NOT NULL,
            name              TEXT NOT NULL,
            cashflow_role     TEXT NOT NULL,
            normal_balance    TEXT NOT NULL,
            currency          TEXT NOT NULL,
            retirement        INTEGER NOT NULL DEFAULT 0,
            tax_advantaged    INTEGER NOT NULL DEFAULT 0,
            joint             INTEGER NOT NULL DEFAULT 0,
            business          INTEGER NOT NULL DEFAULT 0,
            active            INTEGER NOT NULL DEFAULT 1,
            last_synced       TEXT,
            manual_balance_at TEXT
        );
        CREATE TABLE IF NOT EXISTS system_ledger_accounts (
            role              TEXT NOT NULL,
            currency          TEXT NOT NULL,
            ledger_account_id BLOB NOT NULL,
            PRIMARY KEY (role, currency)
        );
        CREATE TABLE IF NOT EXISTS ledger_transactions (
            id           BLOB PRIMARY KEY,
            -- operation_id is the operation provenance back-reference; it joins
            -- operation_log.command_id, which is a BLOB (ADR 0011, 0s0).
            operation_id BLOB NOT NULL,
            occurred_at  TEXT NOT NULL,
            currency     TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS ledger_postings (
            transaction_id    BLOB NOT NULL,
            ledger_account_id BLOB NOT NULL,
            minor_units       INTEGER NOT NULL,
            currency          TEXT NOT NULL,
            currency_exponent INTEGER NOT NULL,
            posting_date      TEXT NOT NULL
        );
        -- Balance invariant (ADR 0007): per transaction, signed minor_units sum
        -- to zero (debit positive, credit negative). Enforced DB-side at insert
        -- time. The header is inserted last (see persist_transaction), so this
        -- fires once all postings are present.
        CREATE TRIGGER IF NOT EXISTS ledger_transaction_balances
        AFTER INSERT ON ledger_transactions
        BEGIN
            SELECT CASE
                WHEN (SELECT COALESCE(SUM(minor_units), 0)
                      FROM ledger_postings WHERE transaction_id = NEW.id) != 0
                THEN RAISE(ABORT, 'ledger transaction postings do not balance to zero')
            END;
        END;
        -- Defend the invariant after finalization: a posting added once the
        -- header exists must keep the transaction balanced.
        CREATE TRIGGER IF NOT EXISTS ledger_posting_keeps_balance
        AFTER INSERT ON ledger_postings
        WHEN EXISTS (SELECT 1 FROM ledger_transactions WHERE id = NEW.transaction_id)
        BEGIN
            SELECT CASE
                WHEN (SELECT COALESCE(SUM(minor_units), 0)
                      FROM ledger_postings WHERE transaction_id = NEW.transaction_id) != 0
                THEN RAISE(ABORT, 'posting would unbalance a finalized ledger transaction')
            END;
        END;
        CREATE INDEX IF NOT EXISTS idx_ledger_postings_account_date
            ON ledger_postings (ledger_account_id, posting_date);
        CREATE INDEX IF NOT EXISTS idx_ledger_postings_transaction
            ON ledger_postings (transaction_id);
        CREATE INDEX IF NOT EXISTS idx_ledger_transactions_date
            ON ledger_transactions (occurred_at);
        CREATE TABLE IF NOT EXISTS provenance_links (
            op_seq      INTEGER NOT NULL,
            entity_type TEXT NOT NULL,
            entity_id   BLOB NOT NULL
        );
        CREATE TABLE IF NOT EXISTS command_idempotency_keys (
            idempotency_key TEXT PRIMARY KEY,
            command_id      BLOB NOT NULL,
            command_type    TEXT NOT NULL,
            result_ref_json TEXT NOT NULL,
            op_seq          INTEGER NOT NULL,
            expires_at      TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS vault_meta (
            node_id BLOB NOT NULL
        );
        -- Vault-level identity + configuration (plan §9.2, personal-cfo-2lm).
        -- Exactly one row, enforced by the singleton CHECK. KDF columns hold the
        -- Argon2id parameters; values seeded here are placeholders that the
        -- vault module (personal-cfo-vhv) overwrites at real vault creation and
        -- personal-cfo-0sqk calibrates.
        CREATE TABLE IF NOT EXISTS vault_metadata (
            singleton          INTEGER PRIMARY KEY CHECK (singleton = 1),
            vault_id           BLOB    NOT NULL,
            schema_version     INTEGER NOT NULL,
            envelope_version   INTEGER NOT NULL,
            kdf_algorithm      TEXT    NOT NULL,
            kdf_memory_kib     INTEGER NOT NULL,
            kdf_time_cost      INTEGER NOT NULL,
            kdf_parallelism    INTEGER NOT NULL,
            household_timezone TEXT    NOT NULL,
            manifest_pointer   TEXT,
            created_at         TEXT    NOT NULL
        );
        CREATE TABLE IF NOT EXISTS transaction_display_rows_read_model (
            transaction_id          BLOB NOT NULL,
            account_id              BLOB NOT NULL,
            occurred_at             TEXT NOT NULL,
            minor_units             INTEGER NOT NULL,
            currency                TEXT NOT NULL,
            merchant_identity_id    TEXT,
            primary_category_id     TEXT,
            category_confidence_bps INTEGER NOT NULL DEFAULT 0,
            category_source         TEXT NOT NULL,
            recurring_event_id      TEXT,
            review_status           TEXT NOT NULL,
            last_projected_op_seq   INTEGER NOT NULL,
            PRIMARY KEY (transaction_id, account_id)
        );
        CREATE TABLE IF NOT EXISTS projection_cursors (
            read_model_name     TEXT PRIMARY KEY,
            last_applied_op_seq INTEGER NOT NULL,
            last_rebuild_at     TEXT,
            content_checksum    INTEGER
        );
        -- Drift detection: the authoritative content checksum per read model
        -- (personal-cfo-0s0). Compared against a freshly computed checksum to
        -- detect divergence between the materialized projection and canonical
        -- state (reconciliation is personal-cfo-xn7).
        CREATE TABLE IF NOT EXISTS read_model_checksums (
            read_model_name  TEXT PRIMARY KEY,
            current_checksum INTEGER NOT NULL,
            computed_at      TEXT NOT NULL
        );
        -- Category taxonomy (plan §9.6, personal-cfo-d3p). Hierarchical via
        -- parent_id; type + forecast_behavior are constrained token sets. The
        -- default taxonomy is seeded at vault create (ensure_default_categories).
        CREATE TABLE IF NOT EXISTS categories (
            id                   BLOB PRIMARY KEY,
            household_id         BLOB,
            parent_id            BLOB,
            name                 TEXT NOT NULL,
            type                 TEXT NOT NULL
                CHECK (type IN ('income', 'expense', 'transfer', 'adjustment')),
            icon                 TEXT,
            color                TEXT,
            is_system            INTEGER NOT NULL DEFAULT 0,
            budget_default_minor INTEGER,
            forecast_behavior    TEXT NOT NULL
                CHECK (forecast_behavior IN (
                    'deterministic', 'variable_regular', 'variable_lumpy',
                    'ignore_cashflow', 'income'
                )),
            created_at           TEXT NOT NULL,
            updated_at           TEXT NOT NULL,
            -- A category cannot be its own parent (1-cycle). Deeper re-parenting
            -- cycles are blocked by the trigger below.
            CHECK (parent_id IS NULL OR parent_id <> id)
        );
        CREATE INDEX IF NOT EXISTS idx_categories_parent ON categories (parent_id);
        -- Prevent re-parenting cycles: if NEW.parent_id's ancestor chain reaches
        -- NEW.id, abort. (INSERT cannot form a multi-level cycle — a new id is
        -- not yet referenced — so only UPDATE OF parent_id needs guarding.)
        CREATE TRIGGER IF NOT EXISTS categories_no_parent_cycle
        BEFORE UPDATE OF parent_id ON categories
        WHEN NEW.parent_id IS NOT NULL
        BEGIN
            SELECT CASE WHEN (
                WITH RECURSIVE ancestors(id) AS (
                    SELECT NEW.parent_id
                    UNION ALL
                    SELECT c.parent_id FROM categories c
                    JOIN ancestors a ON c.id = a.id
                    WHERE c.parent_id IS NOT NULL
                )
                SELECT COUNT(*) FROM ancestors WHERE id = NEW.id
            ) > 0 THEN RAISE(ABORT, 'category parent cycle') END;
        END;
        -- Alternative names that map to a category (import/merchant matching).
        CREATE TABLE IF NOT EXISTS category_aliases (
            id          BLOB PRIMARY KEY,
            category_id BLOB NOT NULL,
            alias       TEXT NOT NULL UNIQUE,
            created_at  TEXT NOT NULL
        );
        -- Forecast persistence (plan §9.10, personal-cfo-63t). A forecast_runs
        -- header records what makes the run reproducible (input_snapshot_id,
        -- assumptions_hash, random_seed, deterministic_run); forecast_rows hold
        -- the per-date P10/P50/P90 projection + running balances; input snapshots
        -- capture the inputs a run was computed against. These tables are written
        -- by the forecast engine (personal-cfo-164u), not seeded at vault create.
        CREATE TABLE IF NOT EXISTS forecast_input_snapshots (
            id                          BLOB PRIMARY KEY,
            household_id                BLOB,
            created_at                  TEXT NOT NULL,
            ledger_cutoff_at            TEXT NOT NULL,
            included_entity_hashes_json TEXT NOT NULL,
            source_freshness_json       TEXT,
            schema_version              INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS forecast_runs (
            id                        BLOB PRIMARY KEY,
            household_id              BLOB,
            generated_at              TEXT NOT NULL,
            horizon_days              INTEGER NOT NULL,
            starting_cash_minor       INTEGER NOT NULL,
            model_version             TEXT,
            model_registry_json       TEXT,
            input_snapshot_id         BLOB,
            assumptions_hash          TEXT,
            assumptions_version       INTEGER,
            scenario_overlay_ids_json TEXT,
            random_seed               INTEGER,
            deterministic_run         INTEGER NOT NULL DEFAULT 1,
            p10_min_cash_minor        INTEGER,
            p50_min_cash_minor        INTEGER,
            p90_min_cash_minor        INTEGER,
            summary_json              TEXT
        );
        CREATE TABLE IF NOT EXISTS forecast_rows (
            id                        BLOB PRIMARY KEY,
            forecast_run_id           BLOB NOT NULL,
            date                      TEXT NOT NULL,
            description               TEXT,
            amount_p10_minor          INTEGER NOT NULL,
            amount_p50_minor          INTEGER NOT NULL,
            amount_p90_minor          INTEGER NOT NULL,
            running_balance_p10_minor INTEGER NOT NULL,
            running_balance_p50_minor INTEGER NOT NULL,
            running_balance_p90_minor INTEGER NOT NULL,
            source_type               TEXT NOT NULL CHECK (source_type IN (
                'starting_balance', 'income', 'recurring_bill', 'variable_spend',
                'credit_card_payment', 'transfer', 'scenario_event',
                'manual_entry', 'loan_payment', 'investment_cashflow'
            )),
            source_id                 BLOB,
            confidence_bps            INTEGER NOT NULL DEFAULT 0,
            explanation_json          TEXT,
            is_user_adjusted          INTEGER NOT NULL DEFAULT 0,
            computation_mode          TEXT NOT NULL CHECK (computation_mode IN (
                'deterministic_incremental', 'full_batch'
            )),
            stale_since               TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_forecast_rows_run_date
            ON forecast_rows (forecast_run_id, date);";

/// Build the op-log `affected_entities` JSON (a list of `{table, id}` pairs)
/// for a single affected entity, as the BLOB bytes stored on the row. Inputs
/// are a static table name and a UUID, so manual JSON is safe (no escaping) and
/// keeps `serde_json` out of the write path.
fn affected_entities_json(table: &str, id: Uuid) -> Vec<u8> {
    format!("[{{\"table\":\"{table}\",\"id\":\"{id}\"}}]").into_bytes()
}

fn ensure_node_id(conn: &Connection) -> Result<Uuid, DbError> {
    let existing: Option<Uuid> = conn
        .query_row("SELECT node_id FROM vault_meta LIMIT 1", [], |r| r.get(0))
        .optional()?;
    if let Some(node_id) = existing {
        return Ok(node_id);
    }
    let node_id = Uuid::now_v7();
    conn.execute("INSERT INTO vault_meta (node_id) VALUES (?1)", [node_id])?;
    Ok(node_id)
}

/// Default Argon2id `interactive_default` parameters seeded into a fresh vault.
///
/// These are **placeholders**: the vault module (`personal-cfo-vhv`) writes the
/// real parameters at vault creation, and `personal-cfo-0sqk` calibrates the
/// per-device-class profile and enforces a CI floor. They exist so a freshly
/// opened vault always has a complete, readable `vault_metadata` row.
const DEFAULT_KDF_ALGORITHM: &str = "argon2id";
const DEFAULT_KDF_MEMORY_KIB: i64 = 65_536;
const DEFAULT_KDF_TIME_COST: i64 = 3;
const DEFAULT_KDF_PARALLELISM: i64 = 1;

/// Seed the singleton `vault_metadata` row if it is absent (mirrors
/// [`ensure_node_id`]), and keep its `schema_version` stamp in step with the
/// migrated schema. Migrations advance `PRAGMA user_version` + the
/// `schema_migrations` tracker but never re-stamp this row, so without this
/// update a vault created under an older build reports schema-incoherent on
/// every open even after migrating cleanly (personal-cfo-4d8.27.1.3).
/// Idempotent across re-opens. Returns the new vault's id and creation time when THIS call
/// created the row, and `None` for an existing vault: the caller seeds only on `Some`.
/// Advance the write-once stamp to the version we just migrated to. Only move it FORWARD.
/// Existing-vault open refuses a higher stamp before bootstrap; this predicate also prevents
/// accidental down-stamping by any future internal caller.
fn advance_schema_stamp(conn: &Connection, schema_version: i64) -> Result<(), DbError> {
    conn.execute(
        "UPDATE vault_metadata SET schema_version = ?1
         WHERE singleton = 1 AND schema_version < ?1",
        params![schema_version],
    )?;
    Ok(())
}

fn ensure_vault_metadata(
    conn: &Connection,
    schema_version: i64,
) -> Result<Option<(Uuid, String)>, DbError> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM vault_metadata WHERE singleton = 1)",
        [],
        |r| r.get(0),
    )?;
    if exists {
        advance_schema_stamp(conn, schema_version)?;
        return Ok(None);
    }
    let (vault_id, created_at) = FIXED_VAULT_IDENTITY
        .with(|fixed| fixed.borrow().clone())
        .unwrap_or_else(|| (Uuid::now_v7(), Utc::now().to_rfc3339()));
    // Schema version 61 moved the household timezone off this row onto `households`. A
    // database caught between migrations (a crash, or a test that stops at a prefix) still has
    // the old column and no household table, so its row keeps the old shape and nothing is
    // seeded; the migration seeds it when it runs.
    let has_households: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'households')",
        [],
        |r| r.get(0),
    )?;
    if has_households {
        insert_vault_metadata(conn, &vault_id, schema_version, &created_at)?;
        // The genesis seed of the household and its first member, from the vault's own id and
        // creation time (personal-cfo-339).
        households::seed(conn, &vault_id, DEFAULT_HOUSEHOLD_TIMEZONE, &created_at)?;
    } else {
        conn.execute(
            "INSERT INTO vault_metadata (
                singleton, vault_id, schema_version, envelope_version,
                kdf_algorithm, kdf_memory_kib, kdf_time_cost, kdf_parallelism,
                household_timezone, manifest_pointer, created_at
            ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, ?9)",
            params![
                vault_id,
                schema_version,
                VAULT_ENVELOPE_VERSION,
                DEFAULT_KDF_ALGORITHM,
                DEFAULT_KDF_MEMORY_KIB,
                DEFAULT_KDF_TIME_COST,
                DEFAULT_KDF_PARALLELISM,
                DEFAULT_HOUSEHOLD_TIMEZONE,
                created_at,
            ],
        )?;
    }
    Ok(Some((vault_id, created_at)))
}

/// Insert the `vault_metadata` row of a vault whose schema has `households` (version 61 on). The
/// envelope and KDF fields describe THIS device's own envelope, never the origin's. Shared by the
/// creation path above and the snapshot installer, so the two write the same row.
pub(crate) fn insert_vault_metadata(
    conn: &Connection,
    vault_id: &Uuid,
    schema_version: i64,
    created_at: &str,
) -> Result<(), DbError> {
    conn.execute(
        "INSERT INTO vault_metadata (
            singleton, vault_id, schema_version, envelope_version,
            kdf_algorithm, kdf_memory_kib, kdf_time_cost, kdf_parallelism,
            manifest_pointer, created_at
        ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8)",
        params![
            vault_id,
            schema_version,
            VAULT_ENVELOPE_VERSION,
            DEFAULT_KDF_ALGORITHM,
            DEFAULT_KDF_MEMORY_KIB,
            DEFAULT_KDF_TIME_COST,
            DEFAULT_KDF_PARALLELISM,
            created_at,
        ],
    )?;
    Ok(())
}

thread_local! {
    /// The identity a vault created on THIS thread gets, when a conformance test fixed one.
    static FIXED_VAULT_IDENTITY: std::cell::RefCell<Option<(Uuid, String)>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` with every vault CREATED on this thread getting `vault_id` and `created_at` instead of a
/// fresh id and the clock (personal-cfo-32fmp.4). Everything a new vault seeds is a function of the
/// two (the categories, the household and its member, the system accounts), so a vault created
/// this way is the same vault in every run: the engine pin and the replay property hash its rows.
/// A conformance seam, not an API for creating vaults: the app never calls it, and it only affects
/// the thread that calls it, for the duration of `f`.
#[doc(hidden)]
pub fn with_fixed_vault_identity<T>(vault_id: Uuid, created_at: &str, f: impl FnOnce() -> T) -> T {
    FIXED_VAULT_IDENTITY
        .with(|fixed| *fixed.borrow_mut() = Some((vault_id, created_at.to_owned())));
    let result = f();
    FIXED_VAULT_IDENTITY.with(|fixed| *fixed.borrow_mut() = None);
    result
}

/// Create the vault's `vault_metadata` row and seed rows in ONE transaction when the vault is new,
/// and only stamp the schema version when it exists. A failure anywhere rolls back the metadata
/// row too, so a vault is never half-created (a row but no seeds, which creation-only seeding
/// would never repair).
fn create_vault_rows_if_new(conn: &mut Connection) -> Result<(), DbError> {
    let tx = conn.transaction()?;
    if let Some((vault_id, created_at)) = ensure_vault_metadata(&tx, migrations::CURRENT_VERSION)? {
        seed_new_vault(&tx, &vault_id, &created_at)?;
    }
    tx.commit()?;
    Ok(())
}

/// Write the seed rows of a NEW vault, in the transaction that created its `vault_metadata` row.
/// Every id and timestamp is a function of the vault (its id and creation time), so two vaults
/// with the same id and creation time seed identical rows. A seed row is never looked up by
/// recomputing its id: users rename and move seeded categories, and legacy vaults hold random
/// ids, so rows are always found by state.
fn seed_new_vault(conn: &Connection, vault_id: &Uuid, created_at: &str) -> Result<(), DbError> {
    ensure_system_accounts(conn)?;
    seed_default_categories(conn, vault_id, created_at)?;
    merchant_identity::seed_merchants(conn, created_at)?;
    Ok(())
}

/// The on-disk vault crypto envelope version (plan §6.2; ADR 0002). v1 is the
/// initial layout; `personal-cfo-vhv` bumps it when the envelope format changes.
const VAULT_ENVELOPE_VERSION: i64 = 1;

/// Default household timezone for a fresh vault. `personal-cfo-rr0` (date/tz
/// policy) reads and, with the onboarding flow, sets this.
const DEFAULT_HOUSEHOLD_TIMEZONE: &str = "UTC";

fn current_max_hlc(conn: &Connection) -> Result<i64, DbError> {
    let max: i64 = conn.query_row(
        "SELECT COALESCE(MAX(hlc_timestamp), 0) FROM operation_log",
        [],
        |r| r.get(0),
    )?;
    Ok(max)
}

fn find_by_idempotency_key(conn: &Connection, key: &str) -> Result<Option<i64>, DbError> {
    let op_seq = conn
        .query_row(
            "SELECT op_seq FROM command_idempotency_keys WHERE idempotency_key = ?1",
            [key],
            |r| r.get(0),
        )
        .optional()?;
    Ok(op_seq)
}

fn currency_from_code(code: &str) -> Result<Currency, DbError> {
    match code {
        "USD" => Ok(Currency::Usd),
        "EUR" => Ok(Currency::Eur),
        other => Err(DbError::InvalidCommand(format!("unknown currency {other}"))),
    }
}

/// Auto-create the system ledger accounts at vault init (plan §9.3): an
/// opening-balance equity account and catch-alls for unmatched income/expense.
fn ensure_system_accounts(conn: &Connection) -> Result<(), DbError> {
    ensure_system_ledger_account(
        conn,
        "opening_balance_equity",
        Currency::Usd,
        AccountKind::Equity,
    )?;
    ensure_system_ledger_account(conn, "unmatched_income", Currency::Usd, AccountKind::Income)?;
    ensure_system_ledger_account(
        conn,
        "unmatched_expense",
        Currency::Usd,
        AccountKind::Expense,
    )?;
    Ok(())
}

/// A top-level group in the default category taxonomy: its accounting `type`,
/// its own `forecast_behavior`, and its leaf categories (each with a forecast
/// behavior; leaves inherit the group's `type`).
struct CategoryGroup {
    name: &'static str,
    category_type: &'static str,
    forecast_behavior: &'static str,
    leaves: &'static [(&'static str, &'static str)],
}

/// The default, user-editable category taxonomy seeded into a fresh vault
/// (plan §9.6). The per-category `forecast_behavior` is a heuristic default:
/// fixed recurring bills are `deterministic`, regular variable spend is
/// `variable_regular`, irregular spend is `variable_lumpy`, transfers are
/// `ignore_cashflow`, and income is `income`. Users re-classify later (bac).
const DEFAULT_TAXONOMY: &[CategoryGroup] = &[
    CategoryGroup {
        name: "Income",
        category_type: "income",
        forecast_behavior: "income",
        leaves: &[
            ("Salary", "income"),
            ("Hourly Wages", "income"),
            ("Contractor/Freelance", "income"),
            ("Bonus/Commission", "income"),
            ("Rental Income", "income"),
            ("Investment Income", "income"),
            ("Benefits", "income"),
        ],
    },
    CategoryGroup {
        name: "Housing",
        category_type: "expense",
        forecast_behavior: "variable_regular",
        leaves: &[
            ("Rent/Mortgage", "deterministic"),
            ("Property Tax", "variable_lumpy"),
            ("HOA", "deterministic"),
            ("Utilities", "variable_regular"),
            ("Internet/Phone", "deterministic"),
            ("Insurance", "deterministic"),
            ("Maintenance", "variable_lumpy"),
        ],
    },
    CategoryGroup {
        name: "Food and Drink",
        category_type: "expense",
        forecast_behavior: "variable_regular",
        leaves: &[
            ("Groceries", "variable_regular"),
            ("Restaurants", "variable_regular"),
            ("Coffee", "variable_regular"),
            ("Alcohol/Bars", "variable_lumpy"),
        ],
    },
    CategoryGroup {
        name: "Transportation",
        category_type: "expense",
        forecast_behavior: "variable_regular",
        leaves: &[
            ("Gas", "variable_regular"),
            ("Auto Payment", "deterministic"),
            ("Auto Insurance", "deterministic"),
            ("Maintenance", "variable_lumpy"),
            ("Parking/Tolls", "variable_lumpy"),
            ("Public Transit", "variable_regular"),
            ("Rideshare", "variable_lumpy"),
        ],
    },
    CategoryGroup {
        name: "Debt",
        category_type: "expense",
        forecast_behavior: "deterministic",
        // "Credit Card Payment" is intentionally NOT here — a card payment is money
        // movement (checking -> card), not spend, so it lives under "Transfers"
        // (ADR 0030 addendum 2026-07-11, personal-cfo-4d8.25.21).
        leaves: &[
            ("Student Loan", "deterministic"),
            ("Auto Loan", "deterministic"),
            ("Personal Loan", "deterministic"),
        ],
    },
    CategoryGroup {
        name: "Health",
        category_type: "expense",
        forecast_behavior: "variable_regular",
        leaves: &[
            ("Insurance Premiums", "deterministic"),
            ("Medical", "variable_lumpy"),
            ("Dental", "variable_lumpy"),
            ("Pharmacy", "variable_regular"),
        ],
    },
    CategoryGroup {
        name: "Family",
        category_type: "expense",
        forecast_behavior: "variable_regular",
        leaves: &[
            ("Childcare", "variable_regular"),
            ("Education", "variable_lumpy"),
            ("Pet Care", "variable_lumpy"),
        ],
    },
    CategoryGroup {
        name: "Lifestyle",
        category_type: "expense",
        forecast_behavior: "variable_lumpy",
        leaves: &[
            ("Shopping", "variable_lumpy"),
            ("Travel", "variable_lumpy"),
            ("Entertainment", "variable_lumpy"),
            ("Subscriptions", "deterministic"),
            ("Fitness", "variable_regular"),
            ("Gifts/Donations", "variable_lumpy"),
        ],
    },
    CategoryGroup {
        name: "Savings and Investments",
        category_type: "transfer",
        forecast_behavior: "ignore_cashflow",
        leaves: &[
            ("Emergency Fund", "variable_regular"),
            ("Brokerage Transfer", "variable_lumpy"),
            ("Retirement Contribution", "deterministic"),
            ("HSA Contribution", "deterministic"),
        ],
    },
    CategoryGroup {
        name: "Transfers",
        category_type: "transfer",
        forecast_behavior: "ignore_cashflow",
        leaves: &[
            ("Internal Transfer", "ignore_cashflow"),
            // A credit-card payment moves cash from a liquid account to the card
            // (ADR 0030 addendum 2026-07-11) — a transfer, excluded from spend totals
            // and recurring-bill detection; the card's statement forecast models it.
            ("Credit Card Payment", "ignore_cashflow"),
            ("Reimbursement", "ignore_cashflow"),
            ("Cash Withdrawal", "ignore_cashflow"),
        ],
    },
    CategoryGroup {
        name: "Taxes",
        category_type: "expense",
        forecast_behavior: "variable_regular",
        leaves: &[
            ("Federal Tax", "variable_regular"),
            ("State Tax", "variable_regular"),
            ("Local Tax", "variable_regular"),
            ("Quarterly Estimated Tax", "variable_lumpy"),
        ],
    },
];

/// Seed the default category taxonomy (plan §9.6, personal-cfo-d3p) into a fresh
/// vault. Idempotent: if any system category already exists, do nothing. Mirrors
/// [`ensure_system_accounts`]. Each row is `is_system = 1`; leaves point at their
/// group via `parent_id`.
/// The default forecast behavior for a new category of `category_type` (ADR 0030):
/// income tracks as income; transfers/adjustments are cashflow-neutral; everything
/// else (expenses) varies regularly. A user can refine it later.
fn default_forecast_behavior(category_type: &str) -> &'static str {
    match category_type {
        "income" => "income",
        "transfer" | "adjustment" => "ignore_cashflow",
        _ => "variable_regular",
    }
}

/// Require that `id` names an existing **user** category, for identity-changing
/// commands (re-parent). A system category's identity is fixed — only its appearance
/// (color + icon) is editable (ADR 0030 amendment, kogu) — so a system row, or a
/// missing one, is rejected with a clean [`DbError::InvalidCommand`].
fn require_user_category(tx: &Connection, id: CategoryId) -> Result<(), DbError> {
    let is_system: Option<bool> = tx
        .query_row(
            "SELECT is_system FROM categories WHERE id = ?1",
            [id.as_uuid()],
            |r| r.get::<_, i64>(0).map(|v| v != 0),
        )
        .optional()?;
    match is_system {
        None => Err(DbError::InvalidCommand(
            "category does not exist".to_owned(),
        )),
        Some(true) => Err(DbError::InvalidCommand(
            "a system category cannot be re-parented (its identity is fixed)".to_owned(),
        )),
        Some(false) => Ok(()),
    }
}

/// True if making `moving` a child of `new_parent` would create a cycle — i.e.
/// `moving` already appears in `new_parent`'s ancestor chain (this also covers
/// `new_parent == moving`). Mirrors the `categories_no_parent_cycle` trigger so
/// the command can reject with a clean error before the DB-level backstop fires.
fn would_create_category_cycle(
    tx: &Connection,
    new_parent: Uuid,
    moving: Uuid,
) -> Result<bool, DbError> {
    let count: i64 = tx.query_row(
        "WITH RECURSIVE ancestors(id) AS (
            SELECT ?1
            UNION ALL
            SELECT c.parent_id FROM categories c
            JOIN ancestors a ON c.id = a.id
            WHERE c.parent_id IS NOT NULL
        )
        SELECT COUNT(*) FROM ancestors WHERE id = ?2",
        params![new_parent, moving],
        |r| r.get(0),
    )?;
    Ok(count > 0)
}

/// The assumption event a manual future entry is stored as: a base, `user_override`
/// `one_time_event` with the entry's canonical parameters.
fn manual_entry_event(
    id: Uuid,
    amount: Money,
    occurs_on: NaiveDate,
    label: &str,
    account_id: Option<Uuid>,
) -> NewAssumptionEvent {
    NewAssumptionEvent {
        id,
        kind: AssumptionKind::OneTimeEvent,
        target_entity_type: None,
        target_entity_id: None,
        params_json: manual_entry::build_params_json(amount, occurs_on, label, account_id),
        source: AssumptionSource::UserOverride,
        scenario_id: None,
    }
}

/// Seed the default category taxonomy of a NEW vault (called only from [`seed_new_vault`]).
///
/// Ids are content ids of the seed's names under the vault's derivation key (the group, or the
/// group and the leaf: leaf names are unique within a group, and the parent's id is not needed in
/// the parts), and both timestamps are the vault's creation time, so two vaults with the same id
/// and creation time seed identical rows. The ids are for seeding only: a seeded category is
/// renamed and moved by users, and a legacy vault holds random ids, so a seed row is never found
/// by recomputing its id.
fn seed_default_categories(
    conn: &Connection,
    vault_id: &Uuid,
    created_at: &str,
) -> Result<(), DbError> {
    let key = core_ids::DerivedIdKey::for_vault(vault_id);
    for group in DEFAULT_TAXONOMY {
        let group_id = key.content_id(CATEGORY_SEED_TAG, &[group.name.as_bytes()])?;
        insert_system_category(
            conn,
            group_id,
            None,
            group.name,
            group.category_type,
            group.forecast_behavior,
            created_at,
        )?;
        for (leaf_name, leaf_behavior) in group.leaves {
            let leaf_id = key.content_id(
                CATEGORY_SEED_TAG,
                &[group.name.as_bytes(), leaf_name.as_bytes()],
            )?;
            insert_system_category(
                conn,
                leaf_id,
                Some(group_id),
                leaf_name,
                group.category_type,
                leaf_behavior,
                created_at,
            )?;
        }
    }
    Ok(())
}

/// The content-id tag of a seeded category (`[group]` or `[group, leaf]`).
const CATEGORY_SEED_TAG: &str = "category.seed";

/// The content-id tag of a system ledger account (`[role, currency code]`).
const SYSTEM_LEDGER_ACCOUNT_TAG: &str = "system-ledger-account";

fn insert_system_category(
    conn: &Connection,
    id: Uuid,
    parent_id: Option<Uuid>,
    name: &str,
    category_type: &str,
    forecast_behavior: &str,
    now: &str,
) -> Result<(), DbError> {
    conn.execute(
        "INSERT INTO categories (
            id, household_id, parent_id, name, type, icon, color, is_system,
            budget_default_minor, forecast_behavior, created_at, updated_at
        ) VALUES (?1, NULL, ?2, ?3, ?4, NULL, NULL, 1, NULL, ?5, ?6, ?6)",
        params![id, parent_id, name, category_type, forecast_behavior, now],
    )?;
    Ok(())
}

/// Find (or create) the system ledger account for `(role, currency)`: the class-1 map first, then a
/// content-derived id on a miss.
fn ensure_system_ledger_account(
    conn: &Connection,
    role: &str,
    currency: Currency,
    kind: AccountKind,
) -> Result<LedgerAccountId, DbError> {
    let existing: Option<Uuid> = conn
        .query_row(
            "SELECT ledger_account_id FROM system_ledger_accounts WHERE role = ?1 AND currency = ?2",
            params![role, currency.code()],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(uuid) = existing {
        return Ok(LedgerAccountId::from_uuid(uuid));
    }
    // Not found: derive the id from the pair and the vault (a content id, independent of any
    // command), so two devices that create the same pair independently converge on one row. The
    // map is class 1 (ADR 0074 Addendum G): a replica holds the origin's rows from genesis, legacy
    // random ids included, and finds them here before it derives anything.
    let vault_id: Uuid = conn.query_row(
        "SELECT vault_id FROM vault_metadata WHERE singleton = 1",
        [],
        |r| r.get(0),
    )?;
    let ledger_account_id =
        LedgerAccountId::from_uuid(core_ids::DerivedIdKey::for_vault(&vault_id).content_id(
            SYSTEM_LEDGER_ACCOUNT_TAG,
            &[role.as_bytes(), currency.code().as_bytes()],
        )?);
    insert_ledger_account(conn, ledger_account_id, kind, currency)?;
    conn.execute(
        "INSERT INTO system_ledger_accounts (role, currency, ledger_account_id) VALUES (?1, ?2, ?3)",
        params![role, currency.code(), ledger_account_id.as_uuid()],
    )?;
    Ok(ledger_account_id)
}

fn insert_ledger_account(
    conn: &Connection,
    id: LedgerAccountId,
    kind: AccountKind,
    currency: Currency,
) -> Result<(), DbError> {
    conn.execute(
        "INSERT INTO ledger_accounts (id, kind, normal_balance, currency) VALUES (?1, ?2, ?3, ?4)",
        params![
            id.as_uuid(),
            kind.as_str(),
            kind.normal_balance().as_str(),
            currency.code(),
        ],
    )?;
    Ok(())
}

/// A category's display name, or the id itself if it can't be resolved (defensive — used only for
/// the band-drift signal's UI copy, personal-cfo-5ie.8).
fn category_display_name(conn: &Connection, category_id: &str) -> Result<String, DbError> {
    let Ok(uuid) = Uuid::parse_str(category_id) else {
        return Ok(category_id.to_owned());
    };
    Ok(conn
        .query_row("SELECT name FROM categories WHERE id = ?1", [uuid], |r| {
            r.get::<_, String>(0)
        })
        .optional()?
        .unwrap_or_else(|| category_id.to_owned()))
}

/// Persist a balanced ledger transaction. Postings are inserted first and the
/// header last, so the DB-side balance trigger (ADR 0007) fires once the full
/// transaction is present and rejects any imbalance at insert time.
fn persist_transaction(conn: &Connection, txn: &LedgerTransaction) -> Result<(), DbError> {
    let posting_date = txn.occurred_at().date_naive().to_string();
    for posting in txn.postings() {
        conn.execute(
            "INSERT INTO ledger_postings (
                transaction_id, ledger_account_id, minor_units, currency, currency_exponent, posting_date
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                txn.id().as_uuid(),
                posting.account().as_uuid(),
                posting.amount().minor_units(),
                posting.amount().currency().code(),
                i64::from(posting.amount().currency_exponent()),
                posting_date,
            ],
        )?;
    }
    conn.execute(
        "INSERT INTO ledger_transactions (id, operation_id, occurred_at, currency) VALUES (?1, ?2, ?3, ?4)",
        params![
            txn.id().as_uuid(),
            // operation_id joins operation_log.command_id, a BLOB (ADR 0011, 0s0).
            txn.operation_id().as_uuid(),
            txn.occurred_at().to_rfc3339(),
            txn.currency().code(),
        ],
    )?;
    Ok(())
}

/// Reverse `txn_uuid` (invert every posting, dated at `occurred_at`) and hide both the original
/// and the reversal from every view — so balances net to zero while the ledger stays
/// append-only (ADR 0007 §9). The caller has verified the transaction exists and is not already
/// voided. Shared by `VoidTransaction` and `UnconfirmObligation`.
///
/// The reversal's id is a KEYED id of the original transaction (`ids.keyed`, consuming no ordinal):
/// whether a reversal is minted at all depends on the base (the original may already be voided),
/// so it must not shift the ordinals of the ids a command mints after it.
fn reverse_and_hide_transaction(
    conn: &Connection,
    txn_uuid: Uuid,
    currency: Currency,
    occurred_at: DateTime<Utc>,
    command_id: Uuid,
    ids: &core_ids::DerivedIds,
    voided_at: &str,
) -> Result<(), DbError> {
    let mut stmt = conn.prepare(
        "SELECT ledger_account_id, minor_units FROM ledger_postings WHERE transaction_id = ?1
         ORDER BY ledger_account_id, minor_units",
    )?;
    let legs: Vec<(Uuid, i64)> = stmt
        .query_map([txn_uuid], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    drop(stmt);
    let mut reversal_postings = Vec::with_capacity(legs.len());
    for (account_uuid, minor) in legs {
        reversal_postings.push(Posting::new(
            LedgerAccountId::from_uuid(account_uuid),
            Money::new(minor, currency).checked_neg()?,
        ));
    }
    let reversal_id = TransactionId::from_uuid(ids.keyed("txn.reversal", &[txn_uuid.as_bytes()])?);
    let reversal = LedgerTransaction::new(
        reversal_id,
        OperationId::from_uuid(command_id),
        occurred_at,
        reversal_postings,
    )
    .map_err(|e| DbError::InvalidCommand(e.to_string()))?;
    persist_transaction(conn, &reversal)?;
    conn.execute(
        "UPDATE ledger_transactions SET voided_at = ?1 WHERE id IN (?2, ?3)",
        params![voided_at, txn_uuid, reversal_id.as_uuid()],
    )?;
    Ok(())
}

/// Record a committed transaction's display detail (personal-cfo-byxe): a free-text
/// `memo` + `counterparty`, kept beside the pure ledger. A no-op when both are
/// absent, so a detail-less manual transaction leaves no row (the list LEFT JOINs).
/// The raw imported source fields behind a committed transaction (ADR 0045 §2,
/// personal-cfo-4d8.24.1.4) — every column the importer captured, plus which
/// source produced them and when it was imported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedTransactionFields {
    /// The source format/type token, e.g. `csv` / `ofx` (from `source_batches`).
    pub source_type: String,
    /// When the batch was imported (RFC 3339), if recorded.
    pub imported_at: Option<String>,
    /// Every captured source field as `(key, value)`, key-sorted.
    pub fields: Vec<(String, String)>,
}

/// Parse a `source_records.normalized_json` object into key-sorted `(key, value)`
/// pairs. Values are strings as written; a non-string JSON value is stringified
/// (importers write string values, so this is defensive). A malformed/non-object
/// JSON yields an empty list rather than an error (the row is still shown).
fn parse_normalized_fields(json: &str) -> Vec<(String, String)> {
    serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(json)
        .map(|map| {
            map.into_iter()
                .map(|(key, value)| {
                    let text = match value {
                        serde_json::Value::String(s) => s,
                        serde_json::Value::Null => String::new(),
                        other => other.to_string(),
                    };
                    (key, text)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn record_transaction_detail(
    conn: &Connection,
    transaction_id: Uuid,
    memo: Option<&str>,
    counterparty: Option<&str>,
    transaction_date: Option<&str>,
    created_at: &str,
) -> Result<(), DbError> {
    if memo.is_none() && counterparty.is_none() && transaction_date.is_none() {
        return Ok(());
    }
    conn.execute(
        "INSERT OR REPLACE INTO transaction_details
            (transaction_id, memo, counterparty, transaction_date, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            transaction_id,
            memo,
            counterparty,
            transaction_date,
            created_at
        ],
    )?;
    Ok(())
}

/// The assertion-anchored balance (ADR 0027, personal-cfo-ueg6): the latest
/// balance observation — a manual assertion or a connector-synced balance
/// (2026-09-02 addendum, yl53) — plus the postings dated strictly after it.
/// With no observation it is the plain posting sum (backward compatible). `account_id` is the account
/// UUID (assertions key on it); `ledger_account_id` is its ledger account.
pub(crate) fn assertion_anchored_balance(
    conn: &Connection,
    account_id: Uuid,
    ledger_account_id: Uuid,
) -> Result<i64, DbError> {
    let latest: Option<(i64, String)> = conn
        .query_row(
            "SELECT balance_amount_minor, observed_at FROM balance_observations
             WHERE account_id = ?1 AND source IN ('manual', 'connector_sync')
             ORDER BY observed_at DESC, created_at DESC, id DESC LIMIT 1",
            [account_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match latest {
        Some((asserted, observed_at)) => {
            let after: i64 = conn.query_row(
                "SELECT COALESCE(SUM(minor_units), 0) FROM ledger_postings
                 WHERE ledger_account_id = ?1 AND posting_date > ?2",
                params![ledger_account_id, observed_at],
                |r| r.get(0),
            )?;
            asserted
                .checked_add(after)
                .ok_or_else(|| DbError::InvalidCommand("balance overflow".to_owned()))
        }
        None => Ok(conn.query_row(
            "SELECT COALESCE(SUM(minor_units), 0) FROM ledger_postings
             WHERE ledger_account_id = ?1",
            [ledger_account_id],
            |r| r.get(0),
        )?),
    }
}

/// The derived auto-reconciling adjustment ("plug", ADR 0027) for an account: the
/// still-unexplained amount of its latest observation (manual or connector-
/// synced, ADR 0027 addendum) = asserted − (prior observation + real postings
/// in the window since it). `None` when there is no observation.
/// Recomputed on read, so it shrinks as real postings explain the gap.
pub(crate) fn unexplained_adjustment(
    conn: &Connection,
    account_id: Uuid,
    ledger_account_id: Uuid,
) -> Result<Option<i64>, DbError> {
    let latest: Option<(i64, String, String)> = conn
        .query_row(
            "SELECT balance_amount_minor, observed_at, source FROM balance_observations
             WHERE account_id = ?1 AND source IN ('manual', 'connector_sync')
             ORDER BY observed_at DESC, created_at DESC, id DESC LIMIT 1",
            [account_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((asserted, observed_at, source)) = latest else {
        return Ok(None);
    };
    // Observations compare ACROSS days, not within one: a same-day sibling is
    // superseded by last-wins, and a posting (date-granular) could never land
    // inside a degenerate same-day window (yl53 review). The prior is the
    // newest observation on an EARLIER day.
    let prior: Option<(i64, String)> = conn
        .query_row(
            "SELECT balance_amount_minor, observed_at FROM balance_observations
             WHERE account_id = ?1 AND source IN ('manual', 'connector_sync')
               AND observed_at < ?2
             ORDER BY observed_at DESC, created_at DESC, id DESC LIMIT 1",
            params![account_id, observed_at],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    // A FIRST-ever observation that came from a connector is the provider's
    // baseline truth, not a user-visible discrepancy: without it these
    // accounts had no plug at all, and a plug equal to the pre-history
    // balance would tank Forecast Readiness while asking the user to explain
    // something no action can (ADR 0027 addendum).
    if prior.is_none() && source == "connector_sync" {
        return Ok(None);
    }
    // Postings explaining the gap: those in (prior assertion date, this date], or
    // everything up to this date when there is no prior assertion.
    let in_window: i64 = match &prior {
        Some((_, prior_date)) => conn.query_row(
            "SELECT COALESCE(SUM(minor_units), 0) FROM ledger_postings
             WHERE ledger_account_id = ?1 AND posting_date > ?2 AND posting_date <= ?3",
            params![ledger_account_id, prior_date, observed_at],
            |r| r.get(0),
        )?,
        None => conn.query_row(
            "SELECT COALESCE(SUM(minor_units), 0) FROM ledger_postings
             WHERE ledger_account_id = ?1 AND posting_date <= ?2",
            params![ledger_account_id, observed_at],
            |r| r.get(0),
        )?,
    };
    let explained = prior
        .map_or(0, |(b, _)| b)
        .checked_add(in_window)
        .ok_or_else(|| DbError::InvalidCommand("adjustment overflow".to_owned()))?;
    let unexplained = asserted
        .checked_sub(explained)
        .ok_or_else(|| DbError::InvalidCommand("adjustment overflow".to_owned()))?;
    Ok(Some(unexplained))
}

fn read_account_balance(conn: &Connection, id: AccountId) -> Result<Option<Money>, DbError> {
    let row: Option<(Uuid, String)> = conn
        .query_row(
            "SELECT ledger_account_id, currency FROM accounts WHERE id = ?1",
            [id.as_uuid()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((ledger_account_id, currency_code)) = row else {
        return Ok(None);
    };
    let currency = currency_from_code(&currency_code)?;
    let sum = assertion_anchored_balance(conn, id.as_uuid(), ledger_account_id)?;
    Ok(Some(Money::new(sum, currency)))
}

/// The stored columns behind an [`AccountView`]: `(name, cashflow_role, subtype, active,
/// notes, linked_account_id)`. Named to keep the `query_row` type out of
/// `type_complexity`'s way.
type AccountRow = (
    String,
    String,
    Option<String>,
    i64,
    Option<String>,
    Option<Uuid>,
);

fn read_account_view(conn: &Connection, id: AccountId) -> Result<Option<AccountView>, DbError> {
    let row: Option<AccountRow> = conn
        .query_row(
            "SELECT name, cashflow_role, subtype, active, notes, linked_account_id
             FROM accounts WHERE id = ?1",
            [id.as_uuid()],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;
    let Some((name, cashflow_role, subtype, active, notes, linked_uuid)) = row else {
        return Ok(None);
    };
    let balance = read_account_balance(conn, id)?
        .ok_or_else(|| DbError::InvalidCommand("account row without balance".to_owned()))?;
    let linked_account_id = linked_uuid.map(AccountId::from_uuid);
    let linked_account_name = read_link_partner_name(conn, id, linked_uuid)?;
    Ok(Some(AccountView {
        id,
        name,
        cashflow_role,
        subtype,
        active: active != 0,
        balance,
        notes,
        linked_account_id,
        linked_account_name,
    }))
}

/// Resolve an account's link-partner name for display (ADR 0044 §5), working both
/// directions: if THIS account points at a liability (`forward` is `Some`), return that
/// liability's name; otherwise return the name of the asset that points at THIS account
/// (the reverse lookup a liability uses). Only an ACTIVE partner surfaces a chip, so an
/// archived partner leaves no stale "Linked to …" on the live account. `None` when
/// unlinked (or the partner is archived). One-to-one is enforced on write, so at most one
/// asset points at a given liability; the `ORDER BY` keeps the read deterministic anyway.
fn read_link_partner_name(
    conn: &Connection,
    id: AccountId,
    forward: Option<Uuid>,
) -> Result<Option<String>, DbError> {
    if let Some(target) = forward {
        return conn
            .query_row(
                "SELECT name FROM accounts WHERE id = ?1 AND active = 1",
                [target],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into);
    }
    conn.query_row(
        "SELECT name FROM accounts WHERE linked_account_id = ?1 AND active = 1
         ORDER BY name COLLATE NOCASE, id LIMIT 1",
        [id.as_uuid()],
        |r| r.get(0),
    )
    .optional()
    .map_err(Into::into)
}

/// Read every account as a [`AccountView`], ordered by name (case-insensitive).
/// The balance is summed per account from canonical postings, like the
/// single-account read; at personal-vault account counts the per-row balance
/// query is negligible.
fn read_account_views(conn: &Connection) -> Result<Vec<AccountView>, DbError> {
    let mut stmt = conn.prepare("SELECT id FROM accounts ORDER BY name COLLATE NOCASE, id")?;
    let ids: Vec<AccountId> = stmt
        .query_map([], |r| r.get::<_, Uuid>(0).map(AccountId::from_uuid))?
        .collect::<Result<_, _>>()?;
    let mut views = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(view) = read_account_view(conn, id)? {
            views.push(view);
        }
    }
    Ok(views)
}

/// Compute the type-based cash-tier rollups (ADR 0028, personal-cfo-9dgg).
///
/// Every `LiquidCash` account's assertion-anchored balance (ADR 0027) is bucketed
/// by its subtype — checking/cash (and any unclassified liquid) into spendable,
/// savings/money_market into reserve — so `net = spendable + reserve` is exactly
/// the sum of all liquid accounts. Single-currency like the forecast: the liquid
/// accounts' shared currency, or the base-currency setting (then USD) when there
/// are none. Mixed-currency liquid accounts are rejected, as in the forecast.
fn cash_tier_rollups(conn: &Connection) -> Result<CashTiers, DbError> {
    let mut stmt = conn.prepare(
        // `active = 1`: an archived account has left the household's forecast
        // (ADR 0056). This filter MUST move in lockstep with the other five liquid
        // reads — see the ADR; splitting them breaks the reconciliation invariant.
        "SELECT id, currency, ledger_account_id, subtype
         FROM accounts WHERE cashflow_role = 'liquid_cash' AND active = 1",
    )?;
    let accounts: Vec<(Uuid, String, Uuid, Option<String>)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<_, _>>()?;

    // Single currency, mirroring `liquid_starting_balance`.
    let mut currency_code: Option<String> = None;
    for (_, code, _, _) in &accounts {
        match &currency_code {
            None => currency_code = Some(code.clone()),
            Some(existing) if existing != code => {
                return Err(DbError::InvalidCommand(
                    "Cash tiers do not support mixed-currency liquid accounts yet".to_owned(),
                ));
            }
            Some(_) => {}
        }
    }
    let currency = match &currency_code {
        Some(code) => currency_from_code(code)?,
        None => forecast::reporting_currency(conn)?.unwrap_or(Currency::Usd),
    };

    // Batched assertion-anchored balances (personal-cfo-3fdd.3c): one query for
    // every liquid account's latest manual assertion, one for the posting sums
    // after each account's anchor (the full sum when unasserted) — replacing the
    // per-account `assertion_anchored_balance` query pair while producing exactly
    // its results.
    let mut assertions: std::collections::HashMap<Uuid, i64> = std::collections::HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT account_id, balance_amount_minor
             FROM (SELECT account_id, balance_amount_minor,
                          ROW_NUMBER() OVER (PARTITION BY account_id
                                             ORDER BY observed_at DESC, created_at DESC, id DESC) AS rn
                     FROM balance_observations WHERE source IN ('manual', 'connector_sync'))
             WHERE rn = 1",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, Uuid>(0)?, r.get::<_, i64>(1)?)))?;
        for row in rows {
            let (account_id, asserted) = row?;
            assertions.insert(account_id, asserted);
        }
    }
    let mut posting_sums: std::collections::HashMap<Uuid, i64> = std::collections::HashMap::new();
    {
        // Per liquid account: the postings dated strictly after its latest
        // observation (manual or connector-synced), or all postings when it
        // has none (ADR 0027 anchoring + 2026-09-02 addendum).
        let mut stmt = conn.prepare(
            "WITH latest AS (
                 SELECT account_id, observed_at
                 FROM (SELECT account_id, observed_at,
                              ROW_NUMBER() OVER (PARTITION BY account_id
                                                 ORDER BY observed_at DESC, created_at DESC, id DESC) AS rn
                         FROM balance_observations WHERE source IN ('manual', 'connector_sync'))
                 WHERE rn = 1
             )
             SELECT a.id, COALESCE(SUM(lp.minor_units), 0)
             FROM accounts a
             LEFT JOIN latest l ON l.account_id = a.id
             LEFT JOIN ledger_postings lp
                    ON lp.ledger_account_id = a.ledger_account_id
                   AND (l.observed_at IS NULL OR lp.posting_date > l.observed_at)
             WHERE a.cashflow_role = 'liquid_cash' AND a.active = 1
             GROUP BY a.id",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, Uuid>(0)?, r.get::<_, i64>(1)?)))?;
        for row in rows {
            let (account_id, sum) = row?;
            posting_sums.insert(account_id, sum);
        }
    }

    let overflow = || DbError::InvalidCommand("cash tier overflow".to_owned());
    let mut spendable: i64 = 0;
    let mut reserve: i64 = 0;
    for (account_id, _, _ledger_account_id, subtype) in &accounts {
        let balance = assertions
            .get(account_id)
            .copied()
            .unwrap_or(0)
            .checked_add(posting_sums.get(account_id).copied().unwrap_or(0))
            .ok_or_else(|| DbError::InvalidCommand("balance overflow".to_owned()))?;
        // Unclassified liquid (NULL or an unknown token) folds into spendable, so
        // the net always equals the sum of every liquid account.
        let tier = subtype
            .as_deref()
            .and_then(AccountSubtype::from_token)
            .and_then(AccountSubtype::cash_tier)
            .unwrap_or(CashTier::Spendable);
        match tier {
            CashTier::Spendable => {
                spendable = spendable.checked_add(balance).ok_or_else(overflow)?
            }
            CashTier::Reserve => reserve = reserve.checked_add(balance).ok_or_else(overflow)?,
        }
    }
    let net = spendable.checked_add(reserve).ok_or_else(overflow)?;
    Ok(CashTiers {
        spendable: Money::new(spendable, currency),
        reserve: Money::new(reserve, currency),
        net: Money::new(net, currency),
    })
}

/// Parse a `group_concat(lower(hex(tag_id)))` string into a tag-id list (empty when
/// the transaction has no tags, i.e. the aggregate is `NULL`).
fn parse_tag_ids(concat: Option<&str>) -> Vec<TagId> {
    concat
        .map(|s| {
            s.split(',')
                .filter(|hex| !hex.is_empty())
                .filter_map(|hex| Uuid::parse_str(hex).ok())
                .map(TagId::from_uuid)
                .collect()
        })
        .unwrap_or_default()
}

/// The `TransactionRow` projection's SELECT columns. Shared by the recent-list read,
/// the filtered page read, and the duplicate-candidates read so a row is built
/// identically everywhere (the join to `accounts` in `TXN_ROW_FROM` restricts to
/// user-account postings). Tags / split counts / import provenance come from the
/// pre-aggregated LEFT JOINs in `TXN_ROW_FROM` (personal-cfo-3fdd.3a) — each side
/// table is scanned once per statement instead of once per result row.
///
/// The reviewed expression (ADR 0032: explicit override, else imported = 0 /
/// manual = 1 derived from provenance) is duplicated in `read_transaction_page`'s
/// `unreviewed_only` filter — keep the two in sync.
const TXN_ROW_COLUMNS: &str = "lt.id, a.id, a.name, lt.occurred_at, lp.minor_units, lp.currency,
                td.memo, td.counterparty, tc.category_id,
                COALESCE(tr.reviewed, CASE WHEN prov.entity_id IS NULL THEN 1 ELSE 0 END),
                td.note,
                tags.tag_concat,
                COALESCE(splits.line_count, 0),
                tc.source, tc.confidence_bps,
                td.transaction_date,
                -- The OTHER user account this transaction moved money against
                -- (personal-cfo-4d8.27.8.1) — see the `counter` join below. Appended
                -- last: the tuple is read positionally.
                counter.acct_id, counter.acct_name";

/// The `TransactionRow` projection's FROM + JOINs (user-account postings only).
const TXN_ROW_FROM: &str = "FROM ledger_postings lp
         JOIN ledger_transactions lt ON lt.id = lp.transaction_id
         JOIN ledger_accounts la ON la.id = lp.ledger_account_id
         JOIN accounts a ON a.ledger_account_id = la.id
         LEFT JOIN transaction_details td ON td.transaction_id = lt.id
         LEFT JOIN transaction_categorizations tc ON tc.transaction_id = lt.id
         LEFT JOIN transaction_reviews tr ON tr.transaction_id = lt.id
         LEFT JOIN (SELECT transaction_id, group_concat(lower(hex(tag_id))) AS tag_concat
                      FROM transaction_tags GROUP BY transaction_id) tags
                ON tags.transaction_id = lt.id
         LEFT JOIN (SELECT transaction_id, COUNT(*) AS line_count
                      FROM split_lines GROUP BY transaction_id) splits
                ON splits.transaction_id = lt.id
         LEFT JOIN (SELECT entity_id FROM source_provenance_links
                     WHERE entity_type = 'ledger_transaction' GROUP BY entity_id) prov
                ON prov.entity_id = lt.id
         -- The far side of a transfer (personal-cfo-4d8.27.8.1): the transaction's OTHER
         -- user-account posting. A JOINED derived table rather than a correlated
         -- subquery, matching `tags`/`splits`/`prov` above — `txn_row_reads_have_no_
         -- correlated_subqueries` (personal-cfo-3fdd.3a) fails the build otherwise.
         --
         -- An ordinary income/expense has one user posting and one SYSTEM posting, and
         -- system ledger accounts have no `accounts` row, so nothing matches and the
         -- LEFT JOIN yields NULL. A transfer has exactly two user postings, so exactly
         -- one matches: no row multiplication. (Nothing writes a third user posting; a
         -- future multi-leg command would need this revisited.)
         -- Restricted to transactions that HAVE a second user posting (i.e. transfers).
         -- Without the HAVING, SQLite materializes a projection of the whole postings
         -- table on every list read; with it, only transfers materialize, which is a
         -- small fraction of a vault.
         LEFT JOIN (SELECT lp2.transaction_id AS txn_id, a2.id AS acct_id,
                           a2.name AS acct_name
                      FROM ledger_postings lp2
                      JOIN ledger_accounts la2 ON la2.id = lp2.ledger_account_id
                      JOIN accounts a2 ON a2.ledger_account_id = la2.id
                     WHERE lp2.transaction_id IN (
                           SELECT lp3.transaction_id
                             FROM ledger_postings lp3
                             JOIN ledger_accounts la3 ON la3.id = lp3.ledger_account_id
                             JOIN accounts a3 ON a3.ledger_account_id = la3.id
                            GROUP BY lp3.transaction_id
                           HAVING COUNT(*) > 1)) counter
                ON counter.txn_id = lt.id AND counter.acct_id <> a.id";

/// A category and every category beneath it (ADR 0052 §2).
///
/// Read whole and walked in memory rather than expressed as a recursive CTE: the taxonomy
/// is a small, bounded table (~64 seeded rows) that every filtered page read would
/// otherwise re-walk in SQL. The `seen` set makes the walk safe even against a vault
/// whose parent chain was hand-edited past the schema's cycle trigger.
fn category_subtree(conn: &Connection, root: Uuid) -> Result<Vec<Uuid>, DbError> {
    let mut stmt = conn.prepare("SELECT id, parent_id FROM categories")?;
    let mut edges: Vec<(Uuid, Option<Uuid>)> = Vec::new();
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        edges.push((row.get(0)?, row.get(1)?));
    }
    let mut out = vec![root];
    let mut frontier = vec![root];
    while let Some(parent) = frontier.pop() {
        for (id, p) in &edges {
            if *p == Some(parent) && !out.contains(id) {
                out.push(*id);
                frontier.push(*id);
            }
        }
    }
    Ok(out)
}

/// The raw column tuple read from a `TXN_ROW_COLUMNS` row, before typed construction.
type TxnRowTuple = (
    Uuid,
    Uuid,
    String,
    String,
    i64,
    String,
    Option<String>,
    Option<String>,
    Option<Uuid>,
    i64,
    Option<String>,
    Option<String>,
    i64,
    Option<String>,
    Option<i64>,
    // 15: td.transaction_date (ADR 0045) — the secondary transaction date, if any.
    Option<String>,
    // 16/17: the counter account (personal-cfo-4d8.27.8.1) — `None` unless this
    // transaction has a second USER posting (i.e. a transfer).
    Option<Uuid>,
    Option<String>,
);

/// Read one `TXN_ROW_COLUMNS` row into its raw tuple (the `query_map` closure).
fn read_txn_row_tuple(r: &rusqlite::Row) -> rusqlite::Result<TxnRowTuple> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
        r.get(8)?,
        r.get(9)?,
        r.get(10)?,
        r.get(11)?,
        r.get(12)?,
        r.get(13)?,
        r.get(14)?,
        r.get(15)?,
        r.get(16)?,
        r.get(17)?,
    ))
}

/// Build a typed [`TransactionRow`] from a raw `TXN_ROW_COLUMNS` tuple.
fn build_txn_row(t: TxnRowTuple) -> Result<TransactionRow, DbError> {
    let (
        txn_id,
        account_id,
        account_name,
        occurred_at,
        minor_units,
        currency_code,
        memo,
        counterparty,
        category_id,
        reviewed_int,
        note,
        tags_concat,
        split_count,
        category_source,
        category_confidence_bps,
        transaction_date,
        counter_account_id,
        counter_account_name,
    ) = t;
    Ok(TransactionRow {
        // Filled in afterwards by `attach_balances`, and only when asked for: the page
        // query itself must stay free of per-row cumulative sums.
        balance_after_minor: None,
        transaction_id: TransactionId::from_uuid(txn_id),
        account_id: AccountId::from_uuid(account_id),
        account_name,
        counter_account_id: counter_account_id.map(AccountId::from_uuid),
        counter_account_name,
        occurred_at: DateTime::parse_from_rfc3339(&occurred_at)
            .map(|dt| dt.with_timezone(&Utc))
            .map_err(|e| DbError::InvalidCommand(e.to_string()))?,
        // The stored secondary date is a plain `YYYY-MM-DD`; a malformed value is
        // dropped rather than failing the whole row read.
        transaction_date: transaction_date
            .as_deref()
            .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()),
        amount: Money::new(minor_units, currency_from_code(&currency_code)?),
        memo,
        counterparty,
        category_id: category_id.map(CategoryId::from_uuid),
        reviewed: reviewed_int != 0,
        note,
        tag_ids: parse_tag_ids(tags_concat.as_deref()),
        split_count,
        category_source,
        category_confidence_bps,
    })
}

/// Read the most recent transactions (newest first, capped at `limit`) directly
/// from canonical tables. The join to `accounts` restricts rows to user-account
/// postings (one per manual transaction), excluding the system counter-posting;
/// the signed amount is from the account's perspective.
fn read_recent_transactions(conn: &Connection, limit: u32) -> Result<Vec<TransactionRow>, DbError> {
    let sql = format!(
        "SELECT {TXN_ROW_COLUMNS} {TXN_ROW_FROM}
         WHERE lt.voided_at IS NULL
         ORDER BY lt.occurred_at DESC, lt.operation_id DESC, lt.id DESC, a.id DESC
         LIMIT ?1"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([limit], read_txn_row_tuple)?;
    rows.map(|r| build_txn_row(r?)).collect()
}

/// The row DTOs for an explicit id set, newest first — the Money Inbox's row-resolution
/// read (personal-cfo-4d8.25.15): inbox items outside the recent-`TRANSACTION_LIST_LIMIT`
/// window still need full rows for selection + bulk actions + Card Review. Unknown/voided
/// ids are silently absent from the result (the caller reconciles). Chunked IN-lists keep
/// the statement under SQLite's bind-parameter cap.
fn read_transactions_by_ids(
    conn: &Connection,
    ids: &[Uuid],
) -> Result<Vec<TransactionRow>, DbError> {
    let mut out = Vec::with_capacity(ids.len());
    for chunk in ids.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT {TXN_ROW_COLUMNS} {TXN_ROW_FROM}
             WHERE lt.voided_at IS NULL AND lt.id IN ({placeholders})
             ORDER BY lt.occurred_at DESC, lt.operation_id DESC, lt.id DESC, a.id DESC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), read_txn_row_tuple)?;
        for row in rows {
            out.push(build_txn_row(row?)?);
        }
    }
    Ok(out)
}

/// How a transaction page is ordered (personal-cfo-3fdd.1). Every order is total: ties break on
/// the creating command's id (a UUIDv7, so command order), then the transaction id, then the
/// account id. All are class-1 data, so every device, a replica included, orders the same rows the
/// same way. The account id is last because a row is one user posting and a transfer has two, on
/// different accounts: `(transaction id, account id)` is unique, so consecutive windows never
/// overlap or skip (personal-cfo-1cltt.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransactionSortOrder {
    /// Newest first (the default; the recent list's order).
    #[default]
    NewestFirst,
    /// Oldest first.
    OldestFirst,
    /// Largest signed amount first.
    AmountDesc,
    /// Smallest signed amount first.
    AmountAsc,
}

impl TransactionSortOrder {
    /// The ORDER BY column list for this order (fixed strings, never user input).
    const fn order_by(self) -> &'static str {
        match self {
            Self::NewestFirst => "lt.occurred_at DESC, lt.operation_id DESC, lt.id DESC, a.id DESC",
            Self::OldestFirst => "lt.occurred_at ASC, lt.operation_id ASC, lt.id ASC, a.id ASC",
            // Amount orders keep newest-first between equal amounts, matching the
            // stable client-side sort they replace.
            Self::AmountDesc => {
                "lp.minor_units DESC, lt.occurred_at DESC, lt.operation_id DESC, lt.id DESC, a.id DESC"
            }
            Self::AmountAsc => {
                "lp.minor_units ASC, lt.occurred_at DESC, lt.operation_id DESC, lt.id DESC, a.id DESC"
            }
        }
    }
}

/// The category constraint of a [`TransactionPageQuery`]: one specific category, or
/// only rows with no assignment (the UI's "uncategorized" sentinel).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CategoryFilter {
    /// Only transactions with no category assigned.
    Uncategorized,
    /// Only transactions assigned this category.
    Category(CategoryId),
}

/// A filtered, ordered window over the transaction list (personal-cfo-3fdd.1): the
/// SQL-side counterpart of the UI's filter bar + pager, so search/filter/sort span
/// ALL history instead of a client-side scan of the recent 200 rows. `None` /
/// `false` fields mean "no constraint".
#[derive(Debug, Clone, Default)]
pub struct TransactionPageQuery {
    /// Case-insensitive substring over memo / counterparty / note / account name.
    pub query: Option<String>,
    /// Restrict to these accounts. **Empty means no constraint** — a set rather than an
    /// `Option<AccountId>` because the Debt page scopes its embedded list to a
    /// multi-account selection (ADR 0057 §3), and the filter bar's single-account facet
    /// is just the one-element case of the same idea rather than a second mechanism.
    pub account_ids: Vec<AccountId>,
    /// Compute `balance_after_minor` for the returned rows (personal-cfo-ttuy).
    ///
    /// Off by default: it costs an extra bounded read, and only the transactions list
    /// shows the column. A running balance is only meaningful in DATE order, so callers
    /// must not set this for an amount-sorted page — the row values would each be correct
    /// and the column as a whole would be nonsense.
    pub with_balances: bool,
    /// Only this category — or only uncategorized rows.
    pub category: Option<CategoryFilter>,
    /// Only transactions carrying this tag.
    pub tag_id: Option<TagId>,
    /// Only transactions confirmed as paying this recurring bill (personal-cfo-4d8.24.7.1):
    /// the linked-payment history a bill's detail panel shows. Matches via
    /// `confirmed_obligations`.
    pub recurring_event_id: Option<RecurringEventId>,
    /// Inclusive calendar-day lower bound on the occurred-at date.
    pub from: Option<NaiveDate>,
    /// Inclusive calendar-day upper bound on the occurred-at date.
    pub to: Option<NaiveDate>,
    /// Only unreviewed transactions (ADR 0032 derived-reviewed semantics).
    pub unreviewed_only: bool,
    /// Row order (a deterministic total order, so windows never overlap).
    pub sort: TransactionSortOrder,
    /// Window size (rows per page).
    pub limit: u32,
    /// Window start within the filtered, ordered set.
    pub offset: u32,
}

/// One page of the filtered transaction list plus the total match count
/// (personal-cfo-3fdd.1), so the UI can render real page controls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransactionPage {
    /// The requested window of rows.
    pub rows: Vec<TransactionRow>,
    /// How many rows match the filter in total, across all pages.
    pub total: u32,
}

/// Escape SQL LIKE wildcards in user input (`\` is the ESCAPE character), so a
/// search for "100%" or "big_sur" matches literally instead of as a pattern.
pub(crate) fn escape_like(raw: &str) -> String {
    raw.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Read one filtered, ordered page of transactions plus the total match count
/// (personal-cfo-3fdd.1). Every user-supplied value binds as a parameter — nothing
/// from the query is interpolated into the SQL (the ORDER BY strings are fixed).
/// With no filters, newest-first, offset 0 this returns exactly the head of
/// `read_recent_transactions`.
/// Fill in each row's `balance_after_minor` from the full ledger.
///
/// A SEPARATE, bounded read rather than a column on the page query, for two reasons:
///
/// 1. The page query's plan is guarded against correlated per-row subqueries
///    (`txn_row_reads_have_no_correlated_subqueries`), and a per-row cumulative sum is
///    exactly that. Windowing inside the page query instead would drag the whole ledger
///    into every read.
/// 2. The window here is PARTITIONED to the accounts actually on the page, so the work is
///    bounded by those accounts' postings rather than by the vault.
///
/// The balance is a cumulative sum at the transaction's position in the account's own
/// ledger — filters never enter it, so narrowing the list cannot change what an account
/// held at a moment. Position is the list's date order run oldest-first, ties included
/// (`TransactionSortOrder`), so each row's balance follows on from the row listed below it.
fn attach_balances(
    conn: &Connection,
    mut rows: Vec<TransactionRow>,
) -> Result<Vec<TransactionRow>, DbError> {
    if rows.is_empty() {
        return Ok(rows);
    }
    let mut accounts: Vec<Uuid> = rows.iter().map(|r| r.account_id.as_uuid()).collect();
    accounts.sort_unstable();
    accounts.dedup();

    let placeholders = vec!["?"; accounts.len()].join(", ");
    let sql = format!(
        "SELECT transaction_id, account_id, running FROM (
             SELECT lp.transaction_id AS transaction_id,
                    a.id              AS account_id,
                    SUM(lp.minor_units) OVER (
                        PARTITION BY a.id
                        ORDER BY lt.occurred_at, lt.operation_id, lt.id
                        ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW
                    ) AS running
               FROM ledger_postings lp
               JOIN ledger_transactions lt ON lt.id = lp.transaction_id
               JOIN ledger_accounts la ON la.id = lp.ledger_account_id
               JOIN accounts a ON a.ledger_account_id = la.id
              WHERE lt.voided_at IS NULL
                AND a.id IN ({placeholders}))"
    );
    let mut stmt = conn.prepare(&sql)?;
    let binds: Vec<&dyn rusqlite::ToSql> = accounts
        .iter()
        .map(|id| id as &dyn rusqlite::ToSql)
        .collect();
    let mut found: std::collections::HashMap<(Uuid, Uuid), i64> = std::collections::HashMap::new();
    let mut cursor = stmt.query(rusqlite::params_from_iter(binds))?;
    while let Some(row) = cursor.next()? {
        found.insert(
            (row.get::<_, Uuid>(0)?, row.get::<_, Uuid>(1)?),
            row.get::<_, i64>(2)?,
        );
    }
    for row in &mut rows {
        row.balance_after_minor = found
            .get(&(row.transaction_id.as_uuid(), row.account_id.as_uuid()))
            .copied();
    }
    Ok(rows)
}

fn read_transaction_page(
    conn: &Connection,
    query: &TransactionPageQuery,
) -> Result<TransactionPage, DbError> {
    let mut clauses: Vec<String> = vec!["lt.voided_at IS NULL".to_owned()];
    let mut params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();

    // The tag filter is an extra INNER JOIN, not a subquery: (transaction_id,
    // tag_id) is the table's PK, so it matches at most once per row (no grain
    // change) and the plan stays subquery-free. Its `?` precedes the WHERE
    // parameters in the SQL text, so it binds first.
    let tag_join = if let Some(tag_id) = query.tag_id {
        params.push(Box::new(tag_id.as_uuid()));
        "JOIN transaction_tags tagf ON tagf.transaction_id = lt.id AND tagf.tag_id = ?"
    } else {
        ""
    };
    // Free-text search: the same fields the client-side `matchesQuery` spanned
    // (memo / counterparty / note / account name; NULL fields simply don't match).
    if let Some(needle) = query
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let pattern = format!("%{}%", escape_like(needle));
        clauses.push(
            "(td.memo LIKE ? ESCAPE '\\' OR td.counterparty LIKE ? ESCAPE '\\'
              OR td.note LIKE ? ESCAPE '\\' OR a.name LIKE ? ESCAPE '\\')"
                .to_owned(),
        );
        for _ in 0..4 {
            params.push(Box::new(pattern.clone()));
        }
    }
    if !query.account_ids.is_empty() {
        // A bound IN-list, one placeholder per id — never interpolated. The set is small
        // and caller-supplied (the accounts a household owns), so this stays a LIST
        // SUBQUERY-free equality test on an indexed column.
        let placeholders = vec!["?"; query.account_ids.len()].join(", ");
        clauses.push(format!("a.id IN ({placeholders})"));
        for account_id in &query.account_ids {
            params.push(Box::new(account_id.as_uuid()));
        }
    }
    // Only the transactions confirmed as paying this recurring bill
    // (personal-cfo-4d8.24.7.1). The inner set is computed once via the
    // `UNIQUE(recurring_event_id, scheduled_date)` index on `confirmed_obligations`
    // (few rows per bill), then `lt.id IN (...)` filters the page.
    if let Some(recurring_event_id) = query.recurring_event_id {
        clauses.push(
            "lt.id IN (SELECT transaction_id FROM confirmed_obligations \
             WHERE recurring_event_id = ?)"
                .to_owned(),
        );
        params.push(Box::new(recurring_event_id.as_uuid()));
    }
    match query.category {
        // Uncategorized means nothing classifies it — including its split lines. A split
        // with categorized lines is NOT uncategorized, or it would show both here and
        // under those categories.
        Some(CategoryFilter::Uncategorized) => clauses.push(
            "(tc.category_id IS NULL
              AND lt.id NOT IN (SELECT transaction_id FROM split_lines
                                 WHERE category_id IS NOT NULL))"
                .to_owned(),
        ),
        Some(CategoryFilter::Category(id)) => {
            // Filtering to a category means its WHOLE SUBTREE, and it must also reach
            // transactions whose SPLIT LINES carry the category (ADR 0052 §2). Without
            // the first, picking "Food" hides everything filed under "Food / Dining";
            // without the second, a $200 trip itemized into Groceries is invisible when
            // filtering to Groceries — and both would make the spend chart's drill-down
            // show fewer rows than the cell it came from.
            //
            // The subtree is resolved in Rust (the taxonomy is small and bounded) and
            // bound as an IN-list; the split match is a NON-correlated `IN (SELECT …)`,
            // the same idiom as the recurring-bill filter above, so it plans as a cached
            // LIST SUBQUERY rather than tripping the no-correlated-subquery guard.
            let subtree = category_subtree(conn, id.as_uuid())?;
            let placeholders = vec!["?"; subtree.len()].join(", ");
            // Splits WIN over the parent categorization, exactly as the spend aggregate
            // treats them (ADR 0052 §3). Without the `NOT IN split_lines` guard the two
            // disagree in the other direction: a $200 charge auto-filed under Shopping and
            // then split into Groceries/Household still matches a Shopping filter, while
            // the chart counts $0 of Shopping from it — so clicking the Shopping cell
            // would list a row that cell counted nothing of.
            clauses.push(format!(
                "((lt.id NOT IN (SELECT transaction_id FROM split_lines)
                   AND tc.category_id IN ({placeholders}))
                  OR lt.id IN (SELECT sl.transaction_id FROM split_lines sl
                                WHERE sl.category_id IN ({placeholders})))"
            ));
            for id in &subtree {
                params.push(Box::new(*id));
            }
            for id in &subtree {
                params.push(Box::new(*id));
            }
        }
        None => {}
    }
    // Date bounds compare the stored RFC 3339 text against the bare `YYYY-MM-DD`
    // day, keeping the occurred_at index usable: any timestamped value on `from`'s
    // day sorts after the bare date, and `<` the day after `to` includes all of
    // `to`'s day (both bounds inclusive, like the filter bar).
    if let Some(from) = query.from {
        clauses.push("lt.occurred_at >= ?".to_owned());
        params.push(Box::new(from.to_string()));
    }
    if let Some(to) = query.to {
        if let Some(day_after) = to.succ_opt() {
            clauses.push("lt.occurred_at < ?".to_owned());
            params.push(Box::new(day_after.to_string()));
        }
    }
    if query.unreviewed_only {
        // Keep in sync with TXN_ROW_COLUMNS' reviewed expression (ADR 0032).
        clauses.push(
            "COALESCE(tr.reviewed, CASE WHEN prov.entity_id IS NULL THEN 1 ELSE 0 END) = 0"
                .to_owned(),
        );
    }
    let where_sql = clauses.join(" AND ");

    let count_sql = format!("SELECT COUNT(*) {TXN_ROW_FROM} {tag_join} WHERE {where_sql}");
    let total: u32 = conn.query_row(
        &count_sql,
        rusqlite::params_from_iter(params.iter().map(AsRef::as_ref)),
        |r| r.get(0),
    )?;

    let rows_sql = format!(
        "SELECT {TXN_ROW_COLUMNS} {TXN_ROW_FROM} {tag_join}
         WHERE {where_sql}
         ORDER BY {order_by}
         LIMIT ? OFFSET ?",
        order_by = query.sort.order_by(),
    );
    params.push(Box::new(query.limit));
    params.push(Box::new(query.offset));
    let mut stmt = conn.prepare(&rows_sql)?;
    let rows = stmt.query_map(
        rusqlite::params_from_iter(params.iter().map(AsRef::as_ref)),
        read_txn_row_tuple,
    )?;
    let rows = rows
        .map(|r| build_txn_row(r?))
        .collect::<Result<Vec<_>, _>>()?;
    let rows = if query.with_balances {
        attach_balances(conn, rows)?
    } else {
        rows
    };
    Ok(TransactionPage { rows, total })
}

/// The committed ledger transactions that look like duplicates of the given flagged
/// staged transaction — they share its `txn_fingerprint` and are already committed
/// (ADR 0032 §4, personal-cfo-4d8.20). Returns 1 for the common case, N for the
/// multi-match case, 0 when none; backs the duplicate Review panel's counterpart column.
fn read_duplicate_candidates(
    conn: &Connection,
    staged_transaction_id: StagedTransactionId,
) -> Result<Vec<TransactionRow>, DbError> {
    let sql = format!(
        "SELECT {TXN_ROW_COLUMNS} {TXN_ROW_FROM}
         WHERE lt.voided_at IS NULL AND lt.id IN (
             SELECT c.committed_transaction_id
             FROM staged_transactions c
             JOIN staged_transactions s ON s.id = ?1
             WHERE c.txn_fingerprint = s.txn_fingerprint
               AND c.proposed_account_id IS s.proposed_account_id
               AND c.commit_status = 'committed'
               AND c.committed_transaction_id IS NOT NULL
             UNION
             SELECT s2.flag_matched_transaction_id
             FROM staged_transactions s2
             WHERE s2.id = ?1 AND s2.commit_status = 'flagged'
               AND s2.flag_matched_transaction_id IS NOT NULL
         )
         ORDER BY lt.occurred_at DESC, lt.operation_id DESC, lt.id DESC, a.id DESC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([staged_transaction_id.as_uuid()], read_txn_row_tuple)?;
    rows.map(|r| build_txn_row(r?)).collect()
}

/// A tag for display (ADR 0033, personal-cfo-2ryf).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagView {
    /// The tag id.
    pub id: TagId,
    /// Display name.
    pub name: String,
    /// Optional display color, or `None`.
    pub color: Option<String>,
    /// Whether the tag is archived (soft-deleted).
    pub archived: bool,
}

/// Read every tag for the picker, ordered by name (ADR 0033).
fn read_tag_views(conn: &Connection) -> Result<Vec<TagView>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT id, name, color, archived_at FROM tags ORDER BY name COLLATE NOCASE, id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, Uuid>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<String>>(3)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, name, color, archived_at) = row?;
        out.push(TagView {
            id: TagId::from_uuid(id),
            name,
            color,
            archived: archived_at.is_some(),
        });
    }
    Ok(out)
}

/// One line of a split transaction for display (ADR 0034, personal-cfo-kr9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitLineView {
    /// The split line id.
    pub id: SplitLineId,
    /// The slice amount (same sign + currency as the transaction).
    pub amount: Money,
    /// The line's category (`None` = uncategorized).
    pub category_id: Option<CategoryId>,
    /// The line's note (`None` = no note).
    pub note: Option<String>,
    /// The line's tags.
    pub tag_ids: Vec<TagId>,
    /// Display order within the transaction.
    pub sort_order: i64,
}

/// Read a transaction's split lines, ordered (ADR 0034). Empty when the transaction is
/// not split.
fn read_transaction_splits(
    conn: &Connection,
    transaction_id: TransactionId,
) -> Result<Vec<SplitLineView>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT id, amount_minor, currency, category_id, note, sort_order,
                (SELECT group_concat(lower(hex(slt.tag_id)))
                   FROM split_line_tags slt WHERE slt.split_line_id = split_lines.id)
         FROM split_lines WHERE transaction_id = ?1 ORDER BY sort_order, id",
    )?;
    let rows = stmt.query_map([transaction_id.as_uuid()], |r| {
        Ok((
            r.get::<_, Uuid>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<Uuid>>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, i64>(5)?,
            r.get::<_, Option<String>>(6)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, minor, currency, category_id, note, sort_order, tags_concat) = row?;
        out.push(SplitLineView {
            id: SplitLineId::from_uuid(id),
            amount: Money::new(minor, currency_from_code(&currency)?),
            category_id: category_id.map(CategoryId::from_uuid),
            note,
            tag_ids: parse_tag_ids(tags_concat.as_deref()),
            sort_order,
        });
    }
    Ok(out)
}

/// Read every income source as an [`IncomeSourceView`], ordered by name, with the
/// next pay date derived from its schedule (relative to today, household-local
/// calendar — ADR 0021 §1, personal-cfo-m8x2r).
pub(crate) fn read_income_source_views(
    conn: &Connection,
) -> Result<Vec<IncomeSourceView>, DbError> {
    let today = forecast::household_today(conn)?;
    let mut stmt = conn.prepare(
        "SELECT s.id, s.name, s.net_minor_units, s.currency, s.frequency, s.anchor_date,
                s.deposit_account_id, a.name, s.active, s.created_at, s.archived_at
         FROM income_sources s
         LEFT JOIN accounts a ON a.id = s.deposit_account_id
         WHERE s.deleted_at IS NULL
         ORDER BY s.name COLLATE NOCASE, s.id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, Uuid>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, Option<Uuid>>(6)?,
            r.get::<_, Option<String>>(7)?,
            r.get::<_, i64>(8)?,
            r.get::<_, String>(9)?,
            r.get::<_, Option<String>>(10)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (
            id,
            name,
            minor_units,
            currency_code,
            freq_token,
            anchor_str,
            deposit,
            deposit_name,
            active,
            created_at,
            archived_at,
        ) = row?;
        let frequency = Frequency::from_token(&freq_token).ok_or_else(|| {
            DbError::InvalidCommand(format!("unknown income frequency token: {freq_token}"))
        })?;
        let anchor = NaiveDate::parse_from_str(&anchor_str, "%Y-%m-%d")
            .map_err(|e| DbError::InvalidCommand(e.to_string()))?;
        let next_pay_date = PaySchedule::new(frequency, anchor).next_pay_date(today);
        out.push(IncomeSourceView {
            id: IncomeSourceId::from_uuid(id),
            name,
            net_amount: Money::new(minor_units, currency_from_code(&currency_code)?),
            frequency,
            anchor,
            deposit_account_id: deposit.map(AccountId::from_uuid),
            deposit_account_name: deposit_name,
            next_pay_date,
            active: active != 0,
            created_at,
            archived_at,
        });
    }
    Ok(out)
}

/// Read every manual recurring bill as a [`RecurringBillView`], ordered by name,
/// with the next due date derived from its schedule (relative to today,
/// household-local calendar — ADR 0021 §1, personal-cfo-m8x2r). The schedule
/// lives on `recurring_events`; the `bill_contract` supplies the type.
pub(crate) fn read_recurring_bill_views(
    conn: &Connection,
) -> Result<Vec<RecurringBillView>, DbError> {
    let today = forecast::household_today(conn)?;
    let mut stmt = conn.prepare(
        "SELECT e.id, e.name, b.type, e.amount_expected_minor, e.currency, e.frequency,
                e.next_expected_date, e.autopay_account_id, a.name, b.description,
                e.is_active, e.created_at, e.archived_at, COALESCE(e.autopay_enabled, 0),
                e.category_id, rt.tag_concat, e.linked_loan_account_id, e.include_in_forecast,
                e.not_payment_of_loan_account_id, na.name
         FROM recurring_events e
         JOIN bill_contracts b ON b.recurring_event_id = e.id
         LEFT JOIN accounts a ON a.id = e.autopay_account_id
         LEFT JOIN accounts na ON na.id = e.not_payment_of_loan_account_id
         LEFT JOIN (SELECT recurring_event_id, group_concat(lower(hex(tag_id))) AS tag_concat
                      FROM recurring_event_tags GROUP BY recurring_event_id) rt
                ON rt.recurring_event_id = e.id
         WHERE e.source = 'manual' AND e.deleted_at IS NULL
         ORDER BY e.name COLLATE NOCASE, e.id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, Uuid>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, Option<String>>(6)?,
            r.get::<_, Option<Uuid>>(7)?,
            r.get::<_, Option<String>>(8)?,
            r.get::<_, Option<String>>(9)?,
            r.get::<_, i64>(10)?,
            r.get::<_, String>(11)?,
            r.get::<_, Option<String>>(12)?,
            r.get::<_, i64>(13)?,
            r.get::<_, Option<Uuid>>(14)?,
            r.get::<_, Option<String>>(15)?,
            r.get::<_, Option<Uuid>>(16)?,
            r.get::<_, i64>(17)?,
            r.get::<_, Option<Uuid>>(18)?,
            r.get::<_, Option<String>>(19)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (
            id,
            name,
            bill_type,
            minor_units,
            currency_code,
            freq_token,
            anchor_opt,
            autopay,
            autopay_name,
            description,
            is_active,
            created_at,
            archived_at,
            autopay_enabled,
            category_id,
            tag_concat,
            linked_loan,
            include_in_forecast,
            not_payment_of,
            not_payment_of_name,
        ) = row?;
        let bill_currency = currency_from_code(&currency_code)?;
        let loan_link = match linked_loan {
            Some(loan) => {
                let status = forecast::link_status(
                    conn,
                    &forecast::LinkedBill {
                        amount_minor: minor_units,
                        currency: currency_code.clone(),
                        frequency: freq_token.clone(),
                        include_in_forecast: include_in_forecast != 0,
                        loan_account_id: loan,
                    },
                )?;
                Some(BillLoanLinkView {
                    loan_account_id: AccountId::from_uuid(status.loan_account_id),
                    loan_name: status.loan_name,
                    in_force: status.in_force,
                    cadence_changed: status.cadence_changed,
                    below_scheduled: status.below_scheduled,
                    scheduled_payment: status
                        .scheduled_payment_minor
                        .map(|m| Money::new(m, bill_currency)),
                    other: (status.other_minor > 0)
                        .then(|| Money::new(status.other_minor, bill_currency)),
                })
            }
            None => None,
        };
        let not_loan_payment = not_payment_of.map(|loan| BillNotLoanPaymentView {
            loan_account_id: AccountId::from_uuid(loan),
            loan_name: not_payment_of_name.unwrap_or_default(),
        });
        let frequency = Frequency::from_token(&freq_token).ok_or_else(|| {
            DbError::InvalidCommand(format!("unknown bill frequency token: {freq_token}"))
        })?;
        let anchor_str = anchor_opt.ok_or_else(|| {
            DbError::InvalidCommand("recurring bill is missing its anchor date".to_owned())
        })?;
        let anchor = NaiveDate::parse_from_str(&anchor_str, "%Y-%m-%d")
            .map_err(|e| DbError::InvalidCommand(e.to_string()))?;
        let next_due_date = PaySchedule::new(frequency, anchor).next_pay_date(today);
        out.push(RecurringBillView {
            id: RecurringEventId::from_uuid(id),
            name,
            bill_type,
            amount: Money::new(minor_units, currency_from_code(&currency_code)?),
            frequency,
            anchor,
            autopay_account_id: autopay.map(AccountId::from_uuid),
            autopay_account_name: autopay_name,
            autopay_enabled: autopay_enabled != 0,
            next_due_date,
            description,
            active: is_active != 0,
            created_at,
            archived_at,
            category_id: category_id.map(CategoryId::from_uuid),
            tag_ids: parse_tag_ids(tag_concat.as_deref()),
            loan_link,
            not_loan_payment,
        });
    }
    Ok(out)
}

/// Read every recurring transfer with its next occurrence (ADR 0026 §14,
/// personal-cfo-npoe). Joins both accounts for display names.
pub(crate) fn read_recurring_transfer_views(
    conn: &Connection,
) -> Result<Vec<RecurringTransferView>, DbError> {
    // Household-local "today" (ADR 0021 §1), not UTC's — the next-occurrence
    // projection below is a calendar-boundary comparison (personal-cfo-m8x2r).
    let today = forecast::household_today(conn)?;
    let mut stmt = conn.prepare(
        "SELECT t.id, t.source_account_id, sa.name, t.dest_account_id, da.name,
                t.amount_minor, t.currency, t.frequency, t.anchor_date, t.created_at
         FROM recurring_transfers t
         JOIN accounts sa ON sa.id = t.source_account_id
         JOIN accounts da ON da.id = t.dest_account_id
         WHERE t.deleted_at IS NULL
         ORDER BY t.created_at, t.id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, Uuid>(0)?,
            r.get::<_, Uuid>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Uuid>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, i64>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, String>(7)?,
            r.get::<_, String>(8)?,
            r.get::<_, String>(9)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (
            id,
            source_id,
            source_name,
            dest_id,
            dest_name,
            amount_minor,
            code,
            freq_token,
            anchor_str,
            created_at,
        ) = row?;
        let frequency = Frequency::from_token(&freq_token).ok_or_else(|| {
            DbError::InvalidCommand(format!("unknown transfer frequency token: {freq_token}"))
        })?;
        let anchor = NaiveDate::parse_from_str(&anchor_str, "%Y-%m-%d")
            .map_err(|e| DbError::InvalidCommand(e.to_string()))?;
        let next_date = PaySchedule::new(frequency, anchor).next_pay_date(today);
        out.push(RecurringTransferView {
            id: RecurringTransferId::from_uuid(id),
            source_account_id: AccountId::from_uuid(source_id),
            source_account_name: source_name,
            dest_account_id: AccountId::from_uuid(dest_id),
            dest_account_name: dest_name,
            amount: Money::new(amount_minor, currency_from_code(&code)?),
            frequency,
            anchor,
            next_date,
            created_at,
        });
    }
    Ok(out)
}

fn read_vault_metadata(conn: &Connection) -> Result<VaultMetadata, DbError> {
    // This also runs on a vault still at an older schema (the pre-migration inspection), where
    // the timezone is the `vault_metadata` column; from schema version 61 it is the households row.
    let on_households: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'households')",
        [],
        |r| r.get(0),
    )?;
    let timezone = if on_households {
        "(SELECT household_timezone FROM households LIMIT 1)"
    } else {
        "household_timezone"
    };
    conn.query_row(
        &format!(
            "SELECT vault_id, schema_version, envelope_version, kdf_algorithm,
                    kdf_memory_kib, kdf_time_cost, kdf_parallelism,
                    {timezone}, manifest_pointer
             FROM vault_metadata WHERE singleton = 1"
        ),
        [],
        |r| {
            Ok(VaultMetadata {
                vault_id: r.get(0)?,
                schema_version: r.get(1)?,
                envelope_version: r.get(2)?,
                kdf_algorithm: r.get(3)?,
                kdf_memory_kib: r.get(4)?,
                kdf_time_cost: r.get(5)?,
                kdf_parallelism: r.get(6)?,
                // NULL only when the households table is empty (a transient, unexpected state).
                household_timezone: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
                manifest_pointer: r.get(8)?,
            })
        },
    )
    .and_then(|metadata| {
        if on_households && metadata.household_timezone.is_empty() {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        Ok(metadata)
    })
    .map_err(|error| match error {
        rusqlite::Error::QueryReturnedNoRows => {
            DbError::SelfTestFailed("vault_metadata row is missing".to_owned())
        }
        other => other.into(),
    })
}

enum LocalEffect {
    Merchant(Uuid, i64),
    Finish(i64),
    Staged(Uuid),
    MarkJob(Uuid),
    Raise(Uuid, private_import::InputCursor),
    Promote(private_import::Promotion),
}

/// Apply one command together with its provenance link, operation-log row, and
/// idempotency memo — all inside a single transaction (plan §2.6, §9.1.2). A
/// panic at any point drops the transaction, rolling back the whole set. The
/// `fault` parameter is `Fault::None` outside tests.
fn apply_command(
    inner: &mut Inner,
    meta: &CommandMeta,
    cmd: &WriteCommand,
    node_id: Uuid,
    schema_version: i64,
    fault: Fault,
    effect: Option<LocalEffect>,
) -> Result<Outcome, DbError> {
    // Before anything else: `apply` converts `issued_at` to a calendar instant, and a command
    // from another device may carry any i64 (apply::require_issued_at).
    apply::require_issued_at(meta)?;
    // A rebase's step context applies to this one command (personal-cfo-bxsbz.4).
    let step = inner.rebase.take();
    // Advance the HLC before borrowing the connection for the transaction.
    let hlc = inner.next_hlc();
    let tx = inner.conn.transaction()?;
    // A direct (non-command) writer may have left before-images in the capture tables; the
    // command starts from an empty capture.
    write_set::clear(&tx)?;
    // The command's ONE id allocator (ADR 0013 Addendum A): every id `apply` mints comes from it,
    // so the same command on another device mints the same ids. The key derives from the vault id
    // (not a secret), the time from `issued_at`, and nothing from the clock or a counter.
    let vault_id: Uuid = tx.query_row(
        "SELECT vault_id FROM vault_metadata WHERE singleton = 1",
        [],
        |r| r.get(0),
    )?;
    let mut ids = core_ids::DerivedIds::new(
        core_ids::DerivedIdKey::for_vault(&vault_id),
        meta.issued_at,
        meta.command_id,
    );

    // The command's payload (ADR 0074 decision 3, vault-format.md C.5): encoded up front so a
    // command the format cannot carry (text with a U+0000, say) is refused before anything is
    // written. The origin then applies the command **decoded from those bytes**, not the value
    // it was handed, so it applies exactly what every replica will decode and a field whose
    // encoding is not one-to-one can never fork the origin from its own replicas. The bytes
    // stored in the operation log are the ones the command was prepared from. The error names
    // the kind of value, never the value.
    #[cfg_attr(not(test), allow(unused_mut))]
    let mut prepared = payload::prepare_payload(cmd).map_err(|error| {
        DbError::InvalidCommand(format!("the command cannot be recorded: {error}"))
    })?;
    #[cfg(test)]
    tests::tweak_decoded_command(&mut prepared.command);
    let cmd = &prepared.command;

    let mut import_result = None;
    let mut upload = None;
    let dependencies = if step.is_none() {
        Some(private_import::Dependencies::capture(&tx, &ids, cmd)?)
    } else {
        None
    };
    let mark_job = match effect {
        Some(LocalEffect::Merchant(batch, revision)) => {
            private_import::validate_merchant(&tx, vault_id, batch, revision, meta)?;
            import_result = Some(private_import::OriginalResult::Merchant(batch));
            None
        }
        Some(LocalEffect::Finish(expected)) => {
            if step.is_some() || !matches!(cmd, WriteCommand::UpdateBatchState { .. }) {
                return Err(DbError::PrivateImportInvariant);
            }
            import_result = Some(private_import::OriginalResult::Finish(expected));
            None
        }
        Some(LocalEffect::Staged(staged)) => {
            let (WriteCommand::CommitImportedTransaction {
                source_record_id, ..
            }
            | WriteCommand::ClaimImportAnyway {
                source_record_id, ..
            }) = cmd
            else {
                return Err(DbError::PrivateImportInvariant);
            };
            private_import::check_staged(&tx, vault_id, staged, source_record_id.as_uuid())?;
            None
        }
        Some(LocalEffect::MarkJob(id)) => Some(id),
        Some(LocalEffect::Raise(batch, cursor)) => {
            let WriteCommand::RaiseRestoreQuestion { file_fingerprint } = cmd else {
                return Err(DbError::PrivateImportInvariant);
            };
            if step.is_some() {
                return Err(DbError::PrivateImportInvariant);
            }
            cursor.validate_upload(&tx, vault_id, batch, file_fingerprint)?;
            upload = Some(batch);
            None
        }
        Some(LocalEffect::Promote(promotion)) => {
            if step.is_some() || !matches!(cmd, WriteCommand::RecordConnectorBalance { .. }) {
                return Err(DbError::PrivateImportInvariant);
            }
            promotion.validate(&tx, vault_id)?;
            import_result = Some(private_import::OriginalResult::Promotion(promotion));
            None
        }
        None => None,
    };
    // 1. Domain mutation. Each arm yields the affected entity id for provenance.
    let entity_id = match cmd {
        WriteCommand::CreateAccount {
            account,
            opening_balance,
        } => apply::accounts::apply_create_account(&tx, meta, &mut ids, account, opening_balance)?,
        WriteCommand::UpdateAccount { id, name } => {
            apply::accounts::apply_update_account(&tx, id, name)?
        }
        WriteCommand::ArchiveAccount(id) => apply::accounts::apply_archive_account(&tx, id)?,
        WriteCommand::ReinstateAccount(id) => apply::accounts::apply_reinstate_account(&tx, id)?,
        WriteCommand::SetAccountSubtype { id, subtype } => {
            apply::accounts::apply_set_account_subtype(&tx, id, subtype)?
        }
        WriteCommand::SetAccountNote { id, note } => {
            apply::accounts::apply_set_account_note(&tx, id, note.as_deref())?
        }
        WriteCommand::SetAccountLink {
            asset_id,
            liability_id,
        } => apply::accounts::apply_set_account_link(&tx, asset_id, liability_id.as_ref())?,
        WriteCommand::SetDebtTerms { account_id, terms } => {
            debt::apply_set_debt_terms(&tx, meta, *account_id, *terms)?;
            account_id.as_uuid()
        }
        WriteCommand::SetCardStatementBalance {
            account_id,
            cycle_close,
            statement_balance_minor,
        } => {
            debt::apply_set_card_statement_balance(
                &tx,
                meta,
                &ids,
                *account_id,
                *cycle_close,
                *statement_balance_minor,
            )?;
            account_id.as_uuid()
        }
        WriteCommand::RecordTransaction {
            transaction_id,
            account_id,
            amount,
            occurred_at,
        } => apply::transactions::apply_record_transaction(
            &tx,
            meta,
            transaction_id,
            account_id,
            amount,
            occurred_at,
        )?,
        WriteCommand::ConfirmObligationEarly {
            recurring_event_id,
            scheduled_date,
            actual_amount,
            actual_date,
            paying_account_id,
        } => apply::transactions::apply_confirm_obligation_early(
            &tx,
            meta,
            &ids,
            recurring_event_id,
            scheduled_date,
            actual_amount,
            actual_date,
            paying_account_id,
        )?,
        WriteCommand::UnconfirmObligation {
            recurring_event_id,
            scheduled_date,
        } => apply::transactions::apply_unconfirm_obligation(
            &tx,
            meta,
            &ids,
            recurring_event_id,
            scheduled_date,
        )?,
        WriteCommand::ConvertUnexplainedToTransaction { account_id } => {
            apply::transactions::apply_convert_unexplained_to_transaction(
                &tx, meta, &mut ids, account_id,
            )?
        }
        WriteCommand::Transfer {
            source_account_id,
            dest_account_id,
            amount,
            occurred_at,
        } => apply::transactions::apply_transfer(
            &tx,
            meta,
            &mut ids,
            source_account_id,
            dest_account_id,
            amount,
            occurred_at,
        )?,
        WriteCommand::CreateRecurringTransfer {
            id,
            source_account_id,
            dest_account_id,
            amount,
            frequency,
            anchor,
        } => apply::recurring::apply_create_recurring_transfer(
            &tx,
            meta,
            id,
            source_account_id,
            dest_account_id,
            amount,
            frequency,
            anchor,
        )?,
        WriteCommand::DeleteRecurringTransfer(id) => {
            apply::recurring::apply_delete_recurring_transfer(&tx, meta, id)?
        }
        WriteCommand::ReinstateRecurringTransfer(id) => {
            apply::recurring::apply_reinstate_recurring_transfer(&tx, id)?
        }
        WriteCommand::CreateIncomeSource {
            id,
            name,
            net_amount,
            frequency,
            anchor,
            deposit_account_id,
        } => apply::recurring::apply_create_income_source(
            &tx,
            meta,
            id,
            name,
            net_amount,
            frequency,
            anchor,
            deposit_account_id,
        )?,
        WriteCommand::UpdateIncomeSource {
            id,
            name,
            net_amount,
            frequency,
            anchor,
            deposit_account_id,
        } => apply::recurring::apply_update_income_source(
            &tx,
            id,
            name,
            net_amount,
            frequency,
            anchor,
            deposit_account_id,
        )?,
        WriteCommand::DeleteIncomeSource(id) => {
            apply::recurring::apply_delete_income_source(&tx, meta, id)?
        }
        WriteCommand::ReinstateIncomeSource(id) => {
            apply::recurring::apply_reinstate_income_source(&tx, id)?
        }
        WriteCommand::ArchiveIncomeSource(id) => {
            apply::recurring::apply_archive_income_source(&tx, meta, id)?
        }
        WriteCommand::RestoreIncomeSource(id) => {
            apply::recurring::apply_restore_income_source(&tx, id)?
        }
        WriteCommand::CreateRecurringBill {
            event_id,
            contract_id,
            name,
            amount,
            bill_type,
            frequency,
            anchor,
            autopay_account_id,
            description,
            source_merchant_key,
            category_id,
            tag_ids,
        } => apply::recurring::apply_create_recurring_bill(
            &tx,
            meta,
            event_id,
            contract_id,
            name,
            amount,
            bill_type,
            frequency,
            anchor,
            autopay_account_id,
            description,
            source_merchant_key,
            category_id,
            tag_ids,
        )?,
        WriteCommand::SetBillAutopay { event_id, autopay } => {
            apply::recurring::apply_set_bill_autopay(&tx, meta, event_id, autopay)?
        }
        WriteCommand::UpdateRecurringBill {
            event_id,
            name,
            amount,
            bill_type,
            frequency,
            anchor,
            autopay_account_id,
            description,
        } => apply::recurring::apply_update_recurring_bill(
            &tx,
            meta,
            event_id,
            name,
            amount,
            bill_type,
            frequency,
            anchor,
            autopay_account_id,
            description,
        )?,
        WriteCommand::DeleteRecurringBill { event_id } => {
            apply::recurring::apply_delete_recurring_bill(&tx, meta, event_id)?
        }
        WriteCommand::ReinstateRecurringBill { event_id } => {
            apply::recurring::apply_reinstate_recurring_bill(&tx, meta, event_id)?
        }
        WriteCommand::ArchiveRecurringBill(event_id) => {
            apply::recurring::apply_archive_recurring_bill(&tx, meta, event_id)?
        }
        WriteCommand::RestoreRecurringBill(event_id) => {
            apply::recurring::apply_restore_recurring_bill(&tx, meta, event_id)?
        }
        WriteCommand::LinkBillToLoan {
            event_id,
            loan_account_id,
        } => apply::recurring::apply_link_bill_to_loan(&tx, event_id, loan_account_id)?,
        WriteCommand::UnlinkBillFromLoan { event_id } => {
            apply::recurring::apply_unlink_bill_from_loan(&tx, event_id)?
        }
        WriteCommand::SetBillNotLoanPayment {
            event_id,
            loan_account_id,
        } => apply::recurring::apply_set_bill_not_loan_payment(&tx, event_id, loan_account_id)?,
        WriteCommand::CreateConnectorConnection {
            id,
            adapter_id,
            display_hint,
        } => apply::connector_cmds::apply_create_connector_connection(
            &tx,
            meta,
            id,
            adapter_id,
            display_hint.as_deref(),
        )?,
        WriteCommand::UpsertConnectorLink {
            connection_id,
            external_id,
            external_name,
            currency,
        } => apply::connector_cmds::apply_upsert_connector_link(
            &tx,
            meta,
            connection_id,
            external_id,
            external_name.as_deref(),
            currency.as_deref(),
        )?,
        WriteCommand::SetConnectorLinkAccount {
            connection_id,
            external_id,
            account_id,
        } => apply::connector_cmds::apply_set_connector_link_account(
            &tx,
            meta,
            connection_id,
            external_id,
            account_id.map(|a| a.as_uuid()),
        )?,
        WriteCommand::DeleteConnectorConnection { id } => {
            apply::connector_cmds::apply_delete_connector_connection(&tx, meta, id)?
        }
        WriteCommand::CreateSourceBatch {
            id,
            source_type,
            source_name,
            file_fingerprint,
            parser_version,
            connector_connection_id,
        } => apply::ingestion_cmds::apply_create_source_batch(
            &tx,
            meta,
            id,
            source_type,
            source_name,
            file_fingerprint,
            parser_version,
            connector_connection_id,
        )?,
        WriteCommand::AttachSourceRecord {
            id,
            batch_id,
            external_id,
            source_hash,
            normalized_json,
            parse_confidence_bps,
        } => ingestion::insert_source_record(
            &tx,
            id.as_uuid(),
            &ingestion::NewSourceRecord {
                source_batch_id: batch_id.as_uuid(),
                external_id: external_id.as_deref(),
                source_hash: source_hash.as_str(),
                normalized_json: normalized_json.as_str(),
                parse_confidence_bps: *parse_confidence_bps,
            },
            &apply::issued_at_text(meta),
        )?,
        WriteCommand::UpdateBatchState {
            batch_id,
            status,
            staged_count,
            committed_count,
            skipped_count,
        } => apply::ingestion_cmds::apply_update_batch_state(
            &tx,
            meta,
            batch_id,
            status,
            staged_count,
            committed_count,
            skipped_count,
        )?,
        WriteCommand::CommitStaged {
            staged_transaction_id,
            force,
        } => {
            let staged = apply::ingestion_cmds::apply_commit_staged(
                &tx,
                meta,
                &ids,
                staged_transaction_id,
                force,
            )?;
            let entity = staged.entity();
            import_result = Some(private_import::OriginalResult::Staged(staged));
            entity
        }
        WriteCommand::SkipStaged {
            staged_transaction_id,
        } => {
            let staged =
                apply::ingestion_cmds::apply_skip_staged(&tx, meta, &ids, staged_transaction_id)?;
            let entity = staged.entity();
            import_result = Some(private_import::OriginalResult::Staged(staged));
            entity
        }
        WriteCommand::CommitImportedTransaction {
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
            authorization,
        } => {
            let (id, result) = apply::ingestion_cmds::apply_commit_imported_transaction(
                &tx,
                meta,
                &ids,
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
                authorization,
            )?;
            import_result = Some(private_import::OriginalResult::Commit(result));
            id
        }
        WriteCommand::SnoozeInboxItem { item_id, until } => {
            apply::inbox::apply_snooze_inbox_item(&tx, meta, &mut ids, item_id, until)?
        }
        WriteCommand::DismissInboxItem { item_id, reason } => {
            apply::inbox::apply_dismiss_inbox_item(&tx, meta, &mut ids, item_id, reason)?
        }
        WriteCommand::DismissRecurringSuggestion {
            merchant_key,
            currency,
            amount_minor,
            frequency,
            reason,
        } => apply::recurring::apply_dismiss_recurring_suggestion(
            &tx,
            meta,
            merchant_key,
            currency,
            *amount_minor,
            frequency,
            reason,
        )?,
        WriteCommand::CreateCategory {
            id,
            parent_id,
            name,
            category_type,
            color,
            icon,
        } => apply::categorization_cmds::apply_create_category(
            &tx,
            meta,
            id,
            parent_id,
            name,
            category_type,
            color,
            icon,
        )?,
        WriteCommand::UpdateCategory {
            id,
            name,
            color,
            icon,
        } => apply::categorization_cmds::apply_update_category(&tx, meta, id, name, color, icon)?,
        WriteCommand::MoveCategory { id, new_parent_id } => {
            apply::categorization_cmds::apply_move_category(&tx, meta, id, new_parent_id)?
        }
        WriteCommand::RecordBalanceAssertion {
            id,
            account_id,
            amount,
            as_of,
        } => apply::balance_cmds::apply_record_balance_assertion(
            &tx, meta, id, account_id, amount, as_of,
        )?,
        WriteCommand::RecordConnectorBalance {
            account_id,
            observed_at,
            amount,
        } => apply::balance_cmds::apply_record_connector_balance(
            &tx,
            meta,
            &ids,
            account_id,
            observed_at,
            amount,
        )?,
        WriteCommand::SetHouseholdTimezone { timezone } => {
            apply::household::apply_set_household_timezone(&tx, meta, &ids, timezone)?
        }
        WriteCommand::SetHouseholdName { name } => {
            apply::household::apply_set_household_name(&tx, meta, name)?
        }
        WriteCommand::AddHouseholdMember {
            member_id,
            display_name,
        } => apply::household::apply_add_member(&tx, meta, member_id, display_name)?,
        WriteCommand::RenameHouseholdMember {
            member_id,
            display_name,
        } => apply::household::apply_rename_member(&tx, member_id, display_name)?,
        WriteCommand::TransferPrimary {
            from_member_id,
            to_member_id,
        } => apply::household::apply_transfer_primary(&tx, from_member_id, to_member_id)?,
        WriteCommand::RemoveHouseholdMember { member_id } => {
            apply::household::apply_remove_member(&tx, meta, member_id)?
        }
        WriteCommand::RestoreHouseholdMember { member_id } => {
            apply::household::apply_restore_member(&tx, member_id)?
        }
        WriteCommand::SetMemberProfile {
            member_id,
            initials,
            color,
        } => apply::household::apply_set_member_profile(
            &tx,
            meta,
            member_id,
            initials.as_deref(),
            color.as_deref(),
        )?,
        WriteCommand::RecordAssumptionEvent { event } => {
            apply::assumption_cmds::apply_record_assumption_event(&tx, meta, event)?
        }
        WriteCommand::SupersedeAssumptionEvent { id, replacement } => {
            apply::assumption_cmds::apply_supersede_assumption_event(&tx, meta, id, replacement)?
        }
        WriteCommand::ClearAssumptionEvent { id } => {
            apply::assumption_cmds::apply_clear_assumption_event(&tx, meta, id)?
        }
        WriteCommand::CreateScenario { scenario } => {
            apply::scenario_cmds::apply_create_scenario(&tx, meta, scenario)?
        }
        WriteCommand::SetScenarioStatus { id, status } => {
            apply::scenario_cmds::apply_set_scenario_status(&tx, meta, id, *status)?
        }
        WriteCommand::RenameScenario { id, name } => {
            apply::scenario_cmds::apply_rename_scenario(&tx, meta, id, name)?
        }
        WriteCommand::SetScenarioExpiry { id, expires_on } => {
            apply::scenario_cmds::apply_set_scenario_expiry(&tx, meta, id, *expires_on)?
        }
        WriteCommand::CloneScenario {
            source_id,
            new_id,
            name,
            event_ids,
        } => apply::scenario_cmds::apply_clone_scenario(
            &tx, meta, &mut ids, source_id, new_id, name, event_ids,
        )?,
        WriteCommand::DeleteScenario { id } => {
            apply::scenario_cmds::apply_delete_scenario(&tx, meta, id)?
        }
        WriteCommand::ReinstateScenario { id } => {
            apply::scenario_cmds::apply_reinstate_scenario(&tx, meta, id)?
        }
        WriteCommand::ArchiveCategory(id) => {
            apply::categorization_cmds::apply_archive_category(&tx, meta, id)?
        }
        WriteCommand::ReinstateCategory(id) => {
            apply::categorization_cmds::apply_reinstate_category(&tx, meta, id)?
        }
        WriteCommand::RecategorizeTransaction {
            transaction_id,
            category_id,
        } => apply::categorization_cmds::apply_recategorize_transaction(
            &tx,
            meta,
            transaction_id,
            category_id,
        )?,
        WriteCommand::VoidTransaction { transaction_id } => {
            apply::transactions::apply_void_transaction(&tx, meta, &ids, transaction_id)?
        }
        WriteCommand::MarkReviewed {
            transaction_id,
            reviewed,
        } => apply::transactions::apply_mark_reviewed(&tx, meta, transaction_id, reviewed)?,
        // The command_id is stored on the scenario as the reversal handle (ADR 0055 §3),
        // which is why apply is on this bus at all.
        WriteCommand::ApplyScenario { scenario_id } => apply::scenario_apply::apply_scenario(
            &tx,
            &ids,
            *scenario_id,
            meta.command_id,
            apply::issued_at(meta),
        )?,
        WriteCommand::RevertScenarioApply { scenario_id } => {
            apply::scenario_apply::revert_scenario_apply(
                &tx,
                *scenario_id,
                &apply::issued_at_text(meta),
            )?
        }
        WriteCommand::RevertScenarioApplyConfirmed {
            scenario_id,
            confirmed_descendants,
        } => apply::scenario_revert::revert_scenario_apply_confirmed(
            &tx,
            *scenario_id,
            confirmed_descendants,
            &apply::issued_at_text(meta),
        )?,
        WriteCommand::CreateTag { id, name, color } => {
            apply::transactions::apply_create_tag(&tx, meta, id, name, color)?
        }
        WriteCommand::SetTags {
            transaction_id,
            tag_ids,
        } => apply::transactions::apply_set_tags(&tx, transaction_id, tag_ids)?,
        WriteCommand::SetNote {
            transaction_id,
            note,
        } => apply::transactions::apply_set_note(&tx, meta, transaction_id, note)?,
        WriteCommand::SetSplits {
            transaction_id,
            lines,
        } => apply::transactions::apply_set_splits(&tx, &mut ids, transaction_id, lines)?,
        WriteCommand::MintMerchantAnchors { anchors } => {
            apply::merchant_cmds::write_merchant_anchors(&tx, meta, anchors)?
        }
        WriteCommand::ApplyMerchantMemory { assignments } => {
            apply::merchant_cmds::write_merchant_assignments(&tx, meta, assignments)?
        }
        WriteCommand::SetUserSetting { key, value } => {
            apply::settings_cmds::apply_set_user_setting(&tx, meta, key, value)?
        }
        WriteCommand::CreateAttachment {
            attachment_id,
            original_filename,
            mime_type,
            size_bytes,
        } => apply::attachment_cmds::apply_create(
            &tx,
            meta,
            *attachment_id,
            original_filename.as_deref(),
            mime_type.as_deref(),
            *size_bytes,
        )?,
        WriteCommand::LinkAttachment {
            attachment_id,
            entity_kind,
            entity_id,
        } => {
            apply::attachment_cmds::apply_link(&tx, meta, *attachment_id, entity_kind, *entity_id)?
        }
        WriteCommand::UnlinkAttachment {
            attachment_id,
            entity_kind,
            entity_id,
        } => apply::attachment_cmds::apply_unlink(&tx, *attachment_id, entity_kind, *entity_id)?,
        WriteCommand::RaiseRestoreQuestion { file_fingerprint } => {
            let (question, effect) =
                apply::restore_question::apply_raise(&tx, meta, &ids, file_fingerprint)?;
            import_result =
                upload.map(|batch| private_import::OriginalResult::Raise(batch, effect));
            question
        }
        WriteCommand::ConfirmRestore {
            question_id,
            file_fingerprint,
            generation,
        } => {
            let originals = apply::restore_question::apply_confirm(
                &tx,
                meta,
                &ids,
                *question_id,
                file_fingerprint,
                *generation,
            )?;
            import_result = Some(private_import::OriginalResult::Confirm(originals));
            *question_id
        }
        WriteCommand::DismissRestore {
            question_id,
            generation,
        } => apply::restore_question::apply_dismiss(&tx, meta, &ids, *question_id, *generation)?,
        WriteCommand::ClaimImportAnyway {
            question_id,
            generation,
            source_record_id,
        } => {
            let claim = apply::restore_question::apply_claim(
                &tx,
                meta,
                &ids,
                *question_id,
                *generation,
                source_record_id,
            )?;
            import_result = Some(private_import::OriginalResult::Claim(claim));
            *question_id
        }
        WriteCommand::RepointImportIdentities { file_fingerprint } => {
            let (question, batches) =
                apply::restore_question::apply_repoint(&tx, meta, &ids, file_fingerprint)?;
            import_result = Some(private_import::OriginalResult::Repoint(batches));
            question
        }
    };

    fault.maybe_panic(FaultPoint::AfterMutation);

    // The rows this command changed, as a state difference (vault-format.md C.1.5 and C.4).
    let write_set = write_set::finish(&tx)?;
    // Only a bare original issue or a pulled peer establishes independence.
    // A local re-apply (including our own accepted envelope) has no upload
    // cursor here; its original evidence comes from the class-3 overlay.
    if matches!(cmd, WriteCommand::RaiseRestoreQuestion { .. })
        && upload.is_none()
        && step.is_none_or(|s| {
            !s.record_outbox && s.rebased_from.is_none() && s.applied_base_seq.is_some()
        })
    {
        private_import::record_independent_raise(&tx, vault_id, meta, &prepared.bytes, entity_id)?;
    }
    if let Some(dependencies) = dependencies {
        private_import::record_command(
            &tx,
            vault_id,
            meta,
            &prepared,
            entity_id,
            import_result,
            dependencies,
        )?;
    }

    // 2. Operation-log row (full §9.1.2 / ADR 0011 metadata, system-stamped).
    //    Provenance UUIDs bind as BLOBs; affected_entities is JSON bytes. Most
    //    commands affect an account row; income-source creation affects its own
    //    table.
    let entity_table = match cmd {
        WriteCommand::CreateIncomeSource { .. }
        | WriteCommand::UpdateIncomeSource { .. }
        | WriteCommand::DeleteIncomeSource(_)
        | WriteCommand::ReinstateIncomeSource(_)
        | WriteCommand::ArchiveIncomeSource(_)
        | WriteCommand::RestoreIncomeSource(_) => "income_sources",
        WriteCommand::CreateRecurringBill { .. }
        | WriteCommand::UpdateRecurringBill { .. }
        | WriteCommand::DeleteRecurringBill { .. }
        | WriteCommand::ReinstateRecurringBill { .. }
        | WriteCommand::ArchiveRecurringBill(_)
        | WriteCommand::RestoreRecurringBill(_)
        | WriteCommand::LinkBillToLoan { .. }
        | WriteCommand::UnlinkBillFromLoan { .. }
        | WriteCommand::SetBillNotLoanPayment { .. } => "recurring_events",
        WriteCommand::CreateConnectorConnection { .. }
        | WriteCommand::DeleteConnectorConnection { .. } => "connector_connections",
        WriteCommand::UpsertConnectorLink { .. } | WriteCommand::SetConnectorLinkAccount { .. } => {
            "connector_account_links"
        }
        WriteCommand::CreateSourceBatch { .. } | WriteCommand::UpdateBatchState { .. } => {
            "source_batches"
        }
        WriteCommand::AttachSourceRecord { .. } => "source_records",
        // Apply/revert affect the scenario row itself — the promoted assumption events
        // are recoverable from it via `promoted_from_scenario_id` (ADR 0055).
        WriteCommand::ApplyScenario { .. }
        | WriteCommand::RevertScenarioApply { .. }
        | WriteCommand::RevertScenarioApplyConfirmed { .. }
        | WriteCommand::CreateScenario { .. }
        | WriteCommand::SetScenarioStatus { .. }
        | WriteCommand::RenameScenario { .. }
        | WriteCommand::SetScenarioExpiry { .. }
        | WriteCommand::CloneScenario { .. }
        | WriteCommand::DeleteScenario { .. }
        | WriteCommand::ReinstateScenario { .. } => "scenarios",
        // The committed case affects a ledger_transaction; a flagged duplicate
        // (rare) affects only the staged row — the authoritative record there is
        // the dedupe_decisions entry, not this op-log hint.
        WriteCommand::CommitStaged { .. } | WriteCommand::CommitImportedTransaction { .. } => {
            "ledger_transactions"
        }
        WriteCommand::RecategorizeTransaction { .. } => "ledger_transactions",
        WriteCommand::VoidTransaction { .. } => "ledger_transactions",
        WriteCommand::MarkReviewed { .. } => "transaction_reviews",
        WriteCommand::CreateTag { .. } => "tags",
        WriteCommand::SetTags { .. } => "transaction_tags",
        WriteCommand::SetNote { .. } => "transaction_details",
        WriteCommand::SetSplits { .. } => "split_lines",
        WriteCommand::MintMerchantAnchors { .. } => "merchant_identities",
        WriteCommand::ApplyMerchantMemory { .. } => "transaction_categorizations",
        WriteCommand::SetUserSetting { .. } => "settings",
        WriteCommand::RaiseRestoreQuestion { .. }
        | WriteCommand::ConfirmRestore { .. }
        | WriteCommand::DismissRestore { .. }
        | WriteCommand::ClaimImportAnyway { .. } => "import_dispositions",
        WriteCommand::RepointImportIdentities { .. } => "import_identities",
        WriteCommand::CreateAttachment { .. } => "attachments",
        WriteCommand::LinkAttachment { .. } | WriteCommand::UnlinkAttachment { .. } => {
            "attachment_links"
        }
        WriteCommand::CreateRecurringTransfer { .. }
        | WriteCommand::DeleteRecurringTransfer(_)
        | WriteCommand::ReinstateRecurringTransfer(_) => "recurring_transfers",
        WriteCommand::SkipStaged { .. } => "staged_transactions",
        WriteCommand::SnoozeInboxItem { .. } | WriteCommand::DismissInboxItem { .. } => {
            "money_inbox_read_model"
        }
        WriteCommand::DismissRecurringSuggestion { .. } => "recurring_suggestion_suppressions",
        WriteCommand::SetCardStatementBalance { .. } => "credit_card_statements",
        // The household timezone lives on the singleton households row (personal-cfo-339;
        // it was on vault_metadata before schema version 61).
        WriteCommand::SetHouseholdTimezone { .. } | WriteCommand::SetHouseholdName { .. } => {
            "households"
        }
        WriteCommand::AddHouseholdMember { .. }
        | WriteCommand::RenameHouseholdMember { .. }
        | WriteCommand::TransferPrimary { .. }
        | WriteCommand::RemoveHouseholdMember { .. }
        | WriteCommand::RestoreHouseholdMember { .. } => "household_members",
        WriteCommand::SetMemberProfile { .. } => "profiles",
        WriteCommand::RecordAssumptionEvent { .. }
        | WriteCommand::SupersedeAssumptionEvent { .. }
        | WriteCommand::ClearAssumptionEvent { .. } => "forecast_assumption_events",
        WriteCommand::RecordBalanceAssertion { .. }
        | WriteCommand::RecordConnectorBalance { .. } => "balance_observations",
        WriteCommand::CreateCategory { .. }
        | WriteCommand::UpdateCategory { .. }
        | WriteCommand::MoveCategory { .. }
        | WriteCommand::ArchiveCategory(_)
        | WriteCommand::ReinstateCategory(_) => "categories",
        // Account-affecting commands, including the postings paths (a recorded
        // transaction / transfer / early-confirm moves an account's balance) and
        // SetBillAutopay, which keep their historical "accounts" hint. Exhaustive
        // on purpose (personal-cfo-3fdd.4): a new WriteCommand variant must pick
        // its op-log entity table here or it will not compile.
        WriteCommand::CreateAccount { .. }
        | WriteCommand::UpdateAccount { .. }
        | WriteCommand::ArchiveAccount(_)
        | WriteCommand::ReinstateAccount(_)
        | WriteCommand::SetAccountSubtype { .. }
        | WriteCommand::SetAccountNote { .. }
        | WriteCommand::SetAccountLink { .. }
        | WriteCommand::SetDebtTerms { .. }
        | WriteCommand::RecordTransaction { .. }
        | WriteCommand::ConfirmObligationEarly { .. }
        | WriteCommand::UnconfirmObligation { .. }
        | WriteCommand::ConvertUnexplainedToTransaction { .. }
        | WriteCommand::Transfer { .. }
        | WriteCommand::SetBillAutopay { .. } => "accounts",
    };
    let affected_entities = affected_entities_json(entity_table, entity_id);
    // Ordinarily the base is whatever `sync_base` says and Sync being enabled turns the outbox on.
    // A rebase step states both itself: the base the row is applied on, and whether the command is
    // an unpushed local one (re-applied) rather than a server envelope.
    let (sync_applied_base_seq, sync_enabled, rebased_from) = match &step {
        Some(step) => (step.applied_base_seq, step.record_outbox, step.rebased_from),
        None => {
            let base = sync_state::applied_base_seq(&tx)?;
            (base, base.is_some(), None)
        }
    };
    let created_at = Utc::now().to_rfc3339();
    tx.execute(
        "INSERT INTO operation_log (
            command_id, correlation_id, causation_id, actor_type, actor_id,
            idempotency_key, operation_type, affected_entities, metadata, node_id,
            vault_schema_version, hlc_timestamp, created_at,
            payload, payload_schema_version, write_set_hash, engine_version, applied_base_seq,
            rebased_from, issued_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18,
                  ?19, ?20)",
        params![
            meta.command_id,
            meta.correlation_id,
            meta.causation_id,
            actor_type_str(meta.actor_type),
            meta.actor_id,
            meta.idempotency_key,
            cmd.kind(),
            affected_entities,
            Option::<Vec<u8>>::None,
            node_id,
            schema_version,
            hlc,
            created_at,
            prepared.bytes,
            payload::PAYLOAD_SCHEMA_VERSION,
            write_set.hash.as_slice(),
            ENGINE_VERSION,
            sync_applied_base_seq,
            rebased_from,
            meta.issued_at.as_unix_micros(),
        ],
    )?;
    let op_seq = tx.last_insert_rowid();

    // While Sync is enabled on this device the command is also an unpushed outbox entry, in this same
    // transaction (personal-cfo-bxsbz.1). With Sync off nothing is written.
    if sync_enabled {
        sync_state::record_pending(
            &tx,
            meta.command_id.as_bytes(),
            op_seq,
            &write_set.rows,
            &created_at,
            meta.issued_at,
        )?;
    }

    // 3. Provenance link from the affected entity to this operation.
    tx.execute(
        "INSERT INTO provenance_links (op_seq, entity_type, entity_id) VALUES (?1, ?2, ?3)",
        params![op_seq, "account", entity_id],
    )?;

    // 4. Idempotency memo so a retry with this key returns the same result.
    let result_ref_json = format!("{{\"op_seq\":{op_seq}}}");
    let expires_at = (Utc::now() + chrono::Duration::days(IDEMPOTENCY_TTL_DAYS)).to_rfc3339();
    tx.execute(
        "INSERT INTO command_idempotency_keys (
            idempotency_key, command_id, command_type, result_ref_json, op_seq, expires_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            meta.idempotency_key,
            meta.command_id,
            cmd.kind(),
            result_ref_json,
            op_seq,
            expires_at,
        ],
    )?;

    // The running job's commit marker (personal-cfo-g3m.31), in this same transaction: a device-local
    // class-3 row, written after the write set and the operation log are final, so it is never part of
    // either.
    if let Some(job_id) = mark_job {
        jobs::mark_committed(
            &tx,
            job_id,
            &apply::issued_at_text(meta),
            &jobs::CommitOutcome::Succeeded,
        )?;
    }

    fault.maybe_panic(FaultPoint::AfterOpLog);

    tx.commit()?;
    inner.last_write_set = Some(write_set);
    Ok(Outcome::Applied { op_seq })
}

#[cfg(test)]
extern crate self as db_worker;

/// The fake artifact service, loaded once for every crate-private test that uses it.
#[cfg(test)]
#[path = "../tests/support/artifacts.rs"]
mod test_artifacts;

#[cfg(test)]
mod tests;
