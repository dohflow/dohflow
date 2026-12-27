use std::cell::{Cell, RefCell};
use std::io::{self, Read};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde_json::{json, Value};
use sync_client::{
    AccountCredential, Caller, ClientError, Credential, ErrorCode, InvalidRequest, Method,
    ObjectMethod, ObjectRequest, ObjectResponse, ObjectTransport, Request, Response, SyncClient,
    Transport, TransportError, DEFAULT_RESPONSE_BYTES, PAGE_RESPONSE_BYTES, STATUS_RESPONSE_BYTES,
};
use sync_core::artifact::{ArtifactId, MAX_ARTIFACT_CONTAINER, MAX_CLOSURE_SIDECAR_LEN};
use sync_core::header::{
    encode_container, BindingCommitment, ClearHeader, Fingerprint, ManifestCommitment, NonceDomain,
    ObjectKind,
};
use sync_core::membership::{EpochBody, Reason, SignedRecord};

const VAULT: [u8; 16] = [1; 16];
const DEVICE: [u8; 16] = [2; 16];
const SNAPSHOT: [u8; 16] = [3; 16];
const ARTIFACT: [u8; 32] = [4; 32];
const TYPED_ARTIFACT: ArtifactId = ArtifactId::from_derived(ARTIFACT);
const SNAPSHOT_MAX: u64 = 1_073_742_137;

struct Fake {
    status: u16,
    bytes: Vec<u8>,
    fill: u64,
    drawn: Cell<u64>,
    eof: Cell<u32>,
    dropped: Cell<u32>,
    calls: RefCell<Vec<Seen>>,
    lose_first: bool,
    fail_at: Option<u64>,
    declared: Option<u64>,
}

#[derive(PartialEq, Eq)]
struct Seen {
    method: &'static str,
    path: String,
    bearer: Option<String>,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
}

impl Fake {
    fn bytes(status: u16, bytes: Vec<u8>) -> Self {
        Self {
            status,
            bytes,
            fill: 0,
            drawn: Cell::new(0),
            eof: Cell::new(0),
            dropped: Cell::new(0),
            calls: RefCell::new(Vec::new()),
            lose_first: false,
            fail_at: None,
            declared: None,
        }
    }

    fn record(
        &self,
        method: &'static str,
        path: &str,
        bearer: Option<&str>,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<(), TransportError> {
        self.calls.borrow_mut().push(Seen {
            method,
            path: path.into(),
            bearer: bearer.map(str::to_owned),
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect(),
            body: body.map(<[u8]>::to_vec),
        });
        self.drawn.set(0);
        if self.lose_first && self.calls.borrow().len() == 1 {
            return Err(TransportError::NoAnswer);
        }
        Ok(())
    }

    fn json(status: u16, value: &Value) -> Self {
        Self::bytes(status, serde_json::to_vec(value).unwrap())
    }

    fn fill(status: u16, len: u64) -> Self {
        Self {
            fill: len,
            ..Self::bytes(status, Vec::new())
        }
    }
}

struct Body<'a>(&'a Fake);

impl Read for Body<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let fake = self.0;
        let offset = fake.drawn.get();
        if fake.fail_at == Some(offset) {
            return Err(io::Error::other("synthetic-io-sentinel"));
        }
        let available = ((fake.bytes.len() as u64 + fake.fill) - offset)
            .min(fake.fail_at.map_or(u64::MAX, |at| at - offset));
        let n = available.min(out.len() as u64) as usize;
        if n == 0 && !out.is_empty() {
            fake.eof.set(fake.eof.get() + 1);
        }
        let prefix = (fake.bytes.len() as u64)
            .saturating_sub(offset)
            .min(n as u64) as usize;
        if prefix != 0 {
            out[..prefix].copy_from_slice(&fake.bytes[offset as usize..offset as usize + prefix]);
        }
        out[prefix..n].fill(0x20);
        fake.drawn.set(offset + n as u64);
        Ok(n)
    }
}

impl Drop for Body<'_> {
    fn drop(&mut self) {
        self.0.dropped.set(self.0.dropped.get() + 1);
    }
}

impl Transport for &Fake {
    fn send(&self, request: &Request<'_>) -> Result<Response<'_>, TransportError> {
        self.record(
            match request.method {
                Method::Get => "GET",
                Method::Post => "POST",
            },
            request.path,
            request.bearer,
            request.headers,
            request.body,
        )?;
        Ok(Response {
            status: self.status,
            retry_after: Some(9),
            body: Box::new(Body(self)),
        })
    }
}

impl ObjectTransport for &Fake {
    fn open<'a>(
        &'a self,
        request: &ObjectRequest<'_>,
    ) -> Result<ObjectResponse<'a>, TransportError> {
        self.record(
            match request.method {
                ObjectMethod::Get => "GET",
                ObjectMethod::Put => "PUT",
            },
            request.path,
            request.bearer,
            request.headers,
            request.body,
        )?;
        Ok(ObjectResponse {
            status: self.status,
            retry_after: Some(9),
            declared_len: self.declared,
            body: Box::new(Body(self)),
        })
    }
}

