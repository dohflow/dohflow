//! Membership, credential setup, snapshot and artifact requests.

use std::collections::BTreeSet;
use std::fmt;
use std::io::Read;
use std::marker::PhantomData;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::de::{
    self, DeserializeOwned, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor,
};
use serde::{Deserialize, Deserializer, Serialize};
use sync_core::artifact::{
    ArtifactId, ArtifactReceipt, ClosureManifest, MAX_ARTIFACT_CONTAINER, MAX_CLOSURE_SIDECAR_LEN,
};
use sync_core::header::{parse_container, ObjectKind, PROTOCOL_VERSION};
use sync_core::membership::{EpochBody, Reason, SignedRecord, MAX_CHAIN_LEN};
use zeroize::Zeroizing;

use crate::body::{read_bounded, PagePath};
use crate::client::vault_path;
use crate::object_transport::BoundedObject;
use crate::wire::{
    decimal, digest, encode_base64, encode_hex, encode_id, form, id, present, CodeWire,
    DetailsWire, Object,
};
use crate::{
    ClientError, Credential, ErrorCode, InvalidRequest, Method, ObjectMethod, ObjectRequest,
    ObjectResponse, ObjectTransport, Request, Response, ServiceError, SyncClient, Transport,
    TransportError, DEFAULT_RESPONSE_BYTES, MAX_MANIFEST_IDS, PAGE_RESPONSE_BYTES,
};

/// The cap on a successful artifact status answer, including its JSON framing.
pub const STATUS_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;
const SNAPSHOT_BYTES: u64 = 1_073_742_137;
const MEMBERSHIP_BYTES: usize = 2300;
const EPOCH_BYTES: usize = 2_421_030;
const ARTIFACT_FRAME_BYTES: usize = 14;

/// Account bearer; distinct from an enrolled device's [`Credential`].
pub struct AccountCredential(Zeroizing<String>);

impl AccountCredential {
    #[must_use]
    pub fn new(value: String) -> Self {
        Self(Zeroizing::new(value))
    }

    fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for AccountCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AccountCredential([redacted])")
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Caller<'a> {
    Account(&'a AccountCredential),
    Device(&'a Credential),
}

impl Caller<'_> {
    fn bearer(&self) -> &str {
        match self {
            Self::Account(c) => c.expose(),
            Self::Device(c) => c.expose(),
        }
    }

    fn account(self) -> bool {
        matches!(self, Self::Account(_))
    }
}

/// Whole chain or suffix; labels are untrusted and records have not been verified.
pub struct Chain {
    pub membership_head: [u8; 32],
    pub membership: Vec<ChainMembership>,
    pub epochs: Vec<ChainEpoch>,
}

/// A signed record as received, without verification.
#[derive(Deserialize)]
pub struct ChainMembership {
    #[serde(deserialize_with = "decimal")]
    pub version: u64,
    #[serde(deserialize_with = "record::<MEMBERSHIP_BYTES, _>")]
    pub record: Vec<u8>,
}

/// A signed record and the server's labels, all unverified.
#[derive(Deserialize)]
pub struct ChainEpoch {
    #[serde(deserialize_with = "decimal")]
    pub ordinal: u64,
    #[serde(deserialize_with = "decimal")]
    pub position: u64,
    #[serde(deserialize_with = "decimal")]
    pub key_epoch: u64,
    #[serde(deserialize_with = "record::<EPOCH_BYTES, _>")]
    pub record: Vec<u8>,
}

#[derive(Deserialize)]
pub struct InstalledEpoch {
    #[serde(skip)]
    pub created: bool,
    #[serde(deserialize_with = "decimal")]
    pub key_epoch: u64,
    #[serde(deserialize_with = "decimal")]
    pub ordinal: u64,
    #[serde(deserialize_with = "decimal")]
    pub position: u64,
    #[serde(deserialize_with = "digest")]
    pub membership_head: [u8; 32],
    #[serde(deserialize_with = "digest")]
    pub epoch_record_id: [u8; 32],
}

pub struct ClaimedCredential {
    pub credential: Credential,
    pub expires_at: Option<String>,
}

impl fmt::Debug for ClaimedCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ClaimedCredential([redacted])")
    }
}

#[derive(Deserialize)]
pub struct StagedSnapshot {
    #[serde(skip)]
    pub created: bool,
    #[serde(deserialize_with = "id")]
    pub snapshot_id: [u8; 16],
    #[serde(deserialize_with = "decimal")]
    pub size: u64,
}

#[derive(Deserialize)]
pub struct PublishedSnapshot {
    #[serde(deserialize_with = "id")]
    pub snapshot_id: [u8; 16],
    #[serde(deserialize_with = "decimal")]
    pub base_seq: u64,
    #[serde(deserialize_with = "decimal")]
    pub key_epoch: u64,
}

#[derive(Deserialize)]
pub struct LatestSnapshot {
    #[serde(deserialize_with = "id")]
    pub snapshot_id: [u8; 16],
    #[serde(deserialize_with = "decimal")]
    pub base_seq: u64,
    #[serde(deserialize_with = "decimal")]
    pub key_epoch: u64,
    #[serde(deserialize_with = "decimal")]
    pub size: u64,
    #[serde(deserialize_with = "decimal")]
    pub artifact_count: u64,
    #[serde(deserialize_with = "nullable_manifest")]
    pub artifact_manifest: Option<Vec<[u8; 32]>>,
}

