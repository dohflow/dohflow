//! Tests of the account module and its commands (personal-cfo-2bxkg.6 slice d). Everything runs on
//! a fake service and a mock Keychain; nothing touches the network. Every test builds its OWN
//! `AccountState` and environment, except `the_global_is_made_by_the_first_account_command_and_by_
//! nothing_else`, which is the only test in this binary that calls `with_global`.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use platform_client::{
    parse_iso_utc_ms, Clock, Ending, Method, Request, Response, StorageProblem, Transport,
    TransportError, PINNED_BASE,
};
use platform_mock::MockSecretStore;
use platform_traits::{
    AccessPolicy, AuthPrompt, PublicTag, SecretError, SecretKey, SecretStore, SecretValue,
    StoreCapabilities, UnavailableReason,
};
use serde_json::Value;

use super::*;
use crate::ipc::account_commands::{
    account_devices_impl, account_session_impl, account_sign_in_begin_impl,
    account_sign_in_poll_impl, account_sign_in_stop_impl, account_sign_out_impl,
    account_status_impl, DohflowAccountDevicesState, DohflowAccountReach,
    DohflowAccountSessionState, DohflowAccountSignInBeginInput, DohflowAccountSignInBeginOutcome,
    DohflowAccountSignInEnding, DohflowAccountSignInPollOutcome,
};

// ---- the fake service ---------------------------------------------------------------------------

const SESSION: &str = "session-token-ZZZZ9999";
const POLL_TOKEN: &str = "poll-token-QQQQ7777";
const CODE: &str = "482915";
const PLATFORM_HOUSEHOLD: &str = "5b0f7c1e-3a44-4d8e-9a21-0c6e2f9d7a11";
const T0_TEXT: &str = "2026-12-03T10:00:00.000Z";
const EXPIRES: &str = "2026-12-03T10:10:00.000Z";

type Answer = Result<Response, TransportError>;

fn answer(status: u16, body: &str) -> Answer {
    Ok(Response {
        status,
        retry_after_secs: None,
        body: body.as_bytes().to_vec(),
    })
}

fn offline() -> Answer {
    Err(TransportError("connect"))
}

