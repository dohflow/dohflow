//! AC12 E1: measure draws by the real Sync client, not a limit in the fake transport.
use std::cell::{Cell, RefCell};
use std::io::{self, Read};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use sync_client::{
    ClientError, Credential, ErrorCode, LogEntry, Method, OutboundEnvelope, Request, Response,
    SyncClient, Transport, TransportError, DEFAULT_RESPONSE_BYTES, MAX_ENVELOPE_CONTAINER_BYTES,
    PAGE_RESPONSE_BYTES,
};
use sync_core::envelope::ArtifactManifest;
use sync_core::header::{
    encode_container, BindingCommitment, ClearHeader, Fingerprint, IdempotencyKeyTag,
    MetadataCommitment, NonceDomain, ObjectKind,
};

const L: usize = 22_720_218;
const VAULT: [u8; 16] = [0x11; 16];
const VAULT_PATH: &str = "/vaults/11111111-1111-1111-1111-111111111111/envelopes";
const TOKEN: &str = "synthetic-bearer-sentinel";
const MESSAGE: &str = "synthetic-served-sentinel";
const SUFFIX: &str = "synthetic-unread-sentinel";

#[derive(Clone, Copy)]
enum Route {
    Pull,
    Push,
}
impl Route {
    fn status(self) -> u16 {
        match self {
            Self::Pull => 200,
            Self::Push => 409,
        }
    }
}

// Raw offsets come from the fixture builder, not the scanner. The optional \u0041
// is the first symbol, so it adds five bytes of spelling, not five slots.
struct Span {
    q: usize,
    end: usize,
    escaped: bool,
}

#[derive(Default)]
struct Fixture {
    bytes: Vec<u8>,
    spans: Vec<Span>,
    splits: Vec<usize>,
}
impl Fixture {
    fn text(&mut self, text: &str) {
        self.bytes.extend_from_slice(text.as_bytes());
    }

    fn repeat(&mut self, byte: u8, n: usize) {
        self.bytes.resize(self.bytes.len() + n, byte);
    }

    fn splits_at(&mut self, offset: usize, width: usize) {
        self.splits.extend(offset..=offset + width);
    }

