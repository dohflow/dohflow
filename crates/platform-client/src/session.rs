//! The session in the Keychain (personal-cfo-2bxkg.6, the 2026-11-03 bridge contract's Keychain
//! rules): one session per install under a fixed key, never an in-memory fallback.
//!
//! RULES (each has a test):
//! - ONE item, under [`SESSION_SERVICE`] and [`SESSION_ACCOUNT`], with the device-only class
//!   ([`AccessPolicy::DeviceOnly`]): it never syncs, never restores to another device.
//! - A session that cannot be stored is NOT kept in memory: the sign-in fails, and the session the
//!   service just issued is signed out at once (`POST /v1/auth/sign-out` with that token) so no
//!   live credential is left that this app cannot find again. When that sign-out call fails too,
//!   the failure carries a [`PendingRevoke`]: the app retries it while the process lives (bridge
//!   contract section 6(b)), in memory only. The handle is never stored, never cloned, never
//!   printed, and its token is zeroed when it drops.
//! - At launch only a clean `NotFound` means signed out. An unavailable store, a platform error, a
//!   cancelled prompt or an item that does not read as a session is [`Loaded::Unknown`]: never
//!   "signed out", so a locked Keychain is not mistaken for a sign-out.
//! - An unsigned or development build (no keychain entitlement) is refused BEFORE a link is begun:
//!   [`SessionStore::ready_for_sign_in`].
//! - Sign-out order is fixed: the service call, then the local delete whatever the call returned,
//!   then the in-memory session is dropped (its bytes zeroed). An offline sign-out still signs out
//!   locally.
//! - Nothing here logs, and no error, `Debug` or report carries a token: problems are a fixed
//!   vocabulary ([`StorageProblem`]) and a platform status number.

use platform_traits::{
    AccessPolicy, AuthPrompt, SecretError, SecretKey, SecretStore, SecretValue, UnavailableReason,
};

use crate::client::{CallError, PlatformClient};
use crate::secret::Secret;
use crate::transport::Transport;
use crate::wire::Collected;

/// The Keychain service of the one session item (the store requires the `app.dohflow.` prefix).
pub const SESSION_SERVICE: &str = "app.dohflow.account";
/// The Keychain account of the one session item.
pub const SESSION_ACCOUNT: &str = "session";

/// Why the store could not be used, as a fixed vocabulary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum StorageProblem {
    /// The Keychain cannot be used here: a build without the keychain entitlement, no passcode,
    /// a locked store (the reason is the store's own fixed word).
    Unavailable(UnavailableReason),
    /// The platform failed with this numeric status (an `OSStatus` on Apple platforms).
    Platform { code: i64 },
    /// The platform asked the person to authenticate and it did not happen.
    Authentication,
    /// The stored item is not a session this app wrote (not UTF-8, or empty).
    Unreadable,
    /// The store refused the request (an invalid key or an empty or oversized value).
    Refused,
}

impl From<&SecretError> for StorageProblem {
    fn from(error: &SecretError) -> Self {
        match error {
            SecretError::Unavailable(reason) => Self::Unavailable(*reason),
            SecretError::Platform { code } => Self::Platform { code: *code },
            SecretError::AuthCancelled
            | SecretError::AuthFailed
            | SecretError::BiometryNotEnrolled
            | SecretError::BiometryLockedOut => Self::Authentication,
            _ => Self::Refused,
        }
    }
}

/// What the Keychain holds at launch.
#[derive(Debug)]
pub enum Loaded {
    /// There is no session item: signed out.
    SignedOut,
    /// A session was found. Whether the service still honors it is the account read's answer.
    Session(Secret),
    /// The Keychain did not answer cleanly. NOT signed out: the app shows the unknown state.
    Unknown(StorageProblem),
}

/// A signed-in session held in memory for the calls that need it. Its `Debug` prints nothing.
pub struct ActiveSession {
    token: Secret,
    account_id: String,
}

impl ActiveSession {
    /// A session found in the Keychain at launch, whose account id is not yet known.
    #[must_use]
    pub fn from_stored(token: Secret) -> Self {
        Self {
            token,
            account_id: String::new(),
        }
    }

    #[must_use]
    pub fn token(&self) -> &Secret {
        &self.token
    }

