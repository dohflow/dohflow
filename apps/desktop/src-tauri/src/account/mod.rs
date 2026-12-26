//! The DohFlow account on this Mac (personal-cfo-2bxkg.6, ADR 0066-A).
//!
//! WHAT THIS IS. The state and the operations behind the account commands: the session in the
//! Keychain, the sign-in loop, the account, plan and device reads, sign-out. It is built on the
//! `platform-client` crate, the one place a request to the account service is made.
//!
//! THE ACCOUNT IS A CREDENTIAL, NEVER AN UNLOCK (ADR 0066-A decision 4). Nothing in the app outside
//! this module and `ipc/account_commands.rs` may name anything here; `scripts/check-unlock-path-
//! independence.py` fails the build if it does, and the vault, the kernel and every local feature
//! behave the same on any plan, with no account, offline. Nothing in this module reads the vault or
//! the kernel either: the platform client has no local household, member or vault id in its
//! vocabulary, so none can reach the service (AC8).
//!
//! THE STATE IS A LAZY PROCESS-GLOBAL, NEVER MANAGED (planning's conditions on slice d):
//! - `STATE` is created by the FIRST ACCOUNT COMMAND (`with_global`), never at startup, and
//!   `lib.rs` never `.manage()`s it, so the unlock path cannot construct it. A test builds an app,
//!   unlocks it and asserts the global is still uninitialized.
//! - Its initializer is `AccountState::new`: no I/O, no panic, nothing read. The Keychain is first
//!   read by an operation, under the lock.
//! - It is visible to the account commands only (`pub(crate)` here, fenced by the scan elsewhere,
//!   and never re-exported). Every operation below takes the state and its environment BY
//!   REFERENCE, so a test builds its own instance and never shares the global.
//! - The secrets it holds (the session, the poll token, the on-screen code, a pending revoke) are
//!   platform-client's zeroizing `Secret`s. Nothing here logs, and no error or `Debug` carries one.
//!
//! THE ENVIRONMENT (`Env`: the client, the Keychain store and the clock) is a second lazy
//! process-global, created on the first account command with the app's identifier, because the
//! Keychain store reads the app's own code signature. It is not the state.
//!
//! DESIGN CALLS, within the bridge contract (engineering; planning is told in the PR):
//! - The cadence of a sign-in is enforced here, not by the screen: a poll asked for before the
//!   service's interval has passed sends nothing and says how long to wait.
//! - A 401 on a read means the stored session is dead: it is signed out locally and the report says
//!   `SessionEnded`, rather than leaving a dead token to fail every later read.
//! - THE LOCK AND THE NETWORK. `status` and `devices` make their reads with the lock released, and
//!   so do the revoke retry that starts them and the SERVER call of a sign-out. `sign_in_begin`
//!   and `sign_in_poll` hold the lock across their own service call (and a poll's Keychain write
//!   and revoke): they are one-shot, user-started steps, and the lock is what keeps a restart, a
//!   stop and a poll from interleaving. A `session` or `sign_in_stop` that arrives during one
//!   waits at most as long as that call, which the transport bounds (a global 60 s timeout in
//!   `platform-client`; a poll that also has to revoke is two calls).
//! - SIGN-OUT ORDER (personal-cfo-2bxkg.6's sign-out-order criterion). Every sign-out path (`sign_out`, and the sign-out of a
//!   dead session) clears the in-memory session AND deletes the Keychain item while holding the
//!   lock; only the service revoke runs after it is released. The Keychain has one fixed item, so
//!   a delete that ran after a slow revoke could remove the item of a sign-in made meanwhile and
//!   leave the person signed out at the next launch with that new server session unrevoked.
//! - Reads that fail leave their field `None`: an unknown answer is never a remembered or guessed
//!   one (AC8's "never 'you're on the list' when unknown").

mod keychain;
mod sync_transport;
#[cfg(test)]
mod tests;