#[derive(Deserialize)]
pub struct StagedClosure {
    #[serde(skip)]
    pub created: bool,
    #[serde(deserialize_with = "id")]
    pub snapshot_id: [u8; 16],
    #[serde(deserialize_with = "decimal")]
    pub artifact_count: u64,
}

pub struct PutArtifact {
    pub created: bool,
    pub receipt: ArtifactReceipt,
}

pub struct ArtifactStatus {
    pub artifact_id: [u8; 32],
    pub present: bool,
    pub pinned: bool,
    pub receipt: Option<ArtifactReceipt>,
}

#[derive(Clone, Copy)]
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

impl Op {
    fn success(self, status: u16) -> bool {
        status == 200
            || status == 201
                && matches!(
                    self,
                    Self::Install | Self::Stage | Self::StageClosure | Self::Put
                )
    }

    fn response_cap(self) -> fn(u16) -> u64 {
        match self {
            Self::Chain => |s| {
                if s == 200 {
                    PAGE_RESPONSE_BYTES
                } else {
                    DEFAULT_RESPONSE_BYTES
                }
            },
            Self::Status => |s| {
                if s == 200 {
                    STATUS_RESPONSE_BYTES
                } else {
                    DEFAULT_RESPONSE_BYTES
                }
            },
            Self::Install | Self::Publish => |s| {
                if s == 409 {
                    PAGE_RESPONSE_BYTES
                } else {
                    DEFAULT_RESPONSE_BYTES
                }
            },
            _ => |_| DEFAULT_RESPONSE_BYTES,
        }
    }

    fn allows(self, code: ErrorCode) -> bool {
        use ErrorCode as E;
        if matches!(
            code,
            E::MalformedRequest
                | E::Unauthorized
                | E::Forbidden
                | E::DeviceRevoked
                | E::UnsupportedProtocol
                | E::RateLimited
                | E::InternalError
                | E::ServiceUnavailable
                | E::VaultNotFound
        ) {
            return true;
        }
        match self {
            Self::Chain | Self::Status => false,
            Self::Install => matches!(
                code,
                E::VaultExists
                    | E::ReplicaHalted
                    | E::WritesSuspended
                    | E::MembershipChainInvalid
                    | E::EpochRecordInvalid
                    | E::EpochRecordMissing
                    | E::CutoverHeadNotRevoke
                    | E::GrantHeadNotAdd
                    | E::BadEpochSequence
                    | E::KeyCommitmentMismatch
                    | E::StaleMembershipHead
                    | E::HeadMismatch
                    | E::SnapshotNotFound
                    | E::ArtifactMissing
                    | E::ArtifactBindingMismatch
                    | E::QuotaExceeded
                    | E::MalformedObject
                    | E::UnsupportedSuite
            ),
            Self::Claim => matches!(code, E::DeviceNotFound | E::ClaimProofInvalid),
            Self::Stage => matches!(
                code,
                E::ReplicaHalted
                    | E::WritesSuspended
                    | E::PayloadTooLarge
                    | E::MalformedObject
                    | E::UnsupportedSuite
                    | E::EpochRejected
                    | E::NonceTupleReused
                    | E::ObjectConflict
                    | E::SnapshotTooLarge
                    | E::QuotaExceeded
            ),
            Self::Publish => matches!(
                code,
                E::ReplicaHalted
                    | E::WritesSuspended
                    | E::SnapshotNotFound
                    | E::MalformedObject
                    | E::EpochRejected
                    | E::HeadMismatch
                    | E::ArtifactMissing
                    | E::ArtifactBindingMismatch
                    | E::QuotaExceeded
            ),
            Self::Latest | Self::Snapshot | Self::Closure => code == E::SnapshotNotFound,
            Self::StageClosure => matches!(
                code,
                E::ReplicaHalted
                    | E::WritesSuspended
                    | E::SnapshotNotFound
                    | E::SnapshotTooLarge
                    | E::MalformedObject
                    | E::QuotaExceeded
            ),
            Self::Put => matches!(
                code,
                E::WritesSuspended
                    | E::MalformedObject
                    | E::EpochRejected
                    | E::ObjectConflict
                    | E::PayloadTooLarge
                    | E::QuotaExceeded
            ),
            Self::Artifact => code == E::ArtifactNotFound,
        }
    }
}

struct Answer {
    status: u16,
    retry_after: Option<u64>,
    bytes: Vec<u8>,
}

impl Answer {
    fn bad(&self) -> ClientError {
        ClientError::BadResponse {
            status: self.status,
            retry_after: self.retry_after,
        }
    }

    fn parse<D: DeserializeOwned>(&self) -> Result<D, ClientError> {
        serde_json::from_slice::<Object<D>>(&self.bytes)
            .map(|v| v.0)
            .map_err(|_| self.bad())
    }

