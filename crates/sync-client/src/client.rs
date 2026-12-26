//! The five operations of slice 1.

use std::collections::{BTreeMap, BTreeSet};

use serde::de::DeserializeOwned;
use sync_core::envelope::ArtifactManifest;
use sync_core::header::{ObjectKind, PROTOCOL_VERSION};
use sync_core::service::parse_push;

use crate::body::{read_bounded, PagePath};
use crate::error::{
    ClientError, ErrorCode, InvalidRequest, MissingArtifacts, RejectedEnvelope, ServiceError,
};
use crate::transport::{
    Credential, Method, Request, Response, Transport, TransportError, DEFAULT_RESPONSE_BYTES,
    PAGE_RESPONSE_BYTES,
};
use crate::wire::{
    encode_base64, encode_hex, encode_id, AckBody, AckWire, CodeWire, DetailsWire, EnvelopeBody,
    HeadMismatch, Info, LogEntry, MismatchWire, MissingWire, PullPage, PullWire, PushAccepted,
    PushBody, PushResult, PushWire, RejectedWire, TruncatedWire, VaultStatus,
};

/// `max_envelope_container_bytes` of section 7.1.
pub const MAX_ENVELOPE_CONTAINER_BYTES: usize = 17_040_163;
/// `max_artifact_manifest_ids` of section 7.1.
pub const MAX_MANIFEST_IDS: usize = 4096;

/// One envelope to push: the sealed container, as kept for exact-byte retry, and the ids of its
/// delta manifest in ascending order.
#[derive(Clone, Copy)]
pub struct OutboundEnvelope<'a> {
    pub container: &'a [u8],
    pub artifact_manifest: &'a [[u8; 32]],
}

/// The Sync service's requests over a [`Transport`].
pub struct SyncClient<T: Transport> {
    pub(crate) transport: T,
}

impl<T: Transport> SyncClient<T> {
    #[must_use]
    pub const fn new(transport: T) -> Self {
        Self { transport }
    }

    /// `getInfo` (4.1). Sends no credential.
    ///
    /// # Errors
    /// A [`ClientError`].
    pub fn get_info(&self) -> Result<Info, ClientError> {
        let response = self.send(Operation::Info, Method::Get, "/info", None, None)?;
        let info: Info = success(&response, Operation::Info)?;
        let limits = &info.limits;
        if !valid_set(&info.protocol_versions)
            || !valid_set(&info.suites)
            || limits.push_batch_max_envelopes == 0
            || limits.pull_page_max_entries == 0
            || limits.pull_page_max_bytes == 0
            || limits
                .snapshot_part_max_bytes
                .is_some_and(|n| n < 5_242_880)
            // A server must accept every legal snapshot by at least one route (§4.13).
            || (limits.snapshot_part_max_bytes.is_none() && limits.snapshot_single_request_max_bytes.is_some_and(|n| n < 1_073_742_137))
        {
            return Err(bad(&response));
        }
        Ok(info)
    }

    /// `getStatus` (4.2).
    ///
    /// # Errors
    /// A [`ClientError`].
    pub fn get_status(
        &self,
        credential: &Credential,
        vault_id: &[u8; 16],
    ) -> Result<VaultStatus, ClientError> {
        let path = vault_path(vault_id, "status");
        let response = self.send(
            Operation::Status,
            Method::Get,
            &path,
            Some(credential),
            None,
        )?;
        let status: VaultStatus = success(&response, Operation::Status)?;
        let snapshot = status.latest_snapshot;
        // Every key change publishes a snapshot. Grants need not, but keep the key.
        if !(status.floor_seq..=status.head_seq).contains(&snapshot.base_seq)
            || status.key_epoch == 0
            || snapshot.key_epoch != status.key_epoch
            || !valid_devices(&status)
        {
            return Err(bad(&response));
        }
        Ok(status)
    }

