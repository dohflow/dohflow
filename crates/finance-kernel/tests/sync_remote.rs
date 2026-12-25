//! `finance_kernel::sync_remote` over the wire-level fake in
//! `sync-client/tests/support/fake_service.rs`. The fake is test support, not the service.
//!
//! Envelopes are approved with a test-double opener (the bytes are not encrypted), because the
//! adapter only moves them. Nothing here says a receiver would accept one.

#[path = "../../sync-client/tests/support/fake_service.rs"]
mod fake_service;

use db_worker::sync_loop::{CycleService, ServiceStop};
use db_worker::sync_push::{LogError, LogService};
use ed25519_dalek::{Signer, SigningKey};
use fake_service::{error_body, id_text, FakeService, Script};
use finance_kernel::sync_remote::{RemoteLog, MAX_CATCH_UP_ENVELOPES};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sync_client::{Credential, ErrorCode, Method};
use sync_core::envelope::{BoundManifest, EnvelopePlaintext, IdempotencyKey, ImmutableMeta};
use sync_core::header::{
    encode_container, ClearHeader, Fingerprint, IdempotencyKeyTag, NonceDomain, ObjectKind,
    ParsedContainer, OBJECT_ENVELOPE,
};
use sync_core::membership::{
    device_fingerprint, verify_chain, Action, EpochBody, MembershipBody, Reason, Recipient,
    SignedRecord, VerifiedState, KEM_ID, SEALED_KEYS_CIPHERTEXT_LEN, SUITE_ID,
};
use sync_core::producer::{verify_before_upload, EnvelopeOpener, UploadApproved};

const VAULT: [u8; 16] = [0, 0, 0, 0, 0, 0, 0x40, 0, 0x80, 0, 0, 0, 0, 0, 0, 0xf0];
const DEVICE: [u8; 16] = [0, 0, 0, 0, 0, 0, 0x40, 0, 0x80, 0, 0, 0, 0, 0, 0, 1];
const TOKEN: &str = "credential-that-must-not-leak";

fn sign(body: &[u8], by: &SigningKey) -> Vec<u8> {
    SignedRecord {
        body: body.to_vec(),
        signature: by.sign(body).to_bytes(),
    }
    .encode()
    .unwrap()
}

/// A synthetic one-device chain: genesis membership and genesis epoch.
fn chain() -> VerifiedState {
    let signing = SigningKey::from_bytes(&[1; 32]);
    let ed25519_pk = signing.verifying_key().to_bytes();
    let kem_public_key = [0x31; 32];
    let fingerprint = device_fingerprint(SUITE_ID, KEM_ID, &ed25519_pk, &kem_public_key);
    let membership = MembershipBody {
        suite_id: SUITE_ID,
        kem_id: KEM_ID,
        vault_id: VAULT,
        version: 1,
        prev_id: None,
        action: Action::Add,
        signer_fingerprint: fingerprint,
        device_id: DEVICE,
        ed25519_pk,
        kem_public_key,
        issued_at: 1_790_000_000_000_000,
    }
    .encode()
    .unwrap();
    let epoch = EpochBody {
        suite_id: SUITE_ID,
        kem_id: KEM_ID,
        vault_id: VAULT,
        key_epoch: 1,
        reason: Reason::Genesis,
        membership_head: Sha256::digest(&membership).into(),
        prev_epoch_id: None,
        key_commitment_ke: [1; 32],
        key_commitment_s: [2; 32],
        sealer_fingerprint: fingerprint,
        recipients: vec![Recipient {
            device_id: DEVICE,
            fingerprint,
            suite_id: SUITE_ID,
            kem_id: KEM_ID,
            enc: [0xee; 32],
            ciphertext: vec![0xcc; SEALED_KEYS_CIPHERTEXT_LEN],
        }],
    }
    .encode()
    .unwrap();
    let membership = sign(&membership, &signing);
    let epoch = sign(&epoch, &signing);
    verify_chain(&VAULT, &[&membership], &[&epoch]).unwrap()
}

/// Test double: the "ciphertext" is the plaintext.
struct Plain(Vec<u8>);

impl EnvelopeOpener for Plain {
    fn open(&self, _: &ParsedContainer<'_>) -> Option<Vec<u8>> {
        Some(self.0.clone())
    }
}

fn command_id(n: u32) -> [u8; 16] {
    let mut id = [0; 16];
    id[..4].copy_from_slice(&n.to_be_bytes());
    id[6] = 0x40;
    id[8] = 0x80;
    id
}