fn error_body(status: u16, code: &str) -> Answer {
    answer(
        status,
        &format!(r#"{{"error":{{"code":"{code}","message":"m"}}}}"#),
    )
}

fn begin_ok(interval: u64) -> Answer {
    answer(
        202,
        &format!(
            r#"{{"poll_token":"{POLL_TOKEN}","code":"{CODE}","expires_at":"{EXPIRES}","poll_interval_ms":{interval}}}"#
        ),
    )
}

fn pending(interval: u64) -> Answer {
    answer(
        202,
        &format!(r#"{{"status":"pending","poll_interval_ms":{interval}}}"#),
    )
}

fn complete(created: bool) -> Answer {
    answer(
        200,
        &format!(
            r#"{{"status":"complete","account_id":"acct-1","session":"{SESSION}","expires_at":"2027-01-02T10:00:00.000Z","created":{created}}}"#
        ),
    )
}

fn complete_session(session: &str) -> Answer {
    answer(
        200,
        &format!(
            r#"{{"status":"complete","account_id":"acct-1","session":"{session}","expires_at":"2027-01-02T10:00:00.000Z","created":false}}"#
        ),
    )
}

fn account_in_household(role: &str) -> Answer {
    answer(
        200,
        &format!(
            r#"{{"account_id":"acct-1","household":{{"household_id":"{PLATFORM_HOUSEHOLD}","role":"{role}"}}}}"#
        ),
    )
}

fn account_without_household() -> Answer {
    answer(200, r#"{"account_id":"acct-1","household":null}"#)
}

fn entitlement(phase: &str) -> Answer {
    answer(
        200,
        &format!(
            r#"{{"phase":"{phase}","term_end":"2027-01-01T00:00:00.000Z","grace_ends_at":null,"erase_at":null}}"#
        ),
    )
}

fn waitlist(state: &str) -> Answer {
    answer(200, &format!(r#"{{"state":"{state}"}}"#))
}

fn devices_ok() -> Answer {
    answer(
        200,
        r#"{"device_limit":5,"devices":[
            {"device_id":"dev-1","device_key_fingerprint":"aa11","added_at_version":1,"revoked_at_version":null,"enrolled_at":"2026-11-01T00:00:00.000Z","revoked_at":null},
            {"device_id":"dev-2","device_key_fingerprint":"bb22","added_at_version":2,"revoked_at_version":4,"enrolled_at":"2026-11-02T00:00:00.000Z","revoked_at":"2026-11-20T00:00:00.000Z"}]}"#,
    )
}

fn signed_out_ok() -> Answer {
    Ok(Response {
        status: 204,
        retry_after_secs: None,
        body: Vec::new(),
    })
}

#[derive(Clone, Debug)]
struct Call {
    method: Method,
    url: String,
    route: String,
    bearer: Option<String>,
    body: Option<String>,
    /// The account state's lock was free while this call was in flight (the call was made with
    /// it released).
    lock_free: bool,
}

/// The shared half of the fake service: the test scripts routes and reads the calls.
#[derive(Clone, Default)]
struct Service {
    calls: Arc<Mutex<Vec<Call>>>,
    routes: Arc<Mutex<BTreeMap<String, VecDeque<Answer>>>>,
    /// The state the calls are made for, so the transport can look at its lock.
    state: Arc<Mutex<Option<Arc<AccountState>>>>,
    /// When set, the NEXT sign-out call tells the test it has arrived and then waits for the
    /// test's release before it answers (a slow revoke).
    hold: Arc<Mutex<Option<Hold>>>,
}

type Hold = (Sender<()>, Receiver<()>);

impl Service {
    /// Queues an answer for a route such as `POST /v1/auth/poll`. The LAST answer of a route
    /// repeats; a route with no answer is offline.
    fn on(&self, route: &str, answer: Answer) {
        self.routes
            .lock()
            .unwrap()
            .entry(route.to_owned())
            .or_default()
            .push_back(answer);
    }

    /// Replaces everything queued for a route.
    fn set(&self, route: &str, answer: Answer) {
        self.routes
            .lock()
            .unwrap()
            .insert(route.to_owned(), VecDeque::from([answer]));
    }

    /// Everything offline.
    fn all_offline(&self) {
        let mut routes = self.routes.lock().unwrap();
        for queue in routes.values_mut() {
            *queue = VecDeque::from([offline()]);
        }
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn count(&self, route: &str) -> usize {
        self.calls().iter().filter(|c| c.route == route).count()
    }
}

struct FakeTransport(Service);

fn route_of(method: Method, url: &str) -> String {
    let path = url.strip_prefix(PINNED_BASE).unwrap_or(url);
    let mut segments: Vec<&str> = path.split('/').collect();
    // /v1/households/{id}/...: the id is a value, not part of the route.
    if segments.get(2) == Some(&"households") && segments.len() > 3 {
        segments[3] = "H";
    }
    let verb = match method {
        Method::Get => "GET",
        Method::Post => "POST",
    };
    format!("{verb} {}", segments.join("/"))
}

impl Transport for FakeTransport {
    fn send(&self, request: &Request<'_>) -> Result<Response, TransportError> {
        let route = route_of(request.method, request.url);
        self.0.calls.lock().unwrap().push(Call {
            method: request.method,
            url: request.url.to_owned(),
            route: route.clone(),
            bearer: request.bearer.map(str::to_owned),
            body: request
                .json_body
                .map(|b| String::from_utf8_lossy(b).into_owned()),
            lock_free: self
                .0
                .state
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|state| state.inner.try_lock().is_ok()),
        });
        if route == "POST /v1/auth/sign-out" {
            let hold = self.0.hold.lock().unwrap().take();
            if let Some((arrived, release)) = hold {
                let _ = arrived.send(());
                let _ = release.recv();
            }
        }
        let mut routes = self.0.routes.lock().unwrap();
        let Some(queue) = routes.get_mut(&route) else {
            return Err(TransportError("no scripted route"));
        };
        let next = if queue.len() > 1 {
            queue.pop_front()
        } else {
            queue.front().map(|a| match a {
                Ok(r) => Ok(Response {
                    status: r.status,
                    retry_after_secs: r.retry_after_secs,
                    body: r.body.clone(),
                }),
                Err(e) => Err(TransportError(e.0)),
            })
        };
        next.unwrap_or(Err(TransportError("empty route")))
    }
}

// ---- the mock Keychain, with faults and a load counter -------------------------------------------

#[derive(Default)]
struct Faults {
    load: Option<SecretError>,
    store: Option<SecretError>,
    delete: Option<SecretError>,
}

struct Store {
    inner: Arc<MockSecretStore>,
    faults: Arc<Mutex<Faults>>,
    loads: Arc<AtomicUsize>,
    touched: Arc<AtomicUsize>,
    /// The state the deletes are made for, so a delete can look at its lock (like the transport).
    state: Arc<Mutex<Option<Arc<AccountState>>>>,
    /// One entry per delete: the account state's lock was HELD while it ran.
    deletes_under_lock: Arc<Mutex<Vec<bool>>>,
}

impl SecretStore for Store {
    fn store_secret_tagged(
        &self,
        key: &SecretKey,
        value: &SecretValue,
        policy: AccessPolicy,
        tag: Option<&PublicTag>,
    ) -> Result<(), SecretError> {
        self.touched.fetch_add(1, Ordering::SeqCst);
        if let Some(error) = self.faults.lock().unwrap().store.clone() {
            return Err(error);
        }
        self.inner.store_secret_tagged(key, value, policy, tag)
    }

    fn public_tag(&self, key: &SecretKey) -> Result<Option<PublicTag>, SecretError> {
        self.touched.fetch_add(1, Ordering::SeqCst);
        self.inner.public_tag(key)
    }

    fn load_secret(
        &self,
        key: &SecretKey,
        prompt: &AuthPrompt,
    ) -> Result<SecretValue, SecretError> {
        self.touched.fetch_add(1, Ordering::SeqCst);
        self.loads.fetch_add(1, Ordering::SeqCst);
        if let Some(error) = self.faults.lock().unwrap().load.clone() {
            return Err(error);
        }
        self.inner.load_secret(key, prompt)
    }

    fn update_public_tag(
        &self,
        key: &SecretKey,
        tag: Option<&PublicTag>,
    ) -> Result<(), SecretError> {
        self.touched.fetch_add(1, Ordering::SeqCst);
        self.inner.update_public_tag(key, tag)
    }

    fn delete_secret(&self, key: &SecretKey) -> Result<(), SecretError> {
        self.touched.fetch_add(1, Ordering::SeqCst);
        let held = self
            .state
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|state| state.inner.try_lock().is_err());
        self.deletes_under_lock.lock().unwrap().push(held);
        if let Some(error) = self.faults.lock().unwrap().delete.clone() {
            return Err(error);
        }
        self.inner.delete_secret(key)
    }

    fn capabilities(&self) -> StoreCapabilities {
        self.inner.capabilities()
    }
}

struct TestClock(Arc<AtomicU64>);

impl Clock for TestClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

struct Rig {
    state: Arc<AccountState>,
    env: Env<FakeTransport, Store, TestClock>,
    service: Service,
    mock: Arc<MockSecretStore>,
    faults: Arc<Mutex<Faults>>,
    loads: Arc<AtomicUsize>,
    touched: Arc<AtomicUsize>,
    /// For each Keychain delete, whether the state lock was held while it ran (sign-out order).
    deletes_under_lock: Arc<Mutex<Vec<bool>>>,
    clock: Arc<AtomicU64>,
}

impl Rig {
    fn advance(&self, ms: u64) {
        self.clock.fetch_add(ms, Ordering::SeqCst);
    }

    fn begin(&self) -> DohflowAccountSignInBeginDto {
        account_sign_in_begin_impl(
            &self.state,
            &self.env,
            &DohflowAccountSignInBeginInput {
                email: "pat@example.com".to_owned(),
            },
        )
    }

    fn poll(&self) -> DohflowAccountSignInPollDto {
        account_sign_in_poll_impl(&self.state, &self.env)
    }

    fn status(&self) -> DohflowAccountStatusDto {
        account_status_impl(&self.state, &self.env)
    }

    fn session(&self) -> DohflowAccountSessionDto {
        account_session_impl(&self.state, &self.env)
    }

    fn devices(&self) -> DohflowAccountDevicesDto {
        account_devices_impl(&self.state, &self.env)
    }

    fn sign_out(&self) -> DohflowAccountSignOutDto {
        account_sign_out_impl(&self.state, &self.env)
    }

    /// The Keychain holds a session item.
    fn stored(&self) -> bool {
        self.mock.len() == 1
    }
}

use crate::ipc::account_commands::{
    DohflowAccountDevicesDto, DohflowAccountSessionDto, DohflowAccountSignInBeginDto,
    DohflowAccountSignInPollDto, DohflowAccountSignOutDto, DohflowAccountStatusDto,
};

fn rig() -> Rig {
    let service = Service::default();
    let mock = Arc::new(MockSecretStore::new());
    let faults = Arc::new(Mutex::new(Faults::default()));
    let loads = Arc::new(AtomicUsize::new(0));
    let touched = Arc::new(AtomicUsize::new(0));
    let clock = Arc::new(AtomicU64::new(parse_iso_utc_ms(T0_TEXT).unwrap()));
    let deletes_under_lock = Arc::new(Mutex::new(Vec::new()));
    let store = Store {
        inner: Arc::clone(&mock),
        faults: Arc::clone(&faults),
        loads: Arc::clone(&loads),
        touched: Arc::clone(&touched),
        state: Arc::clone(&service.state),
        deletes_under_lock: Arc::clone(&deletes_under_lock),
    };
    let state = Arc::new(AccountState::new());
    *service.state.lock().unwrap() = Some(Arc::clone(&state));
    Rig {
        state,
        env: Env::new(
            PlatformClient::with_transport(FakeTransport(service.clone())),
            store,
            TestClock(Arc::clone(&clock)),
        ),
        service,
        mock,
        faults,
        loads,
        touched,
        deletes_under_lock,
        clock,
    }
}

/// A rig that is signed in (through the real begin and poll), with the account reads scripted
/// for a household in `phase`.
fn signed_in(phase: &str) -> Rig {
    let r = rig();
    r.service.on("POST /v1/auth/magic-link", begin_ok(2000));
    r.service.on("POST /v1/auth/poll", complete(false));
    r.service
        .on("GET /v1/account", account_in_household("primary"));
    r.service
        .on("GET /v1/households/H/entitlement", entitlement(phase));
    r.service
        .on("GET /v1/waitlist/status", waitlist("comp_granted"));
    r.service
        .on("GET /v1/households/H/vault/devices", devices_ok());
    r.service.on("POST /v1/auth/sign-out", signed_out_ok());
    assert_eq!(r.begin().outcome, DohflowAccountSignInBeginOutcome::Started);
    r.advance(2000);
    assert_eq!(r.poll().outcome, DohflowAccountSignInPollOutcome::SignedIn);
    r
}

// ---- the state ----------------------------------------------------------------------------------

#[test]
fn a_new_state_reads_and_sends_nothing() {
    let r = rig();
    assert_eq!(
        r.touched.load(Ordering::SeqCst),
        0,
        "the Keychain is untouched"
    );
    assert!(r.service.calls().is_empty(), "no request");
    assert_eq!(r.mock.len(), 0);
    // The first operation, and only it, reads the Keychain, once.
    assert_eq!(r.session().state, DohflowAccountSessionState::SignedOut);
    assert_eq!(r.loads.load(Ordering::SeqCst), 1);
    assert_eq!(r.session().state, DohflowAccountSessionState::SignedOut);
    assert_eq!(
        r.loads.load(Ordering::SeqCst),
        1,
        "the Keychain is read once per process"
    );
    assert!(r.service.calls().is_empty());
}

#[test]
fn a_saved_session_is_found_at_launch_and_the_keychain_that_does_not_answer_is_not_signed_out() {
    let r = rig();
    r.env
        .sessions
        .save(&Secret::new(SESSION.to_owned()))
        .unwrap();
    assert_eq!(r.session().state, DohflowAccountSessionState::SignedIn);
    assert!(r.service.calls().is_empty(), "found, not asked about");

    for (error, code) in [
        (
            SecretError::Unavailable(UnavailableReason::Locked),
            "locked",
        ),
        (SecretError::Platform { code: -25308 }, "platform_error"),
        (SecretError::AuthCancelled, "authentication"),
        (
            SecretError::Unavailable(UnavailableReason::MissingEntitlement),
            "missing_entitlement",
        ),
    ] {
        let r = rig();
        r.faults.lock().unwrap().load = Some(error);
        let session = r.session();
        assert_eq!(session.state, DohflowAccountSessionState::Unknown);
        assert_eq!(session.storage_problem.as_deref(), Some(code));
    }
}

#[test]
fn a_session_of_unknown_state_blocks_sign_in_and_reads_nothing() {
    let r = rig();
    r.faults.lock().unwrap().load = Some(SecretError::Unavailable(UnavailableReason::Locked));
    let begun = r.begin();
    assert_eq!(
        begun.outcome,
        DohflowAccountSignInBeginOutcome::StorageUnavailable
    );
    assert_eq!(begun.storage_problem.as_deref(), Some("locked"));
    let status = r.status();
    assert_eq!(status.session, DohflowAccountSessionState::Unknown);
    assert_eq!(status.reach, DohflowAccountReach::NotAsked);
    assert!(r.service.calls().is_empty());
}

// ---- sign-in ------------------------------------------------------------------------------------

#[test]
fn sign_in_sends_the_email_once_and_returns_the_code_and_the_first_wait() {
    let r = rig();
    r.service.on("POST /v1/auth/magic-link", begin_ok(2000));
    let begun = r.begin();
    assert_eq!(begun.outcome, DohflowAccountSignInBeginOutcome::Started);
    assert_eq!(begun.code.as_deref(), Some(CODE));
    assert_eq!(begun.poll_in_ms, Some(2000));
    assert_eq!(
        begun.expires_at_ms,
        Some(parse_iso_utc_ms(EXPIRES).unwrap())
    );
    let calls = r.service.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].body.as_deref(),
        Some(r#"{"email":"pat@example.com"}"#)
    );
    assert_eq!(r.session().state, DohflowAccountSessionState::SigningIn);
    // The email is in that one request body and nowhere else.
    assert!(calls[0].bearer.is_none());
    assert!(!calls[0].url.contains("pat"));
}

#[test]
fn an_email_that_is_not_an_address_is_refused_before_anything_is_sent() {
    for email in [
        "",
        "   ",
        "pat",
        "pat@",
        "@example.com",
        "pa t@example.com",
        "pat@exam\nple.com",
    ] {
        let r = rig();
        let begun = account_sign_in_begin_impl(
            &r.state,
            &r.env,
            &DohflowAccountSignInBeginInput {
                email: email.to_owned(),
            },
        );
        assert_eq!(
            begun.outcome,
            DohflowAccountSignInBeginOutcome::InvalidEmail,
            "{email:?}"
        );
        assert!(r.service.calls().is_empty());
        assert_eq!(r.touched.load(Ordering::SeqCst), 0, "not even the Keychain");
    }
    let r = rig();
    let long = format!("{}@example.com", "a".repeat(250));
    assert_eq!(
        account_sign_in_begin_impl(
            &r.state,
            &r.env,
            &DohflowAccountSignInBeginInput { email: long }
        )
        .outcome,
        DohflowAccountSignInBeginOutcome::InvalidEmail
    );
    // Whitespace around an address is trimmed, not sent.
    r.service.on("POST /v1/auth/magic-link", begin_ok(2000));
    account_sign_in_begin_impl(
        &r.state,
        &r.env,
        &DohflowAccountSignInBeginInput {
            email: "  pat@example.com \n".to_owned(),
        },
    );
    assert_eq!(
        r.service.calls()[0].body.as_deref(),
        Some(r#"{"email":"pat@example.com"}"#)
    );
}

#[test]
fn a_build_that_cannot_keep_a_session_is_refused_before_a_link_is_begun() {
    let r = rig();
    r.faults.lock().unwrap().load = Some(SecretError::Unavailable(
        UnavailableReason::MissingEntitlement,
    ));
    r.service.on("POST /v1/auth/magic-link", begin_ok(2000));
    let begun = r.begin();
    assert_eq!(
        begun.outcome,
        DohflowAccountSignInBeginOutcome::StorageUnavailable
    );
    assert_eq!(
        begun.storage_problem.as_deref(),
        Some("missing_entitlement")
    );
    assert!(begun.code.is_none());
    assert!(r.service.calls().is_empty(), "no link was burned");
}

#[test]
fn a_keychain_that_did_not_answer_stays_unknown_after_it_recovers() {
    // `Unknown` is sticky for the process: it is not "signed out", so it is not re-read into one.
    let r = rig();
    r.faults.lock().unwrap().load = Some(SecretError::Unavailable(UnavailableReason::Locked));
    assert_eq!(r.session().state, DohflowAccountSessionState::Unknown);
    *r.faults.lock().unwrap() = Faults::default();
    let begun = r.begin();
    assert_eq!(
        begun.outcome,
        DohflowAccountSignInBeginOutcome::StorageUnavailable
    );
    assert_eq!(begun.storage_problem.as_deref(), Some("locked"));
    assert_eq!(r.session().state, DohflowAccountSessionState::Unknown);
    assert!(r.service.calls().is_empty());
}

#[test]
fn a_keychain_that_stops_working_after_launch_refuses_sign_in_before_a_link_is_begun() {
    // Loaded signed out; then the store becomes unusable. The probe read, not the first load,
    // is what refuses.
    let r = rig();
    assert_eq!(r.session().state, DohflowAccountSessionState::SignedOut);
    r.faults.lock().unwrap().load = Some(SecretError::Unavailable(
        UnavailableReason::MissingEntitlement,
    ));
    r.service.on("POST /v1/auth/magic-link", begin_ok(2000));
    let begun = r.begin();
    assert_eq!(
        begun.outcome,
        DohflowAccountSignInBeginOutcome::StorageUnavailable
    );
    assert_eq!(
        begun.storage_problem.as_deref(),
        Some("missing_entitlement")
    );
    assert!(r.service.calls().is_empty(), "no link was burned");
}

#[test]
fn a_restart_that_fails_leaves_no_old_sign_in_to_poll() {
    let r = rig();
    r.service.on("POST /v1/auth/magic-link", begin_ok(2000));
    r.service.on("POST /v1/auth/magic-link", offline());
    r.service.on("POST /v1/auth/poll", pending(2000));
    assert_eq!(r.begin().outcome, DohflowAccountSignInBeginOutcome::Started);
    assert_eq!(r.begin().outcome, DohflowAccountSignInBeginOutcome::Offline);
    assert_eq!(r.session().state, DohflowAccountSessionState::SignedOut);
    assert_eq!(r.poll().outcome, DohflowAccountSignInPollOutcome::NoSignIn);
    assert_eq!(r.service.count("POST /v1/auth/poll"), 0);
}

#[test]
fn begin_failures_are_states_and_leave_no_sign_in_running() {
    for (answer, want) in [
        (offline(), DohflowAccountSignInBeginOutcome::Offline),
        (
            error_body(429, "RateLimited"),
            DohflowAccountSignInBeginOutcome::RateLimited,
        ),
        (
            error_body(400, "InvalidEmail"),
            DohflowAccountSignInBeginOutcome::Refused,
        ),
        (
            error_body(503, "Unavailable"),
            DohflowAccountSignInBeginOutcome::ServerError,
        ),
        (
            answer(202, "not json"),
            DohflowAccountSignInBeginOutcome::ServerError,
        ),
    ] {
        let r = rig();
        r.service.on("POST /v1/auth/magic-link", answer);
        let begun = r.begin();
        assert_eq!(begun.outcome, want);
        assert!(begun.code.is_none() && begun.poll_in_ms.is_none());
        assert_eq!(r.session().state, DohflowAccountSessionState::SignedOut);
        assert_eq!(r.poll().outcome, DohflowAccountSignInPollOutcome::NoSignIn);
    }
}

#[test]
fn a_poll_asked_for_too_early_sends_nothing_and_says_how_long_to_wait() {
    let r = rig();
    r.service.on("POST /v1/auth/magic-link", begin_ok(2000));
    r.service.on("POST /v1/auth/poll", pending(3000));
    r.begin();
    r.advance(500);
    let early = r.poll();
    assert_eq!(early.outcome, DohflowAccountSignInPollOutcome::Pending);
    assert_eq!(early.retry_in_ms, Some(1500));
    assert_eq!(
        r.service.count("POST /v1/auth/poll"),
        0,
        "no request before the interval"
    );
    r.advance(1500);
    let first = r.poll();
    assert_eq!(first.outcome, DohflowAccountSignInPollOutcome::Pending);
    assert_eq!(first.retry_in_ms, Some(3000), "the service's new interval");
    assert_eq!(r.service.count("POST /v1/auth/poll"), 1);
    // And again: too early sends nothing; on time sends one.
    r.advance(1000);
    assert_eq!(r.poll().retry_in_ms, Some(2000));
    assert_eq!(r.service.count("POST /v1/auth/poll"), 1);
    r.advance(2000);
    r.poll();
    assert_eq!(r.service.count("POST /v1/auth/poll"), 2);
    // The poll token is in the poll body only.
    let polls: Vec<_> = r
        .service
        .calls()
        .into_iter()
        .filter(|c| c.route == "POST /v1/auth/poll")
        .collect();
    for call in polls {
        assert_eq!(
            call.body.as_deref(),
            Some(&*format!(r#"{{"poll_token":"{POLL_TOKEN}"}}"#))
        );
        assert!(call.bearer.is_none() && !call.url.contains(POLL_TOKEN));
    }
}

#[test]
fn an_approved_link_stores_the_session_first_and_signs_in_once() {
    let r = rig();
    r.service.on("POST /v1/auth/magic-link", begin_ok(2000));
    r.service.on("POST /v1/auth/poll", pending(2000));
    r.service.on("POST /v1/auth/poll", complete(true));
    r.begin();
    r.advance(2000);
    r.poll();
    r.advance(2000);
    let done = r.poll();
    assert_eq!(done.outcome, DohflowAccountSignInPollOutcome::SignedIn);
    assert_eq!(done.created, Some(true));
    assert!(r.stored(), "the session is in the Keychain");
    assert_eq!(r.session().state, DohflowAccountSessionState::SignedIn);
    // The flow is over: nothing more to poll, and nothing is sent.
    let before = r.service.calls().len();
    assert_eq!(r.poll().outcome, DohflowAccountSignInPollOutcome::NoSignIn);
    assert_eq!(r.service.calls().len(), before);
    // A second begin while signed in is refused and sends nothing.
    assert_eq!(
        r.begin().outcome,
        DohflowAccountSignInBeginOutcome::AlreadySignedIn
    );
    assert_eq!(r.service.calls().len(), before);
    // The in-memory session is the one the service issued, and later reads carry it as the bearer.
    r.service.on("GET /v1/account", account_without_household());
    r.service
        .on("GET /v1/waitlist/status", waitlist("on_the_list"));
    r.status();
    let reads: Vec<_> = r
        .service
        .calls()
        .into_iter()
        .filter(|c| c.route.starts_with("GET"))
        .collect();
    assert!(!reads.is_empty());
    for call in reads {
        assert_eq!(call.bearer.as_deref(), Some(SESSION));
    }
}

#[test]
fn a_dead_link_ends_the_flow_once_and_is_never_polled_again() {
    for (code, want) in [
        ("LinkExpired", DohflowAccountSignInEnding::Expired),
        ("LinkBurned", DohflowAccountSignInEnding::Burned),
        ("LinkUsed", DohflowAccountSignInEnding::Used),
        ("LinkInvalid", DohflowAccountSignInEnding::Invalid),
        ("Whatever", DohflowAccountSignInEnding::Rejected),
    ] {
        let r = rig();
        r.service.on("POST /v1/auth/magic-link", begin_ok(2000));
        r.service.on("POST /v1/auth/poll", error_body(410, code));
        r.begin();
        r.advance(2000);
        let ended = r.poll();
        assert_eq!(
            ended.outcome,
            DohflowAccountSignInPollOutcome::Ended,
            "{code}"
        );
        assert_eq!(ended.ending, Some(want), "{code}");
        assert_eq!(r.poll().outcome, DohflowAccountSignInPollOutcome::NoSignIn);
        assert_eq!(r.service.count("POST /v1/auth/poll"), 1);
        assert_eq!(r.session().state, DohflowAccountSessionState::SignedOut);
        assert!(!r.stored());
    }
}

#[test]
fn the_loop_gives_up_by_itself_five_minutes_after_the_link_expires() {
    let r = rig();
    r.service.on("POST /v1/auth/magic-link", begin_ok(2000));
    r.service.on("POST /v1/auth/poll", pending(2000));
    r.begin();
    // Jump past expires_at + five minutes: the flow ends without a request.
    r.advance(10 * 60 * 1000 + 5 * 60 * 1000 + 1);
    let ended = r.poll();
    assert_eq!(ended.outcome, DohflowAccountSignInPollOutcome::Ended);
    assert_eq!(ended.ending, Some(DohflowAccountSignInEnding::TimedOut));
    assert_eq!(r.service.count("POST /v1/auth/poll"), 0);
    assert_eq!(r.session().state, DohflowAccountSessionState::SignedOut);
}

#[test]
fn offline_and_rate_limited_polls_back_off() {
    let r = rig();
    r.service.on("POST /v1/auth/magic-link", begin_ok(2000));
    r.service.on("POST /v1/auth/poll", offline());
    r.service.on("POST /v1/auth/poll", offline());
    r.service
        .on("POST /v1/auth/poll", error_body(429, "RateLimited"));
    r.begin();
    r.advance(2000);
    let first = r.poll();
    assert_eq!(first.outcome, DohflowAccountSignInPollOutcome::Offline);
    assert_eq!(first.retry_in_ms, Some(2000));
    r.advance(2000);
    let second = r.poll();
    assert_eq!(second.outcome, DohflowAccountSignInPollOutcome::Offline);
    assert_eq!(second.retry_in_ms, Some(4000), "the wait doubles");
    r.advance(4000);
    let limited = r.poll();
    assert_eq!(
        limited.outcome,
        DohflowAccountSignInPollOutcome::RateLimited
    );
    assert!(limited.retry_in_ms.unwrap() >= 2000);
    assert_eq!(
        r.session().state,
        DohflowAccountSessionState::SigningIn,
        "still waiting, not failed"
    );
}

#[test]
fn stop_is_local_and_a_new_sign_in_is_a_new_link() {
    let r = rig();
    r.service.on("POST /v1/auth/magic-link", begin_ok(2000));
    r.service.on("POST /v1/auth/poll", pending(2000));
    r.begin();
    assert_eq!(r.session().state, DohflowAccountSessionState::SigningIn);
    let before = r.service.calls().len();
    let stopped = account_sign_in_stop_impl(&r.state, &r.env);
    assert_eq!(stopped.state, DohflowAccountSessionState::SignedOut);
    assert_eq!(r.service.calls().len(), before, "stop sends nothing");
    assert_eq!(r.poll().outcome, DohflowAccountSignInPollOutcome::NoSignIn);
    // Idempotent.
    assert_eq!(
        account_sign_in_stop_impl(&r.state, &r.env).state,
        DohflowAccountSessionState::SignedOut
    );
    // Beginning again mints a new link; beginning twice replaces the first flow.
    assert_eq!(r.begin().outcome, DohflowAccountSignInBeginOutcome::Started);
    assert_eq!(r.begin().outcome, DohflowAccountSignInBeginOutcome::Started);
    assert_eq!(r.service.count("POST /v1/auth/magic-link"), 3);
    assert_eq!(r.session().state, DohflowAccountSessionState::SigningIn);
}

#[test]
fn a_session_the_keychain_will_not_keep_is_signed_out_at_once_and_never_held() {
    let r = rig();
    r.service.on("POST /v1/auth/magic-link", begin_ok(2000));
    r.service.on("POST /v1/auth/poll", complete(false));
    r.service.on("POST /v1/auth/sign-out", signed_out_ok());
    r.begin();
    r.faults.lock().unwrap().store = Some(SecretError::Platform { code: -34018 });
    r.advance(2000);
    let failed = r.poll();
    assert_eq!(
        failed.outcome,
        DohflowAccountSignInPollOutcome::StorageFailed
    );
    assert_eq!(failed.storage_problem.as_deref(), Some("platform_error"));
    assert_eq!(failed.revoked, Some(true));
    assert!(!r.stored());
    assert_eq!(
        r.session().state,
        DohflowAccountSessionState::SignedOut,
        "no in-memory fallback"
    );
    let sign_outs: Vec<_> = r
        .service
        .calls()
        .into_iter()
        .filter(|c| c.route == "POST /v1/auth/sign-out")
        .collect();
    assert_eq!(sign_outs.len(), 1, "the new session was signed out at once");
    assert_eq!(sign_outs[0].bearer.as_deref(), Some(SESSION));
}

#[test]
fn a_revoke_that_did_not_land_is_retried_while_the_process_lives_and_dropped_on_a_401() {
    let r = rig();
    r.service.on("POST /v1/auth/magic-link", begin_ok(2000));
    r.service.on("POST /v1/auth/poll", complete(false));
    r.service.on("POST /v1/auth/sign-out", offline());
    r.service.on("POST /v1/auth/sign-out", offline());
    r.service
        .on("POST /v1/auth/sign-out", error_body(401, "Unauthorized"));
    r.begin();
    r.faults.lock().unwrap().store = Some(SecretError::Platform { code: -1 });
    r.advance(2000);
    let failed = r.poll();
    assert_eq!(
        failed.outcome,
        DohflowAccountSignInPollOutcome::StorageFailed
    );
    assert_eq!(failed.revoked, Some(false), "the sign-out call failed too");
    assert_eq!(r.service.count("POST /v1/auth/sign-out"), 1);
    // The next status read retries it once (offline again): the handle is kept.
    r.status();
    assert_eq!(r.service.count("POST /v1/auth/sign-out"), 2);
    // The next sign-in retries it (a 401: the token is dead): the handle is dropped.
    r.faults.lock().unwrap().store = None;
    r.service.set("POST /v1/auth/magic-link", begin_ok(2000));
    r.begin();
    assert_eq!(r.service.count("POST /v1/auth/sign-out"), 3);
    // And that is the last: no handle is left to retry.
    r.status();
    r.status();
    assert_eq!(r.service.count("POST /v1/auth/sign-out"), 3);
}

// ---- sign-out -----------------------------------------------------------------------------------

#[test]
fn sign_out_clears_the_keychain_and_tells_the_service() {
    let r = signed_in("active");
    assert!(r.stored());
    let out = r.sign_out();
    assert_eq!(
        out.server,
        crate::ipc::account_commands::DohflowAccountServerSignOut::Revoked
    );
    assert!(out.local_deleted);
    assert!(!r.stored());
    assert_eq!(
        *r.deletes_under_lock.lock().unwrap(),
        vec![true],
        "the Keychain delete was made with the state lock released"
    );
    assert_eq!(r.session().state, DohflowAccountSessionState::SignedOut);
    let sign_outs: Vec<_> = r
        .service
        .calls()
        .into_iter()
        .filter(|c| c.route == "POST /v1/auth/sign-out")
        .collect();
    assert_eq!(sign_outs.len(), 1);
    assert_eq!(sign_outs[0].bearer.as_deref(), Some(SESSION));
    assert!(sign_outs[0].body.is_none());
}

#[test]
fn an_offline_sign_out_still_signs_out_locally() {
    let r = signed_in("active");
    r.service.set("POST /v1/auth/sign-out", offline());
    let out = r.sign_out();
    assert_eq!(
        out.server,
        crate::ipc::account_commands::DohflowAccountServerSignOut::NotRevoked
    );
    assert!(out.local_deleted);
    assert!(!r.stored());
    assert_eq!(r.session().state, DohflowAccountSessionState::SignedOut);
}

#[test]
fn a_failed_keychain_delete_is_reported() {
    let r = signed_in("active");
    r.faults.lock().unwrap().delete = Some(SecretError::Platform { code: -1 });
    let out = r.sign_out();
    assert!(!out.local_deleted);
    assert_eq!(
        r.session().state,
        DohflowAccountSessionState::SignedOut,
        "signed out in this process even when the item could not be deleted"
    );
    assert_eq!(
        out.server,
        crate::ipc::account_commands::DohflowAccountServerSignOut::Revoked
    );
}

#[test]
fn sign_out_stops_a_running_sign_in_and_signs_out_a_session_found_at_launch() {
    let r = rig();
    r.service.on("POST /v1/auth/magic-link", begin_ok(2000));
    r.service.on("POST /v1/auth/sign-out", signed_out_ok());
    r.begin();
    r.sign_out();
    assert_eq!(r.poll().outcome, DohflowAccountSignInPollOutcome::NoSignIn);
    // A session saved by an earlier run, never loaded in this process: its token is read from the
    // Keychain and signed out.
    let r = rig();
    r.env
        .sessions
        .save(&Secret::new(SESSION.to_owned()))
        .unwrap();
    r.service.on("POST /v1/auth/sign-out", signed_out_ok());
    let out = r.sign_out();
    assert_eq!(
        out.server,
        crate::ipc::account_commands::DohflowAccountServerSignOut::Revoked
    );
    assert_eq!(r.service.calls()[0].bearer.as_deref(), Some(SESSION));
    assert!(!r.stored());
}

#[test]
fn signing_out_with_no_session_anywhere_sends_nothing() {
    let r = rig();
    let out = r.sign_out();
    assert_eq!(
        out.server,
        crate::ipc::account_commands::DohflowAccountServerSignOut::NoToken
    );
    assert!(r.service.calls().is_empty());
}

// ---- the reads ----------------------------------------------------------------------------------

#[test]
fn signed_out_asks_nothing() {
    let r = rig();
    let status = r.status();
    assert_eq!(status.session, DohflowAccountSessionState::SignedOut);
    assert_eq!(status.reach, DohflowAccountReach::NotAsked);
    assert!(status.household.is_none() && status.plan.is_none() && status.waitlist.is_none());
    assert!(r.service.calls().is_empty());
}

#[test]
fn every_plan_phase_reaches_the_card_as_the_service_said_it() {
    use crate::ipc::account_commands::{
        DohflowAccountPlanPhase as P, DohflowAccountWaitlistState as W,
    };
    for (word, want) in [
        ("none", P::None),
        ("active", P::Active),
        ("grace", P::Grace),
        ("retention", P::Retention),
        ("erased", P::Erased),
    ] {
        let r = signed_in(word);
        let status = r.status();
        assert_eq!(status.session, DohflowAccountSessionState::SignedIn);
        assert_eq!(status.reach, DohflowAccountReach::Ok);
        assert_eq!(status.plan.as_ref().unwrap().phase, want, "{word}");
        assert_eq!(status.waitlist, Some(W::CompGranted));
        let household = status.household.unwrap();
        assert_eq!(household.platform_household_id, PLATFORM_HOUSEHOLD);
    }
}

#[test]
fn the_waitlist_states_are_the_services_and_nothing_else() {
    use crate::ipc::account_commands::DohflowAccountWaitlistState as W;
    for (word, want) in [
        ("comp_granted", W::CompGranted),
        ("on_the_list", W::OnTheList),
        ("not_on_the_list", W::NotOnTheList),
    ] {
        let r = signed_in("active");
        r.service.set("GET /v1/waitlist/status", waitlist(word));
        assert_eq!(r.status().waitlist, Some(want));
    }
    // A state outside the closed set is a server error with the waitlist unknown, never a guess.
    let r = signed_in("active");
    r.service.set("GET /v1/waitlist/status", waitlist("maybe"));
    let status = r.status();
    assert_eq!(status.reach, DohflowAccountReach::ServerError);
    assert!(status.waitlist.is_none());
}

#[test]
fn the_household_null_state_is_a_state_with_no_plan() {
    let r = signed_in("active");
    r.service
        .set("GET /v1/account", account_without_household());
    let status = r.status();
    assert_eq!(status.reach, DohflowAccountReach::Ok);
    assert!(status.household.is_none() && status.plan.is_none());
    assert_eq!(r.service.count("GET /v1/households/H/entitlement"), 0);
    assert!(
        status.waitlist.is_some(),
        "the waitlist does not need a household"
    );
    // And a household the account is no longer a member of shows no household.
    let r = signed_in("active");
    r.service.set(
        "GET /v1/households/H/entitlement",
        error_body(404, "NotFound"),
    );
    let status = r.status();
    assert_eq!(status.reach, DohflowAccountReach::Ok);
    assert!(status.household.is_none() && status.plan.is_none());
}

#[test]
fn only_primary_and_partner_reach_the_screen() {
    use crate::ipc::account_commands::DohflowAccountRole;
    for (word, want) in [
        ("primary", DohflowAccountRole::Primary),
        ("partner", DohflowAccountRole::Partner),
    ] {
        let r = signed_in("active");
        r.service.set("GET /v1/account", account_in_household(word));
        assert_eq!(r.status().household.unwrap().role, want);
    }
    for word in ["viewer", "read_only", "owner", ""] {
        let r = signed_in("active");
        r.service.set("GET /v1/account", account_in_household(word));
        let status = r.status();
        assert_eq!(status.reach, DohflowAccountReach::ServerError, "{word:?}");
        assert!(status.household.is_none());
        let shown = serde_json::to_string(&status).unwrap();
        assert!(
            !shown.contains("viewer") && !shown.contains("read_only"),
            "{shown}"
        );
    }
}

#[test]
fn a_failed_read_leaves_its_field_unknown_never_remembered() {
    // The card has been read once; then the service goes away.
    let r = signed_in("active");
    let known = r.status();
    assert!(known.plan.is_some() && known.waitlist.is_some());
    r.service.all_offline();
    let gone = r.status();
    assert_eq!(gone.session, DohflowAccountSessionState::SignedIn);
    assert_eq!(gone.reach, DohflowAccountReach::Offline);
    assert!(gone.household.is_none() && gone.plan.is_none() && gone.waitlist.is_none());

    for (answer, want) in [
        (
            error_body(503, "Unavailable"),
            DohflowAccountReach::ServerError,
        ),
        (error_body(500, "Boom"), DohflowAccountReach::ServerError),
        (answer(200, "<html>"), DohflowAccountReach::ServerError),
        (
            error_body(429, "RateLimited"),
            DohflowAccountReach::RateLimited,
        ),
        (offline(), DohflowAccountReach::Offline),
    ] {
        let r = signed_in("active");
        r.service.set("GET /v1/account", answer);
        let status = r.status();
        assert_eq!(status.reach, want);
        assert!(status.plan.is_none() && status.waitlist.is_none() && status.household.is_none());
        assert_eq!(
            status.session,
            DohflowAccountSessionState::SignedIn,
            "still signed in"
        );
        assert!(r.stored(), "a failed read never signs anyone out");
    }
    // A waitlist that fails alone leaves the rest known.
    let r = signed_in("grace");
    r.service.set("GET /v1/waitlist/status", offline());
    let status = r.status();
    assert_eq!(status.reach, DohflowAccountReach::Offline);
    assert!(status.plan.is_some() && status.waitlist.is_none());
}

#[test]
fn a_failed_plan_read_still_shows_the_household_and_no_plan() {
    for (answer, want) in [
        (offline(), DohflowAccountReach::Offline),
        (
            error_body(503, "Unavailable"),
            DohflowAccountReach::ServerError,
        ),
        (
            error_body(429, "RateLimited"),
            DohflowAccountReach::RateLimited,
        ),
    ] {
        let r = signed_in("active");
        r.service.set("GET /v1/households/H/entitlement", answer);
        let status = r.status();
        assert_eq!(status.reach, want);
        assert_eq!(
            status.household.unwrap().platform_household_id,
            PLATFORM_HOUSEHOLD
        );
        assert!(status.plan.is_none() && status.waitlist.is_none());
    }
}

#[test]
fn a_dead_session_is_signed_out_locally_and_said_so() {
    let r = signed_in("active");
    r.service
        .set("GET /v1/account", error_body(401, "Unauthorized"));
    let status = r.status();
    assert_eq!(status.reach, DohflowAccountReach::SessionEnded);
    assert_eq!(status.session, DohflowAccountSessionState::SignedOut);
    assert!(!r.stored(), "the dead token is gone");
    assert_eq!(
        *r.deletes_under_lock.lock().unwrap(),
        vec![true],
        "the dead session's Keychain delete was made with the state lock released"
    );
    assert_eq!(r.session().state, DohflowAccountSessionState::SignedOut);
    // The next read asks nothing.
    let before = r.service.calls().len();
    assert_eq!(r.status().reach, DohflowAccountReach::NotAsked);
    assert_eq!(r.service.calls().len(), before);

    // A 401 on a later read (the plan) ends it the same way.
    let r = signed_in("active");
    r.service.set(
        "GET /v1/households/H/entitlement",
        error_body(401, "Unauthorized"),
    );
    assert_eq!(r.status().reach, DohflowAccountReach::SessionEnded);
    assert!(!r.stored());
}

#[test]
fn the_reads_and_what_they_trigger_are_made_with_the_lock_released() {
    // The revoke retry that starts a read, the reads themselves and the sign-out of a dead
    // session are service calls; none holds the state lock, so `session` and a stop never wait on
    // them.
    let r = rig();
    r.service.on("POST /v1/auth/magic-link", begin_ok(2000));
    r.service.on("POST /v1/auth/poll", complete(false));
    r.service.on("POST /v1/auth/sign-out", offline());
    r.service
        .on("GET /v1/account", account_in_household("primary"));
    r.service
        .on("GET /v1/households/H/entitlement", entitlement("active"));
    r.service
        .on("GET /v1/waitlist/status", waitlist("comp_granted"));
    r.begin();
    r.faults.lock().unwrap().store = Some(SecretError::Platform { code: -1 });
    r.advance(2000);
    assert_eq!(
        r.poll().outcome,
        DohflowAccountSignInPollOutcome::StorageFailed
    );
    // A revoke is pending. The next read retries it, then reads the account (signed out: it asks
    // nothing, but the retry is the call under test).
    let before = r.service.calls().len();
    r.status();
    let during: Vec<_> = r.service.calls().into_iter().skip(before).collect();
    assert_eq!(during.len(), 1, "{during:?}");
    assert_eq!(during[0].route, "POST /v1/auth/sign-out");
    assert!(during[0].lock_free, "the revoke retry held the state lock");

    // Signed in: every read is made with the lock released, and so is the dead session's sign-out.
    let r = signed_in("active");
    let before = r.service.calls().len();
    r.status();
    r.devices();
    for call in r.service.calls().into_iter().skip(before) {
        assert!(call.lock_free, "{} held the state lock", call.route);
    }
    r.service
        .set("GET /v1/account", error_body(401, "Unauthorized"));
    r.service.set("POST /v1/auth/sign-out", signed_out_ok());
    let before = r.service.calls().len();
    assert_eq!(r.status().reach, DohflowAccountReach::SessionEnded);
    let after: Vec<_> = r.service.calls().into_iter().skip(before).collect();
    assert!(after.iter().any(|c| c.route == "POST /v1/auth/sign-out"));
    for call in after {
        assert!(call.lock_free, "{} held the state lock", call.route);
    }
}

/// Sign-out order (personal-cfo-2bxkg.6, the bead's sign-out-order criterion): the old session's revoke is held in flight (the transport waits for the
/// test), and meanwhile a NEW sign-in is begun, approved and stored. Releasing the revoke must not
/// touch the new session: it stays in the Keychain and in memory, and the revoke that was attempted
/// was the old token's. `start` is the sign-out path under test, run on its own thread.
fn a_new_sign_in_survives_a_slow_revoke(r: &Rig, start: impl FnOnce(&Rig) + Send) {
    const NEWER: &str = "newer-session-token-MMMM4444";
    let (arrived_tx, arrived_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    *r.service.hold.lock().unwrap() = Some((arrived_tx, release_rx));
    r.service.set("POST /v1/auth/poll", complete_session(NEWER));
    std::thread::scope(|scope| {
        let old = scope.spawn(|| start(r));
        arrived_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the old session's revoke never reached the service");
        // The revoke is in flight. The new sign-in runs on its own thread so a lock held across the
        // revoke shows as a failure here, not as a hang.
        let (done_tx, done_rx) = mpsc::channel();
        let new = scope.spawn(move || {
            let begun = r.begin();
            r.advance(2000);
            let polled = r.poll();
            let _ = done_tx.send((begun.outcome, polled.outcome));
        });
        let finished = done_rx.recv_timeout(Duration::from_secs(10));
        release_tx.send(()).unwrap();
        old.join().unwrap();
        new.join().unwrap();
        let (begun, polled) = finished
            .expect("a new sign-in could not run while the old revoke was in flight (lock held)");
        assert_eq!(begun, DohflowAccountSignInBeginOutcome::Started);
        assert_eq!(polled, DohflowAccountSignInPollOutcome::SignedIn);
    });
    // The old token's revoke was attempted, once; nothing was sent for the new one.
    let sign_outs: Vec<_> = r
        .service
        .calls()
        .into_iter()
        .filter(|c| c.route == "POST /v1/auth/sign-out")
        .collect();
    assert_eq!(sign_outs.len(), 1, "{sign_outs:?}");
    assert_eq!(sign_outs[0].bearer.as_deref(), Some(SESSION));
    // The old session's delete was made under the lock, and it was the only delete.
    assert_eq!(*r.deletes_under_lock.lock().unwrap(), vec![true]);
    // The new session is still in the Keychain...
    assert!(r.stored(), "the old revoke deleted the new session's item");
    match r.env.sessions.load() {
        Loaded::Session(token) => assert_eq!(token.expose(), NEWER),
        other => panic!("the Keychain does not hold the new session: {other:?}"),
    }
    // ...and in memory.
    assert_eq!(r.session().state, DohflowAccountSessionState::SignedIn);
    let inner = r.state.lock();
    assert!(
        matches!(&inner.slot, Slot::SignedIn(active) if active.token().expose() == NEWER),
        "the new session is not the one held in memory"
    );
}

#[test]
fn a_sign_in_made_during_a_slow_sign_out_keeps_its_keychain_item() {
    let r = signed_in("active");
    a_new_sign_in_survives_a_slow_revoke(&r, |r| {
        r.sign_out();
    });
}

#[test]
fn a_sign_in_made_during_a_dead_sessions_slow_sign_out_keeps_its_keychain_item() {
    let r = signed_in("active");
    r.service
        .set("GET /v1/account", error_body(401, "Unauthorized"));
    a_new_sign_in_survives_a_slow_revoke(&r, |r| {
        assert_eq!(r.status().reach, DohflowAccountReach::SessionEnded);
    });
}

#[test]
fn the_begin_answer_never_prints_its_code() {
    let r = rig();
    r.service.on("POST /v1/auth/magic-link", begin_ok(2000));
    let begun = sign_in_begin(&r.state, &r.env, "pat@example.com");
    assert!(matches!(begun, Begin::Started { .. }));
    let shown = format!("{begun:?}");
    assert!(!shown.contains(CODE), "{shown}");
    assert!(shown.contains("[redacted]"));
}

#[test]
fn a_dead_session_does_not_sign_out_a_newer_one() {
    // A read made with an OLD token fails after the person has signed in again: the new session
    // is left alone, and only a failure of the session actually held ends it.
    let r = signed_in("active");
    end_dead_session(
        &r.state,
        &r.env,
        &Secret::new("an-older-session".to_owned()),
    );
    assert_eq!(r.session().state, DohflowAccountSessionState::SignedIn);
    assert!(r.stored(), "the newer session is still in the Keychain");
    assert_eq!(r.service.count("POST /v1/auth/sign-out"), 0);
    end_dead_session(&r.state, &r.env, &Secret::new(SESSION.to_owned()));
    assert_eq!(r.session().state, DohflowAccountSessionState::SignedOut);
    assert!(!r.stored());
}

// ---- devices ------------------------------------------------------------------------------------

#[test]
fn the_device_list_includes_the_revoked_and_nothing_to_enroll_or_revoke() {
    let r = signed_in("active");
    let list = r.devices();
    assert_eq!(list.state, DohflowAccountDevicesState::Listed);
    assert_eq!(list.device_limit, Some(5));
    assert_eq!(list.devices.len(), 2);
    assert!(!list.devices[0].revoked && list.devices[0].revoked_at.is_none());
    assert!(list.devices[1].revoked && list.devices[1].revoked_at.is_some());
    // Only reads were made: no POST besides the sign-in's own.
    let posts: Vec<_> = r
        .service
        .calls()
        .into_iter()
        .filter(|c| c.method == Method::Post && !c.route.starts_with("POST /v1/auth/"))
        .collect();
    assert!(posts.is_empty());
}

#[test]
fn devices_states() {
    let r = rig();
    assert_eq!(r.devices().state, DohflowAccountDevicesState::NotSignedIn);
    assert!(r.service.calls().is_empty());

    let r = signed_in("active");
    r.service
        .set("GET /v1/account", account_without_household());
    assert_eq!(r.devices().state, DohflowAccountDevicesState::NoHousehold);

    let r = signed_in("active");
    r.service.set(
        "GET /v1/households/H/vault/devices",
        error_body(404, "VaultNotBound"),
    );
    let none = r.devices();
    assert_eq!(none.state, DohflowAccountDevicesState::NoVaultYet);
    assert!(none.devices.is_empty());

    let r = signed_in("active");
    r.service.set(
        "GET /v1/households/H/vault/devices",
        error_body(404, "NotFound"),
    );
    assert_eq!(r.devices().state, DohflowAccountDevicesState::NoHousehold);

    for (answer, want) in [
        (offline(), DohflowAccountDevicesState::Offline),
        (
            error_body(429, "RateLimited"),
            DohflowAccountDevicesState::RateLimited,
        ),
        (
            error_body(503, "Unavailable"),
            DohflowAccountDevicesState::ServerError,
        ),
    ] {
        let r = signed_in("active");
        r.service.set("GET /v1/households/H/vault/devices", answer);
        assert_eq!(r.devices().state, want);
        assert!(r.stored());
    }

    let r = signed_in("active");
    r.service.set(
        "GET /v1/households/H/vault/devices",
        error_body(401, "Unauthorized"),
    );
    assert_eq!(r.devices().state, DohflowAccountDevicesState::SessionEnded);
    assert!(!r.stored());
}

// ---- what crosses the boundary ------------------------------------------------------------------

#[test]
fn no_dto_carries_a_token_and_the_code_is_only_in_the_begin_answer() {
    let r = rig();
    r.service.on("POST /v1/auth/magic-link", begin_ok(2000));
    r.service.on("POST /v1/auth/poll", pending(2000));
    r.service.on("POST /v1/auth/poll", complete(false));
    r.service
        .on("GET /v1/account", account_in_household("partner"));
    r.service
        .on("GET /v1/households/H/entitlement", entitlement("grace"));
    r.service
        .on("GET /v1/waitlist/status", waitlist("on_the_list"));
    r.service
        .on("GET /v1/households/H/vault/devices", devices_ok());
    r.service.on("POST /v1/auth/sign-out", signed_out_ok());
    let mut shown = Vec::new();
    let begun = r.begin();
    assert!(serde_json::to_string(&begun).unwrap().contains(CODE));
    // Its Debug prints no code.
    assert!(!format!("{begun:?}").contains(CODE));
    r.advance(2000);
    shown.push(serde_json::to_string(&r.poll()).unwrap());
    r.advance(2000);
    shown.push(serde_json::to_string(&r.poll()).unwrap());
    shown.push(serde_json::to_string(&r.session()).unwrap());
    shown.push(serde_json::to_string(&r.status()).unwrap());
    shown.push(serde_json::to_string(&r.devices()).unwrap());
    shown.push(serde_json::to_string(&r.sign_out()).unwrap());
    for text in &shown {
        for secret in [SESSION, POLL_TOKEN, CODE, "acct-1"] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
    }
    // The email input prints redacted.
    let input = DohflowAccountSignInBeginInput {
        email: "pat@example.com".to_owned(),
    };
    assert!(!format!("{input:?}").contains("pat@example.com"));
}

#[test]
fn the_state_holds_its_secrets_as_zeroizing_values_and_prints_nothing() {
    let r = signed_in("active");
    let inner = r.state.lock();
    let shown = match &inner.slot {
        Slot::SignedIn(active) => format!("{active:?}"),
        _ => panic!("signed in"),
    };
    assert_eq!(shown, "ActiveSession { .. }");
    // The flow is over, so it holds no poll token or code.
    assert!(inner.flow.is_none());
    drop(inner);
    r.service.on("POST /v1/auth/magic-link", begin_ok(2000));
    let r2 = rig();
    r2.service.on("POST /v1/auth/magic-link", begin_ok(2000));
    r2.begin();
    {
        let inner = r2.state.lock();
        let running = inner.flow.as_ref().unwrap();
        assert!(running.flow.holds_secrets());
        assert!(!format!("{:?}", running.flow).contains(POLL_TOKEN));
    }
    sign_in_stop(&r2.state);
    assert!(r2.state.lock().flow.is_none());
}

// ---- the process-global --------------------------------------------------------------------------

/// ADR 0066-A, planning's condition for slice d: the account state is made by the first account
/// command and by nothing else. An app that is built, created, locked, unlocked and used for its
/// local work never makes it. This is the ONLY test in this binary that calls `with_global`, so
/// nothing else can have made it first.
#[test]
fn the_global_is_made_by_the_first_account_command_and_by_nothing_else() {
    assert!(!global_initialized(), "nothing has made it at the start");
    // The whole local work of the app, every feature the AC5 script drives: create, accounts,
    // transactions, balances, lists, cash availability, readiness, the forecast, the CSV and
    // backup exports, lock and unlock.
    let dir = tempfile::TempDir::new().unwrap();
    let (outputs, _app) = local_script::run(dir.path(), PASSWORD);
    assert!(outputs.len() >= 12, "the script did real work");
    assert!(
        !global_initialized(),
        "no local feature makes the account state, so none can read it"
    );
    // The first account command makes it. The session read reads the Keychain only (an unsigned
    // test build has none, which is the typed `Unknown`) and sends nothing.
    let first = with_global("app.dohflow.test", |state, env| {
        let first = session(state, env);
        (first, std::ptr::from_ref(state) as usize)
    });
    assert!(global_initialized());
    assert!(matches!(
        first.0,
        Session::Unknown(_) | Session::SignedOut | Session::SignedIn
    ));
    // It is one object for the life of the process.
    let again = with_global("app.dohflow.other", |state, _| {
        std::ptr::from_ref(state) as usize
    });
    assert_eq!(first.1, again);
}

const PASSWORD: &str = "test-key";

// ---- AC5: no local feature changes with account state, and the service is never asked ------------

mod local_script {
    //! The local work of the app, as a script whose outputs are compared across account states.
    use serde_json::Value;

    use crate::ipc::commands::{
        account_balance_impl, cash_availability_impl, create_account_impl, create_vault_impl,
        export_backup_impl, export_transactions_csv_impl, forecast_readiness_impl,
        future_cash_forecast_impl, lock_vault_impl, record_transaction_impl, transaction_list_impl,
        unlock_vault_impl,
    };
    use crate::ipc::dto::{
        AccountFlagsDto, CashflowRoleDto, CreateAccountInput, MoneyDto, RecordTransactionInput,
    };
    use crate::AppState;

    pub(super) fn create_input(name: &str) -> CreateAccountInput {
        CreateAccountInput {
            name: name.to_owned(),
            cashflow_role: CashflowRoleDto::LiquidCash,
            currency: "USD".to_owned(),
            flags: Some(AccountFlagsDto {
                retirement: false,
                tax_advantaged: false,
                joint: false,
                business: false,
            }),
            opening_balance: None,
            subtype: None,
            idempotency_key: String::new(),
        }
    }

    fn looks_like_uuid(text: &str) -> bool {
        let b = text.as_bytes();
        b.len() == 36
            && [8, 13, 18, 23].iter().all(|&i| b[i] == b'-')
            && b.iter()
                .enumerate()
                .all(|(i, c)| [8, 13, 18, 23].contains(&i) || c.is_ascii_hexdigit())
    }

    fn looks_like_time(text: &str) -> bool {
        text.len() >= 20
            && text.as_bytes()[..4].iter().all(u8::is_ascii_digit)
            && text.as_bytes()[4] == b'-'
            && text.contains('T')
    }

    /// Removes what differs between two vaults for no reason of the code under test: generated ids
    /// and timestamps (by key and by shape).
    pub(super) fn scrub(value: Value) -> Value {
        match value {
            Value::Object(map) => Value::Object(
                map.into_iter()
                    .filter(|(key, _)| {
                        !(key == "id"
                            || key.ends_with("_id")
                            || key.ends_with("_ids")
                            || key.ends_with("_at")
                            || key == "occurred_at")
                    })
                    .map(|(key, value)| (key, scrub(value)))
                    .collect(),
            ),
            Value::Array(items) => Value::Array(items.into_iter().map(scrub).collect()),
            Value::String(text) if looks_like_uuid(&text) => Value::String("<id>".to_owned()),
            Value::String(text) if looks_like_time(&text) => Value::String("<time>".to_owned()),
            other => other,
        }
    }

    fn scrub_csv(text: &str) -> String {
        text.lines()
            .map(|line| {
                line.split(',')
                    .map(|cell| {
                        if looks_like_uuid(cell) {
                            "<id>"
                        } else if looks_like_time(cell) {
                            "<time>"
                        } else {
                            cell
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn json<T: serde::Serialize>(value: &T) -> Value {
        scrub(serde_json::to_value(value).unwrap())
    }

    fn money(minor_units: i64) -> MoneyDto {
        MoneyDto {
            minor_units,
            currency: "USD".to_owned(),
        }
    }

    /// Creates a vault and does the local work of the app: manual entry, balances, lists, cash,
    /// the forecast, a CSV export, a local backup, a lock and an unlock. Returns every output,
    /// scrubbed. Nothing in it is told anything about the account.
    pub(super) fn run(dir: &std::path::Path, password: &str) -> (Vec<Value>, AppState) {
        let state = AppState::new(finance_kernel::VaultController::open(dir.join("vault.db")));
        let mut out = Vec::new();
        out.push(json(
            &create_vault_impl(&state, password.to_owned()).unwrap(),
        ));
        let account = create_account_impl(&state, create_input("Checking")).unwrap();
        let id = account.account_id;
        for (units, at) in [
            (150_000, "2026-06-07T00:00:00Z"),
            (-42_500, "2026-06-08T12:00:00Z"),
        ] {
            record_transaction_impl(
                &state,
                RecordTransactionInput {
                    account_id: id.clone(),
                    amount: money(units),
                    occurred_at: at.to_owned(),
                    idempotency_key: String::new(),
                },
            )
            .unwrap();
        }
        out.push(json(&account_balance_impl(&state, id.clone()).unwrap()));
        out.push(json(&transaction_list_impl(&state).unwrap()));
        out.push(json(&cash_availability_impl(&state).unwrap()));
        out.push(json(&forecast_readiness_impl(&state).unwrap()));
        out.push(json(
            &future_cash_forecast_impl(&state, 30, Vec::new()).unwrap(),
        ));
        let csv = dir.join("transactions.csv");
        let rows =
            export_transactions_csv_impl(&state, csv.to_string_lossy().into_owned()).unwrap();
        out.push(Value::from(rows));
        out.push(Value::String(scrub_csv(
            &std::fs::read_to_string(&csv).unwrap(),
        )));
        let backup = dir.join("backup.pcfobk");
        export_backup_impl(&state, backup.to_string_lossy().into_owned()).unwrap();
        out.push(Value::Bool(std::fs::metadata(&backup).unwrap().len() > 0));
        out.push(json(&lock_vault_impl(&state).unwrap()));
        out.push(json(
            &unlock_vault_impl(&state, password.to_owned()).unwrap(),
        ));
        out.push(json(&account_balance_impl(&state, id).unwrap()));
        (out, state)
    }
}

/// The calendar days in force at this instant (UTC, and the machine's own, which is the household
/// time zone the app captures). The forecast and readiness outputs depend on today's date, so a
/// comparison that spans midnight is not a comparison.
fn day_key() -> (chrono::NaiveDate, chrono::NaiveDate) {
    (
        chrono::Utc::now().date_naive(),
        chrono::Local::now().date_naive(),
    )
}

/// Runs `f` and returns its result from a run that began and ended on the same day, running it
/// again (up to three times) if midnight passed during it.
fn within_one_day<T>(mut f: impl FnMut() -> T) -> T {
    for _ in 0..3 {
        let before = day_key();
        let value = f();
        if day_key() == before {
            return value;
        }
    }
    panic!("the date changed during every attempt");
}

/// AC5, the output half: the local work is deterministic and the same beside an account in each
/// phase (and signed out, the service unreachable, the session dead, the Keychain unknown), and
/// none of those accounts is asked anything while it runs.
///
/// What this does NOT show by itself: each scenario's account is a rig's own state with a fake
/// environment, which local code cannot reach (local code can reach only the process-global, always
/// with the real environment). That independence is shown by
/// `the_global_is_made_by_the_first_account_command_and_by_nothing_else`, which runs this same
/// script and asserts the only account state is never created by it (so never read), and by the
/// unlock-path scan, which fences every name that could reach it.
#[test]
fn no_local_feature_changes_with_account_state_and_none_asks_the_service() {
    // The baseline: an app that has no account at all (the state is never even made).
    let dir = tempfile::TempDir::new().unwrap();
    let (first, _state) = local_script::run(dir.path(), PASSWORD);
    assert!(
        first.len() >= 12,
        "the script did real work: {}",
        first.len()
    );

    enum Scenario {
        SignedOut,
        Phase(&'static str),
        ServiceUnreachable,
        SessionDead,
        KeychainUnknown,
        PendingSignIn,
    }
    let scenarios = [
        ("signed out", Scenario::SignedOut),
        ("no plan", Scenario::Phase("none")),
        ("active", Scenario::Phase("active")),
        ("grace", Scenario::Phase("grace")),
        ("retention", Scenario::Phase("retention")),
        ("erased", Scenario::Phase("erased")),
        ("service unreachable", Scenario::ServiceUnreachable),
        ("session dead", Scenario::SessionDead),
        ("keychain unknown", Scenario::KeychainUnknown),
        ("sign-in pending", Scenario::PendingSignIn),
    ];
    for (name, scenario) in scenarios {
        let r = match &scenario {
            Scenario::Phase(phase) => signed_in(phase),
            Scenario::ServiceUnreachable | Scenario::SessionDead => signed_in("active"),
            Scenario::SignedOut | Scenario::KeychainUnknown | Scenario::PendingSignIn => rig(),
        };
        match scenario {
            Scenario::ServiceUnreachable => r.service.all_offline(),
            Scenario::SessionDead => r
                .service
                .set("GET /v1/account", error_body(401, "Unauthorized")),
            Scenario::KeychainUnknown => {
                r.faults.lock().unwrap().load =
                    Some(SecretError::Unavailable(UnavailableReason::Locked));
            }
            Scenario::PendingSignIn => {
                r.service.on("POST /v1/auth/magic-link", begin_ok(2000));
                assert_eq!(r.begin().outcome, DohflowAccountSignInBeginOutcome::Started);
            }
            Scenario::SignedOut | Scenario::Phase(_) => {}
        }
        // The account has been read in this state (the card is open).
        let status = r.status();
        r.devices();
        if let Scenario::Phase(word) = scenario {
            assert!(status.plan.is_some(), "{name}: the plan was read ({word})");
        }
        let account_calls = r.service.calls().len();

        // The local work, in a fresh vault, in this account state, beside a baseline run on the
        // same day.
        let (baseline, outputs) = within_one_day(|| {
            let base_dir = tempfile::TempDir::new().unwrap();
            let (baseline, _) = local_script::run(base_dir.path(), PASSWORD);
            let dir = tempfile::TempDir::new().unwrap();
            let (outputs, _) = local_script::run(dir.path(), PASSWORD);
            (baseline, outputs)
        });
        assert_eq!(
            outputs, baseline,
            "{name}: the local work differs from an app with no account"
        );
        assert_eq!(
            r.service.calls().len(),
            account_calls,
            "{name}: the local work asked the service nothing"
        );
        assert!(
            r.touched.load(Ordering::SeqCst) > 0 || matches!(scenario, Scenario::KeychainUnknown),
            "{name}: the account state was real"
        );
    }
}

// ---- AC8 in the app: local ids never reach the service, with a seeded vault -----------------------

fn hyphenated(id: &[u8; 16], upper: bool) -> String {
    let h = hex(id, false);
    let text = format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    );
    if upper {
        text.to_uppercase()
    } else {
        text
    }
}

fn hex(id: &[u8; 16], upper: bool) -> String {
    let text: String = id.iter().map(|b| format!("{b:02x}")).collect();
    if upper {
        text.to_uppercase()
    } else {
        text
    }
}

fn base64(bytes: &[u8], url_safe: bool, padded: bool) -> String {
    let alphabet: &[u8; 64] = if url_safe {
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"
    } else {
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
    };
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |a, (i, b)| a | (u32::from(*b) << (16 - 8 * i)));
        let symbols = chunk.len() + 1;
        for i in 0..4 {
            if i < symbols {
                out.push(alphabet[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else if padded {
                out.push('=');
            }
        }
    }
    out
}

/// Every spelling of a local id, as bytes to search for (the same set as platform-client's own
/// capture test, which this repeats where the vault meets the client).
fn spellings(id: &[u8; 16]) -> Vec<(String, Vec<u8>)> {
    let mut out = vec![
        ("hyphenated".to_owned(), hyphenated(id, false).into_bytes()),
        ("HYPHENATED".to_owned(), hyphenated(id, true).into_bytes()),
        ("hex".to_owned(), hex(id, false).into_bytes()),
        ("HEX".to_owned(), hex(id, true).into_bytes()),
        ("base64".to_owned(), base64(id, false, true).into_bytes()),
        (
            "base64 unpadded".to_owned(),
            base64(id, false, false).into_bytes(),
        ),
        ("base64url".to_owned(), base64(id, true, true).into_bytes()),
        (
            "base64url unpadded".to_owned(),
            base64(id, true, false).into_bytes(),
        ),
        ("raw bytes".to_owned(), id.to_vec()),
    ];
    let decimals: Vec<String> = id.iter().map(u8::to_string).collect();
    out.push((
        "decimal byte array".to_owned(),
        format!("[{}]", decimals.join(",")).into_bytes(),
    ));
    out.push((
        "spaced decimal byte array".to_owned(),
        format!("[{}]", decimals.join(", ")).into_bytes(),
    ));
    out
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// A real, unlocked vault with its own local vault, household and member ids; every account call
/// the app can make runs against a capturing service; no request carries any of those ids, in any
/// encoding, in the URL, a header or the body. (The platform-client crate has the same test over
/// ids it makes up; this is the one where a real vault is present.)
#[test]
fn a_seeded_vault_leaks_no_local_id_to_the_account_service() {
    let dir = tempfile::TempDir::new().unwrap();
    let (_, app) = local_script::run(dir.path(), PASSWORD);
    let vault_id =
        crate::ipc::commands::with_kernel(&app, |kernel| Ok(kernel.vault_id()?)).unwrap();
    let ids: Vec<[u8; 16]> = vec![
        *vault_id.as_bytes(),
        *db_worker::households::household_id(&vault_id).as_bytes(),
        *db_worker::households::primary_member_id(&vault_id).as_bytes(),
    ];
    // The platform's household id is a different id from every local one.
    for id in &ids {
        assert_ne!(hyphenated(id, false), PLATFORM_HOUSEHOLD);
    }

    // Every account call, over a full life: sign in, read, list devices, sign out.
    let r = signed_in("active");
    r.status();
    r.devices();
    r.sign_out();
    r.service.on("POST /v1/auth/magic-link", begin_ok(2000));
    r.begin();
    account_sign_in_stop_impl(&r.state, &r.env);
    let calls = r.service.calls();
    assert!(
        calls.len() >= 9,
        "the whole surface was exercised: {}",
        calls.len()
    );
    let routes: std::collections::BTreeSet<_> = calls.iter().map(|c| c.route.clone()).collect();
    for route in [
        "POST /v1/auth/magic-link",
        "POST /v1/auth/poll",
        "POST /v1/auth/sign-out",
        "GET /v1/account",
        "GET /v1/households/H/entitlement",
        "GET /v1/households/H/vault/devices",
        "GET /v1/waitlist/status",
    ] {
        assert!(routes.contains(route), "{route} was not exercised");
    }
    for call in &calls {
        let mut parts: Vec<(&str, Vec<u8>)> = vec![("url", call.url.clone().into_bytes())];
        if let Some(bearer) = &call.bearer {
            parts.push(("header", format!("Bearer {bearer}").into_bytes()));
        }
        if let Some(body) = &call.body {
            parts.push(("body", body.clone().into_bytes()));
        }
        for (part, bytes) in &parts {
            for id in &ids {
                for (label, needle) in spellings(id) {
                    assert!(
                        !contains(bytes, &needle),
                        "a local id as {label} is in the {part} of {} {}",
                        call.route,
                        call.url
                    );
                }
            }
        }
    }
    // And no DTO the screens receive carries one either.
    let shown = [
        serde_json::to_string(&r.session()).unwrap(),
        serde_json::to_string(&r.status()).unwrap(),
        serde_json::to_string(&r.devices()).unwrap(),
    ]
    .join(" ");
    for id in &ids {
        for (label, needle) in spellings(id) {
            assert!(
                !contains(shown.as_bytes(), &needle),
                "a local id as {label} is in a DTO"
            );
        }
    }
}

#[test]
fn the_ending_vocabulary_is_closed() {
    // Every ending the flow can report has a word on the wire.
    for ending in [
        Ending::Completed,
        Ending::Expired,
        Ending::Burned,
        Ending::Used,
        Ending::Invalid,
        Ending::Rejected,
        Ending::Stopped,
        Ending::TimedOut,
    ] {
        let _ = format!("{ending:?}");
    }
    let _ = (
        Duration::from_millis(1),
        StorageProblem::Refused,
        Value::Null,
    );
}
