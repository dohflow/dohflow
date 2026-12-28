//! `finance_kernel::sync_remote` over the wire-level fake in
//! `sync-client/tests/support/fake_service.rs`. The fake is test support, not the service.
//!
//! Envelopes are approved with a test-double opener (the bytes are not encrypted), because the
//! adapter only moves them. Nothing here says a receiver would accept one.

#[path = "../../sync-client/tests/support/fake_service.rs"]
mod fake_service;

// Read-only reuse of the founder chain, vault, witness and recording transport of
// `sync_cycle_contract`; not every item is used here.
#[allow(dead_code)]
mod cycle_fixture;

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

/// TEST DOUBLE: the "ciphertext" is the plaintext.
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
    revised_in(VAULT, n, base_seq, revision)
}

/// [`revised`] for another vault.
fn revised_in(vault_id: [u8; 16], n: u32, base_seq: u64, revision: u8) -> UploadApproved {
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
        vault_id,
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
        nonce_domain: NonceDomain::derive(&vault_id, 1, &fingerprint, OBJECT_ENVELOPE),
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

/// The order of local admission, settlement, fetch and refresh before a log is handed out. All
/// inputs are synthetic and the evidence store is a test double: a pass shows the order of the
/// calls, not that anything is durable, restart-safe or admitted for the app.
mod entry {
    use std::cell::{Cell, RefCell};
    use std::io::Cursor;

    use db_worker::sync_chain_refresh::ChainRefreshError;
    use db_worker::sync_epoch_map::{EpochMapEntry, VerifiedEpochMap};
    use db_worker::sync_genesis;
    use db_worker::sync_loop::{CycleService, ServiceStop};
    use db_worker::sync_push::{LogError, LogService};
    use db_worker::DbWorker;
    use finance_kernel::sync_remote::{
        enter, AdmissionFailed, Entered, EntryStop, EvidenceAdmission, LocalDevice,
    };
    use platform_mock::MockWitness;
    use serde_json::{json, Value};
    use sync_client::{Chain, ErrorCode, Method, Request, Response, Transport, TransportError};
    use vault_crypto::sync_counter::VerifiedStateGuard;
    use vault_crypto::sync_keys::DeviceKeys;

    use super::cycle_fixture::*;
    use super::error_body;

    /// TEST DOUBLE for the Part E admission. It keeps nothing on disk. Each save records how many
    /// map rows the vault held when it was asked.
    #[derive(Default)]
    struct Staging<'a> {
        worker: Option<&'a DbWorker>,
        unresolved: Cell<bool>,
        refuse_save: Cell<bool>,
        rows_at_save: RefCell<Vec<i64>>,
        releases: Cell<u32>,
        /// Run inside a save and inside a release, as something else using the vault would.
        on_stage: Option<Box<dyn Fn() + 'a>>,
        on_release: Option<Box<dyn Fn() + 'a>>,
    }

    impl<'a> Staging<'a> {
        fn over(worker: &'a DbWorker) -> Self {
            Self {
                worker: Some(worker),
                ..Self::default()
            }
        }

        fn saves(&self) -> usize {
            self.rows_at_save.borrow().len()
        }
    }

    impl EvidenceAdmission for Staging<'_> {
        fn unresolved(&self) -> Result<bool, AdmissionFailed> {
            Ok(self.unresolved.get())
        }

        fn stage(&self, _: &VerifiedEpochMap, _: &Chain) -> Result<(), AdmissionFailed> {
            if self.refuse_save.get() {
                return Err(AdmissionFailed);
            }
            let rows = self.worker.map_or(0, map_rows);
            self.rows_at_save.borrow_mut().push(rows);
            self.unresolved.set(true);
            if let Some(meanwhile) = &self.on_stage {
                meanwhile();
            }
            Ok(())
        }

        fn release(&self) -> Result<(), AdmissionFailed> {
            self.unresolved.set(false);
            self.releases.set(self.releases.get() + 1);
            if let Some(meanwhile) = &self.on_release {
                meanwhile();
            }
            Ok(())
        }
    }

    /// A published founder whose vault has a base, which is what arms it.
    fn armed() -> (Published, DbWorker) {
        let (vault, worker) = Published::new();
        worker.initialize_base_image(0).unwrap();
        (vault, worker)
    }

    fn founder(vault: &Published) -> LocalDevice<'_> {
        LocalDevice {
            device_id: FOUNDER_DEVICE,
            keys: &vault.founder.keys,
            epoch_key: &vault.founder.epoch_key,
            tag_secret: &vault.founder.tag_secret,
        }
    }

    fn enter_as<'p, T: Transport>(
        worker: &DbWorker,
        witness: &MockWitness,
        staging: &Staging<'_>,
        device: &LocalDevice<'_>,
        transport: T,
        permit: &'p dyn Fn() -> bool,
    ) -> Result<Entered<'p, T>, EntryStop> {
        enter(
            worker,
            witness,
            staging,
            device,
            transport,
            credential(),
            permit,
        )
    }

    /// The founder's entry with the permit given.
    fn stop_of(
        vault: &Published,
        worker: &DbWorker,
        staging: &Staging<'_>,
        service: &Service,
    ) -> Option<EntryStop> {
        enter_as(
            worker,
            &vault.witness,
            staging,
            &founder(vault),
            service,
            &|| true,
        )
        .err()
    }

    /// Put `rows` in the vault's map as trusted synthetic local state.
    fn hold(vault: &Published, worker: &DbWorker, rows: &[EpochMapEntry]) {
        refresh(worker, &vault.witness, &Service::serving(rows)).unwrap();
    }

    fn granted(vault: &Published) -> Vec<EpochMapEntry> {
        vault
            .founder
            .grant(&vault.genesis, &DeviceKeys::generate().unwrap(), 5)
    }

    #[test]
    fn an_unarmed_vault_an_off_permit_and_a_bad_mark_send_nothing() {
        let service = Service::default();

        // Published but with no base: not armed.
        let (vault, worker) = Published::new();
        let staging = Staging::default();
        assert_eq!(
            stop_of(&vault, &worker, &staging, &service),
            Some(EntryStop::NotSetUp)
        );

        // Armed, and no genesis or map at all.
        let (_dir, empty, _) = new_vault();
        empty.initialize_base_image(0).unwrap();
        assert_eq!(
            enter_as(
                &empty,
                &MockWitness::new(),
                &staging,
                &founder(&vault),
                &service,
                &|| true,
            )
            .err(),
            Some(EntryStop::NotSetUp)
        );

        // Armed, with a genesis that was never published.
        let (_dir, unpublished, vault_id) = new_vault();
        let (_, genesis) = Founder::new(vault_id);
        let witness = MockWitness::new();
        VerifiedStateGuard::new(&witness).begin(&vault_id).unwrap();
        unpublished
            .write_sync_state(|tx| {
                sync_genesis::persist(
                    tx,
                    &vault_id,
                    genesis[0].membership_record.as_deref().unwrap(),
                    &genesis[0].epoch_record,
                    "2026-12-28T00:00:00+00:00",
                )
            })
            .unwrap();
        unpublished.initialize_base_image(0).unwrap();
        assert_eq!(
            enter_as(
                &unpublished,
                &witness,
                &staging,
                &founder(&vault),
                &service,
                &|| true,
            )
            .err(),
            Some(EntryStop::NotSetUp)
        );

        let (vault, worker) = armed();
        assert_eq!(
            enter_as(
                &worker,
                &vault.witness,
                &staging,
                &founder(&vault),
                &service,
                &|| false,
            )
            .err(),
            Some(EntryStop::Off)
        );
        vault.witness.forget_mark(&vault.vault_id());
        assert_eq!(
            stop_of(&vault, &worker, &staging, &service),
            Some(EntryStop::Map(ROLLED_BACK))
        );

        assert!(service.requests().is_empty());
        assert_eq!(staging.saves(), 0);
    }

    #[test]
    fn a_grant_at_five_is_saved_then_committed_before_the_log_is_handed_out() {
        let (vault, worker) = armed();
        let rows = granted(&vault);
        let service = Service::serving(&rows);
        let staging = Staging::over(&worker);
        let permit = || true;

        let mut entered = enter_as(
            &worker,
            &vault.witness,
            &staging,
            &founder(&vault),
            &service,
            &permit,
        )
        .ok()
        .unwrap();

        assert_eq!(entered.map.entries(), rows.as_slice());
        assert_eq!(entered.map.state().key_epoch(), 1);
        assert!(entered.settled.promoted.is_empty() && entered.settled.pending.is_empty());
        assert_eq!(
            *staging.rows_at_save.borrow(),
            [0],
            "saved before the commit"
        );
        assert_eq!(staging.releases.get(), 1);
        assert_eq!(map_rows(&worker), 1);
        assert_eq!(vault.mark(), Some(mark_of(vault.vault_id(), &rows)));
        let requests = service.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0], (Method::Get, "/info".to_owned()));
        assert!(requests[1]
            .1
            .ends_with("/chain?after_version=0&after_ordinal=0"));

        // The log is over the refreshed chain: the new marker is known to it.
        let marker = record_id(&rows[1].epoch_record);
        service.queue_page(marker_page(5, false, &[(5, 2, marker)]));
        assert_eq!(entered.log.pull(5), Ok(Vec::new()));
    }

    #[test]
    fn unresolved_evidence_comes_before_settlement_and_any_request() {
        let (vault, worker) = armed();
        let rotated = vault.founder.rotate(&vault.genesis, 3);
        hold(&vault, &worker, &rotated);
        attempt(&worker, commitment(&vault, &rotated), 2, 1);
        let service = Service::serving(&rotated);
        let staging = Staging::default();
        staging.unresolved.set(true);

        assert_eq!(
            stop_of(&vault, &worker, &staging, &service),
            Some(EntryStop::Unresolved)
        );
        assert!(service.requests().is_empty());
        assert_eq!(worker.cutover_attempts().unwrap().len(), 1);
    }

    #[test]
    fn a_save_that_is_not_confirmed_means_nothing_is_judged() {
        let (vault, worker) = armed();
        let mark = vault.mark();
        let service = Service::serving(&granted(&vault));
        let staging = Staging::over(&worker);
        staging.refuse_save.set(true);

        assert_eq!(
            stop_of(&vault, &worker, &staging, &service),
            Some(EntryStop::NotSaved)
        );
        assert_eq!((map_rows(&worker), vault.mark()), (0, mark));
    }

    #[test]
    fn a_fork_stays_held_and_blocks_the_next_entry() {
        let (vault, worker) = armed();
        let rows = granted(&vault);
        hold(&vault, &worker, &rows);
        let held = (map_rows(&worker), vault.mark());
        // A rival grant with a key change above it: the fork is named, not the key change.
        let rival = vault.founder.rotate(&granted(&vault), 9);
        let staging = Staging::over(&worker);

        let stop = stop_of(&vault, &worker, &staging, &Service::serving(&rival));
        assert!(
            matches!(&stop, Some(EntryStop::Refresh(ChainRefreshError::Fork(fork))) if fork.halts_sync()),
            "{stop:?}"
        );
        assert_eq!((staging.saves(), staging.releases.get()), (1, 0));
        assert_eq!((map_rows(&worker), vault.mark()), held);

        let healthy = Service::serving(&rows);
        assert_eq!(
            stop_of(&vault, &worker, &staging, &healthy),
            Some(EntryStop::Unresolved)
        );
        assert!(healthy.requests().is_empty());
    }

    #[test]
    fn an_older_chain_is_released_and_a_later_entry_retries() {
        let (vault, worker) = armed();
        let rows = granted(&vault);
        hold(&vault, &worker, &rows);
        let staging = Staging::over(&worker);

        assert_eq!(
            stop_of(&vault, &worker, &staging, &Service::serving(&vault.genesis)),
            Some(EntryStop::Refresh(ChainRefreshError::Older))
        );
        assert_eq!((staging.saves(), staging.releases.get()), (1, 1));
        assert_eq!(
            stop_of(&vault, &worker, &staging, &Service::serving(&rows)),
            None
        );
    }

    #[test]
    fn a_suffix_that_changes_the_key_is_saved_and_not_installed() {
        let (vault, worker) = armed();
        let mark = vault.mark();
        let service = Service::serving(&vault.founder.rotate(&vault.genesis, 3));
        let staging = Staging::over(&worker);

        assert_eq!(
            stop_of(&vault, &worker, &staging, &service),
            Some(EntryStop::KeyChange)
        );
        assert_eq!((staging.saves(), staging.releases.get()), (1, 0));
        assert_eq!((map_rows(&worker), vault.mark()), (0, mark));
    }

    /// A chain answer whose second epoch record is labelled with a key epoch it does not name.
    fn mislabelled(rows: &[EpochMapEntry]) -> Service {
        let mut answer = chain_json(rows);
        answer["epochs"][1]["key_epoch"] = json!("9");
        let service = Service::default();
        service.serve_json(&answer);
        service
    }

    #[test]
    fn a_wrong_key_epoch_label_is_neither_adopted_nor_released() {
        let (vault, worker) = armed();
        let mark = vault.mark();
        let service = mislabelled(&granted(&vault));
        let staging = Staging::over(&worker);

        assert_eq!(
            stop_of(&vault, &worker, &staging, &service),
            Some(EntryStop::Service(ServiceStop::BadAnswer))
        );
        assert_eq!((staging.saves(), staging.releases.get()), (1, 0));
        assert_eq!((map_rows(&worker), vault.mark()), (0, mark));
    }

    #[test]
    fn a_mislabelled_rival_is_still_a_fork() {
        let (vault, worker) = armed();
        hold(&vault, &worker, &granted(&vault));
        let held = (map_rows(&worker), vault.mark());
        let staging = Staging::over(&worker);

        let stop = stop_of(&vault, &worker, &staging, &mislabelled(&granted(&vault)));
        assert!(
            matches!(&stop, Some(EntryStop::Refresh(ChainRefreshError::Fork(_)))),
            "{stop:?}"
        );
        assert_eq!((staging.saves(), staging.releases.get()), (1, 0));
        assert_eq!((map_rows(&worker), vault.mark()), held);
    }

    /// Installs `rows` in the vault while the chain request is out.
    struct Meddling<'a> {
        service: &'a Service,
        vault: &'a Published,
        worker: &'a DbWorker,
        rows: &'a [EpochMapEntry],
    }

    impl Transport for Meddling<'_> {
        fn send(&self, request: &Request<'_>) -> Result<Response<'_>, TransportError> {
            if request.path.contains("/chain?") {
                hold(self.vault, self.worker, self.rows);
            }
            self.service.send(request)
        }
    }

    /// The saved map is genesis alone, so it could not reproduce a fork against the grant that
    /// arrived meanwhile: nothing is judged.
    #[test]
    fn a_map_that_moves_during_the_fetch_is_not_judged() {
        let (vault, worker) = armed();
        let ours = granted(&vault);
        let service = Service::serving(&granted(&vault));
        let staging = Staging::over(&worker);
        let meddling = Meddling {
            service: &service,
            vault: &vault,
            worker: &worker,
            rows: &ours,
        };

        assert_eq!(
            enter_as(
                &worker,
                &vault.witness,
                &staging,
                &founder(&vault),
                meddling,
                &|| true,
            )
            .err(),
            Some(EntryStop::Changed)
        );
        assert_eq!((staging.saves(), staging.releases.get()), (1, 0));
        assert_eq!(map_rows(&worker), 1);
        assert_eq!(vault.mark(), Some(mark_of(vault.vault_id(), &ours)));
    }

    #[test]
    fn a_map_that_moves_before_the_handout_gives_no_log() {
        let (vault, worker) = armed();
        let rows = granted(&vault);
        let rotated = vault.founder.rotate(&rows, 9);
        let service = Service::serving(&rows);
        let mut staging = Staging::over(&worker);
        staging.on_release = Some(Box::new(|| hold(&vault, &worker, &rotated)));

        assert_eq!(
            stop_of(&vault, &worker, &staging, &service),
            Some(EntryStop::Changed)
        );
        assert_eq!(staging.releases.get(), 1);
    }

    /// The attempt appears after the first settlement has run, so only the second can report it.
    #[test]
    fn settlement_runs_again_after_the_refresh() {
        let (vault, worker) = armed();
        let service = Service::serving(&granted(&vault));
        let mut staging = Staging::over(&worker);
        staging.on_stage = Some(Box::new(|| attempt(&worker, [0x5a; 32], 2, 1)));
        let permit = || true;

        let entered = enter_as(
            &worker,
            &vault.witness,
            &staging,
            &founder(&vault),
            &service,
            &permit,
        )
        .ok()
        .unwrap();

        assert_eq!(entered.settled.pending, vec![([0x5a; 32], 2)]);
    }

    /// Answers a push with a head mismatch that carries `entries`.
    struct Mismatching<'a> {
        service: &'a Service,
        answer: &'a RefCell<Value>,
    }

    impl Transport for Mismatching<'_> {
        fn send(&self, request: &Request<'_>) -> Result<Response<'_>, TransportError> {
            if request.method != Method::Post {
                return self.service.send(request);
            }
            let details = self.answer.borrow().clone();
            Ok(Response {
                status: ErrorCode::HeadMismatch.status(),
                retry_after: None,
                body: Box::new(Cursor::new(
                    error_body(ErrorCode::HeadMismatch.name(), details).into_bytes(),
                )),
            })
        }
    }

    /// The grant is row 2 at position 5. A marker that names it anywhere else is refused, on a
    /// pull and on a head mismatch.
    #[test]
    fn an_entered_log_holds_each_marker_to_the_maps_ordinal_and_position() {
        let (vault, worker) = armed();
        let rows = granted(&vault);
        let service = Service::serving(&rows);
        let answer = RefCell::new(Value::Null);
        let permit = || true;
        let mut log = enter_as(
            &worker,
            &vault.witness,
            &Staging::default(),
            &founder(&vault),
            Mismatching {
                service: &service,
                answer: &answer,
            },
            &permit,
        )
        .ok()
        .unwrap()
        .log;
        let grant = record_id(&rows[1].epoch_record);

        // (position, ordinal, record id, the stop). The first is repeated: a boundary repeat.
        for (position, ordinal, id, stop) in [
            (5, 2, grant, None),
            (5, 2, grant, None),
            (5, 7, grant, Some(ServiceStop::BadAnswer)),
            (6, 2, grant, Some(ServiceStop::BadAnswer)),
            (5, 2, [0x99; 32], Some(ServiceStop::ChainBehind)),
        ] {
            let marker = [(position, ordinal, id)];

            service.queue_page(marker_page(position, false, &marker));
            let pulled = match stop {
                None => Ok(Vec::new()),
                Some(_) => Err(LogError::ResponseLost),
            };
            assert_eq!(log.pull(position), pulled, "{position} {ordinal}");
            assert_eq!(log.take_stop(), stop, "{position} {ordinal}");

            let entry = marker_page(position, false, &marker)["entries"][0].clone();
            *answer.borrow_mut() = json!({
                "head_seq": position.to_string(),
                "floor_seq": "0",
                "accepted": [],
                "entries": [
                    {
                        "type": "envelope",
                        "seq": position.to_string(),
                        "envelope": "eA",
                        "artifact_manifest": [],
                    },
                    entry,
                ],
                "has_more": false,
                "snapshot_required": false,
            });
            let base = position - 1;
            let envelope = super::revised_in(vault.vault_id(), 9, base, 0);
            let pushed = match stop {
                None => LogError::HeadMismatch { head_seq: position },
                Some(_) => LogError::ResponseLost,
            };
            assert_eq!(
                log.push(base, &[envelope]).err(),
                Some(pushed),
                "{position} {ordinal}"
            );
            assert_eq!(log.take_stop(), stop, "{position} {ordinal}");
        }
    }

    fn commitment(vault: &Published, rows: &[EpochMapEntry]) -> [u8; 32] {
        state_of(vault.vault_id(), rows)
            .epoch_key_commitment(2)
            .unwrap()
    }

    /// The row a cutover leaves behind when its answer is lost. `n` keeps the ids apart.
    fn attempt(worker: &DbWorker, commitment: [u8; 32], key_epoch: u64, n: u8) {
        let commitment: String = commitment.iter().map(|b| format!("{b:02x}")).collect();
        sql(
            worker,
            &format!(
                "INSERT INTO sync_cutover_artifacts
                     (attempt_commitment, key_epoch, sync_artifact_id, ciphertext_sha256, kind,
                      logical_id, transport_plaintext_sha256, logical_metadata)
                 VALUES (X'{commitment}', {key_epoch}, X'{id}', zeroblob(32), 1, X'{logical}',
                         zeroblob(32), X'00')",
                id = format!("{n:02x}").repeat(32),
                logical = format!("{n:02x}").repeat(16),
            ),
        );
    }

    /// The ids of the promoted artifacts, in hex.
    fn promoted(worker: &DbWorker) -> Vec<String> {
        let connection = worker.read_connection().unwrap();
        let mut statement = connection
            .prepare("SELECT hex(sync_artifact_id) FROM sync_artifacts ORDER BY 1")
            .unwrap();
        let ids = statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        ids
    }

    /// The map already holds the rotation; custody still has the old key. The attempts settle
    /// from the vault alone, once, and the entry then holds before any request.
    #[test]
    fn a_lost_reply_is_settled_once_from_local_state_across_reopen() {
        let (vault, worker) = armed();
        let rotated = vault.founder.rotate(&vault.genesis, 3);
        hold(&vault, &worker, &rotated);
        let installed = commitment(&vault, &rotated);
        attempt(&worker, installed, 2, 1);
        attempt(&worker, [0x5a; 32], 2, 2);
        attempt(&worker, [0x6b; 32], 3, 3);
        drop(worker);

        let service = Service::serving(&rotated);
        for _ in 0..2 {
            let worker = vault.open();
            let staging = Staging::default();
            assert_eq!(
                stop_of(&vault, &worker, &staging, &service),
                Some(EntryStop::KeyMismatch)
            );
            assert_eq!(
                promoted(&worker),
                vec!["01".repeat(32)],
                "the installed one, once"
            );
            assert_eq!(
                worker.cutover_attempts().unwrap(),
                vec![([0x6b; 32], 3)],
                "the loser is gone and the absent one is pending"
            );
        }
        assert!(service.requests().is_empty());
    }

    #[test]
    fn a_revoked_or_unknown_device_sends_nothing() {
        let (vault, worker) = armed();
        let joiner = DeviceKeys::generate().unwrap();
        let joined = vault.founder.grant(&vault.genesis, &joiner, 5);
        hold(&vault, &worker, &vault.founder.revoke(&joined, 9));
        let service = Service::default();
        let staging = Staging::default();

        for device_id in [SECOND_DEVICE, FOUNDER_DEVICE] {
            // The revoked device, then the founder's id under keys that are not its own.
            let device = LocalDevice {
                device_id,
                keys: &joiner,
                epoch_key: &vault.founder.epoch_key,
                tag_secret: &vault.founder.tag_secret,
            };
            assert_eq!(
                enter_as(
                    &worker,
                    &vault.witness,
                    &staging,
                    &device,
                    &service,
                    &|| true
                )
                .err(),
                Some(EntryStop::NotAuthorized)
            );
        }
        assert!(service.requests().is_empty());
    }

    /// Answers `getInfo` and refuses the chain as a revoked device's.
    struct Revoking<'a>(&'a Service);

    impl Transport for Revoking<'_> {
        fn send(&self, request: &Request<'_>) -> Result<Response<'_>, TransportError> {
            if request.path == "/info" {
                return self.0.send(request);
            }
            Ok(Response {
                status: ErrorCode::DeviceRevoked.status(),
                retry_after: None,
                body: Box::new(Cursor::new(
                    error_body(ErrorCode::DeviceRevoked.name(), json!({})).into_bytes(),
                )),
            })
        }
    }

    #[test]
    fn a_denied_fetch_is_a_named_stop_and_judges_nothing() {
        let (vault, worker) = armed();
        let service = Service::default();
        let staging = Staging::default();

        assert_eq!(
            enter_as(
                &worker,
                &vault.witness,
                &staging,
                &founder(&vault),
                Revoking(&service),
                &|| true,
            )
            .err(),
            Some(EntryStop::Service(ServiceStop::Denied("DeviceRevoked")))
        );
        assert_eq!(staging.saves(), 0);
    }

    #[test]
    fn the_permit_is_asked_before_every_request_and_one_refusal_holds() {
        // Refused at the question numbered `refused_at` only.
        for refused_at in [1, 2, 3] {
            let (vault, worker) = armed();
            let service = Service::serving(&vault.genesis);
            let staging = Staging::default();
            let asked = Cell::new(0);
            let permit = || {
                asked.set(asked.get() + 1);
                asked.get() != refused_at
            };

            let entered = enter_as(
                &worker,
                &vault.witness,
                &staging,
                &founder(&vault),
                &service,
                &permit,
            );

            if refused_at < 3 {
                assert_eq!(entered.err(), Some(EntryStop::Off));
                assert_eq!(staging.saves(), 0);
            } else {
                let mut log = entered.ok().unwrap().log;
                for _ in 0..2 {
                    assert_eq!(log.pull(0), Err(LogError::ResponseLost));
                }
            }
            assert_eq!(service.requests().len(), refused_at - 1);
        }
    }
}
