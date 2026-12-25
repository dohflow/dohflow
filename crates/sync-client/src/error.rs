//! What a call can come back with, other than success.

use crate::wire::{HeadMismatch, SnapshotRef};

macro_rules! error_codes {
    ($($code:ident => $status:literal,)*) => {
        /// The registry of section 8.1.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum ErrorCode {
            $($code,)*
        }

        impl ErrorCode {
            pub const ALL: &'static [Self] = &[$(Self::$code,)*];

            #[must_use]
            pub fn from_name(name: &str) -> Option<Self> {
                match name {
                    $(stringify!($code) => Some(Self::$code),)*
                    _ => None,
                }
            }

            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$code => stringify!($code),)*
                }
            }

            /// The HTTP status the registry gives this code.
            #[must_use]
            pub const fn status(self) -> u16 {
                match self {
                    $(Self::$code => $status,)*
                }
            }
        }
    };
}

error_codes! {
    MalformedRequest => 400,
    MalformedObject => 400,
    UnsupportedProtocol => 400,
    UnsupportedSuite => 400,
    ClaimProofInvalid => 400,
    MembershipChainInvalid => 400,
    EpochRecordInvalid => 400,
    EpochRecordMissing => 400,
    CutoverHeadNotRevoke => 400,
    GrantHeadNotAdd => 400,
    KeyCommitmentMismatch => 400,
    VoidSignatureInvalid => 400,
    Unauthorized => 401,
    Forbidden => 403,
    DeviceRevoked => 403,
    VoidSignerNotAuthorized => 403,
    WritesSuspended => 403,
    QuotaExceeded => 403,
    VaultNotFound => 404,
    DeviceNotFound => 404,
    SnapshotNotFound => 404,
    ArtifactNotFound => 404,
    UploadNotFound => 404,
    VaultExists => 409,
    HeadMismatch => 409,
    StaleMembershipHead => 409,
    BadEpochSequence => 409,
    EpochRejected => 409,
    ProtocolFork => 409,
    NonceTupleReused => 409,
    ObjectConflict => 409,
    ArtifactMissing => 409,
    ArtifactBindingMismatch => 409,
    AckBeyondHead => 409,
    VoidTargetMismatch => 409,
    PartOutOfSequence => 409,
    UploadIncomplete => 409,
    ReplicaHalted => 409,
    TailTruncated => 410,
    PayloadTooLarge => 413,
    SnapshotTooLarge => 413,
    RateLimited => 429,
    InternalError => 500,
    ServiceUnavailable => 503,
}

/// The envelope a rejected push names (4.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RejectedEnvelope {
    /// Zero-based position in the request.
    pub index: usize,
    pub command_id: Option<[u8; 16]>,
    /// For `ProtocolFork`, the accepted envelope it conflicts with.
    pub accepted_seq: Option<u64>,
}

/// The artifacts to upload before the same push is sent again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingArtifacts {
    pub key_epoch: u64,
    pub ids: Vec<[u8; 32]>,
}

/// A refusal with a registered code. The server's message is dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceError {
    pub code: ErrorCode,
    pub retry_after: Option<u64>,
    /// Set for a rejected push that named an envelope; always for `ProtocolFork`.
    pub envelope: Option<RejectedEnvelope>,
    /// Set for a push refused with `ArtifactMissing`.
    pub missing: Option<MissingArtifacts>,
}

/// Why this client refused to send a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidRequest {
    #[error("a push needs at least one envelope")]
    NoEnvelopes,
    #[error("an envelope is over the protocol maximum")]
    EnvelopeTooLarge,
    #[error("an envelope is not a well-formed command envelope of this vault")]
    Envelope,
    #[error("an envelope was built on another base sequence")]
    BaseSeqMismatch,
    #[error("an artifact manifest is too long or not strictly ascending")]
    Manifest,
    #[error("an artifact manifest is not the one its envelope's header commits to")]
    ManifestMismatch,
    #[error("two envelopes share a command id or an idempotency key tag")]
    DuplicateIdentity,
    #[error("invalid signed record")]
    Record,
    #[error("this epoch reason is not supported")]
    ReasonOutOfSlice,
    #[error("the records and snapshot do not fit this install")]
    InstallShape,
    #[error("this operation does not accept this credential kind")]
    CredentialKind,
    #[error("the container is not the requested snapshot")]
    Snapshot,
    #[error("the snapshot exceeds the protocol maximum")]
    SnapshotTooLarge,
    #[error("the snapshot requires upload in parts")]
    NeedsUploadInParts,
    #[error("invalid snapshot closure")]
    Closure,
    #[error("the key epoch must be positive")]
    KeyEpoch,
    #[error("too many artifact ids")]
    TooManyIds,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ClientError {
    /// Nothing was sent.
    #[error("request not sent: {0}")]
    InvalidRequest(InvalidRequest),
    /// The outcome is unknown. Send the same bytes again.
    #[error("no answer: the outcome is unknown")]
    LostAnswer,
    /// The answer is over this client's cap; the same request will meet it again.
    #[error("the response is too large")]
    ResponseTooLarge,
    /// The answer is outside the protocol, including a code this client does not know.
    #[error("unexpected response with status {status}")]
    BadResponse {
        status: u16,
        retry_after: Option<u64>,
    },
    /// The answer carries `voids` or `void_claims` (4.11), which this slice cannot process.
    #[error("the response carries void records, which this client does not support")]
    UnsupportedVoids,
    /// A stale push. Rebase on what it carries, or on the latest snapshot.
    #[error("the log head moved")]
    HeadMismatch(Box<HeadMismatch>),
    /// The pulled range is gone. Start again from this snapshot.
    #[error("the log tail was truncated")]
    TailTruncated(SnapshotRef),
    #[error("the server refused the request: {}", .0.code.name())]
    Service(ServiceError),
    #[error("the requested snapshot closure is missing artifacts")]
    MissingArtifacts {
        key_epoch: Option<u64>,
        missing: Vec<[u8; 32]>,
    },
    #[error("the log head moved")]
    StaleHead,
    #[error("the replica is halted")]
    ReplicaHalted { stopped_at: u64 },
    #[error("the snapshot exceeds the server's single-request limit")]
    SingleRequestLimit { max_bytes: u64 },
}

impl ClientError {
    /// How long the server asked the caller to wait, in seconds.
    #[must_use]
    pub fn retry_after(&self) -> Option<u64> {
        match self {
            Self::BadResponse { retry_after, .. } => *retry_after,
            Self::Service(error) => error.retry_after,
            _ => None,
        }
    }

    /// Whether the same request may simply be sent again later (2.5, 2.6). An answer this client
    /// cannot read is judged by its status class, so only a 5xx: the 429 exception is for a
    /// recognized `RateLimited`.
    #[must_use]
    pub fn retry_unchanged(&self) -> bool {
        match self {
            Self::LostAnswer => true,
            Self::BadResponse { status, .. } => (500..600).contains(status),
            Self::Service(error) => matches!(
                error.code,
                ErrorCode::RateLimited | ErrorCode::InternalError | ErrorCode::ServiceUnavailable
            ),
            _ => false,
        }
    }
}