    fn parse_seed<'de, S: DeserializeSeed<'de>>(
        &'de self,
        seed: S,
    ) -> Result<S::Value, ClientError> {
        let mut d = serde_json::Deserializer::from_slice(&self.bytes);
        let value = seed.deserialize(&mut d).map_err(|_| self.bad())?;
        d.end().map_err(|_| self.bad())?;
        Ok(value)
    }

    fn details<D: DeserializeOwned>(&self) -> Result<D, ClientError> {
        self.parse::<DetailsWire<D>>().map(|v| v.error.0.details.0)
    }

    fn success(
        &self,
        op: Op,
        epoch: Option<u64>,
        manifest: &[[u8; 32]],
    ) -> Result<(), ClientError> {
        if op.success(self.status) {
            Ok(())
        } else {
            Err(self.refusal(op, epoch, manifest))
        }
    }

    fn refusal(&self, op: Op, epoch: Option<u64>, manifest: &[[u8; 32]]) -> ClientError {
        use ErrorCode as E;
        let code = self
            .parse::<CodeWire>()
            .ok()
            .and_then(|v| E::from_name(&v.error.code));
        if self.bytes.len() as u64 > DEFAULT_RESPONSE_BYTES && code != Some(E::HeadMismatch) {
            return ClientError::ResponseTooLarge;
        }
        let Some(code) = code.filter(|c| c.status() == self.status && op.allows(*c)) else {
            return self.bad();
        };
        match code {
            E::HeadMismatch => match self.details::<StaleWire>() {
                Ok(v) if v.voids => ClientError::UnsupportedVoids,
                Ok(_) => ClientError::StaleHead,
                Err(error) => error,
            },
            E::ArtifactMissing => {
                let missing = if let Some(epoch) = epoch {
                    match self.details::<InstallMissingWire>() {
                        Ok(v) if v.key_epoch == epoch => v.missing,
                        _ => return self.bad(),
                    }
                } else {
                    match self.details::<PublishMissingWire>() {
                        Ok(v) => v.missing,
                        Err(error) => return error,
                    }
                };
                if missing.is_empty()
                    || missing.iter().collect::<BTreeSet<_>>().len() != missing.len()
                    || (!manifest.is_empty()
                        && missing
                            .iter()
                            .any(|id| manifest.binary_search(&id.0).is_err()))
                {
                    return self.bad();
                }
                ClientError::MissingArtifacts {
                    key_epoch: epoch,
                    missing: missing.into_iter().map(|d| d.0).collect(),
                }
            }
            E::ReplicaHalted => match self.details::<HaltWire>() {
                Ok(v) if v.stopped_at > 0 => ClientError::ReplicaHalted {
                    stopped_at: v.stopped_at,
                },
                _ => self.bad(),
            },
            E::PayloadTooLarge if matches!(op, Op::Stage) => match self.details::<LimitWire>() {
                Ok(v) => ClientError::SingleRequestLimit {
                    max_bytes: v.single_request_max_bytes,
                },
                Err(error) => error,
            },
            _ => ClientError::Service(ServiceError {
                code,
                retry_after: self.retry_after,
                envelope: None,
                missing: None,
            }),
        }
    }
}

fn transport_error(error: TransportError) -> ClientError {
    match error {
        TransportError::NoAnswer => ClientError::LostAnswer,
        TransportError::ResponseTooLarge => ClientError::ResponseTooLarge,
    }
}

fn request_error(error: InvalidRequest) -> ClientError {
    ClientError::InvalidRequest(error)
}

fn manifest(ids: &[[u8; 32]]) -> Result<Vec<String>, ClientError> {
    if ids.len() > MAX_MANIFEST_IDS || !ids.windows(2).all(|pair| pair[0] < pair[1]) {
        return Err(request_error(InvalidRequest::Manifest));
    }
    Ok(ids.iter().map(|id| encode_hex(id)).collect())
}

fn snapshot_path(vault: &[u8; 16], snapshot: &[u8; 16], suffix: &str) -> String {
    vault_path(vault, &format!("snapshots/{}{suffix}", encode_id(snapshot)))
}

fn artifact_path(
    vault: &[u8; 16],
    artifact: &[u8; 32],
    key_epoch: u64,
) -> Result<String, ClientError> {
    if key_epoch == 0 {
        return Err(request_error(InvalidRequest::KeyEpoch));
    }
    Ok(vault_path(
        vault,
        &format!("artifacts/{}?key_epoch={key_epoch}", encode_hex(artifact)),
    ))
}

impl<T: Transport> SyncClient<T> {
    fn setup_send(
        &self,
        op: Op,
        method: Method,
        path: &str,
        bearer: &str,
        body: Option<&[u8]>,
    ) -> Result<Answer, ClientError> {
        let version = PROTOCOL_VERSION.to_string();
        let response_cap = op.response_cap();
        let Response {
            status,
            retry_after,
            body: mut source,
        } = self
            .transport
            .send(&Request {
                method,
                path,
                bearer: Some(bearer),
                headers: &[("DohFlow-Protocol", version.as_str())],
                body,
                response_cap,
            })
            .map_err(transport_error)?;
        // Apply E1's decoded error-tail cutoff even though no entry is returned to the caller.
        let page =
            (status == 409 && matches!(op, Op::Install | Op::Publish)).then_some(PagePath::Push);
        let bytes = read_bounded(
            &mut *source,
            response_cap(status),
            page,
            status,
            retry_after,
        )?;
        Ok(Answer {
            status,
            retry_after,
            bytes,
        })
    }

