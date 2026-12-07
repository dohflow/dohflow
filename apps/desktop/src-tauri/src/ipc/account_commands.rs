//! The IPC commands and DTOs of the DohFlow account (personal-cfo-2bxkg.6 slice d, ADR 0066-A).
//!
//! The thin layer between the account screens and [`crate::account`]. Each command is a
//! `#[tauri::command] #[specta::specta]` wrapper around a plain `*_impl` function that takes the
//! account state and its environment BY REFERENCE (the repository's pattern, and what lets a test
//! build its own instance). The wrappers run on a blocking thread: every one of them may make a
//! network call or read the Keychain.
//!
//! THIS FILE AND `crate::account` ARE THE NAMED ACCOUNT MODULES. No other desktop source may name
//! anything here (`scripts/check-unlock-path-independence.py`); the commands are registered in
//! `lib.rs` as bare tokens only. The DTOs live here, not in `dto.rs`, so the account's vocabulary
//! stays inside the fence.
//!
//! WHAT THE DTOS CARRY. States, closed sets and fixed codes, never copy: the screens own the words.
//! No secret crosses except the sign-in code, which is for the person to read and compare with the
//! email. There is no session token, poll token, local household or member id, or vault id in any
//! DTO. The roles are exactly `primary` and `partner`. A failed read leaves its field `None`: an
//! unknown answer is never a remembered or guessed one.

use std::time::Duration;

use platform_client::{
    Clock, Ending, Entitlement, HouseholdLink, Phase, Role, ServerSignOut, SignOutReport,
    StorageProblem, Transport, WaitlistState,
};
use platform_traits::{SecretStore, UnavailableReason};
use serde::{Deserialize, Serialize};
use specta::Type;
use specta_typescript::Number;

use crate::account::{
    self, AccountState, Begin, Devices, Env, Failure, Poll, Production, Reach, Session, Status,
};
use crate::ipc::IpcError;

// ---- DTOs ---------------------------------------------------------------------------------------

/// Where the session stands. `unknown` is a Keychain that did not answer cleanly: NOT signed out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum DohflowAccountSessionState {
    SignedOut,
    SigningIn,
    SignedIn,
    Unknown,
}

/// The session, from the Keychain and memory only: no network call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
pub struct DohflowAccountSessionDto {
    pub state: DohflowAccountSessionState,
    /// Why the Keychain could not be read, as a stable lowercase code, when `state` is `unknown`.
    pub storage_problem: Option<String>,
}

/// Whether the service could be reached for a read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum DohflowAccountReach {
    /// Nothing was asked: signed out, or no session.
    NotAsked,
    Ok,
    Offline,
    RateLimited,
    ServerError,
    /// The service no longer honors the stored session; it has been signed out on this Mac.
    SessionEnded,
}

/// A household role. There are exactly two (owner decision 2026-10-30): never a viewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum DohflowAccountRole {
    Primary,
    Partner,
}

/// The plan phases the client can read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum DohflowAccountPlanPhase {
    None,
    Active,
    Grace,
    Retention,
    Erased,
}

/// The on-the-list state of the account's own waitlist entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum DohflowAccountWaitlistState {
    CompGranted,
    OnTheList,
    NotOnTheList,
}

/// The account's household: the PLATFORM's household id (never the in-vault one) and the role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
pub struct DohflowAccountHouseholdDto {
    /// The platform-issued id the support row shows. Not a secret, and never logged.
    pub platform_household_id: String,
    pub role: DohflowAccountRole,
}

/// The household's plan, dates as ISO-8601 text exactly as the service sent them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
pub struct DohflowAccountPlanDto {
    pub phase: DohflowAccountPlanPhase,
    pub term_end: Option<String>,
    pub grace_ends_at: Option<String>,
    pub erase_at: Option<String>,
}

/// What the account card reads. Every field but `session` and `reach` is `None` when it is not
/// known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
pub struct DohflowAccountStatusDto {
    pub session: DohflowAccountSessionState,
    pub storage_problem: Option<String>,
    pub reach: DohflowAccountReach,
    pub household: Option<DohflowAccountHouseholdDto>,
    pub plan: Option<DohflowAccountPlanDto>,
    pub waitlist: Option<DohflowAccountWaitlistState>,
}

/// Input to begin a sign-in. The address is personal: `Debug` is redacted.
#[derive(Clone, Deserialize, Type)]
pub struct DohflowAccountSignInBeginInput {
    pub email: String,
}

