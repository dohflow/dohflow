//! Build a same-key Sync grant for one new device (vault-format.md C.6, reason 3).
//!
//! The caller authenticates the request, supplies a current verified chain, and controls any
//! publication. This module does not pair devices, persist keys or install records.

use sync_core::keys::{ed25519_public_key_acceptable, x25519_public_key_acceptable};
use sync_core::membership::{Action, MembershipBody, Reason, VerifiedState, KEM_ID, SUITE_ID};

use crate::sync::TagSecret;
use crate::sync_envelope::EpochKey;
use crate::sync_keys::{tag_key_commitment, DeviceKeys, DevicePublic};
use crate::sync_records::{
    accept_records, record_id, seal_epoch_record, sign_membership, AcceptError, BuildError,
    RecipientKeys, SealSpec,
};

/// The new device's id and public keys. The fingerprint is derived, never supplied by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GrantRequest {
    /// The new device's id.
    pub device_id: [u8; 16],
    /// The new device's Ed25519 public key.
    pub ed25519_pk: [u8; 32],
    /// The new device's X25519 public key.
    pub kem_public_key: [u8; 32],
}

/// The two signed records to install together. Only the new device is a grant recipient.
#[derive(PartialEq, Eq)]
pub struct GrantRecords {
    /// The signed `add` membership record.
    pub add: Vec<u8>,
    /// The id of `add`; paired with the vault id, this can anchor the joiner's first chain walk.
    pub add_id: [u8; 32],
    /// The signed reason-3 epoch record sealing the unchanged key set.
    pub epoch: Vec<u8>,
}

impl core::fmt::Debug for GrantRecords {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("GrantRecords").finish_non_exhaustive()
    }
}

/// Why no grant was returned. No variant carries secret material.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum GrantError {
    /// The chain has no membership or epoch head to extend.
    #[error("the verified chain has no membership or epoch head")]
    MissingHead,
    /// The adder is not currently authorized.
    #[error("the adder is not authorized at the verified head")]
    AdderNotAuthorized,
    /// The epoch key is not the key in force for this vault at the verified head.
    #[error("the epoch key does not match the key in force")]
    EpochKeyMismatch,
    /// The tag secret does not match the chain's commitment.
    #[error("the tag secret does not match the verified chain")]
    TagSecretMismatch,
    /// A requested public key is not acceptable.
    #[error("a requested device public key is not acceptable")]
    UnacceptableDeviceKey,
    /// Signing or sealing the records failed.
    #[error("could not build the grant: {0}")]
    Build(#[from] BuildError),
    /// The chain or record acceptance refused the result.
    #[error("the adder did not accept the grant: {0}")]
    NotAccepted(#[from] AcceptError),
}

// Unlike X25519 decoding, the request seam accepts only a canonical encoding. The chain
// fingerprints the supplied bytes, not their decoded u-coordinate (RFC 7748 §5).
fn canonical_x25519(bytes: &[u8; 32]) -> bool {
    const FIELD_PRIME_LE: [u8; 32] = [
        0xed, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0x7f,
    ];
    bytes.iter().rev().lt(FIELD_PRIME_LE.iter().rev())
}

/// Sign an `add` after the verified membership head and seal the current key set to that one
/// device. The epoch record names both the new `add` and the latest epoch record. The adder's
/// normal acceptance path must accept the pair before it is returned; the adder gets no new keys.
///
/// # Errors
/// [`GrantError`] if the state, keys or request are unsuitable, or record building or acceptance
/// fails. No records are returned on error.
pub fn create_grant(
    state: &VerifiedState,
    adder: &DeviceKeys,
    epoch_key: &EpochKey,
    tag_secret: &TagSecret,
    request: &GrantRequest,
    issued_at: i64,
) -> Result<GrantRecords, GrantError> {
    let head = state.head_id().ok_or(GrantError::MissingHead)?;
    let epoch_head = state.epoch_head_id().ok_or(GrantError::MissingHead)?;
    let version = state.head_version();
    let signer_fingerprint = adder.public().fingerprint;
    if state
        .authorized_member_by_fingerprint_at_version(&signer_fingerprint, version)
        .is_none()
    {
        return Err(GrantError::AdderNotAuthorized);
    }
    let epoch = state.key_epoch();
    if epoch_key.vault_id() != state.vault_id()
        || epoch_key.key_epoch() != epoch
        || state.epoch_key_commitment(epoch) != Some(epoch_key.commitment())
    {
        return Err(GrantError::EpochKeyMismatch);
    }
    if state.tag_key_commitment() != Some(tag_key_commitment(tag_secret.secret())) {
        return Err(GrantError::TagSecretMismatch);
    }
    if !ed25519_public_key_acceptable(&request.ed25519_pk)
        || !canonical_x25519(&request.kem_public_key)
        || !x25519_public_key_acceptable(&request.kem_public_key)
    {
        return Err(GrantError::UnacceptableDeviceKey);
    }

    let body = MembershipBody {
        suite_id: SUITE_ID,
        kem_id: KEM_ID,
        vault_id: *state.vault_id(),
        version: version + 1,
        prev_id: Some(head),
        action: Action::Add,
        signer_fingerprint,
        device_id: request.device_id,
        ed25519_pk: request.ed25519_pk,
        kem_public_key: request.kem_public_key,
        issued_at,
    };
    let add = sign_membership(adder, &body)?;
    let add_id = record_id(&add).ok_or(BuildError::Unencodable)?;
    let epoch = seal_epoch_record(&SealSpec {
        reason: Reason::Grant,
        membership_head: add_id,
        prev_epoch_id: Some(epoch_head),
        sealer: adder,
        epoch_key,
        tag_secret,
        recipients: &[RecipientKeys {
            device_id: request.device_id,
            public: DevicePublic {
                ed25519_pk: request.ed25519_pk,
                kem_public_key: request.kem_public_key,
                fingerprint: body.fingerprint(),
            },
        }],
    })?;
    accept_records(state, &[&add], &[&epoch], adder)?;
    Ok(GrantRecords { add, add_id, epoch })
}