    /// Fetch records after both cursors. The 48 MiB cap is for synthetic proof, not a promise that all full chains fit.
    /// # Errors
    /// A [`ClientError`] on a refusal, bad reply or transport failure.
    pub fn get_chain(
        &self,
        credential: &Credential,
        vault: &[u8; 16],
        after_version: u64,
        after_ordinal: u64,
    ) -> Result<Chain, ClientError> {
        let path = vault_path(
            vault,
            &format!("chain?after_version={after_version}&after_ordinal={after_ordinal}"),
        );
        let answer = self.setup_send(Op::Chain, Method::Get, &path, credential.expose(), None)?;
        answer.success(Op::Chain, None, &[])?;
        let cap = |cursor| {
            usize::try_from(cursor)
                .ok()
                .and_then(|n| MAX_CHAIN_LEN.checked_sub(n))
                .ok_or_else(|| answer.bad())
        };
        let chain = answer.parse_seed(ChainSeed {
            membership: cap(after_version)?,
            epochs: cap(after_ordinal)?,
        })?;
        if (after_version == 0 && chain.membership.is_empty())
            || (after_ordinal == 0 && chain.epochs.is_empty())
        {
            return Err(answer.bad());
        }
        let mut seen = BTreeSet::new();
        let mut version = after_version;
        let mut last_membership = None;
        for entry in &chain.membership {
            let id = SignedRecord::parse(&entry.record, MEMBERSHIP_BYTES)
                .map_err(|_| answer.bad())?
                .id();
            if version.checked_add(1) != Some(entry.version) || !seen.insert(id) {
                return Err(answer.bad());
            }
            version = entry.version;
            last_membership = Some(id);
        }
        if last_membership.is_some_and(|id| id != chain.membership_head) {
            return Err(answer.bad());
        }
        let mut ordinal = after_ordinal;
        let mut position = 0;
        for entry in &chain.epochs {
            let id = SignedRecord::parse(&entry.record, EPOCH_BYTES)
                .map_err(|_| answer.bad())?
                .id();
            if ordinal.checked_add(1) != Some(entry.ordinal)
                || entry.position < position
                || (entry.ordinal == 1 && entry.position != 0)
                || !seen.insert(id)
            {
                return Err(answer.bad());
            }
            ordinal = entry.ordinal;
            position = entry.position;
        }
        Ok(chain)
    }

    /// Install a genesis or grant. A snapshot id and its base position travel together.
    /// # Errors
    /// A [`ClientError`] on a refusal, bad request or answer, or transport failure.
    pub fn install_epoch(
        &self,
        caller: Caller<'_>,
        vault: &[u8; 16],
        membership_record: Option<&[u8]>,
        epoch_record: &[u8],
        snapshot: Option<(&[u8; 16], u64)>,
        artifact_manifest: &[[u8; 32]],
    ) -> Result<InstalledEpoch, ClientError> {
        if epoch_record.len() > EPOCH_BYTES {
            return Err(request_error(InvalidRequest::Record));
        }
        let signed = SignedRecord::parse(epoch_record, EPOCH_BYTES)
            .map_err(|_| request_error(InvalidRequest::Record))?;
        let epoch =
            EpochBody::decode(&signed.body).map_err(|_| request_error(InvalidRequest::Record))?;
        if &epoch.vault_id != vault {
            return Err(request_error(InvalidRequest::Record));
        }
        let genesis = match epoch.reason {
            Reason::Genesis => true,
            Reason::Grant => false,
            _ => return Err(request_error(InvalidRequest::ReasonOutOfSlice)),
        };
        if caller.account() != genesis {
            return Err(request_error(InvalidRequest::CredentialKind));
        }
        let shape_error = || request_error(InvalidRequest::InstallShape);
        let membership = membership_record
            .filter(|b| b.len() <= MEMBERSHIP_BYTES)
            .ok_or_else(shape_error)?;
        let member_id = SignedRecord::parse(membership, MEMBERSHIP_BYTES)
            .map_err(|_| shape_error())?
            .id();
        if member_id != epoch.membership_head || (genesis && !matches!(snapshot, Some((_, 0)))) {
            return Err(shape_error());
        }
        if snapshot.is_none() && !artifact_manifest.is_empty() {
            return Err(request_error(InvalidRequest::Manifest));
        }
        let body = json_body(&InstallBody {
            membership_record: encode_base64(membership),
            epoch_record: encode_base64(epoch_record),
            snapshot_id: snapshot.map(|(id, _)| encode_id(id)),
            base_seq: snapshot.map(|(_, seq)| seq.to_string()),
            artifact_manifest: manifest(artifact_manifest)?,
        });
        let answer = self.setup_send(
            Op::Install,
            Method::Post,
            &vault_path(vault, "epochs"),
            caller.bearer(),
            Some(&body),
        )?;
        answer.success(Op::Install, Some(epoch.key_epoch), artifact_manifest)?;
        let mut reply: InstalledEpoch = answer.parse()?;
        if reply.epoch_record_id != signed.id()
            || reply.membership_head != member_id
            || reply.key_epoch != epoch.key_epoch
            || (genesis && (reply.ordinal != 1 || reply.position != 0))
            || (!genesis
                && (reply.ordinal < 2 || snapshot.is_some_and(|(_, seq)| reply.position != seq)))
        {
            return Err(answer.bad());
        }
        reply.created = answer.status == 201;
        Ok(reply)
    }