    fn entry(&mut self, seq: u64, value: Value, escaped: bool, decoy: bool) {
        self.text("{");
        if decoy {
            self.text(r#""extra":{"envelope":""#);
            self.repeat(b'A', L + 1);
            self.text(r#""},"#);
        }
        if escaped {
            let start = self.bytes.len();
            self.text(r#""\u0065nvelope":""#);
            self.splits_at(start + 1, 6);
        } else {
            self.text(&format!(r#""type":"envelope","seq":"{seq}","envelope":""#));
        }
        let q = self.bytes.len();
        let escaped_symbol = escaped && (seq == 42 || matches!(value, Value::Large(n) if n > L));
        match value {
            Value::Invalid => self.text("not base64!"),
            Value::Small => self.text(&URL_SAFE_NO_PAD.encode(seq.to_be_bytes())),
            Value::Large(n) => {
                if escaped_symbol {
                    self.text(r"\u0041");
                    self.splits_at(q, 6);
                } else {
                    self.repeat(if seq == 42 || n > L { b'A' } else { b'B' }, 1);
                }
                self.repeat(b'A', n.min(L) - 1);
                if n > L {
                    if escaped {
                        let x = self.bytes.len();
                        self.text(r"\u0041");
                        self.splits_at(x, 6);
                    } else {
                        self.repeat(b'A', n - L);
                    }
                }
            }
        }
        let value_escaped = escaped_symbol && matches!(value, Value::Large(_));
        let end = if matches!(value, Value::Large(n) if n >= L) {
            q + L + 5 * usize::from(value_escaped)
        } else {
            self.bytes.len()
        };
        self.spans.push(Span {
            q,
            end,
            escaped: value_escaped,
        });
        self.splits_at(end, 1);
        self.text("\"");
        if escaped {
            self.text(&format!(r#", "type":"envelope","seq":"{seq}""#));
        }
        self.text(r#","artifact_manifest":[]}"#);
    }
}

#[derive(Clone, Copy)]
enum Value {
    Invalid,
    Small,
    Large(usize),
}

#[derive(Clone, Copy)]
enum Decoy {
    None,
    Value,
    Key,
    Pull,
    Push,
    Entry,
}

fn page(
    route: Route,
    values: &[Value],
    escaped: bool,
    decoy: Decoy,
    suffix: usize,
    code: &str,
) -> Fixture {
    let mut f = Fixture::default();
    f.text("{");
    match decoy {
        Decoy::Value => {
            f.text(r#""zz":""#);
            f.repeat(b'A', L + 1);
            f.text(r#"","#);
        }
        Decoy::Key => {
            f.text("\"");
            f.repeat(b'k', L + 1);
            f.text(r#"":null,"#);
        }
        Decoy::Pull | Decoy::Push => {
            if matches!(decoy, Decoy::Pull) {
                f.text(r#""extra":{"entries":[{"envelope":""#);
            } else {
                f.text(r#""extra":{"error":{"details":{"entries":[{"envelope":""#);
            }
            f.repeat(b'A', L + 1);
            if matches!(decoy, Decoy::Pull) {
                f.text(r#""}]},"#);
            } else {
                f.text(r#""}]} }},"#);
            }
        }
        Decoy::None | Decoy::Entry => {}
    }
    if matches!(route, Route::Push) {
        if escaped {
            let start = f.bytes.len();
            f.text(r#""\u0065rror":{"d\u0065tails":{"#);
            f.splits_at(start + 1, 6);
            f.splits_at(start + 16, 8);
        } else {
            f.text(&format!(
                r#""error":{{"code":"{code}","message":"{MESSAGE}","details":{{"#
            ));
        }
    }
    let head = 41 + values.len();
    let meta = format!(r#""head_seq":"{head}","floor_seq":"0","has_more":false"#);
    if escaped {
        let start = f.bytes.len();
        f.text(r#""\u0065ntries":["#);
        f.splits_at(start + 1, 6);
    } else {
        f.text(&meta);
        f.text(r#","entries":["#);
    }
    for (i, &value) in values.iter().enumerate() {
        if i != 0 {
            f.text(",");
        }
        f.entry(
            42 + i as u64,
            value,
            escaped,
            i == 0 && matches!(decoy, Decoy::Entry),
        );
    }
    f.text("]");
    if escaped {
        f.text(",");
        f.text(&meta);
    }
    if matches!(route, Route::Push) {
        f.text(r#", "accepted":[],"snapshot_required":false}"#);
        if escaped {
            f.text(&format!(r#", "code":"{code}","message":"{MESSAGE}""#));
        }
        f.text("}");
    }
    if suffix != 0 {
        f.text(r#","zz":""#);
        f.repeat(b'z', suffix);
        f.text("\"");
    }
    f.text("}");
    f.splits.sort_unstable();
    f
}

#[derive(Clone, Copy)]
struct Call {
    start: usize,
    asked: usize,
    got: usize,
}

struct Probe {
    route: Route,
    status: u16,
    fixture: Fixture,
    step: usize,
    split: bool,
    stop: Option<usize>,
    fault: Option<usize>,
    calls: RefCell<Vec<Call>>,
    requests: Cell<usize>,
    dropped_at: Cell<Option<usize>>,
    error_seen: Cell<bool>,
    expected_push: Option<[Vec<u8>; 2]>,
}

impl Probe {
    fn new(route: Route, fixture: Fixture, step: usize, split: bool) -> Self {
        Self {
            route,
            status: route.status(),
            fixture,
            step,
            split,
            stop: None,
            fault: None,
            calls: RefCell::default(),
            requests: Cell::default(),
            dropped_at: Cell::default(),
            error_seen: Cell::default(),
            expected_push: matches!(route, Route::Push)
                .then(|| [container(0xa1, &[]), container(0xa2, &[[0xcd; 32]])]),
        }
    }

    fn run(&self) -> Result<Vec<LogEntry>, ClientError> {
        let client = SyncClient::new(self);
        let credential = Credential::new(TOKEN.to_owned());
        match &self.expected_push {
            None => client.pull(&credential, &VAULT, 41).map(|p| {
                assert_eq!((p.head_seq, p.floor_seq, p.has_more), (43, 0, false));
                p.entries
            }),
            Some([a, b]) => match client.push(
                &credential,
                &VAULT,
                41,
                &[
                    OutboundEnvelope {
                        container: a,
                        artifact_manifest: &[],
                    },
                    OutboundEnvelope {
                        container: b,
                        artifact_manifest: &[[0xcd; 32]],
                    },
                ],
            ) {
                Err(ClientError::HeadMismatch(m))
                    if self.stop.is_none() && self.fault.is_none() =>
                {
                    assert_eq!(
                        (m.head_seq, m.floor_seq, m.has_more, m.snapshot_required),
                        (43, 0, false, false)
                    );
                    assert!(m.accepted.is_empty());
                    Ok(m.entries)
                }
                Err(error) => Err(error),
                Ok(_) => panic!("unexpected accepted push"),
            },
        }
    }

    fn verify_draws(&self, cap: usize, end: usize, eof: bool, probe: bool) {
        assert_eq!(self.requests.get(), 1);
        assert_eq!(self.dropped_at.get(), Some(end));
        let calls = self.calls.borrow();
        let mut start = 0;
        let mut eof_count = 0;
        for call in &*calls {
            assert_eq!(call.start, start);
            let slots = self
                .fixture
                .spans
                .iter()
                .find(|s| (s.q..=s.end).contains(&start))
                .map_or(L, |s| {
                    let raw = start - s.q;
                    let complete = if s.escaped {
                        raw.saturating_sub(5)
                    } else {
                        raw
                    };
                    (L - complete).max(1)
                });
            assert!(call.asked <= 65_536.min(cap + 1 - start).min(slots));
            assert!(call.asked > 0 && call.got <= call.asked);
            eof_count += usize::from(call.got == 0);
            start += call.got;
        }
        assert_eq!(start, end);
        assert_eq!(eof_count, usize::from(eof));
        if probe {
            let last = calls.last().expect("probe draw");
            assert_eq!((last.start, last.asked, last.got), (end - 1, 1, 1));
        }
    }
}

struct Counting<'a> {
    fake: &'a Probe,
    pos: usize,
}
impl Read for Counting<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let f = self.fake;
        assert!(!out.is_empty());
        assert!(
            f.stop.is_none_or(|stop| self.pos < stop),
            "read after decision"
        );
        if f.fault == Some(self.pos) {
            assert!(!f.error_seen.replace(true), "read after I/O failure");
            return Err(io::Error::other(MESSAGE));
        }
        let mut n = out.len().min(f.step).min(f.fixture.bytes.len() - self.pos);
        if let Some(fault) = f.fault {
            n = n.min(fault - self.pos);
        }
        if f.split {
            if let Some(next) = f.fixture.splits.iter().find(|&&x| x > self.pos) {
                n = n.min(next - self.pos);
            }
        }
        out[..n].copy_from_slice(&f.fixture.bytes[self.pos..self.pos + n]);
        f.calls.borrow_mut().push(Call {
            start: self.pos,
            asked: out.len(),
            got: n,
        });
        self.pos += n;
        Ok(n)
    }
}
impl Drop for Counting<'_> {
    fn drop(&mut self) {
        self.fake.dropped_at.set(Some(self.pos));
    }
}
impl Transport for Probe {
    fn send(&self, request: &Request<'_>) -> Result<Response<'_>, TransportError> {
        assert_eq!(
            self.requests.replace(1),
            0,
            "unexpected resend or mutation request"
        );
        assert!(request.bearer == Some(TOKEN));
        assert!(request.headers == [("DohFlow-Protocol", "1")]);
        match self.route {
            Route::Pull => {
                assert!(request.method == Method::Get);
                assert!(request.path == format!("{VAULT_PATH}?after_seq=41"));
                assert!(request.body.is_none());
            }
            Route::Push => {
                assert!(request.method == Method::Post && request.path == VAULT_PATH);
                let Ok(json) =
                    serde_json::from_slice::<serde_json::Value>(request.body.expect("push body"))
                else {
                    panic!("invalid request JSON");
                };
                let [a, b] = self.expected_push.as_ref().expect("expected push fixture");
                assert!(
                    json == serde_json::json!({ "base_seq": "41", "envelopes": [
                        {"envelope": URL_SAFE_NO_PAD.encode(a), "artifact_manifest": []},
                        {"envelope": URL_SAFE_NO_PAD.encode(b), "artifact_manifest": ["cd".repeat(32)]}
                    ]})
                );
            }
        }
        let response = Response {
            status: self.status,
            retry_after: Some(17),
            body: Box::new(Counting { fake: self, pos: 0 }),
        };
        redacted(&format!("{request:?} {response:?}"));
        assert!(self.calls.borrow().is_empty());
        Ok(response)
    }
}

// Same outbound header/manifest fixture as wire.rs's push_two. Inbound data is wire-valid
// synthetic text only, never used as an outbound container or treated as authenticated.
fn container(command: u8, ids: &[[u8; 32]]) -> Vec<u8> {
    let committed =
        (!ids.is_empty()).then(|| ArtifactManifest::new(ids.to_vec()).unwrap().commitment());
    let header = ClearHeader {
        vault_id: VAULT,
        key_epoch: 1,
        object: ObjectKind::Envelope {
            idempotency_key_tag: IdempotencyKeyTag::from_derived([command; 32]),
            immutable_metadata_commitment: MetadataCommitment::from_derived([2; 32]),
            artifact_manifest_commitment: committed,
            artifact_binding_commitment: committed
                .map(|_| BindingCommitment::from_derived([6; 32])),
        },
        object_id: [command; 16],
        device_id: [3; 16],
        device_key_fingerprint: Fingerprint::from_derived([4; 32]),
        nonce_domain: NonceDomain::from_derived([5; 4]),
        invocation_counter: u64::from(command),
        base_seq: 41,
        payload_schema_version: 1,
        engine_version: "1".to_owned(),
        schema_version: 1,
    };
    encode_container(&header, &[command; 32]).unwrap()
}

fn redacted(text: &str) {
    for sentinel in [TOKEN, MESSAGE, SUFFIX, VAULT_PATH, "/vaults/"] {
        assert!(!text.contains(sentinel), "sensitive diagnostic");
    }
}

const STEPS: [(usize, bool); 3] = [(usize::MAX, false), (4_099, false), (usize::MAX, true)];

fn pair(f: &Probe, first: usize, second: usize) {
    let Ok(entries) = f.run() else {
        panic!("expected a complete pair")
    };
    let [LogEntry::Envelope {
        seq: 42,
        container: a,
        artifact_manifest: ma,
    }, LogEntry::Envelope {
        seq: 43,
        container: b,
        artifact_manifest: mb,
    }] = &entries[..]
    else {
        panic!("expected two in-order envelopes");
    };
    assert!(ma.is_empty() && mb.is_empty() && a != b);
    assert_eq!((a.len(), b.len()), (first, second));
    if first == 8 {
        assert!(a.as_slice() == 42_u64.to_be_bytes().as_slice());
    } else {
        assert!(a.iter().all(|&byte| byte == 0));
    }
    if second == 8 {
        assert!(b.as_slice() == 43_u64.to_be_bytes().as_slice());
    } else {
        assert_eq!(b[0], 4);
        assert!(b[1..].iter().all(|&byte| byte == 0));
    }
    f.verify_draws(
        PAGE_RESPONSE_BYTES as usize,
        f.fixture.bytes.len(),
        true,
        false,
    );
}

fn excess(f: &mut Probe, index: usize) {
    let x = f.fixture.spans[index].end;
    f.stop = Some(x + 1);
    assert!(f.fixture.bytes.len() > x + 1);
    let Err(error) = f.run() else {
        panic!("expected limit refusal")
    };
    assert!(
        matches!(error, ClientError::BadResponse { status, retry_after: Some(17) } if status == f.status)
    );
    assert!(!error.retry_unchanged());
    redacted(&format!("{error:?} {error}"));
    f.verify_draws(PAGE_RESPONSE_BYTES as usize, x + 1, false, true);
}

#[test]
fn et1_to_et3_small_and_maximum_pairs_with_equivalent_json_spellings() {
    for route in [Route::Pull, Route::Push] {
        for (step, split) in STEPS {
            for (first, second, lengths) in [
                (Value::Small, Value::Small, (8, 8)),
                (
                    Value::Large(L),
                    Value::Small,
                    (MAX_ENVELOPE_CONTAINER_BYTES, 8),
                ),
                (
                    Value::Large(L),
                    Value::Large(L),
                    (MAX_ENVELOPE_CONTAINER_BYTES, MAX_ENVELOPE_CONTAINER_BYTES),
                ),
            ] {
                for escaped in [false, true] {
                    let f = Probe::new(
                        route,
                        page(
                            route,
                            &[first, second],
                            escaped,
                            Decoy::None,
                            0,
                            "HeadMismatch",
                        ),
                        step,
                        split,
                    );
                    pair(&f, lengths.0, lengths.1);
                }
            }
        }
    }
}

#[test]
fn et4_to_et6_first_and_later_excess_stop_on_exactly_one_probe() {
    for route in [Route::Pull, Route::Push] {
        for (step, split) in STEPS {
            for escaped in [false, true] {
                for prior in [false, true] {
                    let large = Value::Large(L + 1);
                    let values = if prior {
                        vec![Value::Small, large]
                    } else {
                        vec![large]
                    };
                    let mut f = Probe::new(
                        route,
                        page(
                            route,
                            &values,
                            escaped,
                            Decoy::None,
                            1 << 20,
                            "HeadMismatch",
                        ),
                        step,
                        split,
                    );
                    excess(&mut f, usize::from(prior));
                }
            }
            let body = page(
                route,
                &[Value::Large(30 << 20)],
                false,
                Decoy::None,
                16 << 20,
                "HeadMismatch",
            );
            if matches!(route, Route::Pull) {
                assert_eq!(body.spans[0].q, 103);
                assert_eq!(body.spans[0].end + 1, 22_720_322);
                assert_eq!(body.bytes.len() - (body.spans[0].end + 1), 25_514_312);
            }
            excess(&mut Probe::new(route, body, step, split), 0);
        }
    }
}

fn protocol_fork(code_first: bool, oversized: bool) -> Fixture {
    let mut body = Fixture::default();
    body.text(r#"{"error":{"#);
    let code = r#""code":"ProtocolFork","message":"human text""#;
    if code_first {
        body.text(code);
        body.text(",");
    }
    body.text(r#""details":{"index":1,"command_id":"a2a2a2a2-a2a2-a2a2-a2a2-a2a2a2a2a2a2","accepted_seq":"40","entries":[{"envelope":""#);
    if oversized {
        let q = body.bytes.len();
        body.repeat(b'A', L);
        let end = body.bytes.len();
        body.text(r"\u0041");
        body.splits_at(end, 6);
        body.spans.push(Span {
            q,
            end,
            escaped: false,
        });
    } else {
        body.text("not base64!");
    }
    body.text(r#""}]}"#);
    if !code_first {
        body.text(",");
        body.text(code);
    }
    body.text("}}");
    body
}

#[test]
fn push_409_ignores_in_budget_fork_extensions_but_probes_excess() {
    for code_first in [false, true] {
        let f = Probe::new(Route::Push, protocol_fork(code_first, false), 4_099, false);
        let Err(ClientError::Service(error)) = f.run() else {
            panic!("expected a typed fork refusal");
        };
        assert_eq!(error.code, ErrorCode::ProtocolFork);
        let named = error.envelope.expect("named refusal");
        assert_eq!(named.index, 1);
        assert!(named.command_id == Some([0xa2; 16]));
        assert_eq!(named.accepted_seq, Some(40));
        f.verify_draws(
            PAGE_RESPONSE_BYTES as usize,
            f.fixture.bytes.len(),
            true,
            false,
        );

        // Code order never changes the probe at an oversized candidate's backslash.
        let mut f = Probe::new(Route::Push, protocol_fork(code_first, true), 4_099, true);
        excess(&mut f, 0);
    }
}

#[test]
fn push_409_rejects_invalid_real_head_mismatch_envelope_after_eof() {
    for escaped in [false, true] {
        let body = page(
            Route::Push,
            &[Value::Invalid, Value::Small],
            escaped,
            Decoy::None,
            0,
            "HeadMismatch",
        );
        let f = Probe::new(Route::Push, body, 4_099, true);
        assert!(matches!(
            f.run(),
            Err(ClientError::BadResponse {
                status: 409,
                retry_after: Some(17)
            })
        ));
        f.verify_draws(
            PAGE_RESPONSE_BYTES as usize,
            f.fixture.bytes.len(),
            true,
            false,
        );
    }
}

#[test]
fn et7_ignores_oversized_extensions_without_losing_the_real_path() {
    for route in [Route::Pull, Route::Push] {
        for decoy in [
            Decoy::Value,
            Decoy::Key,
            Decoy::Pull,
            Decoy::Push,
            Decoy::Entry,
        ] {
            for (step, split) in STEPS {
                let small = page(
                    route,
                    &[Value::Small, Value::Small],
                    true,
                    decoy,
                    0,
                    "HeadMismatch",
                );
                pair(&Probe::new(route, small, step, split), 8, 8);
            }
        }
        let body = page(
            route,
            &[Value::Large(L + 1)],
            true,
            Decoy::Pull,
            1 << 20,
            "HeadMismatch",
        );
        assert!(body.bytes.len() < PAGE_RESPONSE_BYTES as usize);
        excess(&mut Probe::new(route, body, 4_099, true), 0);
    }
}

#[test]
fn et8_whole_body_caps_and_non_mismatch_secondary_cap() {
    for (route, status, cap) in [
        (Route::Pull, 200, PAGE_RESPONSE_BYTES),
        (Route::Push, 409, PAGE_RESPONSE_BYTES),
        (Route::Pull, 410, DEFAULT_RESPONSE_BYTES),
        (Route::Push, 200, DEFAULT_RESPONSE_BYTES),
    ] {
        for (step, split) in STEPS {
            let cap = cap as usize;
            let mut body = Fixture::default();
            body.repeat(b' ', cap + 1);
            let mut f = Probe::new(route, body, step, split);
            f.status = status;
            f.stop = Some(cap + 1);
            assert!(matches!(f.run(), Err(ClientError::ResponseTooLarge)));
            f.verify_draws(cap, cap + 1, false, false);
        }
    }
    let mut body = protocol_fork(false, false);
    body.repeat(b' ', DEFAULT_RESPONSE_BYTES as usize);
    let f = Probe::new(Route::Push, body, 4_099, false);
    assert!(matches!(f.run(), Err(ClientError::ResponseTooLarge)));
    f.verify_draws(
        PAGE_RESPONSE_BYTES as usize,
        f.fixture.bytes.len(),
        true,
        false,
    );
}

#[test]
fn et9_to_et10_failures_and_debug_are_payload_free() {
    for route in [Route::Pull, Route::Push] {
        let body = page(
            route,
            &[Value::Small, Value::Small],
            false,
            Decoy::None,
            0,
            "HeadMismatch",
        );
        let mut f = Probe::new(route, body, 4_099, false);
        f.fault = Some(100);
        let Err(error) = f.run() else {
            panic!("expected read failure")
        };
        assert!(matches!(error, ClientError::LostAnswer) && error.retry_unchanged());
        assert!(f.error_seen.get());
        redacted(&format!("{error:?} {error}"));
        f.verify_draws(PAGE_RESPONSE_BYTES as usize, 100, false, false);

        let mut body = page(
            route,
            &[Value::Large(L + 1)],
            true,
            Decoy::None,
            0,
            "HeadMismatch",
        );
        let prefix = format!(r#"{{"message":"{MESSAGE}","#);
        let shift = prefix.len() - 1;
        body.bytes.splice(..1, prefix.bytes());
        for span in &mut body.spans {
            span.q += shift;
            span.end += shift;
        }
        body.bytes.pop();
        body.text(&format!(r#", "sentinel":"{SUFFIX}"}}"#));
        excess(&mut Probe::new(route, body, usize::MAX, false), 0);
    }
}

#[test]
fn et11_wire_decoder_retains_its_independent_decoded_length_limit() {
    for (n, escaped, accepted) in [(L, false, true), (L, true, true), (L + 1, false, false)] {
        let mut f = Fixture::default();
        f.entry(42, Value::Large(n), escaped, false);
        let answer = serde_json::from_slice::<LogEntry>(&f.bytes);
        if accepted {
            assert!(
                matches!(answer, Ok(LogEntry::Envelope { container, .. }) if container.len() == MAX_ENVELOPE_CONTAINER_BYTES)
            );
        } else {
            assert!(answer.is_err());
        }
    }
}