    /// `pushEnvelopes` (4.6). The server's `push_batch_max_envelopes` is the caller's to honour.
    ///
    /// # Errors
    /// A [`ClientError`]; [`ClientError::HeadMismatch`] for a stale `base_seq`.
    pub fn push(
        &self,
        credential: &Credential,
        vault_id: &[u8; 16],
        base_seq: u64,
        envelopes: &[OutboundEnvelope<'_>],
    ) -> Result<PushAccepted, ClientError> {
        let (commands, body) =
            push_body(vault_id, base_seq, envelopes).map_err(ClientError::InvalidRequest)?;
        let path = vault_path(vault_id, "envelopes");
        let response = self.send(
            Operation::Push,
            Method::Post,
            &path,
            Some(credential),
            Some(&body),
        )?;
        if response.status != 200 {
            return Err(push_failure(&response, base_seq, &commands));
        }
        let wire: PushWire = parse(&response)?;
        if wire.results.iter().any(|result| result.void_claims) {
            return Err(ClientError::UnsupportedVoids);
        }
        if wire.results.len() != commands.len() {
            return Err(bad(&response));
        }
        // One 200 is one append, now or earlier, under the epoch then in force (§5 steps 6, 9).
        if commands
            .windows(2)
            .any(|pair| pair[0].key_epoch != pair[1].key_epoch)
        {
            return Err(bad(&response));
        }
        // New envelopes take base_seq + 1, + 2, ... in request order (section 5, step 9).
        // All headers bind this exact base. An earlier acceptance advanced the
        // head past it, so a mixed batch cannot also win the CAS (§5 steps 4,9).
        let replay = wire.results.iter().all(|result| result.duplicate);
        let mut appended = base_seq;
        let mut positions = Positions::default();
        let mut results = Vec::with_capacity(wire.results.len());
        for (result, sent) in wire.results.into_iter().zip(&commands) {
            let placed = if replay {
                result.seq > base_seq
            } else {
                appended = appended.checked_add(1).ok_or_else(|| bad(&response))?;
                result.seq == appended
            };
            if result.duplicate != replay
                || result.command_id != sent.id
                || !placed
                || result.seq > wire.head_seq
                || !positions.record(result.command_id, result.seq)
            {
                return Err(bad(&response));
            }
            results.push(PushResult {
                command_id: result.command_id,
                seq: result.seq,
                result_ref: result.result_ref,
                duplicate: result.duplicate,
            });
        }
        if !replay && wire.head_seq != appended {
            return Err(bad(&response));
        }
        Ok(PushAccepted {
            head_seq: wire.head_seq,
            results,
        })
    }

    /// `pullEnvelopes` (4.7), with the server's own page limits.
    ///
    /// # Errors
    /// A [`ClientError`]; [`ClientError::TailTruncated`] below the floor.
    pub fn pull(
        &self,
        credential: &Credential,
        vault_id: &[u8; 16],
        after_seq: u64,
    ) -> Result<PullPage, ClientError> {
        let path = format!(
            "{}?after_seq={after_seq}",
            vault_path(vault_id, "envelopes")
        );
        let response = self.send(Operation::Pull, Method::Get, &path, Some(credential), None)?;
        if response.status != 200 {
            let error = service_error(&response, Operation::Pull)?;
            if error.code == ErrorCode::TailTruncated {
                let truncated: TruncatedWire = details(&response)?;
                if truncated.latest_snapshot.base_seq <= after_seq
                    || truncated.latest_snapshot.key_epoch == 0
                {
                    return Err(bad(&response));
                }
                return Err(ClientError::TailTruncated(truncated.latest_snapshot));
            }
            return Err(ClientError::Service(error));
        }
        let wire: PullWire = parse(&response)?;
        if wire.voids {
            return Err(ClientError::UnsupportedVoids);
        }
        if after_seq < wire.floor_seq
            || !continues(after_seq, wire.head_seq, wire.has_more, &wire.entries)
        {
            return Err(bad(&response));
        }
        Ok(PullPage {
            head_seq: wire.head_seq,
            floor_seq: wire.floor_seq,
            has_more: wire.has_more,
            entries: wire.entries,
        })
    }

    /// `ack` (4.8). Returns the highest sequence the server holds for this device.
    ///
    /// # Errors
    /// A [`ClientError`].
    pub fn ack(
        &self,
        credential: &Credential,
        vault_id: &[u8; 16],
        seq: u64,
    ) -> Result<u64, ClientError> {
        let body = to_json(&AckBody {
            seq: seq.to_string(),
        });
        let path = vault_path(vault_id, "acks");
        let response = self.send(
            Operation::Ack,
            Method::Post,
            &path,
            Some(credential),
            Some(&body),
        )?;
        let wire: AckWire = success(&response, Operation::Ack)?;
        if wire.last_ack_seq < seq {
            return Err(bad(&response));
        }
        Ok(wire.last_ack_seq)
    }

    fn send(
        &self,
        operation: Operation,
        method: Method,
        path: &str,
        credential: Option<&Credential>,
        body: Option<&[u8]>,
    ) -> Result<Answer, ClientError> {
        let response_cap = operation.response_cap();
        let version = PROTOCOL_VERSION.to_string();
        let headers = [("DohFlow-Protocol", version.as_str())];
        let Response {
            status,
            retry_after,
            body: mut reader,
        } = self
            .transport
            .send(&Request {
                method,
                path,
                bearer: credential.map(Credential::expose),
                headers: &headers,
                body,
                response_cap,
            })
            .map_err(|error| match error {
                TransportError::NoAnswer => ClientError::LostAnswer,
                TransportError::ResponseTooLarge => ClientError::ResponseTooLarge,
            })?;
        let body = read_bounded(
            &mut *reader,
            response_cap(status),
            operation.page_path(status),
            status,
            retry_after,
        )?;
        Ok(Answer {
            status,
            retry_after,
            body,
        })
    }
}

/// Only complete in-budget bytes reach the existing wire decoder.
struct Answer {
    status: u16,
    retry_after: Option<u64>,
    body: Vec<u8>,
}

// The accepted index binds a command to one position, and a position
// belongs to one command. Check both directions even for lost answers.
#[derive(Default)]
struct Positions {
    commands: BTreeMap<[u8; 16], u64>,
    occupied: BTreeSet<u64>,
}

impl Positions {
    fn record(&mut self, id: [u8; 16], seq: u64) -> bool {
        self.commands.insert(id, seq).is_none() && self.occupied.insert(seq)
    }
}

fn valid_set(values: &[u32]) -> bool {
    let mut seen = BTreeSet::new();
    !values.is_empty() && values.iter().all(|&v| v != 0 && seen.insert(v))
}

fn valid_devices(status: &VaultStatus) -> bool {
    let mut ids = BTreeSet::new();
    let mut fingerprints = BTreeSet::new();
    // Each visible enrollment takes an add, each revocation another record.
    let mut remaining = status.membership_version;
    let mut active = false;
    for device in &status.devices {
        let Some(left) = remaining.checked_sub(1 + u64::from(device.revoked)) else {
            return false;
        };
        remaining = left;
        active |= !device.revoked;
        if device.last_ack_seq > status.head_seq
            || !ids.insert(device.device_id)
            || !fingerprints.insert(device.device_key_fingerprint)
        {
            return false;
        }
    }
    active
}

fn default_cap(_status: u16) -> u64 {
    DEFAULT_RESPONSE_BYTES
}

/// A pull carries a page only when it succeeds.
fn pull_cap(status: u16) -> u64 {
    if status == 200 {
        PAGE_RESPONSE_BYTES
    } else {
        DEFAULT_RESPONSE_BYTES
    }
}

/// A push carries a page only with `HeadMismatch`.
fn push_cap(status: u16) -> u64 {
    if status == ErrorCode::HeadMismatch.status() {
        PAGE_RESPONSE_BYTES
    } else {
        DEFAULT_RESPONSE_BYTES
    }
}

pub(crate) fn vault_path(vault_id: &[u8; 16], leaf: &str) -> String {
    format!("/vaults/{}/{leaf}", encode_id(vault_id))
}

fn to_json<S: serde::Serialize>(body: &S) -> Vec<u8> {
    // Strings and lists of strings: serialization has no failing case.
    serde_json::to_vec(body).unwrap_or_default()
}

/// Correlate replies with the parsed header and its checked, sorted sidecar.
struct SentCommand<'a> {
    id: [u8; 16],
    container: &'a [u8],
    key_epoch: u64,
    manifest: &'a [[u8; 32]],
}