fn device() -> Credential {
    Credential::new("synthetic-device".into())
}
fn account() -> AccountCredential {
    AccountCredential::new("synthetic-account".into())
}
fn digest(bytes: [u8; 32]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn uuid(bytes: [u8; 16]) -> String {
    uuid::Uuid::from_bytes(bytes).to_string()
}

#[test]
fn reading_stops_at_the_bound() {
    let credential = device();
    for (kind, cap) in [
        (0, SNAPSHOT_MAX),
        (1, MAX_CLOSURE_SIDECAR_LEN as u64),
        (2, MAX_ARTIFACT_CONTAINER as u64),
        (3, DEFAULT_RESPONSE_BYTES),
    ] {
        for excess in [0, 1] {
            // Arbitrary octets are valid here; verification belongs to the engine. For a
            // refusal the valid JSON is followed by whitespace right up to the bound.
            let fake = if kind == 3 {
                let mut fake = Fake::json(
                    404,
                    &json!({"error":{"code":"ArtifactNotFound","details":{}}}),
                );
                fake.fill = cap + excess - fake.bytes.len() as u64;
                fake
            } else {
                Fake::fill(200, cap + excess)
            };
            let client = SyncClient::new(&fake);
            if kind == 0 {
                let mut reader = client.get_snapshot(&credential, &VAULT, &SNAPSHOT).unwrap();
                assert_eq!(fake.drawn.get(), 0);
                let result = io::copy(&mut reader, &mut io::sink());
                if excess == 0 {
                    assert_eq!(result.unwrap(), cap);
                } else {
                    let error = result.unwrap_err();
                    assert_eq!(
                        error
                            .get_ref()
                            .and_then(|e| e.downcast_ref::<ClientError>()),
                        Some(&ClientError::ResponseTooLarge)
                    );
                    assert!(reader.read(&mut [0; 1]).is_err());
                }
            } else {
                let result = if kind == 1 {
                    client.get_snapshot_closure(&credential, &VAULT, &SNAPSHOT)
                } else {
                    client.get_artifact(&credential, &VAULT, &ARTIFACT, 1)
                };
                if excess != 0 {
                    assert_eq!(result.err(), Some(ClientError::ResponseTooLarge));
                } else if kind == 3 {
                    assert!(
                        matches!(result, Err(ClientError::Service(e)) if e.code == ErrorCode::ArtifactNotFound)
                    );
                } else {
                    assert_eq!(result.unwrap().len() as u64, cap);
                }
            }
            assert_eq!(fake.drawn.get(), cap + excess);
            assert_eq!(fake.eof.get(), u32::from(excess == 0));
            assert_eq!(fake.dropped.get(), 1);
        }
    }
}

#[test]
fn created_is_the_status_and_nothing_else() {
    for status in [200, 201] {
        let expected = status == 201;
        let fx = Fixtures::new();
        for (op, answer) in fx.creators() {
            let mut answer = answer;
            answer["created"] = json!(!expected);
            let fake = Fake::json(status, &answer);
            assert_eq!(fx.invoke(&fake, op).unwrap(), Some(expected));
        }
    }
}

#[test]
fn errors_outside_an_operations_row_are_bad_responses() {
    let fx = Fixtures::new();
    for op in OPS {
        for &code in ErrorCode::ALL {
            let details = fx.error_details(op, code);
            let body = json!({"error":{"code":code.name(),"details":details}});
            let status = code.status();
            let fake = Fake::json(status, &body);
            let result = fx.invoke(&fake, op);
            if listed(op, code) {
                let accepted = match (code, result) {
                    (ErrorCode::HeadMismatch, Err(ClientError::StaleHead)) => true,
                    (
                        ErrorCode::ReplicaHalted,
                        Err(ClientError::ReplicaHalted { stopped_at: 7 }),
                    ) => true,
                    (
                        ErrorCode::ArtifactMissing,
                        Err(ClientError::MissingArtifacts { missing, .. }),
                    ) => missing == [ARTIFACT],
                    (
                        ErrorCode::PayloadTooLarge,
                        Err(ClientError::SingleRequestLimit { max_bytes: 313 }),
                    ) => op == Op::Stage,
                    (expected, Err(ClientError::Service(e))) => {
                        e.code == expected && e.retry_after == Some(9)
                    }
                    _ => false,
                };
                assert!(accepted, "{}: {}", op.name(), code.name());
            } else {
                assert_eq!(
                    result,
                    Err(ClientError::BadResponse {
                        status,
                        retry_after: Some(9)
                    })
                );
            }
            // A recognized code at the wrong HTTP status is not a typed refusal.
            let wrong = if status == 400 { 403 } else { 400 };
            let fake = Fake::json(wrong, &body);
            assert_eq!(
                fx.invoke(&fake, op),
                Err(ClientError::BadResponse {
                    status: wrong,
                    retry_after: Some(9)
                })
            );
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Chain,
    Install,
    Claim,
    Stage,
    Publish,
    Latest,
    Snapshot,
    StageClosure,
    Closure,
    Put,
    Artifact,
    Status,
}
const OPS: [Op; 12] = [
    Op::Chain,
    Op::Install,
    Op::Claim,
    Op::Stage,
    Op::Publish,
    Op::Latest,
    Op::Snapshot,
    Op::StageClosure,
    Op::Closure,
    Op::Put,
    Op::Artifact,
    Op::Status,
];
const CLOSURE: [u8; 32] = ARTIFACT;
const CONTAINER: [u8; 30] = [0xee; 30]; // opaque bytes here: frame verification is not this lane
const PROOF: [u8; 64] = [0x77; 64];

impl Op {
    fn creator(self) -> bool {
        matches!(
            self,
            Self::Install | Self::Stage | Self::StageClosure | Self::Put
        )
    }
    fn octets(self) -> bool {
        matches!(self, Self::Snapshot | Self::Closure | Self::Artifact)
    }
    fn account(self) -> bool {
        matches!(
            self,
            Self::Install | Self::Claim | Self::Stage | Self::StageClosure | Self::Put
        )
    }
    fn name(self) -> &'static str {
        match self {
            Self::Chain => "getChain",
            Self::Install => "installEpoch",
            Self::Claim => "claimCredential",
            Self::Stage => "stageSnapshot",
            Self::Publish => "publishSnapshot",
            Self::Latest => "getLatestSnapshot",
            Self::Snapshot => "getSnapshot",
            Self::StageClosure => "stageSnapshotClosure",
            Self::Closure => "getSnapshotClosure",
            Self::Put => "putArtifact",
            Self::Artifact => "getArtifact",
            Self::Status => "getArtifactStatus",
        }
    }
}

// Independent allow-list, read from the pinned machine-readable protocol, not client logic.
fn listed(op: Op, code: ErrorCode) -> bool {
    if matches!(
        code,
        ErrorCode::Unauthorized
            | ErrorCode::Forbidden
            | ErrorCode::DeviceRevoked
            | ErrorCode::MalformedRequest
            | ErrorCode::UnsupportedProtocol
            | ErrorCode::RateLimited
            | ErrorCode::InternalError
            | ErrorCode::ServiceUnavailable
    ) {
        return true;
    }
    let doc: Value = serde_json::from_str(include_str!(
        "../../../docs/architecture/sync-service-protocol.json"
    ))
    .unwrap();
    let row = doc["operations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["op"] == op.name())
        .unwrap();
    row["errors"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == code.name())
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

struct Fixtures {
    device: Credential,
    account: AccountCredential,
    membership: SignedRecord,
    epoch: SignedRecord,
    grant_membership: SignedRecord,
    grant: SignedRecord,
    snapshot: Vec<u8>,
}

fn member(version: u64, previous: Option<[u8; 32]>) -> SignedRecord {
    use sync_core::membership::{Action, MembershipBody, KEM_ID, SUITE_ID};
    let body = MembershipBody {
        suite_id: SUITE_ID,
        kem_id: KEM_ID,
        vault_id: VAULT,
        version,
        prev_id: previous,
        action: Action::Add,
        signer_fingerprint: Fingerprint::from_derived([0xa1; 32]),
        device_id: if version == 1 { DEVICE } else { [9; 16] },
        ed25519_pk: [2; 32],
        kem_public_key: [3; 32],
        issued_at: 10,
    }
    .encode()
    .unwrap();
    SignedRecord {
        body,
        signature: [0x11; 64],
    }
}

fn epoch(
    reason: Reason,
    vault: [u8; 16],
    head: [u8; 32],
    previous: Option<[u8; 32]>,
) -> SignedRecord {
    use sync_core::membership::{KEM_ID, SUITE_ID};
    let body = EpochBody {
        suite_id: SUITE_ID,
        kem_id: KEM_ID,
        vault_id: vault,
        key_epoch: 1,
        reason,
        membership_head: head,
        prev_epoch_id: previous,
        key_commitment_ke: [7; 32],
        key_commitment_s: [8; 32],
        sealer_fingerprint: Fingerprint::from_derived([0xa1; 32]),
        recipients: Vec::new(),
    }
    .encode()
    .unwrap();
    SignedRecord {
        body,
        signature: [0x22; 64],
    }
}

fn snapshot(vault: [u8; 16], id: [u8; 16], key_epoch: u64) -> Vec<u8> {
    let header = ClearHeader {
        vault_id: vault,
        key_epoch,
        object_id: id,
        device_id: DEVICE,
        device_key_fingerprint: Fingerprint::from_derived([0xa1; 32]),
        nonce_domain: NonceDomain::from_derived([5; 4]),
        invocation_counter: 1,
        base_seq: 0,
        payload_schema_version: 1,
        engine_version: "0.1.0".into(),
        schema_version: 1,
        object: ObjectKind::Snapshot {
            artifact_manifest_commitment: ManifestCommitment::from_derived([6; 32]),
            artifact_binding_commitment: BindingCommitment::from_derived([7; 32]),
        },
    };
    encode_container(&header, &[0x33; 32]).unwrap()
}

impl Fixtures {
    fn new() -> Self {
        let membership = member(1, None);
        let first = epoch(Reason::Genesis, VAULT, membership.id(), None);
        let grant_membership = member(2, Some(membership.id()));
        let grant = epoch(
            Reason::Grant,
            VAULT,
            grant_membership.id(),
            Some(first.id()),
        );
        Self {
            device: device(),
            account: account(),
            membership,
            epoch: first,
            grant_membership,
            grant,
            snapshot: snapshot(VAULT, SNAPSHOT, 1),
        }
    }

    fn invoke(&self, fake: &Fake, op: Op) -> Result<Option<bool>, ClientError> {
        let client = SyncClient::new(fake);
        let d = &self.device;
        let a = Caller::Account(&self.account);
        match op {
            Op::Chain => client.get_chain(d, &VAULT, 0, 0).map(|_| None),
            Op::Install => client
                .install_epoch(
                    a,
                    &VAULT,
                    Some(&self.membership.encode().unwrap()),
                    &self.epoch.encode().unwrap(),
                    Some((&SNAPSHOT, 0)),
                    &[ARTIFACT],
                )
                .map(|v| Some(v.created)),
            Op::Claim => client
                .claim_credential(&self.account, &VAULT, &DEVICE, -17, &PROOF)
                .map(|_| None),
            Op::Stage => client
                .stage_snapshot(a, &VAULT, &SNAPSHOT, &self.snapshot, None)
                .map(|v| Some(v.created)),
            Op::Publish => client
                .publish_snapshot(d, &VAULT, &SNAPSHOT, 17, &[ARTIFACT])
                .map(|_| None),
            Op::Latest => client.get_latest_snapshot(d, &VAULT).map(|_| None),
            Op::Snapshot => client.get_snapshot(d, &VAULT, &SNAPSHOT).map(|_| None),
            Op::StageClosure => client
                .stage_snapshot_closure(a, &VAULT, &SNAPSHOT, &CLOSURE)
                .map(|v| Some(v.created)),
            Op::Closure => client
                .get_snapshot_closure(d, &VAULT, &SNAPSHOT)
                .map(|_| None),
            Op::Put => client
                .put_artifact(a, &VAULT, &TYPED_ARTIFACT, 1, &CONTAINER)
                .map(|v| Some(v.created)),
            Op::Artifact => client.get_artifact(d, &VAULT, &ARTIFACT, 1).map(|_| None),
            Op::Status => client
                .get_artifact_status(d, &VAULT, 1, &[TYPED_ARTIFACT])
                .map(|_| None),
        }
    }

    fn chain_answer(&self) -> Value {
        json!({"membership_head":digest(self.grant_membership.id()),"membership":[
            {"version":"1","record":b64(&self.membership.encode().unwrap())}, {"version":"2","record":b64(&self.grant_membership.encode().unwrap())}],
            "epochs":[{"ordinal":"1","position":"0","key_epoch":"1","record":b64(&self.epoch.encode().unwrap())},
                {"ordinal":"2","position":"17","key_epoch":"1","record":b64(&self.grant.encode().unwrap())}]})
    }

    fn install_answer(&self, grant: bool) -> Value {
        let (membership, epoch, ordinal, at) = if grant {
            (&self.grant_membership, &self.grant, "2", "17")
        } else {
            (&self.membership, &self.epoch, "1", "0")
        };
        json!({"key_epoch":"1","ordinal":ordinal,"position":at,"membership_head":digest(membership.id()),"epoch_record_id":digest(epoch.id())})
    }

    fn answer(&self, op: Op) -> Value {
        match op {
            Op::Chain => self.chain_answer(),
            Op::Install => self.install_answer(false),
            Op::Claim => {
                json!({"device_id":uuid(DEVICE),"credential":"claim-secret-sentinel","expires_at":null})
            }
            Op::Stage => {
                json!({"snapshot_id":uuid(SNAPSHOT),"size":self.snapshot.len().to_string()})
            }
            Op::Publish => json!({"snapshot_id":uuid(SNAPSHOT),"base_seq":"17","key_epoch":"1"}),
            Op::Latest => {
                json!({"snapshot_id":uuid(SNAPSHOT),"base_seq":"17","key_epoch":"1","size":"191","artifact_count":"1","artifact_manifest":[digest(ARTIFACT)]})
            }
            Op::StageClosure => json!({"snapshot_id":uuid(SNAPSHOT),"artifact_count":"1"}),
            Op::Put => {
                json!({"artifact_id":digest(ARTIFACT),"key_epoch":"1","ciphertext_length":"16","ciphertext_sha256":digest([5;32])})
            }
            Op::Status => {
                json!({"artifacts":[{"artifact_id":digest(ARTIFACT),"present":true,"pinned":true,"ciphertext_length":"16","ciphertext_sha256":digest([5;32])}]})
            }
            _ => unreachable!(),
        }
    }

    fn successful(&self, op: Op, status: u16) -> Fake {
        if op.octets() {
            Fake::bytes(status, vec![0xdd; 32])
        } else {
            Fake::json(status, &self.answer(op))
        }
    }

    fn creators(&self) -> impl Iterator<Item = (Op, Value)> + '_ {
        OPS.into_iter()
            .filter(|op| op.creator())
            .map(|op| (op, self.answer(op)))
    }

    fn error_details(&self, op: Op, code: ErrorCode) -> Value {
        match code {
            ErrorCode::ReplicaHalted => json!({"stopped_at":"7"}),
            ErrorCode::ArtifactMissing if op == Op::Install => {
                json!({"key_epoch":"1","missing":[digest(ARTIFACT)]})
            }
            ErrorCode::ArtifactMissing => json!({"missing":[digest(ARTIFACT)]}),
            ErrorCode::PayloadTooLarge => json!({"single_request_max_bytes":"313"}),
            ErrorCode::UnsupportedProtocol => json!({"supported":[2]}),
            _ => json!({}),
        }
    }

    fn expected_request(&self, op: Op) -> (&'static str, String, Option<Vec<u8>>) {
        let v = uuid(VAULT);
        let s = uuid(SNAPSHOT);
        let a = digest(ARTIFACT);
        let (method, suffix, wire, octets) = match op {
            Op::Chain => (
                "GET",
                "chain?after_version=0&after_ordinal=0".into(),
                None,
                None,
            ),
            Op::Install => (
                "POST",
                "epochs".into(),
                Some(
                    json!({"membership_record":b64(&self.membership.encode().unwrap()),"epoch_record":b64(&self.epoch.encode().unwrap()),"snapshot_id":s,"base_seq":"0","artifact_manifest":[a]}),
                ),
                None,
            ),
            Op::Claim => (
                "POST",
                format!("devices/{}/credential", uuid(DEVICE)),
                Some(json!({"issued_at":"-17","proof":b64(&PROOF)})),
                None,
            ),
            Op::Stage => (
                "PUT",
                format!("snapshots/{s}"),
                None,
                Some(self.snapshot.clone()),
            ),
            Op::Publish => (
                "POST",
                format!("snapshots/{s}/publish"),
                Some(json!({"base_seq":"17","artifact_manifest":[a]})),
                None,
            ),
            Op::Latest => ("GET", "snapshots/latest".into(), None, None),
            Op::Snapshot => ("GET", format!("snapshots/{s}"), None, None),
            Op::StageClosure => (
                "PUT",
                format!("snapshots/{s}/closure"),
                None,
                Some(CLOSURE.to_vec()),
            ),
            Op::Closure => ("GET", format!("snapshots/{s}/closure"), None, None),
            Op::Put => (
                "PUT",
                format!("artifacts/{a}?key_epoch=1"),
                None,
                Some(CONTAINER.to_vec()),
            ),
            Op::Artifact => ("GET", format!("artifacts/{a}?key_epoch=1"), None, None),
            Op::Status => (
                "POST",
                "artifacts/status".into(),
                Some(json!({"key_epoch":"1","ids":[a]})),
                None,
            ),
        };
        (
            method,
            format!("/vaults/{v}/{suffix}"),
            if let Some(wire) = wire {
                Some(serde_json::to_vec(&wire).unwrap())
            } else {
                octets
            },
        )
    }
}

fn expect_bad<T>(result: Result<T, ClientError>, status: u16) {
    assert_eq!(
        result.err(),
        Some(ClientError::BadResponse {
            status,
            retry_after: Some(9)
        })
    );
}
fn expect_local<T>(fake: &Fake, result: Result<T, ClientError>, kind: InvalidRequest) {
    assert_eq!(result.err(), Some(ClientError::InvalidRequest(kind)));
    assert!(fake.calls.borrow().is_empty());
}
fn refusal(status: u16, code: &str, details: Value) -> Fake {
    Fake::json(
        status,
        &json!({"error":{"code":code,"message":"message-sentinel","details":details}}),
    )
}

fn exact_request(fx: &Fixtures, op: Op) {
    let fake = fx.successful(op, 200);
    assert!(fx.invoke(&fake, op).is_ok());
    let calls = fake.calls.borrow();
    assert_eq!(calls.len(), 1);
    let seen = &calls[0];
    let (method, path, body) = fx.expected_request(op);
    assert_eq!(seen.method, method);
    assert!(seen.path == path);
    if method == "POST" {
        assert!(seen
            .body
            .as_ref()
            .zip(body.as_ref())
            .is_some_and(|(actual, expected)| {
                serde_json::from_slice::<Value>(actual).ok()
                    == serde_json::from_slice::<Value>(expected).ok()
            }));
    } else {
        assert!(seen.body == body);
    }
}

#[test]
fn each_request_carries_the_credential_it_was_given_and_nowhere_else() {
    let fx = Fixtures::new();
    for op in OPS {
        exact_request(&fx, op);
        let fake = fx.successful(op, 200);
        assert!(fx.invoke(&fake, op).is_ok());
        let calls = fake.calls.borrow();
        let req = &calls[0];
        let expected = if op.account() {
            "synthetic-account"
        } else {
            "synthetic-device"
        };
        assert!(req.bearer.as_deref() == Some(expected));
        assert_eq!(req.headers.len(), 1);
        assert_eq!(
            (req.headers[0].0.as_str(), req.headers[0].1.as_str()),
            ("DohFlow-Protocol", "1")
        );
        for credential in ["synthetic-account", "synthetic-device"] {
            assert!(!req.path.contains(credential));
            assert!(!req.body.as_ref().is_some_and(|body| body
                .windows(credential.len())
                .any(|w| w == credential.as_bytes())));
        }
    }
}

#[test]
fn a_lost_answer_is_typed_and_the_resend_is_the_same_bytes_for_every_operation() {
    let fx = Fixtures::new();
    for op in OPS {
        let mut fake = fx.successful(op, 200);
        fake.lose_first = true;
        assert_eq!(fx.invoke(&fake, op), Err(ClientError::LostAnswer));
        assert_eq!(fake.calls.borrow().len(), 1);
        assert!(fx.invoke(&fake, op).is_ok());
        let calls = fake.calls.borrow();
        assert_eq!(calls.len(), 2);
        assert!(calls[0] == calls[1]);
    }
}

#[test]
fn only_the_listed_statuses_are_success() {
    let fx = Fixtures::new();
    for op in OPS {
        for status in if op.creator() {
            &[202, 204][..]
        } else {
            &[201, 202, 204][..]
        } {
            expect_bad(fx.invoke(&fx.successful(op, *status), op), *status);
        }
    }
}

#[test]
fn the_slice_one_answer_rules_hold_for_every_operation() {
    let fx = Fixtures::new();
    for op in OPS {
        for (status, raw) in [
            (404, "[]"),
            (404, r#"{"error":[]}"#),
            (404, r#"{"error":{"code":"VaultNotFound","details":[]}}"#),
            (
                404,
                r#"{"error":{"code":"VaultNotFound","details":{},"code":"Forbidden"}}"#,
            ),
            (404, r#"{"error":{"code":"VaultNotFound"}}"#),
        ] {
            expect_bad(
                fx.invoke(&Fake::bytes(status, raw.as_bytes().to_vec()), op),
                status,
            );
        }
        let fake = Fake::bytes(404, br#"{"other":{"details":[]},"error":{"code":"VaultNotFound","message":{"ignored":true},"details":{},"extension":[1]}}"#.to_vec());
        assert!(
            matches!(fx.invoke(&fake, op), Err(ClientError::Service(e)) if e.code == ErrorCode::VaultNotFound)
        );
        if !op.octets() {
            expect_bad(fx.invoke(&Fake::bytes(200, b"[]".to_vec()), op), 200);
            let answer = fx.answer(op);
            let (field, value) = answer.as_object().unwrap().iter().next().unwrap();
            let encoded = serde_json::to_string(&answer).unwrap();
            let duplicated = format!(
                "{},{}:{value}}}",
                encoded.strip_suffix('}').unwrap(),
                json!(field)
            );
            expect_bad(
                fx.invoke(&Fake::bytes(200, duplicated.into_bytes()), op),
                200,
            );
            let mut extended = answer;
            extended["unrelated"] = json!({"envelope":[0,true]});
            assert!(fx.invoke(&Fake::json(200, &extended), op).is_ok());
        }
    }
}

#[test]
fn each_answer_has_its_cap() {
    let fx = Fixtures::new();
    for op in OPS {
        let mut cases = vec![(503, DEFAULT_RESPONSE_BYTES)];
        if !op.octets() {
            cases.push((
                200,
                match op {
                    Op::Chain => PAGE_RESPONSE_BYTES,
                    Op::Status => STATUS_RESPONSE_BYTES,
                    _ => DEFAULT_RESPONSE_BYTES,
                },
            ));
        }
        if matches!(op, Op::Install | Op::Publish) {
            cases.push((409, PAGE_RESPONSE_BYTES));
        }
        for (status, cap) in cases {
            let fake = Fake::fill(status, cap + 1);
            assert_eq!(fx.invoke(&fake, op), Err(ClientError::ResponseTooLarge));
            assert_eq!(fake.drawn.get(), cap + 1);
            assert_eq!(fake.eof.get(), 0);
            assert_eq!(fake.dropped.get(), 1);
        }
    }
}

#[test]
fn retry_matrix() {
    let fx = Fixtures::new();
    for op in OPS {
        for &code in ErrorCode::ALL {
            for status in [code.status(), 500, 429] {
                let fake = refusal(status, code.name(), fx.error_details(op, code));
                let err = fx.invoke(&fake, op).unwrap_err();
                let typed_retry = status == code.status()
                    && matches!(
                        code,
                        ErrorCode::RateLimited
                            | ErrorCode::InternalError
                            | ErrorCode::ServiceUnavailable
                    );
                assert_eq!(err.retry_unchanged(), typed_retry || status == 500);
            }
        }
        for status in [200, 404, 429, 500, 503, 302] {
            if status == 200 && op.octets() {
                continue;
            }
            let error = fx
                .invoke(&refusal(status, "Unregistered", json!({})), op)
                .unwrap_err();
            assert_eq!(error.retry_unchanged(), (500..600).contains(&status));
            assert_eq!(error.retry_after(), Some(9));
        }
    }
    assert!(ClientError::LostAnswer.retry_unchanged());
    for err in [
        ClientError::ResponseTooLarge,
        ClientError::UnsupportedVoids,
        ClientError::StaleHead,
        ClientError::MissingArtifacts {
            key_epoch: None,
            missing: vec![ARTIFACT],
        },
        ClientError::ReplicaHalted { stopped_at: 1 },
        ClientError::SingleRequestLimit { max_bytes: 1 },
        ClientError::InvalidRequest(InvalidRequest::Snapshot),
    ] {
        assert!(!err.retry_unchanged());
    }
}

#[test]
fn a_halt_refusal_names_its_position() {
    let fx = Fixtures::new();
    for op in [Op::Install, Op::Stage, Op::Publish, Op::StageClosure] {
        for fields in [
            json!({}),
            json!({"stopped_at":"0"}),
            json!({"stopped_at":1}),
            json!({"stopped_at":"01"}),
        ] {
            expect_bad(fx.invoke(&refusal(409, "ReplicaHalted", fields), op), 409);
        }
        assert_eq!(
            fx.invoke(
                &refusal(409, "ReplicaHalted", json!({"stopped_at":"42"})),
                op
            ),
            Err(ClientError::ReplicaHalted { stopped_at: 42 })
        );
    }
}

#[test]
fn missing_artifacts_of_an_install_or_a_publish_are_bounded_and_belong_to_the_request() {
    let fx = Fixtures::new();
    for op in [Op::Install, Op::Publish] {
        for missing in [
            json!(null),
            json!([]),
            json!([digest(ARTIFACT), digest(ARTIFACT)]),
            json!([digest([9; 32])]),
        ] {
            expect_bad(
                fx.invoke(
                    &refusal(
                        409,
                        "ArtifactMissing",
                        json!({"missing":missing,"key_epoch":"1"}),
                    ),
                    op,
                ),
                409,
            );
        }
        expect_bad(
            fx.invoke(&refusal(409, "ArtifactMissing", json!({})), op),
            409,
        );
        let epoch = if op == Op::Install { Some(1) } else { None };
        let mut valid = json!({"missing":[digest(ARTIFACT)]});
        if epoch.is_some() {
            valid["key_epoch"] = json!("1");
        }
        assert_eq!(
            fx.invoke(&refusal(409, "ArtifactMissing", valid), op),
            Err(ClientError::MissingArtifacts {
                key_epoch: epoch,
                missing: vec![ARTIFACT]
            })
        );
    }
    for details in [
        json!({"missing":[digest(ARTIFACT)]}),
        json!({"missing":[digest(ARTIFACT)],"key_epoch":"2"}),
    ] {
        expect_bad(
            fx.invoke(&refusal(409, "ArtifactMissing", details), Op::Install),
            409,
        );
    }
}

#[test]
fn missing_artifacts_from_a_staged_closure_stop_at_4097() {
    let fx = Fixtures::new();
    let ids: Vec<_> = (1..=4097_u32)
        .map(|n| {
            let mut id = [0; 32];
            id[28..].copy_from_slice(&n.to_be_bytes());
            id
        })
        .collect();
    let closure: Vec<_> = ids.iter().flatten().copied().collect();
    let staged = Fake::json(
        201,
        &json!({"snapshot_id":uuid(SNAPSHOT),"artifact_count":"4097"}),
    );
    SyncClient::new(&staged)
        .stage_snapshot_closure(Caller::Account(&fx.account), &VAULT, &SNAPSHOT, &closure)
        .unwrap();
    for op in [Op::Install, Op::Publish] {
        let install = op == Op::Install;
        for len in [4096, 4097] {
            let missing: Vec<_> = ids[..len].iter().copied().map(digest).collect();
            let mut details = json!({"missing":missing});
            if install {
                details["key_epoch"] = json!("1");
            }
            let fake = refusal(409, "ArtifactMissing", details);
            let client = SyncClient::new(&fake);
            let result = if install {
                client
                    .install_epoch(
                        Caller::Account(&fx.account),
                        &VAULT,
                        Some(&fx.membership.encode().unwrap()),
                        &fx.epoch.encode().unwrap(),
                        Some((&SNAPSHOT, 0)),
                        &[],
                    )
                    .map(|_| ())
            } else {
                client
                    .publish_snapshot(&fx.device, &VAULT, &SNAPSHOT, 17, &[])
                    .map(|_| ())
            };
            assert_eq!(fake.calls.borrow().len(), 1);
            if len == 4096 {
                assert_eq!(
                    result,
                    Err(ClientError::MissingArtifacts {
                        key_epoch: install.then_some(1),
                        missing: ids[..len].to_vec(),
                    })
                );
            } else {
                expect_bad(result, 409);
            }
        }
    }
}

#[test]
fn a_stale_install_or_publish_carries_nothing_and_never_hides_a_void() {
    let fx = Fixtures::new();
    for op in [Op::Install, Op::Publish] {
        for value in [json!(null), json!([]), json!({}), json!("unknown")] {
            assert_eq!(
                fx.invoke(&refusal(409, "HeadMismatch", json!({"voids":value})), op),
                Err(ClientError::UnsupportedVoids)
            );
        }
        let fake = refusal(
            409,
            "HeadMismatch",
            json!({"head_seq":false,"entries":[{"envelope":"not base64!"}]}),
        );
        assert_eq!(fx.invoke(&fake, op), Err(ClientError::StaleHead));
        let mut over_default = refusal(409, "HeadMismatch", json!({}));
        over_default.fill = DEFAULT_RESPONSE_BYTES;
        assert_eq!(fx.invoke(&over_default, op), Err(ClientError::StaleHead));
        let code = if op == Op::Install {
            "VaultExists"
        } else {
            "EpochRejected"
        };
        let mut non_tail = refusal(409, code, json!({}));
        non_tail.fill = DEFAULT_RESPONSE_BYTES;
        assert_eq!(fx.invoke(&non_tail, op), Err(ClientError::ResponseTooLarge));
    }
}

#[test]
fn discarded_error_tails_have_the_e1_envelope_cutoff() {
    let fx = Fixtures::new();
    const L: usize = 22_720_218;
    for op in [Op::Install, Op::Publish] {
        let prefix = br#"{"\u0065rror":{"d\u0065tails":{"\u0065ntries":[{"\u0065nvelope":""#;
        let suffix = br#""}]},"code":"HeadMismatch"}}"#;
        for over in [false, true] {
            let mut bytes = prefix.to_vec();
            bytes.extend_from_slice(br#"\u0041"#);
            bytes.resize(prefix.len() + L + 5, b'A');
            let probe = bytes.len() as u64 + 1;
            if over {
                bytes.extend_from_slice(br#"\u0041"#);
            }
            bytes.extend_from_slice(suffix);
            let len = bytes.len() as u64;
            let fake = Fake::bytes(409, bytes);
            if over {
                expect_bad(fx.invoke(&fake, op), 409);
            } else {
                assert_eq!(fx.invoke(&fake, op), Err(ClientError::StaleHead));
            }
            assert_eq!(fake.drawn.get(), if over { probe } else { len });
            assert_eq!(fake.eof.get(), u32::from(!over));
            assert_eq!(fake.dropped.get(), 1);
        }
    }
}

#[test]
fn no_credential_path_or_message_reaches_debug_or_error_text() {
    let fx = Fixtures::new();
    let path = "/private-path-sentinel";
    let credential = "secret-sentinel";
    let b = b"record-sentinel";
    let request = ObjectRequest {
        method: ObjectMethod::Put,
        path,
        bearer: Some(credential),
        headers: &[],
        body: Some(b),
    };
    let reply = ObjectResponse {
        status: 400,
        retry_after: None,
        declared_len: None,
        body: Box::new(io::Cursor::new(b)),
    };
    let mut claim = fx.answer(Op::Claim);
    claim["expires_at"] = json!(path);
    let fake = Fake::json(200, &claim);
    let claimed = SyncClient::new(&fake)
        .claim_credential(&fx.account, &VAULT, &DEVICE, 0, &PROOF)
        .unwrap();
    let error = fx
        .invoke(
            &refusal(429, "RateLimited", json!({"ignored":credential})),
            Op::Claim,
        )
        .unwrap_err();
    let text = format!(
        "{request:?} {reply:?} {:?} {:?} {claimed:?} {error:?} {error}",
        AccountCredential::new(credential.into()),
        Caller::Device(&fx.device)
    );
    for secret in [
        path,
        credential,
        "record-sentinel",
        "message-sentinel",
        "synthetic-device",
        "claim-secret-sentinel",
    ] {
        assert!(!text.contains(secret));
    }
}

#[test]
fn get_chain_sends_the_exact_request() {
    let fx = Fixtures::new();
    exact_request(&fx, Op::Chain);
    let suffix =
        json!({"membership_head":digest(fx.grant_membership.id()),"membership":[],"epochs":[]});
    let fake = Fake::json(200, &suffix);
    assert!(SyncClient::new(&fake)
        .get_chain(&fx.device, &VAULT, 11, 23)
        .is_ok());
    assert!(fake.calls.borrow()[0]
        .path
        .ends_with("/chain?after_version=11&after_ordinal=23"));
}

#[test]
fn a_chain_record_over_its_maximum_is_refused_before_decoding() {
    let fx = Fixtures::new();
    for (field, max) in [("membership", 2300), ("epochs", 2_421_030)] {
        let record = SignedRecord {
            body: vec![0x5d; max - 68],
            signature: [0; 64],
        };
        let mut reply = fx.chain_answer();
        let at = b64(&record.encode().unwrap());
        assert_eq!(at.len(), (max * 4).div_ceil(3));
        reply[field][1]["record"] = json!(at);
        if field == "membership" {
            reply["membership_head"] = json!(digest(record.id()));
        }
        assert!(fx.invoke(&Fake::json(200, &reply), Op::Chain).is_ok());
        reply[field][1]["record"] = json!(format!("{at}A"));
        expect_bad(fx.invoke(&Fake::json(200, &reply), Op::Chain), 200);
        reply[field][1]["record"] = json!("");
        expect_bad(fx.invoke(&Fake::json(200, &reply), Op::Chain), 200);
    }
}

#[test]
fn a_chain_answer_continues_from_both_cursors() {
    let fx = Fixtures::new();
    let fake = Fake::json(200, &fx.chain_answer());
    let client = SyncClient::new(&fake);
    let chain = client.get_chain(&fx.device, &VAULT, 0, 0).unwrap();
    assert_eq!((chain.membership.len(), chain.epochs.len()), (2, 2));
    assert!(chain.membership[0].record == fx.membership.encode().unwrap());
    assert!(chain.epochs[1].record == fx.grant.encode().unwrap());
    for (field, label) in [("membership", "version"), ("epochs", "ordinal")] {
        for replacement in [json!("3"), json!("1"), json!(2), json!("02")] {
            let mut reply = fx.chain_answer();
            reply[field][1][label] = replacement;
            expect_bad(fx.invoke(&Fake::json(200, &reply), Op::Chain), 200);
        }
        let mut dup = fx.chain_answer();
        // A different signature over the same body has the same ID (not the same bytes).
        let mut repeated = if field == "membership" {
            fx.membership.clone()
        } else {
            fx.epoch.clone()
        };
        repeated.signature[0] ^= 1;
        dup[field][1]["record"] = json!(b64(&repeated.encode().unwrap()));
        if field == "membership" {
            dup["membership_head"] = json!(digest(repeated.id()));
        }
        expect_bad(fx.invoke(&Fake::json(200, &dup), Op::Chain), 200);
        let mut empty = fx.chain_answer();
        empty[field] = json!([]);
        expect_bad(fx.invoke(&Fake::json(200, &empty), Op::Chain), 200);
    }
    let mut wrong_head = fx.chain_answer();
    wrong_head["membership_head"] = json!(digest([9; 32]));
    expect_bad(fx.invoke(&Fake::json(200, &wrong_head), Op::Chain), 200);
    let mut suffix = fx.chain_answer();
    for field in ["membership", "epochs"] {
        suffix[field].as_array_mut().unwrap().remove(0);
    }
    let fake = Fake::json(200, &suffix);
    assert!(SyncClient::new(&fake)
        .get_chain(&fx.device, &VAULT, 1, 1)
        .is_ok());
    let fake = Fake::json(200, &suffix);
    expect_bad(
        SyncClient::new(&fake).get_chain(&fx.device, &VAULT, 4096, 1),
        200,
    );
    let fake = Fake::json(200, &suffix);
    expect_bad(
        SyncClient::new(&fake).get_chain(&fx.device, &VAULT, 1, u64::MAX),
        200,
    );
}

#[test]
fn chain_positions_never_go_back_and_the_genesis_is_at_zero() {
    let fx = Fixtures::new();
    let mut reply = fx.chain_answer();
    reply["epochs"][0]["position"] = json!("1");
    expect_bad(fx.invoke(&Fake::json(200, &reply), Op::Chain), 200);
    let mut reply = fx.chain_answer();
    let third = epoch(
        Reason::Grant,
        VAULT,
        fx.grant_membership.id(),
        Some(fx.grant.id()),
    );
    reply["epochs"].as_array_mut().unwrap().push(json!({"ordinal":"3","position":"16","key_epoch":"1","record":b64(&third.encode().unwrap())}));
    expect_bad(fx.invoke(&Fake::json(200, &reply), Op::Chain), 200);
}

#[test]
fn a_cutover_or_a_rotation_record_is_never_sent() {
    let fx = Fixtures::new();
    let fake = Fake::fill(200, 0);
    let client = SyncClient::new(&fake);
    for reason in [Reason::Cutover, Reason::Rotation] {
        let r = epoch(reason, VAULT, fx.membership.id(), Some(fx.epoch.id()))
            .encode()
            .unwrap();
        expect_local(
            &fake,
            client.install_epoch(
                Caller::Device(&fx.device),
                &VAULT,
                None,
                &r,
                Some((&SNAPSHOT, 0)),
                &[],
            ),
            InvalidRequest::ReasonOutOfSlice,
        );
    }
    let wrong_vault = epoch(Reason::Genesis, [7; 16], fx.membership.id(), None)
        .encode()
        .unwrap();
    for record in [&wrong_vault[..], &[0u8; 1]] {
        expect_local(
            &fake,
            client.install_epoch(
                Caller::Account(&fx.account),
                &VAULT,
                None,
                record,
                Some((&SNAPSHOT, 0)),
                &[],
            ),
            InvalidRequest::Record,
        );
    }
}

#[test]
fn an_install_carries_the_credential_its_reason_allows() {
    let fx = Fixtures::new();
    let fake = Fake::fill(200, 0);
    let client = SyncClient::new(&fake);
    for (caller, record) in [
        (Caller::Device(&fx.device), &fx.epoch),
        (Caller::Account(&fx.account), &fx.grant),
    ] {
        expect_local(
            &fake,
            client.install_epoch(
                caller,
                &VAULT,
                None,
                &record.encode().unwrap(),
                Some((&SNAPSHOT, 0)),
                &[],
            ),
            InvalidRequest::CredentialKind,
        );
    }
}

#[test]
fn an_install_that_does_not_fit_its_reason_is_never_sent() {
    let fx = Fixtures::new();
    let fake = Fake::fill(200, 0);
    let client = SyncClient::new(&fake);
    let member = fx.membership.encode().unwrap();
    let other = fx.grant_membership.encode().unwrap();
    let e = fx.epoch.encode().unwrap();
    let account = Caller::Account(&fx.account);
    for (record, snapshot) in [
        (None, Some((&SNAPSHOT, 0))),
        (Some(other.as_slice()), Some((&SNAPSHOT, 0))),
        (Some(member.as_slice()), None),
        (Some(member.as_slice()), Some((&SNAPSHOT, 22))),
    ] {
        expect_local(
            &fake,
            client.install_epoch(account, &VAULT, record, &e, snapshot, &[]),
            InvalidRequest::InstallShape,
        );
    }
}

#[test]
fn install_sends_the_exact_request() {
    let fx = Fixtures::new();
    exact_request(&fx, Op::Install);
    let member = fx.grant_membership.encode().unwrap();
    let e = fx.grant.encode().unwrap();
    for snap in [None, Some((&SNAPSHOT, 17))] {
        let fake = Fake::json(200, &fx.install_answer(true));
        let response = SyncClient::new(&fake)
            .install_epoch(
                Caller::Device(&fx.device),
                &VAULT,
                Some(&member),
                &e,
                snap,
                &[],
            )
            .unwrap();
        assert!(!response.created);
        let calls = fake.calls.borrow();
        let body: Value = serde_json::from_slice(calls[0].body.as_deref().unwrap()).unwrap();
        assert!(calls[0].bearer.as_deref() == Some("synthetic-device"));
        assert!(
            body == json!({"membership_record":b64(&member),"epoch_record":b64(&e),"snapshot_id":snap.map(|(id,_)|uuid(*id)),"base_seq":snap.map(|(_,seq)|seq.to_string()),"artifact_manifest":[]})
        );
    }
    let fake = Fake::fill(200, 0);
    let client = SyncClient::new(&fake);
    expect_local(
        &fake,
        client.install_epoch(
            Caller::Device(&fx.device),
            &VAULT,
            Some(&member),
            &e,
            None,
            &[ARTIFACT],
        ),
        InvalidRequest::Manifest,
    );
    for ids in [vec![[0xff; 32], ARTIFACT], vec![ARTIFACT; 4097]] {
        expect_local(
            &fake,
            client.install_epoch(
                Caller::Device(&fx.device),
                &VAULT,
                Some(&member),
                &e,
                Some((&SNAPSHOT, 17)),
                &ids,
            ),
            InvalidRequest::Manifest,
        );
    }
}

#[test]
fn an_install_answer_must_name_the_records_sent() {
    let fx = Fixtures::new();
    for (field, value) in [
        ("key_epoch", json!("2")),
        ("membership_head", json!(digest([9; 32]))),
        ("epoch_record_id", json!(digest([9; 32]))),
    ] {
        let mut answer = fx.install_answer(false);
        answer[field] = value;
        expect_bad(fx.invoke(&Fake::json(201, &answer), Op::Install), 201);
    }
}

#[test]
fn an_install_answer_sits_where_its_reason_puts_it() {
    let fx = Fixtures::new();
    for (field, value) in [("ordinal", "2"), ("position", "1")] {
        let mut answer = fx.install_answer(false);
        answer[field] = json!(value);
        expect_bad(fx.invoke(&Fake::json(201, &answer), Op::Install), 201);
    }
    for (field, value) in [("ordinal", "1"), ("position", "18")] {
        let mut answer = fx.install_answer(true);
        answer[field] = json!(value);
        let fake = Fake::json(200, &answer);
        expect_bad(
            SyncClient::new(&fake).install_epoch(
                Caller::Device(&fx.device),
                &VAULT,
                Some(&fx.grant_membership.encode().unwrap()),
                &fx.grant.encode().unwrap(),
                Some((&SNAPSHOT, 17)),
                &[],
            ),
            200,
        );
    }
}

#[test]
fn claim_sends_the_exact_request() {
    exact_request(&Fixtures::new(), Op::Claim);
}

#[test]
fn a_claim_answer_for_another_device_or_without_a_credential_is_refused() {
    let fx = Fixtures::new();
    for (field, value) in [
        ("device_id", json!(uuid(SNAPSHOT))),
        ("credential", json!("")),
        ("credential", json!(null)),
        ("expires_at", json!(17)),
    ] {
        let mut answer = fx.answer(Op::Claim);
        answer[field] = value;
        expect_bad(fx.invoke(&Fake::json(200, &answer), Op::Claim), 200);
    }
    for field in ["credential", "expires_at"] {
        let mut answer = fx.answer(Op::Claim);
        answer.as_object_mut().unwrap().remove(field);
        expect_bad(fx.invoke(&Fake::json(200, &answer), Op::Claim), 200);
    }
}

#[test]
fn a_snapshot_the_server_would_refuse_is_never_sent() {
    let fx = Fixtures::new();
    let fake = Fake::fill(200, 0);
    let client = SyncClient::new(&fake);
    for (bytes, error) in [
        (vec![0; 32], InvalidRequest::Snapshot),
        (snapshot([9; 16], SNAPSHOT, 1), InvalidRequest::Snapshot),
        (snapshot(VAULT, [9; 16], 1), InvalidRequest::Snapshot),
        (snapshot(VAULT, SNAPSHOT, 2), InvalidRequest::CredentialKind),
    ] {
        expect_local(
            &fake,
            client.stage_snapshot(
                Caller::Account(&fx.account),
                &VAULT,
                &SNAPSHOT,
                &bytes,
                None,
            ),
            error,
        );
    }
}

#[test]
fn a_snapshot_over_the_single_request_limit_is_never_sent() {
    let fx = Fixtures::new();
    let fake = Fake::fill(200, 0);
    expect_local(
        &fake,
        SyncClient::new(&fake).stage_snapshot(
            Caller::Account(&fx.account),
            &VAULT,
            &SNAPSHOT,
            &fx.snapshot,
            Some(fx.snapshot.len() as u64 - 1),
        ),
        InvalidRequest::NeedsUploadInParts,
    );
    let fake = Fake::json(201, &fx.answer(Op::Stage));
    assert!(SyncClient::new(&fake)
        .stage_snapshot(
            Caller::Account(&fx.account),
            &VAULT,
            &SNAPSHOT,
            &fx.snapshot,
            Some(fx.snapshot.len() as u64)
        )
        .is_ok());
}

#[test]
fn stage_sends_the_container_and_the_answer_must_describe_it() {
    let fx = Fixtures::new();
    exact_request(&fx, Op::Stage);
    for (field, value) in [
        ("size", json!((fx.snapshot.len() + 1).to_string())),
        ("snapshot_id", json!(uuid(DEVICE))),
    ] {
        let mut answer = fx.answer(Op::Stage);
        answer[field] = value;
        expect_bad(fx.invoke(&Fake::json(201, &answer), Op::Stage), 201);
    }
}

#[test]
fn a_too_large_stage_names_the_servers_limit() {
    let fx = Fixtures::new();
    assert_eq!(
        fx.invoke(
            &refusal(
                413,
                "PayloadTooLarge",
                json!({"single_request_max_bytes":"217"})
            ),
            Op::Stage
        ),
        Err(ClientError::SingleRequestLimit { max_bytes: 217 })
    );
    for fields in [
        json!({}),
        json!({"single_request_max_bytes":217}),
        json!({"single_request_max_bytes":"0217"}),
    ] {
        expect_bad(
            fx.invoke(&refusal(413, "PayloadTooLarge", fields), Op::Stage),
            413,
        );
    }
}

#[test]
fn publish_sends_the_exact_request() {
    let fx = Fixtures::new();
    exact_request(&fx, Op::Publish);
    let fake = Fake::fill(200, 0);
    for ids in [
        vec![ARTIFACT, ARTIFACT],
        vec![[8; 32], ARTIFACT],
        vec![ARTIFACT; 4097],
    ] {
        expect_local(
            &fake,
            SyncClient::new(&fake).publish_snapshot(&fx.device, &VAULT, &SNAPSHOT, 17, &ids),
            InvalidRequest::Manifest,
        );
    }
}

#[test]
fn a_publish_answer_must_name_the_snapshot_and_the_base_sent() {
    let fx = Fixtures::new();
    for (field, value) in [
        ("snapshot_id", json!(uuid(DEVICE))),
        ("base_seq", json!("18")),
        ("key_epoch", json!("0")),
        ("key_epoch", json!(1)),
    ] {
        let mut answer = fx.answer(Op::Publish);
        answer[field] = value;
        expect_bad(fx.invoke(&Fake::json(200, &answer), Op::Publish), 200);
    }
}

#[test]
fn the_latest_snapshot_answer_is_read_in_its_forms() {
    let fx = Fixtures::new();
    let answer = fx.answer(Op::Latest);
    for field in answer.as_object().unwrap().keys() {
        let mut missing = answer.clone();
        missing.as_object_mut().unwrap().remove(field);
        expect_bad(fx.invoke(&Fake::json(200, &missing), Op::Latest), 200);
    }
    for (field, value) in [
        ("snapshot_id", json!("missing")),
        ("base_seq", json!("017")),
        ("key_epoch", json!(1)),
        ("size", json!("18446744073709551616")),
        ("artifact_count", json!(false)),
        ("artifact_manifest", json!(vec![digest(ARTIFACT); 4097])),
    ] {
        let mut wrong = answer.clone();
        wrong[field] = value;
        expect_bad(fx.invoke(&Fake::json(200, &wrong), Op::Latest), 200);
    }
    let mut nullable = answer;
    nullable["artifact_manifest"] = Value::Null;
    let fake = Fake::json(200, &nullable);
    assert!(SyncClient::new(&fake)
        .get_latest_snapshot(&fx.device, &VAULT)
        .unwrap()
        .artifact_manifest
        .is_none());
}

#[test]
fn a_snapshot_is_handed_out_as_a_stream() {
    let fake = Fake::fill(200, 8192);
    let client = SyncClient::new(&fake);
    let mut reader = client.get_snapshot(&device(), &VAULT, &SNAPSHOT).unwrap();
    assert_eq!(fake.drawn.get(), 0);
    let mut buf = [0u8; 13];
    reader.read_exact(&mut buf).unwrap();
    assert_eq!(buf, [0x20; 13]);
    assert_eq!(fake.drawn.get(), 13);
    drop(reader);
    assert_eq!(fake.drawn.get(), 13);
    assert_eq!(fake.dropped.get(), 1);
    assert_eq!(fake.eof.get(), 0);
}

#[test]
fn a_snapshot_stream_stops_at_the_protocol_maximum() {
    let fake = Fake::fill(200, SNAPSHOT_MAX + 29);
    let client = SyncClient::new(&fake);
    let mut reader = client.get_snapshot(&device(), &VAULT, &SNAPSHOT).unwrap();
    let mut consumed = io::sink();
    assert_eq!(
        io::copy(&mut reader.by_ref().take(SNAPSHOT_MAX), &mut consumed).unwrap(),
        SNAPSHOT_MAX
    );
    assert_eq!(fake.drawn.get(), SNAPSHOT_MAX);
    let err = reader.read(&mut [0; 4]).unwrap_err();
    assert_eq!(
        err.get_ref().and_then(|e| e.downcast_ref::<ClientError>()),
        Some(&ClientError::ResponseTooLarge)
    );
    assert_eq!(fake.drawn.get(), SNAPSHOT_MAX + 1);
    assert_eq!(fake.dropped.get(), 1);
    assert_eq!(fake.eof.get(), 0);
}

#[test]
fn a_broken_body_is_an_error_not_an_end() {
    let fx = Fixtures::new();
    for op in [Op::Snapshot, Op::Closure, Op::Artifact] {
        for truncated in [false, true] {
            let mut fake = Fake::fill(200, if truncated { 17 } else { 64 });
            fake.declared = Some(64);
            if !truncated {
                fake.fail_at = Some(17);
            }
            let client = SyncClient::new(&fake);
            if op == Op::Snapshot {
                let mut reader = client.get_snapshot(&fx.device, &VAULT, &SNAPSHOT).unwrap();
                let err = io::copy(&mut reader, &mut io::sink()).unwrap_err();
                assert_eq!(
                    err.get_ref().and_then(|e| e.downcast_ref::<ClientError>()),
                    Some(&ClientError::LostAnswer)
                );
                assert!(!err.to_string().contains("synthetic-io-sentinel"));
            } else {
                assert_eq!(fx.invoke(&fake, op), Err(ClientError::LostAnswer));
            }
            assert_eq!(fake.drawn.get(), 17);
            assert_eq!(fake.dropped.get(), 1);
        }
    }
}

#[test]
fn a_closure_the_server_would_refuse_is_never_sent() {
    let fx = Fixtures::new();
    let fake = Fake::fill(200, 0);
    let caller = Caller::Account(&fx.account);
    let client = SyncClient::new(&fake);
    for bytes in [
        vec![1],
        vec![1; 64],
        [[9; 32], [8; 32]].concat(),
        vec![0; MAX_CLOSURE_SIDECAR_LEN + 1],
    ] {
        expect_local(
            &fake,
            client.stage_snapshot_closure(caller, &VAULT, &SNAPSHOT, &bytes),
            InvalidRequest::Closure,
        );
    }
}

#[test]
fn a_closure_answer_must_count_what_was_sent() {
    let fx = Fixtures::new();
    exact_request(&fx, Op::StageClosure);
    for (field, value) in [
        ("artifact_count", json!("2")),
        ("snapshot_id", json!(uuid(DEVICE))),
    ] {
        let mut answer = fx.answer(Op::StageClosure);
        answer[field] = value;
        expect_bad(fx.invoke(&Fake::json(201, &answer), Op::StageClosure), 201);
    }
}

#[test]
fn get_closure_sends_the_exact_request() {
    let fx = Fixtures::new();
    exact_request(&fx, Op::Closure);
    let fake = Fake::bytes(200, vec![0xaa, 0xbb, 0xcc]);
    assert_eq!(
        SyncClient::new(&fake)
            .get_snapshot_closure(&fx.device, &VAULT, &SNAPSHOT)
            .unwrap(),
        [0xaa, 0xbb, 0xcc]
    );
}

#[test]
fn put_artifact_sends_the_exact_request() {
    exact_request(&Fixtures::new(), Op::Put);
}

#[test]
fn an_account_upload_outside_epoch_one_is_never_sent() {
    let credential = account();
    let fake = Fake::fill(200, 0);
    let client = SyncClient::new(&fake);
    expect_local(
        &fake,
        client.put_artifact(
            Caller::Account(&credential),
            &VAULT,
            &TYPED_ARTIFACT,
            2,
            &CONTAINER,
        ),
        InvalidRequest::CredentialKind,
    );
    expect_local(
        &fake,
        client.put_artifact(
            Caller::Account(&credential),
            &VAULT,
            &TYPED_ARTIFACT,
            0,
            &CONTAINER,
        ),
        InvalidRequest::KeyEpoch,
    );
}

#[test]
fn a_receipt_for_another_address_or_length_is_refused() {
    let fx = Fixtures::new();
    for (field, value) in [
        ("artifact_id", json!(digest([9; 32]))),
        ("key_epoch", json!("2")),
        ("ciphertext_length", json!("30")),
        ("ciphertext_sha256", json!("bad")),
    ] {
        let mut answer = fx.answer(Op::Put);
        answer[field] = value;
        expect_bad(fx.invoke(&Fake::json(201, &answer), Op::Put), 201);
    }
    let fake = fx.successful(Op::Put, 201);
    let value = SyncClient::new(&fake)
        .put_artifact(
            Caller::Account(&fx.account),
            &VAULT,
            &TYPED_ARTIFACT,
            1,
            &CONTAINER,
        )
        .unwrap();
    assert_eq!(value.receipt.artifact_id, TYPED_ARTIFACT);
    assert_eq!(value.receipt.vault_id, VAULT);
    assert_eq!(value.receipt.key_epoch, 1);
    assert_eq!(value.receipt.ciphertext_sha256, [5; 32]);
    assert_eq!(value.receipt.ciphertext_length, 16);
}

#[test]
fn get_artifact_sends_the_exact_request() {
    let fx = Fixtures::new();
    exact_request(&fx, Op::Artifact);
    let fake = Fake::bytes(200, vec![0xdd, 0xee]);
    assert_eq!(
        SyncClient::new(&fake)
            .get_artifact(&fx.device, &VAULT, &ARTIFACT, 9)
            .unwrap(),
        [0xdd, 0xee]
    );
    assert!(fake.calls.borrow()[0].path.ends_with("?key_epoch=9"));
    let fake = Fake::bytes(200, Vec::new());
    expect_local(
        &fake,
        SyncClient::new(&fake).get_artifact(&fx.device, &VAULT, &ARTIFACT, 0),
        InvalidRequest::KeyEpoch,
    );
}

#[test]
fn a_status_request_over_the_maximum_is_never_sent() {
    let c = device();
    let fake = Fake::fill(200, 0);
    let client = SyncClient::new(&fake);
    expect_local(
        &fake,
        client.get_artifact_status(&c, &VAULT, 1, &vec![TYPED_ARTIFACT; 4097]),
        InvalidRequest::TooManyIds,
    );
    expect_local(
        &fake,
        client.get_artifact_status(&c, &VAULT, 0, &[TYPED_ARTIFACT]),
        InvalidRequest::KeyEpoch,
    );
}

#[test]
fn a_status_answer_must_answer_what_was_asked_in_order() {
    let fx = Fixtures::new();
    let other = ArtifactId::from_derived([5; 32]);
    let requested = [TYPED_ARTIFACT, other];
    let first = fx.answer(Op::Status)["artifacts"][0].clone();
    let absent = json!({"artifact_id":digest(*other.as_bytes()),"present":false,"pinned":false});
    let mut nulls = absent.clone();
    nulls["ciphertext_length"] = Value::Null;
    nulls["ciphertext_sha256"] = Value::Null;
    for second in [&absent, &nulls] {
        let fake = Fake::json(200, &json!({"artifacts":[first,second]}));
        let values = SyncClient::new(&fake)
            .get_artifact_status(&fx.device, &VAULT, 1, &requested)
            .unwrap();
        assert!(values[0].present && values[0].pinned);
        let receipt = values[0].receipt.as_ref().unwrap();
        assert_eq!(receipt.artifact_id, requested[0]);
        assert_eq!(receipt.vault_id, VAULT);
        assert_eq!(receipt.key_epoch, 1);
        assert_eq!(receipt.ciphertext_length, 16);
        assert_eq!(receipt.ciphertext_sha256, [5; 32]);
        assert!(!values[1].present && !values[1].pinned && values[1].receipt.is_none());
    }
    let mut no_hash = first.clone();
    no_hash.as_object_mut().unwrap().remove("ciphertext_sha256");
    let mut false_hash = absent.clone();
    false_hash["ciphertext_sha256"] = json!(digest([9; 32]));
    let mut alien = absent.clone();
    alien["artifact_id"] = json!(digest([7; 32]));
    let mut non_boolean = absent.clone();
    non_boolean["pinned"] = json!("false");
    for rows in [
        json!([first]),
        json!([first, absent, absent]),
        json!([absent, first]),
        json!([first, alien]),
        json!([no_hash, absent]),
        json!([first, false_hash]),
        json!([first, non_boolean]),
    ] {
        let fake = Fake::json(200, &json!({"artifacts":rows}));
        expect_bad(
            SyncClient::new(&fake).get_artifact_status(&fx.device, &VAULT, 1, &requested),
            200,
        );
    }
}
