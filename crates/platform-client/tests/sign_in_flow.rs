//! The sign-in loop on a capturing fake service and an injected clock (2bxkg.6, the 2026-11-03
//! bridge contract's fixtures: happy, expired, lost, stop and restart, plus the cadence, backoff
//! and give-up rules). Nothing here sleeps: the driver advances the fake clock by whatever wait the
//! flow asks for.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;

use platform_client::{
    CallError, Clock, Ending, Method, PlatformClient, Progress, Request, Response, SignInFlow,
    Transport, TransportError, BACKOFF_CAP_MS, GRACE_MS, MAX_INTERVAL_MS, MIN_INTERVAL_MS,
    RETRY_AFTER_CAP_MS,
};

/// 2026-12-03T10:00:00.000Z.
const T0: u64 = 1_796_292_000_000;
const EXPIRES: &str = "2026-12-03T10:10:00.000Z";
const EXPIRES_MS: u64 = T0 + 600_000;

#[derive(Debug, Clone)]
struct Recorded {
    method: Method,
    url: String,
    authorization: Option<String>,
    body: Option<String>,
}

type Script = Result<Response, TransportError>;

struct Fake {
    seen: RefCell<Vec<Recorded>>,
    script: RefCell<VecDeque<Script>>,
}

impl Fake {
    fn new(script: Vec<Script>) -> Self {
        Self {
            seen: RefCell::new(Vec::new()),
            script: RefCell::new(script.into()),
        }
    }
    fn seen(&self) -> Vec<Recorded> {
        self.seen.borrow().clone()
    }
    fn push(&self, more: Vec<Script>) {
        self.script.borrow_mut().extend(more);
    }
}

/// The fake is shared so a test can read what was sent after the client took ownership of it.
struct Shared(Rc<Fake>);

impl Transport for Shared {
    fn send(&self, request: &Request<'_>) -> Result<Response, TransportError> {
        let this = &self.0;
        this.seen.borrow_mut().push(Recorded {
            method: request.method,
            url: request.url.to_owned(),
            authorization: request.bearer.map(|t| format!("Bearer {t}")),
            body: request
                .json_body
                .map(|b| String::from_utf8_lossy(b).into_owned()),
        });
        this.script
            .borrow_mut()
            .pop_front()
            .expect("the fake ran out of scripted answers")
    }
}

struct FakeClock(Cell<u64>);

impl FakeClock {
    fn at(ms: u64) -> Self {
        Self(Cell::new(ms))
    }
    fn advance(&self, by: Duration) {
        self.0
            .set(self.0.get() + u64::try_from(by.as_millis()).unwrap());
    }
}

impl Clock for FakeClock {
    fn now_ms(&self) -> u64 {
        self.0.get()
    }
}

fn answer(status: u16, body: &str) -> Script {
    Ok(Response {
        status,
        retry_after_secs: None,
        body: body.as_bytes().to_vec(),
    })
}

fn begin_answer(token: &str, code: &str, interval: u64) -> Script {
    answer(
        202,
        &format!(
            r#"{{"poll_token":"{token}","code":"{code}","expires_at":"{EXPIRES}","poll_interval_ms":{interval}}}"#
        ),
    )
}