impl std::fmt::Debug for DohflowAccountSignInBeginInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DohflowAccountSignInBeginInput")
            .field("email", &"[redacted]")
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum DohflowAccountSignInBeginOutcome {
    /// A link was sent; `code`, `expires_at_ms` and `poll_in_ms` are set.
    Started,
    /// A session already exists: sign out first.
    AlreadySignedIn,
    /// What was typed is not an email address. Nothing was sent.
    InvalidEmail,
    /// The Keychain cannot keep a session, so no link was begun (`storage_problem` says why).
    StorageUnavailable,
    Offline,
    RateLimited,
    Refused,
    ServerError,
}

/// How a sign-in began.
#[derive(Clone, PartialEq, Eq, Serialize, Type)]
pub struct DohflowAccountSignInBeginDto {
    pub outcome: DohflowAccountSignInBeginOutcome,
    /// The code the person compares with the email's. For display only; never logged.
    pub code: Option<String>,
    /// When the link expires, Unix milliseconds.
    #[specta(type = Option<Number>)]
    pub expires_at_ms: Option<u64>,
    /// How long to wait before the first poll.
    #[specta(type = Option<Number>)]
    pub poll_in_ms: Option<u64>,
    pub storage_problem: Option<String>,
}

impl std::fmt::Debug for DohflowAccountSignInBeginDto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DohflowAccountSignInBeginDto")
            .field("outcome", &self.outcome)
            .field("code", &self.code.as_ref().map(|_| "[redacted]"))
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum DohflowAccountSignInPollOutcome {
    /// No sign-in is running.
    NoSignIn,
    /// Not approved yet: poll again after `retry_in_ms`.
    Pending,
    Offline,
    RateLimited,
    /// Signed in and kept. `created` says whether the account is new.
    SignedIn,
    /// Over, and not by success: `ending` says how.
    Ended,
    /// Approved, but the Keychain would not keep the session, so it was signed out at once.
    StorageFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum DohflowAccountSignInEnding {
    Completed,
    Expired,
    Burned,
    /// The session was already collected and its answer lost: sign in again.
    Used,
    Invalid,
    Rejected,
    Stopped,
    TimedOut,
}

/// What one poll found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
pub struct DohflowAccountSignInPollDto {
    pub outcome: DohflowAccountSignInPollOutcome,
    #[specta(type = Option<Number>)]
    pub retry_in_ms: Option<u64>,
    pub created: Option<bool>,
    pub ending: Option<DohflowAccountSignInEnding>,
    pub storage_problem: Option<String>,
    /// For `storage_failed`: whether the service confirmed it signed the new session out.
    pub revoked: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum DohflowAccountServerSignOut {
    Revoked,
    NotRevoked,
    NoToken,
}

/// The result of signing out. Both halves always ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
pub struct DohflowAccountSignOutDto {
    pub server: DohflowAccountServerSignOut,
    /// Whether the Keychain item is gone. `false` means the delete failed.
    pub local_deleted: bool,
}

/// One device of the household's list (AC3: list-only, no enroll or revoke).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
pub struct DohflowAccountDeviceDto {
    pub device_id: String,
    pub device_key_fingerprint: String,
    pub enrolled_at: String,
    pub revoked_at: Option<String>,
    pub revoked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum DohflowAccountDevicesState {
    NotSignedIn,
    NoHousehold,
    /// The household has no Sync vault yet: an empty list, not an error.
    NoVaultYet,
    Listed,
    Offline,
    RateLimited,
    ServerError,
    SessionEnded,
}

/// The household's devices, revoked ones included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
pub struct DohflowAccountDevicesDto {
    pub state: DohflowAccountDevicesState,
    #[specta(type = Option<Number>)]
    pub device_limit: Option<u64>,
    pub devices: Vec<DohflowAccountDeviceDto>,
}

// ---- conversions --------------------------------------------------------------------------------

fn problem_code(problem: StorageProblem) -> String {
    match problem {
        StorageProblem::Unavailable(UnavailableReason::MissingEntitlement) => "missing_entitlement",
        StorageProblem::Unavailable(UnavailableReason::NoPasscode) => "no_passcode",
        StorageProblem::Unavailable(UnavailableReason::NoSecretService) => "no_secret_service",
        StorageProblem::Unavailable(UnavailableReason::Locked) => "locked",
        StorageProblem::Unavailable(UnavailableReason::Unsupported) => "unsupported",
        StorageProblem::Platform { .. } => "platform_error",
        StorageProblem::Authentication => "authentication",
        StorageProblem::Unreadable => "unreadable",
        StorageProblem::Refused => "refused",
        _ => "unavailable",
    }
    .to_owned()
}

fn session_parts(session: Session) -> (DohflowAccountSessionState, Option<String>) {
    match session {
        Session::SignedOut => (DohflowAccountSessionState::SignedOut, None),
        Session::SigningIn => (DohflowAccountSessionState::SigningIn, None),
        Session::SignedIn => (DohflowAccountSessionState::SignedIn, None),
        Session::Unknown(problem) => (
            DohflowAccountSessionState::Unknown,
            Some(problem_code(problem)),
        ),
    }
}

fn reach_dto(reach: Reach) -> DohflowAccountReach {
    match reach {
        Reach::NotAsked => DohflowAccountReach::NotAsked,
        Reach::Ok => DohflowAccountReach::Ok,
        Reach::Offline => DohflowAccountReach::Offline,
        Reach::RateLimited => DohflowAccountReach::RateLimited,
        Reach::ServerError => DohflowAccountReach::ServerError,
        Reach::SessionEnded => DohflowAccountReach::SessionEnded,
    }
}

fn household_dto(link: &HouseholdLink) -> DohflowAccountHouseholdDto {
    DohflowAccountHouseholdDto {
        platform_household_id: link.household_id.as_str().to_owned(),
        role: match link.role {
            Role::Primary => DohflowAccountRole::Primary,
            Role::Partner => DohflowAccountRole::Partner,
        },
    }
}

fn plan_dto(plan: &Entitlement) -> DohflowAccountPlanDto {
    DohflowAccountPlanDto {
        phase: match plan.phase {
            Phase::None => DohflowAccountPlanPhase::None,
            Phase::Active => DohflowAccountPlanPhase::Active,
            Phase::Grace => DohflowAccountPlanPhase::Grace,
            Phase::Retention => DohflowAccountPlanPhase::Retention,
            Phase::Erased => DohflowAccountPlanPhase::Erased,
        },
        term_end: plan.term_end.clone(),
        grace_ends_at: plan.grace_ends_at.clone(),
        erase_at: plan.erase_at.clone(),
    }
}

fn status_dto(status: &Status) -> DohflowAccountStatusDto {
    let (session, storage_problem) = session_parts(status.session);
    DohflowAccountStatusDto {
        session,
        storage_problem,
        reach: reach_dto(status.reach),
        household: status.household.as_ref().map(household_dto),
        plan: status.plan.as_ref().map(plan_dto),
        waitlist: status.waitlist.map(|w| match w {
            WaitlistState::CompGranted => DohflowAccountWaitlistState::CompGranted,
            WaitlistState::OnTheList => DohflowAccountWaitlistState::OnTheList,
            WaitlistState::NotOnTheList => DohflowAccountWaitlistState::NotOnTheList,
        }),
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn poll_dto(outcome: DohflowAccountSignInPollOutcome) -> DohflowAccountSignInPollDto {
    DohflowAccountSignInPollDto {
        outcome,
        retry_in_ms: None,
        created: None,
        ending: None,
        storage_problem: None,
        revoked: None,
    }
}

fn waiting(
    outcome: DohflowAccountSignInPollOutcome,
    retry_in: Duration,
) -> DohflowAccountSignInPollDto {
    DohflowAccountSignInPollDto {
        retry_in_ms: Some(millis(retry_in)),
        ..poll_dto(outcome)
    }
}

// ---- the operations (state and environment by reference) ----------------------------------------

/// The session as it stands: reads the Keychain the first time, sends nothing.
pub(crate) fn account_session_impl<T: Transport, S: SecretStore, C: Clock>(
    state: &AccountState,
    env: &Env<T, S, C>,
) -> DohflowAccountSessionDto {
    let (state, storage_problem) = session_parts(account::session(state, env));
    DohflowAccountSessionDto {
        state,
        storage_problem,
    }
}

/// The account card's reads: session, household and plan, waitlist state.
pub(crate) fn account_status_impl<T: Transport, S: SecretStore, C: Clock>(
    state: &AccountState,
    env: &Env<T, S, C>,
) -> DohflowAccountStatusDto {
    status_dto(&account::status(state, env))
}

/// Begins a sign-in through the system browser's email link.
pub(crate) fn account_sign_in_begin_impl<T: Transport, S: SecretStore, C: Clock>(
    state: &AccountState,
    env: &Env<T, S, C>,
    input: &DohflowAccountSignInBeginInput,
) -> DohflowAccountSignInBeginDto {
    let blank = |outcome| DohflowAccountSignInBeginDto {
        outcome,
        code: None,
        expires_at_ms: None,
        poll_in_ms: None,
        storage_problem: None,
    };
    match account::sign_in_begin(state, env, &input.email) {
        Begin::Started {
            code,
            expires_at_ms,
            poll_in,
        } => DohflowAccountSignInBeginDto {
            code: Some(code),
            expires_at_ms: Some(expires_at_ms),
            poll_in_ms: Some(millis(poll_in)),
            ..blank(DohflowAccountSignInBeginOutcome::Started)
        },
        Begin::AlreadySignedIn => blank(DohflowAccountSignInBeginOutcome::AlreadySignedIn),
        Begin::InvalidEmail => blank(DohflowAccountSignInBeginOutcome::InvalidEmail),
        Begin::Storage(problem) => DohflowAccountSignInBeginDto {
            storage_problem: Some(problem_code(problem)),
            ..blank(DohflowAccountSignInBeginOutcome::StorageUnavailable)
        },
        Begin::Failed(Failure::Offline) => blank(DohflowAccountSignInBeginOutcome::Offline),
        Begin::Failed(Failure::RateLimited) => blank(DohflowAccountSignInBeginOutcome::RateLimited),
        Begin::Failed(Failure::Refused) => blank(DohflowAccountSignInBeginOutcome::Refused),
        Begin::Failed(Failure::ServerError) => blank(DohflowAccountSignInBeginOutcome::ServerError),
    }
}

/// One poll of the running sign-in. The caller waits `retry_in_ms` between polls; a poll asked for
/// too early sends nothing.
pub(crate) fn account_sign_in_poll_impl<T: Transport, S: SecretStore, C: Clock>(
    state: &AccountState,
    env: &Env<T, S, C>,
) -> DohflowAccountSignInPollDto {
    match account::sign_in_poll(state, env) {
        Poll::NoSignIn => poll_dto(DohflowAccountSignInPollOutcome::NoSignIn),
        Poll::Pending { retry_in } => waiting(DohflowAccountSignInPollOutcome::Pending, retry_in),
        Poll::Offline { retry_in } => waiting(DohflowAccountSignInPollOutcome::Offline, retry_in),
        Poll::RateLimited { retry_in } => {
            waiting(DohflowAccountSignInPollOutcome::RateLimited, retry_in)
        }
        Poll::SignedIn { created } => DohflowAccountSignInPollDto {
            created: Some(created),
            ..poll_dto(DohflowAccountSignInPollOutcome::SignedIn)
        },
        Poll::Ended(ending) => DohflowAccountSignInPollDto {
            ending: Some(match ending {
                Ending::Completed => DohflowAccountSignInEnding::Completed,
                Ending::Expired => DohflowAccountSignInEnding::Expired,
                Ending::Burned => DohflowAccountSignInEnding::Burned,
                Ending::Used => DohflowAccountSignInEnding::Used,
                Ending::Invalid => DohflowAccountSignInEnding::Invalid,
                Ending::Rejected => DohflowAccountSignInEnding::Rejected,
                Ending::Stopped => DohflowAccountSignInEnding::Stopped,
                Ending::TimedOut => DohflowAccountSignInEnding::TimedOut,
            }),
            ..poll_dto(DohflowAccountSignInPollOutcome::Ended)
        },
        Poll::StorageFailed { problem, revoked } => DohflowAccountSignInPollDto {
            storage_problem: Some(problem_code(problem)),
            revoked: Some(revoked),
            ..poll_dto(DohflowAccountSignInPollOutcome::StorageFailed)
        },
    }
}

/// Stops the running sign-in on this Mac (the service has no cancel). Idempotent.
pub(crate) fn account_sign_in_stop_impl<T: Transport, S: SecretStore, C: Clock>(
    state: &AccountState,
    env: &Env<T, S, C>,
) -> DohflowAccountSessionDto {
    account::sign_in_stop(state);
    account_session_impl(state, env)
}

/// Signs out: the Keychain and the in-memory session first (under the state lock), then the
/// service, whatever it answers.
pub(crate) fn account_sign_out_impl<T: Transport, S: SecretStore, C: Clock>(
    state: &AccountState,
    env: &Env<T, S, C>,
) -> DohflowAccountSignOutDto {
    let SignOutReport {
        server,
        local_deleted,
    } = account::sign_out(state, env);
    DohflowAccountSignOutDto {
        server: match server {
            ServerSignOut::Revoked => DohflowAccountServerSignOut::Revoked,
            ServerSignOut::NotRevoked => DohflowAccountServerSignOut::NotRevoked,
            ServerSignOut::NoToken => DohflowAccountServerSignOut::NoToken,
        },
        local_deleted,
    }
}

/// The household's devices, list-only.
pub(crate) fn account_devices_impl<T: Transport, S: SecretStore, C: Clock>(
    state: &AccountState,
    env: &Env<T, S, C>,
) -> DohflowAccountDevicesDto {
    let empty = |state| DohflowAccountDevicesDto {
        state,
        device_limit: None,
        devices: Vec::new(),
    };
    match account::devices(state, env) {
        Devices::NotSignedIn => empty(DohflowAccountDevicesState::NotSignedIn),
        Devices::NoHousehold => empty(DohflowAccountDevicesState::NoHousehold),
        Devices::NoVaultYet => empty(DohflowAccountDevicesState::NoVaultYet),
        Devices::List(list) => DohflowAccountDevicesDto {
            state: DohflowAccountDevicesState::Listed,
            device_limit: Some(list.device_limit),
            devices: list
                .devices
                .iter()
                .map(|device| DohflowAccountDeviceDto {
                    device_id: device.device_id.clone(),
                    device_key_fingerprint: device.device_key_fingerprint.clone(),
                    enrolled_at: device.enrolled_at.clone(),
                    revoked_at: device.revoked_at.clone(),
                    revoked: device.is_revoked(),
                })
                .collect(),
        },
        Devices::Failed(reach) => empty(match reach {
            Reach::Offline => DohflowAccountDevicesState::Offline,
            Reach::RateLimited => DohflowAccountDevicesState::RateLimited,
            Reach::SessionEnded => DohflowAccountDevicesState::SessionEnded,
            Reach::NotAsked | Reach::Ok | Reach::ServerError => {
                DohflowAccountDevicesState::ServerError
            }
        }),
    }
}

// ---- the commands -------------------------------------------------------------------------------

/// Runs `operation` on a blocking thread against the process-global state and the real
/// environment, creating both on the first account command.
async fn run<R: Send + 'static>(
    app: tauri::AppHandle,
    operation: impl FnOnce(&AccountState, &Production) -> R + Send + 'static,
) -> Result<R, IpcError> {
    let identifier = app.config().identifier.clone();
    tauri::async_runtime::spawn_blocking(move || account::with_global(&identifier, operation))
        .await
        .map_err(|_| IpcError::Persistence("the account task failed".to_owned()))
}

#[tauri::command]
#[specta::specta]
pub async fn dohflow_account_session(
    app: tauri::AppHandle,
) -> Result<DohflowAccountSessionDto, IpcError> {
    run(app, account_session_impl).await
}

#[tauri::command]
#[specta::specta]
pub async fn dohflow_account_status(
    app: tauri::AppHandle,
) -> Result<DohflowAccountStatusDto, IpcError> {
    run(app, account_status_impl).await
}

#[tauri::command]
#[specta::specta]
pub async fn dohflow_account_sign_in_begin(
    app: tauri::AppHandle,
    input: DohflowAccountSignInBeginInput,
) -> Result<DohflowAccountSignInBeginDto, IpcError> {
    run(app, move |state, env| {
        account_sign_in_begin_impl(state, env, &input)
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn dohflow_account_sign_in_poll(
    app: tauri::AppHandle,
) -> Result<DohflowAccountSignInPollDto, IpcError> {
    run(app, account_sign_in_poll_impl).await
}

#[tauri::command]
#[specta::specta]
pub async fn dohflow_account_sign_in_stop(
    app: tauri::AppHandle,
) -> Result<DohflowAccountSessionDto, IpcError> {
    run(app, account_sign_in_stop_impl).await
}

#[tauri::command]
#[specta::specta]
pub async fn dohflow_account_sign_out(
    app: tauri::AppHandle,
) -> Result<DohflowAccountSignOutDto, IpcError> {
    run(app, account_sign_out_impl).await
}

#[tauri::command]
#[specta::specta]
pub async fn dohflow_account_devices(
    app: tauri::AppHandle,
) -> Result<DohflowAccountDevicesDto, IpcError> {
    run(app, account_devices_impl).await
}
