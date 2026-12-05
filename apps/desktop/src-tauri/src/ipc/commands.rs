//! The typed Tauri command surface (personal-cfo-40t).
//!
//! Each operation is a thin `#[tauri::command] #[specta::specta]` wrapper around
//! a plain `*_impl` function that takes `&AppState`. The split keeps the command
//! bodies trivial *and* lets integration tests exercise the real logic against a
//! temp-vault kernel without constructing a `tauri::State` (which only Tauri's
//! DI can build). Commands carry **no business logic** — they validate input
//! shape, build a kernel command + provenance, dispatch, and map the result.

use std::sync::Arc;

use chrono::NaiveDate;
use finance_kernel::{
    all_presets, detect_best, plugin_by_id, preset_by_id, run_bounded, AccountId, ActorType,
    ApplyScenario, ArchiveAccount, ArchiveCategory, ArchiveIncomeSource, ArchiveRecurringBill,
    AttachSourceRecord, CategoryId, Clock, CommandEnvelope, CommandMeta, ConfirmObligationEarly,
    ConvertUnexplainedToTransaction, CreateAccount, CreateCategory, CreateIncomeSource,
    CreateRecurringBill, CreateRecurringTransfer, CreateSourceBatch, CreateTag, DeleteIncomeSource,
    DeleteRecurringBill, DeleteRecurringTransfer, DismissRecurringSuggestion,
    Kernel, LinkBillToLoan, LoanOverlapDraft, MarkReviewed, Money, MoveCategory, NewScenario,
    ParserHints, ParserInput, ParserLimits, RecategorizeTransaction, RecurringEventId,
    RecurringTransferId, ReinstateAccount, ReinstateCategory, ReinstateIncomeSource,
    ReinstateRecurringBill, ReinstateRecurringTransfer, RestoreAnswer, RestoreIncomeSource,
    RestoreRecurringBill, RevertScenarioApply, ScenarioStatus, SetAccountLink, SetAccountNote,
    SetAccountSubtype, SetBillAutopay, SetBillNotLoanPayment, SetCardStatementBalance,
    SetDebtTerms, SetNote, SetSplits, SetTags, SourceBatchId, SourceRecordId,
    SpendFilters, StagedDecision, SystemClock, TagId, TransactionId, UnconfirmObligation,
    UnlinkBillFromLoan, UpdateAccount, UpdateBatchState, UpdateCategory, UpdateIncomeSource,
    UpdateRecurringBill, VaultController, VaultState, VoidTransaction, COMFORT_BAND_UPPER_KEY,
    MINIMUM_CASH_FLOOR_KEY, REPORTING_CURRENCY_KEY,
};
use job_runtime::{CancellationToken, JobExecutor, JobRunReport};
use uuid::Uuid;
use zeroize::Zeroizing;

// Only the from-source update commands (desktop builds) use these two.
use crate::ipc::dto::{
    parse_account_id, parse_attachment_id, parse_category_id, parse_currency,
    parse_income_source_id, parse_opt_uuid, parse_recurring_event_id, parse_recurring_transfer_id,
    parse_source_batch_id, parse_staged_transaction_id, parse_subtype, parse_tag_id,
    parse_transaction_id, AccountViewDto, AssertBalanceInput, AssertBalanceResult,
    AssumptionEventDto, AttachSourceRecordInput, AttachSourceRecordResult, AttachmentDto,
    BackupCadenceDto, BackupHistoryEntryDto, BackupScheduleSettingsDto, BandDriftSignalDto,
    BatchResultDto, BuildInfoDto, CapabilityUnlockDto, CardStatementForecastDto,
    CardStatementHistoryDto, CashAvailabilityDto, CashFlowHistoryDto, CashTiersDto, CategoryDto,
    ChangePasswordInput, CloneScenarioInput, ColumnMappingDto, ComfortBandDto,
    ConfirmObligationEarlyInput, CreateAccountInput, CreateAccountResult, CreateCategoryInput,
    CreateCategoryResult, CreateForecastAssumptionInput, CreateIncomeSourceInput,
    CreateManualFutureEntryInput, CreateRecurringBillInput, CreateRecurringBillResult,
    CreateRecurringTransferInput, CreateRecurringTransferResult, CreateScenarioInput,
    CreateSourceBatchInput, CreateSourceBatchResult, CreateTagResult, DebtPayoffPlanDto,
    DebtTermsDto, DiagnosticsPreviewDto, DiagnosticsSaveResult, DismissRecurringSuggestionInput,
    ForecastReadinessDto, ForecastViewDto, ImportBatchInput, ImportedTransactionFieldsDto,
    IncomeSourceDto, LoanDoubleCountWarningDto, LoanOverlapMatchDto, ManualFutureEntryDto,
    MoneyDto, MoneyInboxItemDto, MoveCategoryInput, MultiSeriesForecastDto, MutationResult,
    RecordTransactionInput, RecordTransactionResult, RecordTransferInput, RecurringBillDto,
    RecurringBillOccurrenceDto, RecurringCandidateDto, RecurringTransferDto,
    ReleaseUpdateFailureKind, RestoreAnswerDto, RestoreAnswerResultDto, RestoreRecoveryStatusDto,
    RevertPreviewDto, RotateVaultKeyInput, ScenarioDto, SetBillAutopayInput,
    SetCardStatementBalanceInput, SetDebtTermsInput, SetScenarioExpiryInput, SourcePresetDto,
    SpendBreakdownDto, SpendByCategoryInput, SplitLineDto, SplitLineInputDto, TagViewDto,
    TouchIdEnableDto, TouchIdEnableInput, TouchIdStateDto, TouchIdStatusDto, TouchIdUnlockDto,
    TransactionPageDto, TransactionPageInput, TransactionRowDto, UnconfirmObligationInput,
    UnconfirmedOccurrenceDto, UpdateAccountInput, UpdateBatchStateInput, UpdateCategoryInput,
    UpdateIncomeSourceInput, UpdateManualFutureEntryInput, UpdateRecurringBillInput,
    UpdateScenarioInput, VaultHealthDto, VaultListDto, VaultStatusDto, VaultSummaryDto,
};
#[cfg(desktop)]
use crate::ipc::dto::{ApplyUpdateResultDto, UpdateStatusDto};
use crate::ipc::IpcError;
use crate::state::AppState;
use crate::vault_registry::{VaultEntry, VaultRegistry};

/// Resolve the effective idempotency key: a blank one becomes a fresh CSPRNG UUIDv4
/// (so keyless calls are still safe and never collide), a supplied one is used
/// verbatim. A supplied key that is not a canonical UUIDv4 is rejected when the
/// command is dispatched, with a typed validation error (personal-cfo-g3m.6).
fn resolve_idempotency_key(idempotency_key: &str) -> String {
    if idempotency_key.trim().is_empty() {
        finance_kernel::new_idempotency_key()
    } else {
        idempotency_key.to_owned()
    }
}

/// Build provenance metadata for a single user action. A blank idempotency key
/// is replaced with a fresh UUIDv4 so retries are still safe by default.
fn user_meta(idempotency_key: &str) -> CommandMeta {
    user_meta_with_key(resolve_idempotency_key(idempotency_key))
}

/// Build provenance metadata from an already-resolved idempotency key — used when the
/// caller needs the effective key before dispatch (e.g. to derive a deterministic id).
fn user_meta_with_key(idempotency_key: String) -> CommandMeta {
    CommandMeta {
        command_id: Uuid::now_v7(),
        correlation_id: Uuid::now_v7(),
        causation_id: None,
        actor_type: ActorType::User,
        actor_id: "local-user".to_owned(),
        idempotency_key,
        issued_at: finance_kernel::IssuedAt::now(),
    }
}

/// Namespace for the deterministic record-transaction id (below). Fixed + arbitrary.
const RECORD_TRANSACTION_ID_NAMESPACE: Uuid = Uuid::from_bytes([
    0x72, 0x65, 0x63, 0x74, 0x78, 0x6e, 0x4d, 0x1a, 0x8f, 0x2c, 0x0b, 0x77, 0x14, 0x9e, 0x33, 0xa0,
]);

/// Run `f` with the open kernel, or return [`IpcError::VaultLocked`] when the
/// vault is not unlocked. The kernel is reached through the [`VaultController`].
pub(crate) fn with_kernel<T>(
    state: &AppState,
    f: impl FnOnce(&Kernel) -> Result<T, IpcError>,
) -> Result<T, IpcError> {
    let guard = state.lock_controller()?;
    let kernel = guard.kernel().ok_or(IpcError::VaultLocked)?;
    f(kernel)
}

/// Stable, non-sensitive telemetry code for a typed IPC failure. Never format
/// the underlying [`IpcError`]: persistence messages may contain implementation
/// details that are appropriate for the UI but not a log sink.
fn ipc_error_code(error: &IpcError) -> &'static str {
    match error {
        IpcError::Validation(_) => "validation",
        IpcError::LoanAlreadyLinked { .. } => "loan_already_linked",
        IpcError::VaultLocked => "vault_locked",
        IpcError::VaultUnlockFailed => "vault_unlock_failed",
        IpcError::NewerVaultSchema => "newer_vault_schema",
        IpcError::UnsupportedVaultSchema => "unsupported_vault_schema",
        IpcError::VaultIntegrityCheckFailed => "vault_integrity_check_failed",
        IpcError::Unavailable(_) => "unavailable",
        IpcError::InsufficientDiskSpace => "insufficient_disk_space",
        IpcError::WriterPanicked => "writer_panicked",
        IpcError::Persistence(_) => "persistence",
    }
}

fn record_durable_job_unlock_failure(error: &IpcError) {
    tracing::warn!(
        error_code = ipc_error_code(error),
        outcome = "failed",
        "durable jobs on unlock failed"
    );
}

// ---- vault lifecycle (personal-cfo-8v2 / -3ry) -----------------------------

/// Snapshot the controller for the frontend: the current state plus, when
/// unlocked, the account count. Never returns key material (§6.2 #19).
fn vault_status_dto(controller: &VaultController) -> Result<VaultStatusDto, IpcError> {
    let account_count = match controller.kernel() {
        Some(kernel) => Some(u32::try_from(kernel.account_count()?).unwrap_or(u32::MAX)),
        None => None,
    };
    Ok(VaultStatusDto {
        state: controller.state().into(),
        account_count,
    })
}

/// The current vault status — the frontend calls this on launch to decide which
/// screen to show.
pub fn vault_status_impl(state: &AppState) -> Result<VaultStatusDto, IpcError> {
    let guard = state.lock_controller()?;
    vault_status_dto(&guard)
}

#[tauri::command]
#[specta::specta]
pub fn vault_status(state: tauri::State<'_, AppState>) -> Result<VaultStatusDto, IpcError> {
    vault_status_impl(state.inner())
}

/// The canonical no-password-reset warning (ADR 0002 / personal-cfo-n7bo).
/// Onboarding renders this **verbatim**; the const in `vault-crypto` is the single
/// source of truth, so the frontend fetches it here rather than re-typing the
/// copy. Takes no state — it is available before a vault exists.
#[tauri::command]
#[specta::specta]
pub fn no_reset_warning() -> String {
    finance_kernel::CANONICAL_NO_RESET_WARNING.to_owned()
}

/// Record the user's acknowledgement of the no-password-reset warning as an
/// immutable audit event (ADR 0002 / personal-cfo-n7bo). Onboarding calls this
/// once the user checks the confirmation box (which gates vault creation in the
/// UI) on the freshly created, unlocked vault.
pub fn acknowledge_no_reset_warning_impl(state: &AppState) -> Result<(), IpcError> {
    with_kernel(state, |kernel| {
        kernel.acknowledge_no_reset_warning(&user_meta(""))?;
        Ok(())
    })
}

#[tauri::command]
#[specta::specta]
pub fn acknowledge_no_reset_warning(state: tauri::State<'_, AppState>) -> Result<(), IpcError> {
    acknowledge_no_reset_warning_impl(state.inner())
}

/// The household timezone to write into a freshly created vault, if the OS could name one
/// (`personal-cfo-q329`, ADR 0021 addendum): the machine's IANA zone is an acceptable
/// *initial default* even though ADR 0021 §1 forbids it as the *authoritative* value — the
/// stored `vault_metadata.household_timezone` stays authoritative from here on, changeable
/// any time via `set_household_timezone`. `None` when capture failed; the caller leaves the
/// vault at the `UTC` default `ensure_vault_metadata` already inserted. `captured` is a
/// parameter, not a direct `iana_time_zone::get_timezone()` call, so this is testable
/// without touching the OS — validity (a real `chrono_tz::Tz` name) is checked downstream by
/// `set_household_timezone` itself, not duplicated here.
fn resolve_initial_household_timezone(
    captured: Result<String, iana_time_zone::GetTimezoneError>,
) -> Option<String> {
    captured.ok()
}

/// Provenance for a change the app makes on its own while creating a vault: the system is
/// the actor, and the key is a fresh CSPRNG UUIDv4 like every other minted key.
fn vault_creation_meta() -> CommandMeta {
    CommandMeta {
        command_id: Uuid::now_v7(),
        correlation_id: Uuid::now_v7(),
        causation_id: None,
        actor_type: ActorType::System,
        actor_id: "vault-creation".to_owned(),
        idempotency_key: finance_kernel::new_idempotency_key(),
        issued_at: finance_kernel::IssuedAt::now(),
    }
}

/// Best-effort: point a freshly created vault's household timezone at the machine's IANA
/// zone instead of leaving it at the `UTC` default (`personal-cfo-q329`). Mirrors
/// `unlock_vault_impl`'s "extra step after the controller call succeeds, logged not
/// propagated" shape — never fails vault creation itself; a bad or unavailable capture
/// just leaves `UTC`, fixable any time from the Household settings card.
fn set_machine_timezone_on_create(kernel: &Kernel) {
    let Some(tz) = resolve_initial_household_timezone(iana_time_zone::get_timezone()) else {
        return;
    };
    if let Err(err) = kernel.set_household_timezone(&vault_creation_meta(), &tz) {
        tracing::warn!(
            error = %err,
            tz,
            "machine-detected household timezone was not a valid IANA name; leaving UTC",
        );
    }
}

/// Create a brand-new vault protected by `password` and leave it unlocked. The
/// password is wrapped in [`Zeroizing`] so this last plaintext copy on the Rust
/// side is scrubbed when the call returns.
pub fn create_vault_impl(state: &AppState, password: String) -> Result<VaultStatusDto, IpcError> {
    let password = Zeroizing::new(password);
    let mut guard = state.lock_controller()?;
    guard.create(password.as_bytes())?;
    if let Some(kernel) = guard.kernel() {
        set_machine_timezone_on_create(kernel);
    }
    vault_status_dto(&guard)
}

/// The registry id of the active vault, in text form, for the host hooks (personal-cfo-i93n3.18):
/// the same identifier the vault picker uses. `None` when no vault is registered as active (a
/// legacy layout, or a vault the registry does not know yet) or the registry cannot be read; a
/// host treats `None` as an unknown vault and, for the integrity check, runs the check.
#[doc(hidden)]
#[must_use]
pub fn active_vault_id(state: &AppState) -> Option<String> {
    let registry = state.lock_registry().ok()?;
    registry.active.map(|id| id.to_string())
}

/// Call the host's `on_unlocked` hook iff `outcome` is a successful transition to Unlocked
/// (personal-cfo-i93n3.14). Every command that can end the vault Unlocked routes its result through
/// this one function, so the hook fires exactly once per such transition and never on a failure or
/// on a transition to another state. `vault_id` is asked for only when the hook will run, and is the
/// active vault's registry id after the transition (personal-cfo-i93n3.18). Generic so a test can
/// prove the whole matrix without a native `AppHandle`.
#[doc(hidden)]
pub fn call_if_unlocked<A>(
    hook: Option<fn(&A, Option<&str>)>,
    argument: &A,
    outcome: &Result<VaultStatusDto, IpcError>,
    vault_id: impl FnOnce() -> Option<String>,
) {
    if let Some(hook) = hook {
        if matches!(outcome, Ok(status) if status.state == crate::ipc::dto::VaultStateDto::Unlocked)
        {
            hook(argument, vault_id().as_deref());
        }
    }
}

#[tauri::command]
#[specta::specta]
pub fn create_vault(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    host: tauri::State<'_, crate::HostOptions>,
    password: String,
) -> Result<VaultStatusDto, IpcError> {
    let outcome = create_vault_impl(state.inner(), password);
    call_if_unlocked(host.on_unlocked, &app, &outcome, || {
        active_vault_id(state.inner())
    });
    outcome
}

/// Unlock the existing vault with `password`. A wrong password returns
/// [`IpcError::VaultUnlockFailed`] and leaves the vault locked.
pub fn unlock_vault_impl(state: &AppState, password: String) -> Result<VaultStatusDto, IpcError> {
    unlock_vault_with_options_impl(state, password, finance_kernel::UnlockOptions::default())
}

/// The work every successful unlock does once the vault is open, however it was unlocked (the password
/// or Touch ID). Best-effort: nothing here may block the user from opening their vault.
fn after_open_work(kernel: &finance_kernel::Kernel) {
    // Daily-on-open: persist a forecast run so actualization (ADR 0026 §9/§15,
    // personal-cfo-5ie.3) accrues a time-spanning history. Deduped on
    // (input content_hash, day) inside the kernel, so repeated opens with
    // unchanged inputs write nothing. Best-effort — a persistence failure must
    // not block the user from opening their vault.
    if let Err(err) = kernel.persist_daily_forecast() {
        tracing::warn!(error = %err, "daily forecast persist on open failed");
    }
    // Score past persisted runs against realized transactions (ADR 0026 §9/§17,
    // personal-cfo-46jq) so the actuals-backed-recurrence readiness factor (nxgx)
    // reflects reality. Best-effort, like the persist above — never block the open.
    if let Err(err) = kernel.actualize_forecasts() {
        tracing::warn!(error = %err, "forecast actualization on open failed");
    }
    // Then backtest those actuals into a per-vault MAPE (ADR 0026 §18, personal-cfo-nxgx)
    // for the "Forecast accuracy" readiness factor. Consumes the actualize above, so it
    // runs after it; also best-effort.
    if let Err(err) = kernel.backtest_forecasts() {
        tracing::warn!(error = %err, "forecast backtest on open failed");
    }
}

/// [`unlock_vault_impl`] with the host's [`finance_kernel::UnlockOptions`]
/// (personal-cfo-i93n3.13). With `integrity_check` a damaged vault returns
/// [`IpcError::VaultIntegrityCheckFailed`] before anything is opened or written.
pub fn unlock_vault_with_options_impl(
    state: &AppState,
    password: String,
    options: finance_kernel::UnlockOptions,
) -> Result<VaultStatusDto, IpcError> {
    let password = Zeroizing::new(password);
    let status = {
        let mut guard = state.lock_controller()?;
        guard.unlock_with_options(password.as_bytes(), options)?;
        if let Some(kernel) = guard.kernel() {
            after_open_work(kernel);
        }
        vault_status_dto(&guard)?
    };
    // The vault password was just entered: Touch ID's markers are re-stamped (this boot, now, no failed
    // prompts), or its item is removed if it no longer matches the vault (personal-cfo-xuu). After the
    // controller lock is released: the fingerprint read takes it.
    crate::touch_id::app::note_password_unlock(state);
    Ok(status)
}
/// Run registered local jobs for one unlocked-vault window.  This helper is
/// intentionally separate from `unlock_vault_impl`: the unlock command returns
/// synchronously, while its caller schedules this work after the response.
pub fn run_due_jobs_on_unlock_impl(
    state: &AppState,
    executor: &dyn JobExecutor<Kernel>,
    unlock_window: &str,
) -> Result<JobRunReport, IpcError> {
    run_due_jobs_on_unlock_with_clock_impl(state, executor, unlock_window, &SystemClock)
}

/// Clock-injected form of the post-unlock sweep for deterministic scheduler
/// integration tests and hosts with an explicit time source.
pub(crate) fn run_due_jobs_on_unlock_with_clock_impl(
    state: &AppState,
    executor: &dyn JobExecutor<Kernel>,
    unlock_window: &str,
    clock: &dyn Clock,
) -> Result<JobRunReport, IpcError> {
    let cancellation = CancellationToken::new();
    with_kernel(state, |kernel| {
        Ok(kernel.run_due_jobs_with_clock(
            clock.now(),
            unlock_window,
            executor,
            &cancellation,
            clock,
        )?)
    })
}

/// Spawn one post-unlock scheduler sweep on Tauri's blocking pool.  The
/// explicit state form keeps the dispatch boundary testable without a native
/// `AppHandle`; the production command below uses the same `spawn_blocking`
/// boundary after resolving its managed state from the handle.
pub fn spawn_due_jobs_on_unlock_for_state(
    state: Arc<AppState>,
    executor: Arc<dyn JobExecutor<Kernel>>,
    unlock_window: String,
) -> tauri::async_runtime::JoinHandle<Result<JobRunReport, IpcError>> {
    tauri::async_runtime::spawn_blocking(move || {
        run_due_jobs_on_unlock_impl(&state, executor.as_ref(), &unlock_window)
    })
}

/// The work that follows every successful unlock, however it was done (the password or Touch ID):
/// a one-shot post-unlock task, never blocking the unlock response.
fn spawn_post_unlock_work(app: tauri::AppHandle, state: &AppState) {
    // Local durable jobs (personal-cfo-ati): the production dispatcher is
    // always installed in AppState, so every successful unlock runs one
    // post-unlock sweep. The blocking work is fire-and-forget and never delays
    // the successful unlock response.
    let executor = state.job_dispatcher();
    let unlock_window = format!("unlock-{}", Uuid::now_v7());
    // One post-unlock task, never blocking the unlock: the durable-job sweep
    // first (its crash recovery must run before anything is claimed), then
    // connector refresh on the same runtime, which releases the vault lock
    // around every provider fetch (lqk; ADR 0060 addendum 2026-10-04).
    tauri::async_runtime::spawn(async move {
        let _ = tauri::async_runtime::spawn_blocking(move || {
            let app_state = app.state::<AppState>();
            if let Err(err) =
                run_due_jobs_on_unlock_impl(&app_state, executor.as_ref(), &unlock_window)
            {
                record_durable_job_unlock_failure(&err);
            }
            if let Err(err) = crate::connector_refresh::run_due_connector_refresh(
                &app_state,
                connector_core::connector_by_id,
                &unlock_window,
                &SystemClock,
            ) {
                tracing::warn!(error = %err, "connector refresh after unlock failed");
            }
        })
        .await;
    });
}

#[tauri::command]
#[specta::specta]
pub fn unlock_vault(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    host: tauri::State<'_, crate::HostOptions>,
    password: String,
) -> Result<VaultStatusDto, IpcError> {
    // The host decides per unlock whether to run the pre-unlock integrity check
    // (a restored install, for example); the desktop has no such host and passes none.
    // The host decides per vault whether to run the pre-unlock integrity check (a restored install,
    // for example), given the registry id of the vault being unlocked (personal-cfo-i93n3.18).
    let options = host.unlock_options(active_vault_id(state.inner()).as_deref());
    let outcome = unlock_vault_with_options_impl(state.inner(), password, options);
    // The host's hook for every transition to Unlocked (personal-cfo-i93n3.13/.14/.18).
    call_if_unlocked(host.on_unlocked, &app, &outcome, || {
        active_vault_id(state.inner())
    });
    let status = outcome?;
    spawn_post_unlock_work(app, state.inner());
    Ok(status)
}

/// Lock the active vault now, for a HOST that has its own reasons to (personal-cfo-i93n3.13):
/// it does what the `lock_vault` command does (checkpoint the write-ahead log, close the
/// connection, drop and zeroize the key) and nothing else. It is a plain function, not an IPC
/// command: no webview can call it and no capability grants it. A host may call it at any
/// lifecycle event, so it is idempotent: a vault that is not unlocked is left as it is.
///
/// # Errors
/// [`IpcError::Persistence`] if the lock's checkpoint could not complete (the vault is
/// locked either way), or if the controller cannot be reached.
pub fn lock_active_vault(app: &tauri::AppHandle) -> Result<(), IpcError> {
    lock_active_vault_in(app)
}

/// [`lock_active_vault`] for any runtime (so a test can drive it on the mock runtime).
///
/// # Errors
/// As [`lock_active_vault`].
pub fn lock_active_vault_in<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Result<(), IpcError> {
    use tauri::Manager as _;
    let state = app.state::<AppState>();
    {
        let guard = state.lock_controller()?;
        if guard.state() != finance_kernel::VaultState::Unlocked {
            return Ok(());
        }
    }
    lock_vault_impl(state.inner()).map(|_| ())
}

/// Lock the vault, dropping (and zeroizing) the in-memory DEK.
pub fn lock_vault_impl(state: &AppState) -> Result<VaultStatusDto, IpcError> {
    let mut guard = state.lock_controller()?;
    guard.lock()?;
    vault_status_dto(&guard)
}

#[tauri::command]
#[specta::specta]
pub fn lock_vault(state: tauri::State<'_, AppState>) -> Result<VaultStatusDto, IpcError> {
    lock_vault_impl(state.inner())
}

/// Minimum length for a new master password. Mirrors `CreateVaultScreen`'s
/// `MIN_LENGTH` so the boundary check and the UI hint agree.
const MIN_NEW_PASSWORD_CHARS: usize = 8;

/// Change the vault master password (personal-cfo-zxq): verify the current
/// password against the envelope on disk, then atomically rewrap the DEK under
/// a KEK derived from the new password (fresh salt, current KDF profile). The
/// DEK — and therefore the encrypted database — never changes, and the vault
/// stays unlocked. A wrong current password returns
/// [`IpcError::VaultUnlockFailed`] with the vault untouched. Both passwords are
/// wrapped in [`Zeroizing`] so their plaintext copies are scrubbed on return.
pub fn change_password_impl(
    state: &AppState,
    input: ChangePasswordInput,
) -> Result<VaultStatusDto, IpcError> {
    let old_password = Zeroizing::new(input.old_password);
    let new_password = Zeroizing::new(input.new_password);
    if new_password.chars().count() < MIN_NEW_PASSWORD_CHARS {
        return Err(IpcError::Validation(format!(
            "the new password must be at least {MIN_NEW_PASSWORD_CHARS} characters"
        )));
    }
    // Touch ID's item is removed BEFORE the key material changes, and again after (personal-cfo-xuu). If
    // it cannot be removed the change does not start: an item must not outlive the key it unwraps. The
    // current password is checked first, so a mistyped one changes nothing and Touch ID stays on.
    verify_current_password(state, old_password.as_bytes())?;
    retire_touch_id_before_change(state)?;
    let mut guard = state.lock_controller()?;
    guard.change_password(old_password.as_bytes(), new_password.as_bytes())?;
    let status = vault_status_dto(&guard)?;
    drop(guard);
    crate::touch_id::app::retire_after_change(state);
    Ok(status)
}

#[tauri::command]
#[specta::specta]
pub fn change_password(
    state: tauri::State<'_, AppState>,
    input: ChangePasswordInput,
) -> Result<VaultStatusDto, IpcError> {
    change_password_impl(state.inner(), input)
}

/// Rotate the vault's encryption key (personal-cfo-2y8, ADR 0083): a new random
/// DEK, the database re-encrypted and every attachment re-wrapped and
/// re-addressed, the password unchanged. Holds the controller lock for the whole
/// rotation, so no other command, scheduled job or connector database phase can
/// touch the vault meanwhile (ADR 0083 §5); they run afterwards. A wrong
/// password returns [`IpcError::VaultUnlockFailed`] and too little free space
/// [`IpcError::InsufficientDiskSpace`], both with nothing written. The password
/// is wrapped in [`Zeroizing`] so its plaintext copy is scrubbed on return.
pub fn rotate_vault_key_impl(
    state: &AppState,
    input: RotateVaultKeyInput,
) -> Result<VaultStatusDto, IpcError> {
    let password = Zeroizing::new(input.password);
    // Removed before the rotation starts and again after it (personal-cfo-xuu): a rotation is aborted
    // if the Touch ID item cannot be removed. The password is checked first, so a mistyped one changes
    // nothing and Touch ID stays on.
    verify_current_password(state, password.as_bytes())?;
    retire_touch_id_before_change(state)?;
    let mut guard = state.lock_controller()?;
    let result = guard.rotate_key(password.as_bytes());
    // Report the controller's real state either way (Unlocked, or Locked /
    // CorruptNeedsRecovery if the rotated vault could not be reopened).
    result?;
    let status = vault_status_dto(&guard)?;
    drop(guard);
    crate::touch_id::app::retire_after_change(state);
    Ok(status)
}

// Async + `spawn_blocking`, like `connector_sync`: a rotation re-encrypts the
// whole vault (seconds to a minute), and a synchronous command would run on the
// main thread, freezing the window so the rotate card's overlay could never
// paint. The blocking impl still holds the controller lock throughout.
#[tauri::command]
#[specta::specta]
pub async fn rotate_vault_key(
    app: tauri::AppHandle,
    input: RotateVaultKeyInput,
) -> Result<VaultStatusDto, IpcError> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        rotate_vault_key_impl(&state, input)
    })
    .await
    .map_err(|_| IpcError::Unavailable("key rotation task failed".to_owned()))?
}

/// Permanently delete the active vault (personal-cfo-j0cg.5): wipe its data, drop its registry
/// entry, and fall back to another registered vault (locked) if one remains, else the create
/// screen. Recoverable only by restoring an encrypted backup. Requires the vault to be unlocked.
pub fn delete_vault_impl(state: &AppState) -> Result<VaultStatusDto, IpcError> {
    // The vault's Touch ID item goes with it (personal-cfo-xuu); if it cannot be removed the vault is
    // not deleted, so no item is left unwrapping the key of a vault that no longer exists.
    retire_touch_id_before_change(state)?;
    let mut controller = state.lock_controller()?;
    controller.delete()?;

    // Maintain the multi-vault registry (only in multi-vault mode — the single-vault/test path has
    // no root): drop the just-deleted active entry and fall back to another *present* vault, if any.
    if let Some(root) = state.vaults_root() {
        let root = root.to_path_buf();
        let mut registry = state.lock_registry()?;
        if let Some(active) = registry.active.take() {
            registry.vaults.retain(|v| v.id != active);
        }
        // Only fall back to a vault whose files still exist, so we never land the app on a phantom
        // (missing/corrupt) vault; if none remain, stay on the create screen (NoVault).
        registry.active = registry
            .vaults
            .iter()
            .find(|v| root.join(&v.path).exists())
            .map(|v| v.id);
        if let Some(path) = registry.active_path(&root) {
            controller.switch_to(path)?; // the fallback vault, now locked
        }
        registry
            .save(&root)
            .map_err(|e| IpcError::Persistence(format!("saving vault registry: {e}")))?;
    }
    vault_status_dto(&controller)
}

#[tauri::command]
#[specta::specta]
pub fn delete_vault(state: tauri::State<'_, AppState>) -> Result<VaultStatusDto, IpcError> {
    delete_vault_impl(state.inner())
}

/// The known vaults + which one is active (personal-cfo-j0cg.6, ADR 0042). Reads only the plaintext
/// registry — no vault need be unlocked.
fn restore_recovery_status(state: &AppState, registry: &VaultRegistry) -> RestoreRecoveryStatusDto {
    let Some(root) = state.vaults_root() else {
        return RestoreRecoveryStatusDto::Clear;
    };
    match registry.has_unregistered_restore_attempt(root) {
        Ok(false) => RestoreRecoveryStatusDto::Clear,
        Ok(true) => RestoreRecoveryStatusDto::Interrupted,
        Err(_) => {
            tracing::warn!(
                outcome = "unavailable",
                "could not inspect unregistered restore locations"
            );
            RestoreRecoveryStatusDto::Unavailable
        }
    }
}