    /// The account the service issued the session for. Empty for a session found in the Keychain at
    /// launch, where only the token is known until the account read answers.
    #[must_use]
    pub fn account_id(&self) -> &str {
        &self.account_id
    }
}

impl std::fmt::Debug for ActiveSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ActiveSession { .. }")
    }
}

/// A session the service issued that this app could not keep and whose sign-out call has not yet
/// landed. It holds the one token, in memory only, so the caller can retry the revoke while the
/// process lives (bridge contract section 6(b)); when the process ends the session simply expires.
///
/// It has no `Clone`, no `Serialize` and no way to read the token back out, its `Debug` prints
/// nothing, and the token is zeroed when it drops. [`PendingRevoke::retry`] consumes it on success.
#[must_use = "dropping this forgets a live session that was never revoked"]
pub struct PendingRevoke {
    token: Secret,
}

impl PendingRevoke {
    /// Sends the sign-out again (`POST /v1/auth/sign-out`, this token as the Bearer, no body).
    ///
    /// A 401 is a success here: the service no longer honors this token, so there is nothing left
    /// to revoke and a retry loop must not run forever on it.
    ///
    /// # Errors
    /// Gives the handle back when the call fails again (offline, a server error), so the caller
    /// can keep it and try later. On success, or on a 401, the handle is consumed and its token
    /// zeroed.
    pub fn retry<T: Transport>(self, client: &PlatformClient<T>) -> Result<(), Self> {
        match client.sign_out(&self.token) {
            Ok(()) | Err(CallError::Unauthorized) => Ok(()),
            Err(_) => Err(self),
        }
    }
}

impl std::fmt::Debug for PendingRevoke {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PendingRevoke { .. }")
    }
}

/// A sign-in that finished at the service but could not be kept. Nothing was stored and no session
/// is held in memory; at most a [`PendingRevoke`] for the sign-out that did not land.
#[derive(Debug, thiserror::Error)]
#[error("the session could not be stored")]
pub struct StorageFailure {
    pub problem: StorageProblem,
    /// `None` when the service confirmed it signed the just-issued session out. `Some` when the
    /// sign-out call itself failed (offline, a server error): retry it while the process lives;
    /// otherwise the session lives until it expires.
    pub pending_revoke: Option<PendingRevoke>,
}

impl StorageFailure {
    /// Whether the service confirmed it signed the just-issued session out.
    #[must_use]
    pub fn server_revoked(&self) -> bool {
        self.pending_revoke.is_none()
    }
}

/// What the service said to a sign-out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerSignOut {
    /// 204: the session is revoked.
    Revoked,
    /// The call failed (offline, a server error, a 401 for a session already dead).
    NotRevoked,
    /// There was no token to send (nothing in memory and nothing readable in the Keychain).
    NoToken,
}

/// The result of [`SessionStore::sign_out`]. Both halves always ran; the person is signed out
/// locally either way unless `local_deleted` is `false`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SignOutReport {
    pub server: ServerSignOut,
    /// Whether the Keychain item is gone. `false` means the delete failed: at the next launch the
    /// app finds a token the service has revoked and the account read answers 401.
    pub local_deleted: bool,
}

/// The one session item in a [`SecretStore`].
pub struct SessionStore<S: SecretStore> {
    store: S,
    key: SecretKey,
}

impl<S: SecretStore> SessionStore<S> {
    #[must_use]
    pub fn new(store: S) -> Self {
        // The constants are valid by construction; a store that disagrees is a programming error
        // caught by the first test, not a runtime condition.
        let key = SecretKey::new(SESSION_SERVICE, SESSION_ACCOUNT)
            .expect("the session key constants are valid");
        Self { store, key }
    }

    fn prompt() -> AuthPrompt {
        AuthPrompt::new("DohFlow account sign-in").expect("the prompt text is valid")
    }

    fn read(&self) -> Result<Option<Secret>, StorageProblem> {
        match self.store.load_secret(&self.key, &Self::prompt()) {
            Ok(value) => String::from_utf8(value.expose().to_vec())
                .ok()
                .filter(|token| !token.is_empty())
                .map(|token| Some(Secret::new(token)))
                .ok_or(StorageProblem::Unreadable),
            Err(SecretError::NotFound) => Ok(None),
            Err(other) => Err(StorageProblem::from(&other)),
        }
    }