fn push_body<'a>(
    vault_id: &[u8; 16],
    base_seq: u64,
    envelopes: &[OutboundEnvelope<'a>],
) -> Result<(Vec<SentCommand<'a>>, Vec<u8>), InvalidRequest> {
    if envelopes.is_empty() {
        return Err(InvalidRequest::NoEnvelopes);
    }
    let mut commands = Vec::with_capacity(envelopes.len());
    let mut bodies = Vec::with_capacity(envelopes.len());
    let mut ids_sent = BTreeSet::new();
    let mut tags_sent = BTreeSet::new();
    for envelope in envelopes {
        if envelope.container.len() > MAX_ENVELOPE_CONTAINER_BYTES {
            return Err(InvalidRequest::EnvelopeTooLarge);
        }
        let parsed =
            parse_push(envelope.container, vault_id).map_err(|_| InvalidRequest::Envelope)?;
        if parsed.header.base_seq != base_seq {
            return Err(InvalidRequest::BaseSeqMismatch);
        }
        let ids = envelope.artifact_manifest;
        if ids.len() > MAX_MANIFEST_IDS || !ids.windows(2).all(|pair| pair[0] < pair[1]) {
            return Err(InvalidRequest::Manifest);
        }
        let committed = if ids.is_empty() {
            None
        } else {
            let manifest =
                ArtifactManifest::new(ids.to_vec()).map_err(|_| InvalidRequest::Manifest)?;
            Some(manifest.commitment())
        };
        // `parse_push` has refused every other object kind.
        let ObjectKind::Envelope {
            idempotency_key_tag,
            artifact_manifest_commitment,
            ..
        } = parsed.header.object
        else {
            return Err(InvalidRequest::Envelope);
        };
        if artifact_manifest_commitment != committed {
            return Err(InvalidRequest::ManifestMismatch);
        }
        // The index holds one record per command id and one per tag (vault-format C.10).
        if !ids_sent.insert(parsed.header.object_id)
            || !tags_sent.insert(*idempotency_key_tag.as_bytes())
        {
            return Err(InvalidRequest::DuplicateIdentity);
        }
        commands.push(SentCommand {
            id: parsed.header.object_id,
            container: envelope.container,
            key_epoch: parsed.header.key_epoch,
            manifest: ids,
        });
        bodies.push(EnvelopeBody {
            envelope: encode_base64(envelope.container),
            artifact_manifest: ids.iter().map(|id| encode_hex(id)).collect(),
        });
    }
    let body = to_json(&PushBody {
        base_seq: base_seq.to_string(),
        envelopes: bodies,
    });
    Ok((commands, body))
}