pub fn list_vaults_impl(state: &AppState) -> Result<VaultListDto, IpcError> {
    let registry = state.lock_registry()?;
    let vaults = registry
        .vaults
        .iter()
        .map(|v| VaultSummaryDto {
            id: v.id.to_string(),
            name: v.name.clone(),
            is_active: registry.active == Some(v.id),
            created_at: v.created_at.clone(),
        })
        .collect();
    Ok(VaultListDto {
        vaults,
        restore_recovery_status: restore_recovery_status(state, &registry),
    })
}

#[tauri::command]
#[specta::specta]
pub fn list_vaults(state: tauri::State<'_, AppState>) -> Result<VaultListDto, IpcError> {
    list_vaults_impl(state.inner())
}

/// Create a new, named vault under the app-managed directory and switch to it, unlocked
/// (personal-cfo-j0cg.6, ADR 0042). Locks the current vault first; on a create failure, falls back
/// to the previously-active vault so the app is never stranded on a half-made location.
pub fn create_vault_named_impl(
    state: &AppState,
    name: String,
    password: String,
) -> Result<VaultStatusDto, IpcError> {
    let password = Zeroizing::new(password);
    let root = state
        .vaults_root()
        .ok_or_else(|| IpcError::Persistence("multi-vault is not configured".to_owned()))?
        .to_path_buf();
    let id = Uuid::now_v7();
    let rel = std::path::Path::new("vaults")
        .join(id.to_string())
        .join("vault.db");
    let abs = root.join(&rel);
    std::fs::create_dir_all(abs.parent().expect("vault path has a parent"))
        .map_err(|e| IpcError::Persistence(format!("creating vault directory: {e}")))?;

    // Hold the controller AND the registry across the whole operation (controller-then-registry
    // order) so the on-disk create and the registry update are atomic: no concurrent switch/delete
    // can run, the rollback target can't go stale, and a save failure can't orphan the new vault.
    let mut controller = state.lock_controller()?;
    let mut registry = state.lock_registry()?;
    let prev_active = registry.active;
    let prev_path = registry.active_path(&root);

    controller.switch_to(abs)?; // locks the current vault, points at the fresh (empty) location
    if let Err(error) = controller.create(password.as_bytes()) {
        if let Some(prev) = prev_path {
            let _ = controller.switch_to(prev);
        }
        return Err(error.into());
    }
    if let Some(kernel) = controller.kernel() {
        set_machine_timezone_on_create(kernel);
    }

    registry.vaults.push(VaultEntry {
        id,
        name,
        path: rel,
        created_at: chrono::Utc::now().to_rfc3339(),
    });
    registry.active = Some(id);
    if let Err(error) = registry.save(&root) {
        // Don't leave an unregistered vault on disk: drop the entry, wipe the new vault, and return
        // to the previous one.
        registry.vaults.retain(|v| v.id != id);
        registry.active = prev_active;
        let _ = controller.delete();
        if let Some(prev) = prev_path {
            let _ = controller.switch_to(prev);
        }
        return Err(IpcError::Persistence(format!(
            "saving vault registry: {error}"
        )));
    }
    vault_status_dto(&controller)
}

#[tauri::command]
#[specta::specta]
pub fn create_vault_named(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    host: tauri::State<'_, crate::HostOptions>,
    name: String,
    password: String,
) -> Result<VaultStatusDto, IpcError> {
    let outcome = create_vault_named_impl(state.inner(), name, password);
    call_if_unlocked(host.on_unlocked, &app, &outcome, || {
        active_vault_id(state.inner())
    });
    outcome
}

/// Switch to another registered vault (personal-cfo-j0cg.6): lock the current one and point at the
/// target, which comes up **locked** — the caller unlocks it with its own password.
pub fn switch_vault_impl(state: &AppState, id: String) -> Result<VaultStatusDto, IpcError> {
    let uuid = parse_uuid(&id)?;
    let root = state
        .vaults_root()
        .ok_or_else(|| IpcError::Persistence("multi-vault is not configured".to_owned()))?
        .to_path_buf();
    let mut controller = state.lock_controller()?;
    let mut registry = state.lock_registry()?;
    let path = registry
        .vaults
        .iter()
        .find(|v| v.id == uuid)
        .map(|v| root.join(&v.path))
        .ok_or_else(|| IpcError::Validation(format!("no vault with id {id}")))?;
    controller.switch_to(path)?;
    registry.active = Some(uuid);
    registry
        .save(&root)
        .map_err(|e| IpcError::Persistence(format!("saving vault registry: {e}")))?;
    vault_status_dto(&controller)
}

#[tauri::command]
#[specta::specta]
pub fn switch_vault(
    state: tauri::State<'_, AppState>,
    id: String,
) -> Result<VaultStatusDto, IpcError> {
    switch_vault_impl(state.inner(), id)
}

/// Rename a registered vault (personal-cfo-j0cg.6) and return the updated list. Touches only the
/// plaintext registry — no vault need be unlocked.
pub fn rename_vault_impl(
    state: &AppState,
    id: String,
    name: String,
) -> Result<VaultListDto, IpcError> {
    let uuid = parse_uuid(&id)?;
    let name = name.trim().to_owned();
    if name.is_empty() {
        return Err(IpcError::Validation("a vault needs a name".to_owned()));
    }
    let root = state
        .vaults_root()
        .ok_or_else(|| IpcError::Persistence("multi-vault is not configured".to_owned()))?
        .to_path_buf();
    let mut registry = state.lock_registry()?;
    let entry = registry
        .vaults
        .iter_mut()
        .find(|v| v.id == uuid)
        .ok_or_else(|| IpcError::Validation(format!("no vault with id {id}")))?;
    entry.name = name;
    registry
        .save(&root)
        .map_err(|e| IpcError::Persistence(format!("saving vault registry: {e}")))?;
    let vaults = registry
        .vaults
        .iter()
        .map(|v| VaultSummaryDto {
            id: v.id.to_string(),
            name: v.name.clone(),
            is_active: registry.active == Some(v.id),
            created_at: v.created_at.clone(),
        })
        .collect();
    Ok(VaultListDto {
        vaults,
        restore_recovery_status: restore_recovery_status(state, &registry),
    })
}

#[tauri::command]
#[specta::specta]
pub fn rename_vault(
    state: tauri::State<'_, AppState>,
    id: String,
    name: String,
) -> Result<VaultListDto, IpcError> {
    rename_vault_impl(state.inner(), id, name)
}

/// Run the vault health check (personal-cfo-n9w): per-check coherence + the overall
/// verdict. Requires an unlocked vault; failures drive the recovery wizard (5ivp).
pub fn vault_health_impl(state: &AppState) -> Result<VaultHealthDto, IpcError> {
    let guard = state.lock_controller()?;
    Ok(guard.health_check()?.into())
}

#[tauri::command]
#[specta::specta]
pub fn vault_health(state: tauri::State<'_, AppState>) -> Result<VaultHealthDto, IpcError> {
    vault_health_impl(state.inner())
}

/// Rebuild the materialized read models (transaction-display + commitments +
/// Money Inbox) from canonical tables — the recovery wizard's repair for
/// read-model drift (personal-cfo-5ivp). Deterministic and non-destructive
/// (canonical data is the source of truth). Returns the total number of rows
/// re-projected.
pub fn rebuild_read_models_impl(state: &AppState) -> Result<u32, IpcError> {
    with_kernel(state, |kernel| {
        let transaction_rows = kernel.rebuild_transaction_display()?;
        let commitment_rows = kernel.rebuild_commitments()?;
        let inbox_rows = kernel.rebuild_money_inbox()?;
        Ok(u32::try_from(transaction_rows + commitment_rows + inbox_rows).unwrap_or(u32::MAX))
    })
}

#[tauri::command]
#[specta::specta]
pub fn rebuild_read_models(state: tauri::State<'_, AppState>) -> Result<u32, IpcError> {
    rebuild_read_models_impl(state.inner())
}

// ---- backup / restore (personal-cfo-ef3 / -au3 / -dvxm) ---------------------

/// Export an encrypted backup of the unlocked vault to `out_path` (a path the
/// user picked via the native Save dialog). The backup's `created_at` and
/// `backup_id` are stamped here; the password is scrubbed on return.
/// Escape one CSV field per RFC 4180: quote it when it carries a comma, quote,
/// or newline, doubling embedded quotes. Everything else passes through bare.
fn csv_field(raw: &str) -> String {
    if raw.contains(',') || raw.contains('"') || raw.contains('\n') || raw.contains('\r') {
        format!("\"{}\"", raw.replace('"', "\"\""))
    } else {
        raw.to_owned()
    }
}

/// Signed decimal for a money amount honoring the currency's exponent
/// (e.g. -1234 cents → "-12.34").
fn csv_amount(amount: finance_kernel::Money) -> String {
    let exponent = u32::from(amount.currency_exponent());
    let scale = 10_i64.pow(exponent);
    let minor = amount.minor_units();
    let sign = if minor < 0 { "-" } else { "" };
    let magnitude = minor.unsigned_abs();
    let scale_u = scale as u64;
    format!(
        "{sign}{}.{:0width$}",
        magnitude / scale_u,
        magnitude % scale_u,
        width = exponent as usize
    )
}

/// Export every transaction as plaintext CSV to `out_path` (personal-cfo-hbd8,
/// Launch AC#4 portability). Chronological (oldest first), deterministic ordering,
/// category/tag ids resolved to display names. This is a deliberate PLAINTEXT
/// export — the user chose the destination via the native save dialog; the command
/// sits in the destructive/exfiltration ACL capability (3fdd.6).
pub fn export_transactions_csv_impl(state: &AppState, out_path: String) -> Result<u32, IpcError> {
    with_kernel(state, |kernel| {
        let page = kernel.transaction_page(&finance_kernel::TransactionPageQuery {
            sort: finance_kernel::TransactionSortOrder::OldestFirst,
            limit: u32::MAX,
            ..Default::default()
        })?;
        let categories: std::collections::HashMap<String, String> = kernel
            .category_views()?
            .into_iter()
            .map(|c| (c.id.to_string(), c.name))
            .collect();
        let tags: std::collections::HashMap<String, String> = kernel
            .tag_views()?
            .into_iter()
            .map(|t| (t.id.to_string(), t.name))
            .collect();

        let mut csv =
            String::from("date,account,amount,currency,category,merchant,memo,tags,note\n");
        let count = u32::try_from(page.rows.len()).unwrap_or(u32::MAX);
        for row in page.rows {
            let date = row.occurred_at.format("%Y-%m-%d").to_string();
            let category = row
                .category_id
                .map(|id| id.to_string())
                .and_then(|id| categories.get(&id).cloned())
                .unwrap_or_default();
            let tag_names = row
                .tag_ids
                .iter()
                .filter_map(|id| tags.get(&id.to_string()).cloned())
                .collect::<Vec<_>>()
                .join("; ");
            let fields = [
                date,
                row.account_name,
                csv_amount(row.amount),
                row.amount.currency().code().to_owned(),
                category,
                row.counterparty.unwrap_or_default(),
                row.memo.unwrap_or_default(),
                tag_names,
                row.note.unwrap_or_default(),
            ];
            let line = fields
                .iter()
                .map(|f| csv_field(f))
                .collect::<Vec<_>>()
                .join(",");
            csv.push_str(&line);
            csv.push('\n');
        }
        std::fs::write(&out_path, csv)
            .map_err(|e| IpcError::Persistence(format!("writing the CSV export: {e}")))?;
        Ok(count)
    })
}

#[tauri::command]
#[specta::specta]
pub fn export_transactions_csv(
    state: tauri::State<'_, AppState>,
    out_path: String,
) -> Result<u32, IpcError> {
    export_transactions_csv_impl(state.inner(), out_path)
}

// ---- local diagnostics (personal-cfo-lyd) -------------------------------------
//
// The capture lives on the unlocked kernel's session (`Kernel::diagnostics`), so
// vault lock / switch / exit drop it and any pending preview by construction.
// The only way out is: preview (an immutable redacted snapshot) → the user picks
// a file in the native Save dialog → save writes exactly those bytes. No
// background export, no upload, no unredacted mode (ADR 0066-A §5,
// docs/security/logging-policy.md §6–§8).

fn diagnostics_header(created_on: &str) -> observability::diagnostics::BundleHeader {
    observability::diagnostics::BundleHeader {
        build_version: env!("CARGO_PKG_VERSION").to_owned(),
        build_channel: crate::update::BUILD_CHANNEL.to_owned(),
        platform: std::env::consts::OS.to_owned(),
        created_on: created_on.to_owned(),
    }
}

const DIAGNOSTICS_UNAVAILABLE: &str = "Diagnostics couldn't be prepared. Nothing was saved.";

pub fn diagnostics_preview_impl(state: &AppState) -> Result<DiagnosticsPreviewDto, IpcError> {
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    with_kernel(state, |kernel| {
        let snapshot = kernel
            .diagnostics()
            .preview(&diagnostics_header(&today))
            .map_err(|_| IpcError::Validation(DIAGNOSTICS_UNAVAILABLE.to_owned()))?;
        let bundle = observability::diagnostics::parse_bundle(snapshot.bytes())
            .map_err(|_| IpcError::Validation(DIAGNOSTICS_UNAVAILABLE.to_owned()))?;
        let clamp = |n: u64| u32::try_from(n).unwrap_or(u32::MAX);
        Ok(DiagnosticsPreviewDto {
            snapshot_id: u32::try_from(snapshot.id()).unwrap_or(u32::MAX),
            text: snapshot.text().to_owned(),
            records: bundle.records_retained,
            dropped: clamp(bundle.dropped_by_capacity.values().sum()),
            rejected: clamp(bundle.rejected_at_admission),
            suggested_file_name: format!("dohflow-diagnostics-{today}.json"),
        })
    })
}

#[tauri::command]
#[specta::specta]
pub fn diagnostics_preview(
    state: tauri::State<'_, AppState>,
) -> Result<DiagnosticsPreviewDto, IpcError> {
    diagnostics_preview_impl(state.inner())
}

/// The fixed result for an OS write failure — never the error's text or path.
fn diagnostics_write_failure(error: &std::io::Error) -> DiagnosticsSaveResult {
    // ENOSPC is 28 on macOS and Linux; ERROR_HANDLE_DISK_FULL (39) and
    // ERROR_DISK_FULL (112) on Windows. `ErrorKind::StorageFull` is newer than
    // the crate's MSRV.
    let disk_full: &[i32] = if cfg!(windows) { &[39, 112] } else { &[28] };
    if error
        .raw_os_error()
        .is_some_and(|code| disk_full.contains(&code))
    {
        DiagnosticsSaveResult::DiskFull
    } else if error.kind() == std::io::ErrorKind::PermissionDenied {
        DiagnosticsSaveResult::PermissionDenied
    } else {
        DiagnosticsSaveResult::Failed
    }
}

/// Where a diagnostics save may write, or `None` (personal-cfo-lyd review F1).
///
/// Only an absolute `.json` file, in a folder that exists, that is **not** inside
/// an app-owned directory: the app-data root (the vault registry `vaults.json`,
/// managed vaults, settings) or the active vault's own folder. The parent is
/// canonicalized, so `..` segments and symlinked folders are resolved before the
/// check; an existing target must be a plain file, not a symlink (which
/// `fs::write` would follow) or a directory. The returned path is the resolved
/// one, so what is checked is what is written.
fn diagnostics_destination(state: &AppState, out_path: &str) -> Option<std::path::PathBuf> {
    let path = std::path::Path::new(out_path);
    if !path.is_absolute() || path.extension().and_then(|e| e.to_str()) != Some("json") {
        return None;
    }
    let parent = std::fs::canonicalize(path.parent()?).ok()?;
    if !parent.is_dir() {
        return None;
    }
    let target = parent.join(path.file_name()?);
    if let Ok(meta) = std::fs::symlink_metadata(&target) {
        if !meta.file_type().is_file() {
            return None;
        }
    }
    let mut protected: Vec<std::path::PathBuf> = Vec::new();
    if let Some(root) = state.vaults_root() {
        protected.push(root.to_path_buf());
    }
    if let Ok(controller) = state.lock_controller() {
        if let Some(folder) = controller.path().parent() {
            protected.push(folder.to_path_buf());
        }
    }
    let inside_app_data = protected
        .iter()
        .filter_map(|dir| std::fs::canonicalize(dir).ok())
        .any(|dir| target.starts_with(&dir));
    (!inside_app_data).then_some(target)
}

#[cfg(test)]
mod diagnostics_write_failure_tests {
    use super::{diagnostics_write_failure, DiagnosticsSaveResult};

