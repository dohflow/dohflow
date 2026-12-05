//! The Keychain session on a fault-injecting store and a capturing service (2bxkg.6, the bridge
//! contract's fixtures: keychain-fail, dev-build, signout-online, signout-offline), and AC2's
//! redaction test, which includes the platform household id.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use platform_client::{
    Account, ActiveSession, CallError, Collected, HouseholdLink, Loaded, Method, PendingRevoke,
    PlatformClient, PlatformHouseholdId, Request, Response, Role, Secret, ServerSignOut,
    SessionStore, StorageProblem, Transport, TransportError, SESSION_ACCOUNT, SESSION_SERVICE,
};
use platform_mock::MockSecretStore;
use platform_traits::{
    AccessPolicy, AuthPrompt, PublicTag, SecretError, SecretKey, SecretStore, SecretValue,
    StoreCapabilities, UnavailableReason,
};

// ---- the service: a capturing fake over a shared event log -------------------------------------

#[derive(Debug, Clone)]
struct Seen {
    method: Method,
    url: String,
    authorization: Option<String>,
    body: Option<String>,
}

type Log = Arc<Mutex<Vec<String>>>;

struct Service {
    seen: Rc<RefCell<Vec<Seen>>>,
    script: RefCell<VecDeque<Result<Response, TransportError>>>,
    log: Log,
}

impl Transport for Service {
    fn send(&self, request: &Request<'_>) -> Result<Response, TransportError> {
        self.seen.borrow_mut().push(Seen {
            method: request.method,
            url: request.url.to_owned(),
            authorization: request.bearer.map(|t| format!("Bearer {t}")),
            body: request
                .json_body
                .map(|b| String::from_utf8_lossy(b).into_owned()),
        });
        self.log
            .lock()
            .unwrap()
            .push("service: POST sign-out".to_owned());
        self.script
            .borrow_mut()
            .pop_front()
            .unwrap_or(Err(TransportError("no scripted answer")))
    }
}

fn signed_out_ok() -> Result<Response, TransportError> {
    Ok(Response {
        status: 204,
        retry_after_secs: None,
        body: Vec::new(),
    })
}

fn server_error() -> Result<Response, TransportError> {
    Ok(Response {
        status: 503,
        retry_after_secs: None,
        body: br#"{"error":{"code":"Unavailable","message":"m"}}"#.to_vec(),
    })
}

// ---- the Keychain: a mock with a log, a call record and injectable faults ----------------------

#[derive(Default)]
struct Faults {
    store: Option<SecretError>,
    load: Option<SecretError>,
    delete: Option<SecretError>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Write {
    service: String,
    account: String,
    policy: AccessPolicy,
}

struct Keychain {
    inner: Arc<MockSecretStore>,
    faults: Arc<Mutex<Faults>>,
    writes: Arc<Mutex<Vec<Write>>>,
    /// Every store call, including the ones a fault rejected before they were recorded as writes.
    store_attempts: Arc<AtomicUsize>,
    log: Log,
}

impl SecretStore for Keychain {
    fn store_secret_tagged(
        &self,
        key: &SecretKey,
        value: &SecretValue,
        policy: AccessPolicy,
        tag: Option<&PublicTag>,
    ) -> Result<(), SecretError> {
        self.store_attempts.fetch_add(1, Ordering::SeqCst);
        if let Some(error) = self.faults.lock().unwrap().store.clone() {
            return Err(error);
        }
        self.writes.lock().unwrap().push(Write {
            service: key.service().to_owned(),
            account: key.account().to_owned(),
            policy,
        });
        self.inner.store_secret_tagged(key, value, policy, tag)
    }

    fn public_tag(&self, key: &SecretKey) -> Result<Option<PublicTag>, SecretError> {
        self.inner.public_tag(key)
    }

    fn load_secret(
        &self,
        key: &SecretKey,
        prompt: &AuthPrompt,
    ) -> Result<SecretValue, SecretError> {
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
        self.inner.update_public_tag(key, tag)
    }