    /// Claim a device credential using the supplied proof; this method does not read a clock.
    /// # Errors
    /// A [`ClientError`] on a refusal, bad reply or transport failure.
    pub fn claim_credential(
        &self,
        account: &AccountCredential,
        vault: &[u8; 16],
        device: &[u8; 16],
        issued_at: i64,
        proof: &[u8; 64],
    ) -> Result<ClaimedCredential, ClientError> {
        let path = vault_path(vault, &format!("devices/{}/credential", encode_id(device)));
        let body = json_body(&ClaimBody {
            issued_at: issued_at.to_string(),
            proof: encode_base64(proof),
        });
        let answer = self.setup_send(
            Op::Claim,
            Method::Post,
            &path,
            account.expose(),
            Some(&body),
        )?;
        answer.success(Op::Claim, None, &[])?;
        let reply: ClaimWire = answer.parse()?;
        if reply.device_id != *device || reply.credential.expose().is_empty() {
            return Err(answer.bad());
        }
        Ok(ClaimedCredential {
            credential: reply.credential,
            expires_at: reply.expires_at,
        })
    }

    /// Publish a staged snapshot at the given base.
    /// # Errors
    /// A [`ClientError`] on a refusal, bad request or reply, or transport failure.
    pub fn publish_snapshot(
        &self,
        credential: &Credential,
        vault: &[u8; 16],
        snapshot: &[u8; 16],
        base_seq: u64,
        artifact_manifest: &[[u8; 32]],
    ) -> Result<PublishedSnapshot, ClientError> {
        let body = json_body(&PublishBody {
            base_seq: base_seq.to_string(),
            artifact_manifest: manifest(artifact_manifest)?,
        });
        let answer = self.setup_send(
            Op::Publish,
            Method::Post,
            &snapshot_path(vault, snapshot, "/publish"),
            credential.expose(),
            Some(&body),
        )?;
        answer.success(Op::Publish, None, artifact_manifest)?;
        let v: PublishedSnapshot = answer.parse()?;
        if v.snapshot_id != *snapshot || v.base_seq != base_seq || v.key_epoch == 0 {
            return Err(answer.bad());
        }
        Ok(v)
    }

    /// Read the latest published snapshot's metadata.
    /// # Errors
    /// A [`ClientError`] on a refusal, bad reply or transport failure.
    pub fn get_latest_snapshot(
        &self,
        credential: &Credential,
        vault: &[u8; 16],
    ) -> Result<LatestSnapshot, ClientError> {
        let answer = self.setup_send(
            Op::Latest,
            Method::Get,
            &vault_path(vault, "snapshots/latest"),
            credential.expose(),
            None,
        )?;
        answer.success(Op::Latest, None, &[])?;
        answer.parse()
    }

    /// Look up receipts and pins in request order.
    /// # Errors
    /// A [`ClientError`] on a refusal, bad request or reply, or transport failure.
    pub fn get_artifact_status(
        &self,
        credential: &Credential,
        vault: &[u8; 16],
        key_epoch: u64,
        artifacts: &[ArtifactId],
    ) -> Result<Vec<ArtifactStatus>, ClientError> {
        if artifacts.len() > MAX_MANIFEST_IDS {
            return Err(request_error(InvalidRequest::TooManyIds));
        }
        if key_epoch == 0 {
            return Err(request_error(InvalidRequest::KeyEpoch));
        }
        let body = json_body(&StatusBody {
            key_epoch: key_epoch.to_string(),
            artifact_ids: artifacts
                .iter()
                .map(|id| encode_hex(id.as_bytes()))
                .collect(),
        });
        let answer = self.setup_send(
            Op::Status,
            Method::Post,
            &vault_path(vault, "artifacts/status"),
            credential.expose(),
            Some(&body),
        )?;
        answer.success(Op::Status, None, &[])?;
        let entries = answer.parse_seed(StatusSeed {
            cap: artifacts.len(),
        })?;
        if entries.len() != artifacts.len() {
            return Err(answer.bad());
        }
        artifacts
            .iter()
            .zip(entries)
            .map(|(expected, entry)| {
                if *expected.as_bytes() != entry.artifact_id.0 {
                    return Err(answer.bad());
                }
                let receipt = match (
                    entry.present,
                    entry.ciphertext_length,
                    entry.ciphertext_sha256,
                ) {
                    (false, None, None) => None,
                    (true, Some(length), Some(hash)) => {
                        Some(receipt(vault, key_epoch, *expected, length.0, hash.0))
                    }
                    _ => return Err(answer.bad()),
                };
                Ok(ArtifactStatus {
                    artifact_id: *expected.as_bytes(),
                    present: entry.present,
                    pinned: entry.pinned,
                    receipt,
                })
            })
            .collect()
    }
}

