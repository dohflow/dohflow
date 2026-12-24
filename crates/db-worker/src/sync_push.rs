//! Client push of the unpushed outbox (ADR 0074 decision 2; `sync-service-protocol.md` 4.6, 4.7
//! and 5; `vault-format.md` C.4 and C.10).
//!
//! **The interface only.** [`push_pending`] is not implemented: it answers
//! [`PushError::Unavailable`] and reads, writes, reserves and sends nothing.

use platform_traits::RollbackWitness;
use sync_core::membership::VerifiedState;
use sync_core::producer::UploadApproved;
use thiserror::Error;
use uuid::Uuid;
use vault_crypto::sync::TagSecret;
use vault_crypto::sync_envelope::EpochKey;
use vault_crypto::sync_keys::DeviceKeys;

use crate::DbWorker;

/// The service's answer for one accepted envelope (protocol 4.6). It is a claim, not a
/// confirmation: only the pulled log settles an outbox entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accepted {
    /// The log position the service says it holds the envelope at.
    pub seq: u64,
    /// The service's result reference, which the protocol allows to be absent.
    pub result_ref: Option<Vec<u8>>,
}

/// One envelope as pulled from the log, not yet opened or checked (protocol 4.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PulledEntry {
    /// The log position it was pulled at.
    pub seq: u64,
    /// The sealed container.
    pub envelope: Vec<u8>,
}

/// Why a call to the log gave no usable answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum LogError {
    /// No answer arrived. The service may or may not have accepted the request.
    #[error("no answer from the Sync service")]
    ResponseLost,
    /// The push was stale: the client pulls and rebases before sending again.
    #[error("the log head is {head_seq}")]
    HeadMismatch {
        /// The head the service holds.
        head_seq: u64,
    },
    /// An identity is already bound to a different envelope (C.10).
    #[error("the service holds a different envelope under this identity")]
    ProtocolFork,
}

/// The two log calls a push needs. A push takes only an [`UploadApproved`], so what is sent is
/// what was verified.
pub trait LogService {
    /// Send one envelope sealed on `base_seq`.
    ///
    /// # Errors
    /// [`LogError`].
    fn push(&mut self, base_seq: u64, approved: &UploadApproved) -> Result<Accepted, LogError>;

    /// The envelopes after `after_seq`, in log order.
    ///
    /// # Errors
    /// [`LogError`].
    fn pull(&mut self, after_seq: u64) -> Result<Vec<PulledEntry>, LogError>;
}

/// This device's sealing identity and the key material it verified for itself. It carries no
/// counter: one is only ever obtained by reserving it in the vault's register.
pub struct PushDevice<'a> {
    /// The enrolled Sync device id, which the envelope header and metadata both name.
    pub device_id: [u8; 16],
    /// The device's signing and sealing keys.
    pub keys: &'a DeviceKeys,
    /// The key of the epoch in force.
    pub epoch_key: &'a EpochKey,
    /// The vault's tag secret.
    pub tag_secret: &'a TagSecret,
    /// The verified membership chain.
    pub chain: &'a VerifiedState,
}

impl core::fmt::Debug for PushDevice<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PushDevice").finish_non_exhaustive()
    }
}

/// An outbox entry that was found in the pulled log and then removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Confirmed {
    /// The command.
    pub command_id: Uuid,
    /// The position it was pulled at.
    pub seq: u64,
}

/// Why nothing was confirmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum PushError {
    /// Push is not implemented. Nothing was read, written, reserved or sent.
    #[error("Sync push is not available")]
    Unavailable,
    /// The log call failed. The outbox entry is kept.
    #[error(transparent)]
    Log(#[from] LogError),
    /// The pulled log has no envelope at the position the service gave for this command. The
    /// outbox entry is kept.
    #[error("the log has no envelope at position {seq}, where the service said it accepted one")]
    LostWrite {
        /// The command.
        command_id: Uuid,
        /// The position the service gave.
        seq: u64,
    },
    /// The pulled log holds a different envelope at that position. The outbox entry is kept.
    #[error("the log holds a different envelope at position {seq}")]
    Fork {
        /// The command.
        command_id: Uuid,
        /// The position the service gave.
        seq: u64,
    },
}

/// Push the unpushed commands of `worker`'s vault and remove each one the pulled log confirms.
///
/// The contract an implementation has to meet: reserve the counter in the vault's register
/// (guarded by `witness`), and commit the entry as `Approved` with the exact bytes, before the
/// first send; retry those bytes without a second reservation; commit the entry as `Bound` with
/// the position once the service gives one; and remove it only after the envelope pulled at that
/// position matches the saved digest, tag and metadata commitment. A missing envelope there is
/// [`PushError::LostWrite`] and a different one [`PushError::Fork`].
///
/// # Errors
/// [`PushError::Unavailable`], always.
pub fn push_pending<L: LogService, W: RollbackWitness>(
    _worker: &DbWorker,
    _log: &mut L,
    _device: &PushDevice<'_>,
    _witness: &W,
) -> Result<Vec<Confirmed>, PushError> {
    Err(PushError::Unavailable)
}
