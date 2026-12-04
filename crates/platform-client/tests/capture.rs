//! The contract tests: every platform client call is driven against a CAPTURING fake service
//! (2bxkg.6 AC8, the bridge contract's fixtures) and the captured requests are checked for what
//! may leave the app. The fake never sees a local id, which is the point: the client has no way
//! to take one, and these tests keep it that way.

use std::cell::RefCell;
use std::collections::VecDeque;

use platform_client::{
    CallError, Method, Phase, PlatformClient, PlatformHouseholdId, PollOutcome, Request, Response,
    Role, Secret, Transport, TransportError, WaitlistState, PINNED_BASE,
};

#[derive(Debug, Clone)]
struct Recorded {
    method: Method,
    url: String,
    authorization: Option<String>,
    body: Option<Vec<u8>>,
}

type Script = Result<Response, TransportError>;

struct Capturing {
    seen: RefCell<Vec<Recorded>>,
    script: RefCell<VecDeque<Script>>,
}

impl Capturing {
    fn new(script: Vec<Script>) -> Self {
        Self {
            seen: RefCell::new(Vec::new()),
            script: RefCell::new(script.into()),
        }
    }
    fn seen(&self) -> Vec<Recorded> {
        self.seen.borrow().clone()
    }
}

impl Transport for Capturing {
    fn send(&self, request: &Request<'_>) -> Result<Response, TransportError> {
        self.seen.borrow_mut().push(Recorded {
            method: request.method,
            url: request.url.to_owned(),
            authorization: request.bearer.map(|t| format!("Bearer {t}")),
            body: request.json_body.map(<[u8]>::to_vec),
        });
        self.script
            .borrow_mut()
            .pop_front()
            .expect("the fake ran out of scripted answers")
    }
}

fn answer(status: u16, body: &str) -> Script {
    Ok(Response {
        status,
        retry_after_secs: None,
        body: body.as_bytes().to_vec(),
    })
}

// ---- the local ids that must never leave -------------------------------------------------------

/// The three in-vault identifiers the platform must never receive: the vault id, `households.id`
/// and `household_members.id` (the last two are derived from the vault id).
const LOCAL_IDS: [[u8; 16]; 3] = [
    [
        0x11, 0x2a, 0x3b, 0x4c, 0x5d, 0x6e, 0x7f, 0x80, 0x91, 0xa2, 0xb3, 0xc4, 0xd5, 0xe6, 0xf7,
        0x08,
    ],
    [
        0x7a, 0x1e, 0x9c, 0x20, 0xd4, 0x5b, 0x63, 0x8f, 0xa1, 0x02, 0x3c, 0x4d, 0x5e, 0x6f, 0x70,
        0x81,
    ],
    [
        0xc0, 0xde, 0xba, 0x5e, 0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x0f, 0xed, 0xcb,
        0xa9,
    ],
];

fn hex(bytes: &[u8], upper: bool) -> String {
    bytes
        .iter()
        .map(|b| {
            if upper {
                format!("{b:02X}")
            } else {
                format!("{b:02x}")
            }
        })
        .collect()
}

fn hyphenated(bytes: &[u8; 16], upper: bool) -> String {
    let h = hex(bytes, upper);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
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

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// Every spelling of every local id, as bytes to search for.
fn forbidden_spellings() -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    for (n, id) in LOCAL_IDS.iter().enumerate() {
        for (label, text) in [
            ("hyphenated", hyphenated(id, false)),
            ("HYPHENATED", hyphenated(id, true)),
            ("hex", hex(id, false)),
            ("HEX", hex(id, true)),
            ("base64", base64(id, false, true)),
            ("base64-unpadded", base64(id, false, false)),
            ("base64url", base64(id, true, true)),
            ("base64url-unpadded", base64(id, true, false)),
        ] {
            out.push((format!("local id {n} as {label}"), text.into_bytes()));
        }
        out.push((format!("local id {n} as raw bytes"), id.to_vec()));
        // serde_json's encoding of a [u8; 16] or Vec<u8>: a JSON array of decimal numbers.
        let decimals: Vec<String> = id.iter().map(u8::to_string).collect();
        out.push((
            format!("local id {n} as a decimal byte array"),
            format!("[{}]", decimals.join(",")).into_bytes(),
        ));
        out.push((
            format!("local id {n} as a spaced decimal byte array"),
            format!("[{}]", decimals.join(", ")).into_bytes(),
        ));
    }
    out
}