    /// At launch: what the Keychain holds. Only a clean `NotFound` is signed out.
    #[must_use]
    pub fn load(&self) -> Loaded {
        match self.read() {
            Ok(None) => Loaded::SignedOut,
            Ok(Some(token)) => Loaded::Session(token),
            Err(problem) => Loaded::Unknown(problem),
        }
    }

    /// Whether a session could be kept right now. Asked BEFORE a link is begun, so an unsigned or
    /// development build refuses sign-in up front instead of burning a link and signing the new
    /// session straight back out.
    ///
    /// # Errors
    /// The [`StorageProblem`] when the Keychain cannot be used.
    pub fn ready_for_sign_in(&self) -> Result<(), StorageProblem> {
        // A probe read: an empty store (`NotFound`) and a stored session both prove it is usable.
        match self.read() {
            Ok(_) | Err(StorageProblem::Unreadable) => Ok(()),
            Err(problem) => Err(problem),
        }
    }

    /// Stores the session, replacing any earlier one (one session per install).
    ///
    /// # Errors
    /// The [`StorageProblem`] when the store cannot keep it.
    pub fn save(&self, token: &Secret) -> Result<(), StorageProblem> {
        let value =
            SecretValue::new(token.expose().as_bytes()).map_err(|e| StorageProblem::from(&e))?;
        self.store
            .store_secret(&self.key, &value, AccessPolicy::DeviceOnly)
            .map_err(|e| StorageProblem::from(&e))
    }

    /// Finishes a sign-in: the session is stored FIRST and only then held in memory. When it cannot
    /// be stored it is not kept: the service is told to sign it out at once, and when that call
    /// fails too the failure carries the [`PendingRevoke`] to retry.
    ///
    /// Storing replaces any earlier session in the Keychain without telling the service, so the
    /// CALLER signs out first ([`SessionStore::sign_out`]) when a session already exists; otherwise
    /// the replaced session stays live at the service until it expires.
    ///
    /// # Errors
    /// [`StorageFailure`] when the Keychain would not keep the session.
    pub fn finish_sign_in<T: Transport>(
        &self,
        client: &PlatformClient<T>,
        collected: Collected,
    ) -> Result<ActiveSession, StorageFailure> {
        let Collected {
            account_id,
            session,
            ..
        } = collected;
        match self.save(&session) {
            Ok(()) => Ok(ActiveSession {
                token: session,
                account_id,
            }),
            Err(problem) => {
                let pending_revoke = match client.sign_out(&session) {
                    Ok(()) => None,
                    Err(_) => Some(PendingRevoke { token: session }),
                };
                Err(StorageFailure {
                    problem,
                    pending_revoke,
                })
            }
        }
    }

    /// Signs out, in this order: the service call (when a token is known), the Keychain delete
    /// whatever that call returned, then the in-memory session is dropped. With no `session` in
    /// memory the token is read from the Keychain.
    pub fn sign_out<T: Transport>(
        &self,
        client: &PlatformClient<T>,
        session: Option<ActiveSession>,
    ) -> SignOutReport {
        let token = match &session {
            Some(active) => Some(Secret::new(active.token().expose().to_owned())),
            None => self.read().ok().flatten(),
        };
        let server = match &token {
            Some(token) => {
                if client.sign_out(token).is_ok() {
                    ServerSignOut::Revoked
                } else {
                    ServerSignOut::NotRevoked
                }
            }
            None => ServerSignOut::NoToken,
        };
        let local_deleted = self.store.delete_secret(&self.key).is_ok();
        drop(token);
        drop(session);
        SignOutReport {
            server,
            local_deleted,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pending handle's token is a `Secret`, which zeroes its bytes on drop. Retyping the field
    /// (to a plain `String`, say) stops this compiling.
    #[test]
    fn the_pending_handle_holds_its_token_as_a_zeroizing_secret() {
        fn token_of(pending: &PendingRevoke) -> &Secret {
            &pending.token
        }
        let pending = PendingRevoke {
            token: Secret::new("tok".to_owned()),
        };
        assert_eq!(token_of(&pending).expose(), "tok");
    }
}