/// Whether `entries` continue the log from `after` without a gap, a repeat or a disorder. An
/// envelope takes the next sequence; an epoch entry sits at the position just reached.
/// Pending the pagination ruling (§4.7): allow distinct ordered epochs at the cursor and
/// `has_more` at head after progress. Fail closed on any nonadvancing continuation: the
/// next request would otherwise have the same cursor. Voids stop this slice before here.
fn continues(after: u64, head: u64, has_more: bool, entries: &[LogEntry]) -> bool {
    let mut reached = after;
    let mut previous: Option<u64> = None;
    let mut records = BTreeSet::new();
    let mut containers = BTreeSet::new();
    for entry in entries {
        match entry {
            LogEntry::Envelope {
                seq,
                artifact_manifest,
                container,
            } => {
                if reached.checked_add(1) != Some(*seq)
                    || container.is_empty()
                    || !containers.insert(container.as_slice())
                    || !artifact_manifest.windows(2).all(|pair| pair[0] < pair[1])
                {
                    return false;
                }
                reached = *seq;
            }
            LogEntry::Epoch {
                position,
                ordinal,
                record_id,
            } => {
                if *position != reached
                    || *ordinal == 0
                    || (*ordinal == 1 && *position != 0)
                    || previous
                        .replace(*ordinal)
                        .is_some_and(|n| n.checked_add(1) != Some(*ordinal))
                    || !records.insert(record_id)
                {
                    return false;
                }
            }
        }
    }
    if has_more {
        reached > after && reached <= head
    } else {
        reached == head
    }
}

