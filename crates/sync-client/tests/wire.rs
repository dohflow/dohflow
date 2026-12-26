//! The five operations of slice 1 on a capturing fake transport: the exact bytes sent, and what
//! each answer becomes. Paths and shapes are those of
//! `docs/architecture/sync-service-protocol.md`.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::{self, Cursor, Read};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use sync_client::{
    ClientError, Credential, ErrorCode, InvalidRequest, LogEntry, Method, OutboundEnvelope,
    PushAccepted, Request, Response, SyncClient, Transport, TransportError, DEFAULT_RESPONSE_BYTES,
    MAX_ENVELOPE_CONTAINER_BYTES, MAX_MANIFEST_IDS, PAGE_RESPONSE_BYTES,
};
use sync_core::envelope::ArtifactManifest;
use sync_core::header::{
    encode_container, BindingCommitment, ClearHeader, Fingerprint, IdempotencyKeyTag,
    MetadataCommitment, NonceDomain, ObjectKind,
};

const PROTOCOL_JSON: &str = include_str!("../../../docs/architecture/sync-service-protocol.json");
const VAULT: [u8; 16] = [0x11; 16];
const VAULT_TEXT: &str = "11111111-1111-1111-1111-111111111111";
const TOKEN: &str = "credential-that-must-not-leak";

#[derive(Clone, PartialEq, Eq)]
struct Seen {
    method: Method,
    path: String,
    bearer: Option<String>,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
    /// The read cap for a 200, a 409 and a 500.
    caps: [u64; 3],
}

type Answer = Result<(u16, Option<u64>, Vec<u8>), TransportError>;

#[derive(Default)]
struct Fake {
    seen: RefCell<Vec<Seen>>,
    answers: RefCell<VecDeque<Answer>>,
}

impl Fake {
    fn answering(status: u16, body: &str) -> Self {
        let fake = Self::default();
        fake.push(status, body);
        fake
    }

    fn push(&self, status: u16, body: &str) {
        self.answers
            .borrow_mut()
            .push_back(Ok((status, None, body.as_bytes().to_vec())));
    }

    fn only(&self) -> Seen {
        let seen = self.seen.borrow();
        assert_eq!(seen.len(), 1);
        seen[0].clone()
    }
}