fn tag(key: &IdempotencyKey) -> IdempotencyKeyTag {
    IdempotencyKeyTag::from_derived(Sha256::digest(key.as_bytes()).into())
}

/// Command `n` approved on `base_seq`. `revision` changes the bytes and nothing the index keys on.
fn revised(n: u32, base_seq: u64, revision: u8) -> UploadApproved {
    let meta = ImmutableMeta {
        command_id: command_id(n),
        correlation_id: [0x22; 16],
        causation_id: None,
        actor_type: 1,
        actor_id: "tester".to_owned(),
        idempotency_key: IdempotencyKey::from_bytes(command_id(n)).unwrap(),
        issued_at: 1_790_000_000_000_000,
        device_id: DEVICE,
    };
    let fingerprint = Fingerprint::from_derived([4; 32]);
    let header = ClearHeader {
        vault_id: VAULT,
        key_epoch: 1,
        object: ObjectKind::Envelope {
            idempotency_key_tag: tag(&meta.idempotency_key),
            immutable_metadata_commitment: meta.commitment().unwrap(),
            artifact_manifest_commitment: None,
            artifact_binding_commitment: None,
        },
        object_id: meta.command_id,
        device_id: DEVICE,
        device_key_fingerprint: fingerprint,
        nonce_domain: NonceDomain::derive(&VAULT, 1, &fingerprint, OBJECT_ENVELOPE),
        invocation_counter: u64::from(n),
        base_seq,
        payload_schema_version: 1,
        engine_version: "1".to_owned(),
        schema_version: 1,
    };
    let plaintext = EnvelopePlaintext {
        meta,
        write_set_hash: [revision; 32],
        delta_manifest: BoundManifest::new(Vec::new()).unwrap(),
        payload: b"{}".to_vec(),
    }
    .encode()
    .unwrap();
    let container = encode_container(&header, &plaintext).unwrap();
    verify_before_upload(&container, &Plain(plaintext), tag).unwrap()
}

fn approved(n: u32, base_seq: u64) -> UploadApproved {
    revised(n, base_seq, 0)
}

fn connect(service: &FakeService) -> RemoteLog<&FakeService> {
    RemoteLog::connect(service, Credential::new(TOKEN.to_owned()), &chain()).unwrap()
}

/// A service whose log holds commands 1 to `count`.
fn holding(count: u32) -> FakeService {
    let service = FakeService::new(VAULT);
    for n in 1..=count {
        service.append(approved(n, u64::from(n - 1)).bytes().to_vec());
    }
    service
}

fn seqs(log: &mut RemoteLog<&FakeService>, after: u64) -> Vec<u64> {
    log.pull(after).unwrap().iter().map(|e| e.seq).collect()
}

/// Each call must fail as a lost response and name `stop`.
fn assert_pull_stop(log: &mut RemoteLog<&FakeService>, after: u64, stop: ServiceStop) {
    assert_eq!(log.pull(after), Err(LogError::ResponseLost));
    assert_eq!(log.take_stop(), Some(stop));
    assert_eq!(log.take_stop(), None, "a stop is taken once");
}