use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use platform_client::{
    ActiveSession, CallError, Clock, DeviceList, Ending, Entitlement, HouseholdLink, Loaded,
    PendingRevoke, PlatformClient, Progress, Secret, SessionStore, SignInFlow, SignOutReport,
    StorageProblem, SystemClock, Transport, UreqTransport, WaitlistState,
};
use platform_traits::SecretStore;

pub(crate) use keychain::Keychain;

/// The longest an email address is sent (RFC 5321's limit). A longer one is not an address.
const MAX_EMAIL_LEN: usize = 254;

/// What an operation needs besides the state: the service client, the Keychain store and the
/// clock. The app builds one for the real service; a test builds its own around fakes.
pub(crate) struct Env<T: Transport, S: SecretStore, C: Clock> {
    client: PlatformClient<T>,
    sessions: SessionStore<S>,
    clock: C,
}

impl<T: Transport, S: SecretStore, C: Clock> Env<T, S, C> {
    pub(crate) fn new(client: PlatformClient<T>, store: S, clock: C) -> Self {
        Self {
            client,
            sessions: SessionStore::new(store),
            clock,
        }
    }
}

/// The environment of the real app: the pinned service, the Keychain, the system clock.
pub(crate) type Production = Env<UreqTransport, Keychain, SystemClock>;

/// Builds the real app's environment. A free function, not a method on the alias: a named account
/// module adds no methods to a type the scan cannot see it defining.
fn production_env(bundle_id: &str) -> Production {
    Env::new(
        PlatformClient::new(),
        Keychain::production(bundle_id),
        SystemClock,
    )
}

/// Where the session stands. Never invented: `Unknown` is a Keychain that did not answer cleanly,
/// which is NOT signed out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Session {
    SignedOut,
    SigningIn,
    SignedIn,
    Unknown(StorageProblem),
}

enum Slot {
    /// The Keychain has not been read in this process yet.
    NotLoaded,
    SignedOut,
    SignedIn(ActiveSession),
    Unknown(StorageProblem),
}

struct Flow {
    flow: SignInFlow,
    /// Unix milliseconds before which a poll sends nothing.
    next_poll_ms: u64,
}

struct Inner {
    slot: Slot,
    flow: Option<Flow>,
    /// A session the service issued that this app could not keep, whose sign-out has not landed.
    revoke: Option<PendingRevoke>,
}

/// The account's state: one per process, created by the first account command.
pub(crate) struct AccountState {
    inner: Mutex<Inner>,
}