    fn delete_secret(&self, key: &SecretKey) -> Result<(), SecretError> {
        self.log.lock().unwrap().push("keychain: delete".to_owned());
        if let Some(error) = self.faults.lock().unwrap().delete.clone() {
            return Err(error);
        }
        self.inner.delete_secret(key)
    }

    fn capabilities(&self) -> StoreCapabilities {
        self.inner.capabilities()
    }
}

struct Rig {
    sessions: SessionStore<Keychain>,
    client: PlatformClient<Service>,
    seen: Rc<RefCell<Vec<Seen>>>,
    log: Log,
    faults: Arc<Mutex<Faults>>,
    writes: Arc<Mutex<Vec<Write>>>,
    store_attempts: Arc<AtomicUsize>,
    mock_probe: Arc<MockSecretStore>,
}

fn rig(script: Vec<Result<Response, TransportError>>) -> Rig {
    let log: Log = Log::default();
    let seen: Rc<RefCell<Vec<Seen>>> = Rc::default();
    let faults = Arc::new(Mutex::new(Faults::default()));
    let writes = Arc::new(Mutex::new(Vec::new()));
    let inner = Arc::new(MockSecretStore::new());
    let mock_probe = Arc::clone(&inner);
    let store_attempts = Arc::new(AtomicUsize::new(0));
    let keychain = Keychain {
        inner,
        faults: Arc::clone(&faults),
        writes: Arc::clone(&writes),
        store_attempts: Arc::clone(&store_attempts),
        log: Arc::clone(&log),
    };
    let service = Service {
        seen: Rc::clone(&seen),
        script: RefCell::new(script.into()),
        log: Arc::clone(&log),
    };
    Rig {
        sessions: SessionStore::new(keychain),
        client: PlatformClient::with_transport(service),
        seen,
        log,
        faults,
        writes,
        store_attempts,
        mock_probe,
    }
}

fn collected(token: &str) -> Collected {
    Collected {
        account_id: "acc_1".to_owned(),
        session: Secret::new(token.to_owned()),
        expires_at: "2027-01-02T10:00:00.000Z".to_owned(),
        created: true,
    }
}

const TOKEN: &str = "sess-TOKEN-7f3a91c2";

// ---- load ---------------------------------------------------------------------------------------

#[test]
fn an_empty_keychain_is_signed_out_and_a_saved_session_is_found() {
    let r = rig(vec![]);
    assert!(matches!(r.sessions.load(), Loaded::SignedOut));
    r.sessions.save(&Secret::new(TOKEN.to_owned())).unwrap();
    let Loaded::Session(found) = r.sessions.load() else {
        panic!("expected the stored session");
    };
    assert_eq!(found.expose(), TOKEN);
}

#[test]
fn only_a_clean_not_found_is_signed_out_every_other_failure_is_unknown() {
    for (error, want) in [
        (
            SecretError::Unavailable(UnavailableReason::MissingEntitlement),
            StorageProblem::Unavailable(UnavailableReason::MissingEntitlement),
        ),
        (
            SecretError::Unavailable(UnavailableReason::Locked),
            StorageProblem::Unavailable(UnavailableReason::Locked),
        ),
        (
            SecretError::Platform { code: -25308 },
            StorageProblem::Platform { code: -25308 },
        ),
        (SecretError::AuthCancelled, StorageProblem::Authentication),
        (SecretError::AuthFailed, StorageProblem::Authentication),
        (
            SecretError::BiometryNotEnrolled,
            StorageProblem::Authentication,
        ),
        (
            SecretError::BiometryLockedOut,
            StorageProblem::Authentication,
        ),
    ] {
        let r = rig(vec![]);
        r.faults.lock().unwrap().load = Some(error.clone());
        let Loaded::Unknown(got) = r.sessions.load() else {
            panic!("{error:?} must not read as signed out");
        };
        assert_eq!(got, want, "{error:?}");
    }
}

#[test]
fn an_item_that_is_not_a_session_is_unknown_not_signed_out() {
    let r = rig(vec![]);
    let key = SecretKey::new(SESSION_SERVICE, SESSION_ACCOUNT).unwrap();
    r.mock_probe
        .store_secret(
            &key,
            &SecretValue::new(&[0xff, 0xfe, 0xfd]).unwrap(),
            AccessPolicy::DeviceOnly,
        )
        .unwrap();
    assert!(matches!(
        r.sessions.load(),
        Loaded::Unknown(StorageProblem::Unreadable)
    ));
    // ... and the person can still sign in over it: the probe does not block on a bad item.
    assert_eq!(r.sessions.ready_for_sign_in(), Ok(()));
}

// ---- one session, one key, device-only ----------------------------------------------------------

#[test]
fn there_is_one_item_under_a_fixed_key_with_the_device_only_class() {
    let r = rig(vec![]);
    r.sessions.save(&Secret::new("first".to_owned())).unwrap();
    r.sessions.save(&Secret::new("second".to_owned())).unwrap();
    let writes = r.writes.lock().unwrap().clone();
    assert_eq!(writes.len(), 2);
    for w in &writes {
        assert_eq!(w.service, "app.dohflow.account");
        assert_eq!(w.account, "session");
        assert_eq!(w.policy, AccessPolicy::DeviceOnly);
    }
    assert_eq!(r.mock_probe.len(), 1, "a second sign-in replaces the first");
    let Loaded::Session(found) = r.sessions.load() else {
        panic!("expected a session");
    };
    assert_eq!(found.expose(), "second");
}

#[test]
fn an_empty_token_is_refused_and_nothing_is_stored() {
    let r = rig(vec![]);
    assert_eq!(
        r.sessions.save(&Secret::new(String::new())),
        Err(StorageProblem::Refused)
    );
    assert_eq!(r.mock_probe.len(), 0);
}

// ---- sign-in completion -------------------------------------------------------------------------

#[test]
fn a_finished_sign_in_is_stored_first_and_then_held_with_no_service_call() {
    let r = rig(vec![]);
    let active = r
        .sessions
        .finish_sign_in(&r.client, collected(TOKEN))
        .unwrap();
    assert_eq!(active.token().expose(), TOKEN);
    assert_eq!(active.account_id(), "acc_1");
    assert!(
        r.seen.borrow().is_empty(),
        "nothing is sent when the store works"
    );
    let Loaded::Session(found) = r.sessions.load() else {
        panic!("the session is in the Keychain");
    };
    assert_eq!(found.expose(), TOKEN);
}

#[test]
fn keychain_fail_signs_the_new_session_out_at_once_and_keeps_nothing() {
    for error in [
        SecretError::Platform { code: -34018 },
        SecretError::Unavailable(UnavailableReason::Locked),
        SecretError::TooLarge,
    ] {
        let r = rig(vec![signed_out_ok()]);
        r.faults.lock().unwrap().store = Some(error.clone());
        let failure = r
            .sessions
            .finish_sign_in(&r.client, collected(TOKEN))
            .expect_err("a session that cannot be stored is not a sign-in");
        assert!(failure.server_revoked(), "{error:?}");
        assert_eq!(
            r.mock_probe.len(),
            0,
            "no in-memory or other fallback store"
        );

        let seen = r.seen.borrow().clone();
        assert_eq!(seen.len(), 1, "exactly one call: the sign-out");
        assert_eq!(seen[0].method, Method::Post);
        assert!(seen[0].url.ends_with("/v1/auth/sign-out"));
        assert_eq!(
            seen[0].authorization.as_deref(),
            Some(&*format!("Bearer {TOKEN}"))
        );
        assert!(seen[0].body.is_none());
        assert!(!seen[0].url.contains(TOKEN));
    }
}

#[test]
fn keychain_fail_reports_when_the_sign_out_did_not_land_either() {
    for script in [vec![Err(TransportError("connect"))], vec![server_error()]] {
        let r = rig(script);
        r.faults.lock().unwrap().store = Some(SecretError::Platform { code: -1 });
        let failure = r
            .sessions
            .finish_sign_in(&r.client, collected(TOKEN))
            .unwrap_err();
        assert!(!failure.server_revoked());
        assert!(failure.pending_revoke.is_some());
        assert_eq!(failure.problem, StorageProblem::Platform { code: -1 });
        assert_eq!(
            r.seen.borrow().len(),
            1,
            "finish_sign_in makes one attempt; the retry is the pending handle's"
        );
    }
}

// ---- bridge contract 6(b): a failed revoke is retried in memory while the process lives ---------

/// Whether `$t` implements `$tr`: an inherent method shadows the trait's default only when it does.
macro_rules! implements {
    ($t:ty, $tr:path) => {{
        struct W<T>(std::marker::PhantomData<T>);
        #[allow(dead_code)]
        trait No {
            fn go(&self) -> bool {
                false
            }
        }
        impl<T> No for W<T> {}
        #[allow(dead_code)]
        impl<T: $tr> W<T> {
            fn go(&self) -> bool {
                true
            }
        }
        W::<$t>(std::marker::PhantomData).go()
    }};
}

#[test]
fn the_probe_macro_sees_what_it_should() {
    assert!(implements!(String, Clone));
    assert!(implements!(String, std::fmt::Display));
    assert!(!implements!(Secret, Clone));
}

#[test]
fn a_failed_revoke_yields_a_pending_handle_that_cannot_be_copied_printed_or_serialized() {
    for script in [vec![Err(TransportError("connect"))], vec![server_error()]] {
        let r = rig(script);
        r.faults.lock().unwrap().store = Some(SecretError::Platform { code: -1 });
        let failure = r
            .sessions
            .finish_sign_in(&r.client, collected(TOKEN))
            .unwrap_err();
        let pending = failure
            .pending_revoke
            .as_ref()
            .expect("a revoke that did not land leaves a handle");
        let shown = format!("{pending:?} | {failure:?}");
        assert!(!shown.contains(TOKEN), "{shown}");
        assert_eq!(format!("{pending:?}"), "PendingRevoke { .. }");
    }
    assert!(!implements!(PendingRevoke, Clone));
    assert!(!implements!(PendingRevoke, Copy));
    assert!(!implements!(PendingRevoke, serde::Serialize));
    assert!(!implements!(PendingRevoke, std::fmt::Display));
    assert!(!implements!(PendingRevoke, Default));
}

#[test]
fn a_confirmed_revoke_leaves_no_handle() {
    let r = rig(vec![signed_out_ok()]);
    r.faults.lock().unwrap().store = Some(SecretError::Platform { code: -1 });
    let failure = r
        .sessions
        .finish_sign_in(&r.client, collected(TOKEN))
        .unwrap_err();
    assert!(failure.pending_revoke.is_none());
    assert!(failure.server_revoked());
}

#[test]
fn a_retry_sends_the_same_bearer_with_no_body_and_a_success_consumes_the_handle() {
    let r = rig(vec![Err(TransportError("connect")), signed_out_ok()]);
    r.faults.lock().unwrap().store = Some(SecretError::Platform { code: -1 });
    let failure = r
        .sessions
        .finish_sign_in(&r.client, collected(TOKEN))
        .unwrap_err();
    let pending = failure.pending_revoke.unwrap();
    assert_eq!(r.seen.borrow().len(), 1, "the first attempt");

    // `retry` takes the handle by value: a success leaves nothing to retry again.
    pending.retry(&r.client).expect("the second attempt lands");

    let seen = r.seen.borrow().clone();
    assert_eq!(seen.len(), 2, "exactly one more call");
    for call in &seen {
        assert_eq!(call.method, Method::Post);
        assert!(call.url.ends_with("/v1/auth/sign-out"));
        assert_eq!(
            call.authorization.as_deref(),
            Some(&*format!("Bearer {TOKEN}")),
            "the same token both times"
        );
        assert!(call.body.is_none());
        assert!(!call.url.contains(TOKEN));
    }
}

#[test]
fn a_retry_answered_401_is_done_the_service_no_longer_honors_the_token() {
    let unauthorized = Ok(Response {
        status: 401,
        retry_after_secs: None,
        body: br#"{"error":{"code":"Unauthorized","message":"m"}}"#.to_vec(),
    });
    let r = rig(vec![Err(TransportError("connect")), unauthorized]);
    r.faults.lock().unwrap().store = Some(SecretError::Platform { code: -1 });
    let failure = r
        .sessions
        .finish_sign_in(&r.client, collected(TOKEN))
        .unwrap_err();
    let pending = failure.pending_revoke.unwrap();
    pending
        .retry(&r.client)
        .expect("a dead token needs no revoke, so the handle is consumed");
    assert_eq!(r.seen.borrow().len(), 2, "one failed revoke and one retry");
}

#[test]
fn a_retry_that_fails_gives_the_handle_back_and_the_keychain_is_never_written() {
    let r = rig(vec![
        Err(TransportError("connect")),
        server_error(),
        Err(TransportError("connect")),
        signed_out_ok(),
    ]);
    r.faults.lock().unwrap().store = Some(SecretError::Platform { code: -1 });
    let failure = r
        .sessions
        .finish_sign_in(&r.client, collected(TOKEN))
        .unwrap_err();
    let mut pending = failure.pending_revoke.unwrap();
    for _ in 0..2 {
        pending = pending
            .retry(&r.client)
            .expect_err("the service is still unreachable");
        assert_eq!(format!("{pending:?}"), "PendingRevoke { .. }");
    }
    pending.retry(&r.client).expect("the fourth call lands");
    let seen = r.seen.borrow().clone();
    assert_eq!(seen.len(), 4);
    for call in &seen {
        assert_eq!(
            call.authorization.as_deref(),
            Some(&*format!("Bearer {TOKEN}")),
            "every attempt, retries included, carries the same token"
        );
        assert!(call.body.is_none());
    }
    assert_eq!(
        r.store_attempts.load(Ordering::SeqCst),
        1,
        "the one failed save, and no other attempt to keep the session"
    );
    assert!(r.writes.lock().unwrap().is_empty());
    assert_eq!(r.mock_probe.len(), 0, "nothing was persisted");
    assert!(
        matches!(r.sessions.load(), Loaded::SignedOut),
        "and the app is signed out throughout"
    );
}

#[test]
fn dev_build_is_refused_before_a_link_and_never_falls_back_to_memory() {
    let r = rig(vec![signed_out_ok()]);
    r.faults.lock().unwrap().load = Some(SecretError::Unavailable(
        UnavailableReason::MissingEntitlement,
    ));
    r.faults.lock().unwrap().store = Some(SecretError::Unavailable(
        UnavailableReason::MissingEntitlement,
    ));
    assert_eq!(
        r.sessions.ready_for_sign_in(),
        Err(StorageProblem::Unavailable(
            UnavailableReason::MissingEntitlement
        )),
        "refused up front, so no link is burned"
    );
    // Even if a session got this far, it is signed out and nothing is kept.
    let failure = r
        .sessions
        .finish_sign_in(&r.client, collected(TOKEN))
        .unwrap_err();
    assert_eq!(
        failure.problem,
        StorageProblem::Unavailable(UnavailableReason::MissingEntitlement)
    );
    assert!(failure.server_revoked());
    assert!(failure.pending_revoke.is_none());
    assert_eq!(r.mock_probe.len(), 0);
}

#[test]
fn a_working_keychain_is_ready_for_sign_in() {
    let r = rig(vec![]);
    assert_eq!(r.sessions.ready_for_sign_in(), Ok(()));
    r.sessions.save(&Secret::new(TOKEN.to_owned())).unwrap();
    assert_eq!(r.sessions.ready_for_sign_in(), Ok(()));
    r.faults.lock().unwrap().load = Some(SecretError::Platform { code: 7 });
    assert_eq!(
        r.sessions.ready_for_sign_in(),
        Err(StorageProblem::Platform { code: 7 })
    );
}

// ---- sign-out -----------------------------------------------------------------------------------

fn signed_in(r: &Rig) -> ActiveSession {
    let active = r
        .sessions
        .finish_sign_in(&r.client, collected(TOKEN))
        .unwrap();
    r.seen.borrow_mut().clear();
    r.log.lock().unwrap().clear();
    active
}

#[test]
fn signout_online_deletes_then_posts_and_the_session_is_gone() {
    let r = rig(vec![signed_out_ok()]);
    let active = signed_in(&r);
    let report = r.sessions.sign_out(&r.client, Some(active));
    assert_eq!(report.server, ServerSignOut::Revoked);
    assert!(report.local_deleted);
    assert_eq!(
        r.log.lock().unwrap().clone(),
        vec![
            "keychain: delete".to_owned(),
            "service: POST sign-out".to_owned()
        ],
        "the Keychain delete comes first (sign-out order), then the service call"
    );
    let seen = r.seen.borrow().clone();
    assert_eq!(
        seen[0].authorization.as_deref(),
        Some(&*format!("Bearer {TOKEN}"))
    );
    assert!(matches!(r.sessions.load(), Loaded::SignedOut));
}

#[test]
fn the_local_half_sends_nothing_and_the_revoke_after_it_uses_the_old_token_and_touches_nothing_local(
) {
    let r = rig(vec![signed_out_ok()]);
    let active = signed_in(&r);
    let local = r.sessions.sign_out_locally(Some(active));
    assert!(
        r.seen.borrow().is_empty(),
        "the local half sends nothing to the service"
    );
    assert_eq!(
        r.log.lock().unwrap().clone(),
        vec!["keychain: delete".to_owned()]
    );
    assert!(matches!(r.sessions.load(), Loaded::SignedOut));
    // A sign-in stored while the revoke is still to be made...
    r.sessions
        .save(&Secret::new("a-newer-session".to_owned()))
        .unwrap();
    r.log.lock().unwrap().clear();
    let report = local.revoke(&r.client);
    // ...is left alone by it: the revoke is the old token's, and it touches no Keychain item.
    assert_eq!(report.server, ServerSignOut::Revoked);
    assert!(report.local_deleted);
    assert_eq!(
        r.seen.borrow()[0].authorization.as_deref(),
        Some(&*format!("Bearer {TOKEN}"))
    );
    assert_eq!(
        r.log.lock().unwrap().clone(),
        vec!["service: POST sign-out".to_owned()]
    );
    match r.sessions.load() {
        Loaded::Session(token) => assert_eq!(token.expose(), "a-newer-session"),
        other => panic!("the newer session must survive the old revoke: {other:?}"),
    }
}

#[test]
fn signout_offline_still_signs_out_locally() {
    for script in [vec![Err(TransportError("connect"))], vec![server_error()]] {
        let r = rig(script);
        let active = signed_in(&r);
        let report = r.sessions.sign_out(&r.client, Some(active));
        assert_eq!(report.server, ServerSignOut::NotRevoked);
        assert!(
            report.local_deleted,
            "the person is signed out here whatever the service said"
        );
        assert_eq!(
            r.log.lock().unwrap().clone(),
            vec![
                "keychain: delete".to_owned(),
                "service: POST sign-out".to_owned()
            ]
        );
        assert!(matches!(r.sessions.load(), Loaded::SignedOut));
    }
}

#[test]
fn a_failed_delete_is_reported_and_the_service_was_still_told() {
    let r = rig(vec![signed_out_ok()]);
    let active = signed_in(&r);
    r.faults.lock().unwrap().delete = Some(SecretError::Platform { code: -25244 });
    let report = r.sessions.sign_out(&r.client, Some(active));
    assert_eq!(report.server, ServerSignOut::Revoked);
    assert!(!report.local_deleted);
}

#[test]
fn signing_out_with_nothing_in_memory_reads_the_token_from_the_keychain() {
    let r = rig(vec![signed_out_ok()]);
    r.sessions.save(&Secret::new(TOKEN.to_owned())).unwrap();
    let report = r.sessions.sign_out(&r.client, None);
    assert_eq!(report.server, ServerSignOut::Revoked);
    assert!(report.local_deleted);
    assert_eq!(
        r.seen.borrow()[0].authorization.as_deref(),
        Some(&*format!("Bearer {TOKEN}"))
    );
    assert!(matches!(r.sessions.load(), Loaded::SignedOut));
}

#[test]
fn signing_out_with_no_token_anywhere_sends_nothing_and_still_deletes() {
    let r = rig(vec![]);
    let report = r.sessions.sign_out(&r.client, None);
    assert_eq!(report.server, ServerSignOut::NoToken);
    assert!(report.local_deleted, "the delete is idempotent");
    assert!(r.seen.borrow().is_empty());
    // An unreadable Keychain: no token to send, and the delete is still attempted.
    let r = rig(vec![]);
    r.faults.lock().unwrap().load = Some(SecretError::Unavailable(UnavailableReason::Locked));
    let report = r.sessions.sign_out(&r.client, None);
    assert_eq!(report.server, ServerSignOut::NoToken);
    assert!(r.seen.borrow().is_empty());
    assert_eq!(
        r.log.lock().unwrap().clone(),
        vec!["keychain: delete".to_owned()]
    );
}

// ---- AC2: nothing prints a token, a code or the platform household id ---------------------------

#[test]
fn redaction_no_debug_display_or_report_carries_a_token_or_the_household_id() {
    let household = "5b0f7c1e-3a44-4d8e-9a21-0c6e2f9d7a11";
    let poll_token = "poll-TOKEN-91ab";
    let code = "482913";
    let id = PlatformHouseholdId::parse(household).unwrap();
    let link = HouseholdLink {
        household_id: id.clone(),
        role: Role::Primary,
    };
    let account = Account {
        account_id: "acc_1".to_owned(),
        household: Some(link.clone()),
    };

    // Every value the session code can produce, printed every way a log line could.
    let r = rig(vec![
        Err(TransportError("connect")),
        Err(TransportError("connect")),
    ]);
    r.faults.lock().unwrap().store = Some(SecretError::Platform { code: -9 });
    let failure = r
        .sessions
        .finish_sign_in(&r.client, collected(TOKEN))
        .unwrap_err();
    r.faults.lock().unwrap().store = None;
    let active = r
        .sessions
        .finish_sign_in(&r.client, collected(TOKEN))
        .unwrap();
    let loaded = r.sessions.load();
    let poll = Secret::new(poll_token.to_owned());
    let shown_code = Secret::new(code.to_owned());
    let report = r.sessions.sign_out(&r.client, Some(active));
    let call_error = CallError::Server {
        status: 503,
        code: "Unavailable".to_owned(),
    };

    let mut printed = vec![
        format!("{failure:?} | {failure}"),
        format!("{:?}", failure.pending_revoke),
        format!("{loaded:?}"),
        format!("{poll:?} {shown_code:?}"),
        format!("{report:?}"),
        format!("{call_error:?} | {call_error}"),
        format!("{id:?}"),
        format!("{link:?}"),
        format!("{account:?}"),
        format!("{:?}", StorageProblem::Platform { code: 3 }),
        format!("{:#?}", Some(&account)),
    ];
    let active = ActiveSession::from_stored(Secret::new(TOKEN.to_owned()));
    printed.push(format!("{active:?} {:?}", active.token()));
    for text in &printed {
        for secret in [TOKEN, poll_token, code, household] {
            assert!(!text.contains(secret), "{secret} printed in: {text}");
        }
    }
    // The household id is still readable on purpose: the account card shows it.
    assert_eq!(id.as_str(), household);
    // ... and the only place the session token left the app is the sign-out's Authorization header.
    for call in r.seen.borrow().iter() {
        assert!(!call.url.contains(TOKEN));
        assert!(call.body.as_deref().is_none_or(|b| !b.contains(TOKEN)));
    }
}
