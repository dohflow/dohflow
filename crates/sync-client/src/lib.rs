//! The DohFlow Sync service wire client (personal-cfo-elciw),
//! `docs/architecture/sync-service-protocol.md`.
//!
//! Slice 1 is `getInfo`, `getStatus`, `pushEnvelopes`, `pullEnvelopes` and `ack`.
//!
//! WHAT IT IS NOT. It names no host and opens no connection: the host supplies a [`Transport`] that
//! owns the base URL and TLS. It never sleeps, spawns or retries, keeps no state, and does not
//! authenticate or decrypt what it returns; that is the receiver's work.
//!
//! RULES THE TESTS ENFORCE.
//! - A credential travels only in [`Request::bearer`].
//! - No error or Debug string carries a credential, a path or a server's message.
//! - An answer outside the protocol is [`ClientError::BadResponse`], never a guess. Unknown response
//!   members are ignored, except `voids` and `void_claims`, which this slice cannot process.
//! - The same call builds the same bytes, so a resend after a lost answer is byte for byte.

mod body;
mod client;
mod error;
mod object_transport;
mod setup;
mod transport;
mod wire;

pub use client::{OutboundEnvelope, SyncClient, MAX_ENVELOPE_CONTAINER_BYTES, MAX_MANIFEST_IDS};
pub use error::{
    ClientError, ErrorCode, InvalidRequest, MissingArtifacts, RejectedEnvelope, ServiceError,
};
pub use object_transport::{ObjectMethod, ObjectRequest, ObjectResponse, ObjectTransport};
pub use setup::{
    AccountCredential, ArtifactStatus, Caller, Chain, ChainEpoch, ChainMembership,
    ClaimedCredential, InstalledEpoch, LatestSnapshot, PublishedSnapshot, PutArtifact,
    StagedClosure, StagedSnapshot, STATUS_RESPONSE_BYTES,
};
pub use transport::{
    Credential, Method, Request, Response, Transport, TransportError, DEFAULT_RESPONSE_BYTES,
    PAGE_RESPONSE_BYTES,
};
pub use wire::{
    Device, HeadMismatch, Info, Limits, LogEntry, PullPage, PushAccepted, PushResult, SnapshotRef,
    Usage, VaultStatus,
};