impl AccountState {
    /// An empty state. This is the initializer of the process-global: it does no I/O, reads
    /// nothing and cannot panic.
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                slot: Slot::NotLoaded,
                flow: None,
                revoke: None,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // A panic while the lock was held leaves only plain data behind; carry on with it.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

static STATE: OnceLock<AccountState> = OnceLock::new();
static PRODUCTION: OnceLock<Production> = OnceLock::new();

/// Runs `f` with the process-global state and the real environment, creating both on the first
/// call. The account commands are the only callers.
pub(crate) fn with_global<R>(
    bundle_id: &str,
    f: impl FnOnce(&AccountState, &Production) -> R,
) -> R {
    let state = STATE.get_or_init(AccountState::new);
    let env = PRODUCTION.get_or_init(|| production_env(bundle_id));
    f(state, env)
}

/// Whether the process-global state exists yet. Test only: the state is created by an account
/// command and by nothing else.
#[cfg(test)]
pub(crate) fn global_initialized() -> bool {
    STATE.get().is_some()
}

fn ensure_loaded<T: Transport, S: SecretStore, C: Clock>(inner: &mut Inner, env: &Env<T, S, C>) {
    if matches!(inner.slot, Slot::NotLoaded) {
        inner.slot = match env.sessions.load() {
            Loaded::SignedOut => Slot::SignedOut,
            Loaded::Session(token) => Slot::SignedIn(ActiveSession::from_stored(token)),
            Loaded::Unknown(problem) => Slot::Unknown(problem),
        };
    }
}

fn view(inner: &Inner) -> Session {
    match &inner.slot {
        Slot::SignedIn(_) => Session::SignedIn,
        Slot::Unknown(problem) => Session::Unknown(*problem),
        Slot::SignedOut | Slot::NotLoaded if inner.flow.is_some() => Session::SigningIn,
        Slot::SignedOut | Slot::NotLoaded => Session::SignedOut,
    }
}

/// One more try at a sign-out that did not land while the process lives (bridge contract 6(b)). A
/// 401 counts as done (`PendingRevoke::retry`), so the handle never lingers on a dead token.
fn retry_revoke<T: Transport, S: SecretStore, C: Clock>(inner: &mut Inner, env: &Env<T, S, C>) {
    if let Some(pending) = inner.revoke.take() {
        if let Err(pending) = pending.retry(&env.client) {
            inner.revoke = Some(pending);
        }
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// The session as it stands. Reads the Keychain the first time it is asked, sends nothing.
pub(crate) fn session<T: Transport, S: SecretStore, C: Clock>(
    state: &AccountState,
    env: &Env<T, S, C>,
) -> Session {
    let mut inner = state.lock();
    ensure_loaded(&mut inner, env);
    view(&inner)
}

/// Why a call to the service did not give its answer, as the states the account card shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    /// No answer: DNS, TLS, a timeout.
    Offline,
    /// The service asked for fewer requests.
    RateLimited,
    /// The service refused the request.
    Refused,
    /// A server error or an answer outside the contract.
    ServerError,
}

fn failure_of(error: &CallError) -> Failure {
    match error {
        CallError::Network => Failure::Offline,
        CallError::RateLimited { .. } => Failure::RateLimited,
        CallError::Refused { .. } => Failure::Refused,
        CallError::Unauthorized
        | CallError::NotFound { .. }
        | CallError::Server { .. }
        | CallError::BadResponse => Failure::ServerError,
    }
}

/// How a sign-in began.
pub(crate) enum Begin {
    /// A link was sent. `code` is for the person to compare with the email; `poll_in` is the wait
    /// before the first poll.
    Started {
        code: String,
        expires_at_ms: u64,
        poll_in: Duration,
    },
    /// A session already exists: sign out first (a new one would replace it without telling the
    /// service).
    AlreadySignedIn,
    /// What was typed is not an email address. Nothing was sent.
    InvalidEmail,
    /// The Keychain cannot keep a session, so no link was begun.
    Storage(StorageProblem),
    Failed(Failure),
}

impl std::fmt::Debug for Begin {
    /// The code is on-screen text for the person only: never printed, like `DohflowAccountSignInBeginDto`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Started {
                expires_at_ms,
                poll_in,
                ..
            } => f
                .debug_struct("Started")
                .field("code", &"[redacted]")
                .field("expires_at_ms", expires_at_ms)
                .field("poll_in", poll_in)
                .finish(),
            Self::AlreadySignedIn => f.write_str("AlreadySignedIn"),
            Self::InvalidEmail => f.write_str("InvalidEmail"),
            Self::Storage(problem) => f.debug_tuple("Storage").field(problem).finish(),
            Self::Failed(failure) => f.debug_tuple("Failed").field(failure).finish(),
        }
    }
}

fn plausible_email(email: &str) -> bool {
    email.len() <= MAX_EMAIL_LEN
        && !email.chars().any(char::is_whitespace)
        && email
            .split_once('@')
            .is_some_and(|(local, domain)| !local.is_empty() && !domain.is_empty())
}