#[test]
fn two_pages_become_one_ordered_list() {
    let service = holding(3);
    service.page_max.set(2);
    let mut log = connect(&service);
    let pulled = log.pull(0).unwrap();
    assert_eq!(
        pulled.iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!(pulled[2].envelope, approved(3, 2).bytes());
    let paths: Vec<String> = service
        .seen
        .borrow()
        .iter()
        .filter(|seen| seen.path.contains("after_seq"))
        .map(|seen| seen.path.clone())
        .collect();
    assert!(paths[0].ends_with("after_seq=0") && paths[1].ends_with("after_seq=2"));
    assert_eq!(paths.len(), 2);
}

#[test]
fn a_hole_between_pages_is_a_stop() {
    let service = holding(4);
    service.page_max.set(2);
    service.omit_seq.set(Some(3));
    let mut log = connect(&service);
    assert_pull_stop(&mut log, 0, ServiceStop::BadAnswer);
}

#[test]
fn a_catch_up_over_the_limit_is_too_far_behind() {
    let count = u32::try_from(MAX_CATCH_UP_ENVELOPES).unwrap();
    let service = holding(count);
    service.page_max.set(1000);
    let mut log = connect(&service);
    assert_eq!(log.pull(0).unwrap().len(), MAX_CATCH_UP_ENVELOPES);
    service.append(approved(count + 1, u64::from(count)).bytes().to_vec());
    assert_pull_stop(&mut log, 0, ServiceStop::TooFarBehind);
}

#[test]
fn a_truncated_tail_is_too_far_behind() {
    let service = holding(3);
    service.floor.set(2);
    let mut log = connect(&service);
    assert_pull_stop(&mut log, 1, ServiceStop::TooFarBehind);
    assert_eq!(seqs(&mut log, 2), vec![3]);
}

#[test]
fn a_known_epoch_entry_is_passed_over_and_an_unknown_one_is_chain_behind() {
    let service = holding(3);
    let known = chain().epoch_head_id().unwrap();
    service.add_epoch(0, 1, known);
    let mut log = connect(&service);
    assert_eq!(seqs(&mut log, 0), vec![1, 2, 3]);
    service.add_epoch(2, 2, [0x99; 32]);
    assert_pull_stop(&mut log, 0, ServiceStop::ChainBehind);
}

#[test]
fn a_push_answers_the_positions_the_service_stated() {
    let service = FakeService::new(VAULT);
    let mut log = connect(&service);
    let accepted = log.push(0, &[approved(1, 0), approved(2, 0)]).unwrap();
    assert_eq!(
        accepted.iter().map(|a| a.seq).collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert_eq!(accepted[0].result_ref, None);
    assert_eq!(service.head_seq(), 2);
    assert_eq!(log.take_stop(), None);
}

#[test]
fn a_stale_push_is_a_head_mismatch_and_no_stop() {
    let service = holding(2);
    let mut log = connect(&service);
    assert_eq!(
        log.push(0, &[approved(9, 0)]),
        Err(LogError::HeadMismatch { head_seq: 2 })
    );
    assert_eq!(log.take_stop(), None);
}

/// A push at base 0 that the service answers with a head mismatch carrying its first page.
fn stale_push(log: &mut RemoteLog<&FakeService>) -> Result<(), LogError> {
    log.push(0, &[approved(9, 0)]).map(drop)
}

#[test]
fn a_mismatch_with_a_known_epoch_entry_is_still_a_head_mismatch() {
    let service = holding(2);
    service.add_epoch(1, 2, chain().epoch_head_id().unwrap());
    let mut log = connect(&service);
    assert_eq!(
        stale_push(&mut log),
        Err(LogError::HeadMismatch { head_seq: 2 })
    );
    assert_eq!(log.take_stop(), None);
}

#[test]
fn a_mismatch_with_an_unknown_epoch_entry_is_chain_behind() {
    let service = holding(2);
    service.add_epoch(1, 2, [0x99; 32]);
    let mut log = connect(&service);
    assert_eq!(stale_push(&mut log), Err(LogError::ResponseLost));
    assert_eq!(log.take_stop(), Some(ServiceStop::ChainBehind));
}

#[test]
fn a_mismatch_that_requires_a_snapshot_is_too_far_behind() {
    let service = holding(2);
    service.floor.set(1);
    let mut log = connect(&service);
    assert_eq!(stale_push(&mut log), Err(LogError::ResponseLost));
    assert_eq!(log.take_stop(), Some(ServiceStop::TooFarBehind));
}

#[test]
fn voids_come_before_what_else_a_mismatch_says() {
    for floor in [0, 1] {
        let service = holding(2);
        service.add_epoch(1, 2, [0x99; 32]);
        service.floor.set(floor);
        service.voids.set(true);
        let mut log = connect(&service);
        assert_eq!(stale_push(&mut log), Err(LogError::ResponseLost));
        assert_eq!(log.take_stop(), Some(ServiceStop::VoidInLog), "{floor}");
    }
}

#[test]
fn another_envelope_under_an_accepted_identity_is_a_protocol_fork() {
    let service = FakeService::new(VAULT);
    let mut log = connect(&service);
    log.push(0, &[approved(1, 0)]).unwrap();
    assert_eq!(
        log.push(0, &[revised(1, 0, 1)]),
        Err(LogError::ProtocolFork)
    );
    assert_eq!(log.take_stop(), Some(ServiceStop::ProtocolFork));
}

#[test]
fn a_200_that_states_no_acceptance_is_not_one() {
    let service = FakeService::new(VAULT);
    let mut log = connect(&service);
    service.script(Script::Answer {
        status: 200,
        retry_after: None,
        body: json!({ "head_seq": "1", "results": [] }).to_string(),
    });
    assert_eq!(log.push(0, &[approved(1, 0)]), Err(LogError::ResponseLost));
    assert_eq!(log.take_stop(), Some(ServiceStop::BadAnswer));
}

#[test]
fn a_lost_answer_is_waiting_and_the_resend_is_replayed() {
    let service = FakeService::new(VAULT);
    let mut log = connect(&service);
    service.script(Script::LoseAnswer);
    assert_eq!(log.push(0, &[approved(1, 0)]), Err(LogError::ResponseLost));
    assert_eq!(
        log.take_stop(),
        Some(ServiceStop::Waiting { retry_after: None })
    );
    assert_eq!(log.push(0, &[approved(1, 0)]).unwrap()[0].seq, 1);
    assert_eq!(service.head_seq(), 1);
    let seen = service.seen.borrow();
    assert_eq!(seen[seen.len() - 1].body, seen[seen.len() - 2].body);
}

#[test]
fn a_later_success_clears_the_stop() {
    let service = holding(1);
    let mut log = connect(&service);
    service.script(Script::Lose);
    assert_eq!(log.pull(0), Err(LogError::ResponseLost));
    assert_eq!(seqs(&mut log, 0), vec![1]);
    assert_eq!(log.take_stop(), None);
}

#[derive(Clone, Copy, Debug)]
enum Call {
    Push,
    Pull,
    Ack,
}

const COMMON: &[ErrorCode] = &[
    ErrorCode::Unauthorized,
    ErrorCode::Forbidden,
    ErrorCode::DeviceRevoked,
    ErrorCode::MalformedRequest,
    ErrorCode::UnsupportedProtocol,
    ErrorCode::RateLimited,
    ErrorCode::InternalError,
    ErrorCode::ServiceUnavailable,
    ErrorCode::VaultNotFound,
];

const PUSH_ONLY: &[ErrorCode] = &[
    ErrorCode::WritesSuspended,
    ErrorCode::MalformedObject,
    ErrorCode::UnsupportedSuite,
    ErrorCode::ProtocolFork,
    ErrorCode::EpochRejected,
    ErrorCode::ArtifactMissing,
    ErrorCode::ArtifactBindingMismatch,
    ErrorCode::NonceTupleReused,
    ErrorCode::HeadMismatch,
    ErrorCode::QuotaExceeded,
    ErrorCode::PayloadTooLarge,
];

/// The `details` the protocol requires beside `code`, for a push of command 1.
fn details(code: ErrorCode) -> Value {
    let named = |accepted_seq: Option<&str>| {
        json!({
            "index": 0,
            "command_id": id_text(&command_id(1)),
            "accepted_seq": accepted_seq,
        })
    };
    match code {
        ErrorCode::UnsupportedProtocol => json!({ "supported": [2] }),
        ErrorCode::ProtocolFork => named(Some("1")),
        ErrorCode::MalformedObject | ErrorCode::EpochRejected | ErrorCode::NonceTupleReused => {
            named(None)
        }
        ErrorCode::TailTruncated => json!({
            "latest_snapshot": {
                "snapshot_id": id_text(&[0x77; 16]),
                "base_seq": "5",
                "key_epoch": "1",
            },
        }),
        // An envelope with no manifest cannot lack an artifact: the answer is not believable.
        ErrorCode::ArtifactMissing => json!({
            "index": 0,
            "key_epoch": "1",
            "missing": ["ab".repeat(32)],
        }),
        _ => json!({}),
    }
}

fn expected(call: Call, code: ErrorCode) -> ServiceStop {
    let allowed = COMMON.contains(&code)
        || match call {
            Call::Push => PUSH_ONLY.contains(&code),
            Call::Pull => code == ErrorCode::TailTruncated,
            Call::Ack => code == ErrorCode::AckBeyondHead,
        };
    match code {
        // Every 5xx code is registered for all three.
        _ if !allowed => ServiceStop::BadAnswer,
        ErrorCode::RateLimited | ErrorCode::InternalError | ErrorCode::ServiceUnavailable => {
            ServiceStop::Waiting {
                retry_after: Some(7),
            }
        }
        ErrorCode::UnsupportedProtocol | ErrorCode::UnsupportedSuite => ServiceStop::UpdateRequired,
        ErrorCode::WritesSuspended => ServiceStop::WritesSuspended,
        ErrorCode::ProtocolFork => ServiceStop::ProtocolFork,
        ErrorCode::TailTruncated => ServiceStop::TooFarBehind,
        // A head mismatch with no details, and the artifact case above.
        ErrorCode::HeadMismatch | ErrorCode::ArtifactMissing => ServiceStop::BadAnswer,
        other => ServiceStop::Denied(other.name()),
    }
}

#[test]
fn each_registry_code_of_push_pull_and_ack_maps_to_one_stop() {
    for call in [Call::Push, Call::Pull, Call::Ack] {
        for &code in ErrorCode::ALL {
            let service = holding(1);
            let mut log = connect(&service);
            service.script(Script::Answer {
                status: code.status(),
                retry_after: Some(7),
                body: error_body(code.name(), details(code)),
            });
            let error = match call {
                Call::Push => log.push(0, &[approved(1, 0)]).unwrap_err(),
                Call::Pull => log.pull(0).unwrap_err(),
                Call::Ack => log.ack(1).unwrap_err(),
            };
            let stop = expected(call, code);
            let wanted = if stop == ServiceStop::ProtocolFork {
                LogError::ProtocolFork
            } else {
                LogError::ResponseLost
            };
            assert_eq!(error, wanted, "{call:?} {}", code.name());
            assert_eq!(log.take_stop(), Some(stop), "{call:?} {}", code.name());
        }
    }
}

#[test]
fn a_429_carries_retry_after() {
    let service = holding(1);
    let mut log = connect(&service);
    service.refuse(429, "RateLimited", json!({}), Some(30));
    assert_pull_stop(
        &mut log,
        0,
        ServiceStop::Waiting {
            retry_after: Some(30),
        },
    );
}

#[test]
fn voids_in_a_page_a_mismatch_and_a_push_result_are_the_void_stop() {
    let service = holding(1);
    service.voids.set(true);
    let mut log = connect(&service);
    assert_pull_stop(&mut log, 0, ServiceStop::VoidInLog);
    assert_eq!(log.push(0, &[approved(2, 0)]), Err(LogError::ResponseLost));
    assert_eq!(log.take_stop(), Some(ServiceStop::VoidInLog));
    assert_eq!(log.push(1, &[approved(3, 1)]), Err(LogError::ResponseLost));
    assert_eq!(log.take_stop(), Some(ServiceStop::VoidInLog));
}

#[test]
fn ack_sends_the_exact_seq_and_the_answer_moves_nothing_local() {
    let service = holding(3);
    let mut log = connect(&service);
    service.script(Script::Answer {
        status: 200,
        retry_after: None,
        body: json!({ "last_ack_seq": "3" }).to_string(),
    });
    assert_eq!(log.ack(2), Ok(()));
    assert_eq!(
        service.seen.borrow().last().unwrap().body.as_deref(),
        Some(br#"{"seq":"2"}"#.as_slice())
    );
    // The next pull starts where the caller says, not where the answer did.
    assert_eq!(seqs(&mut log, 1), vec![2, 3]);
}

#[test]
fn the_batch_maximum_is_read_once() {
    let service = holding(1);
    service.batch_max.set(7);
    let mut log = connect(&service);
    assert_eq!(log.push_batch_max(), 7);
    service.batch_max.set(9);
    seqs(&mut log, 0);
    assert_eq!(log.push_batch_max(), 7);
    assert_eq!(service.count(Method::Get, "/info"), 1);
}

#[test]
fn a_failed_get_info_is_a_stop() {
    let service = FakeService::new(VAULT);
    service.script(Script::Lose);
    let stop = RemoteLog::connect(&service, Credential::new(TOKEN.to_owned()), &chain())
        .err()
        .unwrap();
    assert_eq!(stop, ServiceStop::Waiting { retry_after: None });
}

#[test]
fn no_credential_or_path_is_in_any_debug_text() {
    let service = holding(1);
    let mut log = connect(&service);
    service.refuse(401, "Unauthorized", json!({}), None);
    let error = log.pull(0).unwrap_err();
    let text = format!("{log:?} {error:?} {error} {:?}", log.take_stop());
    for secret in [TOKEN, "/vaults", "after_seq", "synthetic", &id_text(&VAULT)] {
        assert!(!text.contains(secret), "{secret} in {text}");
    }
    assert_eq!(
        service.seen.borrow().last().unwrap().bearer.as_deref(),
        Some(TOKEN)
    );
}