fn bad(response: &Answer) -> ClientError {
    ClientError::BadResponse {
        status: response.status,
        retry_after: response.retry_after,
    }
}

fn within(response: &Answer, cap: u64) -> Result<(), ClientError> {
    if response.body.len() as u64 > cap {
        return Err(ClientError::ResponseTooLarge);
    }
    Ok(())
}

#[cfg(test)]
std::thread_local! {
    static PARSE_ATTEMPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn parse<D: DeserializeOwned>(response: &Answer) -> Result<D, ClientError> {
    #[cfg(test)]
    PARSE_ATTEMPTS.with(|attempts| attempts.set(attempts.get() + 1));
    serde_json::from_slice::<crate::wire::Object<D>>(&response.body)
        .map(|record| record.0)
        .map_err(|_| bad(response))
}

fn details<D: DeserializeOwned>(response: &Answer) -> Result<D, ClientError> {
    parse::<DetailsWire<D>>(response).map(|wire| wire.error.0.details.0)
}

/// The success body of an operation whose only success status is 200.
fn success<D: DeserializeOwned>(response: &Answer, operation: Operation) -> Result<D, ClientError> {
    if response.status == 200 {
        parse(response)
    } else {
        Err(ClientError::Service(service_error(response, operation)?))
    }
}

#[derive(Clone, Copy)]
enum Operation {
    Info,
    Status,
    Push,
    Pull,
    Ack,
}

impl Operation {
    fn response_cap(self) -> fn(u16) -> u64 {
        match self {
            Self::Push => push_cap,
            Self::Pull => pull_cap,
            _ => default_cap,
        }
    }

    fn page_path(self, status: u16) -> Option<PagePath> {
        match (self, status) {
            (Self::Pull, 200) => Some(PagePath::Pull),
            // A candidate may precede the code and every other discriminator.
            (Self::Push, 409) => Some(PagePath::Push),
            _ => None,
        }
    }

    fn allows(self, code: ErrorCode) -> bool {
        use ErrorCode as E;
        // §4 and §8.2: common errors apply only to authenticated routes.
        if matches!(self, Self::Info) {
            return false;
        }
        match code {
            E::Unauthorized
            | E::Forbidden
            | E::DeviceRevoked
            | E::MalformedRequest
            | E::UnsupportedProtocol
            | E::RateLimited
            | E::InternalError
            | E::ServiceUnavailable
            | E::VaultNotFound => true,
            E::AckBeyondHead => matches!(self, Self::Ack),
            E::TailTruncated => matches!(self, Self::Pull),
            E::WritesSuspended
            | E::MalformedObject
            | E::UnsupportedSuite
            | E::ProtocolFork
            | E::EpochRejected
            | E::ArtifactMissing
            | E::ArtifactBindingMismatch
            | E::NonceTupleReused
            | E::HeadMismatch
            | E::QuotaExceeded
            | E::PayloadTooLarge => matches!(self, Self::Push),
            _ => false,
        }
    }
}

/// The registered refusal in a non-200 answer. An unknown code, or a known one under another
/// status, is a bad response.
fn service_error(response: &Answer, operation: Operation) -> Result<ServiceError, ClientError> {
    let wire: CodeWire = parse(response)?;
    let code = ErrorCode::from_name(&wire.error.code)
        .filter(|code| code.status() == response.status && operation.allows(*code))
        .ok_or_else(|| bad(response))?;
    if code == ErrorCode::UnsupportedProtocol {
        let versions: crate::wire::SupportedWire = details(response)?;
        if !valid_set(&versions.supported)
            || versions.supported.contains(&u32::from(PROTOCOL_VERSION))
        {
            return Err(bad(response));
        }
    }
    Ok(ServiceError {
        code,
        retry_after: response.retry_after,
        envelope: None,
        missing: None,
    })
}

fn push_failure(response: &Answer, base_seq: u64, commands: &[SentCommand<'_>]) -> ClientError {
    match read_push_failure(response, base_seq, commands) {
        Ok(error) | Err(error) => error,
    }
}

/// `Ok` is a refusal read as the protocol gives it; `Err` is an answer that could not be.
fn read_push_failure(
    response: &Answer,
    base_seq: u64,
    commands: &[SentCommand<'_>],
) -> Result<ClientError, ClientError> {
    // A 409 is read up to the page cap, but only a head mismatch may use more than the default.
    let oversized = within(response, DEFAULT_RESPONSE_BYTES);
    let read = service_error(response, Operation::Push);
    if matches!(&read, Ok(error) if error.code == ErrorCode::HeadMismatch) {
        return head_mismatch(response, base_seq, commands);
    }
    oversized?;
    let mut error = read?;
    if error.code == ErrorCode::ArtifactMissing {
        let missing: MissingWire = details(response)?;
        let sent = commands.get(missing.index).ok_or_else(|| bad(response))?;
        error.envelope = Some(RejectedEnvelope {
            index: missing.index,
            command_id: None,
            accepted_seq: None,
        });
        error.missing = Some(missing_artifacts(response, sent, missing)?);
    } else if matches!(
        error.code,
        ErrorCode::ProtocolFork
            | ErrorCode::MalformedObject
            | ErrorCode::EpochRejected
            | ErrorCode::NonceTupleReused
    ) {
        let named: RejectedWire = details(response)?;
        let sent = commands.get(named.index).ok_or_else(|| bad(response))?;
        if named.command_id.is_some_and(|id| id != sent.id)
            || (named.command_id.is_none() && error.code != ErrorCode::MalformedObject)
            || named.accepted_seq == Some(0)
            || named.accepted_seq.is_some() != (error.code == ErrorCode::ProtocolFork)
        {
            return Err(bad(response));
        }
        error.envelope = Some(RejectedEnvelope {
            index: named.index,
            command_id: named.command_id,
            accepted_seq: named.accepted_seq,
        });
    }
    Ok(ClientError::Service(error))
}

fn missing_artifacts(
    response: &Answer,
    sent: &SentCommand<'_>,
    missing: MissingWire,
) -> Result<MissingArtifacts, ClientError> {
    if missing.key_epoch != sent.key_epoch || missing.missing.is_empty() {
        return Err(bad(response));
    }
    // The server can select a subset, but cannot add upload targets or repeat one.
    let mut seen = std::collections::BTreeSet::new();
    for id in &missing.missing {
        if sent.manifest.binary_search(id).is_err() || !seen.insert(*id) {
            return Err(bad(response));
        }
    }
    Ok(MissingArtifacts {
        key_epoch: missing.key_epoch,
        ids: missing.missing,
    })
}

fn head_mismatch(
    response: &Answer,
    base_seq: u64,
    commands: &[SentCommand<'_>],
) -> Result<ClientError, ClientError> {
    let wire: MismatchWire = details(response)?;
    if wire.voids || wire.accepted.iter().any(|accepted| accepted.void_claims) {
        return Err(ClientError::UnsupportedVoids);
    }
    let tail_gone = base_seq < wire.floor_seq;
    let consistent = if wire.snapshot_required {
        tail_gone && wire.entries.is_empty() && !wire.has_more
    } else {
        !tail_gone && continues(base_seq, wire.head_seq, wire.has_more, &wire.entries)
    };
    let mut submitted: BTreeSet<_> = commands.iter().map(|sent| sent.id).collect();
    let mut positions = Positions::default();
    let held = wire.accepted.iter().all(|accepted| {
        submitted.remove(&accepted.command_id)
            && positions.record(accepted.command_id, accepted.seq)
            && accepted.seq > base_seq
            && accepted.seq <= wire.head_seq
    });
    if !consistent
        || !held
        || submitted.is_empty()
        || wire.head_seq <= base_seq
        || wire.floor_seq > wire.head_seq
        || !visible_acceptances(&wire, commands, &positions)
    {
        return Err(bad(response));
    }
    Ok(ClientError::HeadMismatch(Box::new(HeadMismatch {
        head_seq: wire.head_seq,
        floor_seq: wire.floor_seq,
        accepted: wire
            .accepted
            .into_iter()
            .map(|accepted| PushResult {
                command_id: accepted.command_id,
                seq: accepted.seq,
                result_ref: accepted.result_ref,
                duplicate: true,
            })
            .collect(),
        entries: wire.entries,
        has_more: wire.has_more,
        snapshot_required: wire.snapshot_required,
    })))
}

// Match both directions on the visible page. An acceptance outside the page
// still needs a later pull; this is not proof of durable storage.
fn visible_acceptances(
    wire: &MismatchWire,
    commands: &[SentCommand<'_>],
    positions: &Positions,
) -> bool {
    let sent: BTreeMap<_, _> = commands.iter().map(|c| (c.container, c)).collect();
    wire.entries.iter().all(|entry| {
        let LogEntry::Envelope {
            seq,
            container,
            artifact_manifest,
        } = entry
        else {
            return true;
        };
        match sent.get(container.as_slice()) {
            Some(command) => {
                positions.commands.get(&command.id) == Some(seq)
                    && command.manifest == artifact_manifest.as_slice()
            }
            None => !positions.occupied.contains(seq),
        }
    })
}

#[cfg(test)]
mod read_limit_tests {
    use super::*;
    use std::io::Cursor;

    struct Reply<'a> {
        status: u16,
        bytes: &'a [u8],
    }

    impl Transport for Reply<'_> {
        fn send(&self, _request: &Request<'_>) -> Result<Response<'_>, TransportError> {
            Ok(Response {
                status: self.status,
                retry_after: Some(17),
                body: Box::new(Cursor::new(self.bytes)),
            })
        }
    }

    fn observe_pull(status: u16, bytes: &[u8]) -> (Result<PullPage, ClientError>, usize) {
        PARSE_ATTEMPTS.set(0);
        let result = SyncClient::new(Reply { status, bytes }).pull(
            &Credential::new("synthetic".to_owned()),
            &[0x11; 16],
            41,
        );
        (result, PARSE_ATTEMPTS.replace(0))
    }

    #[test]
    fn n1_neither_read_limit_enters_the_decoder() {
        let good = br#"{"head_seq":"41","floor_seq":"0","has_more":false,"entries":[]}"#;
        let (result, attempts) = observe_pull(200, good);
        assert!(result.is_ok());
        assert_eq!(attempts, 1);

        // A valid JSON page except for the excess envelope symbol. Offer the suffix too.
        let mut excess = br#"{"head_seq":"42","floor_seq":"0","has_more":false,"entries":[{"type":"envelope","seq":"42","envelope":""#.to_vec();
        const L: usize = 22_720_218;
        excess.resize(excess.len() + L + 1, b'A');
        excess.extend_from_slice(br#"","artifact_manifest":[]}]}"#);
        let (result, attempts) = observe_pull(200, &excess);
        assert!(matches!(
            result,
            Err(ClientError::BadResponse {
                status: 200,
                retry_after: Some(17)
            })
        ));
        assert_eq!(attempts, 0);

        let (result, attempts) =
            observe_pull(410, &vec![b' '; DEFAULT_RESPONSE_BYTES as usize + 1]);
        assert!(matches!(result, Err(ClientError::ResponseTooLarge)));
        assert_eq!(attempts, 0);
    }
}