    #[test]
    fn os_write_failures_map_to_fixed_results() {
        assert_eq!(
            diagnostics_write_failure(&std::io::Error::from_raw_os_error(28)),
            DiagnosticsSaveResult::DiskFull
        );
        assert_eq!(
            diagnostics_write_failure(&std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
            DiagnosticsSaveResult::PermissionDenied
        );
        assert_eq!(
            diagnostics_write_failure(&std::io::Error::other("/Users/jane/secret path")),
            DiagnosticsSaveResult::Failed
        );
    }
}

pub fn diagnostics_save_impl(
    state: &AppState,
    snapshot_id: u32,
    out_path: String,
) -> Result<DiagnosticsSaveResult, IpcError> {
    let started_at = std::time::Instant::now();
    // The boundary span records the command and outcome only — never the path.
    let span = tracing::info_span!(
        "tauri_command",
        command_id = %Uuid::now_v7(),
        correlation_id = %Uuid::now_v7(),
        causation_id = "none",
        actor_type = "user",
        actor_id = "local-user",
        command = "diagnostics_save",
        duration_ms = tracing::field::Empty,
        outcome = tracing::field::Empty,
    );
    let _entered = span.enter();
    // Resolved BEFORE `with_kernel`: it reads the controller's vault path, and the
    // controller mutex is not reentrant.
    let destination = diagnostics_destination(state, &out_path);
    let result = with_kernel(state, |kernel| {
        let diagnostics = kernel.diagnostics();
        let Some(snapshot) = diagnostics.pending(u64::from(snapshot_id)) else {
            return Ok(DiagnosticsSaveResult::PreviewExpired);
        };
        let Some(target) = destination else {
            return Ok(DiagnosticsSaveResult::InvalidDestination);
        };
        match std::fs::write(&target, snapshot.bytes()) {
            Ok(()) => {
                diagnostics.discard(u64::from(snapshot_id));
                Ok(DiagnosticsSaveResult::Saved)
            }
            Err(error) => Ok(diagnostics_write_failure(&error)),
        }
    });
    let duration_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    let outcome = match &result {
        Ok(DiagnosticsSaveResult::Saved) => "success",
        Ok(_) => "not_saved",
        Err(error) => ipc_error_code(error),
    };
    span.record("duration_ms", duration_ms);
    span.record("outcome", outcome);
    result
}

#[tauri::command]
#[specta::specta]
pub fn diagnostics_save(
    state: tauri::State<'_, AppState>,
    snapshot_id: u32,
    out_path: String,
) -> Result<DiagnosticsSaveResult, IpcError> {
    diagnostics_save_impl(state.inner(), snapshot_id, out_path)
}

pub fn diagnostics_discard_impl(state: &AppState, snapshot_id: u32) -> Result<(), IpcError> {
    with_kernel(state, |kernel| {
        kernel.diagnostics().discard(u64::from(snapshot_id));
        Ok(())
    })
}

#[tauri::command]
#[specta::specta]
pub fn diagnostics_discard(
    state: tauri::State<'_, AppState>,
    snapshot_id: u32,
) -> Result<(), IpcError> {
    diagnostics_discard_impl(state.inner(), snapshot_id)
}

pub fn export_backup_impl(state: &AppState, out_path: String) -> Result<(), IpcError> {
    let started_at = std::time::Instant::now();
    // Keep the IPC trace useful without recording the chosen path or any key
    // material. The unlocked kernel owns the only DEK copy used for export.
    let span = tracing::info_span!(
        "tauri_command",
        command_id = %Uuid::now_v7(),
        correlation_id = %Uuid::now_v7(),
        causation_id = "none",
        actor_type = "user",
        actor_id = "local-user",
        command = "export_backup",
        duration_ms = tracing::field::Empty,
        outcome = tracing::field::Empty,
    );
    let _entered = span.enter();
    let result = with_kernel(state, |kernel| {
        kernel.export_manual_backup(std::path::Path::new(&out_path), env!("CARGO_PKG_VERSION"))?;
        Ok(())
    });
    let duration_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    let outcome = match &result {
        Ok(()) => "success",
        Err(error) => ipc_error_code(error),
    };
    span.record("duration_ms", duration_ms);
    span.record("outcome", outcome);
    tracing::info!(duration_ms, outcome, "backup export completed");
    result
}

#[tauri::command]
#[specta::specta]
pub fn export_backup(state: tauri::State<'_, AppState>, out_path: String) -> Result<(), IpcError> {
    export_backup_impl(state.inner(), out_path)
}

/// Read the active vault's local scheduled-backup settings.
pub fn backup_schedule_settings_impl(
    state: &AppState,
) -> Result<BackupScheduleSettingsDto, IpcError> {
    with_kernel(state, |kernel| {
        Ok(kernel.backup_schedule_settings()?.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn backup_schedule_settings(
    state: tauri::State<'_, AppState>,
) -> Result<BackupScheduleSettingsDto, IpcError> {
    backup_schedule_settings_impl(state.inner())
}

/// Read backup receipts belonging to the active vault only.
pub fn backup_history_impl(state: &AppState) -> Result<Vec<BackupHistoryEntryDto>, IpcError> {
    with_kernel(state, |kernel| {
        Ok(kernel
            .backup_history()?
            .into_iter()
            .map(Into::into)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn backup_history(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<BackupHistoryEntryDto>, IpcError> {
    backup_history_impl(state.inner())
}

/// Save this vault's local schedule and destination.
pub fn configure_backup_impl(
    state: &AppState,
    cadence: BackupCadenceDto,
    destination: Option<String>,
) -> Result<BackupScheduleSettingsDto, IpcError> {
    with_kernel(state, |kernel| {
        Ok(kernel
            .configure_backup_schedule(
                cadence.into(),
                destination.as_deref().map(std::path::Path::new),
            )?
            .into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn configure_backup(
    state: tauri::State<'_, AppState>,
    cadence: BackupCadenceDto,
    destination: Option<String>,
) -> Result<BackupScheduleSettingsDto, IpcError> {
    configure_backup_impl(state.inner(), cadence, destination)
}

/// Create and verify an immediate backup in the configured folder.
pub fn run_backup_now_impl(state: &AppState) -> Result<BackupHistoryEntryDto, IpcError> {
    with_kernel(state, |kernel| {
        Ok(kernel.run_backup_now(env!("CARGO_PKG_VERSION"))?.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn run_backup_now(
    state: tauri::State<'_, AppState>,
) -> Result<BackupHistoryEntryDto, IpcError> {
    run_backup_now_impl(state.inner())
}

/// Restore an encrypted backup from `package_path` into a fresh vault, leaving it
/// unlocked. Valid only when no vault exists yet (the fresh-clone case); the
/// engine refuses to clobber an existing vault.
pub fn restore_backup_impl(
    state: &AppState,
    package_path: String,
    password: String,
) -> Result<VaultStatusDto, IpcError> {
    let password = Zeroizing::new(password);
    let mut guard = state.lock_controller()?;
    guard.restore(std::path::Path::new(&package_path), password.as_bytes())?;
    vault_status_dto(&guard)
}

#[tauri::command]
#[specta::specta]
pub fn restore_backup(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    host: tauri::State<'_, crate::HostOptions>,
    package_path: String,
    password: String,
) -> Result<VaultStatusDto, IpcError> {
    let outcome = restore_backup_impl(state.inner(), package_path, password);
    call_if_unlocked(host.on_unlocked, &app, &outcome, || {
        active_vault_id(state.inner())
    });
    outcome
}

/// Return to the previously selected vault before removing a failed attempt's files. A failed
/// return or cleanup is surfaced: the attempt remains unregistered and diagnosable, never
/// mistaken for a completed restore.
fn rollback_new_vault_restore(
    controller: &mut VaultController,
    previous_path: std::path::PathBuf,
    slot: &std::path::Path,
    id: Uuid,
) -> Result<(), IpcError> {
    controller.switch_to(previous_path).map_err(|error| {
        IpcError::Persistence(format!(
            "returning to the previous vault after restore: {error}"
        ))
    })?;
    VaultRegistry::cleanup_restore_attempt(slot, id).map_err(|error| {
        tracing::warn!(error = %error, "failed restore left an unregistered slot");
        IpcError::Persistence(
            "restore failed and its temporary vault could not be removed; the original vault is unchanged"
                .to_owned(),
        )
    })
}

/// Restore into a fresh app-managed vault from a locked registered vault or a recovery screen
/// (personal-cfo-g3m.3, ADR 0024/0042). The original files and any registry entry are never used
/// as the restore destination. The controller and registry locks serialize the full operation with
/// switch/create/delete commands; the registry commit is the success boundary.
pub fn restore_backup_as_new_vault_impl(
    state: &AppState,
    package_path: String,
    password: String,
    name: String,
) -> Result<VaultStatusDto, IpcError> {
    restore_backup_as_new_vault_with_id(state, package_path, password, name, Uuid::now_v7())
}

fn restore_backup_as_new_vault_with_id(
    state: &AppState,
    package_path: String,
    password: String,
    name: String,
    id: Uuid,
) -> Result<VaultStatusDto, IpcError> {
    let name = name.trim().to_owned();
    if name.is_empty() {
        return Err(IpcError::Validation("a vault needs a name".to_owned()));
    }
    let password = Zeroizing::new(password);
    let root = state
        .vaults_root()
        .ok_or_else(|| IpcError::Persistence("multi-vault is not configured".to_owned()))?
        .to_path_buf();
    let mut controller = state.lock_controller()?;
    let mut registry = state.lock_registry()?;
    let previous_path = controller.path().to_path_buf();
    let registered_path = registry.active_path(&root);
    let allowed = match controller.state() {
        VaultState::Locked => registered_path.as_deref() == Some(previous_path.as_path()),
        // A legacy envelope-only vault can be corrupt before it was ever registered. The
        // recovery screen still offers restore; keep those original bytes untouched and add
        // only the verified restored vault to the registry on success.
        VaultState::CorruptNeedsRecovery => registered_path
            .as_deref()
            .is_none_or(|path| path == previous_path.as_path()),
        _ => false,
    };
    if !allowed {
        return Err(IpcError::Validation(
            "restore as a new vault is available from a locked vault or recovery screen".to_owned(),
        ));
    }
    if registry.vaults.iter().any(|vault| vault.id == id) {
        return Err(IpcError::Validation(
            "a vault already uses the proposed local slot id".to_owned(),
        ));
    }

    let slot = VaultRegistry::reserve_restore_slot(&root, id)
        .map_err(|error| IpcError::Persistence(format!("reserving a new vault: {error}")))?;
    // A crash at any later point leaves this marker (and an unregistered UUID slot) for the
    // startup picker/recovery screen to report. Failed cleanup never touches another vault.
    VaultRegistry::mark_restore_attempt(&slot, id).map_err(|error| {
        IpcError::Persistence(format!("marking the new vault restore attempt: {error}"))
    })?;
    let relative_path = std::path::Path::new("vaults")
        .join(id.to_string())
        .join("vault.db");
    let database_path = root.join(&relative_path);
    if let Err(error) = controller.switch_to(database_path) {
        rollback_new_vault_restore(&mut controller, previous_path, &slot, id)?;
        return Err(error.into());
    }
    if let Err(error) = controller.restore(std::path::Path::new(&package_path), password.as_bytes())
    {
        rollback_new_vault_restore(&mut controller, previous_path, &slot, id)?;
        return Err(error.into());
    }
    let status = match vault_status_dto(&controller) {
        Ok(status) => status,
        Err(error) => {
            rollback_new_vault_restore(&mut controller, previous_path, &slot, id)?;
            return Err(error);
        }
    };

    let previous_registry = registry.clone();
    registry.vaults.push(VaultEntry {
        id,
        name,
        path: relative_path,
        created_at: chrono::Utc::now().to_rfc3339(),
    });
    registry.active = Some(id);
    if let Err(error) = registry.save(&root) {
        *registry = previous_registry;
        rollback_new_vault_restore(&mut controller, previous_path, &slot, id)?;
        return Err(IpcError::Persistence(format!(
            "saving vault registry: {error}"
        )));
    }
    // The commit already succeeded; a stale marker in this registered slot is harmless and is
    // ignored by the interrupted-attempt scanner. Do not report a false restore failure here.
    if let Err(error) = VaultRegistry::clear_restore_marker(&slot) {
        tracing::warn!(error = %error, "could not clear completed restore marker");
    }
    Ok(status)
}

#[cfg(test)]
mod restore_collision_tests {
    use super::{create_vault_named_impl, lock_vault_impl, restore_backup_as_new_vault_with_id};
    use crate::state::AppState;
    use crate::vault_registry::VaultRegistry;
    use finance_kernel::{VaultController, VaultState};
    use std::fs;
    use tempfile::TempDir;
    use uuid::Uuid;

    #[test]
    fn occupied_uuid_slot_is_never_reused_or_cleaned() {
        let dir = TempDir::new().unwrap();
        let state = AppState::with_registry(
            VaultController::open(dir.path().join("vault.db")),
            VaultRegistry::default(),
            dir.path().to_path_buf(),
        );
        create_vault_named_impl(
            &state,
            "Original".to_owned(),
            "synthetic password".to_owned(),
        )
        .unwrap();
        lock_vault_impl(&state).unwrap();
        let original_id = state.lock_registry().unwrap().active;
        let id = Uuid::now_v7();
        let occupied = dir.path().join("vaults").join(id.to_string());
        fs::create_dir(&occupied).unwrap();
        fs::write(occupied.join("sentinel"), b"existing data").unwrap();

        assert!(restore_backup_as_new_vault_with_id(
            &state,
            "unused.pcfobk".to_owned(),
            "synthetic password".to_owned(),
            "Restored".to_owned(),
            id,
        )
        .is_err());
        assert_eq!(
            fs::read(occupied.join("sentinel")).unwrap(),
            b"existing data"
        );
        assert_eq!(state.lock_registry().unwrap().active, original_id);
        assert_eq!(state.lock_controller().unwrap().state(), VaultState::Locked);
    }
}

#[tauri::command]
#[specta::specta]
pub fn restore_backup_as_new_vault(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    host: tauri::State<'_, crate::HostOptions>,
    package_path: String,
    password: String,
    name: String,
) -> Result<VaultStatusDto, IpcError> {
    let outcome = restore_backup_as_new_vault_impl(state.inner(), package_path, password, name);
    call_if_unlocked(host.on_unlocked, &app, &outcome, || {
        active_vault_id(state.inner())
    });
    outcome
}

// ---- create_account --------------------------------------------------------

/// Create an account (optionally with an opening balance).
pub fn create_account_impl(
    state: &AppState,
    input: CreateAccountInput,
) -> Result<CreateAccountResult, IpcError> {
    with_kernel(state, |kernel| create_account_in(kernel, &input))
}

/// The body of [`create_account_impl`], for callers already holding the kernel
/// (the controller mutex is not reentrant).
fn create_account_in(
    kernel: &Kernel,
    input: &CreateAccountInput,
) -> Result<CreateAccountResult, IpcError> {
    let account = input.to_account()?;
    let account_id = account.id();

    let command = match input.opening_balance.as_ref() {
        Some(opening) => {
            let money: Money = opening.to_money()?;
            CreateAccount::with_opening_balance(account, money)
        }
        None => CreateAccount::new(account),
    };

    let outcome = kernel.dispatch(CommandEnvelope::new(
        user_meta(&input.idempotency_key),
        command,
    ))?;
    Ok(CreateAccountResult {
        account_id: account_id.to_string(),
        mutation: outcome.into(),
    })
}

#[tauri::command]
#[specta::specta]
pub fn create_account(
    state: tauri::State<'_, AppState>,
    input: CreateAccountInput,
) -> Result<CreateAccountResult, IpcError> {
    create_account_impl(state.inner(), input)
}

// ---- record_transaction ----------------------------------------------------

/// Record a manual transaction (a signed money movement against an account). Returns
/// the id the transaction was stored under (personal-cfo-4d8.24.2.1) so the caller can
/// attach category/tags/notes to it inline.
///
/// The id is a deterministic function of the effective idempotency key, so it is the
/// *real* persisted id even on an idempotent replay: a retry (same key) is de-duplicated
/// to the original op and re-derives the same id the first call stored the row under —
/// never a phantom id. (`Outcome::Replayed` carries only the op sequence, so a
/// non-deterministic id could not be recovered on replay.)
pub fn record_transaction_impl(
    state: &AppState,
    input: RecordTransactionInput,
) -> Result<RecordTransactionResult, IpcError> {
    let key = resolve_idempotency_key(&input.idempotency_key);
    let transaction_id = TransactionId::from_uuid(Uuid::new_v5(
        &RECORD_TRANSACTION_ID_NAMESPACE,
        key.as_bytes(),
    ));
    with_kernel(state, |kernel| {
        let command = input.to_command(transaction_id)?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta_with_key(key.clone()),
            command,
        ))?;
        Ok(RecordTransactionResult {
            transaction_id: transaction_id.as_uuid().to_string(),
            result: outcome.into(),
        })
    })
}

#[tauri::command]
#[specta::specta]
pub fn record_transaction(
    state: tauri::State<'_, AppState>,
    input: RecordTransactionInput,
) -> Result<RecordTransactionResult, IpcError> {
    record_transaction_impl(state.inner(), input)
}

/// Record a one-off transfer between two of the user's accounts (personal-cfo-npoe).
pub fn record_transfer_impl(
    state: &AppState,
    input: RecordTransferInput,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let command = input.to_command()?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&input.idempotency_key),
            command,
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn record_transfer(
    state: tauri::State<'_, AppState>,
    input: RecordTransferInput,
) -> Result<MutationResult, IpcError> {
    record_transfer_impl(state.inner(), input)
}

// ---- ingestion staging (personal-cfo-3bb, ADR 0008) ------------------------

/// Open an ingestion source batch. The batch id is minted here and returned so
/// the importer can attach records to it. Importers stage through this surface
/// and never write the ledger directly.
pub fn create_source_batch_impl(
    state: &AppState,
    input: CreateSourceBatchInput,
) -> Result<CreateSourceBatchResult, IpcError> {
    with_kernel(state, |kernel| {
        let id = SourceBatchId::new();
        let command = CreateSourceBatch::new(
            id,
            input.source_type,
            input.source_name,
            input.file_fingerprint,
            input.parser_version,
        );
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&input.idempotency_key),
            command,
        ))?;
        Ok(CreateSourceBatchResult {
            source_batch_id: id.to_string(),
            mutation: outcome.into(),
        })
    })
}

#[tauri::command]
#[specta::specta]
pub fn create_source_batch(
    state: tauri::State<'_, AppState>,
    input: CreateSourceBatchInput,
) -> Result<CreateSourceBatchResult, IpcError> {
    create_source_batch_impl(state.inner(), input)
}

/// Attach a parsed source record to a batch. Idempotent on `(batch, source_hash)`
/// — re-attaching the same content adds no new record (shred-after-parse keeps
/// the hash + normalized fields, never the raw bytes).
pub fn attach_source_record_impl(
    state: &AppState,
    input: AttachSourceRecordInput,
) -> Result<AttachSourceRecordResult, IpcError> {
    with_kernel(state, |kernel| {
        let batch_id = parse_source_batch_id(&input.source_batch_id)?;
        let id = SourceRecordId::new();
        let command = AttachSourceRecord::new(
            id,
            batch_id,
            input.external_id,
            input.source_hash,
            input.normalized_json,
            input.parse_confidence_bps,
        );
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&input.idempotency_key),
            command,
        ))?;
        Ok(AttachSourceRecordResult {
            source_record_id: id.to_string(),
            mutation: outcome.into(),
        })
    })
}

#[tauri::command]
#[specta::specta]
pub fn attach_source_record(
    state: tauri::State<'_, AppState>,
    input: AttachSourceRecordInput,
) -> Result<AttachSourceRecordResult, IpcError> {
    attach_source_record_impl(state.inner(), input)
}

/// Advance a source batch's lifecycle status + progress counts (ADR 0008).
pub fn update_batch_state_impl(
    state: &AppState,
    input: UpdateBatchStateInput,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let batch_id = parse_source_batch_id(&input.source_batch_id)?;
        let command = UpdateBatchState::new(
            batch_id,
            input.status,
            input.staged_count,
            input.committed_count,
            input.skipped_count,
        );
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&input.idempotency_key),
            command,
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn update_batch_state(
    state: tauri::State<'_, AppState>,
    input: UpdateBatchStateInput,
) -> Result<MutationResult, IpcError> {
    update_batch_state_impl(state.inner(), input)
}

/// Where `import_batch` sends a file's rows (personal-cfo-tulv).
enum ImportTarget {
    Single(AccountId),
    Routed(std::collections::BTreeMap<String, uuid::Uuid>),
}

/// Import a file through the ingestion pipeline (personal-cfo-cu8): resolve the
/// importer plugin (by `plugin_id`, else auto-detect from the bytes), parse it in
/// the bounded host, then stage + dedupe + commit the clean rows into
/// `target_account`. Returns the batch outcome. The raw bytes are never persisted
/// unencrypted (ADR 0014 shred-after-parse).
pub fn import_batch_impl(
    state: &AppState,
    input: ImportBatchInput,
) -> Result<BatchResultDto, IpcError> {
    with_kernel(state, |kernel| {
        let target = match (&input.target_account_id, &input.account_map) {
            (Some(id), None) => ImportTarget::Single(parse_account_id(id)?),
            (None, Some(entries)) => {
                let mut map = std::collections::BTreeMap::new();
                for entry in entries {
                    if let Some(id) = &entry.account_id {
                        map.insert(
                            entry.source_account.clone(),
                            parse_account_id(id)?.as_uuid(),
                        );
                    }
                }
                ImportTarget::Routed(map)
            }
            _ => {
                return Err(IpcError::Validation(
                    "give exactly one of target_account_id and account_map".to_owned(),
                ))
            }
        };
        let mut parser_input = ParserInput::new(input.data);
        if let Some(name) = input.filename {
            parser_input = parser_input.with_filename(name);
        }
        let default_currency = match input.default_currency.as_deref() {
            Some(code) => Some(parse_currency(code)?),
            None => None,
        };
        // A preset (personal-cfo-gvidg) is the BASE; the user's own
        // column_mapping/date_format/default_currency, when given, override
        // the matching field — the user can always correct a preset's guess.
        // No preset_id behaves exactly as before this field existed.
        let preset = match input.preset_id.as_deref() {
            Some(id) => Some(
                preset_by_id(id)
                    .ok_or_else(|| IpcError::Validation(format!("no source preset {id:?}")))?,
            ),
            None => None,
        };
        let preset_hints = preset.map(|p| p.hints());
        let hints = ParserHints {
            column_mapping: input
                .column_mapping
                .map(|m| m.into_mapping())
                .or_else(|| preset_hints.as_ref().and_then(|h| h.column_mapping.clone())),
            date_format: input
                .date_format
                .or_else(|| preset_hints.as_ref().and_then(|h| h.date_format.clone())),
            default_currency: default_currency
                .or_else(|| preset_hints.as_ref().and_then(|h| h.default_currency)),
            institution: preset_hints.as_ref().and_then(|h| h.institution.clone()),
        };
        // An explicit plugin wins; else the preset's own importer, when it
        // has one (personal-cfo-tulv); else auto-detect.
        let plugin_id = input
            .plugin_id
            .as_deref()
            .or_else(|| preset.and_then(|p| p.importer_id()));
        let plugin = match plugin_id {
            Some(id) => plugin_by_id(id)
                .ok_or_else(|| IpcError::Validation(format!("no importer plugin {id:?}")))?,
            None => detect_best(&parser_input).ok_or_else(|| {
                IpcError::Validation("no importer recognized this file".to_owned())
            })?,
        };
        let limits = ParserLimits::default();
        let meta = user_meta(&input.idempotency_key);
        let result = match &target {
            ImportTarget::Single(account) => {
                kernel.ingest_batch(plugin, parser_input, &hints, *account, &limits, &meta)?
            }
            ImportTarget::Routed(map) => {
                kernel.ingest_batch_routed(plugin, parser_input, &hints, map, &limits, &meta)?
            }
        };
        Ok(BatchResultDto::from(result))
    })
}

#[tauri::command]
#[specta::specta]
pub fn import_batch(
    state: tauri::State<'_, AppState>,
    input: ImportBatchInput,
) -> Result<BatchResultDto, IpcError> {
    import_batch_impl(state.inner(), input)
}

/// The source column headers of a file, for the import column-mapping UI
/// (personal-cfo-4d8.24.1.2). Resolves the importer plugin (by `plugin_id`, else
/// auto-detect from the bytes) and returns its `preview_columns` — the exact header
/// strings a `column_mapping` is matched against. Empty for formats without mappable
/// columns (e.g. OFX) or when no importer recognizes the file. Nothing is persisted.
pub fn import_preview_columns_impl(
    state: &AppState,
    data: Vec<u8>,
    filename: Option<String>,
    plugin_id: Option<String>,
) -> Result<Vec<String>, IpcError> {
    with_kernel(state, |_kernel| {
        let mut parser_input = ParserInput::new(data);
        if let Some(name) = filename {
            parser_input = parser_input.with_filename(name);
        }
        let plugin = match plugin_id.as_deref() {
            Some(id) => plugin_by_id(id)
                .ok_or_else(|| IpcError::Validation(format!("no importer plugin {id:?}")))?,
            None => match detect_best(&parser_input) {
                Some(plugin) => plugin,
                None => return Ok(Vec::new()),
            },
        };
        Ok(plugin.preview_columns(&parser_input))
    })
}

#[tauri::command]
#[specta::specta]
pub fn import_preview_columns(
    state: tauri::State<'_, AppState>,
    data: Vec<u8>,
    filename: Option<String>,
    plugin_id: Option<String>,
) -> Result<Vec<String>, IpcError> {
    import_preview_columns_impl(state.inner(), data, filename, plugin_id)
}

/// The distinct source account labels in a file (personal-cfo-tulv), so the
/// import dialog can ask where each account's rows go before importing. Parses
/// the file in the bounded host with the same plugin and hints `import_batch`
/// would use for `preset_id` (an explicit `plugin_id` wins), then returns the
/// labels the parse saw — sorted, never the rows. Empty for a file with no
/// account column. Nothing is persisted.
pub fn import_preview_accounts_impl(
    state: &AppState,
    data: Vec<u8>,
    filename: Option<String>,
    plugin_id: Option<String>,
    preset_id: Option<String>,
    column_mapping: Option<ColumnMappingDto>,
) -> Result<Vec<String>, IpcError> {
    with_kernel(state, |_kernel| {
        let mut parser_input = ParserInput::new(data);
        if let Some(name) = filename {
            parser_input = parser_input.with_filename(name);
        }
        let preset = match preset_id.as_deref() {
            Some(id) => Some(
                preset_by_id(id)
                    .ok_or_else(|| IpcError::Validation(format!("no source preset {id:?}")))?,
            ),
            None => None,
        };
        let mut hints = preset.map(|p| p.hints()).unwrap_or_default();
        if let Some(mapping) = column_mapping {
            hints.column_mapping = Some(mapping.into_mapping());
        }
        let plugin = match plugin_id
            .as_deref()
            .or_else(|| preset.and_then(|p| p.importer_id()))
        {
            Some(id) => plugin_by_id(id)
                .ok_or_else(|| IpcError::Validation(format!("no importer plugin {id:?}")))?,
            None => match detect_best(&parser_input) {
                Some(plugin) => plugin,
                None => return Ok(Vec::new()),
            },
        };
        let (parsed, _report) = run_bounded(plugin, parser_input, hints, &ParserLimits::default());
        Ok(parsed
            .map(|batch| {
                batch
                    .accounts
                    .into_iter()
                    .filter_map(|account| account.external_id)
                    .collect()
            })
            .unwrap_or_default())
    })
}

#[tauri::command]
#[specta::specta]
pub fn import_preview_accounts(
    state: tauri::State<'_, AppState>,
    data: Vec<u8>,
    filename: Option<String>,
    plugin_id: Option<String>,
    preset_id: Option<String>,
    column_mapping: Option<ColumnMappingDto>,
) -> Result<Vec<String>, IpcError> {
    import_preview_accounts_impl(
        state.inner(),
        data,
        filename,
        plugin_id,
        preset_id,
        column_mapping,
    )
}

/// Every registered source-app preset (personal-cfo-gvidg), for the "Import
/// from <app>" picker. No vault access, no state needed — the registry is
/// compile-time and process-global — but takes `&AppState` for the same
/// reason every other `*_impl` does: a uniform signature integration tests
/// can call without constructing a `tauri::State`.
pub fn list_source_presets_impl(_state: &AppState) -> Vec<SourcePresetDto> {
    all_presets()
        .map(|preset| {
            let hints = preset.hints();
            SourcePresetDto {
                id: preset.id().to_owned(),
                display_name: preset.display_name().to_owned(),
                source_app_url: preset.source_app_url().to_owned(),
                column_mapping: ColumnMappingDto::from_mapping(
                    &hints.column_mapping.unwrap_or_default(),
                ),
                help_slug: preset.help_slug().to_owned(),
                help_published: preset.help_published(),
                importer_id: preset.importer_id().map(str::to_owned),
            }
        })
        .collect()
}

#[tauri::command]
#[specta::specta]
pub fn list_source_presets(state: tauri::State<'_, AppState>) -> Vec<SourcePresetDto> {
    list_source_presets_impl(state.inner())
}

// ---- attachments (ADR 0023) ------------------------------------------------

/// Attach a document (`data` = the raw file bytes) to a transaction: encrypt and
/// store it, then link it to the transaction. Returns the new attachment's
/// metadata. The plaintext bytes are encrypted in the worker and never written
/// outside the vault.
pub fn attach_document_impl(
    state: &AppState,
    transaction_id: String,
    filename: Option<String>,
    mime_type: Option<String>,
    data: Vec<u8>,
) -> Result<AttachmentDto, IpcError> {
    with_kernel(state, |kernel| {
        let txn = parse_transaction_id(&transaction_id)?;
        let meta = kernel.attach_document(txn, &data, mime_type.as_deref(), filename.as_deref())?;
        Ok(meta.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn attach_document(
    state: tauri::State<'_, AppState>,
    transaction_id: String,
    filename: Option<String>,
    mime_type: Option<String>,
    data: Vec<u8>,
) -> Result<AttachmentDto, IpcError> {
    attach_document_impl(state.inner(), transaction_id, filename, mime_type, data)
}

/// The documents attached to a transaction (metadata only — no bytes).
pub fn transaction_attachments_impl(
    state: &AppState,
    transaction_id: String,
) -> Result<Vec<AttachmentDto>, IpcError> {
    with_kernel(state, |kernel| {
        let txn = parse_transaction_id(&transaction_id)?;
        Ok(kernel
            .transaction_attachments(txn)?
            .into_iter()
            .map(AttachmentDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn transaction_attachments(
    state: tauri::State<'_, AppState>,
    transaction_id: String,
) -> Result<Vec<AttachmentDto>, IpcError> {
    transaction_attachments_impl(state.inner(), transaction_id)
}

/// The raw imported source fields behind a transaction (ADR 0045 §2): every column
/// the importer captured, resolved via the provenance link. `None` for a manually-
/// entered transaction (no import).
pub fn imported_transaction_fields_impl(
    state: &AppState,
    transaction_id: String,
) -> Result<Option<ImportedTransactionFieldsDto>, IpcError> {
    with_kernel(state, |kernel| {
        let txn = parse_transaction_id(&transaction_id)?;
        Ok(kernel
            .imported_transaction_fields(txn)?
            .map(ImportedTransactionFieldsDto::from))
    })
}

#[tauri::command]
#[specta::specta]
pub fn imported_transaction_fields(
    state: tauri::State<'_, AppState>,
    transaction_id: String,
) -> Result<Option<ImportedTransactionFieldsDto>, IpcError> {
    imported_transaction_fields_impl(state.inner(), transaction_id)
}

/// Detach a document from a transaction; removing the last link crypto-shreds
/// the attachment (ADR 0023).
pub fn remove_attachment_impl(
    state: &AppState,
    attachment_id: String,
    transaction_id: String,
) -> Result<(), IpcError> {
    with_kernel(state, |kernel| {
        let att = parse_attachment_id(&attachment_id)?;
        let txn = parse_transaction_id(&transaction_id)?;
        kernel.remove_attachment(att, txn)?;
        Ok(())
    })
}

#[tauri::command]
#[specta::specta]
pub fn remove_attachment(
    state: tauri::State<'_, AppState>,
    attachment_id: String,
    transaction_id: String,
) -> Result<(), IpcError> {
    remove_attachment_impl(state.inner(), attachment_id, transaction_id)
}

// ---- void_transaction ------------------------------------------------------

/// Delete a transaction by voiding it (personal-cfo-4d8.11, ADR 0007 §9): the kernel
/// posts a reversing entry and hides the original + reversal from every view, so
/// balances + forecast update while the ledger stays append-only. Idempotency-keyed.
pub fn void_transaction_impl(
    state: &AppState,
    transaction_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let txn = parse_transaction_id(&transaction_id)?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            VoidTransaction::new(txn),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn void_transaction(
    state: tauri::State<'_, AppState>,
    transaction_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    void_transaction_impl(state.inner(), transaction_id, idempotency_key)
}

// ---- mark_reviewed ---------------------------------------------------------

/// Mark a transaction reviewed or unreviewed (personal-cfo-4d8.7, ADR 0032 §2):
/// records the user's explicit override. Idempotency-keyed.
pub fn mark_reviewed_impl(
    state: &AppState,
    transaction_id: String,
    reviewed: bool,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let txn = parse_transaction_id(&transaction_id)?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            MarkReviewed::new(txn, reviewed),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn mark_reviewed(
    state: tauri::State<'_, AppState>,
    transaction_id: String,
    reviewed: bool,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    mark_reviewed_impl(state.inner(), transaction_id, reviewed, idempotency_key)
}

// ---- tags + notes (ADR 0033) -----------------------------------------------

/// Every tag, for the picker (personal-cfo-2ryf).
pub fn tag_list_impl(state: &AppState) -> Result<Vec<TagViewDto>, IpcError> {
    with_kernel(state, |kernel| {
        Ok(kernel
            .tag_views()?
            .into_iter()
            .map(TagViewDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn tag_list(state: tauri::State<'_, AppState>) -> Result<Vec<TagViewDto>, IpcError> {
    tag_list_impl(state.inner())
}

/// Create a user-defined tag (ADR 0033); the id is minted here and returned.
pub fn create_tag_impl(
    state: &AppState,
    name: String,
    color: Option<String>,
    idempotency_key: String,
) -> Result<CreateTagResult, IpcError> {
    with_kernel(state, |kernel| {
        let id = TagId::new();
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            CreateTag::new(id, name, color),
        ))?;
        Ok(CreateTagResult {
            tag_id: id.to_string(),
            mutation: outcome.into(),
        })
    })
}

#[tauri::command]
#[specta::specta]
pub fn create_tag(
    state: tauri::State<'_, AppState>,
    name: String,
    color: Option<String>,
    idempotency_key: String,
) -> Result<CreateTagResult, IpcError> {
    create_tag_impl(state.inner(), name, color, idempotency_key)
}

/// What a refused `set_tags` tells the person: someone else's edit landed between their read
/// and their write. Fixed text: the IPC layer shows it as it is.
const TAGS_CHANGED: &str =
    "These tags changed while you were adding the tag. Try adding the tag again.";

/// A tag set as a sorted list of ids, so two sets compare without caring about order.
fn tag_set(tags: &[TagId]) -> Vec<String> {
    let mut ids: Vec<String> = tags.iter().map(|t| t.as_uuid().to_string()).collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Replace a transaction's tag set (ADR 0033).
///
/// `expected_tag_ids` is the set the caller read and merged into (personal-cfo-5n4.10): when it
/// is given, the write is refused with a [`IpcError::Validation`] and nothing changes if the
/// transaction's tags are no longer that set, so a concurrent edit is never overwritten
/// silently. The read and the write happen under the controller lock every kernel access goes
/// through, so nothing slips between them. A write that would leave the tags exactly as they
/// already are is not refused, which also lets a retry of a write that landed come back as the
/// replay it is. `None` keeps the plain replace.
pub fn set_tags_impl(
    state: &AppState,
    transaction_id: String,
    tag_ids: Vec<String>,
    expected_tag_ids: Option<Vec<String>>,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let txn = parse_transaction_id(&transaction_id)?;
        let tags = tag_ids
            .iter()
            .map(|t| parse_tag_id(t))
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(expected) = expected_tag_ids {
            let expected = expected
                .iter()
                .map(|t| parse_tag_id(t))
                .collect::<Result<Vec<_>, _>>()?;
            // A transaction that is gone has no tags to compare; the write below says so.
            if let Some(row) = kernel.transactions_by_ids(&[txn])?.first() {
                let current = tag_set(&row.tag_ids);
                if current != tag_set(&expected) && current != tag_set(&tags) {
                    return Err(IpcError::Validation(TAGS_CHANGED.to_owned()));
                }
            }
        }
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            SetTags::new(txn, tags),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn set_tags(
    state: tauri::State<'_, AppState>,
    transaction_id: String,
    tag_ids: Vec<String>,
    expected_tag_ids: Option<Vec<String>>,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    set_tags_impl(
        state.inner(),
        transaction_id,
        tag_ids,
        expected_tag_ids,
        idempotency_key,
    )
}

/// Set or clear a transaction's free-text note (ADR 0033 §3).
pub fn set_note_impl(
    state: &AppState,
    transaction_id: String,
    note: Option<String>,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let txn = parse_transaction_id(&transaction_id)?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            SetNote::new(txn, note),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn set_note(
    state: tauri::State<'_, AppState>,
    transaction_id: String,
    note: Option<String>,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    set_note_impl(state.inner(), transaction_id, note, idempotency_key)
}

/// Replace a transaction's split set (ADR 0034, personal-cfo-e7i).
pub fn set_splits_impl(
    state: &AppState,
    transaction_id: String,
    lines: Vec<SplitLineInputDto>,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let txn = parse_transaction_id(&transaction_id)?;
        let parsed = lines
            .into_iter()
            .map(SplitLineInputDto::into_input)
            .collect::<Result<Vec<_>, _>>()?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            SetSplits::new(txn, parsed),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn set_splits(
    state: tauri::State<'_, AppState>,
    transaction_id: String,
    lines: Vec<SplitLineInputDto>,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    set_splits_impl(state.inner(), transaction_id, lines, idempotency_key)
}

/// A transaction's split lines, ordered (personal-cfo-kr9).
pub fn transaction_splits_impl(
    state: &AppState,
    transaction_id: String,
) -> Result<Vec<SplitLineDto>, IpcError> {
    with_kernel(state, |kernel| {
        let txn = parse_transaction_id(&transaction_id)?;
        Ok(kernel
            .transaction_splits(txn)?
            .into_iter()
            .map(SplitLineDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn transaction_splits(
    state: tauri::State<'_, AppState>,
    transaction_id: String,
) -> Result<Vec<SplitLineDto>, IpcError> {
    transaction_splits_impl(state.inner(), transaction_id)
}

/// The committed counterpart(s) a flagged staged transaction may duplicate (ADR 0032 §4,
/// personal-cfo-4d8.20) — backs the duplicate Review panel's "in your ledger" column.
pub fn duplicate_candidates_impl(
    state: &AppState,
    staged_transaction_id: String,
) -> Result<Vec<TransactionRowDto>, IpcError> {
    with_kernel(state, |kernel| {
        let staged = parse_staged_transaction_id(&staged_transaction_id)?;
        Ok(kernel
            .duplicate_candidates(staged)?
            .into_iter()
            .map(TransactionRowDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn duplicate_candidates(
    state: tauri::State<'_, AppState>,
    staged_transaction_id: String,
) -> Result<Vec<TransactionRowDto>, IpcError> {
    duplicate_candidates_impl(state.inner(), staged_transaction_id)
}

// ---- update_account --------------------------------------------------------

/// Rename an account.
pub fn update_account_impl(
    state: &AppState,
    input: UpdateAccountInput,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_account_id(&input.account_id)?;
        let command = UpdateAccount::new(id, input.name.clone());
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&input.idempotency_key),
            command,
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn update_account(
    state: tauri::State<'_, AppState>,
    input: UpdateAccountInput,
) -> Result<MutationResult, IpcError> {
    update_account_impl(state.inner(), input)
}

// ---- set_account_subtype ---------------------------------------------------

/// Set (or clear) an account's subtype (ADR 0028, personal-cfo-9dgg). A `None`
/// (or empty) `subtype` clears it; the kernel rejects a subtype that does not
/// belong to the account's cashflow role.
pub fn set_account_subtype_impl(
    state: &AppState,
    account_id: String,
    subtype: Option<String>,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_account_id(&account_id)?;
        let subtype = parse_subtype(subtype.as_deref())?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            SetAccountSubtype::new(id, subtype),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn set_account_subtype(
    state: tauri::State<'_, AppState>,
    account_id: String,
    subtype: Option<String>,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    set_account_subtype_impl(state.inner(), account_id, subtype, idempotency_key)
}

// ---- set_account_note (ADR 0044, personal-cfo-4d8.22.4) --------------------

/// Set (or clear, with `None`) an account's free-text note.
pub fn set_account_note_impl(
    state: &AppState,
    account_id: String,
    note: Option<String>,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_account_id(&account_id)?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            SetAccountNote::new(id, note),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn set_account_note(
    state: tauri::State<'_, AppState>,
    account_id: String,
    note: Option<String>,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    set_account_note_impl(state.inner(), account_id, note, idempotency_key)
}

// ---- set_account_link (ADR 0044 §5, personal-cfo-4d8.22.3) -----------------

/// Link a real asset to the liability that finances it, or clear it (`None` liability).
/// The worker validates the asset/liability roles.
pub fn set_account_link_impl(
    state: &AppState,
    asset_account_id: String,
    liability_account_id: Option<String>,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let asset_id = parse_account_id(&asset_account_id)?;
        let liability_id = match liability_account_id.as_deref() {
            Some(s) if !s.trim().is_empty() => Some(parse_account_id(s)?),
            _ => None,
        };
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            SetAccountLink::new(asset_id, liability_id),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn set_account_link(
    state: tauri::State<'_, AppState>,
    asset_account_id: String,
    liability_account_id: Option<String>,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    set_account_link_impl(
        state.inner(),
        asset_account_id,
        liability_account_id,
        idempotency_key,
    )
}

// ---- set_debt_terms / debt_terms (ADR 0035, personal-cfo-6wk.2) ------------

/// Upsert a liability account's debt terms (ADR 0035 §5). The kernel/worker reject a
/// non-liability target or a non-liquid paying source.
pub fn set_debt_terms_impl(
    state: &AppState,
    input: SetDebtTermsInput,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_account_id(&input.account_id)?;
        let terms = input.to_core()?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&input.idempotency_key),
            SetDebtTerms::new(id, terms),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn set_debt_terms(
    state: tauri::State<'_, AppState>,
    input: SetDebtTermsInput,
) -> Result<MutationResult, IpcError> {
    set_debt_terms_impl(state.inner(), input)
}

/// Record — or clear — a card statement's REAL balance for one cycle (feedback
/// 2026-07-03). The forecast prefers it over the estimate and carries forward from it.
pub fn set_card_statement_balance_impl(
    state: &AppState,
    input: SetCardStatementBalanceInput,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_account_id(&input.account_id)?;
        let cycle_close =
            chrono::NaiveDate::parse_from_str(input.cycle_close.trim(), "%Y-%m-%d")
                .map_err(|_| IpcError::Validation("cycle_close must be YYYY-MM-DD".to_owned()))?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&input.idempotency_key),
            SetCardStatementBalance::new(id, cycle_close, input.statement_balance_minor),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn set_card_statement_balance(
    state: tauri::State<'_, AppState>,
    input: SetCardStatementBalanceInput,
) -> Result<MutationResult, IpcError> {
    set_card_statement_balance_impl(state.inner(), input)
}

/// Read a liability account's debt terms (ADR 0035 §5), or `None` if unset.
pub fn debt_terms_impl(
    state: &AppState,
    account_id: String,
) -> Result<Option<DebtTermsDto>, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_account_id(&account_id)?;
        Ok(kernel.debt_terms(id)?.map(DebtTermsDto::from))
    })
}

#[tauri::command]
#[specta::specta]
pub fn debt_terms(
    state: tauri::State<'_, AppState>,
    account_id: String,
) -> Result<Option<DebtTermsDto>, IpcError> {
    debt_terms_impl(state.inner(), account_id)
}

/// Debt terms for every account that has them, optionally scoped to an account set
/// (personal-cfo-4d17).
///
/// The Debt page needs terms for every debt in scope at once; the single-account read would
/// mean one round-trip per debt and N loading states to reconcile. Accounts WITHOUT terms
/// are omitted rather than returned empty — "no rate recorded" and "no interest" are
/// different facts, and a row of nulls would erase the difference.
pub fn debt_terms_list_impl(
    state: &AppState,
    account_ids: &[String],
) -> Result<Vec<DebtTermsDto>, IpcError> {
    let scope = account_ids
        .iter()
        .map(|raw| raw.trim())
        .filter(|raw| !raw.is_empty())
        .map(parse_uuid)
        .collect::<Result<Vec<_>, _>>()?;
    with_kernel(state, |kernel| {
        Ok(kernel
            .debt_terms_list(&scope)?
            .into_iter()
            .map(DebtTermsDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn debt_terms_list(
    state: tauri::State<'_, AppState>,
    // Empty means every debt account with terms.
    account_ids: Vec<String>,
) -> Result<Vec<DebtTermsDto>, IpcError> {
    debt_terms_list_impl(state.inner(), &account_ids)
}

// ---- archive_account -------------------------------------------------------

/// Archive (soft-hide) an account. Non-destructive: postings are preserved.
pub fn archive_account_impl(
    state: &AppState,
    account_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_account_id(&account_id)?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            ArchiveAccount::new(id),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn archive_account(
    state: tauri::State<'_, AppState>,
    account_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    archive_account_impl(state.inner(), account_id, idempotency_key)
}

// ---- reinstate_account -----------------------------------------------------

/// Reinstate a previously archived account.
pub fn reinstate_account_impl(
    state: &AppState,
    account_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_account_id(&account_id)?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            ReinstateAccount::new(id),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn reinstate_account(
    state: tauri::State<'_, AppState>,
    account_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    reinstate_account_impl(state.inner(), account_id, idempotency_key)
}

// ---- reads -----------------------------------------------------------------

/// Number of accounts in the vault.
pub fn account_count_impl(state: &AppState) -> Result<u32, IpcError> {
    with_kernel(state, |kernel| {
        let count = kernel.account_count()?;
        // Counts in a personal vault fit a u32 comfortably; clamp defensively
        // rather than overflow the wire type.
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    })
}

#[tauri::command]
#[specta::specta]
pub fn account_count(state: tauri::State<'_, AppState>) -> Result<u32, IpcError> {
    account_count_impl(state.inner())
}

/// The balance of an account, or `None` if it does not exist.
pub fn account_balance_impl(
    state: &AppState,
    account_id: String,
) -> Result<Option<MoneyDto>, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_account_id(&account_id)?;
        Ok(kernel.account_balance(id)?.map(MoneyDto::from))
    })
}

#[tauri::command]
#[specta::specta]
pub fn account_balance(
    state: tauri::State<'_, AppState>,
    account_id: String,
) -> Result<Option<MoneyDto>, IpcError> {
    account_balance_impl(state.inner(), account_id)
}

/// The read-model view of an account, or `None` if it does not exist.
pub fn account_view_impl(
    state: &AppState,
    account_id: String,
) -> Result<Option<AccountViewDto>, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_account_id(&account_id)?;
        Ok(kernel.account_view(id)?.map(AccountViewDto::from))
    })
}

#[tauri::command]
#[specta::specta]
pub fn account_view(
    state: tauri::State<'_, AppState>,
    account_id: String,
) -> Result<Option<AccountViewDto>, IpcError> {
    account_view_impl(state.inner(), account_id)
}

/// Every account in the vault, ordered by name. Backs the accounts list UI.
pub fn account_list_impl(state: &AppState) -> Result<Vec<AccountViewDto>, IpcError> {
    with_kernel(state, |kernel| {
        Ok(kernel
            .account_views()?
            .into_iter()
            .map(AccountViewDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn account_list(state: tauri::State<'_, AppState>) -> Result<Vec<AccountViewDto>, IpcError> {
    account_list_impl(state.inner())
}

// ---- cash_tiers ------------------------------------------------------------

/// The type-based cash-tier rollups (ADR 0028, personal-cfo-9dgg): spendable /
/// reserve / net cash, derived from liquid accounts' subtypes. Backs the Accounts
/// view's cash-tier summary.
pub fn cash_tiers_impl(state: &AppState) -> Result<CashTiersDto, IpcError> {
    with_kernel(state, |kernel| Ok(kernel.cash_tiers()?.into()))
}

#[tauri::command]
#[specta::specta]
pub fn cash_tiers(state: tauri::State<'_, AppState>) -> Result<CashTiersDto, IpcError> {
    cash_tiers_impl(state.inner())
}

// ---- cash availability (ADR 0029, personal-cfo-fqbm) ------------------------

/// The household cash-availability snapshot: ledger / available / pending /
/// committed / headroom per liquid account, the net rollup, and the minimum-cash-
/// floor status.
pub fn cash_availability_impl(state: &AppState) -> Result<CashAvailabilityDto, IpcError> {
    with_kernel(state, |kernel| Ok(kernel.cash_availability()?.into()))
}

#[tauri::command]
#[specta::specta]
pub fn cash_availability(
    state: tauri::State<'_, AppState>,
) -> Result<CashAvailabilityDto, IpcError> {
    cash_availability_impl(state.inner())
}

/// The R1 Forecast Readiness score (ADR 0026 §13, personal-cfo-6vj9): a 0–100
/// data-maturity indicator (coverage + balance freshness + explained ratio) with a
/// per-factor breakdown the dashboard surfaces.
pub fn forecast_readiness_impl(state: &AppState) -> Result<ForecastReadinessDto, IpcError> {
    with_kernel(state, |kernel| Ok(kernel.forecast_readiness()?.into()))
}

#[tauri::command]
#[specta::specta]
pub fn forecast_readiness(
    state: tauri::State<'_, AppState>,
) -> Result<ForecastReadinessDto, IpcError> {
    forecast_readiness_impl(state.inner())
}

/// Forecast capabilities that have self-activated but whose one-time unlock notice the user
/// has not yet acknowledged (ADR 0026 §10, personal-cfo-egon). The frontend shows one
/// dismissible notice per entry and calls `acknowledge_capability` on dismiss.
pub fn pending_capability_unlocks_impl(
    state: &AppState,
) -> Result<Vec<CapabilityUnlockDto>, IpcError> {
    with_kernel(state, |kernel| {
        Ok(kernel
            .pending_capability_unlocks()?
            .into_iter()
            .map(CapabilityUnlockDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn pending_capability_unlocks(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<CapabilityUnlockDto>, IpcError> {
    pending_capability_unlocks_impl(state.inner())
}

/// Record acknowledgement of a capability-unlock notice so it fires exactly once
/// (ADR 0026 §10). `key` is the `CapabilityUnlockDto.key` the user dismissed.
pub fn acknowledge_capability_impl(state: &AppState, key: &str) -> Result<(), IpcError> {
    with_kernel(state, |kernel| {
        kernel.acknowledge_capability(&user_meta(""), key)?;
        Ok(())
    })
}

#[tauri::command]
#[specta::specta]
pub fn acknowledge_capability(
    state: tauri::State<'_, AppState>,
    key: String,
) -> Result<(), IpcError> {
    acknowledge_capability_impl(state.inner(), &key)
}

/// Apply merchant-memory auto-categorization (ADR 0030 addendum, personal-cfo-7yh0):
/// learn merchant→category from the user's manual categorizations and fill uncategorized
/// transactions of the same merchant. Returns the number newly categorized.
pub fn apply_merchant_memory_impl(state: &AppState) -> Result<u32, IpcError> {
    with_kernel(state, |kernel| Ok(kernel.apply_merchant_memory()?))
}

#[tauri::command]
#[specta::specta]
pub fn apply_merchant_memory(state: tauri::State<'_, AppState>) -> Result<u32, IpcError> {
    apply_merchant_memory_impl(state.inner())
}

/// Whether merchant memory auto-applies after an import (ADR 0030 addendum,
/// personal-cfo-5n4.2). Defaults to `true` when never set.
pub fn auto_categorize_on_import_impl(state: &AppState) -> Result<bool, IpcError> {
    with_kernel(state, |kernel| Ok(kernel.auto_categorize_on_import()?))
}

#[tauri::command]
#[specta::specta]
pub fn auto_categorize_on_import(state: tauri::State<'_, AppState>) -> Result<bool, IpcError> {
    auto_categorize_on_import_impl(state.inner())
}

/// Set whether merchant memory auto-applies after an import (ADR 0030 addendum,
/// personal-cfo-5n4.2).
pub fn set_auto_categorize_on_import_impl(state: &AppState, enabled: bool) -> Result<(), IpcError> {
    with_kernel(state, |kernel| {
        kernel.set_auto_categorize_on_import(enabled)?;
        Ok(())
    })
}

#[tauri::command]
#[specta::specta]
pub fn set_auto_categorize_on_import(
    state: tauri::State<'_, AppState>,
    enabled: bool,
) -> Result<(), IpcError> {
    set_auto_categorize_on_import_impl(state.inner(), enabled)
}

/// The Future Cash chart's stored series-selection preference (opaque JSON), or
/// `null` when never set (personal-cfo-4d8.25.26).
pub fn future_cash_series_selection_impl(state: &AppState) -> Result<Option<String>, IpcError> {
    with_kernel(state, |kernel| Ok(kernel.future_cash_series_selection()?))
}

#[tauri::command]
#[specta::specta]
pub fn future_cash_series_selection(
    state: tauri::State<'_, AppState>,
) -> Result<Option<String>, IpcError> {
    future_cash_series_selection_impl(state.inner())
}

/// Persist the Future Cash chart's series-selection preference (opaque JSON).
pub fn set_future_cash_series_selection_impl(
    state: &AppState,
    selection: String,
) -> Result<(), IpcError> {
    with_kernel(state, |kernel| {
        kernel.set_future_cash_series_selection(&selection)?;
        Ok(())
    })
}

#[tauri::command]
#[specta::specta]
pub fn set_future_cash_series_selection(
    state: tauri::State<'_, AppState>,
    selection: String,
) -> Result<(), IpcError> {
    set_future_cash_series_selection_impl(state.inner(), selection)
}

/// Set the household minimum-cash floor (the buffer to keep). Stored as minor units
/// in the `settings` table; interpreted in the forecast currency. The `floor`'s
/// currency is informational — only its `minor_units` is persisted.
pub fn set_minimum_cash_floor_impl(state: &AppState, floor: MoneyDto) -> Result<(), IpcError> {
    if floor.minor_units < 0 {
        return Err(IpcError::Validation(
            "minimum cash floor must not be negative".to_owned(),
        ));
    }
    with_kernel(state, |kernel| {
        kernel.set_user_setting(MINIMUM_CASH_FLOOR_KEY, &floor.minor_units.to_string())?;
        Ok(())
    })
}

#[tauri::command]
#[specta::specta]
pub fn set_minimum_cash_floor(
    state: tauri::State<'_, AppState>,
    floor: MoneyDto,
) -> Result<(), IpcError> {
    set_minimum_cash_floor_impl(state.inner(), floor)
}

/// The household liquid-cash comfort band — lower edge (the minimum-cash floor) + optional upper
/// edge (ADR 0018 addendum 915.1, personal-cfo-3v6d).
pub fn comfort_band_impl(state: &AppState) -> Result<ComfortBandDto, IpcError> {
    with_kernel(state, |kernel| Ok(kernel.comfort_band()?.into()))
}

#[tauri::command]
#[specta::specta]
pub fn comfort_band(state: tauri::State<'_, AppState>) -> Result<ComfortBandDto, IpcError> {
    comfort_band_impl(state.inner())
}

/// The far-horizon window the drift signal projects over — a band drift is inherently a distant
/// crossing, independent of the chart's zoom (ADR 0018 timing addendum, personal-cfo-5ie.8).
const DRIFT_HORIZON_DAYS: u32 = 180;

/// The current comfort-band drift signal — the descriptive "why you're heading below the band"
/// (personal-cfo-5ie.8). `None` when there's no far-horizon spending-driven crossing.
pub fn band_drift_signal_impl(state: &AppState) -> Result<Option<BandDriftSignalDto>, IpcError> {
    with_kernel(state, |kernel| {
        Ok(kernel
            .band_drift(chrono::Utc::now(), DRIFT_HORIZON_DAYS)?
            .map(BandDriftSignalDto::from))
    })
}

#[tauri::command]
#[specta::specta]
pub fn band_drift_signal(
    state: tauri::State<'_, AppState>,
) -> Result<Option<BandDriftSignalDto>, IpcError> {
    band_drift_signal_impl(state.inner())
}

/// Set (`Some`) or clear (`None`) the comfort band's UPPER edge. The LOWER edge stays the
/// minimum-cash floor (set via `set_minimum_cash_floor`), unchanged (ADR 0018 addendum 915.1).
///
/// The two edges are stored as independent settings; the band-range invariant (`upper >= lower`)
/// is enforced by the settings UI (personal-cfo-3v6d PR2), which edits both together, rather than
/// here — so the shipped floor command is left untouched per 915.1. Clearing (`None`) writes a
/// blank value, which `comfort_band()` reads back as "no upper edge" (same parse-to-`None` the
/// floor read uses); this key has a single reader.
pub fn set_comfort_band_upper_impl(
    state: &AppState,
    upper: Option<MoneyDto>,
) -> Result<(), IpcError> {
    if upper.as_ref().is_some_and(|u| u.minor_units < 0) {
        return Err(IpcError::Validation(
            "comfort band upper edge must not be negative".to_owned(),
        ));
    }
    with_kernel(state, |kernel| {
        let value = upper.map(|u| u.minor_units.to_string()).unwrap_or_default();
        kernel.set_user_setting(COMFORT_BAND_UPPER_KEY, &value)?;
        Ok(())
    })
}

#[tauri::command]
#[specta::specta]
pub fn set_comfort_band_upper(
    state: tauri::State<'_, AppState>,
    upper: Option<MoneyDto>,
) -> Result<(), IpcError> {
    set_comfort_band_upper_impl(state.inner(), upper)
}

/// The household's current IANA timezone (`personal-cfo-q329`) — the value ADR 0021 §1
/// resolves every calendar boundary against. Reuses `vault_metadata` rather than adding a
/// new db-worker/kernel accessor for a single already-exposed field.
pub fn household_timezone_impl(state: &AppState) -> Result<String, IpcError> {
    with_kernel(state, |kernel| {
        Ok(kernel.vault_metadata()?.household_timezone)
    })
}

#[tauri::command]
#[specta::specta]
pub fn household_timezone(state: tauri::State<'_, AppState>) -> Result<String, IpcError> {
    household_timezone_impl(state.inner())
}

/// Set the household's IANA timezone (`personal-cfo-q329`) through the logged
/// `SetHouseholdTimezone` command (`personal-cfo-g3m.8`). Validated against
/// `chrono_tz::Tz` inside the kernel/db-worker layer (`DbError::InvalidCommand` on an
/// unrecognized name), not re-validated here — one source of truth for "what counts as a
/// valid timezone," the same rule `read_household_tz` and its callers already enforce on
/// read.
pub fn set_household_timezone_impl(state: &AppState, tz: String) -> Result<(), IpcError> {
    // No key from the caller: the Settings control is a single-shot choice, so a blank key
    // (resolved to a fresh UUIDv4) keeps the IPC signature, and `bindings.ts`, unchanged.
    with_kernel(state, |kernel| {
        Ok(kernel.set_household_timezone(&user_meta(""), &tz)?)
    })
}

#[tauri::command]
#[specta::specta]
pub fn set_household_timezone(
    state: tauri::State<'_, AppState>,
    tz: String,
) -> Result<(), IpcError> {
    set_household_timezone_impl(state.inner(), tz)
}

/// Parse an ORDERED scenario selection (personal-cfo-4d8.27.6.4, ADR 0059 §1).
///
/// Order is the precedence, so the sequence is preserved exactly as the frontend sent it.
/// Blank entries are dropped rather than rejected, matching every other facet's handling of
/// the frontend's ""-means-unset state.
fn parse_scenario_selection(raw: &[String]) -> Result<Vec<uuid::Uuid>, IpcError> {
    raw.iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(parse_uuid)
        .collect()
}

/// The deterministic Future Cash forecast over the next `horizon_days` — the
/// liquid-cash opening balance folded with the income + recurring-obligation
/// event stream (personal-cfo-164u). Backs the dashboard's Future Cash widgets.
///
/// `scenario_ids` is the ORDERED overlay selection: empty is the base forecast; each entry
/// layers that scenario's scoped events, with a later entry winning a conflict with an
/// earlier one (ADR 0059 §1). The compare-vs-base view calls this twice — base and
/// selection (personal-cfo-6zep).
pub fn future_cash_forecast_impl(
    state: &AppState,
    horizon_days: u32,
    scenario_ids: Vec<String>,
) -> Result<ForecastViewDto, IpcError> {
    let scenarios = parse_scenario_selection(&scenario_ids)?;
    with_kernel(state, |kernel| {
        Ok(ForecastViewDto::from(
            kernel.future_cash_forecast(horizon_days, &scenarios)?,
        ))
    })
}

#[tauri::command]
#[specta::specta]
pub fn future_cash_forecast(
    state: tauri::State<'_, AppState>,
    horizon_days: u32,
    // The ORDERED scenario selection; empty is the base forecast. Order is the precedence
    // (ADR 0059 §1).
    scenario_ids: Vec<String>,
) -> Result<ForecastViewDto, IpcError> {
    future_cash_forecast_impl(state.inner(), horizon_days, scenario_ids)
}

// ---- card_statement_forecast (personal-cfo-4lhm) ---------------------------

/// The per-card credit-card statement + payment forecast (ADR 0039 §2): each card's
/// upcoming cycles with the projected statement balance, minimum due, full-pay amount,
/// and the payment its repayment philosophy selects. Backs the credit-card view.
pub fn card_statement_forecast_impl(
    state: &AppState,
) -> Result<Vec<CardStatementForecastDto>, IpcError> {
    with_kernel(state, |kernel| {
        Ok(kernel
            .card_statement_forecast()?
            .into_iter()
            .map(CardStatementForecastDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn card_statement_forecast(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<CardStatementForecastDto>, IpcError> {
    card_statement_forecast_impl(state.inner())
}

// ---- card_statement_history (personal-cfo-4d8.25.4) ------------------------

/// The past billing-cycle windows for one card with derived-from-imports charge totals and
/// any user-recorded actual statements (ADR 0039 addendum 2026-07-10 §2) — the statement
/// history capture surface. Newest first; empty for an account with no payment boundary.
pub fn card_statement_history_impl(
    state: &AppState,
    account_id: String,
) -> Result<Vec<CardStatementHistoryDto>, IpcError> {
    let id = parse_account_id(&account_id)?;
    with_kernel(state, |kernel| {
        Ok(kernel
            .card_statement_history(id)?
            .into_iter()
            .map(CardStatementHistoryDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn card_statement_history(
    state: tauri::State<'_, AppState>,
    account_id: String,
) -> Result<Vec<CardStatementHistoryDto>, IpcError> {
    card_statement_history_impl(state.inner(), account_id)
}

// ---- debt_payoff_comparison (personal-cfo-od07) ----------------------------

/// Compare debt-paydown strategies (minimum-only / snowball / avalanche) for the current
/// debts at `extra_budget_minor` extra per month: each plan's debt-free month + total
/// interest, for the Debt sub-view's descriptive compare (ADR 0018).
pub fn debt_payoff_comparison_impl(
    state: &AppState,
    extra_budget_minor: i64,
    account_ids: &[String],
) -> Result<Vec<DebtPayoffPlanDto>, IpcError> {
    // Blank entries are dropped rather than rejected, matching every other facet's handling
    // of the frontend's ""-means-unset state.
    let scope = account_ids
        .iter()
        .map(|raw| raw.trim())
        .filter(|raw| !raw.is_empty())
        .map(parse_uuid)
        .collect::<Result<Vec<_>, _>>()?;
    with_kernel(state, |kernel| {
        Ok(kernel
            .debt_payoff_comparison(extra_budget_minor, &scope)?
            .into_iter()
            .map(DebtPayoffPlanDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn debt_payoff_comparison(
    state: tauri::State<'_, AppState>,
    // A non-negative extra budget in minor units. `u32` (up to ~$42.9M/mo) keeps the wire type a
    // plain TS `number`; the engine works in `i64`.
    extra_budget_minor: u32,
    // Restrict the comparison to these debt accounts; empty means every debt
    // (personal-cfo-4d8.27.9.7).
    account_ids: Vec<String>,
) -> Result<Vec<DebtPayoffPlanDto>, IpcError> {
    debt_payoff_comparison_impl(state.inner(), i64::from(extra_budget_minor), &account_ids)
}

// ---- loan_double_count_warnings (personal-cfo-6wk.11) ----------------------

/// Suspected loan double-counts — a loan tracked as both a `loan_liability` account with payment
/// terms and an active recurring `loan_payment` bill (which double-counts its payment in the
/// liquid forecast). A descriptive warning for the Debt sub-view (ADR 0018); never auto-removes.
pub fn loan_double_count_warnings_impl(
    state: &AppState,
) -> Result<Vec<LoanDoubleCountWarningDto>, IpcError> {
    with_kernel(state, |kernel| {
        Ok(kernel
            .loan_double_count_warnings()?
            .into_iter()
            .map(LoanDoubleCountWarningDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn loan_double_count_warnings(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<LoanDoubleCountWarningDto>, IpcError> {
    loan_double_count_warnings_impl(state.inner())
}

// ---- recurring_candidates (personal-cfo-98ql) -----------------------------

/// Recurring inbound deposits not yet modeled as income sources
/// (personal-cfo-gmnk): the bill detector pointed at the inflow side.
pub fn income_candidates_impl(state: &AppState) -> Result<Vec<RecurringCandidateDto>, IpcError> {
    with_kernel(state, |kernel| {
        Ok(kernel
            .income_candidates()?
            .into_iter()
            .map(RecurringCandidateDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn income_candidates(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<RecurringCandidateDto>, IpcError> {
    income_candidates_impl(state.inner())
}

/// Candidate recurring bills detected from realized outflows: merchants that recur at a
/// consistent cadence + amount, each with an inferred amount/frequency/next-date + confidence.
/// Suggestions for the "Suggested recurring" surface; the user confirms before promotion.
pub fn recurring_candidates_impl(state: &AppState) -> Result<Vec<RecurringCandidateDto>, IpcError> {
    with_kernel(state, |kernel| {
        Ok(kernel
            .recurring_candidates()?
            .into_iter()
            .map(RecurringCandidateDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn recurring_candidates(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<RecurringCandidateDto>, IpcError> {
    recurring_candidates_impl(state.inner())
}

// ---- check_loan_overlap (personal-cfo-6wk.20) ------------------------------

/// Does the bill the user is about to create look like a loan's payment? Takes the same input as
/// `create_recurring_bill`, so the check sees exactly what would be created. Read-only: nothing is
/// created, changed or linked, and the answer is descriptive (ADR 0018).
pub fn check_loan_overlap_impl(
    state: &AppState,
    input: CreateRecurringBillInput,
) -> Result<Option<LoanOverlapMatchDto>, IpcError> {
    let draft = LoanOverlapDraft {
        name: input.name.clone(),
        merchant_key: input.source_merchant_key.clone(),
        bill_type: input.bill_type()?,
        amount: input.amount()?,
        frequency: input.frequency()?,
        anchor: input.anchor()?,
        autopay_account_id: input.autopay_account_id()?.map(|id| id.as_uuid()),
    };
    with_kernel(state, |kernel| {
        Ok(kernel
            .check_loan_overlap(&draft)?
            .map(LoanOverlapMatchDto::from))
    })
}

#[tauri::command]
#[specta::specta]
pub fn check_loan_overlap(
    state: tauri::State<'_, AppState>,
    input: CreateRecurringBillInput,
) -> Result<Option<LoanOverlapMatchDto>, IpcError> {
    check_loan_overlap_impl(state.inner(), input)
}

// ---- bill <-> loan link (personal-cfo-6wk.22) ------------------------------

/// Link a recurring bill to the loan it pays, so the forecast counts the obligation once
/// (ADR 0035 addendum 2026-10-25). The user's explicit action; refused if the loan already has a
/// linked bill, is archived, is paid in full once, or is in another currency.
pub fn link_bill_to_loan_impl(
    state: &AppState,
    bill_id: String,
    loan_account_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let bill = parse_recurring_event_id(&bill_id)?;
        let loan = parse_account_id(&loan_account_id)?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            LinkBillToLoan::new(bill, loan),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn link_bill_to_loan(
    state: tauri::State<'_, AppState>,
    bill_id: String,
    loan_account_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    link_bill_to_loan_impl(state.inner(), bill_id, loan_account_id, idempotency_key)
}

/// Remove a bill's link to its loan: the loan's own due-date row returns to the forecast.
pub fn unlink_bill_from_loan_impl(
    state: &AppState,
    bill_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let bill = parse_recurring_event_id(&bill_id)?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            UnlinkBillFromLoan::new(bill),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn unlink_bill_from_loan(
    state: tauri::State<'_, AppState>,
    bill_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    unlink_bill_from_loan_impl(state.inner(), bill_id, idempotency_key)
}

/// Remember that a bill is NOT a given loan's payment ("No, it's a different bill"), or forget it
/// (`loan_account_id` null). The overlap warning then skips that bill for that loan.
pub fn set_bill_not_loan_payment_impl(
    state: &AppState,
    bill_id: String,
    loan_account_id: Option<String>,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let bill = parse_recurring_event_id(&bill_id)?;
        let loan = loan_account_id
            .as_deref()
            .map(parse_account_id)
            .transpose()?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            SetBillNotLoanPayment::new(bill, loan),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn set_bill_not_loan_payment(
    state: tauri::State<'_, AppState>,
    bill_id: String,
    loan_account_id: Option<String>,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    set_bill_not_loan_payment_impl(state.inner(), bill_id, loan_account_id, idempotency_key)
}

// ---- recurring_bill_history (personal-cfo-4d8.25.8) ------------------------

/// One recurring bill's projected occurrences with their realized links, refreshing the
/// instance seam first (ADR 0047 §1) — the retro-attach surface shown right after a bill
/// is created/approved.
pub fn recurring_bill_history_impl(
    state: &AppState,
    event_id: String,
) -> Result<Vec<RecurringBillOccurrenceDto>, IpcError> {
    let id = RecurringEventId::from_uuid(parse_uuid(&event_id)?);
    with_kernel(state, |kernel| {
        Ok(kernel
            .recurring_bill_history(id)?
            .into_iter()
            .map(RecurringBillOccurrenceDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn recurring_bill_history(
    state: tauri::State<'_, AppState>,
    event_id: String,
) -> Result<Vec<RecurringBillOccurrenceDto>, IpcError> {
    recurring_bill_history_impl(state.inner(), event_id)
}

// ---- check_for_update (personal-cfo-1ik.3) ---------------------------------

/// Check whether a newer build is available in the app's own source checkout — a from-source,
/// dev-machine updater (ADR 0003/0010 addendum). Runs `git fetch` + compares the built commit
/// to the current branch's upstream; degrades to `checked = false` with a reason when it can't
/// run (no checkout / no upstream / git missing). It never fails the IPC layer — the outcome
/// is entirely in the returned status. Needs no vault, so it takes no `AppState`.
#[cfg(desktop)]
#[tauri::command]
#[specta::specta]
pub async fn check_for_update() -> UpdateStatusDto {
    // `async` + `spawn_blocking` keeps the blocking `git` calls off the main thread, so a slow
    // or stalled fetch never freezes the UI (the fetch itself is also time-bounded).
    tauri::async_runtime::spawn_blocking(|| UpdateStatusDto::from(crate::update::check()))
        .await
        .unwrap_or_else(|_| UpdateStatusDto {
            current_version: env!("CARGO_PKG_VERSION").to_owned(),
            current_commit: "unknown".to_owned(),
            build_channel: env!("PCFO_BUILD_CHANNEL").to_owned(),
            build_time: env!("PCFO_BUILD_TIME").to_owned(),
            build_dirty: matches!(env!("PCFO_GIT_DIRTY").as_bytes(), b"true"),
            latest_commit: None,
            commits_behind: None,
            latest_date: None,
            up_to_date: false,
            checked: false,
            error: Some("The update check failed unexpectedly.".to_owned()),
        })
}

// ---- build_info (personal-cfo-4d8.27.3.2) ---------------------------------

/// The running binary's build identity: version, commit, channel, build time, dirty flag,
/// the running macOS version, and whether the host reports self-update (personal-cfo-i93n3.12).
/// Compile-time constants, the host's options and one local file read — no git,
/// no network, no vault — so the UI can show which build you are running immediately,
/// including on the lock screen and while offline.
#[tauri::command]
#[specta::specta]
pub fn build_info(host: tauri::State<'_, crate::HostOptions>) -> BuildInfoDto {
    build_info_for(*host)
}

/// [`build_info`] for a given host (separate so it can be tested without a running app).
#[must_use]
pub fn build_info_for(host: crate::HostOptions) -> BuildInfoDto {
    BuildInfoDto {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        commit: env!("PCFO_GIT_COMMIT").to_owned(),
        channel: env!("PCFO_BUILD_CHANNEL").to_owned(),
        built_at: env!("PCFO_BUILD_TIME").to_owned(),
        dirty: matches!(env!("PCFO_GIT_DIRTY").as_bytes(), b"true"),
        os_version: macos_product_version(),
        self_update_available: host.self_update_available(),
        system_backup_device: host.system_backup_device_label().map(str::to_owned),
    }
}

/// macOS's own `ProductVersion` from `SystemVersion.plist` (personal-cfo-md8h2.4). A binary
/// built against a current SDK reads the real file, not the `10.16` compatibility shim
/// macOS serves to old-SDK processes. `None` off macOS or when it can't be read, which the
/// updater guard treats as "can't evaluate" rather than "too old".
fn macos_product_version() -> Option<String> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let bytes = std::fs::read("/System/Library/CoreServices/SystemVersion.plist").ok()?;
    product_version_from_plist(&bytes)
}

fn product_version_from_plist(bytes: &[u8]) -> Option<String> {
    let value = plist::Value::from_reader(std::io::Cursor::new(bytes)).ok()?;
    let version = value.as_dictionary()?.get("ProductVersion")?.as_string()?;
    (!version.trim().is_empty()).then(|| version.trim().to_owned())
}

#[cfg(test)]
mod issued_at_tests {
    use super::{user_meta, vault_creation_meta};

    // personal-cfo-t2s4b: the IPC boundary stamps each command with its own issue instant,
    // so `apply` can take the time from the command instead of the clock.
    #[test]
    fn every_command_built_at_the_boundary_gets_a_later_issue_instant() {
        let a = user_meta("");
        let b = user_meta("");
        let c = vault_creation_meta();
        assert!(b.issued_at > a.issued_at);
        assert!(c.issued_at > b.issued_at);
        // A plausible current time in microseconds since the Unix epoch.
        let micros = a.issued_at.as_unix_micros();
        assert!(
            micros > 1_735_689_600_000_000 && micros < 4_102_444_800_000_000,
            "{micros}"
        );
    }
}

#[cfg(test)]
mod idempotency_key_tests {
    use super::{resolve_idempotency_key, user_meta};

    #[test]
    fn a_blank_key_resolves_to_a_fresh_canonical_uuid_v4() {
        let mut seen = std::collections::HashSet::new();
        for blank in ["", " ", "\t\n"] {
            let key = resolve_idempotency_key(blank);
            assert!(
                finance_kernel::validate_idempotency_key(&key).is_ok(),
                "{key}"
            );
            assert!(seen.insert(key), "each blank key gets its own fresh key");
        }
    }

    #[test]
    fn a_supplied_key_is_passed_through_verbatim_for_the_boundary_to_judge() {
        // The kernel boundary validates the format; the IPC layer never rewrites a
        // supplied key, so a wrong one fails there with a typed error instead of
        // being silently replaced.
        for key in ["not-a-uuid", "4a3b2c1d-9e8f-4a7b-8c6d-5e4f3a2b1c0d"] {
            assert_eq!(resolve_idempotency_key(key), key);
            assert_eq!(user_meta(key).idempotency_key, key);
        }
    }
}

#[cfg(test)]
mod os_version_tests {
    use super::product_version_from_plist;

    const SYSTEM_VERSION: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>ProductBuildVersion</key>
	<string>23H420</string>
	<key>ProductName</key>
	<string>macOS</string>
	<key>ProductVersion</key>
	<string>14.8.9</string>
</dict>
</plist>"#;

    #[test]
    fn reads_product_version() {
        assert_eq!(
            product_version_from_plist(SYSTEM_VERSION.as_bytes()).as_deref(),
            Some("14.8.9")
        );
    }

    #[test]
    fn missing_key_or_garbage_is_none() {
        let no_key = SYSTEM_VERSION.replace("ProductVersion", "SomethingElse");
        assert_eq!(product_version_from_plist(no_key.as_bytes()), None);
        assert_eq!(product_version_from_plist(b"not a plist"), None);
        let blank = SYSTEM_VERSION.replace("14.8.9", "  ");
        assert_eq!(product_version_from_plist(blank.as_bytes()), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn this_mac_reports_a_version() {
        let v = super::macos_product_version().expect("SystemVersion.plist is readable");
        assert!(
            v.split('.').next().unwrap().parse::<u32>().unwrap() >= 11,
            "{v}"
        );
    }
}

// ---- record_release_update_failure (personal-cfo-md8h2.1) ------------------

/// Record the updater plugin's serialized failure text through the app's redacting tracing
/// boundary. The release updater runs inside the plugin, so this narrow command is the only
/// way its JavaScript-side rejection can enter DohFlow's structured logs. It deliberately takes
/// no vault state and no user-entered context; the frontend passes only the plugin error text
/// and this fixed classification.
pub fn record_release_update_failure_impl(
    error_text: &str,
    failure_kind: ReleaseUpdateFailureKind,
) {
    let started_at = std::time::Instant::now();
    let command_id = Uuid::now_v7();
    let correlation_id = Uuid::now_v7();
    let span = tracing::info_span!(
        "tauri_command",
        command_id = %command_id,
        correlation_id = %correlation_id,
        causation_id = "none",
        actor_type = "user",
        actor_id = "local-user",
        command = "record_release_update_failure",
    );
    let _entered = span.enter();

    // Redact before the event reaches the subscriber as well as at the subscriber itself. This
    // keeps the raw updater diagnostic useful while preserving the no-financial-data log rule if
    // a future test or alternate subscriber observes the event directly.
    let safe_error_text = observability::redact(error_text);
    let duration_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    tracing::warn!(
        failure_kind = failure_kind.as_str(),
        error_text = %safe_error_text,
        duration_ms,
        outcome = failure_kind.as_str(),
        "release updater failure recorded",
    );
}

/// Bridge a release-updater failure from the WebView into the redacting tracing subscriber. The
/// command itself cannot fail: losing diagnostic logging must never hide the updater error that
/// the user needs to see.
#[tauri::command]
#[specta::specta]
pub fn record_release_update_failure(error_text: String, failure_kind: ReleaseUpdateFailureKind) {
    record_release_update_failure_impl(&error_text, failure_kind);
}

// ---- apply_update / relaunch_app (personal-cfo-1ik.4) ----------------------

/// Apply an update: rebuild + reinstall the app from the source checkout (via the shared
/// `scripts/update-app.sh`). Minutes-long; `async` + `spawn_blocking` keeps it off the main
/// thread so the UI stays responsive with a progress spinner. Returns whether it succeeded and
/// the tail of its output (for a failure message). Never fails the IPC layer.
#[cfg(desktop)]
#[tauri::command]
#[specta::specta]
pub async fn apply_update() -> ApplyUpdateResultDto {
    tauri::async_runtime::spawn_blocking(|| ApplyUpdateResultDto::from(crate::update::apply()))
        .await
        .unwrap_or_else(|_| ApplyUpdateResultDto {
            ok: false,
            output_tail: "The update failed unexpectedly.".to_owned(),
        })
}

/// Relaunch into the freshly-installed build: spawn a detached helper that reopens the app once
/// this process exits, then exit. Called after `apply_update` succeeds.
#[cfg(desktop)]
#[tauri::command]
#[specta::specta]
pub fn relaunch_app(app: tauri::AppHandle) {
    crate::update::relaunch();
    app.exit(0);
}

// ---- future_cash_by_account (personal-cfo-l8oh) ----------------------------

/// The per-account and per-group Future Cash projection (ADR 0026 §12): one series
/// per liquid account (+ Unallocated) and the cash-tier rollups, reconciling to the
/// aggregate. Backs the multi-series chart + spreadsheet table. `scenario_id` =
/// blank/`None` is the base; a scenario id layers its overlay.
pub fn future_cash_by_account_impl(
    state: &AppState,
    horizon_days: u32,
    scenario_ids: Vec<String>,
) -> Result<MultiSeriesForecastDto, IpcError> {
    let scenarios = parse_scenario_selection(&scenario_ids)?;
    with_kernel(state, |kernel| {
        Ok(MultiSeriesForecastDto::from(
            kernel.future_cash_by_account(horizon_days, &scenarios)?,
        ))
    })
}

#[tauri::command]
#[specta::specta]
pub fn future_cash_by_account(
    state: tauri::State<'_, AppState>,
    horizon_days: u32,
    // The ORDERED scenario selection; empty is the base forecast (ADR 0059 §1).
    scenario_ids: Vec<String>,
) -> Result<MultiSeriesForecastDto, IpcError> {
    future_cash_by_account_impl(state.inner(), horizon_days, scenario_ids)
}

// ---- cash_flow_history (personal-cfo-4d8.27.5.2) ---------------------------

/// The realized cash-flow history over the trailing `lookback_days`: each liquid account's
/// actual daily closing balance, folded backward from today over the ledger postings and
/// clamped to its earliest real data. Backs the Account Detail chart's realized line.
pub fn cash_flow_history_impl(
    state: &AppState,
    lookback_days: u32,
) -> Result<CashFlowHistoryDto, IpcError> {
    with_kernel(state, |kernel| {
        Ok(CashFlowHistoryDto::from(
            kernel.cash_flow_history(lookback_days)?,
        ))
    })
}

#[tauri::command]
#[specta::specta]
pub fn cash_flow_history(
    state: tauri::State<'_, AppState>,
    lookback_days: u32,
) -> Result<CashFlowHistoryDto, IpcError> {
    cash_flow_history_impl(state.inner(), lookback_days)
}

/// How many recent transactions the list surfaces. A personal vault's recent
/// window fits comfortably; deeper history/paging is a follow-up.
const TRANSACTION_LIST_LIMIT: u32 = 200;

/// The most recent transactions, newest first. Backs the transactions list UI.
pub fn transaction_list_impl(state: &AppState) -> Result<Vec<TransactionRowDto>, IpcError> {
    with_kernel(state, |kernel| {
        Ok(kernel
            .transactions(TRANSACTION_LIST_LIMIT)?
            .into_iter()
            .map(TransactionRowDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn transaction_list(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<TransactionRowDto>, IpcError> {
    transaction_list_impl(state.inner())
}

/// One filtered, ordered page of transactions plus the total match count
/// (personal-cfo-3fdd.1): server-side search / filter / sort / paging, so the UI
/// reaches all history instead of the recent 200-row window.
pub fn transaction_page_impl(
    state: &AppState,
    input: TransactionPageInput,
) -> Result<TransactionPageDto, IpcError> {
    with_kernel(state, |kernel| {
        let query = input.into_query()?;
        Ok(kernel.transaction_page(&query)?.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn transaction_page(
    state: tauri::State<'_, AppState>,
    input: TransactionPageInput,
) -> Result<TransactionPageDto, IpcError> {
    transaction_page_impl(state.inner(), input)
}

/// Set or clear a transaction's category (ADR 0030, personal-cfo-bac). A manual
/// assignment; `category_id` null clears it (uncategorize).
pub fn recategorize_transaction_impl(
    state: &AppState,
    transaction_id: String,
    category_id: Option<String>,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let transaction_id = parse_transaction_id(&transaction_id)?;
        let category_id = match category_id.as_deref() {
            Some(id) => Some(parse_category_id(id)?),
            None => None,
        };
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            RecategorizeTransaction::new(transaction_id, category_id),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn recategorize_transaction(
    state: tauri::State<'_, AppState>,
    transaction_id: String,
    category_id: Option<String>,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    recategorize_transaction_impl(state.inner(), transaction_id, category_id, idempotency_key)
}

// ---- income sources (personal-cfo-le79) ------------------------------------

/// Create a recurring net-pay income source.
pub fn create_income_source_impl(
    state: &AppState,
    input: CreateIncomeSourceInput,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let command = CreateIncomeSource::new(
            input.name.clone(),
            input.net_amount()?,
            input.frequency()?,
            input.anchor()?,
            input.deposit_account_id()?,
        );
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&input.idempotency_key),
            command,
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn create_income_source(
    state: tauri::State<'_, AppState>,
    input: CreateIncomeSourceInput,
) -> Result<MutationResult, IpcError> {
    create_income_source_impl(state.inner(), input)
}

/// Every income source with its next pay date. Backs the income list UI.
pub fn income_source_list_impl(state: &AppState) -> Result<Vec<IncomeSourceDto>, IpcError> {
    with_kernel(state, |kernel| {
        Ok(kernel
            .income_source_views()?
            .into_iter()
            .map(IncomeSourceDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn income_source_list(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<IncomeSourceDto>, IpcError> {
    income_source_list_impl(state.inner())
}

// ---- income source edit / delete / archive (personal-cfo-tch0) --------------

/// Edit an existing net-pay income source.
pub fn update_income_source_impl(
    state: &AppState,
    input: UpdateIncomeSourceInput,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let command = UpdateIncomeSource::new(
            input.income_source_id()?,
            input.name.clone(),
            input.net_amount()?,
            input.frequency()?,
            input.anchor()?,
            input.deposit_account_id()?,
        );
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&input.idempotency_key),
            command,
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn update_income_source(
    state: tauri::State<'_, AppState>,
    input: UpdateIncomeSourceInput,
) -> Result<MutationResult, IpcError> {
    update_income_source_impl(state.inner(), input)
}

/// Delete a net-pay income source.
pub fn delete_income_source_impl(
    state: &AppState,
    income_source_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_income_source_id(&income_source_id)?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            DeleteIncomeSource::new(id),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn delete_income_source(
    state: tauri::State<'_, AppState>,
    income_source_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    delete_income_source_impl(state.inner(), income_source_id, idempotency_key)
}

/// Reinstate a deleted net-pay income source (personal-cfo-egn67): the undo of
/// `delete_income_source`, which tombstones rather than removes the source.
pub fn reinstate_income_source_impl(
    state: &AppState,
    income_source_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_income_source_id(&income_source_id)?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            ReinstateIncomeSource::new(id),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn reinstate_income_source(
    state: tauri::State<'_, AppState>,
    income_source_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    reinstate_income_source_impl(state.inner(), income_source_id, idempotency_key)
}

/// Archive a net-pay income source (soft-hide: leaves the active list + forecast,
/// retained with its dates, restorable).
pub fn archive_income_source_impl(
    state: &AppState,
    income_source_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_income_source_id(&income_source_id)?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            ArchiveIncomeSource::new(id),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn archive_income_source(
    state: tauri::State<'_, AppState>,
    income_source_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    archive_income_source_impl(state.inner(), income_source_id, idempotency_key)
}

/// Restore a previously archived income source.
pub fn restore_income_source_impl(
    state: &AppState,
    income_source_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_income_source_id(&income_source_id)?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            RestoreIncomeSource::new(id),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn restore_income_source(
    state: tauri::State<'_, AppState>,
    income_source_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    restore_income_source_impl(state.inner(), income_source_id, idempotency_key)
}

// ---- recurring bills (personal-cfo-esmy) -----------------------------------

/// Create a manual recurring bill (writes a recurring event + bill contract and
/// refreshes the commitments projection).
pub fn create_recurring_bill_impl(
    state: &AppState,
    input: CreateRecurringBillInput,
) -> Result<CreateRecurringBillResult, IpcError> {
    with_kernel(state, |kernel| {
        // Mint the id up front so autopay can be set on the new bill in the same call (ADR 0041).
        let event_id = RecurringEventId::new();
        let category_id = input
            .category_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(parse_category_id)
            .transpose()?;
        let tag_ids = input
            .tag_ids
            .iter()
            .map(|t| parse_tag_id(t))
            .collect::<Result<Vec<_>, _>>()?;
        let command = CreateRecurringBill::new(
            event_id,
            input.name.clone(),
            input.amount()?,
            input.bill_type()?,
            input.frequency()?,
            input.anchor()?,
            input.autopay_account_id()?,
            input.description(),
        )
        .with_source_merchant_key(input.source_merchant_key.clone())
        .with_category_id(category_id)
        .with_tag_ids(tag_ids);
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&input.idempotency_key),
            command,
        ))?;
        // Autopay intent is a follow-up command on the new bill (blank key → a fresh one).
        if input.autopay.unwrap_or(false) {
            kernel.dispatch(CommandEnvelope::new(
                user_meta(""),
                SetBillAutopay::new(event_id, true),
            ))?;
        }
        let result: MutationResult = outcome.into();
        // On an idempotent REPLAY the freshly-minted id was never written — the original
        // call's bill exists under its own id — so the returned id resolves to an empty
        // history (harmless: the retro-attach panel simply doesn't show).
        Ok(CreateRecurringBillResult {
            op_seq: result.op_seq,
            replayed: result.replayed,
            event_id: event_id.as_uuid().to_string(),
        })
    })
}

#[tauri::command]
#[specta::specta]
pub fn create_recurring_bill(
    state: tauri::State<'_, AppState>,
    input: CreateRecurringBillInput,
) -> Result<CreateRecurringBillResult, IpcError> {
    create_recurring_bill_impl(state.inner(), input)
}

// ---- confirm/unconfirm obligation (personal-cfo-5ie.9) ---------------------

/// Mark a recurring bill occurrence paid early: posts a real liquid outflow and stops the
/// forecast from projecting that occurrence (the pay-&-confirm loop).
pub fn confirm_obligation_early_impl(
    state: &AppState,
    input: ConfirmObligationEarlyInput,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let command = ConfirmObligationEarly::new(
            input.recurring_event_id()?,
            input.scheduled_date()?,
            input.actual_amount.to_money()?,
            input.actual_date()?,
            input.paying_account_id()?,
        );
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&input.idempotency_key),
            command,
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn confirm_obligation_early(
    state: tauri::State<'_, AppState>,
    input: ConfirmObligationEarlyInput,
) -> Result<MutationResult, IpcError> {
    confirm_obligation_early_impl(state.inner(), input)
}

/// Reverse an early confirm: void the posted transaction and let the occurrence project again.
pub fn unconfirm_obligation_impl(
    state: &AppState,
    input: UnconfirmObligationInput,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let command =
            UnconfirmObligation::new(input.recurring_event_id()?, input.scheduled_date()?);
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&input.idempotency_key),
            command,
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn unconfirm_obligation(
    state: tauri::State<'_, AppState>,
    input: UnconfirmObligationInput,
) -> Result<MutationResult, IpcError> {
    unconfirm_obligation_impl(state.inner(), input)
}

/// Mark a recurring bill autopay or manual (ADR 0041, personal-cfo-mc7f).
pub fn set_bill_autopay_impl(
    state: &AppState,
    input: SetBillAutopayInput,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let command = SetBillAutopay::new(input.event_id()?, input.autopay);
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&input.idempotency_key),
            command,
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn set_bill_autopay(
    state: tauri::State<'_, AppState>,
    input: SetBillAutopayInput,
) -> Result<MutationResult, IpcError> {
    set_bill_autopay_impl(state.inner(), input)
}

/// Every manual recurring bill with its next due date. Backs the bills list UI.
pub fn recurring_bill_list_impl(state: &AppState) -> Result<Vec<RecurringBillDto>, IpcError> {
    with_kernel(state, |kernel| {
        Ok(kernel
            .recurring_bill_views()?
            .into_iter()
            .map(RecurringBillDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn recurring_bill_list(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<RecurringBillDto>, IpcError> {
    recurring_bill_list_impl(state.inner())
}

/// Create a recurring transfer (ADR 0026 §14, personal-cfo-npoe). The id is minted here.
pub fn create_recurring_transfer_impl(
    state: &AppState,
    input: CreateRecurringTransferInput,
) -> Result<CreateRecurringTransferResult, IpcError> {
    with_kernel(state, |kernel| {
        let source = parse_account_id(&input.source_account_id)?;
        let dest = parse_account_id(&input.dest_account_id)?;
        let amount = input.amount.to_money()?;
        let id = RecurringTransferId::new();
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&input.idempotency_key),
            CreateRecurringTransfer::new(
                id,
                source,
                dest,
                amount,
                input.frequency()?,
                input.anchor()?,
            ),
        ))?;
        Ok(CreateRecurringTransferResult {
            recurring_transfer_id: id.to_string(),
            mutation: outcome.into(),
        })
    })
}

#[tauri::command]
#[specta::specta]
pub fn create_recurring_transfer(
    state: tauri::State<'_, AppState>,
    input: CreateRecurringTransferInput,
) -> Result<CreateRecurringTransferResult, IpcError> {
    create_recurring_transfer_impl(state.inner(), input)
}

/// Every recurring transfer with its next occurrence (personal-cfo-npoe).
pub fn recurring_transfer_list_impl(
    state: &AppState,
) -> Result<Vec<RecurringTransferDto>, IpcError> {
    with_kernel(state, |kernel| {
        Ok(kernel
            .recurring_transfer_views()?
            .into_iter()
            .map(RecurringTransferDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn recurring_transfer_list(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<RecurringTransferDto>, IpcError> {
    recurring_transfer_list_impl(state.inner())
}

/// Delete a recurring transfer (personal-cfo-npoe). Future projection stops; any
/// already-posted one-off transfers are untouched.
pub fn delete_recurring_transfer_impl(
    state: &AppState,
    recurring_transfer_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_recurring_transfer_id(&recurring_transfer_id)?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            DeleteRecurringTransfer::new(id),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn delete_recurring_transfer(
    state: tauri::State<'_, AppState>,
    recurring_transfer_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    delete_recurring_transfer_impl(state.inner(), recurring_transfer_id, idempotency_key)
}

/// Reinstate a deleted recurring transfer (personal-cfo-egn67): the undo of
/// `delete_recurring_transfer`, which tombstones rather than removes the transfer.
pub fn reinstate_recurring_transfer_impl(
    state: &AppState,
    recurring_transfer_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_recurring_transfer_id(&recurring_transfer_id)?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            ReinstateRecurringTransfer::new(id),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn reinstate_recurring_transfer(
    state: tauri::State<'_, AppState>,
    recurring_transfer_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    reinstate_recurring_transfer_impl(state.inner(), recurring_transfer_id, idempotency_key)
}

/// The full category taxonomy (plan §9.6, ADR 0030, personal-cfo-bac) — the seeded
/// defaults plus any user categories, for the management UI + the picker.
pub fn category_list_impl(state: &AppState) -> Result<Vec<CategoryDto>, IpcError> {
    with_kernel(state, |kernel| {
        Ok(kernel
            .category_views()?
            .into_iter()
            .map(CategoryDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn category_list(state: tauri::State<'_, AppState>) -> Result<Vec<CategoryDto>, IpcError> {
    category_list_impl(state.inner())
}

/// Create a user category (ADR 0030, personal-cfo-bac). The id is minted here.
pub fn create_category_impl(
    state: &AppState,
    input: CreateCategoryInput,
) -> Result<CreateCategoryResult, IpcError> {
    with_kernel(state, |kernel| {
        let parent_id = match input.parent_id.as_deref() {
            Some(p) => Some(parse_category_id(p)?),
            None => None,
        };
        let id = CategoryId::new();
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&input.idempotency_key),
            CreateCategory::new(
                id,
                parent_id,
                input.name,
                input.category_type,
                input.color,
                input.icon,
            ),
        ))?;
        Ok(CreateCategoryResult {
            category_id: id.to_string(),
            mutation: outcome.into(),
        })
    })
}

#[tauri::command]
#[specta::specta]
pub fn create_category(
    state: tauri::State<'_, AppState>,
    input: CreateCategoryInput,
) -> Result<CreateCategoryResult, IpcError> {
    create_category_impl(state.inner(), input)
}

/// Edit a category (ADR 0030, personal-cfo-bac). A user category updates name + color +
/// icon; a system ("Default") category updates its appearance (color + icon) only — its
/// name is preserved and a submitted name is ignored (ADR 0030 amendment, personal-cfo-kogu).
pub fn update_category_impl(
    state: &AppState,
    input: UpdateCategoryInput,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_category_id(&input.id)?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&input.idempotency_key),
            UpdateCategory::new(id, input.name, input.color, input.icon),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn update_category(
    state: tauri::State<'_, AppState>,
    input: UpdateCategoryInput,
) -> Result<MutationResult, IpcError> {
    update_category_impl(state.inner(), input)
}

/// Re-parent a user category, or make it a top-level group (`new_parent_id` null)
/// (ADR 0030, personal-cfo-bac). Cycles and system categories are rejected.
pub fn move_category_impl(
    state: &AppState,
    input: MoveCategoryInput,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_category_id(&input.id)?;
        let new_parent_id = match input.new_parent_id.as_deref() {
            Some(p) => Some(parse_category_id(p)?),
            None => None,
        };
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&input.idempotency_key),
            MoveCategory::new(id, new_parent_id),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn move_category(
    state: tauri::State<'_, AppState>,
    input: MoveCategoryInput,
) -> Result<MutationResult, IpcError> {
    move_category_impl(state.inner(), input)
}

/// Archive (hide) a category — system or user (ADR 0030, personal-cfo-bac).
pub fn archive_category_impl(
    state: &AppState,
    category_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_category_id(&category_id)?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            ArchiveCategory::new(id),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn archive_category(
    state: tauri::State<'_, AppState>,
    category_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    archive_category_impl(state.inner(), category_id, idempotency_key)
}

/// Un-archive a previously hidden category (ADR 0030, personal-cfo-bac).
pub fn reinstate_category_impl(
    state: &AppState,
    category_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_category_id(&category_id)?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            ReinstateCategory::new(id),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn reinstate_category(
    state: tauri::State<'_, AppState>,
    category_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    reinstate_category_impl(state.inner(), category_id, idempotency_key)
}

/// Every active Money Inbox item — the triage surface for import/commit
/// exceptions the pipeline could not auto-resolve (ADR 0014 §7, personal-cfo-dsq).
pub fn money_inbox_list_impl(state: &AppState) -> Result<Vec<MoneyInboxItemDto>, IpcError> {
    with_kernel(state, |kernel| {
        Ok(kernel
            .money_inbox_list()?
            .into_iter()
            .map(MoneyInboxItemDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn money_inbox_list(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<MoneyInboxItemDto>, IpcError> {
    money_inbox_list_impl(state.inner())
}

/// Bulk-accept the low-confidence-category review queue (ADR 0030 addendum,
/// personal-cfo-j5ij): mark every queued transaction reviewed (keeping its rule category),
/// clearing them from the Money Inbox. Returns the number accepted.
pub fn accept_low_confidence_categories_impl(
    state: &AppState,
    idempotency_key: String,
) -> Result<u32, IpcError> {
    with_kernel(state, |kernel| {
        Ok(kernel.accept_low_confidence_categories(&user_meta(&idempotency_key))?)
    })
}

#[tauri::command]
#[specta::specta]
pub fn accept_low_confidence_categories(
    state: tauri::State<'_, AppState>,
    idempotency_key: String,
) -> Result<u32, IpcError> {
    accept_low_confidence_categories_impl(state.inner(), idempotency_key)
}

// ---- mark_inbox_reviewed_bulk (personal-cfo-4d8.25.16) ----------------------

/// Bulk mark an explicit transaction set reviewed in ONE round-trip: the kernel
/// dispatches one audited `MarkReviewed` per id, all sharing the seed's correlation id
/// (the `accept_low_confidence_categories` shape). Returns the number marked.
pub fn mark_inbox_reviewed_bulk_impl(
    state: &AppState,
    idempotency_key: String,
    transaction_ids: Vec<String>,
) -> Result<u32, IpcError> {
    let ids = transaction_ids
        .iter()
        .map(|id| parse_transaction_id(id))
        .collect::<Result<Vec<_>, _>>()?;
    with_kernel(state, |kernel| {
        Ok(kernel.mark_transactions_reviewed_bulk(&user_meta(&idempotency_key), &ids)?)
    })
}

#[tauri::command]
#[specta::specta]
pub fn mark_inbox_reviewed_bulk(
    state: tauri::State<'_, AppState>,
    idempotency_key: String,
    transaction_ids: Vec<String>,
) -> Result<u32, IpcError> {
    mark_inbox_reviewed_bulk_impl(state.inner(), idempotency_key, transaction_ids)
}

// ---- transaction_rows_by_ids (personal-cfo-4d8.25.15) -----------------------

/// The row DTOs for an explicit id set — resolves Money Inbox items outside the
/// recent-window list for selection, bulk actions, and Card Review. Unknown or voided
/// ids are absent from the result.
pub fn transaction_rows_by_ids_impl(
    state: &AppState,
    transaction_ids: Vec<String>,
) -> Result<Vec<TransactionRowDto>, IpcError> {
    let ids = transaction_ids
        .iter()
        .map(|id| parse_transaction_id(id))
        .collect::<Result<Vec<_>, _>>()?;
    with_kernel(state, |kernel| {
        Ok(kernel
            .transactions_by_ids(&ids)?
            .into_iter()
            .map(TransactionRowDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn transaction_rows_by_ids(
    state: tauri::State<'_, AppState>,
    transaction_ids: Vec<String>,
) -> Result<Vec<TransactionRowDto>, IpcError> {
    transaction_rows_by_ids_impl(state.inner(), transaction_ids)
}

/// Money Inbox "import anyway": force-commit a flagged staged transaction to the
/// ledger despite the suspected duplicate (ADR 0014 §7, personal-cfo-asqy). The
/// committed row leaves `flagged`, so the inbox item clears on the next rebuild.
pub fn import_staged_anyway_impl(
    state: &AppState,
    staged_transaction_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_staged_transaction_id(&staged_transaction_id)?;
        Ok(
            match kernel.import_staged_anyway(user_meta(&idempotency_key), id)? {
                StagedDecision::Committed(outcome) => outcome.into(),
                // A crash had left the commit done and the staged row unmarked; the retry finished
                // the bookkeeping. Nothing new was written to the ledger: a replay.
                StagedDecision::AlreadyCommitted
                | StagedDecision::Flagged
                | StagedDecision::Held => MutationResult {
                    op_seq: 0,
                    replayed: true,
                },
            },
        )
    })
}

#[tauri::command]
#[specta::specta]
pub fn import_staged_anyway(
    state: tauri::State<'_, AppState>,
    staged_transaction_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    import_staged_anyway_impl(state.inner(), staged_transaction_id, idempotency_key)
}

/// Money Inbox "skip": mark a flagged staged transaction skipped without a ledger
/// write (ADR 0014 §7, personal-cfo-asqy). The skipped row leaves `flagged`, so
/// the inbox item clears on the next rebuild.
pub fn skip_staged_transaction_impl(
    state: &AppState,
    staged_transaction_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    // A skip touches only this device's staging rows, so it writes no operation-log entry and has
    // no sequence number: the result reports 0, and the idempotency key is not needed (skipping a
    // row that is already skipped does nothing).
    let _ = idempotency_key;
    with_kernel(state, |kernel| {
        let id = parse_staged_transaction_id(&staged_transaction_id)?;
        kernel.skip_staged(id)?;
        Ok(MutationResult {
            op_seq: 0,
            replayed: false,
        })
    })
}

#[tauri::command]
#[specta::specta]
pub fn skip_staged_transaction(
    state: tauri::State<'_, AppState>,
    staged_transaction_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    skip_staged_transaction_impl(state.inner(), staged_transaction_id, idempotency_key)
}

/// Answer a restore question (`personal-cfo-0g528.3`, S3c; ADR 0074 Addendum J items 5 and 9): restore
/// the voided rows, leave them voided, or import a held upload over them. The question's id and
/// generation come from its Money Inbox item, and the answer applies only while the question is still
/// pending at that generation (otherwise the result says it did not win).
pub fn answer_restore_question_impl(
    state: &AppState,
    question_id: String,
    generation: u32,
    answer: RestoreAnswerDto,
    idempotency_key: String,
) -> Result<RestoreAnswerResultDto, IpcError> {
    with_kernel(state, |kernel| {
        let id = Uuid::parse_str(question_id.trim()).map_err(|_| {
            IpcError::Validation(format!("not a valid restore question id: {question_id:?}"))
        })?;
        let answer = match answer {
            RestoreAnswerDto::Restore => RestoreAnswer::Restore,
            RestoreAnswerDto::Dismiss => RestoreAnswer::Dismiss,
            RestoreAnswerDto::ImportAnyway { batch_id } => RestoreAnswer::ImportAnyway {
                batch: parse_source_batch_id(&batch_id)?,
            },
        };
        let result =
            kernel.answer_restore_question(user_meta(&idempotency_key), id, generation, answer)?;
        Ok(RestoreAnswerResultDto {
            won: result.won,
            committed: result.committed,
            skipped: result.skipped,
        })
    })
}

#[tauri::command]
#[specta::specta]
pub fn answer_restore_question(
    state: tauri::State<'_, AppState>,
    question_id: String,
    generation: u32,
    answer: RestoreAnswerDto,
    idempotency_key: String,
) -> Result<RestoreAnswerResultDto, IpcError> {
    answer_restore_question_impl(
        state.inner(),
        question_id,
        generation,
        answer,
        idempotency_key,
    )
}

/// Settle a restore question that was answered without this device's upload: skip the upload's held
/// rows so nothing stays staged. Returns how many rows it skipped. Device-local.
pub fn settle_answered_restore_question_impl(
    state: &AppState,
    question_id: String,
) -> Result<u32, IpcError> {
    with_kernel(state, |kernel| {
        let id = Uuid::parse_str(question_id.trim()).map_err(|_| {
            IpcError::Validation(format!("not a valid restore question id: {question_id:?}"))
        })?;
        Ok(kernel.settle_answered_restore_question(id)?)
    })
}

#[tauri::command]
#[specta::specta]
pub fn settle_answered_restore_question(
    state: tauri::State<'_, AppState>,
    question_id: String,
) -> Result<u32, IpcError> {
    settle_answered_restore_question_impl(state.inner(), question_id)
}

/// Snooze a Money Inbox item until `until_date` (`YYYY-MM-DD`) — hide it from the
/// default list until then (ADR 0014 §7, personal-cfo-ci71). Device-local, so it writes no
/// operation-log entry: the result reports 0 and the idempotency key is not needed (a snooze
/// is latest-wins).
pub fn snooze_inbox_item_impl(
    state: &AppState,
    item_id: String,
    until_date: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    let _ = idempotency_key;
    with_kernel(state, |kernel| {
        let id = Uuid::parse_str(item_id.trim())
            .map_err(|_| IpcError::Validation(format!("not a valid inbox item id: {item_id:?}")))?;
        let until = NaiveDate::parse_from_str(until_date.trim(), "%Y-%m-%d")
            .map_err(|_| IpcError::Validation(format!("not a valid date: {until_date:?}")))?;
        kernel.snooze_inbox_item(id, until)?;
        Ok(MutationResult {
            op_seq: 0,
            replayed: false,
        })
    })
}

#[tauri::command]
#[specta::specta]
pub fn snooze_inbox_item(
    state: tauri::State<'_, AppState>,
    item_id: String,
    until_date: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    snooze_inbox_item_impl(state.inner(), item_id, until_date, idempotency_key)
}

/// Dismiss a Money Inbox item with a typed `reason` (ADR 0014 §7, personal-cfo-ci71).
/// Device-local like the snooze: the result reports 0 and the idempotency key is not needed.
pub fn dismiss_inbox_item_impl(
    state: &AppState,
    item_id: String,
    reason: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    let _ = idempotency_key;
    with_kernel(state, |kernel| {
        let id = Uuid::parse_str(item_id.trim())
            .map_err(|_| IpcError::Validation(format!("not a valid inbox item id: {item_id:?}")))?;
        kernel.dismiss_inbox_item(id, &reason)?;
        Ok(MutationResult {
            op_seq: 0,
            replayed: false,
        })
    })
}

#[tauri::command]
#[specta::specta]
pub fn dismiss_inbox_item(
    state: tauri::State<'_, AppState>,
    item_id: String,
    reason: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    dismiss_inbox_item_impl(state.inner(), item_id, reason, idempotency_key)
}

/// Dismiss a recurring-bill SUGGESTION (ADR 0046, personal-cfo-4d8.24.6): record a
/// `(merchant_key, currency)` suppression at the dismissed amount + cadence so detection
/// stops offering it until the pattern materially changes (amount outside the band, or a
/// different cadence). Idempotent per key; latest dismiss wins.
pub fn dismiss_recurring_suggestion_impl(
    state: &AppState,
    input: DismissRecurringSuggestionInput,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&input.idempotency_key),
            DismissRecurringSuggestion::new(
                input.merchant_key,
                input.currency,
                input.amount_minor,
                input.frequency,
                input.reason,
            ),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn dismiss_recurring_suggestion(
    state: tauri::State<'_, AppState>,
    input: DismissRecurringSuggestionInput,
) -> Result<MutationResult, IpcError> {
    dismiss_recurring_suggestion_impl(state.inner(), input)
}

/// Edit an existing manual recurring bill (rewrites its recurring event + bill
/// contract and refreshes the commitments projection).
pub fn update_recurring_bill_impl(
    state: &AppState,
    input: UpdateRecurringBillInput,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let command = UpdateRecurringBill::new(
            input.bill_id()?,
            input.name.clone(),
            input.amount()?,
            input.bill_type()?,
            input.frequency()?,
            input.anchor()?,
            input.autopay_account_id()?,
            input.description(),
        );
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&input.idempotency_key),
            command,
        ))?;
        // Apply the autopay intent when the caller provides it (ADR 0041). The bill form always
        // sends the current value, so an edit re-affirms it (idempotent); a caller that omits it
        // leaves autopay untouched.
        if let Some(autopay) = input.autopay {
            kernel.dispatch(CommandEnvelope::new(
                user_meta(""),
                SetBillAutopay::new(input.bill_id()?, autopay),
            ))?;
        }
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn update_recurring_bill(
    state: tauri::State<'_, AppState>,
    input: UpdateRecurringBillInput,
) -> Result<MutationResult, IpcError> {
    update_recurring_bill_impl(state.inner(), input)
}

/// Delete a manual recurring bill (removes its recurring event + bill contract and
/// refreshes the commitments projection).
pub fn delete_recurring_bill_impl(
    state: &AppState,
    bill_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_recurring_event_id(&bill_id)?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            DeleteRecurringBill::new(id),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn delete_recurring_bill(
    state: tauri::State<'_, AppState>,
    bill_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    delete_recurring_bill_impl(state.inner(), bill_id, idempotency_key)
}

/// Reinstate a deleted manual recurring bill (personal-cfo-egn67): the undo of
/// `delete_recurring_bill`, which tombstones rather than removes the bill.
pub fn reinstate_recurring_bill_impl(
    state: &AppState,
    bill_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_recurring_event_id(&bill_id)?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            ReinstateRecurringBill::new(id),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn reinstate_recurring_bill(
    state: tauri::State<'_, AppState>,
    bill_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    reinstate_recurring_bill_impl(state.inner(), bill_id, idempotency_key)
}

/// Archive a recurring bill (personal-cfo-4d8.2): soft-hide it — it leaves the
/// active list + forecast but is retained (with its dates) and restorable.
pub fn archive_recurring_bill_impl(
    state: &AppState,
    bill_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_recurring_event_id(&bill_id)?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            ArchiveRecurringBill::new(id),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn archive_recurring_bill(
    state: tauri::State<'_, AppState>,
    bill_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    archive_recurring_bill_impl(state.inner(), bill_id, idempotency_key)
}

/// Restore a previously archived recurring bill (personal-cfo-4d8.2).
pub fn restore_recurring_bill_impl(
    state: &AppState,
    bill_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_recurring_event_id(&bill_id)?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            RestoreRecurringBill::new(id),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn restore_recurring_bill(
    state: tauri::State<'_, AppState>,
    bill_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    restore_recurring_bill_impl(state.inner(), bill_id, idempotency_key)
}

// ---- settings: base/reporting currency (personal-cfo-p5g / -4d8.1) ----------

/// The vault's base/reporting currency code, defaulting to `"USD"` when it has
/// never been set. New account/income/bill forms default to this instead of
/// forcing a per-entry currency pick (personal-cfo-4d8.1).
pub fn base_currency_impl(state: &AppState) -> Result<String, IpcError> {
    with_kernel(state, |kernel| {
        Ok(kernel
            .get_setting(REPORTING_CURRENCY_KEY)?
            .unwrap_or_else(|| "USD".to_owned()))
    })
}

#[tauri::command]
#[specta::specta]
pub fn base_currency(state: tauri::State<'_, AppState>) -> Result<String, IpcError> {
    base_currency_impl(state.inner())
}

/// Set the vault's base/reporting currency. The code is validated against the
/// supported set and stored canonically (e.g. `"usd"` → `"USD"`).
pub fn set_base_currency_impl(state: &AppState, code: String) -> Result<(), IpcError> {
    let currency = parse_currency(&code)?;
    with_kernel(state, |kernel| {
        kernel.set_user_setting(REPORTING_CURRENCY_KEY, currency.code())?;
        Ok(())
    })
}

#[tauri::command]
#[specta::specta]
pub fn set_base_currency(state: tauri::State<'_, AppState>, code: String) -> Result<(), IpcError> {
    set_base_currency_impl(state.inner(), code)
}

// ---- manual future entries (personal-cfo-q6gh) -----------------------------
//
// Forecast inputs (5u2 assumption events), not ledger writes, so — like the
// settings commands — they use the direct-write `with_kernel` shape, not the
// `WriteCommand` bus.

/// Parse a UUID string id (an assumption-event id) into a [`Uuid`].
fn parse_uuid(raw: &str) -> Result<Uuid, IpcError> {
    Uuid::parse_str(raw.trim()).map_err(|_| IpcError::Validation(format!("not a valid id: {raw}")))
}

/// Parse a scenario lifecycle token (`draft` / `active` / `archived`).
fn parse_scenario_status(raw: &str) -> Result<ScenarioStatus, IpcError> {
    ScenarioStatus::from_token(raw.trim())
        .ok_or_else(|| IpcError::Validation(format!("not a valid scenario status: {raw}")))
}

/// Create a manual future entry — a one-time signed cash event on a date.
pub fn create_manual_future_entry_impl(
    state: &AppState,
    input: CreateManualFutureEntryInput,
) -> Result<ManualFutureEntryDto, IpcError> {
    let amount = input.amount.to_money()?;
    let occurs_on = input.occurs_on()?;
    let account_id = parse_optional_account(&input.account_id)?;
    let id = Uuid::now_v7();
    with_kernel(state, |kernel| {
        kernel.record_manual_entry(id, amount, occurs_on, &input.label, account_id)?;
        Ok(ManualFutureEntryDto {
            id: id.to_string(),
            amount: MoneyDto::from(amount),
            date: occurs_on.to_string(),
            label: input.label.clone(),
            account_id: account_id.map(|a| a.to_string()),
            // A just-created/edited entry has not been through the matcher.
            matched_transaction_id: None,
        })
    })
}

/// Parse an optional account-id string (blank ⇒ `None`, invalid ⇒ a validation error).
fn parse_optional_account(raw: &Option<String>) -> Result<Option<Uuid>, IpcError> {
    raw.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(parse_uuid)
        .transpose()
}

#[tauri::command]
#[specta::specta]
pub fn create_manual_future_entry(
    state: tauri::State<'_, AppState>,
    input: CreateManualFutureEntryInput,
) -> Result<ManualFutureEntryDto, IpcError> {
    create_manual_future_entry_impl(state.inner(), input)
}

/// List the active manual future entries (oldest first).
pub fn manual_future_entry_list_impl(
    state: &AppState,
) -> Result<Vec<ManualFutureEntryDto>, IpcError> {
    with_kernel(state, |kernel| {
        Ok(kernel
            .manual_entries()?
            .into_iter()
            .map(ManualFutureEntryDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn manual_future_entry_list(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<ManualFutureEntryDto>, IpcError> {
    manual_future_entry_list_impl(state.inner())
}

/// Edit a manual future entry: record a replacement that supersedes the prior one
/// (no silent mutation; history retained).
pub fn update_manual_future_entry_impl(
    state: &AppState,
    input: UpdateManualFutureEntryInput,
) -> Result<ManualFutureEntryDto, IpcError> {
    let prior = parse_uuid(&input.id)?;
    let amount = input.amount.to_money()?;
    let occurs_on = input.occurs_on()?;
    let account_id = parse_optional_account(&input.account_id)?;
    let id = Uuid::now_v7();
    with_kernel(state, |kernel| {
        kernel.supersede_manual_entry(prior, id, amount, occurs_on, &input.label, account_id)?;
        Ok(ManualFutureEntryDto {
            id: id.to_string(),
            amount: MoneyDto::from(amount),
            date: occurs_on.to_string(),
            label: input.label.clone(),
            account_id: account_id.map(|a| a.to_string()),
            // A just-created/edited entry has not been through the matcher.
            matched_transaction_id: None,
        })
    })
}

#[tauri::command]
#[specta::specta]
pub fn update_manual_future_entry(
    state: tauri::State<'_, AppState>,
    input: UpdateManualFutureEntryInput,
) -> Result<ManualFutureEntryDto, IpcError> {
    update_manual_future_entry_impl(state.inner(), input)
}

/// Delete a manual future entry: clear it (the row is retained, just deactivated).
pub fn delete_manual_future_entry_impl(state: &AppState, id: String) -> Result<(), IpcError> {
    let id = parse_uuid(&id)?;
    with_kernel(state, |kernel| {
        kernel.clear_assumption_event(id)?;
        Ok(())
    })
}

#[tauri::command]
#[specta::specta]
pub fn delete_manual_future_entry(
    state: tauri::State<'_, AppState>,
    id: String,
) -> Result<(), IpcError> {
    delete_manual_future_entry_impl(state.inner(), id)
}

// ===== Scenarios + forecast assumptions (ADR 0026 §5, personal-cfo-6zep) =====
//
// A scenario is a named overlay (0mg `scenarios` row + scenario-scoped 5u2
// assumption events); a forecast assumption is one such event (addition,
// modification, or removal). Both are forecast inputs, not ledger writes, so they
// use the direct-write `with_kernel` shape (the q6gh manual-entry template).

/// Create a scenario (status `draft`) and return it.
pub fn create_scenario_impl(
    state: &AppState,
    input: CreateScenarioInput,
) -> Result<ScenarioDto, IpcError> {
    let id = Uuid::now_v7();
    with_kernel(state, |kernel| {
        kernel.create_scenario(&NewScenario {
            id,
            name: input.name.clone(),
            description: input.description.clone(),
        })?;
        let view = kernel
            .scenario(id)?
            .ok_or_else(|| IpcError::Persistence("scenario was not recorded".to_owned()))?;
        Ok(ScenarioDto::from(view))
    })
}

#[tauri::command]
#[specta::specta]
pub fn create_scenario(
    state: tauri::State<'_, AppState>,
    input: CreateScenarioInput,
) -> Result<ScenarioDto, IpcError> {
    create_scenario_impl(state.inner(), input)
}

/// List all scenarios, oldest first.
pub fn scenario_list_impl(state: &AppState) -> Result<Vec<ScenarioDto>, IpcError> {
    with_kernel(state, |kernel| {
        Ok(kernel
            .list_scenarios()?
            .into_iter()
            .map(ScenarioDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn scenario_list(state: tauri::State<'_, AppState>) -> Result<Vec<ScenarioDto>, IpcError> {
    scenario_list_impl(state.inner())
}

/// Update a scenario's lifecycle status (draft → active → archived).
pub fn update_scenario_impl(
    state: &AppState,
    input: UpdateScenarioInput,
) -> Result<ScenarioDto, IpcError> {
    let id = parse_uuid(&input.id)?;
    let status = parse_scenario_status(&input.status)?;
    with_kernel(state, |kernel| {
        if let Some(name) = &input.name {
            kernel.rename_scenario(id, name)?;
        }
        kernel.set_scenario_status(id, status)?;
        let view = kernel
            .scenario(id)?
            .ok_or_else(|| IpcError::Validation(format!("no scenario with id {}", input.id)))?;
        Ok(ScenarioDto::from(view))
    })
}

#[tauri::command]
#[specta::specta]
pub fn update_scenario(
    state: tauri::State<'_, AppState>,
    input: UpdateScenarioInput,
) -> Result<ScenarioDto, IpcError> {
    update_scenario_impl(state.inner(), input)
}

/// Delete a scenario: a tombstone, so it neither appears nor affects any forecast, while its
/// events stay in the vault (ADR 0074 Addendum H).
pub fn delete_scenario_impl(state: &AppState, id: String) -> Result<(), IpcError> {
    let id = parse_uuid(&id)?;
    with_kernel(state, |kernel| {
        kernel.delete_scenario(id)?;
        Ok(())
    })
}

#[tauri::command]
#[specta::specta]
pub fn delete_scenario(state: tauri::State<'_, AppState>, id: String) -> Result<(), IpcError> {
    delete_scenario_impl(state.inner(), id)
}

/// Spend rolled up by category over a date range (ADR 0052, personal-cfo-4d8.27.8.2).
pub fn spend_by_category_impl(
    state: &AppState,
    input: SpendByCategoryInput,
) -> Result<SpendBreakdownDto, IpcError> {
    let from = super::dto::parse_iso_date(&input.from)?;
    let to = super::dto::parse_iso_date(&input.to)?;
    if to < from {
        return Err(IpcError::Validation(
            "the end date must be on or after the start date".to_owned(),
        ));
    }
    let parent = parse_opt_uuid(input.parent_id.as_deref())?;
    // The list's facets, so the chart counts exactly the rows the list would show
    // (ADR 0052 §2). The category facet is absent by design — it is `parent` above.
    let filters = SpendFilters {
        query: input.query,
        account_ids: input
            .account_ids
            .iter()
            .map(|raw| raw.trim())
            .filter(|raw| !raw.is_empty())
            .map(parse_uuid)
            .collect::<Result<Vec<_>, _>>()?,
        tag_id: parse_opt_uuid(input.tag_id.as_deref())?,
        unreviewed_only: input.unreviewed_only,
    };
    with_kernel(state, |kernel| {
        let currency = kernel
            .get_setting(REPORTING_CURRENCY_KEY)?
            .unwrap_or_else(|| "USD".to_owned());
        Ok(SpendBreakdownDto::from(kernel.spend_by_category(
            from, to, parent, &currency, &filters,
        )?))
    })
}

#[tauri::command]
#[specta::specta]
pub fn spend_by_category(
    state: tauri::State<'_, AppState>,
    input: SpendByCategoryInput,
) -> Result<SpendBreakdownDto, IpcError> {
    spend_by_category_impl(state.inner(), input)
}

/// Archive a scenario, keeping its events (ADR 0051 §1). Reversible via `update_scenario`.
pub fn archive_scenario_impl(state: &AppState, id: String) -> Result<(), IpcError> {
    let id = parse_uuid(&id)?;
    with_kernel(state, |kernel| {
        kernel.archive_scenario(id)?;
        Ok(())
    })
}

#[tauri::command]
#[specta::specta]
pub fn archive_scenario(state: tauri::State<'_, AppState>, id: String) -> Result<(), IpcError> {
    archive_scenario_impl(state.inner(), id)
}

/// Promote a scenario's active events into base (ADR 0055 §1, personal-cfo-4d8.27.6.3).
///
/// This is the one scenario operation that changes the household's real forecast. It
/// promotes EVENTS; it never rewrites bills, income sources, or any ledger row.
pub fn apply_scenario_impl(state: &AppState, id: String) -> Result<(), IpcError> {
    let id = parse_uuid(&id)?;
    with_kernel(state, |kernel| {
        kernel.dispatch(CommandEnvelope::new(
            // A FRESH key per invocation, deliberately. A key derived from the scenario
            // id would be stable, and `find_by_idempotency_key` replays a known key —
            // so after apply → revert, a second apply would be memoized as a replay and
            // silently do nothing. Double-apply is already prevented where it belongs:
            // the db-worker rejects a scenario that is already applied (ADR 0055).
            user_meta(""),
            ApplyScenario::new(id),
        ))?;
        Ok(())
    })
}

#[tauri::command]
#[specta::specta]
pub fn apply_scenario(state: tauri::State<'_, AppState>, id: String) -> Result<(), IpcError> {
    apply_scenario_impl(state.inner(), id)
}

/// What undoing an apply would do, for the confirmation (ADR 0055 §5, personal-cfo-5ie.12): the
/// changes made to the promoted items since, a later apply that has to be undone first, and the
/// ids to send back with the undo.
pub fn scenario_revert_preview_impl(
    state: &AppState,
    id: String,
) -> Result<RevertPreviewDto, IpcError> {
    let id = parse_uuid(&id)?;
    with_kernel(state, |kernel| {
        Ok(RevertPreviewDto::from(kernel.revert_preview(id)?))
    })
}

#[tauri::command]
#[specta::specta]
pub fn scenario_revert_preview(
    state: tauri::State<'_, AppState>,
    id: String,
) -> Result<RevertPreviewDto, IpcError> {
    scenario_revert_preview_impl(state.inner(), id)
}

/// The applied scenarios that were deleted afterwards, so the apply can still be undone
/// (personal-cfo-5ie.12).
pub fn scenario_deleted_applied_list_impl(state: &AppState) -> Result<Vec<ScenarioDto>, IpcError> {
    with_kernel(state, |kernel| {
        Ok(kernel
            .deleted_applied_scenarios()?
            .into_iter()
            .map(ScenarioDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn scenario_deleted_applied_list(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<ScenarioDto>, IpcError> {
    scenario_deleted_applied_list_impl(state.inner())
}

/// Undo an apply and the changes made to its promoted items since (ADR 0055 §5, personal-cfo-5ie.12):
/// clear the promoted base events and those changes, and restore whatever they superseded. An
/// error on a scenario that is not applied, deliberately.
///
/// `confirmed_descendants` is the list the confirmation showed, sent back unchanged: the command
/// compares it with the changes on the base and refuses, writing nothing, if they differ.
pub fn revert_scenario_apply_impl(
    state: &AppState,
    id: String,
    confirmed_descendants: Vec<String>,
) -> Result<(), IpcError> {
    let id = parse_uuid(&id)?;
    let confirmed = confirmed_descendants
        .iter()
        .map(|raw| parse_uuid(raw))
        .collect::<Result<Vec<_>, _>>()?;
    with_kernel(state, |kernel| {
        kernel.dispatch(CommandEnvelope::new(
            // Fresh per invocation, for the same reason as apply above: revert → apply →
            // revert must work, and the "not applied" guard is what makes a double-revert
            // safe.
            user_meta(""),
            RevertScenarioApply::new(id, confirmed),
        ))?;
        Ok(())
    })
}

#[tauri::command]
#[specta::specta]
pub fn revert_scenario_apply(
    state: tauri::State<'_, AppState>,
    id: String,
    confirmed_descendants: Vec<String>,
) -> Result<(), IpcError> {
    revert_scenario_apply_impl(state.inner(), id, confirmed_descendants)
}

/// Clone a scenario into a new draft with a copy of its events (ADR 0051 §2).
pub fn clone_scenario_impl(
    state: &AppState,
    input: CloneScenarioInput,
) -> Result<String, IpcError> {
    let id = parse_uuid(&input.id)?;
    with_kernel(state, |kernel| {
        Ok(kernel.clone_scenario(id, &input.name)?.to_string())
    })
}

#[tauri::command]
#[specta::specta]
pub fn clone_scenario(
    state: tauri::State<'_, AppState>,
    input: CloneScenarioInput,
) -> Result<String, IpcError> {
    clone_scenario_impl(state.inner(), input)
}

/// Set or clear a scenario's expiry date (ADR 0051 §3).
pub fn set_scenario_expiry_impl(
    state: &AppState,
    input: SetScenarioExpiryInput,
) -> Result<(), IpcError> {
    let id = parse_uuid(&input.id)?;
    with_kernel(state, |kernel| {
        kernel.set_scenario_expiry(id, input.expires_on.as_deref())?;
        Ok(())
    })
}

#[tauri::command]
#[specta::specta]
pub fn set_scenario_expiry(
    state: tauri::State<'_, AppState>,
    input: SetScenarioExpiryInput,
) -> Result<(), IpcError> {
    set_scenario_expiry_impl(state.inner(), input)
}

/// Create a forecast assumption event (addition, modification, or removal), base
/// or scenario-scoped, and return the stored event.
pub fn create_forecast_assumption_impl(
    state: &AppState,
    input: CreateForecastAssumptionInput,
) -> Result<AssumptionEventDto, IpcError> {
    let id = Uuid::now_v7();
    let spec = input.to_spec(id)?;
    let scenario = spec.scenario_id;
    with_kernel(state, |kernel| {
        kernel.record_forecast_assumption(&spec)?;
        let view = kernel
            .active_assumption_events(scenario)?
            .into_iter()
            .find(|e| e.id == id)
            .ok_or_else(|| IpcError::Persistence("assumption was not recorded".to_owned()))?;
        Ok(AssumptionEventDto::from(view))
    })
}

#[tauri::command]
#[specta::specta]
pub fn create_forecast_assumption(
    state: tauri::State<'_, AppState>,
    input: CreateForecastAssumptionInput,
) -> Result<AssumptionEventDto, IpcError> {
    create_forecast_assumption_impl(state.inner(), input)
}

/// List the active forecast assumption events for a scenario: `None`/blank = the
/// base assumptions; a scenario id = exactly that scenario's events.
pub fn forecast_assumption_list_impl(
    state: &AppState,
    scenario_id: Option<String>,
) -> Result<Vec<AssumptionEventDto>, IpcError> {
    let scenario = parse_opt_uuid(scenario_id.as_deref())?;
    with_kernel(state, |kernel| {
        Ok(kernel
            .active_assumption_events(scenario)?
            .into_iter()
            .map(AssumptionEventDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn forecast_assumption_list(
    state: tauri::State<'_, AppState>,
    scenario_id: Option<String>,
) -> Result<Vec<AssumptionEventDto>, IpcError> {
    forecast_assumption_list_impl(state.inner(), scenario_id)
}

/// Delete a forecast assumption event: clear it (the row is retained, just
/// deactivated).
pub fn delete_forecast_assumption_impl(state: &AppState, id: String) -> Result<(), IpcError> {
    let id = parse_uuid(&id)?;
    with_kernel(state, |kernel| {
        kernel.clear_assumption_event(id)?;
        Ok(())
    })
}

#[tauri::command]
#[specta::specta]
pub fn delete_forecast_assumption(
    state: tauri::State<'_, AppState>,
    id: String,
) -> Result<(), IpcError> {
    delete_forecast_assumption_impl(state.inner(), id)
}

// ===== Balance assertions (ADR 0027, personal-cfo-ueg6) =====
//
// The additive set-balance: assert an account's balance directly (no transaction),
// stored as a manual balance observation. It is a `WriteCommand::RecordBalanceAssertion` on
// the database worker's bus, written under the caller's idempotency key (ADR 0012).

/// Assert an account's balance directly as of a date (no transaction). Returns the
/// new assertion-anchored balance and the still-unexplained adjustment.
///
/// Once the assertion has committed this never reports failure: the balance and the plug are read
/// back afterwards, and when EITHER read fails both are `None` in an `Ok` result (the unconfirmed
/// view) rather than turning a saved assertion into an error, or a failed gap read into "no gap".
/// Repeating the same key writes nothing new.
pub fn assert_balance_impl(
    state: &AppState,
    input: AssertBalanceInput,
) -> Result<AssertBalanceResult, IpcError> {
    let account = input.account()?;
    let amount = input.amount.to_money()?;
    let as_of = input.as_of()?;
    let id = Uuid::now_v7();
    with_kernel(state, |kernel| {
        kernel.record_balance_assertion_keyed(
            &input.idempotency_key,
            id,
            account,
            amount,
            as_of,
        )?;
        // Committed. From here nothing may fail the call, and a read that fails leaves BOTH figures
        // unconfirmed rather than letting a failed gap read pass for "no gap".
        Ok(AssertBalanceResult::read_back(
            kernel.account_balance(account),
            || kernel.account_unexplained(account),
        ))
    })
}

#[tauri::command]
#[specta::specta]
pub fn assert_balance(
    state: tauri::State<'_, AppState>,
    input: AssertBalanceInput,
) -> Result<AssertBalanceResult, IpcError> {
    assert_balance_impl(state.inner(), input)
}

/// The still-unexplained adjustment ("plug") for an account, or null if it has no
/// balance assertion (or it is fully explained → 0).
pub fn account_unexplained_impl(
    state: &AppState,
    account_id: String,
) -> Result<Option<MoneyDto>, IpcError> {
    let account = parse_account_id(&account_id)?;
    with_kernel(state, |kernel| {
        Ok(kernel.account_unexplained(account)?.map(MoneyDto::from))
    })
}

#[tauri::command]
#[specta::specta]
pub fn account_unexplained(
    state: tauri::State<'_, AppState>,
    account_id: String,
) -> Result<Option<MoneyDto>, IpcError> {
    account_unexplained_impl(state.inner(), account_id)
}

/// Convert an account's unexplained adjustment into one real transaction (ADR 0027
/// §8, personal-cfo-dyy4) — the plug goes to zero. Rejected if already explained.
pub fn convert_unexplained_to_transaction_impl(
    state: &AppState,
    account_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    with_kernel(state, |kernel| {
        let id = parse_account_id(&account_id)?;
        let outcome = kernel.dispatch(CommandEnvelope::new(
            user_meta(&idempotency_key),
            ConvertUnexplainedToTransaction::new(id),
        ))?;
        Ok(outcome.into())
    })
}

#[tauri::command]
#[specta::specta]
pub fn convert_unexplained_to_transaction(
    state: tauri::State<'_, AppState>,
    account_id: String,
    idempotency_key: String,
) -> Result<MutationResult, IpcError> {
    convert_unexplained_to_transaction_impl(state.inner(), account_id, idempotency_key)
}

// ---- unconfirmed_past_due (personal-cfo-4d8.27.7.6) ------------------------

/// Obligations whose scheduled date has passed with nothing recorded against them.
///
/// Confirmation is proved by `confirmed_obligations`, never the instance row's status
/// (ADR 0058 §2) — a far-early or $0 confirm leaves that status stale, and listing an
/// already-confirmed occurrence would invite a second, duplicate payment.
pub fn unconfirmed_past_due_impl(
    state: &AppState,
) -> Result<Vec<UnconfirmedOccurrenceDto>, IpcError> {
    with_kernel(state, |kernel| {
        Ok(kernel
            .unconfirmed_past_due()?
            .into_iter()
            .map(UnconfirmedOccurrenceDto::from)
            .collect())
    })
}

#[tauri::command]
#[specta::specta]
pub fn unconfirmed_past_due(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<UnconfirmedOccurrenceDto>, IpcError> {
    unconfirmed_past_due_impl(state.inner())
}

// ---- connectors (personal-cfo-gglk, ADR 0060) ------------------------------
//
// The user-token connector tier made real: link stores the credential as a
// vault secret (ADR 0060 §1 — backup/restore round-trips the connection),
// sync rides the standard staged-ingestion pipeline with adapter provenance
// on source_batch/parser_run rows, and per-account since-watermarks advance
// only for windows the provider reported complete. Network calls run via
// spawn_blocking in the async wrappers and NEVER under the controller mutex.
//
// LEAK RULE: the credential is wrapped in `connector_core::Credential` the
// moment it leaves the DB and never appears in logs, errors, or DTOs.

use connector_core::{
    AccountType as ProviderAccountType, BillingPeriod as ProviderBillingPeriod,
    Connection as ProviderConnection, ConnectorAdapter, ConnectorError, ConnectorRegistration,
    Credential as ProviderCredential, CredentialTier as ProviderCredentialTier,
    LinkInput as ProviderLinkInput, LinkSession, Payer as ProviderPayer,
};
use finance_kernel::connector_currency_guard::{
    connector_currency_guard, ConnectorCurrencyRefusal,
};
use tauri::Manager as _;

use crate::ipc::dto::{
    ConnectorAccountLinkDto, ConnectorAccountTypeDto, ConnectorAdapterDto, ConnectorAttentionDto,
    ConnectorBillingPeriodDto, ConnectorCapabilitiesDto, ConnectorConnectionDto,
    ConnectorCreateMappedAccountInput, ConnectorCredentialTierDto, ConnectorDisclosureDto,
    ConnectorEconomicsDto, ConnectorEnterTokenInput, ConnectorExternalAccountDto, ConnectorFeedDto,
    ConnectorForgetInput, ConnectorLinkGuideDto, ConnectorLinkInput, ConnectorLinkResultDto,
    ConnectorPayerDto, ConnectorProviderSiteInput, ConnectorReferralDto,
    ConnectorSetAccountLinkInput, ConnectorSetAccountLinkResultDto,
    ConnectorSetRefreshCadenceInput, ConnectorSyncInput, ConnectorSyncResultDto,
};

/// Auto-sync debounce: a connection synced (or attempted) within this many
/// hours is skipped on vault open — the daily-batch Bridge and its ~24
/// requests/day budget make anything more frequent pure waste (ADR 0060 §4).
const CONNECTOR_SYNC_DEBOUNCE_HOURS: i64 = 6;

/// Registry lookup shape, injected so tests drive the mock adapter.
pub type ConnectorResolver = fn(&str) -> Option<&'static dyn ConnectorAdapter>;

/// The active vault's path — captured before any connector network call as
/// the vault-identity witness.
fn current_vault_path(state: &AppState) -> Result<std::path::PathBuf, IpcError> {
    Ok(state.lock_controller()?.path().to_path_buf())
}

/// `with_kernel`, but ABORTS if the active vault is no longer `expected` —
/// an in-flight connector operation (network walks take minutes) must never
/// write another vault's data (personal-cfo-gglk review: cross-vault bleed
/// via switch_vault mid-walk).
fn with_vault_bound<T>(
    state: &AppState,
    expected: &std::path::Path,
    f: impl FnOnce(&Kernel) -> Result<T, IpcError>,
) -> Result<T, IpcError> {
    let guard = state.lock_controller()?;
    if guard.path() != expected {
        return Err(IpcError::Unavailable(
            "the active vault changed during the connector operation — nothing was written"
                .to_owned(),
        ));
    }
    let kernel = guard.kernel().ok_or(IpcError::VaultLocked)?;
    f(kernel)
}

fn parse_connector_connection_id(raw: &str) -> Result<Uuid, IpcError> {
    Uuid::parse_str(raw).map_err(|_| IpcError::Validation(format!("invalid connection id {raw:?}")))
}

/// Map a link-time adapter failure onto the IPC error surface. Messages come
/// from the adapter, which is leak-safe by contract (no URLs, sanitized).
fn connector_link_error(err: &ConnectorError) -> IpcError {
    match err {
        ConnectorError::NeedsUserAction { code, message, .. } => {
            IpcError::Validation(format!("{code}: {message}"))
        }
        other => IpcError::Unavailable(other.to_string()),
    }
}

/// The boundary span for one connector operation (DoD §2.1): which adapter
/// and version ran, how long it took and how it ended — never the credential,
/// the setup token, or a provider URL.
fn connector_span(command: &'static str, adapter: &dyn ConnectorAdapter) -> tracing::Span {
    tracing::info_span!(
        "tauri_command",
        command_id = %Uuid::now_v7(),
        correlation_id = %Uuid::now_v7(),
        causation_id = "none",
        actor_type = "user",
        actor_id = "local-user",
        command,
        adapter_id = adapter.id(),
        adapter_version = %adapter.version(),
        duration_ms = tracing::field::Empty,
        outcome = tracing::field::Empty,
    )
}

fn finish_connector_span<T>(
    span: &tracing::Span,
    started_at: std::time::Instant,
    result: &Result<T, IpcError>,
) {
    let duration_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    let outcome = match result {
        Ok(_) => "success",
        Err(error) => ipc_error_code(error),
    };
    span.record("duration_ms", duration_ms);
    span.record("outcome", outcome);
    tracing::info!(duration_ms, outcome, "connector operation completed");
}

/// Link through an already-resolved adapter. Skips the registry's enabled
/// check — production goes through [`connector_link_registered_impl`]; this
/// entry point exists for tests that drive an unregistered mock adapter.
pub fn connector_link_impl(
    state: &AppState,
    adapter: &dyn ConnectorAdapter,
    input: ConnectorLinkInput,
) -> Result<ConnectorLinkResultDto, IpcError> {
    let started_at = std::time::Instant::now();
    let span = connector_span("connector_link", adapter);
    let _entered = span.enter();
    let result = connector_link_inner(state, adapter, input);
    finish_connector_span(&span, started_at, &result);
    result
}

fn connector_link_inner(
    state: &AppState,
    adapter: &dyn ConnectorAdapter,
    input: ConnectorLinkInput,
) -> Result<ConnectorLinkResultDto, IpcError> {
    // The witness is captured BEFORE the network claim: the credential must
    // land in the vault whose kernel initiated the link, never a vault the
    // user switched to mid-claim.
    let vault = current_vault_path(state)?;
    let session = adapter
        .link(&ProviderLinkInput {
            user_token: Some(ProviderCredential::new(input.setup_token)),
            params: std::collections::BTreeMap::new(),
        })
        .map_err(|e| connector_link_error(&e))?;
    let LinkSession::Established {
        credential,
        display_hint,
    } = session
    else {
        return Err(IpcError::Validation(
            "this adapter requires browser-based auth, which is not supported yet".to_owned(),
        ));
    };

    // Store FIRST: the setup token was single-use, so the claimed credential
    // must be durable before anything else can fail (a crash between claim
    // and store would waste the claim irrecoverably).
    let connection_id = Uuid::now_v7();
    with_vault_bound(state, &vault, |kernel| {
        kernel.create_connector_connection(
            connection_id,
            adapter.id(),
            credential.expose_secret(),
            display_hint.as_deref(),
        )?;
        // Its refresh job, at the provider's suggested cadence (lqk).
        crate::connector_refresh::ensure_refresh_job(
            kernel,
            connection_id,
            adapter.id(),
            chrono::Utc::now(),
        )?;
        Ok(())
    })?;

    // Best-effort account discovery (one request, outside the lock).
    let discovered = adapter.fetch_accounts(&ProviderConnection {
        credential: credential.clone(),
    });

    with_vault_bound(state, &vault, |kernel| {
        let mut accounts = Vec::new();
        let mut fetch_error = None;
        match &discovered {
            Ok(list) => {
                for acct in list {
                    let Some(external_id) = acct.external_id.as_deref() else {
                        continue;
                    };
                    kernel.upsert_connector_link(
                        connection_id,
                        external_id,
                        acct.external_name.as_deref(),
                        acct.currency.as_deref(),
                    )?;
                    accounts.push(ConnectorExternalAccountDto {
                        external_id: external_id.to_owned(),
                        external_name: acct.external_name.clone(),
                    });
                }
            }
            Err(err) => fetch_error = Some(err.to_string()),
        }
        Ok(ConnectorLinkResultDto {
            connection_id: connection_id.to_string(),
            display_hint: display_hint.clone(),
            accounts,
            fetch_error,
        })
    })
}

#[tauri::command]
#[specta::specta]
pub async fn connector_link(
    app: tauri::AppHandle,
    input: ConnectorLinkInput,
) -> Result<ConnectorLinkResultDto, IpcError> {
    // Network in spawn_blocking: a stalled provider must not freeze the UI.
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        connector_link_registered_impl(&state, connector_core::registration_by_id, input)
    })
    .await
    .map_err(|_| IpcError::Unavailable("connector task failed".to_owned()))?
}

/// Enter this device's token for a connection that arrived from another device (personal-cfo-07u).
/// The identity and its mapping already exist; only the local secret row is written, never a second
/// identity or mapping. The provider claim happens before anything is stored and the connection
/// must belong to the adapter. Refreshes never run for a connection without a token.
///
/// # Errors
/// `Validation` for an unknown or deleted connection, one that belongs to another provider, or a
/// token the provider refuses.
pub fn connector_enter_token_impl(
    state: &AppState,
    adapter: &dyn ConnectorAdapter,
    input: ConnectorEnterTokenInput,
) -> Result<(), IpcError> {
    let started_at = std::time::Instant::now();
    let span = connector_span("connector_enter_token", adapter);
    let _entered = span.enter();
    let result = connector_enter_token_inner(state, adapter, &input);
    finish_connector_span(&span, started_at, &result);
    result
}

fn connector_enter_token_inner(
    state: &AppState,
    adapter: &dyn ConnectorAdapter,
    input: &ConnectorEnterTokenInput,
) -> Result<(), IpcError> {
    let connection_id = parse_connector_connection_id(&input.connection_id)?;
    // Captured BEFORE the network claim, as in linking.
    let vault = current_vault_path(state)?;
    let state_here = with_kernel(state, |kernel| {
        Ok(kernel
            .connector_connections()?
            .into_iter()
            .find(|row| row.id == connection_id)
            .map(|row| (row.adapter_id == adapter.id(), row.has_secret)))
    })?;
    match state_here {
        None => {
            return Err(IpcError::Validation(
                "unknown connector connection".to_owned(),
            ))
        }
        Some((false, _)) => {
            return Err(IpcError::Validation(
                "this connection belongs to another provider".to_owned(),
            ))
        }
        // Refused BEFORE the provider claim, so a working token is never silently replaced and no
        // single-use setup token is spent on it.
        Some((true, true)) if !input.replace => {
            return Err(IpcError::Validation(
                "a token is already stored on this device for this connection".to_owned(),
            ))
        }
        Some((true, _)) => {}
    }
    let session = adapter
        .link(&ProviderLinkInput {
            user_token: Some(ProviderCredential::new(input.setup_token.clone())),
            params: std::collections::BTreeMap::new(),
        })
        .map_err(|e| connector_link_error(&e))?;
    let LinkSession::Established { credential, .. } = session else {
        return Err(IpcError::Validation(
            "this adapter requires browser-based auth, which is not supported yet".to_owned(),
        ));
    };
    // Store before anything else can fail: the setup token was single-use.
    with_vault_bound(state, &vault, |kernel| {
        if let Err(error) =
            kernel.set_connector_credential(connection_id, credential.expose_secret())
        {
            // The connection was deleted between the check and the store: the provider already
            // issued an access credential that nothing here holds.
            if !kernel.connector_connection_exists(connection_id)? {
                return Err(IpcError::Validation(
                    "the connection was deleted while the token was being claimed; revoke this \
                     app's access at the provider so the unused credential stops working"
                        .to_owned(),
                ));
            }
            return Err(error.into());
        }
        crate::connector_refresh::ensure_refresh_job(
            kernel,
            connection_id,
            adapter.id(),
            chrono::Utc::now(),
        )?;
        Ok(())
    })
}

/// Resolve the connection's provider through the registry (refusing a disabled one, ADR 0015 §6)
/// and enter the token. This is the path the `connector_enter_token` command takes.
///
/// # Errors
/// `Validation` for an unknown connection or an unknown or disabled provider; otherwise whatever
/// [`connector_enter_token_impl`] returns.
pub fn connector_enter_token_registered_impl(
    state: &AppState,
    resolve: ConnectorRegistrationResolver,
    input: ConnectorEnterTokenInput,
) -> Result<(), IpcError> {
    let connection_id = parse_connector_connection_id(&input.connection_id)?;
    let adapter_id = with_kernel(state, |kernel| {
        Ok(kernel
            .connector_connections()?
            .into_iter()
            .find(|row| row.id == connection_id)
            .map(|row| row.adapter_id))
    })?
    .ok_or_else(|| IpcError::Validation("unknown connector connection".to_owned()))?;
    let registration = resolve(&adapter_id)
        .ok_or_else(|| IpcError::Validation(format!("no connector adapter {adapter_id:?}")))?;
    if !registration.metadata.enabled {
        return Err(IpcError::Validation(format!(
            "connector {adapter_id:?} is not available yet"
        )));
    }
    connector_enter_token_impl(state, registration.adapter, input)
}

#[tauri::command]
#[specta::specta]
pub async fn connector_enter_token(
    app: tauri::AppHandle,
    input: ConnectorEnterTokenInput,
) -> Result<(), IpcError> {
    // Network in spawn_blocking: a stalled provider must not freeze the UI.
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        connector_enter_token_registered_impl(&state, connector_core::registration_by_id, input)
    })
    .await
    .map_err(|_| IpcError::Unavailable("connector task failed".to_owned()))?
}

/// Registration lookup shape for linking, injected so tests drive a mock
/// registration (enabled or not) through the same refusal path.
pub type ConnectorRegistrationResolver = fn(&str) -> Option<&'static ConnectorRegistration>;

/// Resolve `input.adapter_id` through the registry and link — refusing a
/// disabled provider (ADR 0015 §6) with a typed `Validation` error BEFORE the
/// adapter's `link` runs, so a not-yet-released provider never receives a
/// token. This is the path the `connector_link` command takes.
///
/// # Errors
/// `Validation` for an unknown or disabled adapter id; otherwise whatever
/// [`connector_link_impl`] returns.
pub fn connector_link_registered_impl(
    state: &AppState,
    resolve: ConnectorRegistrationResolver,
    input: ConnectorLinkInput,
) -> Result<ConnectorLinkResultDto, IpcError> {
    let registration = resolve(&input.adapter_id).ok_or_else(|| {
        IpcError::Validation(format!("no connector adapter {:?}", input.adapter_id))
    })?;
    if !registration.metadata.enabled {
        tracing::warn!(adapter = %input.adapter_id, "connector link refused: provider not enabled");
        return Err(IpcError::Validation(format!(
            "connector {:?} is not available yet",
            input.adapter_id
        )));
    }
    connector_link_impl(state, registration.adapter, input)
}

/// The connector registry as the picker reads it (ADR 0015): every
/// registered provider — disabled ones included, flagged — with its
/// capabilities, tier, coverage, cost, terms and disclosure. Static,
/// compiled-in configuration: no vault access, and no secret field exists on
/// the DTO to leak.
#[must_use]
pub fn connector_adapters_impl<'a>(
    registrations: impl IntoIterator<Item = &'a ConnectorRegistration>,
) -> Vec<ConnectorAdapterDto> {
    let mut out: Vec<ConnectorAdapterDto> = registrations
        .into_iter()
        .map(connector_adapter_dto)
        .collect();
    // ADR 0076 §4 (owner decision 2026-09-27): SimpleFIN first as the launch
    // provider, then every other provider alphabetically by display name.
    // Nothing in the registry can reorder this — no weight, no referral.
    out.sort_by(|a, b| {
        (
            a.adapter_id != LAUNCH_PROVIDER,
            a.display_name.to_lowercase(),
            &a.adapter_id,
        )
            .cmp(&(
                b.adapter_id != LAUNCH_PROVIDER,
                b.display_name.to_lowercase(),
                &b.adapter_id,
            ))
    });
    out
}

/// The picker's first entry (ADR 0076 §4).
const LAUNCH_PROVIDER: &str = "simplefin";

#[tauri::command]
#[specta::specta]
pub fn connector_adapters() -> Vec<ConnectorAdapterDto> {
    connector_adapters_impl(connector_core::all_registrations())
}

fn connector_adapter_dto(registration: &ConnectorRegistration) -> ConnectorAdapterDto {
    let adapter = registration.adapter;
    let metadata = &registration.metadata;
    let economics = &metadata.economics;
    let capabilities = adapter.capabilities();
    let billing = |period: ProviderBillingPeriod| match period {
        ProviderBillingPeriod::Monthly => ConnectorBillingPeriodDto::Monthly,
        ProviderBillingPeriod::Annual => ConnectorBillingPeriodDto::Annual,
    };
    ConnectorAdapterDto {
        adapter_id: adapter.id().to_owned(),
        display_name: adapter.display_name().to_owned(),
        capabilities: ConnectorCapabilitiesDto {
            accounts: capabilities.accounts,
            transactions: capabilities.transactions,
            balances: capabilities.balances,
            holdings: capabilities.holdings,
            liabilities: capabilities.liabilities,
        },
        tier: match metadata.tier {
            ProviderCredentialTier::UserToken => ConnectorCredentialTierDto::UserToken,
            ProviderCredentialTier::ByoCredential => ConnectorCredentialTierDto::ByoCredential,
            ProviderCredentialTier::Relay => ConnectorCredentialTierDto::Relay,
        },
        account_types: metadata
            .account_types
            .iter()
            .map(|t| match t {
                ProviderAccountType::Depository => ConnectorAccountTypeDto::Depository,
                ProviderAccountType::Credit => ConnectorAccountTypeDto::Credit,
                ProviderAccountType::Loan => ConnectorAccountTypeDto::Loan,
                ProviderAccountType::Investment => ConnectorAccountTypeDto::Investment,
            })
            .collect(),
        regions: metadata.regions.iter().map(|r| (*r).to_owned()).collect(),
        economics: ConnectorEconomicsDto {
            payer: match economics.payer {
                ProviderPayer::UserDirect => ConnectorPayerDto::UserDirect,
                ProviderPayer::DohflowBrokered => ConnectorPayerDto::DohflowBrokered,
                ProviderPayer::None => ConnectorPayerDto::None,
            },
            base_cost_minor_units: economics.base_cost_minor_units,
            currency: economics.currency.map(str::to_owned),
            billing_period: economics.billing_period.map(billing),
            included_connections: economics.included_connections,
            extra_connection_cost_minor_units: economics.extra_connection_cost_minor_units,
            extra_connection_period: economics.extra_connection_period.map(billing),
            cost_reviewed_at: economics.cost_reviewed_at.to_string(),
            terms_url: economics.terms_url.map(str::to_owned),
            terms_reviewed_at: economics.terms_reviewed_at.to_string(),
            history_depth_expectation: economics.history_depth_expectation.to_owned(),
        },
        disclosure: ConnectorDisclosureDto {
            independent_party: metadata.disclosure.independent_party.to_owned(),
            handles_credentials: metadata.disclosure.handles_credentials.to_owned(),
            cost_summary: metadata.disclosure.cost_summary.to_owned(),
            optional: metadata.disclosure.optional.to_owned(),
        },
        link_guide: ConnectorLinkGuideDto {
            title: metadata.link_guide.title.to_owned(),
            refresh_note: metadata.link_guide.refresh_note.to_owned(),
            setup_steps: metadata
                .link_guide
                .setup_steps
                .iter()
                .map(|step| (*step).to_owned())
                .collect(),
            provider_url: metadata.link_guide.provider_url.to_owned(),
            credential_label: metadata.link_guide.credential_label.to_owned(),
            credential_noun: metadata.link_guide.credential_noun.to_owned(),
            credential_placeholder: metadata.link_guide.credential_placeholder.to_owned(),
            paste_instructions: metadata.link_guide.paste_instructions.to_owned(),
        },
        referral: metadata.referral.map(|r| ConnectorReferralDto {
            url: r.url.to_owned(),
            disclosure: r.disclosure.to_owned(),
        }),
        enabled: metadata.enabled,
    }
}

pub fn connector_connections_impl(
    state: &AppState,
) -> Result<Vec<ConnectorConnectionDto>, IpcError> {
    with_kernel(state, |kernel| {
        let base_currency = kernel.base_currency_code()?;
        let mut out = Vec::new();
        for row in kernel.connector_connections()? {
            let links = kernel
                .connector_links(row.id)?
                .into_iter()
                .map(|l| ConnectorAccountLinkDto {
                    currency_refusal: connector_currency_guard(
                        l.currency.as_deref(),
                        &base_currency,
                    )
                    .err()
                    .map(|refusal| refusal.to_string()),
                    external_id: l.external_id,
                    external_name: l.external_name,
                    account_id: l.account_id.map(|a| a.to_string()),
                    last_synced_on: l.last_synced_on,
                    currency: l.currency,
                })
                .collect();
            let refresh_cadence = crate::connector_refresh::cadence_of(kernel, row.id)?
                .unwrap_or_else(|| crate::connector_refresh::suggested_cadence(&row.adapter_id));
            out.push(ConnectorConnectionDto {
                id: row.id.to_string(),
                adapter_id: row.adapter_id,
                display_hint: row.display_hint,
                last_synced_at: row.last_synced_at,
                last_error: row.last_error,
                needs_token: !row.has_secret,
                refresh_cadence: refresh_cadence.token().to_owned(),
                attention: crate::connector_attention::decode(row.attention.as_deref())
                    .into_iter()
                    .map(|entry| ConnectorAttentionDto {
                        kind: entry.kind.token().to_owned(),
                        institution: entry.institution,
                    })
                    .collect(),
                links,
            });
        }
        Ok(out)
    })
}

#[tauri::command]
#[specta::specta]
pub fn connector_connections(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<ConnectorConnectionDto>, IpcError> {
    connector_connections_impl(state.inner())
}

pub fn connector_set_account_link_impl(
    state: &AppState,
    input: ConnectorSetAccountLinkInput,
) -> Result<ConnectorSetAccountLinkResultDto, IpcError> {
    let connection_id = parse_connector_connection_id(&input.connection_id)?;
    let account = match input.account_id.as_deref() {
        Some(raw) => Some(parse_account_id(raw)?),
        None => None,
    };
    with_kernel(state, |kernel| {
        // A poisoned mapping (nonexistent account) would hard-fail every
        // future sync mid-batch — reject it here instead. Currency mismatch
        // is caught by the commit path for transactions and by the promotion
        // guard for balances (yl53); the link stores no currency to check.
        if let Some(account) = account {
            if !kernel.account_exists(account)? {
                return Err(IpcError::Validation("unknown account".to_owned()));
            }
            // One account, one feed by default (personal-cfo-6evt, ADR 0014
            // §3 addendum 2026-10-04): a second connector link onto an account
            // is saved only once the user chose "Import from both".
            if !input.allow_shared_feed {
                let existing_feeds: Vec<ConnectorFeedDto> = kernel
                    .connector_feeds_for_account(account.as_uuid())?
                    .into_iter()
                    .filter(|feed| {
                        !(feed.connection_id == connection_id
                            && feed.external_id == input.external_id)
                    })
                    .map(|feed| ConnectorFeedDto {
                        connection_id: feed.connection_id.to_string(),
                        adapter_id: feed.adapter_id,
                        display_hint: feed.display_hint,
                        external_id: feed.external_id,
                        external_name: feed.external_name,
                    })
                    .collect();
                if !existing_feeds.is_empty() {
                    return Ok(ConnectorSetAccountLinkResultDto {
                        linked: false,
                        existing_feeds,
                    });
                }
            }
        }
        kernel.set_connector_link_account(
            connection_id,
            &input.external_id,
            account.map(|a| a.as_uuid()),
        )?;
        Ok(ConnectorSetAccountLinkResultDto {
            linked: true,
            existing_feeds: Vec::new(),
        })
    })
}

/// Create a new account and map a connector account onto it, in one step
/// (personal-cfo-pxi.8). The currency guard runs FIRST, against the current
/// base currency and the link's current currency, so a refusal creates
/// nothing — the mapping dialog's own copy of the link may be stale (the base
/// currency changed, or a refresh recorded a foreign or unknown currency).
/// Everything runs under one kernel lock, so neither can change in between.
/// A brand-new account has no other feed, so the one-feed guard (6evt) has
/// nothing to say here.
pub fn connector_create_mapped_account_impl(
    state: &AppState,
    input: ConnectorCreateMappedAccountInput,
) -> Result<CreateAccountResult, IpcError> {
    let connection_id = parse_connector_connection_id(&input.connection_id)?;
    with_kernel(state, |kernel| {
        kernel.ensure_connector_link_mappable(connection_id, &input.external_id)?;
        let created = create_account_in(kernel, &input.account)?;
        let account_id = parse_account_id(&created.account_id)?;
        kernel.set_connector_link_account(
            connection_id,
            &input.external_id,
            Some(account_id.as_uuid()),
        )?;
        Ok(created)
    })
}

#[tauri::command]
#[specta::specta]
pub fn connector_create_mapped_account(
    state: tauri::State<'_, AppState>,
    input: ConnectorCreateMappedAccountInput,
) -> Result<CreateAccountResult, IpcError> {
    connector_create_mapped_account_impl(state.inner(), input)
}

#[tauri::command]
#[specta::specta]
pub fn connector_set_account_link(
    state: tauri::State<'_, AppState>,
    input: ConnectorSetAccountLinkInput,
) -> Result<ConnectorSetAccountLinkResultDto, IpcError> {
    connector_set_account_link_impl(state.inner(), input)
}

/// Resolve the structured watermark-hold scopes (SyncBatch.held_account_ids,
/// raw provider ids) onto link keys — composite `conn/id` keys match by
/// suffix. Structured on purpose: this must never depend on warning prose.
fn held_link_ids(held_raw: &[String], links: &[finance_kernel::ConnectorLinkRow]) -> Vec<String> {
    let mut held = Vec::new();
    for raw in held_raw {
        for link in links {
            if link.external_id == *raw || link.external_id.ends_with(&format!("/{raw}")) {
                held.push(link.external_id.clone());
            }
        }
    }
    held
}

/// Releases the [`AppState`] in-flight claim on every exit path, except when an abandoned
/// provider fetch has taken it over (it keeps the slot until the fetch actually ends).
struct SyncClaim<'a> {
    state: &'a AppState,
    connection_id: Uuid,
    released_elsewhere: bool,
}

impl SyncClaim<'_> {
    /// The abandoned fetch now owns the release.
    fn hand_over(&mut self) {
        self.released_elsewhere = true;
    }
}

impl Drop for SyncClaim<'_> {
    fn drop(&mut self) {
        if !self.released_elsewhere {
            self.state.release_connector_sync(self.connection_id);
        }
    }
}

/// A scheduled refresh's own durable job, which is what a cancel request is addressed to
/// (personal-cfo-pxi.25). The adapter is `'static` because an abandoned provider call outlives the
/// sync that started it.
#[derive(Clone, Copy)]
pub struct ScheduledRun {
    /// The `connector_refresh` job the refresh runs for.
    pub job_id: Uuid,
    /// The provider adapter, resolved from the registry.
    pub adapter: &'static dyn ConnectorAdapter,
}

/// How a scheduled sync ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduledSyncEnd {
    /// A cancel was seen before anything was written: no row, health, stamp, cursor or notice
    /// changed. The caller records the job as cancelled.
    Cancelled,
    /// The sync ran to its end. `committed` is whether it wrote anything, in which case a cancel
    /// that arrives afterwards is too late and must not rewrite the outcome.
    Finished {
        /// The sync's result, as a manual sync would report it.
        result: ConnectorSyncResultDto,
        /// Whether anything durable was written.
        committed: bool,
    },
}

/// The sync's early exit before any provider call or write: another sync of this connection
/// holds the slot.
const SYNC_IN_PROGRESS: &str = "sync_in_progress";

/// Why a sync stopped before its result.
enum SyncStop {
    /// A cancel request was seen before the first write.
    Cancelled,
    Failed(IpcError),
}

impl From<IpcError> for SyncStop {
    fn from(error: IpcError) -> Self {
        Self::Failed(error)
    }
}

/// Run one provider call. A manual sync runs it inline. A scheduled run runs it so a cancel
/// request stops the wait (it is polled from the job's durable flag, never holding the vault lock
/// across the call): the call is abandoned, its result is dropped and never reaches the commit,
/// and it keeps the connection's sync slot until it ends.
fn provider_call<T: Send + 'static>(
    state: &AppState,
    claim: &mut SyncClaim<'_>,
    adapter: &dyn ConnectorAdapter,
    run: Option<ScheduledRun>,
    call: impl FnOnce(&dyn ConnectorAdapter) -> T + Send + 'static,
) -> Result<T, SyncStop> {
    let Some(run) = run else {
        return Ok(call(adapter));
    };
    let release = state.connector_sync_releaser(claim.connection_id);
    match crate::abandonable::run_abandonable(
        move || call(run.adapter),
        || scheduled_cancel_requested(state, run),
        release,
    ) {
        crate::abandonable::CallEnd::Done(result) => Ok(result),
        crate::abandonable::CallEnd::Cancelled => {
            claim.hand_over();
            Err(SyncStop::Cancelled)
        }
        crate::abandonable::CallEnd::Lost => Err(SyncStop::Failed(IpcError::Unavailable(
            "connector task failed".to_owned(),
        ))),
    }
}

/// A cancel request read inside the section that commits, with the vault lock held: cancelling
/// takes the same lock, so a request lands either before this read or after the commit.
fn cancel_seen_in_lock(kernel: &Kernel, run: Option<ScheduledRun>) -> Result<bool, IpcError> {
    run.map_or(Ok(false), |run| {
        Ok(kernel.job_cancellation_requested(run.job_id)?)
    })
}

/// Whether the scheduled run's job has a cancel request, read under the vault lock for a moment.
/// A read that fails is not a request.
fn scheduled_cancel_requested(state: &AppState, run: ScheduledRun) -> bool {
    with_kernel(state, |kernel| {
        Ok(kernel.job_cancellation_requested(run.job_id)?)
    })
    .unwrap_or(false)
}

/// Classify a provider failure into a typed sync status and record it on the
/// connection's health row. Shared by the transaction walk and the unmapped
/// account-discovery pass (personal-cfo-k025) so both surface identically:
/// rate-limits stay healthy and consume the debounce; network errors record
/// without stamping (an offline unlock retries soon); everything else stamps
/// and records (retrying without the user helps nothing).
fn record_connector_failure(
    state: &AppState,
    vault: &std::path::Path,
    connection_id: Uuid,
    err: &ConnectorError,
) -> Result<(&'static str, String), IpcError> {
    let (status, message) = match err {
        // Healthy throttle (ADR 0060 §5): the connection stays
        // active and errorless; the debounce spaces the retry.
        ConnectorError::RateLimited(m) => ("rate_limited", m.clone()),
        ConnectorError::Expired(m) => ("expired", m.clone()),
        ConnectorError::NeedsUserAction { code, message, .. } => {
            ("needs_user_action", format!("{code}: {message}"))
        }
        other => ("failed", other.to_string()),
    };
    with_vault_bound(state, vault, |kernel| {
        match err {
            ConnectorError::RateLimited(_) => {
                kernel.record_connector_sync(connection_id, None)?;
            }
            ConnectorError::Network(m) => {
                kernel.record_connector_error(connection_id, m)?;
            }
            _ => {
                kernel.record_connector_sync(connection_id, Some(&message))?;
            }
        }
        // A failure that needs the user at the provider leaves a notice that outlives the next
        // refresh toast and stays until a healthy refresh (personal-cfo-pxi.22). Every other
        // failure leaves an existing notice exactly as it was.
        if let Some(entries) = crate::connector_attention::from_failure(err) {
            kernel.set_connector_attention(
                connection_id,
                &crate::connector_attention::encode(&entries),
            )?;
        }
        Ok(())
    })?;
    Ok((status, message))
}

pub fn connector_sync_impl(
    state: &AppState,
    adapter: &dyn ConnectorAdapter,
    input: ConnectorSyncInput,
) -> Result<ConnectorSyncResultDto, IpcError> {
    let started_at = std::time::Instant::now();
    let span = connector_span("connector_sync", adapter);
    let _entered = span.enter();
    let result = match connector_sync_inner(state, adapter, None, input) {
        Ok(result) => Ok(result),
        // A manual sync has no job to cancel.
        Err(SyncStop::Cancelled) => Err(IpcError::Unavailable("sync cancelled".to_owned())),
        Err(SyncStop::Failed(error)) => Err(error),
    };
    finish_connector_span(&span, started_at, &result);
    result
}

/// A scheduled refresh's sync (personal-cfo-pxi.25): the same sync, cancellable. A cancel request
/// on the run's job stops the provider fetch within the cancellation budget and, checked inside
/// the section that commits, stops the commit; nothing is written for a run that ends
/// [`ScheduledSyncEnd::Cancelled`].
///
/// # Errors
/// [`IpcError`] when the sync fails inside DohFlow.
pub fn connector_sync_scheduled_impl(
    state: &AppState,
    run: ScheduledRun,
    input: ConnectorSyncInput,
) -> Result<ScheduledSyncEnd, IpcError> {
    let started_at = std::time::Instant::now();
    let span = connector_span("connector_sync", run.adapter);
    let _entered = span.enter();
    let ended = connector_sync_inner(state, run.adapter, Some(run), input);
    let outcome = match &ended {
        Ok(_) => "success",
        Err(SyncStop::Cancelled) => "cancelled",
        Err(SyncStop::Failed(error)) => ipc_error_code(error),
    };
    let duration_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    span.record("duration_ms", duration_ms);
    span.record("outcome", outcome);
    tracing::info!(duration_ms, outcome, "connector operation completed");
    match ended {
        Ok(result) => {
            let committed = result.status != SYNC_IN_PROGRESS;
            Ok(ScheduledSyncEnd::Finished { result, committed })
        }
        Err(SyncStop::Cancelled) => Ok(ScheduledSyncEnd::Cancelled),
        Err(SyncStop::Failed(error)) => Err(error),
    }
}

fn connector_sync_inner(
    state: &AppState,
    adapter: &dyn ConnectorAdapter,
    run: Option<ScheduledRun>,
    input: ConnectorSyncInput,
) -> Result<ConnectorSyncResultDto, SyncStop> {
    let connection_id = parse_connector_connection_id(&input.connection_id)?;
    let empty = |status: &str, message: Option<String>| ConnectorSyncResultDto {
        connection_id: connection_id.to_string(),
        status: status.to_owned(),
        staged: 0,
        committed: 0,
        flagged: 0,
        skipped_unmapped: 0,
        warnings: Vec::new(),
        message,
    };

    // One sync per connection at a time: the unlock auto-sync, a manual sync,
    // and rapid re-unlocks must never walk the network concurrently.
    if !state.claim_connector_sync(connection_id) {
        return Ok(empty(
            SYNC_IN_PROGRESS,
            Some("a sync for this connection is already running".to_owned()),
        ));
    }
    let mut claim = SyncClaim {
        state,
        connection_id,
        released_elsewhere: false,
    };

    // Phase 1 — read what the walk needs, then RELEASE the lock. Existence
    // is checked WITHOUT selecting the credential (no secret materializes on
    // an early exit), and the vault-identity witness is captured before any
    // network I/O.
    let vault = current_vault_path(state)?;
    let links = with_kernel(state, |kernel| {
        if !kernel.connector_connection_exists(connection_id)? {
            return Err(IpcError::Validation(
                "unknown connector connection".to_owned(),
            ));
        }
        Ok(kernel.connector_links(connection_id)?)
    })?;
    let account_map: std::collections::BTreeMap<String, Uuid> = links
        .iter()
        .filter_map(|l| l.account_id.map(|a| (l.external_id.clone(), a)))
        .collect();
    if account_map.is_empty() {
        // "Sync to discover them" must be TRUE before any mapping exists
        // (personal-cfo-k025): the real Bridge often has no account list
        // ready at link time, so an early return here strands the user in a
        // map-nothing/sync-nothing dead end. Do the cheap balances-only
        // discovery fetch, persist what it finds, and say so.
        let credential = with_kernel(state, |kernel| {
            kernel
                .connector_credential(connection_id)?
                .map(ProviderCredential::new)
                .ok_or_else(|| {
                    IpcError::Validation(
                        "no token is stored on this device for this connection; enter it first"
                            .to_owned(),
                    )
                })
        })?;
        let fetched = provider_call(state, &mut claim, adapter, run, move |adapter| {
            adapter.fetch_accounts(&ProviderConnection { credential })
        })?;
        return match fetched {
            Ok(list) => {
                let discovered = with_vault_bound(state, &vault, |kernel| {
                    if !kernel.connector_connection_exists(connection_id)? {
                        return Err(IpcError::Validation(
                            "connection no longer exists — nothing was written".to_owned(),
                        ));
                    }
                    // The commit is the linearization point: a cancel request lands before this
                    // read (nothing is written) or after the commit (too late).
                    if cancel_seen_in_lock(kernel, run)? {
                        return Ok(None);
                    }
                    let mut count: u32 = 0;
                    for acct in &list {
                        if let Some(external_id) = acct.external_id.as_deref() {
                            kernel.upsert_connector_link(
                                connection_id,
                                external_id,
                                acct.external_name.as_deref(),
                                acct.currency.as_deref(),
                            )?;
                            count += 1;
                        }
                    }
                    // Healthy discovery clears a stale error but does NOT
                    // stamp last_synced_at: the badge stays "Never synced"
                    // and the unlock auto-sync keeps re-discovering until an
                    // account is mapped.
                    kernel.clear_connector_error(connection_id)?;
                    // A discovery that succeeded proves the connection works again.
                    kernel.clear_connector_attention(connection_id)?;
                    Ok(Some(count))
                })?;
                let Some(discovered) = discovered else {
                    return Err(SyncStop::Cancelled);
                };
                if discovered > 0 {
                    Ok(empty(
                        "discovered_accounts",
                        Some(format!(
                            "Found {discovered} account(s) — map them in Settings, then sync."
                        )),
                    ))
                } else {
                    Ok(empty(
                        "no_mapped_accounts",
                        Some(
                            "The provider reported no accounts yet — new connections can take a while to appear at the Bridge. Try again soon."
                                .to_owned(),
                        ),
                    ))
                }
            }
            Err(err) => {
                // A cancel seen before the failure is recorded writes nothing.
                if run.is_some_and(|run| scheduled_cancel_requested(state, run)) {
                    return Err(SyncStop::Cancelled);
                }
                let (status, message) =
                    record_connector_failure(state, &vault, connection_id, &err)?;
                Ok(empty(status, Some(message)))
            }
        };
    }
    let credential = with_kernel(state, |kernel| {
        kernel
            .connector_credential(connection_id)?
            .map(ProviderCredential::new)
            .ok_or_else(|| {
                IpcError::Validation(
                    "no token is stored on this device for this connection; enter it first"
                        .to_owned(),
                )
            })
    })?;
    // The walk's lower bound: the OLDEST mapped watermark, full history if any
    // mapped account has never synced. The adapter rewinds it further itself.
    let mut since: Option<NaiveDate> = None;
    let mut all_have_watermarks = true;
    for link in links.iter().filter(|l| l.account_id.is_some()) {
        match link
            .last_synced_on
            .as_deref()
            .and_then(|s| s.parse::<NaiveDate>().ok())
        {
            Some(date) => since = Some(since.map_or(date, |s: NaiveDate| s.min(date))),
            None => all_have_watermarks = false,
        }
    }
    if !all_have_watermarks {
        since = None;
    }

    // Phase 2 — the network walk, no lock held. A scheduled run can be cancelled here: the walk
    // is abandoned and its result dropped (personal-cfo-pxi.25).
    let outcome = provider_call(state, &mut claim, adapter, run, move |adapter| {
        adapter.sync(&ProviderConnection { credential }, since)
    })?;

    // Phase 3 — persist the outcome.
    match outcome {
        Ok(synced) => {
            let ingested = with_vault_bound(state, &vault, |kernel| {
                // Forgotten mid-sync (or any residual identity drift): abort
                // before writing rather than inserting orphan rows.
                if !kernel.connector_connection_exists(connection_id)? {
                    return Err(IpcError::Validation(
                        "connection no longer exists — nothing was written".to_owned(),
                    ));
                }
                // The commit is the linearization point (personal-cfo-pxi.25): cancelling takes
                // this same lock, so a request lands before this read (nothing is written, not
                // the links, the batch, the stamp, the cursors or the notice) or after the
                // commit (too late to change what the job records).
                if cancel_seen_in_lock(kernel, run)? {
                    return Ok(None);
                }
                let mut response_keys: std::collections::BTreeSet<String> =
                    std::collections::BTreeSet::new();
                for acct in &synced.batch.accounts {
                    if let Some(external_id) = acct.external_id.as_deref() {
                        response_keys.insert(external_id.to_owned());
                        kernel.upsert_connector_link(
                            connection_id,
                            external_id,
                            acct.external_name.as_deref(),
                            acct.currency.as_deref(),
                        )?;
                    }
                }
                // The currency guard (personal-cfo-049p6; ADR 0076 decision
                // 7): a mapped link now KNOWN to be in another currency —
                // backfilled just above, for links saved before currencies
                // were recorded — is held for this refresh: left out of the
                // map, so its rows are counted but not committed, nothing is
                // deleted or remapped, and its watermark stays put so the
                // same window is fetched again. A still-unknown legacy
                // mapping keeps refreshing (owner decision 2026-09-28); the
                // commit path's own currency check still stands behind it.
                let base_currency = kernel.base_currency_code()?;
                let mut effective_map = account_map.clone();
                let mut held_foreign: Vec<String> = Vec::new();
                for link in kernel.connector_links(connection_id)? {
                    if !effective_map.contains_key(&link.external_id) {
                        continue;
                    }
                    if let Err(refusal @ ConnectorCurrencyRefusal::Foreign { .. }) =
                        connector_currency_guard(link.currency.as_deref(), &base_currency)
                    {
                        effective_map.remove(&link.external_id);
                        held_foreign.push(format!(
                            "{}: {refusal} Its transactions were held and not imported.",
                            link.external_name.as_deref().unwrap_or(&link.external_id)
                        ));
                    }
                }
                let source_name = format!("{} sync", adapter.display_name());
                // A scheduled refresh's job carries its commit marker from the first durable write on
                // (personal-cfo-g3m.31): a manual sync has no job and no marker.
                let result = kernel.ingest_sync_batch_for_job(
                    adapter.id(),
                    &synced.adapter_version,
                    &source_name,
                    Some(connection_id),
                    &synced.batch,
                    &effective_map,
                    &user_meta(&input.idempotency_key),
                    run.map(|run| run.job_id),
                )?;
                // Watermarks advance ONLY for links that (a) were mapped when
                // the walk started (phase-1 map — a mid-sync mapping keeps
                // its NULL watermark and full-history walk), (b) appeared in
                // the provider response (an absent account keeps its old
                // watermark so its gap is re-walked), and (c) are not
                // retry-held (structured SyncBatch scopes, ADR 0060 §5).
                if !synced.hold_all_watermarks {
                    let held = held_link_ids(&synced.held_account_ids, &links);
                    let advance: Vec<String> = effective_map
                        .keys()
                        .filter(|key| response_keys.contains(*key))
                        .filter(|key| !held.contains(*key))
                        .cloned()
                        .collect();
                    if !advance.is_empty() {
                        let synced_on = chrono::Utc::now().date_naive().to_string();
                        kernel.advance_connector_watermarks(connection_id, &synced_on, &advance)?;
                    }
                }
                kernel.record_connector_sync(connection_id, None)?;
                // The re-authentication notice mirrors THIS refresh: the banks the provider says
                // still need a sign-in (the rest of the sync was healthy and is ingested above),
                // or none, which clears it (personal-cfo-pxi.22).
                let attention = crate::connector_attention::from_sync(&synced.reauth_required);
                if attention.is_empty() {
                    kernel.clear_connector_attention(connection_id)?;
                } else {
                    kernel.set_connector_attention(
                        connection_id,
                        &crate::connector_attention::encode(&attention),
                    )?;
                }
                Ok(Some((result, held_foreign)))
            });
            let (result, held_foreign) = match ingested {
                Ok(Some(outcome)) => outcome,
                Ok(None) => return Err(SyncStop::Cancelled),
                Err(err) => {
                    // Ingest failures (e.g. a poisoned mapping) must reach the
                    // health surface, not vanish into a tracing::warn loop.
                    let msg = format!("sync ingest failed: {err}");
                    let _ = with_vault_bound(state, &vault, |kernel| {
                        kernel.record_connector_error(connection_id, &msg)?;
                        Ok(())
                    });
                    return Err(err.into());
                }
            };
            let warnings: Vec<String> = held_foreign
                .into_iter()
                .chain(synced.batch.warnings.iter().map(|w| w.message.clone()))
                .collect();
            let status = if result.batch.status == "committed" {
                "synced".to_owned()
            } else {
                result.batch.status.clone()
            };
            // The auto-categorization hook already runs inside
            // ingest_sync_batch (kz88 — same setting-gated merchant-memory
            // apply as file imports); say so when it did something.
            let message = (result.batch.auto_categorized > 0).then(|| {
                format!(
                    "auto-categorized {} transaction(s) from merchant memory",
                    result.batch.auto_categorized
                )
            });
            Ok(ConnectorSyncResultDto {
                connection_id: connection_id.to_string(),
                status,
                staged: result.batch.staged,
                committed: result.batch.committed,
                flagged: result.batch.flagged,
                skipped_unmapped: u32::try_from(result.skipped_unmapped).unwrap_or(u32::MAX),
                warnings,
                message,
            })
        }
        Err(err) => {
            // A cancel seen before the failure is recorded writes nothing.
            if run.is_some_and(|run| scheduled_cancel_requested(state, run)) {
                return Err(SyncStop::Cancelled);
            }
            let (status, message) = record_connector_failure(state, &vault, connection_id, &err)?;
            Ok(empty(status, Some(message)))
        }
    }
}

#[tauri::command]
#[specta::specta]
pub async fn connector_sync(
    app: tauri::AppHandle,
    input: ConnectorSyncInput,
) -> Result<ConnectorSyncResultDto, IpcError> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let adapter_id = with_kernel(&state, |kernel| {
            let connection_id = parse_connector_connection_id(&input.connection_id)?;
            kernel
                .connector_connections()?
                .into_iter()
                .find(|c| c.id == connection_id)
                .map(|c| c.adapter_id)
                .ok_or_else(|| IpcError::Validation("unknown connector connection".to_owned()))
        })?;
        let adapter = connector_core::connector_by_id(&adapter_id)
            .ok_or_else(|| IpcError::Unavailable(format!("no adapter {adapter_id:?}")))?;
        connector_sync_impl(&state, adapter, input)
    })
    .await
    .map_err(|_| IpcError::Unavailable("connector task failed".to_owned()))?
}

/// Sync every connection that is not freshly synced (the vault-open hook +
/// the manual "sync all" entry point). Best-effort per connection: one
/// failing connection never blocks the others.
pub fn connector_auto_sync_impl(
    state: &AppState,
    resolve: ConnectorResolver,
) -> Result<Vec<ConnectorSyncResultDto>, IpcError> {
    let connections = with_kernel(state, |kernel| Ok(kernel.connector_connections()?))?;
    let mut results = Vec::new();
    for connection in connections {
        let fresh = connection
            .last_synced_at
            .as_deref()
            .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
            .is_some_and(|t| {
                chrono::Utc::now().signed_duration_since(t.with_timezone(&chrono::Utc))
                    < chrono::Duration::hours(CONNECTOR_SYNC_DEBOUNCE_HOURS)
            });
        if fresh {
            results.push(ConnectorSyncResultDto {
                connection_id: connection.id.to_string(),
                status: "skipped_debounced".to_owned(),
                staged: 0,
                committed: 0,
                flagged: 0,
                skipped_unmapped: 0,
                warnings: Vec::new(),
                message: None,
            });
            continue;
        }
        let Some(adapter) = resolve(&connection.adapter_id) else {
            tracing::warn!(adapter = %connection.adapter_id, "no adapter for stored connection");
            continue;
        };
        let input = ConnectorSyncInput {
            connection_id: connection.id.to_string(),
            idempotency_key: finance_kernel::new_idempotency_key(),
        };
        match connector_sync_impl(state, adapter, input) {
            Ok(result) => results.push(result),
            Err(err) => tracing::warn!(error = %err, "connector auto-sync failed"),
        }
    }
    Ok(results)
}

#[tauri::command]
#[specta::specta]
pub async fn connector_auto_sync(
    app: tauri::AppHandle,
) -> Result<Vec<ConnectorSyncResultDto>, IpcError> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        connector_auto_sync_impl(&state, connector_core::connector_by_id)
    })
    .await
    .map_err(|_| IpcError::Unavailable("connector task failed".to_owned()))?
}

/// The provider's own site for an adapter: its registered `provider_url`, a compile-time constant
/// that must be https. A failure names nothing (not the id, not the address).
fn provider_site_url(adapter_id: &str) -> Result<&'static str, IpcError> {
    let registration = connector_core::registration_by_id(adapter_id)
        .ok_or_else(|| IpcError::Unavailable("this provider has no site to open".to_owned()))?;
    require_https(registration.metadata.link_guide.provider_url)
}

fn require_https(url: &'static str) -> Result<&'static str, IpcError> {
    if url.starts_with("https://") {
        Ok(url)
    } else {
        Err(IpcError::Validation(
            "the provider's site is not a secure address".to_owned(),
        ))
    }
}

/// Open a connection's provider site (the re-authentication notice's link). The webview supplies
/// only the connection id: the address comes from that connection's adapter, is refused unless it
/// is https, and is opened by `open` (the opener plugin's Rust API in the command, a recorder in
/// tests). The opener's webview-reachable scope is NOT involved and stays `https://dohflow.app/*`
/// (ADR 0010; ADR 0060 addendum 2026-10-23). Nothing is logged: the address is a constant and the
/// connection id is not worth a line.
pub fn open_provider_site_impl(
    state: &AppState,
    input: ConnectorProviderSiteInput,
    open: &dyn Fn(&'static str) -> Result<(), IpcError>,
) -> Result<(), IpcError> {
    let connection_id = parse_connector_connection_id(&input.connection_id)?;
    let adapter_id = with_kernel(state, |kernel| {
        kernel
            .connector_connections()?
            .into_iter()
            .find(|c| c.id == connection_id)
            .map(|c| c.adapter_id)
            .ok_or_else(|| IpcError::Validation("unknown connector connection".to_owned()))
    })?;
    open(provider_site_url(&adapter_id)?)
}

#[tauri::command]
#[specta::specta]
pub fn open_provider_site(
    app: tauri::AppHandle,
    input: ConnectorProviderSiteInput,
) -> Result<(), IpcError> {
    use tauri_plugin_opener::OpenerExt;
    let state = app.state::<AppState>();
    open_provider_site_impl(&state, input, &|url| {
        app.opener().open_url(url, None::<&str>).map_err(|_| {
            IpcError::Unavailable("the provider's site could not be opened".to_owned())
        })
    })
}

pub fn connector_forget_impl(
    state: &AppState,
    input: ConnectorForgetInput,
) -> Result<(), IpcError> {
    let connection_id = parse_connector_connection_id(&input.connection_id)?;
    // No provider-side revoke call: the user-token tier has nothing to revoke
    // remotely (ConnectorAdapter::revoke is a documented no-op for SimpleFIN —
    // the user deletes the app at the Bridge); a real revoke lands with the
    // relay tier. Past synced ledger data deliberately survives.
    with_kernel(state, |kernel| {
        kernel.delete_connector_connection(connection_id)?;
        crate::connector_refresh::remove_refresh_job(kernel, connection_id)?;
        Ok(())
    })
}

/// Change how often a connection refreshes (lqk; ADR 0060 addendum
/// 2026-10-04): `every_open`, `daily`, `weekly` or `manual`.
pub fn connector_set_refresh_cadence_impl(
    state: &AppState,
    input: ConnectorSetRefreshCadenceInput,
) -> Result<(), IpcError> {
    let connection_id = parse_connector_connection_id(&input.connection_id)?;
    let cadence = connector_core::RefreshCadence::from_token(&input.cadence)
        .ok_or_else(|| IpcError::Validation("unknown refresh cadence".to_owned()))?;
    with_kernel(state, |kernel| {
        if !kernel.connector_connection_exists(connection_id)? {
            return Err(IpcError::Validation(
                "unknown connector connection".to_owned(),
            ));
        }
        crate::connector_refresh::set_refresh_cadence(
            kernel,
            connection_id,
            cadence,
            chrono::Utc::now(),
        )?;
        Ok(())
    })
}

#[tauri::command]
#[specta::specta]
pub fn connector_set_refresh_cadence(
    state: tauri::State<'_, AppState>,
    input: ConnectorSetRefreshCadenceInput,
) -> Result<(), IpcError> {
    connector_set_refresh_cadence_impl(state.inner(), input)
}

#[tauri::command]
#[specta::specta]
pub fn connector_forget(
    state: tauri::State<'_, AppState>,
    input: ConnectorForgetInput,
) -> Result<(), IpcError> {
    connector_forget_impl(state.inner(), input)
}

#[cfg(test)]
mod connector_tests {
    use super::held_link_ids;
    use finance_kernel::ConnectorLinkRow;
    use uuid::Uuid;

    // The setup-token input must never regain Serialize: one
    // serde_json::to_string away from a leaked secret otherwise.
    static_assertions::assert_not_impl_any!(
        crate::ipc::dto::ConnectorLinkInput: serde::Serialize
    );

    fn link(external_id: &str) -> ConnectorLinkRow {
        ConnectorLinkRow {
            connection_id: Uuid::nil(),
            external_id: external_id.to_owned(),
            external_name: None,
            account_id: Some(Uuid::nil()),
            last_synced_on: None,
            currency: Some("USD".to_owned()),
        }
    }

    #[test]
    fn held_scopes_match_raw_and_composite_link_keys() {
        let links = [link("C1/ACT-1"), link("ACT-2"), link("C2/ACT-1")];
        let held = held_link_ids(&["ACT-1".to_owned()], &links);
        assert_eq!(
            held,
            vec!["C1/ACT-1".to_owned(), "C2/ACT-1".to_owned()],
            "a raw provider id holds every connection-scoped key carrying it"
        );
        assert!(held_link_ids(&[], &links).is_empty());
        assert!(held_link_ids(&["ACT-9".to_owned()], &links).is_empty());
    }

    #[test]
    fn link_input_debug_redacts_the_setup_token() {
        let input = crate::ipc::dto::ConnectorLinkInput {
            adapter_id: "simplefin".to_owned(),
            setup_token: "CFO-CANARY-9f2d7c1e".to_owned(),
        };
        let debug = format!("{input:?}");
        assert!(!debug.contains("CFO-CANARY"), "token leaked: {debug}");
    }
}

#[cfg(test)]
mod household_timezone_tests {
    use super::{resolve_initial_household_timezone, vault_creation_meta};
    use finance_kernel::{ActorType, Kernel};

    // personal-cfo-g3m.8: the app's own change at vault creation is a logged command with
    // the system as the actor, a fresh CSPRNG UUIDv4 key, and its own audit event.
    #[test]
    fn the_vault_creation_change_is_a_logged_system_command() {
        let meta = vault_creation_meta();
        assert_eq!(meta.actor_type, ActorType::System);
        assert_eq!(meta.actor_id, "vault-creation");
        assert!(finance_kernel::validate_idempotency_key(&meta.idempotency_key).is_ok());

        let dir = tempfile::TempDir::new().unwrap();
        let kernel =
            Kernel::open(dir.path().join("vault.db"), "correct horse battery staple").unwrap();
        kernel.set_household_timezone(&meta, "Asia/Tokyo").unwrap();
        assert_eq!(
            kernel.vault_metadata().unwrap().household_timezone,
            "Asia/Tokyo"
        );
        assert_eq!(kernel.operation_count().unwrap(), 1);
        assert_eq!(
            kernel
                .audit_event_count("household_timezone_changed")
                .unwrap(),
            1
        );
    }

    // personal-cfo-q329, ADR 0021 addendum: the machine zone is a fine INITIAL default at
    // vault creation (never the authoritative value — that's the stored column, changeable
    // any time via `set_household_timezone`), but only when the OS actually named a zone.
    #[test]
    fn a_successful_capture_is_used_as_is() {
        assert_eq!(
            resolve_initial_household_timezone(Ok("America/Chicago".to_owned())),
            Some("America/Chicago".to_owned()),
        );
    }

    #[test]
    fn a_failed_capture_falls_back_to_none_leaving_the_utc_default() {
        assert_eq!(
            resolve_initial_household_timezone(Err(iana_time_zone::GetTimezoneError::OsError)),
            None,
        );
    }
}

#[cfg(test)]
mod release_update_failure_tests {
    use std::{
        io::{self, Write},
        sync::{Arc, Mutex},
    };

    use observability::RedactingMakeWriter;
    use tracing_subscriber::{fmt::MakeWriter, prelude::*};

    use super::{
        export_backup_impl, record_durable_job_unlock_failure, record_release_update_failure_impl,
    };
    use crate::ipc::dto::ReleaseUpdateFailureKind;
    use crate::ipc::IpcError;
    use crate::state::AppState;
    use finance_kernel::VaultController;

    #[derive(Clone, Default)]
    struct BufWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for BufWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .expect("test log buffer lock")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for BufWriter {
        type Writer = BufWriter;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    #[test]
    fn updater_failure_tracing_is_structured_redacted_and_vault_independent() {
        let buffer = BufWriter::default();
        // Build the test-only sensitive value at runtime so the repository's
        // real-value scanner does not mistake its source text for user data.
        let sensitive_account = ["1234", "5678", "9012", "3456"].concat();
        let sensitive_error = format!("account {sensitive_account} could not install update");
        let layer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(RedactingMakeWriter::new(buffer.clone()));
        let subscriber = tracing_subscriber::registry().with(layer);

        // This invokes the implementation directly: it must not need AppState or vault access.
        observability::testing::install_global_test_subscriber();
        tracing::subscriber::with_default(subscriber, || {
            record_release_update_failure_impl(
                "network error while downloading release",
                ReleaseUpdateFailureKind::Download,
            );
            record_release_update_failure_impl(&sensitive_error, ReleaseUpdateFailureKind::Install);
        });

        let logged = String::from_utf8(buffer.0.lock().expect("test log buffer lock").clone())
            .expect("test log output is UTF-8");

        for required_field in [
            "release updater failure recorded",
            "command",
            "record_release_update_failure",
            "command_id",
            "correlation_id",
            "causation_id",
            "actor_type",
            "actor_id",
            "failure_kind",
            "duration_ms",
            "outcome",
            "local-user",
            "none",
            "download",
            "install",
            "network error while downloading release",
        ] {
            assert!(
                logged.contains(required_field),
                "missing {required_field:?} in {logged}"
            );
        }
        assert!(
            logged.contains("[ACCT_NUMBER]"),
            "expected account redaction in {logged}"
        );
        assert!(
            !logged.contains(&sensitive_account),
            "raw account number leaked in {logged}"
        );
    }

    #[test]
    fn durable_job_unlock_failure_logs_only_a_safe_error_code() {
        let buffer = BufWriter::default();
        let sensitive_payload = ["account=", "1234", "5678", "9012", "3456"].concat();
        let error = IpcError::Persistence(format!(
            "opaque durable payload {sensitive_payload} should never reach logs"
        ));
        let layer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(RedactingMakeWriter::new(buffer.clone()));
        let subscriber = tracing_subscriber::registry().with(layer);

        observability::testing::install_global_test_subscriber();
        tracing::subscriber::with_default(subscriber, || {
            record_durable_job_unlock_failure(&error);
            record_durable_job_unlock_failure(&IpcError::NewerVaultSchema);
            record_durable_job_unlock_failure(&IpcError::UnsupportedVaultSchema);
        });

        let logged = String::from_utf8(buffer.0.lock().expect("test log buffer lock").clone())
            .expect("test log output is UTF-8");
        assert!(logged.contains("durable jobs on unlock failed"));
        assert!(logged.contains("error_code") && logged.contains("persistence"));
        assert!(logged.contains("outcome") && logged.contains("failed"));
        assert!(logged.contains("newer_vault_schema"));
        assert!(logged.contains("unsupported_vault_schema"));
        assert!(!logged.contains(&sensitive_payload));
        assert!(!logged.contains("opaque durable payload"));
    }

    #[test]
    fn backup_export_tracing_is_structured_and_does_not_log_the_path() {
        let buffer = BufWriter::default();
        let layer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(RedactingMakeWriter::new(buffer.clone()));
        let subscriber = tracing_subscriber::registry().with(layer);
        let directory = tempfile::tempdir().expect("temporary directory");
        let state = AppState::new(VaultController::open(directory.path().join("absent.db")));
        let path = directory.path().join("private-backup-destination.pcfobk");

        observability::testing::install_global_test_subscriber();
        tracing::subscriber::with_default(subscriber, || {
            assert!(matches!(
                export_backup_impl(&state, path.display().to_string()),
                Err(IpcError::VaultLocked)
            ));
        });

        let logged = String::from_utf8(buffer.0.lock().expect("test log buffer lock").clone())
            .expect("test log output is UTF-8");
        for required_field in [
            "backup export completed",
            "command",
            "export_backup",
            "command_id",
            "correlation_id",
            "causation_id",
            "actor_type",
            "actor_id",
            "duration_ms",
            "outcome",
            "vault_locked",
        ] {
            assert!(
                logged.contains(required_field),
                "missing {required_field:?} in {logged}"
            );
        }
        assert!(
            !logged.contains(&path.display().to_string()),
            "backup destination path leaked into the log: {logged}"
        );
    }
}

#[cfg(test)]
mod provider_site_tests {
    use super::{provider_site_url, require_https};
    use crate::ipc::IpcError;

    // personal-cfo-pxi.22: the address the notice opens is refused unless it is https.
    #[test]
    fn anything_that_is_not_https_is_refused_with_a_typed_error_that_names_nothing() {
        for url in [
            "http://bridge.simplefin.org",
            "ftp://bridge.simplefin.org",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "HTTPS://bridge.simplefin.org",
            "https:/bridge.simplefin.org",
            "bridge.simplefin.org",
            "",
        ] {
            match require_https(url) {
                Err(IpcError::Validation(message)) => {
                    assert!(!message.contains(url) || url.is_empty(), "{message}");
                }
                other => panic!("{url:?} was not refused: {other:?}"),
            }
        }
    }

    #[test]
    fn an_https_address_passes_unchanged() {
        assert_eq!(
            require_https("https://bridge.simplefin.org").unwrap(),
            "https://bridge.simplefin.org"
        );
    }

    #[test]
    fn every_registered_provider_resolves_to_an_https_site_and_an_unknown_one_to_nothing() {
        let mut seen = 0;
        for registration in connector_core::all_registrations() {
            let url = provider_site_url(registration.adapter.id()).unwrap();
            assert!(url.starts_with("https://"), "{url}");
            seen += 1;
        }
        assert!(seen >= 2, "the real providers are registered: {seen}");
        assert!(matches!(
            provider_site_url("no-such-provider"),
            Err(IpcError::Unavailable(_))
        ));
    }
}

// ---- Touch ID (personal-cfo-xuu) -------------------------------------------------------------------
//
// The commands take a password or nothing and return a status, a flag and a stable reason code. The
// key-bearing work is in `crate::touch_id`; nothing here names key material.

/// Checks `password` against the open vault without changing anything, so a change that needs the
/// current password fails on a typo before Touch ID's item is touched (personal-cfo-xuu, K7).
fn verify_current_password(state: &AppState, password: &[u8]) -> Result<(), IpcError> {
    let guard = state.lock_controller()?;
    let kernel = guard
        .kernel()
        .ok_or(finance_kernel::KernelError::IllegalVaultTransition {
            from: guard.state(),
            to: finance_kernel::VaultState::Unlocked,
        })?;
    let _proof = kernel.verify_password(password)?;
    Ok(())
}

/// The fixed text of a refusal to start a change because Touch ID's item could not be removed first.
fn retire_touch_id_before_change(state: &AppState) -> Result<(), IpcError> {
    crate::touch_id::app::retire_before_change(state).map_err(|_| {
        IpcError::Persistence(
            "could not remove the Touch ID item first; nothing was changed".to_owned(),
        )
    })
}

fn touch_id_status_dto(status: crate::touch_id::Status) -> TouchIdStatusDto {
    use crate::touch_id::State;
    let (state, offered) = match status.state {
        State::Unavailable(_) => (TouchIdStateDto::Unavailable, false),
        State::Off => (TouchIdStateDto::Off, false),
        State::On { offered } => (TouchIdStateDto::On, offered),
    };
    TouchIdStatusDto {
        state,
        offered,
        reason: status.reason.map(|reason| reason.code().to_owned()),
        failed_prompts: status.failed_prompts,
    }
}

/// Touch ID's status for the active vault (no prompt, no unlock).
#[must_use]
pub fn touch_id_status_impl(state: &AppState) -> TouchIdStatusDto {
    touch_id_status_dto(crate::touch_id::app::status(state))
}

/// Turn Touch ID on for the unlocked active vault. The password is checked again; a wrong one is
/// [`IpcError::VaultUnlockFailed`] and changes nothing. If Touch ID cannot be enabled (no sensor, nothing
/// enrolled, an unsigned build) the vault stays password-only and the reason says why.
pub fn touch_id_enable_impl(
    state: &AppState,
    input: TouchIdEnableInput,
) -> Result<TouchIdEnableDto, IpcError> {
    use crate::touch_id::app::EnableOutcome;
    let password = Zeroizing::new(input.password);
    Ok(match crate::touch_id::app::enable(state, &password)? {
        EnableOutcome::Enabled => TouchIdEnableDto {
            enabled: true,
            reason: None,
        },
        EnableOutcome::NotEnabled(reason) => TouchIdEnableDto {
            enabled: false,
            reason: Some(reason.code().to_owned()),
        },
    })
}

/// Turn Touch ID off for the active vault (idempotent).
pub fn touch_id_disable_impl(state: &AppState) -> Result<TouchIdStatusDto, IpcError> {
    crate::touch_id::app::disable(state)
        .map_err(|_| IpcError::Persistence("could not remove the Touch ID item".to_owned()))?;
    Ok(touch_id_status_impl(state))
}

/// One Touch ID unlock attempt for the locked active vault, with the host's per-vault options. Every
/// way it can end short of an unlocked vault is a reason code and the password field, never an error
/// loop; a damaged vault or a persistence failure is the same error the password path would report.
pub fn touch_id_unlock_with_options_impl(
    state: &AppState,
    options: finance_kernel::UnlockOptions,
) -> Result<TouchIdUnlockDto, IpcError> {
    use crate::touch_id::Attempt;
    match crate::touch_id::app::unlock(state, options) {
        Attempt::Unlocked => {
            {
                let guard = state.lock_controller()?;
                if let Some(kernel) = guard.kernel() {
                    after_open_work(kernel);
                }
            }
            let vault = vault_status_dto(&*state.lock_controller()?)?;
            Ok(TouchIdUnlockDto {
                unlocked: true,
                vault: Some(vault),
                reason: None,
            })
        }
        Attempt::PasswordRequired(reason) => Ok(TouchIdUnlockDto {
            unlocked: false,
            vault: None,
            reason: Some(reason.code().to_owned()),
        }),
        Attempt::Failed(error) => Err(error.into()),
    }
}

#[tauri::command]
#[specta::specta]
pub fn touch_id_status(state: tauri::State<'_, AppState>) -> TouchIdStatusDto {
    touch_id_status_impl(state.inner())
}

#[tauri::command]
#[specta::specta]
pub fn touch_id_enable(
    state: tauri::State<'_, AppState>,
    input: TouchIdEnableInput,
) -> Result<TouchIdEnableDto, IpcError> {
    touch_id_enable_impl(state.inner(), input)
}

#[tauri::command]
#[specta::specta]
pub fn touch_id_disable(state: tauri::State<'_, AppState>) -> Result<TouchIdStatusDto, IpcError> {
    touch_id_disable_impl(state.inner())
}

// Async + `spawn_blocking`: the system's Touch ID prompt waits on a person, and a synchronous command
// would hold the main thread (and the window) until they answer.
#[tauri::command]
#[specta::specta]
pub async fn touch_id_unlock(
    app: tauri::AppHandle,
    host: tauri::State<'_, crate::HostOptions>,
) -> Result<TouchIdUnlockDto, IpcError> {
    let options = {
        let state = app.state::<AppState>();
        host.unlock_options(active_vault_id(state.inner()).as_deref())
    };
    let hook_app = app.clone();
    let on_unlocked = host.on_unlocked;
    let outcome = tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        touch_id_unlock_with_options_impl(&state, options)
    })
    .await
    .map_err(|_| IpcError::Persistence("the Touch ID unlock task failed".to_owned()))?;
    if let Ok(TouchIdUnlockDto {
        unlocked: true,
        vault: Some(vault),
        ..
    }) = &outcome
    {
        // The host's hook for every transition to Unlocked, then the post-unlock work, as for a password.
        let state = hook_app.state::<AppState>();
        call_if_unlocked(on_unlocked, &hook_app, &Ok(*vault), || {
            active_vault_id(state.inner())
        });
        spawn_post_unlock_work(hook_app.clone(), state.inner());
    }
    outcome
}