impl<T: ObjectTransport> SyncClient<T> {
    fn setup_open<'a>(
        &'a self,
        method: ObjectMethod,
        path: &str,
        bearer: &str,
        body: Option<&[u8]>,
    ) -> Result<ObjectResponse<'a>, ClientError> {
        let version = PROTOCOL_VERSION.to_string();
        self.transport
            .open(&ObjectRequest {
                method,
                path,
                bearer: Some(bearer),
                headers: &[("DohFlow-Protocol", version.as_str())],
                body,
            })
            .map_err(transport_error)
    }

    fn object_json(
        &self,
        path: &str,
        caller: Caller<'_>,
        bytes: &[u8],
    ) -> Result<Answer, ClientError> {
        let r = self.setup_open(ObjectMethod::Put, path, caller.bearer(), Some(bytes))?;
        let bytes = BoundedObject::new(r.body, DEFAULT_RESPONSE_BYTES, r.declared_len).collect()?;
        Ok(Answer {
            status: r.status,
            retry_after: r.retry_after,
            bytes,
        })
    }

    fn object_body(
        &self,
        op: Op,
        path: &str,
        credential: &Credential,
        cap: u64,
    ) -> Result<BoundedObject<'_>, ClientError> {
        let ObjectResponse {
            status,
            retry_after,
            declared_len,
            body,
        } = self.setup_open(ObjectMethod::Get, path, credential.expose(), None)?;
        let success = op.success(status);
        let body = BoundedObject::new(
            body,
            if success { cap } else { DEFAULT_RESPONSE_BYTES },
            declared_len,
        );
        if success {
            return Ok(body);
        }
        let answer = Answer {
            status,
            retry_after,
            bytes: body.collect()?,
        };
        Err(answer.refusal(op, None, &[]))
    }

    /// Stage one complete snapshot, subject to the optional advertised single-request limit.
    /// # Errors
    /// A [`ClientError`] on a refusal, bad request or reply, or transport failure.
    pub fn stage_snapshot(
        &self,
        caller: Caller<'_>,
        vault: &[u8; 16],
        snapshot: &[u8; 16],
        bytes: &[u8],
        single_request_max: Option<u64>,
    ) -> Result<StagedSnapshot, ClientError> {
        let len = bytes.len() as u64;
        stage_size(len, single_request_max)?;
        let header = parse_container(bytes)
            .map_err(|_| request_error(InvalidRequest::Snapshot))?
            .header;
        if !matches!(header.object, ObjectKind::Snapshot { .. })
            || header.vault_id != *vault
            || header.object_id != *snapshot
        {
            return Err(request_error(InvalidRequest::Snapshot));
        }
        if caller.account() && header.key_epoch != 1 {
            return Err(request_error(InvalidRequest::CredentialKind));
        }
        let answer = self.object_json(&snapshot_path(vault, snapshot, ""), caller, bytes)?;
        answer.success(Op::Stage, None, &[])?;
        let mut v: StagedSnapshot = answer.parse()?;
        if v.snapshot_id != *snapshot || v.size != len {
            return Err(answer.bad());
        }
        v.created = answer.status == 201;
        Ok(v)
    }

    /// Start an unread snapshot download. Late failures are I/O errors containing a [`ClientError`].
    /// # Errors
    /// A [`ClientError`] on a refusal or a failure before the stream is returned.
    pub fn get_snapshot(
        &self,
        credential: &Credential,
        vault: &[u8; 16],
        snapshot: &[u8; 16],
    ) -> Result<Box<dyn Read + '_>, ClientError> {
        let reader = self.object_body(
            Op::Snapshot,
            &snapshot_path(vault, snapshot, ""),
            credential,
            SNAPSHOT_BYTES,
        )?;
        Ok(Box::new(reader))
    }

    /// Stage a snapshot's binary closure sidecar.
    /// # Errors
    /// A [`ClientError`] on a refusal, bad request or reply, or transport failure.
    pub fn stage_snapshot_closure(
        &self,
        caller: Caller<'_>,
        vault: &[u8; 16],
        snapshot: &[u8; 16],
        bytes: &[u8],
    ) -> Result<StagedClosure, ClientError> {
        let _ = ClosureManifest::from_sidecar(bytes)
            .map_err(|_| request_error(InvalidRequest::Closure))?;
        let answer =
            self.object_json(&snapshot_path(vault, snapshot, "/closure"), caller, bytes)?;
        answer.success(Op::StageClosure, None, &[])?;
        let mut v: StagedClosure = answer.parse()?;
        if v.snapshot_id != *snapshot || v.artifact_count != (bytes.len() / 32) as u64 {
            return Err(answer.bad());
        }
        v.created = answer.status == 201;
        Ok(v)
    }

    /// Read the stored closure bytes; verification belongs to the caller.
    /// # Errors
    /// A [`ClientError`] on a refusal or a failed or oversized download.
    pub fn get_snapshot_closure(
        &self,
        credential: &Credential,
        vault: &[u8; 16],
        snapshot: &[u8; 16],
    ) -> Result<Vec<u8>, ClientError> {
        self.object_body(
            Op::Closure,
            &snapshot_path(vault, snapshot, "/closure"),
            credential,
            MAX_CLOSURE_SIDECAR_LEN as u64,
        )?
        .collect()
    }

    /// Put the exact artifact container and match the receipt to its address and length.
    /// # Errors
    /// A [`ClientError`] on a refusal, bad request or reply, or transport failure.
    pub fn put_artifact(
        &self,
        caller: Caller<'_>,
        vault: &[u8; 16],
        artifact: &ArtifactId,
        key_epoch: u64,
        bytes: &[u8],
    ) -> Result<PutArtifact, ClientError> {
        let path = artifact_path(vault, artifact.as_bytes(), key_epoch)?;
        if caller.account() && key_epoch != 1 {
            return Err(request_error(InvalidRequest::CredentialKind));
        }
        let answer = self.object_json(&path, caller, bytes)?;
        answer.success(Op::Put, None, &[])?;
        let v: ReceiptWire = answer.parse()?;
        if v.artifact_id.0 != *artifact.as_bytes()
            || v.key_epoch != key_epoch
            || bytes
                .len()
                .checked_sub(ARTIFACT_FRAME_BYTES)
                .map(|n| n as u64)
                != Some(v.ciphertext_length)
        {
            return Err(answer.bad());
        }
        Ok(PutArtifact {
            created: answer.status == 201,
            receipt: receipt(
                vault,
                key_epoch,
                *artifact,
                v.ciphertext_length,
                v.ciphertext_sha256.0,
            ),
        })
    }

    /// Read an artifact container as received.
    /// # Errors
    /// A [`ClientError`] on a refusal, invalid key epoch, or failed or oversized download.
    pub fn get_artifact(
        &self,
        credential: &Credential,
        vault: &[u8; 16],
        artifact: &[u8; 32],
        key_epoch: u64,
    ) -> Result<Vec<u8>, ClientError> {
        let path = artifact_path(vault, artifact, key_epoch)?;
        self.object_body(
            Op::Artifact,
            &path,
            credential,
            MAX_ARTIFACT_CONTAINER as u64,
        )?
        .collect()
    }
}