impl Transport for Fake {
    fn send(&self, request: &Request<'_>) -> Result<Response<'_>, TransportError> {
        self.seen.borrow_mut().push(Seen {
            method: request.method,
            path: request.path.to_owned(),
            bearer: request.bearer.map(str::to_owned),
            headers: request
                .headers
                .iter()
                .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
                .collect(),
            body: request.body.map(<[u8]>::to_vec),
            caps: [200, 409, 500].map(request.response_cap),
        });
        let answer = self.answers.borrow_mut().pop_front().expect("an answer");
        answer.map(|(status, retry_after, body)| Response {
            status,
            retry_after,
            body: Box::new(Cursor::new(body)),
        })
    }
}

fn credential() -> Credential {
    Credential::new(TOKEN.to_owned())
}

fn protocol_header() -> Vec<(String, String)> {
    vec![("DohFlow-Protocol".to_owned(), "1".to_owned())]
}

fn hex(byte: u8) -> String {
    format!("{byte:02x}").repeat(32)
}

fn uuid(byte: u8) -> String {
    let pair = format!("{byte:02x}");
    format!(
        "{}-{}-{}-{}-{}",
        pair.repeat(4),
        pair.repeat(2),
        pair.repeat(2),
        pair.repeat(2),
        pair.repeat(6)
    )
}

/// An envelope whose header commits to `manifest`, as section 4.6 requires of its sidecar.
fn container(command: u8, base_seq: u64, manifest: &[[u8; 32]]) -> Vec<u8> {
    sealed(command, command, 1, base_seq, manifest)
}

/// As [`container`], with the idempotency key tag and the key epoch chosen apart.
fn sealed(command: u8, tag: u8, key_epoch: u64, base_seq: u64, manifest: &[[u8; 32]]) -> Vec<u8> {
    let committed = (!manifest.is_empty()).then(|| {
        ArtifactManifest::new(manifest.to_vec())
            .unwrap()
            .commitment()
    });
    let header = ClearHeader {
        vault_id: VAULT,
        key_epoch,
        object: ObjectKind::Envelope {
            idempotency_key_tag: IdempotencyKeyTag::from_derived([tag; 32]),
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
        base_seq,
        payload_schema_version: 1,
        engine_version: "1".to_owned(),
        schema_version: 1,
    };
    encode_container(&header, &[command; 32]).unwrap()
}

fn envelope_entry(seq: u64) -> String {
    format!(
        r#"{{"type":"envelope","seq":"{seq}","envelope":"{}","artifact_manifest":[]}}"#,
        URL_SAFE_NO_PAD.encode(seq.to_be_bytes())
    )
}

fn page(head: u64, has_more: bool, entries: &[String]) -> String {
    format!(
        r#"{{"head_seq":"{head}","floor_seq":"0","has_more":{has_more},"entries":[{}]}}"#,
        entries.join(",")
    )
}

fn failure(code: &str, details: &str) -> String {
    format!(r#"{{"error":{{"code":"{code}","message":"human text","details":{details}}}}}"#)
}

fn push_two(fake: &impl Transport) -> Result<PushAccepted, ClientError> {
    push_with_second_manifest(fake, &[[0xcd; 32]])
}

fn push_with_second_manifest(
    fake: &impl Transport,
    manifest: &[[u8; 32]],
) -> Result<PushAccepted, ClientError> {
    let first = container(0xa1, 41, &[]);
    let second = container(0xa2, 41, manifest);
    SyncClient::new(fake).push(
        &credential(),
        &VAULT,
        41,
        &[
            OutboundEnvelope {
                container: &first,
                artifact_manifest: &[],
            },
            OutboundEnvelope {
                container: &second,
                artifact_manifest: manifest,
            },
        ],
    )
}

fn accepted_two() -> String {
    format!(
        r#"{{"head_seq":"43","results":[{{"command_id":"{}","seq":"42","result_ref":null,"duplicate":false}},{{"command_id":"{}","seq":"43","result_ref":"{}","duplicate":false}}]}}"#,
        uuid(0xa1),
        uuid(0xa2),
        URL_SAFE_NO_PAD.encode(b"ref")
    )
}

#[test]
fn push_sends_the_exact_request_and_returns_two_records_in_order() {
    let fake = Fake::answering(200, &accepted_two());
    let accepted = push_two(&fake).unwrap();

    let body = format!(
        r#"{{"base_seq":"41","envelopes":[{{"envelope":"{}","artifact_manifest":[]}},{{"envelope":"{}","artifact_manifest":["{}"]}}]}}"#,
        URL_SAFE_NO_PAD.encode(container(0xa1, 41, &[])),
        URL_SAFE_NO_PAD.encode(container(0xa2, 41, &[[0xcd; 32]])),
        hex(0xcd)
    );
    let seen = fake.only();
    assert_eq!(seen.method, Method::Post);
    assert_eq!(seen.path, format!("/vaults/{VAULT_TEXT}/envelopes"));
    assert_eq!(seen.bearer.as_deref(), Some(TOKEN));
    assert_eq!(seen.headers, protocol_header());
    assert_eq!(seen.body.unwrap(), body.into_bytes());
    // Only a 409 (a head mismatch) may carry a page.
    assert_eq!(
        seen.caps,
        [
            DEFAULT_RESPONSE_BYTES,
            PAGE_RESPONSE_BYTES,
            DEFAULT_RESPONSE_BYTES
        ]
    );

    assert_eq!(accepted.head_seq, 43);
    assert_eq!(accepted.results.len(), 2);
    assert_eq!(accepted.results[0].command_id, [0xa1; 16]);
    assert_eq!(accepted.results[0].seq, 42);
    assert_eq!(accepted.results[0].result_ref, None);
    assert_eq!(accepted.results[1].seq, 43);
    assert_eq!(accepted.results[1].result_ref.as_deref(), Some(&b"ref"[..]));
}

#[test]
fn a_stale_push_is_a_head_mismatch_carrying_the_head() {
    let details = format!(
        r#"{{"head_seq":"43","floor_seq":"0","accepted":[],"entries":[{},{}],"has_more":false,"snapshot_required":false}}"#,
        envelope_entry(42),
        envelope_entry(43)
    );
    let fake = Fake::answering(409, &failure("HeadMismatch", &details));
    let Err(ClientError::HeadMismatch(mismatch)) = push_two(&fake) else {
        panic!("expected a head mismatch");
    };
    assert_eq!(mismatch.head_seq, 43);
    assert_eq!(mismatch.entries.len(), 2);
    assert!(!mismatch.snapshot_required);
}

#[test]
fn a_tail_that_is_gone_requires_a_snapshot() {
    let details = r#"{"head_seq":"90","floor_seq":"50","accepted":[],"entries":[],"has_more":false,"snapshot_required":true}"#;
    let fake = Fake::answering(409, &failure("HeadMismatch", details));
    let Err(ClientError::HeadMismatch(mismatch)) = push_two(&fake) else {
        panic!("expected a head mismatch");
    };
    assert!(mismatch.snapshot_required);
    assert!(mismatch.entries.is_empty());
}

#[test]
fn a_lost_answer_is_typed_and_the_resend_is_the_same_bytes() {
    let fake = Fake::default();
    fake.answers
        .borrow_mut()
        .push_back(Err(TransportError::NoAnswer));
    fake.push(200, &accepted_two());

    let lost = push_two(&fake).unwrap_err();
    assert_eq!(lost, ClientError::LostAnswer);
    assert!(lost.retry_unchanged());
    push_two(&fake).unwrap();

    let seen = fake.seen.borrow();
    assert!(seen[0] == seen[1]);
}

#[test]
fn an_envelope_the_server_would_refuse_is_never_sent() {
    let fake = Fake::default();
    let client = SyncClient::new(&fake);
    let stale = container(0xa1, 40, &[]);
    let huge = vec![0_u8; MAX_ENVELOPE_CONTAINER_BYTES + 1];
    let good = container(0xa1, 41, &[]);
    let unsorted = [[2; 32], [1; 32]];
    for (envelope, manifest, expected) in [
        (&stale, &[][..], InvalidRequest::BaseSeqMismatch),
        (&huge, &[][..], InvalidRequest::EnvelopeTooLarge),
        (&good, &unsorted[..], InvalidRequest::Manifest),
    ] {
        let envelopes = [OutboundEnvelope {
            container: envelope,
            artifact_manifest: manifest,
        }];
        assert_eq!(
            client
                .push(&credential(), &VAULT, 41, &envelopes)
                .unwrap_err(),
            ClientError::InvalidRequest(expected)
        );
    }
    assert_eq!(
        client.push(&credential(), &VAULT, 41, &[]).unwrap_err(),
        ClientError::InvalidRequest(InvalidRequest::NoEnvelopes)
    );
    let other_vault = [OutboundEnvelope {
        container: &good,
        artifact_manifest: &[],
    }];
    assert_eq!(
        client
            .push(&credential(), &[0x22; 16], 41, &other_vault)
            .unwrap_err(),
        ClientError::InvalidRequest(InvalidRequest::Envelope)
    );
    assert!(fake.seen.borrow().is_empty());
}

#[test]
fn a_sidecar_that_the_header_does_not_commit_to_is_never_sent() {
    let fake = Fake::default();
    let named = [[0xcd; 32]];
    for (committed, sidecar) in [
        // The header has no commitment.
        (&[][..], &named[..]),
        // It commits to another list.
        (&[[0xce; 32]][..], &named[..]),
        // It commits to a list and the sidecar is empty.
        (&named[..], &[][..]),
    ] {
        let sealed = container(0xa1, 41, committed);
        let envelopes = [OutboundEnvelope {
            container: &sealed,
            artifact_manifest: sidecar,
        }];
        assert_eq!(
            SyncClient::new(&fake)
                .push(&credential(), &VAULT, 41, &envelopes)
                .unwrap_err(),
            ClientError::InvalidRequest(InvalidRequest::ManifestMismatch)
        );
    }
    assert!(fake.seen.borrow().is_empty());
}

#[test]
fn push_results_must_answer_what_was_sent() {
    for body in [
        accepted_two().replace(&uuid(0xa2), &uuid(0xa3)),
        accepted_two().replace(r#""seq":"43""#, r#""seq":"44""#),
        r#"{"head_seq":"43","results":[]}"#.to_owned(),
    ] {
        let fake = Fake::answering(200, &body);
        assert!(matches!(
            push_two(&fake),
            Err(ClientError::BadResponse { status: 200, .. })
        ));
    }
}

#[test]
fn retries_keep_distinct_original_positions_even_at_a_later_head() {
    let replay = accepted_two()
        .replace("false", "true")
        .replace("\"43\"", "\"49\"")
        .replacen("\"49\"", "\"53\"", 1);
    let answer = push_two(&Fake::answering(200, &replay)).unwrap();
    assert_eq!(answer.head_seq, 53);
    assert_eq!((answer.results[0].seq, answer.results[1].seq), (42, 49));
    assert!(answer.results.iter().all(|r| r.duplicate));
    for bad in [
        replay.replace("\"49\"", "\"42\""),
        replay.replace("\"49\"", "\"54\""),
        replay.replace("\"42\"", "\"0\""),
    ] {
        assert!(matches!(
            push_two(&Fake::answering(200, &bad)),
            Err(ClientError::BadResponse { .. })
        ));
    }
}

#[test]
fn a_batch_with_a_shared_identity_is_never_sent() {
    let fake = Fake::default();
    let first = sealed(0xa1, 0xa1, 1, 41, &[]);
    // The same bytes, the same command id with another tag, and the same tag under another id.
    for second in [
        first.clone(),
        sealed(0xa1, 0xa2, 1, 41, &[]),
        sealed(0xa2, 0xa1, 1, 41, &[]),
    ] {
        let envelopes = [&first, &second].map(|bytes| OutboundEnvelope {
            container: bytes,
            artifact_manifest: &[],
        });
        assert_eq!(
            SyncClient::new(&fake)
                .push(&credential(), &VAULT, 41, &envelopes)
                .unwrap_err(),
            ClientError::InvalidRequest(InvalidRequest::DuplicateIdentity)
        );
    }
    assert!(fake.seen.borrow().is_empty());
}

fn push_epochs(fake: &Fake, epochs: [u64; 2]) -> Result<PushAccepted, ClientError> {
    let first = sealed(0xa1, 0xa1, epochs[0], 41, &[]);
    let second = sealed(0xa2, 0xa2, epochs[1], 41, &[]);
    let envelopes = [&first, &second].map(|bytes| OutboundEnvelope {
        container: bytes,
        artifact_manifest: &[],
    });
    SyncClient::new(fake).push(&credential(), &VAULT, 41, &envelopes)
}

#[test]
fn a_200_spans_one_key_epoch() {
    let fresh = accepted_two();
    let replay = fresh.replace("false", "true");
    for body in [fresh, replay] {
        assert!(matches!(
            push_epochs(&Fake::answering(200, &body), [1, 2]),
            Err(ClientError::BadResponse { status: 200, .. })
        ));
    }
}

#[test]
fn an_old_epoch_retry_is_still_answered() {
    let replay = accepted_two().replace("false", "true").replacen(
        "\"head_seq\":\"43\"",
        "\"head_seq\":\"90\"",
        1,
    );
    let answer = push_epochs(&Fake::answering(200, &replay), [1, 1]).unwrap();
    assert_eq!(answer.head_seq, 90);
    assert!(answer.results.iter().all(|r| r.duplicate));
}

#[test]
fn only_200_is_a_success() {
    let info = r#"{"protocol_versions":[1],"suites":[1],"limits":{"max_artifact_bytes":"10","push_batch_max_envelopes":1,"pull_page_max_entries":1,"pull_page_max_bytes":"100","orphan_grace_seconds":1,"superseded_root_window_seconds":2}}"#;
    let status = serde_json::json!({"head_seq":"43","floor_seq":"40","key_epoch":"2","membership_head":hex(1),
        "membership_version":"1","epoch_head":hex(2),"latest_snapshot":{"snapshot_id":uuid(8),"base_seq":"41","key_epoch":"2"},
        "devices":[{"device_id":uuid(3),"device_key_fingerprint":hex(4),"last_ack_seq":"42","revoked":false}],
        "fork_count":0,"usage":{"ciphertext_bytes":"1"}})
    .to_string();
    for code in [200, 201] {
        let results = [
            SyncClient::new(&Fake::answering(code, info))
                .get_info()
                .map(drop),
            SyncClient::new(&Fake::answering(code, &status))
                .get_status(&credential(), &VAULT)
                .map(drop),
            push_two(&Fake::answering(code, &accepted_two())).map(drop),
            SyncClient::new(&Fake::answering(code, &page(41, false, &[])))
                .pull(&credential(), &VAULT, 41)
                .map(drop),
            SyncClient::new(&Fake::answering(code, r#"{"last_ack_seq":"41"}"#))
                .ack(&credential(), &VAULT, 41)
                .map(drop),
        ];
        for (operation, result) in results.into_iter().enumerate() {
            if code == 200 {
                assert_eq!(result, Ok(()), "{operation}");
            } else {
                assert!(
                    matches!(result, Err(ClientError::BadResponse { status: 201, .. })),
                    "{operation}"
                );
            }
        }
    }
}

#[test]
fn a_repeated_member_is_a_bad_response() {
    // Each repeats the same value, so only the repetition is wrong.
    let twice = |body: &str, member: &str| {
        let repeated = body.replacen(member, &format!("{member},{member}"), 1);
        assert_ne!(repeated, body);
        repeated
    };
    let body = twice(&page(41, false, &[]), r#""head_seq":"41""#);
    assert!(matches!(
        SyncClient::new(&Fake::answering(200, &body)).pull(&credential(), &VAULT, 41),
        Err(ClientError::BadResponse { status: 200, .. })
    ));
    let body = twice(&accepted_two(), r#""seq":"42""#);
    assert!(matches!(
        push_two(&Fake::answering(200, &body)),
        Err(ClientError::BadResponse { status: 200, .. })
    ));
    let body = twice(&failure("RateLimited", "{}"), r#""code":"RateLimited""#);
    assert!(matches!(
        SyncClient::new(&Fake::answering(429, &body)).ack(&credential(), &VAULT, 1),
        Err(ClientError::BadResponse { status: 429, .. })
    ));
}

#[test]
fn mismatch_rejects_conflicting_or_unrelated_acceptances() {
    let record = |id, seq| serde_json::json!({"command_id":uuid(id), "seq":format!("{seq}"), "result_ref":null});
    let first = record(0xa1, 42);
    // Keep one unknown command so a shared position is the only contradiction.
    let containers = [0xa1, 0xa2, 0xa3].map(|id| container(id, 41, &[]));
    let envelopes = containers.each_ref().map(|bytes| OutboundEnvelope {
        container: bytes,
        artifact_manifest: &[],
    });
    for (seq, valid) in [(42, false), (43, true)] {
        let details = serde_json::json!({"head_seq":"90","floor_seq":"50","accepted":[first,record(0xa2,seq)],"entries":[],"has_more":false,"snapshot_required":true});
        let fake = Fake::answering(409, &failure("HeadMismatch", &details.to_string()));
        let result = SyncClient::new(&fake).push(&credential(), &VAULT, 41, &envelopes);
        if valid {
            assert!(matches!(result, Err(ClientError::HeadMismatch(_))));
        } else {
            assert!(matches!(result, Err(ClientError::BadResponse { .. })));
        }
    }
    for accepted in [
        vec![first.clone(), record(0xa2, 42)],
        vec![first.clone(), record(0xa1, 43)],
        vec![first.clone(), first],
        vec![record(0xa3, 42)],
        vec![record(0xa1, 0)],
        vec![record(0xa1, 91)],
        vec![serde_json::json!([uuid(0xa1), "42", null, null])],
    ] {
        let details = serde_json::json!({"head_seq":"90","floor_seq":"50","accepted":accepted,"entries":[],"has_more":false,"snapshot_required":true});
        assert!(matches!(
            push_two(&Fake::answering(
                409,
                &failure("HeadMismatch", &details.to_string())
            )),
            Err(ClientError::BadResponse { .. })
        ));
    }
}

#[test]
fn append_and_replay_are_distinct_decisions() {
    let mut mixed: serde_json::Value = serde_json::from_str(&accepted_two()).unwrap();
    mixed["results"][1]["duplicate"] = true.into();
    for invalid in [
        mixed.to_string(),
        accepted_two()
            .replace("false", "true")
            .replace("\"42\"", "\"41\""),
        accepted_two().replacen("\"43\"", "\"44\"", 1),
        accepted_two().replace(",\"result_ref\":null", ""),
        accepted_two().replace("null", "\"\""),
        accepted_two().replace(
            "null",
            &format!("\"{}\"", URL_SAFE_NO_PAD.encode([1u8; 65])),
        ),
    ] {
        assert!(matches!(
            push_two(&Fake::answering(200, &invalid)),
            Err(ClientError::BadResponse { .. })
        ));
    }
}

#[test]
fn mismatch_requires_a_stale_base_unknown_work_and_consistent_visible_results() {
    use serde_json::json;
    let first = json!({"command_id":uuid(0xa1),"seq":"42","result_ref":null});
    let good = json!({"head_seq":"43","floor_seq":"0","accepted":[first],"entries":[
        {"type":"envelope","seq":"42","envelope":URL_SAFE_NO_PAD.encode(container(0xa1,41,&[])),"artifact_manifest":[]}],
        "has_more":true,"snapshot_required":false});
    let read = |v: &serde_json::Value| {
        push_two(&Fake::answering(
            409,
            &failure("HeadMismatch", &v.to_string()),
        ))
    };
    assert!(matches!(read(&good), Err(ClientError::HeadMismatch(_))));
    for (path, value) in [
        ("/accepted", json!([])),
        ("/accepted/0/seq", json!("41")),
        ("/accepted/0/seq", json!("43")),
        (
            "/accepted",
            json!([first,{"command_id":uuid(0xa2),"seq":"43","result_ref":null}]),
        ),
        ("/entries/0/envelope", json!("Bw")),
        ("/entries/0/artifact_manifest", json!([hex(1)])),
        ("/snapshot_required", json!(true)),
        ("/floor_seq", json!("42")),
    ] {
        let mut bad = good.clone();
        *bad.pointer_mut(path).unwrap() = value;
        assert!(
            matches!(read(&bad), Err(ClientError::BadResponse { .. })),
            "{path}"
        );
    }
    for (head, floor, snapshot, more) in [
        (41, 0, false, false),
        (43, 44, true, false),
        (43, 42, true, true),
        (43, 42, false, false),
    ] {
        let bad = json!({"head_seq":head.to_string(),"floor_seq":floor.to_string(),"accepted":[],"entries":[],"has_more":more,"snapshot_required":snapshot});
        assert!(matches!(read(&bad), Err(ClientError::BadResponse { .. })));
    }
}

#[test]
fn records_are_named_objects_not_positional_arrays() {
    let fake = Fake::answering(200, r#"["42"]"#);
    assert!(matches!(
        SyncClient::new(&fake).ack(&credential(), &VAULT, 41),
        Err(ClientError::BadResponse { .. })
    ));
    let body = page(
        42,
        false,
        &[r#"["envelope","42","Bw",[],null,null,null]"#.to_owned()],
    );
    let fake = Fake::answering(200, &body);
    assert!(matches!(
        SyncClient::new(&fake).pull(&credential(), &VAULT, 41),
        Err(ClientError::BadResponse { .. })
    ));
    let details = body.replacen('{', r#"{"accepted":[],"snapshot_required":false,"#, 1);
    assert!(matches!(
        push_two(&Fake::answering(409, &failure("HeadMismatch", &details))),
        Err(ClientError::BadResponse { .. })
    ));
    let mut push: serde_json::Value = serde_json::from_str(&accepted_two()).unwrap();
    push["results"][0] = serde_json::json!([uuid(0xa1), "42", null, false, null]);
    assert!(matches!(
        push_two(&Fake::answering(200, &push.to_string())),
        Err(ClientError::BadResponse { .. })
    ));
    for body in [
        r#"{"error":["RateLimited"]}"#,
        r#"{"error":{"code":"RateLimited","details":[]}}"#,
    ] {
        assert!(matches!(
            SyncClient::new(&Fake::answering(429, body)).ack(&credential(), &VAULT, 41),
            Err(ClientError::BadResponse { .. })
        ));
    }
}

#[test]
fn pull_after_41_returns_42_then_43() {
    let body = page(43, false, &[envelope_entry(42), envelope_entry(43)]);
    let fake = Fake::answering(200, &body);
    let pulled = SyncClient::new(&fake)
        .pull(&credential(), &VAULT, 41)
        .unwrap();

    let seen = fake.only();
    assert_eq!(seen.method, Method::Get);
    assert_eq!(
        seen.path,
        format!("/vaults/{VAULT_TEXT}/envelopes?after_seq=41")
    );
    assert_eq!(seen.bearer.as_deref(), Some(TOKEN));
    assert_eq!(seen.headers, protocol_header());
    assert_eq!(seen.body, None);
    assert_eq!(
        seen.caps,
        [
            PAGE_RESPONSE_BYTES,
            DEFAULT_RESPONSE_BYTES,
            DEFAULT_RESPONSE_BYTES
        ]
    );

    let seqs: Vec<u64> = pulled
        .entries
        .iter()
        .filter_map(|entry| match entry {
            LogEntry::Envelope { seq, .. } => Some(*seq),
            LogEntry::Epoch { .. } => None,
        })
        .collect();
    assert_eq!(seqs, [42, 43]);
}

#[test]
fn an_empty_pull_is_a_page_with_no_entries() {
    let fake = Fake::answering(200, &page(41, false, &[]));
    let pulled = SyncClient::new(&fake)
        .pull(&credential(), &VAULT, 41)
        .unwrap();
    assert!(pulled.entries.is_empty());
    assert!(!pulled.has_more);
}

#[test]
fn an_epoch_entry_sits_at_the_position_it_names() {
    let epoch = format!(
        r#"{{"type":"epoch","position":"42","ordinal":"5","epoch_record_id":"{}"}}"#,
        hex(9)
    );
    let body = page(42, false, &[envelope_entry(42), epoch.clone()]);
    let fake = Fake::answering(200, &body);
    let pulled = SyncClient::new(&fake)
        .pull(&credential(), &VAULT, 41)
        .unwrap();
    assert_eq!(pulled.entries.len(), 2);

    let fake = Fake::answering(200, &page(42, false, &[epoch, envelope_entry(42)]));
    assert!(SyncClient::new(&fake)
        .pull(&credential(), &VAULT, 41)
        .is_err());
}

#[test]
fn entry_tags_must_be_strings_on_pull_and_head_mismatch() {
    let epoch = format!(
        r#"{{"type":"epoch","position":"42","ordinal":"5","epoch_record_id":"{}"}}"#,
        hex(9)
    );
    let valid = page(42, false, &[envelope_entry(42), epoch]);
    for kind in ["envelope", "epoch"] {
        let tag = format!(r#""type":"{kind}""#);
        let object = format!(r#""type":{{"{kind}":null}}"#);
        let body = valid.replace(&tag, &object);
        assert_ne!(body, valid);
        let fake = Fake::answering(200, &body);
        assert!(matches!(
            SyncClient::new(&fake).pull(&credential(), &VAULT, 41),
            Err(ClientError::BadResponse { status: 200, .. })
        ));

        let details = body.replacen('{', r#"{"accepted":[],"snapshot_required":false,"#, 1);
        let fake = Fake::answering(409, &failure("HeadMismatch", &details));
        assert!(matches!(
            push_two(&fake),
            Err(ClientError::BadResponse { status: 409, .. })
        ));
    }
}

fn epoch(position: u64, ordinal: u64, id: u8) -> String {
    serde_json::json!({"type":"epoch","position":position.to_string(),"ordinal":ordinal.to_string(),"epoch_record_id":hex(id)}).to_string()
}

fn check_page(body: &str, valid: bool) {
    let pull = SyncClient::new(&Fake::answering(200, body)).pull(&credential(), &VAULT, 41);
    let details = body.replacen('{', r#"{"accepted":[],"snapshot_required":false,"#, 1);
    let mismatch = push_two(&Fake::answering(409, &failure("HeadMismatch", &details)));
    if valid {
        assert!(pull.is_ok());
        assert!(matches!(mismatch, Err(ClientError::HeadMismatch(_))));
    } else {
        assert!(matches!(pull, Err(ClientError::BadResponse { .. })));
        assert!(matches!(mismatch, Err(ClientError::BadResponse { .. })));
    }
}

#[test]
fn has_more_is_true_exactly_when_the_head_is_past_the_page() {
    let entries = [epoch(41, 4, 1), epoch(41, 5, 2), envelope_entry(42)];
    check_page(&page(42, true, &entries), false);
    check_page(&page(42, false, &entries), true);
    check_page(&page(43, true, &entries), true);
    let fake = Fake::answering(200, &page(41, false, &entries[..2]));
    assert!(SyncClient::new(&fake)
        .pull(&credential(), &VAULT, 41)
        .is_ok());
}

#[test]
fn a_continuation_that_does_not_advance_the_cursor_fails_closed() {
    for head in [41, 42] {
        for entries in [vec![], vec![epoch(41, 4, 1)]] {
            check_page(&page(head, true, &entries), false);
        }
    }
}

#[test]
fn page_checks_epoch_order_identity_manifest_and_bounds() {
    let repeated = envelope_entry(42).replace("\"42\"", "\"43\"");
    check_page(&page(43, false, &[envelope_entry(42), repeated]), false);
    check_page(
        &page(
            42,
            false,
            &[envelope_entry(42).replace(&URL_SAFE_NO_PAD.encode(42_u64.to_be_bytes()), "")],
        ),
        false,
    );
    for second in [
        epoch(42, 4, 2),
        epoch(42, 3, 2),
        epoch(42, 6, 2),
        epoch(42, 5, 1),
        epoch(41, 5, 2),
    ] {
        check_page(
            &page(42, false, &[epoch(41, 4, 1), envelope_entry(42), second]),
            false,
        );
    }
    for ordinal in [0, 1] {
        check_page(
            &page(42, false, &[envelope_entry(42), epoch(42, ordinal, 2)]),
            false,
        );
    }
    for ids in [[hex(2), hex(1)], [hex(2), hex(2)]] {
        check_page(
            &page(
                42,
                false,
                &[envelope_entry(42).replace("[]", &serde_json::json!(ids).to_string())],
            ),
            false,
        );
    }
    check_page(
        &page(42, false, &[envelope_entry(42)]).replace("\"0\"", "\"42\""),
        false,
    );
    check_page(&page(43, false, &[envelope_entry(42)]), false);
    check_page(
        &page(42, true, &[envelope_entry(42), envelope_entry(43)]),
        false,
    );
}

#[test]
fn a_gap_a_repeat_or_a_disorder_is_a_bad_response() {
    let cases: [(u64, bool, &[u64]); 6] = [
        (44, false, &[42, 44]),
        (43, false, &[42, 42, 43]),
        (43, false, &[43, 42]),
        (43, false, &[43]),
        // The page says it is complete but stops short of the head.
        (43, false, &[42]),
        // More is promised but nothing moves the cursor, so a caller would loop.
        (43, true, &[]),
    ];
    for (head, has_more, seqs) in cases {
        let entries: Vec<String> = seqs.iter().copied().map(envelope_entry).collect();
        let fake = Fake::answering(200, &page(head, has_more, &entries));
        let result = SyncClient::new(&fake).pull(&credential(), &VAULT, 41);
        assert!(
            matches!(result, Err(ClientError::BadResponse { status: 200, .. })),
            "{head} {has_more}"
        );
    }
}

#[test]
fn voids_are_unsupported_and_never_ignored() {
    let with_voids = page(41, false, &[]).replace(r#""entries":[]"#, r#""entries":[],"voids":[]"#);
    let null_voids =
        page(41, false, &[]).replace(r#""entries":[]"#, r#""entries":[],"voids":null"#);
    for body in [with_voids, null_voids] {
        let fake = Fake::answering(200, &body);
        assert_eq!(
            SyncClient::new(&fake)
                .pull(&credential(), &VAULT, 41)
                .unwrap_err(),
            ClientError::UnsupportedVoids
        );
    }

    let claimed = accepted_two().replacen(
        r#""duplicate":false"#,
        r#""duplicate":false,"void_claims":[]"#,
        1,
    );
    let fake = Fake::answering(200, &claimed);
    assert_eq!(push_two(&fake).unwrap_err(), ClientError::UnsupportedVoids);

    let details = r#"{"head_seq":"43","floor_seq":"0","accepted":[],"entries":[],"has_more":true,"snapshot_required":false,"voids":[]}"#;
    let fake = Fake::answering(409, &failure("HeadMismatch", details));
    assert_eq!(push_two(&fake).unwrap_err(), ClientError::UnsupportedVoids);

    for claims in [serde_json::json!(null), serde_json::json!([])] {
        let details = serde_json::json!({"head_seq":"90","floor_seq":"50","accepted":[
            {"command_id":uuid(0xa1),"seq":"42","result_ref":null,"void_claims":claims}],
            "entries":[],"has_more":false,"snapshot_required":true});
        let fake = Fake::answering(409, &failure("HeadMismatch", &details.to_string()));
        assert_eq!(push_two(&fake).unwrap_err(), ClientError::UnsupportedVoids);
    }
}

#[test]
fn an_unknown_member_is_ignored_and_an_unknown_value_is_not() {
    let extra = page(41, false, &[]).replace(r#""entries":[]"#, r#""entries":[],"new":1"#);
    let fake = Fake::answering(200, &extra);
    assert!(SyncClient::new(&fake)
        .pull(&credential(), &VAULT, 41)
        .is_ok());

    for entry in [
        r#"{"type":"snapshot"}"#.to_owned(),
        envelope_entry(42).replace(r#""seq":"42""#, r#""seq":"042""#),
        envelope_entry(42).replace(r#""seq":"42""#, r#""seq":42"#),
    ] {
        let fake = Fake::answering(200, &page(42, false, &[entry]));
        assert!(matches!(
            SyncClient::new(&fake).pull(&credential(), &VAULT, 41),
            Err(ClientError::BadResponse { .. })
        ));
    }
}

#[test]
fn an_unknown_error_code_is_a_bad_response_that_keeps_its_status_class() {
    for (status, retry) in [(400, false), (500, true), (503, true), (429, false)] {
        let fake = Fake::answering(status, &failure("SomethingNew", "{}"));
        let error = SyncClient::new(&fake)
            .ack(&credential(), &VAULT, 1)
            .unwrap_err();
        assert_eq!(
            error,
            ClientError::BadResponse {
                status,
                retry_after: None
            }
        );
        assert_eq!(error.retry_unchanged(), retry, "{status}");
    }
    // A known code under a status that is not its own is not believed either.
    let fake = Fake::answering(500, &failure("DeviceRevoked", "{}"));
    assert!(matches!(
        SyncClient::new(&fake).ack(&credential(), &VAULT, 1),
        Err(ClientError::BadResponse { status: 500, .. })
    ));
}

#[test]
fn retry_after_is_surfaced() {
    let fake = Fake::default();
    fake.answers.borrow_mut().push_back(Ok((
        429,
        Some(30),
        failure("RateLimited", "{}").into_bytes(),
    )));
    let error = SyncClient::new(&fake)
        .ack(&credential(), &VAULT, 1)
        .unwrap_err();
    assert_eq!(error.retry_after(), Some(30));
    assert!(error.retry_unchanged());
}

#[test]
fn errors_outside_the_operations_registry_are_bad_responses() {
    let protocol: serde_json::Value = serde_json::from_str(PROTOCOL_JSON).unwrap();
    for op in protocol["operations"].as_array().unwrap() {
        let name = op["op"].as_str().unwrap();
        for &code in ErrorCode::ALL {
            let listed =
                |key: &serde_json::Value| key.as_array().unwrap().iter().any(|v| v == code.name());
            if listed(&op["errors"]) || (name != "getInfo" && listed(&protocol["common_errors"])) {
                continue;
            }
            let fake = Fake::answering(code.status(), &failure(code.name(), "{}"));
            let c = SyncClient::new(&fake);
            let error = match name {
                "getInfo" => c.get_info().unwrap_err(),
                "getStatus" => c.get_status(&credential(), &VAULT).unwrap_err(),
                "ack" => c.ack(&credential(), &VAULT, 41).unwrap_err(),
                "pullEnvelopes" => c.pull(&credential(), &VAULT, 41).unwrap_err(),
                "pushEnvelopes" => push_two(&fake).unwrap_err(),
                _ => break,
            };
            assert!(
                matches!(error, ClientError::BadResponse { .. }),
                "{name} {code:?}"
            );
        }
    }
}

#[test]
fn version_refusal_must_advertise_other_supported_versions() {
    for (versions, valid) in [
        ("[2,3]", true),
        ("[1]", false),
        ("[]", false),
        ("[0]", false),
        ("[2,2]", false),
        ("null", false),
    ] {
        let fake = Fake::answering(
            400,
            &failure(
                "UnsupportedProtocol",
                &format!(r#"{{"supported":{versions}}}"#),
            ),
        );
        let error = SyncClient::new(&fake)
            .ack(&credential(), &VAULT, 41)
            .unwrap_err();
        assert_eq!(matches!(error, ClientError::Service(_)), valid);
    }
}

#[test]
fn indexed_errors_require_complete_consistent_details() {
    use serde_json::json;
    for code in [
        ErrorCode::MalformedObject,
        ErrorCode::ProtocolFork,
        ErrorCode::EpochRejected,
        ErrorCode::NonceTupleReused,
    ] {
        let fork = code == ErrorCode::ProtocolFork;
        let seq = if fork { json!("9") } else { json!(null) };
        let read = |v: serde_json::Value| {
            push_two(&Fake::answering(
                code.status(),
                &failure(code.name(), &v.to_string()),
            ))
        };
        assert!(matches!(
            read(json!({"index":0,"command_id":uuid(0xa1),"accepted_seq":seq})),
            Err(ClientError::Service(_))
        ));
        for bad in [
            json!({}),
            json!({"index":0,"command_id":uuid(0xa1)}),
            json!({"index":0,"accepted_seq":seq}),
            json!({"index":2,"command_id":uuid(0xa1),"accepted_seq":seq}),
            json!({"index":0,"command_id":uuid(0xa2),"accepted_seq":seq}),
            json!({"index":0,"command_id":uuid(0xa1),"accepted_seq":"0"}),
            json!({"index":0,"command_id":uuid(0xa1),"accepted_seq":if fork {json!(null)} else {json!("9")}}),
        ] {
            assert!(
                matches!(read(bad), Err(ClientError::BadResponse { .. })),
                "{code:?}"
            );
        }
        assert_eq!(
            matches!(
                read(json!({"index":0,"command_id":null,"accepted_seq":seq})),
                Err(ClientError::Service(_))
            ),
            code == ErrorCode::MalformedObject
        );
    }
}

#[test]
fn ack_and_truncation_cannot_move_backwards() {
    let fake = Fake::answering(200, r#"{"last_ack_seq":"40"}"#);
    assert!(matches!(
        SyncClient::new(&fake).ack(&credential(), &VAULT, 41),
        Err(ClientError::BadResponse { .. })
    ));
    for (base, key) in [("40", "1"), ("41", "1"), ("42", "0")] {
        let details = serde_json::json!({"latest_snapshot":{"snapshot_id":uuid(8),"base_seq":base,"key_epoch":key}});
        let fake = Fake::answering(410, &failure("TailTruncated", &details.to_string()));
        assert!(matches!(
            SyncClient::new(&fake).pull(&credential(), &VAULT, 41),
            Err(ClientError::BadResponse { .. })
        ));
    }
}

#[test]
fn push_refusals_name_the_envelope_and_the_missing_ids() {
    let details = format!(
        r#"{{"index":1,"command_id":"{}","accepted_seq":"40"}}"#,
        uuid(0xa2)
    );
    let fake = Fake::answering(409, &failure("ProtocolFork", &details));
    let Err(ClientError::Service(error)) = push_two(&fake) else {
        panic!("expected a service error");
    };
    assert_eq!(error.code, ErrorCode::ProtocolFork);
    let envelope = error.envelope.unwrap();
    assert_eq!(envelope.index, 1);
    assert_eq!(envelope.command_id, Some([0xa2; 16]));
    assert_eq!(envelope.accepted_seq, Some(40));

    let details = format!(
        r#"{{"index":1,"key_epoch":"1","missing":["{}"]}}"#,
        hex(0xcd)
    );
    let fake = Fake::answering(409, &failure("ArtifactMissing", &details));
    let Err(ClientError::Service(error)) = push_two(&fake) else {
        panic!("expected a service error");
    };
    let missing = error.missing.unwrap();
    assert_eq!(missing.key_epoch, 1);
    assert_eq!(missing.ids, [[0xcd; 32]]);

    // A fork that does not say which command cannot be acted on.
    let fake = Fake::answering(409, &failure("ProtocolFork", "{}"));
    assert!(matches!(
        push_two(&fake),
        Err(ClientError::BadResponse { .. })
    ));
}

#[test]
fn missing_artifacts_must_belong_to_the_indexed_envelope_at_its_epoch() {
    let manifest = [[1; 32], [2; 32], [3; 32]];
    for (index, epoch, ids) in [
        (0, "1", vec![hex(1)]), // requested only by the other envelope
        (2, "1", vec![hex(1)]), // no such envelope
        (1, "3", vec![hex(1)]),
        (1, "1", vec![]),
        (1, "1", vec![hex(1), hex(4)]),
        (1, "1", vec![hex(1), hex(2), hex(1)]),
    ] {
        let details = serde_json::json!({"index":index,"key_epoch":epoch,"missing":ids});
        let fake = Fake::answering(409, &failure("ArtifactMissing", &details.to_string()));
        assert!(matches!(
            push_with_second_manifest(&fake, &manifest),
            Err(ClientError::BadResponse { status: 409, .. })
        ));
    }

    // A proper subset need not be in sidecar order.
    let details = serde_json::json!({"index":1,"key_epoch":"1","missing":[hex(3),hex(1)]});
    let fake = Fake::answering(409, &failure("ArtifactMissing", &details.to_string()));
    let Err(ClientError::Service(error)) = push_with_second_manifest(&fake, &manifest) else {
        panic!("expected a missing subset");
    };
    assert_eq!(error.envelope.unwrap().index, 1);
    assert_eq!(error.missing.unwrap().ids, [[3; 32], [1; 32]]);
}

#[test]
fn a_truncated_tail_names_the_snapshot_to_start_from() {
    let details = format!(
        r#"{{"latest_snapshot":{{"snapshot_id":"{}","base_seq":"1000","key_epoch":"3"}}}}"#,
        uuid(8)
    );
    let fake = Fake::answering(410, &failure("TailTruncated", &details));
    let Err(ClientError::TailTruncated(snapshot)) =
        SyncClient::new(&fake).pull(&credential(), &VAULT, 1)
    else {
        panic!("expected a truncated tail");
    };
    assert_eq!(snapshot.snapshot_id, [8; 16]);
    assert_eq!(snapshot.base_seq, 1000);
}

#[test]
fn info_checks_advertised_sets_and_operator_minima() {
    use serde_json::json;
    let good = json!({"protocol_versions":[2],"suites":[3],"limits":{
        "max_artifact_bytes":"10","push_batch_max_envelopes":1,"pull_page_max_entries":1,
        "pull_page_max_bytes":"100","orphan_grace_seconds":1,"superseded_root_window_seconds":2,
        "snapshot_part_max_bytes":"5242880"}});
    let read =
        |v: &serde_json::Value| SyncClient::new(&Fake::answering(200, &v.to_string())).get_info();
    assert!(read(&good).is_ok()); // discovery can report a future-only service
    let mut single = good.clone();
    single["limits"]
        .as_object_mut()
        .unwrap()
        .remove("snapshot_part_max_bytes");
    single["limits"]["snapshot_single_request_max_bytes"] = json!("1073742136");
    assert!(matches!(
        read(&single),
        Err(ClientError::BadResponse { .. })
    ));
    single["limits"]["snapshot_single_request_max_bytes"] = json!("1073742137");
    assert!(read(&single).is_ok());
    for (path, value) in [
        ("/protocol_versions", json!([])),
        ("/protocol_versions", json!([1, 1])),
        ("/protocol_versions", json!([0])),
        ("/suites", json!([])),
        ("/suites", json!([1, 1])),
        ("/suites", json!([0])),
        ("/limits/push_batch_max_envelopes", json!(0)),
        ("/limits/pull_page_max_entries", json!(0)),
        ("/limits/pull_page_max_bytes", json!("0")),
        ("/limits/snapshot_part_max_bytes", json!("5242879")),
        ("/limits/snapshot_part_max_bytes", json!(null)),
        ("/limits", json!([])),
    ] {
        let mut bad = good.clone();
        *bad.pointer_mut(path).unwrap() = value;
        assert!(
            matches!(read(&bad), Err(ClientError::BadResponse { .. })),
            "{path}"
        );
    }
}

#[test]
fn status_bounds_snapshot_devices_and_versions() {
    use serde_json::json;
    let good = json!({"head_seq":"43","floor_seq":"40","key_epoch":"2","membership_head":hex(1),
        "membership_version":"4","epoch_head":hex(2),"latest_snapshot":{"snapshot_id":uuid(8),"base_seq":"41","key_epoch":"2"},
        "devices":[{"device_id":uuid(3),"device_key_fingerprint":hex(4),"last_ack_seq":"42","revoked":false},
        {"device_id":uuid(5),"device_key_fingerprint":hex(6),"last_ack_seq":"1","revoked":true}],
        "fork_count":0,"usage":{"ciphertext_bytes":"1","ciphertext_bytes_limit":null}});
    let read = |v: &serde_json::Value| {
        SyncClient::new(&Fake::answering(200, &v.to_string())).get_status(&credential(), &VAULT)
    };
    assert!(read(&good).is_ok());
    for (path, value) in [
        ("/floor_seq", json!("42")),
        ("/floor_seq", json!("44")),
        ("/latest_snapshot/base_seq", json!("44")),
        ("/latest_snapshot/key_epoch", json!("1")),
        ("/latest_snapshot/key_epoch", json!("3")),
        ("/key_epoch", json!("0")),
        ("/membership_version", json!("0")),
        ("/membership_version", json!("2")),
        ("/devices/0/last_ack_seq", json!("44")),
        ("/devices/1/device_id", json!(uuid(3))),
        ("/devices/1/device_key_fingerprint", json!(hex(4))),
        ("/devices/0/revoked", json!(true)),
        ("/devices", json!([])),
        ("/fork_count", json!(-1)),
        ("/devices/0", json!([uuid(3), hex(4), "42", false])),
        ("/latest_snapshot", json!([uuid(8), "41", "2"])),
        ("/usage", json!(["1", null])),
        ("/membership_head", json!("AB".repeat(32))),
    ] {
        let mut bad = good.clone();
        *bad.pointer_mut(path).unwrap() = value;
        assert!(
            matches!(read(&bad), Err(ClientError::BadResponse { .. })),
            "{path}"
        );
    }
}

#[test]
fn get_info_sends_no_credential_and_reads_the_limits() {
    let body = r#"{"protocol_versions":[1],"suites":[1],"limits":{
        "max_artifact_bytes":"67108864","push_batch_max_envelopes":64,
        "pull_page_max_entries":500,"pull_page_max_bytes":"33554432",
        "orphan_grace_seconds":604800,"superseded_root_window_seconds":2592000}}"#;
    let fake = Fake::answering(200, body);
    let info = SyncClient::new(&fake).get_info().unwrap();
    let seen = fake.only();
    assert_eq!((seen.method, seen.path.as_str()), (Method::Get, "/info"));
    assert_eq!(seen.bearer, None);
    assert_eq!(seen.headers, protocol_header());
    assert_eq!(seen.caps, [DEFAULT_RESPONSE_BYTES; 3]);
    assert_eq!(info.protocol_versions, [1]);
    assert_eq!(info.limits.push_batch_max_envelopes, 64);
    assert_eq!(info.limits.pull_page_max_bytes, 33_554_432);
    assert_eq!(info.limits.snapshot_part_max_bytes, None);
}

#[test]
fn get_status_reads_the_vault_view() {
    let body = format!(
        r#"{{"head_seq":"1250","floor_seq":"1000","key_epoch":"3","membership_head":"{}",
        "membership_version":"5","epoch_head":"{}",
        "latest_snapshot":{{"snapshot_id":"{}","base_seq":"1000","key_epoch":"3"}},
        "devices":[{{"device_id":"{}","device_key_fingerprint":"{}","last_ack_seq":"1240","revoked":false}}],
        "fork_count":0,"usage":{{"ciphertext_bytes":"123456789","ciphertext_bytes_limit":null}}}}"#,
        hex(1),
        hex(2),
        uuid(8),
        uuid(3),
        hex(4)
    );
    let fake = Fake::answering(200, &body);
    let status = SyncClient::new(&fake)
        .get_status(&credential(), &VAULT)
        .unwrap();
    let seen = fake.only();
    assert_eq!(seen.path, format!("/vaults/{VAULT_TEXT}/status"));
    assert_eq!(seen.caps, [DEFAULT_RESPONSE_BYTES; 3]);
    assert_eq!(status.head_seq, 1250);
    assert_eq!(status.devices[0].last_ack_seq, 1240);
    assert_eq!(status.usage.ciphertext_bytes_limit, None);
}

#[test]
fn ack_sends_the_sequence_and_reads_the_kept_maximum() {
    let fake = Fake::answering(200, r#"{"last_ack_seq":"1240"}"#);
    let kept = SyncClient::new(&fake)
        .ack(&credential(), &VAULT, 1200)
        .unwrap();
    assert_eq!(kept, 1240);
    let seen = fake.only();
    assert_eq!(seen.method, Method::Post);
    assert_eq!(seen.path, format!("/vaults/{VAULT_TEXT}/acks"));
    assert_eq!(seen.body.unwrap(), br#"{"seq":"1200"}"#);
    assert_eq!(seen.caps, [DEFAULT_RESPONSE_BYTES; 3]);
}

#[test]
fn a_body_over_the_cap_is_refused_and_is_not_a_lost_answer() {
    let fake = Fake::default();
    fake.answers
        .borrow_mut()
        .push_back(Err(TransportError::ResponseTooLarge));
    let error = SyncClient::new(&fake)
        .pull(&credential(), &VAULT, 1)
        .unwrap_err();
    assert_eq!(error, ClientError::ResponseTooLarge);
    assert!(!error.retry_unchanged());

    // A transport that does not enforce the cap is not trusted to have.
    let long = " ".repeat(usize::try_from(DEFAULT_RESPONSE_BYTES).unwrap() + 1);
    let fake = Fake::answering(200, &long);
    assert_eq!(
        SyncClient::new(&fake)
            .ack(&credential(), &VAULT, 1)
            .unwrap_err(),
        ClientError::ResponseTooLarge
    );
    // Only a head mismatch may use the page cap on a push.
    let fake = Fake::answering(200, &long);
    assert_eq!(push_two(&fake).unwrap_err(), ClientError::ResponseTooLarge);
}

/// Offers the entire response. Only the client decides where to stop reading.
struct Streaming {
    status: u16,
    body: Vec<u8>,
    consumed: Cell<usize>,
}

impl Streaming {
    fn new(status: u16, body: Vec<u8>) -> Self {
        Self {
            status,
            body,
            consumed: Cell::new(0),
        }
    }
}

impl Transport for Streaming {
    fn send(&self, _: &Request<'_>) -> Result<Response<'_>, TransportError> {
        Ok(Response {
            status: self.status,
            retry_after: None,
            body: Box::new(CountingSlice {
                source: &self.body,
                consumed: &self.consumed,
            }),
        })
    }
}

struct CountingSlice<'a> {
    source: &'a [u8],
    consumed: &'a Cell<usize>,
}

impl Read for CountingSlice<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let size = self.source.read(out)?;
        self.consumed.set(self.consumed.get() + size);
        Ok(size)
    }
}

#[test]
fn an_answer_that_cannot_be_a_page_is_refused_after_the_default_cap() {
    let cap = usize::try_from(DEFAULT_RESPONSE_BYTES).unwrap();
    let huge = vec![b' '; 4 * cap];

    for status in [200, 413, 500] {
        let transport = Streaming::new(status, huge.clone());
        assert_eq!(
            push_two(&transport).unwrap_err(),
            ClientError::ResponseTooLarge
        );
        assert_eq!(transport.consumed.get(), cap + 1, "push {status}");
    }
    for status in [409, 410, 500] {
        let transport = Streaming::new(status, huge.clone());
        assert_eq!(
            SyncClient::new(&transport)
                .pull(&credential(), &VAULT, 41)
                .unwrap_err(),
            ClientError::ResponseTooLarge
        );
        assert_eq!(transport.consumed.get(), cap + 1, "pull {status}");
    }
}

#[test]
fn a_409_over_the_default_cap_is_accepted_only_as_a_head_mismatch() {
    let padding = " ".repeat(usize::try_from(DEFAULT_RESPONSE_BYTES).unwrap());
    let details = r#"{"head_seq":"90","floor_seq":"50","accepted":[],"entries":[],"has_more":false,"snapshot_required":true}"#;
    let body = format!("{}{padding}", failure("HeadMismatch", details));
    let fake = Fake::answering(409, &body);
    assert!(matches!(push_two(&fake), Err(ClientError::HeadMismatch(_))));

    let body = format!("{}{padding}", failure("ObjectConflict", "{}"));
    let fake = Fake::answering(409, &body);
    assert_eq!(push_two(&fake).unwrap_err(), ClientError::ResponseTooLarge);
}

/// A JSON list of `count` distinct ids in ascending order.
fn id_list(count: usize) -> String {
    let ids: Vec<String> = (0..count).map(|i| format!("\"{i:064x}\"")).collect();
    format!("[{}]", ids.join(","))
}

#[test]
fn an_inbound_id_list_holds_at_most_the_manifest_maximum() {
    // The same integers as id_list, encoded as 32-byte big-endian ids.
    let manifest: Vec<_> = (0..MAX_MANIFEST_IDS)
        .map(|i| {
            let mut id = [0; 32];
            id[30..].copy_from_slice(&u16::try_from(i).unwrap().to_be_bytes());
            id
        })
        .collect();
    for (count, accepted) in [(MAX_MANIFEST_IDS, true), (MAX_MANIFEST_IDS + 1, false)] {
        let entry = envelope_entry(42).replace("[]", &id_list(count));

        let fake = Fake::answering(200, &page(42, false, std::slice::from_ref(&entry)));
        match SyncClient::new(&fake).pull(&credential(), &VAULT, 41) {
            Ok(pulled) => assert!(
                accepted
                    && matches!(&pulled.entries[..], [LogEntry::Envelope { artifact_manifest, .. }]
                        if artifact_manifest.len() == count),
                "pull {count}"
            ),
            Err(error) => assert!(
                !accepted && matches!(error, ClientError::BadResponse { status: 200, .. }),
                "pull {count}: {error}"
            ),
        }

        let details = format!(
            r#"{{"head_seq":"42","floor_seq":"0","accepted":[],"entries":[{entry}],"has_more":false,"snapshot_required":false}}"#
        );
        let fake = Fake::answering(409, &failure("HeadMismatch", &details));
        match push_two(&fake).unwrap_err() {
            ClientError::HeadMismatch(_) => assert!(accepted, "mismatch {count}"),
            ClientError::BadResponse { status: 409, .. } => assert!(!accepted, "mismatch {count}"),
            other => panic!("mismatch {count}: {other}"),
        }

        let details = format!(
            r#"{{"index":1,"key_epoch":"1","missing":{}}}"#,
            id_list(count)
        );
        let fake = Fake::answering(409, &failure("ArtifactMissing", &details));
        match push_with_second_manifest(&fake, &manifest).unwrap_err() {
            ClientError::Service(error) => {
                assert!(accepted, "missing {count}");
                assert_eq!(error.missing.unwrap().ids, manifest);
            }
            ClientError::BadResponse { status: 409, .. } => assert!(!accepted, "missing {count}"),
            other => panic!("missing {count}: {other}"),
        }
    }
}

#[test]
fn an_inbound_envelope_holds_at_most_the_container_maximum() {
    for (length, accepted) in [
        (MAX_ENVELOPE_CONTAINER_BYTES, true),
        (MAX_ENVELOPE_CONTAINER_BYTES + 1, false),
    ] {
        let envelope = URL_SAFE_NO_PAD.encode(vec![7_u8; length]);
        let entry =
            envelope_entry(42).replace(&URL_SAFE_NO_PAD.encode(42_u64.to_be_bytes()), &envelope);
        let body = page(42, false, &[entry]);
        // Only the envelope's own bound can refuse it, not the page cap.
        assert!((body.len() as u64) < PAGE_RESPONSE_BYTES);

        match SyncClient::new(&Fake::answering(200, &body)).pull(&credential(), &VAULT, 41) {
            Ok(pulled) => assert!(
                accepted
                    && matches!(&pulled.entries[..], [LogEntry::Envelope { container, .. }]
                        if container.len() == length),
                "pull {length}"
            ),
            Err(error) => assert!(
                !accepted && matches!(error, ClientError::BadResponse { status: 200, .. }),
                "pull {length}: {error}"
            ),
        }

        let details = body.replacen('{', r#"{"accepted":[],"snapshot_required":false,"#, 1);
        let fake = Fake::answering(409, &failure("HeadMismatch", &details));
        match push_two(&fake).unwrap_err() {
            ClientError::HeadMismatch(mismatch) => assert!(
                accepted
                    && matches!(&mismatch.entries[..], [LogEntry::Envelope { container, .. }]
                        if container.len() == length),
                "mismatch {length}"
            ),
            ClientError::BadResponse { status: 409, .. } => {
                assert!(!accepted, "mismatch {length}");
            }
            other => panic!("mismatch {length}: {other}"),
        }
    }
}

#[test]
fn a_log_entry_without_a_member_of_its_kind_fails_the_page() {
    let envelope: serde_json::Value = serde_json::from_str(&envelope_entry(42)).unwrap();
    let epoch: serde_json::Value = serde_json::from_str(&epoch(42, 5, 9)).unwrap();
    let entries = [envelope, epoch];
    let body = |entries: &[serde_json::Value]| {
        let entries: Vec<String> = entries.iter().map(ToString::to_string).collect();
        page(42, false, &entries)
    };
    check_page(&body(&entries), true);

    for (index, member) in [
        (0, "seq"),
        (0, "envelope"),
        (0, "artifact_manifest"),
        (1, "position"),
        (1, "ordinal"),
        (1, "epoch_record_id"),
    ] {
        let mut bad = entries.clone();
        assert!(bad[index].as_object_mut().unwrap().remove(member).is_some());
        check_page(&body(&bad), false);
    }
}

#[test]
fn nothing_printed_carries_the_credential_or_a_path() {
    let request = Request {
        method: Method::Get,
        path: "/vaults/secret-path",
        bearer: Some(TOKEN),
        headers: &[],
        body: None,
        response_cap: |_| 1,
    };
    let response = Response {
        status: 200,
        retry_after: None,
        body: Box::new(TOKEN.as_bytes()),
    };
    let echoing = failure("Forbidden", "{}").replace("human text", TOKEN);
    let fake = Fake::answering(403, &echoing);
    let error = SyncClient::new(&fake)
        .ack(&credential(), &VAULT, 1)
        .unwrap_err();
    let shown = format!(
        "{request:?} {response:?} {:?} {error:?} {error}",
        credential()
    );
    assert!(!shown.contains(TOKEN), "{shown}");
    assert!(!shown.contains("secret-path"), "{shown}");
    assert!(!shown.contains("/vaults/"), "{shown}");
}

#[test]
fn the_registry_and_limits_are_those_of_the_protocol_file() {
    let protocol: serde_json::Value = serde_json::from_str(PROTOCOL_JSON).unwrap();
    let errors = protocol["errors"].as_array().unwrap();
    assert_eq!(errors.len(), ErrorCode::ALL.len());
    for error in errors {
        let name = error["code"].as_str().unwrap();
        let code = ErrorCode::from_name(name).unwrap_or_else(|| panic!("{name}"));
        assert_eq!(
            u64::from(code.status()),
            error["status"].as_u64().unwrap(),
            "{name}"
        );
        assert_eq!(code.name(), name);
    }
    assert_eq!(
        protocol["limits"]["max_envelope_container_bytes"].as_u64(),
        u64::try_from(MAX_ENVELOPE_CONTAINER_BYTES).ok()
    );
    assert_eq!(
        protocol["protocol_version"].as_u64(),
        Some(u64::from(sync_core::header::PROTOCOL_VERSION))
    );
}