fn pending(interval: u64) -> Script {
    answer(
        202,
        &format!(r#"{{"status":"pending","poll_interval_ms":{interval}}}"#),
    )
}

fn complete(session: &str) -> Script {
    answer(
        200,
        &format!(
            r#"{{"status":"complete","account_id":"acc_1","session":"{session}","expires_at":"2027-01-02T10:00:00.000Z","created":true}}"#
        ),
    )
}

fn refused(code: &str) -> Script {
    answer(
        400,
        &format!(r#"{{"error":{{"code":"{code}","message":"not shown"}}}}"#),
    )
}

fn network() -> Script {
    Err(TransportError("connect"))
}

type Client = PlatformClient<Shared>;

fn rig(script: Vec<Script>) -> (Client, Rc<Fake>) {
    let fake = Rc::new(Fake::new(script));
    (
        PlatformClient::with_transport(Shared(Rc::clone(&fake))),
        fake,
    )
}

fn start(script: Vec<Script>) -> (Client, Rc<Fake>, SignInFlow) {
    let (client, fake) = rig(script);
    let flow = SignInFlow::begin(&client, "person@example.test").expect("begin");
    (client, fake, flow)
}

fn wait_of(progress: &Progress) -> Duration {
    match progress {
        Progress::Pending { retry_in }
        | Progress::Offline { retry_in }
        | Progress::RateLimited { retry_in } => *retry_in,
        other => panic!("not a waiting answer: {other:?}"),
    }
}

fn ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap()
}

/// Polls, advances the clock by the wait, and records each wait, until the flow ends.
fn drive(client: &Client, flow: &mut SignInFlow, clock: &FakeClock) -> (Vec<u64>, Progress) {
    let mut waits = Vec::new();
    loop {
        let progress = flow.poll(client, clock);
        match progress {
            Progress::Pending { retry_in }
            | Progress::Offline { retry_in }
            | Progress::RateLimited { retry_in } => {
                waits.push(ms(retry_in));
                clock.advance(retry_in);
            }
            other => return (waits, other),
        }
    }
}

/// What may be in a request: the poll token only in a poll body; the code, a session and the email
/// never; no URL has a query or a fragment; nothing is ever a Bearer during sign-in.
fn assert_noleak(seen: &[Recorded], never: &[&str]) {
    for r in seen {
        assert!(!r.url.contains(['?', '#']), "{}", r.url);
        assert!(r.authorization.is_none(), "{:?}", r.authorization);
        assert_eq!(r.method, Method::Post);
        for needle in never {
            assert!(!r.url.contains(needle), "{needle} in a URL");
            assert!(
                r.body.as_deref().is_none_or(|b| !b.contains(needle)),
                "{needle} in a body"
            );
        }
    }
}

#[test]
fn happy_path_polls_at_the_service_interval_and_returns_the_session_once() {
    let (client, fake, mut flow) = start(vec![
        begin_answer("pt-1", "482913", 2000),
        pending(2000),
        pending(2000),
        complete("sess-secret-1"),
    ]);
    assert_eq!(flow.code().unwrap().expose(), "482913");
    assert!(flow.holds_secrets());
    assert_eq!(flow.expires_at_ms(), EXPIRES_MS);
    assert_eq!(flow.give_up_at_ms(), EXPIRES_MS + GRACE_MS);

    let clock = FakeClock::at(T0);
    let (waits, last) = drive(&client, &mut flow, &clock);
    assert_eq!(waits, vec![2000, 2000]);
    let Progress::Complete(collected) = last else {
        panic!("expected the session");
    };
    assert_eq!(collected.session.expose(), "sess-secret-1");
    assert!(collected.created);
    assert_eq!(clock.now_ms(), T0 + 4000);

    // The flow is over: no more requests, and the session is not offered twice.
    let before = fake.seen().len();
    assert!(matches!(
        flow.poll(&client, &clock),
        Progress::Ended(Ending::Completed)
    ));
    assert!(matches!(
        flow.poll(&client, &clock),
        Progress::Ended(Ending::Completed)
    ));
    assert_eq!(fake.seen().len(), before);

    let seen = fake.seen();
    assert_eq!(seen.len(), 4);
    assert!(seen[0].url.ends_with("/v1/auth/magic-link"));
    assert_eq!(
        seen[0].body.as_deref(),
        Some(r#"{"email":"person@example.test"}"#)
    );
    for poll in &seen[1..] {
        assert!(poll.url.ends_with("/v1/auth/poll"));
        assert_eq!(poll.body.as_deref(), Some(r#"{"poll_token":"pt-1"}"#));
    }
    assert_noleak(
        &seen[1..],
        &["482913", "sess-secret-1", "person@example.test"],
    );
    assert!(
        !seen[0].body.as_deref().unwrap().contains("482913"),
        "the code is never sent"
    );
}

#[test]
fn every_dead_link_ends_the_flow_and_is_never_polled_again() {
    for (code, want) in [
        ("LinkExpired", Ending::Expired),
        ("LinkBurned", Ending::Burned),
        ("LinkUsed", Ending::Used),
        ("LinkInvalid", Ending::Invalid),
        ("SomethingNew", Ending::Rejected),
    ] {
        let (client, fake, mut flow) = start(vec![
            begin_answer("pt", "111111", 2000),
            pending(2000),
            refused(code),
        ]);
        let clock = FakeClock::at(T0);
        let (_, last) = drive(&client, &mut flow, &clock);
        assert!(
            matches!(last, Progress::Ended(e) if e == want),
            "{code}: {last:?}"
        );
        let sent = fake.seen().len();
        for _ in 0..3 {
            assert!(matches!(flow.poll(&client, &clock), Progress::Ended(e) if e == want));
        }
        assert_eq!(
            fake.seen().len(),
            sent,
            "{code}: nothing is sent after the end"
        );
    }
}

#[test]
fn a_401_or_404_on_poll_is_a_contract_breach_and_ends_the_flow() {
    for status in [401u16, 404] {
        let (client, _fake, mut flow) = start(vec![
            begin_answer("pt", "111111", 2000),
            answer(status, r#"{"error":{"code":"X","message":"m"}}"#),
        ]);
        let clock = FakeClock::at(T0);
        assert!(
            matches!(
                flow.poll(&client, &clock),
                Progress::Ended(Ending::Rejected)
            ),
            "{status}"
        );
    }
}

#[test]
fn stop_is_local_only_and_a_restart_mints_a_new_link() {
    let (client, fake) = rig(vec![begin_answer("pt-old", "111111", 2000), pending(2000)]);
    let clock = FakeClock::at(T0);
    let mut first = SignInFlow::begin(&client, "person@example.test").unwrap();
    assert!(matches!(
        first.poll(&client, &clock),
        Progress::Pending { .. }
    ));
    let sent = fake.seen().len();

    first.stop();
    first.stop(); // idempotent
    assert!(matches!(
        first.poll(&client, &clock),
        Progress::Ended(Ending::Stopped)
    ));
    assert_eq!(
        fake.seen().len(),
        sent,
        "stop sends nothing, not even a cancel"
    );

    // Restart: a new begin, a new token, and the old token is never sent again.
    fake.push(vec![
        begin_answer("pt-new", "222222", 2000),
        pending(2000),
        complete("sess-2"),
    ]);
    let mut second = SignInFlow::begin(&client, "person@example.test").unwrap();
    assert_eq!(second.code().unwrap().expose(), "222222");
    let (_, last) = drive(&client, &mut second, &clock);
    assert!(matches!(last, Progress::Complete(_)));
    let seen = fake.seen();
    assert!(seen[0].url.ends_with("/v1/auth/magic-link"));
    assert!(seen[2].url.ends_with("/v1/auth/magic-link"));
    for poll in &seen[3..] {
        assert!(poll.body.as_deref().unwrap().contains("pt-new"));
        assert!(!poll.body.as_deref().unwrap().contains("pt-old"));
    }
    // The stopped flow stayed stopped through all of that.
    assert!(matches!(
        first.poll(&client, &clock),
        Progress::Ended(Ending::Stopped)
    ));
}

#[test]
fn stop_after_the_end_does_not_rewrite_it() {
    let (client, _fake, mut flow) = start(vec![
        begin_answer("pt", "111111", 2000),
        refused("LinkExpired"),
    ]);
    let clock = FakeClock::at(T0);
    assert!(matches!(
        flow.poll(&client, &clock),
        Progress::Ended(Ending::Expired)
    ));
    flow.stop();
    assert!(matches!(
        flow.poll(&client, &clock),
        Progress::Ended(Ending::Expired)
    ));
}

#[test]
fn failures_back_off_doubling_to_a_cap_and_any_answer_resets_it() {
    let mut script = vec![begin_answer("pt", "111111", 2000)];
    script.extend((0..7).map(|_| network()));
    script.push(pending(2000)); // an answer: the backoff resets
    script.push(answer(
        503,
        r#"{"error":{"code":"Unavailable","message":"m"}}"#,
    ));
    script.push(answer(502, "<html>bad gateway</html>"));
    script.push(answer(202, "not json")); // outside the contract: also a failure
    script.push(complete("sess"));
    let (client, _fake, mut flow) = start(script);
    let clock = FakeClock::at(T0);
    let (waits, last) = drive(&client, &mut flow, &clock);
    assert_eq!(
        waits,
        vec![
            2000, 4000, 8000, 16_000, 32_000, 60_000,
            60_000, // seven network failures, capped
            2000,   // the pending answer
            2000, 4000, 8000, // 503, 502, bad body: counted from zero again
        ]
    );
    assert!(waits.iter().all(|w| *w <= BACKOFF_CAP_MS));
    assert!(matches!(last, Progress::Complete(_)));
}

#[test]
fn offline_is_reported_as_offline_and_pending_as_pending() {
    let (client, _fake, mut flow) = start(vec![
        begin_answer("pt", "111111", 2000),
        network(),
        pending(2000),
    ]);
    let clock = FakeClock::at(T0);
    assert!(matches!(
        flow.poll(&client, &clock),
        Progress::Offline { .. }
    ));
    assert!(matches!(
        flow.poll(&client, &clock),
        Progress::Pending { .. }
    ));
}

#[test]
fn a_429_honors_retry_after_within_a_cap_and_never_polls_faster_than_the_backoff() {
    let rl = |secs: Option<u64>| -> Script {
        Ok(Response {
            status: 429,
            retry_after_secs: secs,
            body: br#"{"error":{"code":"RateLimited","message":"m"}}"#.to_vec(),
        })
    };
    let (client, _fake, mut flow) = start(vec![
        begin_answer("pt", "111111", 2000),
        rl(Some(7)),
        rl(None),
        rl(Some(1)),
        rl(Some(86_400)),
        pending(2000),
    ]);
    let clock = FakeClock::at(T0);
    let mut waits = Vec::new();
    for _ in 0..5 {
        let p = flow.poll(&client, &clock);
        let wait = wait_of(&p);
        waits.push((matches!(p, Progress::RateLimited { .. }), ms(wait)));
        clock.advance(wait);
    }
    assert_eq!(
        waits,
        vec![
            (true, 7000),               // Retry-After: 7
            (true, 4000),               // none: the backoff (second failure)
            (true, 8000),               // Retry-After: 1 is shorter than the backoff, which wins
            (true, RETRY_AFTER_CAP_MS), // a day is capped
            (false, 2000),
        ]
    );
}

#[test]
fn the_service_interval_is_clamped_and_can_change_between_polls() {
    for (said, want) in [
        (10, MIN_INTERVAL_MS),
        (0, MIN_INTERVAL_MS),
        (1000, 1000),
        (10_000_000, MAX_INTERVAL_MS),
        (u64::MAX, MAX_INTERVAL_MS),
    ] {
        let (client, _fake, mut flow) =
            start(vec![begin_answer("pt", "111111", said), pending(said)]);
        let clock = FakeClock::at(T0);
        assert_eq!(
            ms(wait_of(&flow.poll(&client, &clock))),
            want,
            "pending said {said}"
        );
    }
    // Begin's interval is used for the first backoff; a later pending answer replaces it.
    let (client, _fake, mut flow) = start(vec![
        begin_answer("pt", "111111", 3000),
        network(),
        pending(5000),
        network(),
    ]);
    let clock = FakeClock::at(T0);
    assert_eq!(ms(flow.interval()), 3000);
    assert_eq!(ms(wait_of(&flow.poll(&client, &clock))), 3000);
    assert_eq!(ms(wait_of(&flow.poll(&client, &clock))), 5000);
    assert_eq!(
        ms(flow.interval()),
        5000,
        "a pending answer sets the interval"
    );
    assert_eq!(ms(wait_of(&flow.poll(&client, &clock))), 5000);
}

#[test]
fn a_finished_stopped_or_dead_flow_holds_no_secret_and_shows_no_code() {
    // Stopped, completed, and every dead link: the token and the code are gone.
    let (client, _fake, mut stopped) =
        start(vec![begin_answer("pt", "111111", 2000), pending(2000)]);
    let clock = FakeClock::at(T0);
    assert!(matches!(
        stopped.poll(&client, &clock),
        Progress::Pending { .. }
    ));
    assert!(stopped.holds_secrets() && stopped.code().is_some());
    stopped.stop();
    assert!(!stopped.holds_secrets());
    assert!(stopped.code().is_none(), "a stopped flow shows no code");

    let (client, _fake, mut done) =
        start(vec![begin_answer("pt", "111111", 2000), complete("sess")]);
    assert!(matches!(done.poll(&client, &clock), Progress::Complete(_)));
    assert!(!done.holds_secrets() && done.code().is_none());

    for code in [
        "LinkExpired",
        "LinkBurned",
        "LinkUsed",
        "LinkInvalid",
        "Other",
    ] {
        let (client, _fake, mut dead) =
            start(vec![begin_answer("pt", "111111", 2000), refused(code)]);
        assert!(matches!(dead.poll(&client, &clock), Progress::Ended(_)));
        assert!(!dead.holds_secrets() && dead.code().is_none(), "{code}");
    }

    let (client, _fake, mut late) = start(vec![begin_answer("pt", "111111", 2000)]);
    let after = FakeClock::at(EXPIRES_MS + GRACE_MS);
    assert!(matches!(
        late.poll(&client, &after),
        Progress::Ended(Ending::TimedOut)
    ));
    assert!(!late.holds_secrets() && late.code().is_none());
}

#[test]
fn a_lost_result_is_a_network_error_then_link_used_and_ends_as_used() {
    // The poll that carried `complete` never got its answer back; the retry finds the link used.
    let (client, fake, mut flow) = start(vec![
        begin_answer("pt", "111111", 2000),
        pending(2000),
        network(), // the answer that carried the session is lost
        refused("LinkUsed"),
    ]);
    let clock = FakeClock::at(T0);
    let (waits, last) = drive(&client, &mut flow, &clock);
    assert_eq!(
        waits,
        vec![2000, 2000],
        "pending, then one offline wait of the plain interval"
    );
    assert!(matches!(last, Progress::Ended(Ending::Used)), "{last:?}");
    assert!(!flow.holds_secrets());
    assert_eq!(
        fake.seen().len(),
        4,
        "begin and three polls; nothing after the end"
    );
}

#[test]
fn the_begin_interval_is_clamped_too() {
    // The first failure waits the begin interval, before any pending answer has set one.
    for (said, want) in [
        (10, MIN_INTERVAL_MS),
        (10_000_000, MAX_INTERVAL_MS),
        (4000, 4000),
    ] {
        let (client, _fake, mut flow) = start(vec![begin_answer("pt", "111111", said), network()]);
        assert_eq!(
            ms(flow.interval()),
            want,
            "the interval read before any poll is the clamped begin interval ({said})"
        );
        let clock = FakeClock::at(T0);
        assert_eq!(
            ms(wait_of(&flow.poll(&client, &clock))),
            want,
            "begin said {said}"
        );
    }
}

#[test]
fn the_loop_gives_up_five_minutes_after_expiry_with_no_request_at_the_end() {
    // Pending forever. Poll every 2s from T0; the link expires at +10 min, the loop ends at +15.
    let mut script = vec![begin_answer("pt", "111111", 2000)];
    script.extend((0..600).map(|_| pending(2000)));
    let (client, fake, mut flow) = start(script);
    let clock = FakeClock::at(T0);
    let (waits, last) = drive(&client, &mut flow, &clock);
    assert!(
        matches!(last, Progress::Ended(Ending::TimedOut)),
        "{last:?}"
    );
    assert_eq!(
        clock.now_ms(),
        EXPIRES_MS + GRACE_MS,
        "it woke exactly at the give-up time"
    );
    assert_eq!(waits.iter().sum::<u64>(), 900_000);
    // 450 polls of 2s reach +15:00; the last wake-up sent nothing.
    assert_eq!(fake.seen().len(), 1 + 450);
    assert!(flow.give_up_at_ms() <= clock.now_ms());
}

#[test]
fn polling_continues_through_the_grace_after_expiry() {
    let (client, _fake, mut flow) =
        start(vec![begin_answer("pt", "111111", 2000), complete("late")]);
    let clock = FakeClock::at(EXPIRES_MS + 1000);
    assert!(matches!(flow.poll(&client, &clock), Progress::Complete(_)));
}

#[test]
fn a_backoff_never_lands_after_the_give_up_time() {
    let (client, fake, mut flow) = start(vec![begin_answer("pt", "111111", 30_000), network()]);
    let clock = FakeClock::at(EXPIRES_MS + GRACE_MS - 1500);
    let wait = wait_of(&flow.poll(&client, &clock));
    assert_eq!(
        ms(wait),
        1500,
        "the 30 s backoff is clipped to the give-up time"
    );
    clock.advance(wait);
    let sent = fake.seen().len();
    assert!(matches!(
        flow.poll(&client, &clock),
        Progress::Ended(Ending::TimedOut)
    ));
    assert_eq!(fake.seen().len(), sent);
}

#[test]
fn a_clock_that_jumps_past_the_deadline_ends_the_flow_without_a_request() {
    // A laptop that slept: the next poll finds the link long gone.
    let (client, fake, mut flow) = start(vec![begin_answer("pt", "111111", 2000)]);
    let clock = FakeClock::at(EXPIRES_MS + GRACE_MS + 3_600_000);
    assert!(matches!(
        flow.poll(&client, &clock),
        Progress::Ended(Ending::TimedOut)
    ));
    assert_eq!(fake.seen().len(), 1, "only the begin was sent");
}

#[test]
fn begin_failures_make_no_flow() {
    let (client, fake) = rig(vec![
        answer(429, r#"{"error":{"code":"RateLimited","message":"m"}}"#),
        answer(400, r#"{"error":{"code":"BadEmail","message":"m"}}"#),
        network(),
        answer(
            202,
            r#"{"poll_token":"pt","code":"1","expires_at":"tomorrow","poll_interval_ms":2000}"#,
        ),
        answer(
            202,
            r#"{"poll_token":"pt","code":"1","expires_at":"2026-12-03T10:10:00+00:00","poll_interval_ms":2000}"#,
        ),
        answer(
            202,
            r#"{"poll_token":"pt","code":"1","poll_interval_ms":2000}"#,
        ),
    ]);
    let errors: Vec<_> = (0..6)
        .map(|_| SignInFlow::begin(&client, "person@example.test").unwrap_err())
        .collect();
    assert!(matches!(errors[0], CallError::RateLimited { .. }));
    assert!(matches!(&errors[1], CallError::Refused { code, .. } if code == "BadEmail"));
    assert_eq!(errors[2], CallError::Network);
    assert_eq!(
        errors[3],
        CallError::BadResponse,
        "an unparseable expiry would leave the loop unbounded"
    );
    assert_eq!(
        errors[4],
        CallError::BadResponse,
        "only the UTC form the service sends"
    );
    assert_eq!(errors[5], CallError::BadResponse);
    assert_eq!(fake.seen().len(), 6, "nothing was polled");
}

#[test]
fn the_flow_prints_no_secret_and_every_request_stays_inside_the_contract() {
    let (client, fake, mut flow) = start(vec![
        begin_answer("pt-SECRET-token", "654321", 2000),
        pending(2000),
        network(),
        complete("sess-SECRET-value"),
    ]);
    let shown = format!("{flow:?}");
    for secret in ["pt-SECRET-token", "654321", "person@example.test"] {
        assert!(!shown.contains(secret), "{shown}");
    }
    let clock = FakeClock::at(T0);
    let (_, last) = drive(&client, &mut flow, &clock);
    let Progress::Complete(collected) = last else {
        panic!("expected the session");
    };
    let shown = format!("{collected:?} {:?}", flow.code());
    assert!(
        !shown.contains("sess-SECRET-value") && !shown.contains("654321"),
        "{shown}"
    );
    let seen = fake.seen();
    assert_noleak(
        &seen[1..],
        &["654321", "sess-SECRET-value", "person@example.test"],
    );
    assert!(seen[1..]
        .iter()
        .all(|r| r.url == format!("{}/v1/auth/poll", platform_client::PINNED_BASE)));
}