fn stage_size(len: u64, single_request_max: Option<u64>) -> Result<(), ClientError> {
    if len > SNAPSHOT_BYTES {
        return Err(request_error(InvalidRequest::SnapshotTooLarge));
    }
    if single_request_max.is_some_and(|max| len > max) {
        return Err(request_error(InvalidRequest::NeedsUploadInParts));
    }
    Ok(())
}

fn receipt(
    vault: &[u8; 16],
    epoch: u64,
    artifact_id: ArtifactId,
    len: u64,
    hash: [u8; 32],
) -> ArtifactReceipt {
    ArtifactReceipt {
        vault_id: *vault,
        key_epoch: epoch,
        artifact_id,
        ciphertext_length: len,
        ciphertext_sha256: hash,
    }
}

fn json_body<T: Serialize>(value: &T) -> Vec<u8> {
    // No custom serialization or nonstring map keys.
    serde_json::to_vec(value).unwrap_or_default()
}

#[derive(Serialize)]
struct InstallBody {
    membership_record: String,
    epoch_record: String,
    snapshot_id: Option<String>,
    base_seq: Option<String>,
    artifact_manifest: Vec<String>,
}
#[derive(Serialize)]
struct ClaimBody {
    issued_at: String,
    proof: String,
}
#[derive(Serialize)]
struct PublishBody {
    base_seq: String,
    artifact_manifest: Vec<String>,
}
#[derive(Serialize)]
struct StatusBody {
    key_epoch: String,
    #[serde(rename = "ids")]
    artifact_ids: Vec<String>,
}

#[derive(Deserialize)]
struct StaleWire {
    #[serde(default, deserialize_with = "present")]
    voids: bool,
}
#[derive(Deserialize)]
struct HaltWire {
    #[serde(deserialize_with = "decimal")]
    stopped_at: u64,
}
#[derive(Deserialize)]
struct LimitWire {
    #[serde(deserialize_with = "decimal")]
    single_request_max_bytes: u64,
}
#[derive(Deserialize)]
struct InstallMissingWire {
    #[serde(deserialize_with = "decimal")]
    key_epoch: u64,
    #[serde(deserialize_with = "digest_list")]
    missing: Vec<Digest>,
}
#[derive(Deserialize)]
struct PublishMissingWire {
    #[serde(deserialize_with = "digest_list")]
    missing: Vec<Digest>,
}
#[derive(Deserialize)]
struct ClaimWire {
    #[serde(deserialize_with = "id")]
    device_id: [u8; 16],
    #[serde(deserialize_with = "credential")]
    credential: Credential,
    #[serde(deserialize_with = "required_nullable")]
    expires_at: Option<String>,
}
#[derive(Deserialize)]
struct ReceiptWire {
    artifact_id: Digest,
    #[serde(deserialize_with = "decimal")]
    key_epoch: u64,
    #[serde(deserialize_with = "decimal")]
    ciphertext_length: u64,
    ciphertext_sha256: Digest,
}
#[derive(Deserialize)]
struct EntryWire {
    artifact_id: Digest,
    present: bool,
    pinned: bool,
    ciphertext_length: Option<Decimal>,
    ciphertext_sha256: Option<Digest>,
}