/// Begins a sign-in: a magic link to `email`, then a flow to poll. A flow already running is
/// dropped first (a restart is a new link). The email is sent in the one request and kept nowhere.
pub(crate) fn sign_in_begin<T: Transport, S: SecretStore, C: Clock>(
    state: &AccountState,
    env: &Env<T, S, C>,
    email: &str,
) -> Begin {
    let email = email.trim();
    if !plausible_email(email) {
        return Begin::InvalidEmail;
    }
    let mut inner = state.lock();
    ensure_loaded(&mut inner, env);
    retry_revoke(&mut inner, env);
    match &inner.slot {
        Slot::SignedIn(_) => return Begin::AlreadySignedIn,
        Slot::Unknown(problem) => return Begin::Storage(*problem),
        Slot::SignedOut | Slot::NotLoaded => {}
    }
    if let Err(problem) = env.sessions.ready_for_sign_in() {
        return Begin::Storage(problem);
    }
    inner.flow = None;
    match SignInFlow::begin(&env.client, email) {
        Ok(flow) => {
            let poll_in = flow.interval();
            let code = flow
                .code()
                .map(|code| code.expose().to_owned())
                .unwrap_or_default();
            let expires_at_ms = flow.expires_at_ms();
            let next_poll_ms = env.clock.now_ms().saturating_add(millis(poll_in));
            inner.flow = Some(Flow { flow, next_poll_ms });
            Begin::Started {
                code,
                expires_at_ms,
                poll_in,
            }
        }
        Err(error) => Begin::Failed(failure_of(&error)),
    }
}

/// What one poll found.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Poll {
    /// No sign-in is running.
    NoSignIn,
    /// Not approved yet: ask again after `retry_in`. Also the answer to a poll asked for too early,
    /// which sends nothing.
    Pending { retry_in: Duration },
    /// The service could not be reached: ask again after `retry_in` (backed off).
    Offline { retry_in: Duration },
    /// The service asked for fewer requests.
    RateLimited { retry_in: Duration },
    /// Approved and kept: the person is signed in. `created` is whether the account is new.
    SignedIn { created: bool },
    /// Over, and not by success (expired, burned, used, invalid, rejected, timed out).
    Ended(Ending),
    /// Approved, but the Keychain would not keep the session, so it is signed out at once.
    /// `revoked` is whether the service confirmed that; when it did not, the revoke is retried
    /// while the process lives.
    StorageFailed {
        problem: StorageProblem,
        revoked: bool,
    },
}

/// One poll of the running sign-in, or none when it is too early. The session comes back once, is
/// stored FIRST and only then held; the flow is over after that.
pub(crate) fn sign_in_poll<T: Transport, S: SecretStore, C: Clock>(
    state: &AccountState,
    env: &Env<T, S, C>,
) -> Poll {
    let mut inner = state.lock();
    let now = env.clock.now_ms();
    let progress = {
        let Some(running) = inner.flow.as_mut() else {
            return Poll::NoSignIn;
        };
        if now < running.next_poll_ms {
            return Poll::Pending {
                retry_in: Duration::from_millis(running.next_poll_ms - now),
            };
        }
        let progress = running.flow.poll(&env.client, &env.clock);
        if let Progress::Pending { retry_in }
        | Progress::Offline { retry_in }
        | Progress::RateLimited { retry_in } = &progress
        {
            running.next_poll_ms = now.saturating_add(millis(*retry_in));
        }
        progress
    };
    match progress {
        Progress::Pending { retry_in } => Poll::Pending { retry_in },
        Progress::Offline { retry_in } => Poll::Offline { retry_in },
        Progress::RateLimited { retry_in } => Poll::RateLimited { retry_in },
        Progress::Ended(ending) => {
            inner.flow = None;
            Poll::Ended(ending)
        }
        Progress::Complete(collected) => {
            inner.flow = None;
            let created = collected.created;
            match env.sessions.finish_sign_in(&env.client, collected) {
                Ok(active) => {
                    inner.slot = Slot::SignedIn(active);
                    Poll::SignedIn { created }
                }
                Err(failure) => {
                    inner.slot = Slot::SignedOut;
                    let revoked = failure.server_revoked();
                    let problem = failure.problem;
                    inner.revoke = failure.pending_revoke;
                    Poll::StorageFailed { problem, revoked }
                }
            }
        }
    }
}