/// NOLEAK: no captured URL, header or body contains a local id in any spelling.
fn assert_no_local_id(seen: &[Recorded]) {
    for r in seen {
        let mut haystacks: Vec<(&str, Vec<u8>)> = vec![("url", r.url.clone().into_bytes())];
        if let Some(a) = &r.authorization {
            haystacks.push(("header", a.clone().into_bytes()));
        }
        if let Some(b) = &r.body {
            haystacks.push(("body", b.clone()));
        }
        for (part, bytes) in &haystacks {
            for (label, needle) in forbidden_spellings() {
                assert!(
                    !contains(bytes, &needle),
                    "{label} found in the {part} of {:?} {}",
                    r.method,
                    r.url
                );
            }
        }
    }
}

// ---- the happy path, end to end -----------------------------------------------------------------

const PLATFORM_HOUSEHOLD: &str = "0b6f2d3c-7a41-4e58-9c1d-2f7a8e6b5c40";
const POLL_TOKEN: &str = "poll-token-AAAA1111";
const CODE: &str = "482915";
const SESSION: &str = "session-token-ZZZZ9999";

fn happy_script() -> Vec<Script> {
    vec![
        answer(
            202,
            &format!(
                r#"{{"poll_token":"{POLL_TOKEN}","code":"{CODE}","expires_at":"2026-12-03T10:15:00.000Z","poll_interval_ms":2000}}"#
            ),
        ),
        answer(202, r#"{"status":"pending","poll_interval_ms":2000}"#),
        answer(202, r#"{"status":"pending","poll_interval_ms":2000}"#),
        answer(
            200,
            &format!(
                r#"{{"status":"complete","account_id":"acct-1","session":"{SESSION}","expires_at":"2027-01-02T10:00:00.000Z","created":false}}"#
            ),
        ),
        answer(
            200,
            &format!(
                r#"{{"account_id":"acct-1","household":{{"household_id":"{PLATFORM_HOUSEHOLD}","role":"primary"}}}}"#
            ),
        ),
        answer(
            200,
            r#"{"phase":"active","term_end":"2027-06-01T00:00:00.000Z","grace_ends_at":null,"erase_at":null}"#,
        ),
        answer(
            200,
            r#"{"vault_id":"ignored","head_version":3,"head_id":"x","device_limit":5,"devices":[{"device_id":"d1","device_key_fingerprint":"fp1","ed25519_public_key":"k","kem_public_key":"k","added_at_version":1,"revoked_at_version":null,"enrolled_at":"2026-11-01T00:00:00.000Z","revoked_at":null},{"device_id":"d2","device_key_fingerprint":"fp2","added_at_version":2,"revoked_at_version":3,"enrolled_at":"2026-11-02T00:00:00.000Z","revoked_at":"2026-11-20T00:00:00.000Z"}]}"#,
        ),
        answer(200, r#"{"state":"on_the_list"}"#),
        answer(204, ""),
    ]
}

fn run_happy() -> Vec<Recorded> {
    let fake = Capturing::new(happy_script());
    let client = PlatformClient::with_transport(&fake);

    let begin = client.begin_sign_in("ada@example.test").unwrap();
    assert_eq!(begin.code.expose(), CODE);
    assert_eq!(begin.poll_interval_ms, 2000);
    assert!(matches!(
        client.poll_sign_in(&begin.poll_token).unwrap(),
        PollOutcome::Pending {
            poll_interval_ms: 2000
        }
    ));
    assert!(matches!(
        client.poll_sign_in(&begin.poll_token).unwrap(),
        PollOutcome::Pending { .. }
    ));
    let PollOutcome::Complete(done) = client.poll_sign_in(&begin.poll_token).unwrap() else {
        panic!("the third poll completes");
    };
    assert_eq!(done.session.expose(), SESSION);
    assert!(!done.created);

    let account = client.account(&done.session).unwrap();
    let link = account.household.expect("the account has a household");
    assert_eq!(link.household_id.as_str(), PLATFORM_HOUSEHOLD);
    assert_eq!(link.role, Role::Primary);

    let plan = client
        .entitlement(&done.session, &link.household_id)
        .unwrap();
    assert_eq!(plan.phase, Phase::Active);

    let devices = client.devices(&done.session, &link.household_id).unwrap();
    assert_eq!(devices.device_limit, 5);
    assert_eq!(devices.devices.len(), 2);
    assert!(!devices.devices[0].is_revoked());
    assert!(devices.devices[1].is_revoked());

    assert_eq!(
        client.waitlist_status(&done.session).unwrap(),
        WaitlistState::OnTheList
    );
    client.sign_out(&done.session).unwrap();
    fake.seen()
}

#[test]
fn happy_path_noleak_and_where_each_secret_travels() {
    let seen = run_happy();
    assert_eq!(seen.len(), 9);
    assert_no_local_id(&seen);

    for r in &seen {
        assert!(
            r.url.starts_with(&format!("{PINNED_BASE}/v1/")),
            "{}",
            r.url
        );
        assert!(
            !r.url.contains('?') && !r.url.contains('#'),
            "no query or fragment: {}",
            r.url
        );
        // The sign-in code is for the person to read: it appears in no request at all.
        let everything = format!(
            "{} {:?} {:?}",
            r.url,
            r.authorization,
            r.body
                .as_ref()
                .map(|b| String::from_utf8_lossy(b).into_owned())
        );
        assert!(
            !everything.contains(CODE),
            "the code left the app: {everything}"
        );
    }

    // The poll token is only ever in a poll body; the session is only ever in Authorization.
    for r in &seen {
        let body = r
            .body
            .as_ref()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default();
        assert_eq!(
            body.contains(POLL_TOKEN),
            r.url.ends_with("/v1/auth/poll"),
            "poll token placement: {}",
            r.url
        );
        assert!(
            !body.contains(SESSION) && !r.url.contains(SESSION),
            "session outside Authorization: {}",
            r.url
        );
        assert!(
            !r.url.contains(POLL_TOKEN)
                && r.authorization
                    .as_deref()
                    .is_none_or(|a| !a.contains(POLL_TOKEN))
        );
    }
    let with_session: Vec<_> = seen.iter().filter(|r| r.authorization.is_some()).collect();
    assert_eq!(
        with_session.len(),
        5,
        "account, plan, devices, waitlist and sign-out carry the session"
    );
    for r in with_session {
        assert_eq!(
            r.authorization.as_deref(),
            Some(&*format!("Bearer {SESSION}"))
        );
    }
}

#[test]
fn bodies_carry_exactly_the_routes_fields_and_gets_carry_none() {
    let seen = run_happy();
    let keys = |r: &Recorded| -> Vec<String> {
        let v: serde_json::Value = serde_json::from_slice(r.body.as_ref().unwrap()).unwrap();
        v.as_object().unwrap().keys().cloned().collect()
    };
    assert_eq!(keys(&seen[0]), ["email"]);
    for poll in &seen[1..4] {
        assert_eq!(keys(poll), ["poll_token"]);
    }
    for r in &seen[4..8] {
        assert_eq!(r.method, Method::Get);
        assert!(r.body.is_none(), "{}", r.url);
    }
    assert_eq!(
        (seen[8].method, seen[8].body.is_none()),
        (Method::Post, true),
        "sign-out sends no body"
    );
    assert_eq!(
        seen[5].url,
        format!("{PINNED_BASE}/v1/households/{PLATFORM_HOUSEHOLD}/entitlement")
    );
    assert_eq!(
        seen[6].url,
        format!("{PINNED_BASE}/v1/households/{PLATFORM_HOUSEHOLD}/vault/devices")
    );
}

#[test]
fn the_helper_would_notice_a_leak_in_any_spelling() {
    // A self-check of the capture helper: each spelling, placed in a URL, a header or a body, is found.
    for (label, needle) in forbidden_spellings() {
        for place in 0..3 {
            // Raw bytes can ride in a body only: a URL or a header is text.
            if label.ends_with("raw bytes") && place != 2 {
                continue;
            }
            let text = String::from_utf8_lossy(&needle).into_owned();
            let leaked = Recorded {
                method: Method::Post,
                url: if place == 0 {
                    format!("{PINNED_BASE}/v1/x/{text}")
                } else {
                    format!("{PINNED_BASE}/v1/x")
                },
                authorization: (place == 1).then(|| format!("Bearer {text}")),
                body: (place == 2).then(|| needle.clone()),
            };
            let caught =
                std::panic::catch_unwind(|| assert_no_local_id(std::slice::from_ref(&leaked)))
                    .is_err();
            assert!(caught, "{label} in place {place} went unnoticed");
        }
    }
}

// ---- classification ---------------------------------------------------------------------------

fn one(script: Script) -> PlatformClient<Capturing> {
    PlatformClient::with_transport(Capturing::new(vec![script]))
}

fn tok() -> Secret {
    Secret::new("tok".to_owned())
}

fn household() -> PlatformHouseholdId {
    PlatformHouseholdId::parse(PLATFORM_HOUSEHOLD).unwrap()
}

#[test]
fn begin_failures_are_classified_and_carry_no_message_text() {
    let e = |s| one(s).begin_sign_in("a@example.test").unwrap_err();
    assert_eq!(
        e(answer(
            400,
            r#"{"error":{"code":"MalformedRequest","message":"email ada@example.test is bad"}}"#
        )),
        CallError::Refused {
            status: 400,
            code: "MalformedRequest".into()
        }
    );
    assert_eq!(
        e(Ok(Response {
            status: 429,
            retry_after_secs: Some(3600),
            body: b"{}".to_vec()
        })),
        CallError::RateLimited {
            retry_after_secs: Some(3600)
        }
    );
    assert_eq!(
        e(answer(
            502,
            r#"{"error":{"code":"MailFailed","message":"x"}}"#
        )),
        CallError::Server {
            status: 502,
            code: "MailFailed".into()
        }
    );
    assert_eq!(
        e(answer(
            503,
            r#"{"error":{"code":"ServiceUnavailable","message":"x"}}"#
        )),
        CallError::Server {
            status: 503,
            code: "ServiceUnavailable".into()
        }
    );
    assert_eq!(e(Err(TransportError("Dns Failed"))), CallError::Network);
    // The error text, which can say anything, is never carried: only a clean machine code is.
    for hostile in [
        r#"{"error":{"code":"has a space","message":"m"}}"#,
        r#"{"error":{"code":"","message":"m"}}"#,
        "not json",
        r#"{"error":{"code":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA","message":"m"}}"#,
    ] {
        assert_eq!(
            e(answer(400, hostile)),
            CallError::Refused {
                status: 400,
                code: "Unknown".into()
            },
            "{hostile}"
        );
    }
    let shown = format!(
        "{:?}",
        e(answer(
            400,
            r#"{"error":{"code":"MalformedRequest","message":"secret@example.test"}}"#
        ))
    );
    assert!(!shown.contains("secret@example.test"));
}

#[test]
fn a_dead_link_is_refused_with_its_code() {
    for code in ["LinkBurned", "LinkUsed", "LinkExpired", "LinkInvalid"] {
        let body = format!(r#"{{"error":{{"code":"{code}","message":"m"}}}}"#);
        assert_eq!(
            one(answer(400, &body)).poll_sign_in(&tok()).unwrap_err(),
            CallError::Refused {
                status: 400,
                code: code.into()
            }
        );
    }
}

#[test]
fn reads_classify_401_404_and_5xx() {
    let c = |s| one(s);
    assert_eq!(
        c(answer(
            401,
            r#"{"error":{"code":"Unauthorized","message":"m"}}"#
        ))
        .account(&tok())
        .unwrap_err(),
        CallError::Unauthorized
    );
    assert_eq!(
        c(answer(
            404,
            r#"{"error":{"code":"NotFound","message":"m"}}"#
        ))
        .entitlement(&tok(), &household())
        .unwrap_err(),
        CallError::NotFound {
            code: "NotFound".into()
        }
    );
    assert_eq!(
        c(answer(500, "{}")).account(&tok()).unwrap_err(),
        CallError::Server {
            status: 500,
            code: "Unknown".into()
        }
    );
    assert_eq!(
        c(answer(
            404,
            r#"{"error":{"code":"VaultNotBound","message":"m"}}"#
        ))
        .devices(&tok(), &household())
        .unwrap_err(),
        CallError::NotFound {
            code: "VaultNotBound".into()
        }
    );
    assert_eq!(
        c(answer(
            409,
            r#"{"error":{"code":"Conflict","message":"m"}}"#
        ))
        .devices(&tok(), &household())
        .unwrap_err(),
        CallError::Refused {
            status: 409,
            code: "Conflict".into()
        }
    );
    assert_eq!(
        c(Err(TransportError("Timed Out")))
            .waitlist_status(&tok())
            .unwrap_err(),
        CallError::Network
    );
    assert!(matches!(
        c(answer(500, "{}")).sign_out(&tok()),
        Err(CallError::Server { .. })
    ));
}

#[test]
fn household_null_is_a_state_not_an_error() {
    let a = one(answer(200, r#"{"account_id":"acct-1","household":null}"#))
        .account(&tok())
        .unwrap();
    assert!(a.household.is_none());
}

#[test]
fn an_answer_outside_the_contract_is_a_bad_response_never_a_guess() {
    let bad =
        |s, f: fn(&PlatformClient<Capturing>) -> Result<(), CallError>| f(&one(s)).unwrap_err();
    // a phase, a role and a waitlist state outside their closed sets
    assert_eq!(
        bad(
            answer(
                200,
                r#"{"phase":"trial","term_end":null,"grace_ends_at":null,"erase_at":null}"#
            ),
            |c| c.entitlement(&tok(), &household()).map(drop)
        ),
        CallError::BadResponse
    );
    assert_eq!(
        bad(
            answer(
                200,
                &format!(
                    r#"{{"account_id":"a","household":{{"household_id":"{PLATFORM_HOUSEHOLD}","role":"viewer"}}}}"#
                )
            ),
            |c| c.account(&tok()).map(drop)
        ),
        CallError::BadResponse
    );
    assert_eq!(
        bad(answer(200, r#"{"state":"maybe"}"#), |c| c
            .waitlist_status(&tok())
            .map(drop)),
        CallError::BadResponse
    );
    // a household id that could change a path
    assert_eq!(
        bad(
            answer(
                200,
                r#"{"account_id":"a","household":{"household_id":"../etc","role":"primary"}}"#
            ),
            |c| c.account(&tok()).map(drop)
        ),
        CallError::BadResponse
    );
    // an unreadable body, and a wrong status for the call
    assert_eq!(
        bad(answer(200, "<html>"), |c| c.account(&tok()).map(drop)),
        CallError::BadResponse
    );
    assert_eq!(
        bad(answer(200, "{}"), |c| c
            .begin_sign_in("a@example.test")
            .map(drop)),
        CallError::Refused {
            status: 200,
            code: "Unknown".into()
        }
    );
    // a poll whose status word disagrees with its HTTP status, or lacks a field
    assert_eq!(
        bad(
            answer(202, r#"{"status":"complete","poll_interval_ms":2000}"#),
            |c| c.poll_sign_in(&tok()).map(drop)
        ),
        CallError::BadResponse
    );
    assert_eq!(
        bad(
            answer(200, r#"{"status":"pending","poll_interval_ms":2000}"#),
            |c| c.poll_sign_in(&tok()).map(drop)
        ),
        CallError::BadResponse
    );
    assert_eq!(
        bad(
            answer(
                200,
                r#"{"status":"complete","account_id":"a","expires_at":"x","created":true}"#
            ),
            |c| c.poll_sign_in(&tok()).map(drop)
        ),
        CallError::BadResponse
    );
}

#[test]
fn only_primary_and_partner_reach_the_caller() {
    for (word, role) in [("primary", Role::Primary), ("partner", Role::Partner)] {
        let body = format!(
            r#"{{"account_id":"a","household":{{"household_id":"{PLATFORM_HOUSEHOLD}","role":"{word}"}}}}"#
        );
        assert_eq!(
            one(answer(200, &body))
                .account(&tok())
                .unwrap()
                .household
                .unwrap()
                .role,
            role
        );
    }
    for word in ["viewer", "owner", "admin", "read_only", "Primary", ""] {
        let body = format!(
            r#"{{"account_id":"a","household":{{"household_id":"{PLATFORM_HOUSEHOLD}","role":"{word}"}}}}"#
        );
        assert_eq!(
            one(answer(200, &body)).account(&tok()).unwrap_err(),
            CallError::BadResponse,
            "{word:?}"
        );
    }
}

#[test]
fn secrets_in_answers_print_as_nothing() {
    let fake = Capturing::new(happy_script());
    let client = PlatformClient::with_transport(&fake);
    let begin = client.begin_sign_in("ada@example.test").unwrap();
    let shown = format!("{begin:?}");
    assert!(
        !shown.contains(POLL_TOKEN) && !shown.contains(CODE),
        "{shown}"
    );
    client.poll_sign_in(&begin.poll_token).unwrap();
    client.poll_sign_in(&begin.poll_token).unwrap();
    let done = client.poll_sign_in(&begin.poll_token).unwrap();
    let shown = format!("{done:?}");
    assert!(!shown.contains(SESSION), "{shown}");
}

#[test]
fn a_404_keeps_the_services_code_so_no_vault_yet_is_not_a_missing_membership() {
    let devices = |code: &str| {
        let body = format!(r#"{{"error":{{"code":"{code}","message":"m"}}}}"#);
        one(answer(404, &body))
            .devices(&tok(), &household())
            .unwrap_err()
    };
    assert_eq!(
        devices("VaultNotBound"),
        CallError::NotFound {
            code: "VaultNotBound".into()
        }
    );
    assert_eq!(
        devices("NotFound"),
        CallError::NotFound {
            code: "NotFound".into()
        }
    );
    assert_ne!(devices("VaultNotBound"), devices("NotFound"));
    // An unreadable or hostile body still classifies as a 404, with no code to trust.
    assert_eq!(
        one(answer(404, "not json")).account(&tok()).unwrap_err(),
        CallError::NotFound {
            code: "Unknown".into()
        }
    );
}

#[test]
fn the_local_id_check_catches_serde_jsons_encoding_of_an_id() {
    // A [u8; 16] serialized by serde_json is the decimal array the 04c review named.
    let leaked = Recorded {
        method: Method::Post,
        url: format!("{PINNED_BASE}/v1/auth/poll"),
        authorization: None,
        body: Some(serde_json::to_vec(&LOCAL_IDS[0]).unwrap()),
    };
    assert!(
        std::panic::catch_unwind(|| assert_no_local_id(std::slice::from_ref(&leaked))).is_err()
    );
    let vec_form = Recorded {
        body: Some(serde_json::to_vec(&LOCAL_IDS[2].to_vec()).unwrap()),
        ..leaked.clone()
    };
    assert!(
        std::panic::catch_unwind(|| assert_no_local_id(std::slice::from_ref(&vec_form))).is_err()
    );
}

#[test]
fn a_device_is_revoked_by_either_mark_and_sign_out_wants_exactly_204() {
    let device = |version: &str, at: &str| {
        let body = format!(
            r#"{{"device_limit":5,"devices":[{{"device_id":"d","device_key_fingerprint":"f","added_at_version":1,"revoked_at_version":{version},"enrolled_at":"2026-11-01T00:00:00.000Z","revoked_at":{at}}}]}}"#
        );
        one(answer(200, &body))
            .devices(&tok(), &household())
            .unwrap()
            .devices
            .remove(0)
    };
    assert!(device("3", "null").is_revoked());
    assert!(device("null", r#""2026-11-20T00:00:00.000Z""#).is_revoked());
    assert!(!device("null", "null").is_revoked());
    for status in [200, 201, 202, 205, 299] {
        assert_eq!(
            one(answer(status, "")).sign_out(&tok()).unwrap_err(),
            CallError::Refused {
                status,
                code: "Unknown".into()
            },
            "{status}"
        );
    }
    assert!(one(answer(204, "")).sign_out(&tok()).is_ok());
}