#[derive(Deserialize)]
struct Decimal(#[serde(deserialize_with = "decimal")] u64);
#[derive(Deserialize, Eq, PartialEq, Ord, PartialOrd)]
struct Digest(#[serde(deserialize_with = "digest")] [u8; 32]);

fn required_nullable<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    Option::deserialize(d)
}
fn credential<'de, D: Deserializer<'de>>(d: D) -> Result<Credential, D::Error> {
    String::deserialize(d).map(Credential::new)
}
fn record<'de, const MAX: usize, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
    form(d, |text| {
        if text.len() > (MAX * 4).div_ceil(3) {
            return None;
        }
        let bytes = URL_SAFE_NO_PAD.decode(text).ok()?;
        (!bytes.is_empty() && bytes.len() <= MAX).then_some(bytes)
    })
}

struct List<T> {
    cap: usize,
    marker: PhantomData<fn() -> T>,
}
impl<T> List<T> {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            marker: PhantomData,
        }
    }
}
impl<'de, T: Deserialize<'de>> DeserializeSeed<'de> for List<T> {
    type Value = Vec<T>;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_seq(self)
    }
}
impl<'de, T: Deserialize<'de>> Visitor<'de> for List<T> {
    type Value = Vec<T>;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a bounded list")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut values = Vec::new();
        while values.len() < self.cap {
            let Some(value) = seq.next_element()? else {
                return Ok(values);
            };
            values.push(value);
        }
        if seq.next_element::<IgnoredAny>()?.is_some() {
            return Err(de::Error::custom("list exceeds limit"));
        }
        Ok(values)
    }
}
fn digest_list<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Digest>, D::Error> {
    List::new(MAX_MANIFEST_IDS).deserialize(d)
}
fn nullable_manifest<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<[u8; 32]>>, D::Error> {
    struct Nullable;
    impl<'de> Visitor<'de> for Nullable {
        type Value = Option<Vec<[u8; 32]>>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("null or a bounded digest list")
        }
        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
            digest_list(d).map(|list| Some(list.into_iter().map(|id| id.0).collect()))
        }
    }
    d.deserialize_option(Nullable)
}

struct ChainSeed {
    membership: usize,
    epochs: usize,
}
impl<'de> DeserializeSeed<'de> for ChainSeed {
    type Value = Chain;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Chain, D::Error> {
        d.deserialize_map(self)
    }
}
impl<'de> Visitor<'de> for ChainSeed {
    type Value = Chain;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a chain object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Chain, A::Error> {
        let (mut head, mut membership, mut epochs) = (None, None, None);
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "membership_head" if head.is_none() => head = Some(map.next_value::<Digest>()?.0),
                "membership" if membership.is_none() => {
                    membership = Some(
                        map.next_value_seed(List::<Object<ChainMembership>>::new(self.membership))?,
                    )
                }
                "epochs" if epochs.is_none() => {
                    epochs =
                        Some(map.next_value_seed(List::<Object<ChainEpoch>>::new(self.epochs))?)
                }
                "membership_head" | "membership" | "epochs" => {
                    return Err(de::Error::custom("repeated member"))
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Chain {
            membership_head: head.ok_or_else(|| de::Error::missing_field("membership_head"))?,
            membership: membership
                .ok_or_else(|| de::Error::missing_field("membership"))?
                .into_iter()
                .map(|v| v.0)
                .collect(),
            epochs: epochs
                .ok_or_else(|| de::Error::missing_field("epochs"))?
                .into_iter()
                .map(|v| v.0)
                .collect(),
        })
    }
}
struct StatusSeed {
    cap: usize,
}
impl<'de> DeserializeSeed<'de> for StatusSeed {
    type Value = Vec<EntryWire>;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_map(self)
    }
}
impl<'de> Visitor<'de> for StatusSeed {
    type Value = Vec<EntryWire>;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an artifact status object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut entries = None;
        while let Some(key) = map.next_key::<String>()? {
            if key == "artifacts" {
                if entries.is_some() {
                    return Err(de::Error::duplicate_field("artifacts"));
                }
                entries = Some(map.next_value_seed(List::<Object<EntryWire>>::new(self.cap))?);
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(entries
            .ok_or_else(|| de::Error::missing_field("artifacts"))?
            .into_iter()
            .map(|v| v.0)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_protocol_limit_wins_over_advertised_limit() {
        // Same size gate as stage_snapshot, without allocating a GiB upload in this test.
        const PROTOCOL_MAX: u64 = 1_073_742_137;
        assert_eq!(stage_size(PROTOCOL_MAX, None), Ok(()));
        assert_eq!(stage_size(PROTOCOL_MAX, Some(PROTOCOL_MAX)), Ok(()));
        for advertised in [None, Some(1), Some(u64::MAX)] {
            assert_eq!(
                stage_size(PROTOCOL_MAX + 1, advertised),
                Err(request_error(InvalidRequest::SnapshotTooLarge))
            );
        }
        assert_eq!(
            stage_size(PROTOCOL_MAX, Some(PROTOCOL_MAX - 1)),
            Err(request_error(InvalidRequest::NeedsUploadInParts))
        );
    }
}