/// Stops the running sign-in locally. The service has no cancel; the link dies unused. Idempotent.
pub(crate) fn sign_in_stop(state: &AccountState) {
    let mut inner = state.lock();
    if let Some(mut running) = inner.flow.take() {
        running.flow.stop();
    }
}

/// Signs out. A running sign-in is stopped. UNDER THE LOCK the held session is taken, the Keychain
/// item is deleted and the in-memory session is gone (with nothing in memory the token is read from
/// the Keychain first); only then is the lock released and the service told. A sign-in that is
/// approved and stored while the service call is in flight is therefore never touched by it.
pub(crate) fn sign_out<T: Transport, S: SecretStore, C: Clock>(
    state: &AccountState,
    env: &Env<T, S, C>,
) -> SignOutReport {
    let local = {
        let mut inner = state.lock();
        if let Some(mut running) = inner.flow.take() {
            running.flow.stop();
        }
        let held = match std::mem::replace(&mut inner.slot, Slot::SignedOut) {
            Slot::SignedIn(active) => Some(active),
            Slot::NotLoaded | Slot::SignedOut | Slot::Unknown(_) => None,
        };
        env.sessions.sign_out_locally(held)
    };
    local.revoke(&env.client)
}

/// What a read of the service found out about whether it could be reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reach {
    /// Nothing was asked (signed out, or no session).
    NotAsked,
    Ok,
    Offline,
    RateLimited,
    ServerError,
    /// The service no longer honors the stored session; it has been signed out locally.
    SessionEnded,
}

fn reach_of(errors: &[CallError]) -> Reach {
    if errors.iter().any(|e| matches!(e, CallError::Unauthorized)) {
        Reach::SessionEnded
    } else if errors.iter().any(|e| matches!(e, CallError::Network)) {
        Reach::Offline
    } else if errors
        .iter()
        .any(|e| matches!(e, CallError::RateLimited { .. }))
    {
        Reach::RateLimited
    } else if errors.is_empty() {
        Reach::Ok
    } else {
        Reach::ServerError
    }
}

/// The account card's reads.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Status {
    pub(crate) session: Session,
    pub(crate) reach: Reach,
    /// `None` when signed out, in no household yet, or not known.
    pub(crate) household: Option<HouseholdLink>,
    /// `None` when there is no household or it is not known.
    pub(crate) plan: Option<Entitlement>,
    /// `None` when not known: never a remembered answer.
    pub(crate) waitlist: Option<WaitlistState>,
}

/// The session token as a copy for a call made with the lock released, or `None` when not signed
/// in. A `Secret` zeroes its bytes when dropped.
fn token_for_reads<T: Transport, S: SecretStore, C: Clock>(
    state: &AccountState,
    env: &Env<T, S, C>,
) -> (Session, Option<Secret>) {
    let (pending, token, shown) = {
        let mut inner = state.lock();
        ensure_loaded(&mut inner, env);
        let token = match &inner.slot {
            Slot::SignedIn(active) => Some(Secret::new(active.token().expose().to_owned())),
            Slot::NotLoaded | Slot::SignedOut | Slot::Unknown(_) => None,
        };
        (inner.revoke.take(), token, view(&inner))
    };
    // The retry is a service call, made with the lock released.
    if let Some(pending) = pending {
        if let Err(pending) = pending.retry(&env.client) {
            let mut inner = state.lock();
            if inner.revoke.is_none() {
                inner.revoke = Some(pending);
            }
        }
    }
    (shown, token)
}

/// Signs the stored session out locally because the service no longer honors it, but only if it is
/// still the session a read was made with (the person may have signed out and in again meanwhile).
fn end_dead_session<T: Transport, S: SecretStore, C: Clock>(
    state: &AccountState,
    env: &Env<T, S, C>,
    token: &Secret,
) {
    let local = {
        let mut inner = state.lock();
        let same = matches!(&inner.slot, Slot::SignedIn(active) if active.token().expose() == token.expose());
        if same {
            match std::mem::replace(&mut inner.slot, Slot::SignedOut) {
                // The Keychain delete is made here, under the lock, like the slot change: a
                // delete after the service call could remove a newer sign-in's item.
                Slot::SignedIn(active) => Some(env.sessions.sign_out_locally(Some(active))),
                _ => None,
            }
        } else {
            None
        }
    };
    // Only the service call is made with the lock released.
    if let Some(local) = local {
        let _ = local.revoke(&env.client);
    }
}

/// Reads the account, its household and plan, and the waitlist state. Network calls are made with
/// the lock released, so a sign-in poll is never held up behind them.
pub(crate) fn status<T: Transport, S: SecretStore, C: Clock>(
    state: &AccountState,
    env: &Env<T, S, C>,
) -> Status {
    let (session, token) = token_for_reads(state, env);
    let Some(token) = token else {
        return Status {
            session,
            reach: Reach::NotAsked,
            household: None,
            plan: None,
            waitlist: None,
        };
    };
    let mut errors = Vec::new();
    let (mut household, mut plan) = (None, None);
    match env.client.account(&token) {
        Ok(account) => {
            if let Some(link) = account.household {
                match env.client.entitlement(&token, &link.household_id) {
                    Ok(entitlement) => {
                        plan = Some(entitlement);
                        household = Some(link);
                    }
                    // Not a member any more: no household to show.
                    Err(CallError::NotFound { .. }) => {}
                    Err(error) => {
                        errors.push(error);
                        household = Some(link);
                    }
                }
            }
        }
        Err(error) => errors.push(error),
    }
    let waitlist = if errors.is_empty() {
        match env.client.waitlist_status(&token) {
            Ok(waitlist) => Some(waitlist),
            Err(error) => {
                errors.push(error);
                None
            }
        }
    } else {
        None
    };
    let reach = reach_of(&errors);
    if reach == Reach::SessionEnded {
        end_dead_session(state, env, &token);
        return Status {
            session: Session::SignedOut,
            reach,
            household: None,
            plan: None,
            waitlist: None,
        };
    }
    Status {
        session,
        reach,
        household,
        plan,
        waitlist,
    }
}

/// What the device list read found.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Devices {
    NotSignedIn,
    /// Signed in, in no household (or no longer a member of it).
    NoHousehold,
    /// The household has no Sync vault yet, so there are no devices to list.
    NoVaultYet,
    List(DeviceList),
    /// The list could not be read, and why. `SessionEnded` means the session was signed out.
    Failed(Reach),
}

/// Reads the household's devices, list-only (AC3): the account for the platform household id,
/// then the list. Revoked devices are included.
pub(crate) fn devices<T: Transport, S: SecretStore, C: Clock>(
    state: &AccountState,
    env: &Env<T, S, C>,
) -> Devices {
    let (_, token) = token_for_reads(state, env);
    let Some(token) = token else {
        return Devices::NotSignedIn;
    };
    let answer = match env.client.account(&token) {
        Ok(account) => match account.household {
            None => return Devices::NoHousehold,
            Some(link) => match env.client.devices(&token, &link.household_id) {
                Ok(list) => return Devices::List(list),
                Err(CallError::NotFound { code }) if code == "VaultNotBound" => {
                    return Devices::NoVaultYet;
                }
                Err(CallError::NotFound { .. }) => return Devices::NoHousehold,
                Err(error) => error,
            },
        },
        Err(error) => error,
    };
    let reach = reach_of(std::slice::from_ref(&answer));
    if reach == Reach::SessionEnded {
        end_dead_session(state, env, &token);
    }
    Devices::Failed(reach)
}
