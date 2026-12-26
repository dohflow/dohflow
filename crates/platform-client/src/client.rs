//! The calls. This is the single place that builds a request to the account service, so every
//! rule about what may leave the app is checked here: the pinned host, no query, the session
//! token only in `Authorization`, and bodies with exactly the route's fields.

use serde::de::DeserializeOwned;
use zeroize::Zeroizing;

use crate::endpoint::{PlatformHouseholdId, Route};
use crate::secret::Secret;
use crate::transport::{
    Method, Request, Response, Transport, TransportError, UreqTransport, MAX_RESPONSE_BYTES,
};
use crate::wire::{
    Account, AccountWire, Begin, DeviceList, Entitlement, ErrorEnvelope, HouseholdLink,
    PollOutcome, PollWire, WaitlistState, WaitlistWire,
};

/// Why a call did not give its answer. Nothing here carries a secret or a URL.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CallError {
    /// No answer: DNS, TLS, timeout or a refused connection. The offline state.
    #[error("the account service could not be reached")]
    Network,
    /// 401: the credential is dead.
    #[error("the session is not valid")]
    Unauthorized,
    /// 404: the thing is not there, or the caller is not a member of it. `code` is the
    /// service's own machine code (`NotFound`, or `VaultNotBound` on the device list when no
    /// Sync vault exists yet), kept so the two are not mistaken for each other.
    #[error("not found: {code}")]
    NotFound { code: String },
    /// 429, with the service's `Retry-After` when it sent one.
    #[error("rate limited")]
    RateLimited { retry_after_secs: Option<u64> },
    /// The service refused the request (a 4xx other than 401, 404 and 429). `code` is the
    /// service's own machine code, for example `LinkExpired`.
    #[error("refused ({status}): {code}")]
    Refused { status: u16, code: String },
    /// A 5xx. The unknown or server-error state: never a remembered answer.
    #[error("the account service failed ({status}): {code}")]
    Server { status: u16, code: String },
    /// The answer was not what the contract says (a wrong status, an unreadable body, a value
    /// outside a closed set). Treated like a server error, never guessed around.
    #[error("the answer did not match the contract")]
    BadResponse,
}

impl From<TransportError> for CallError {
    fn from(_: TransportError) -> Self {
        CallError::Network
    }
}

/// The service's machine code from an error body, or `Unknown`. Only `[A-Za-z0-9]{1,64}`
/// passes, so the message text, which could say anything, is never carried.
fn error_code(body: &[u8]) -> String {
    serde_json::from_slice::<ErrorEnvelope>(body)
        .ok()
        .map(|e| e.error.code)
        .filter(|c| !c.is_empty() && c.len() <= 64 && c.bytes().all(|b| b.is_ascii_alphanumeric()))
        .unwrap_or_else(|| "Unknown".to_owned())
}

/// Turns a response that was not the expected success into its error.
fn failure(response: &Response) -> CallError {
    match response.status {
        401 => CallError::Unauthorized,
        404 => CallError::NotFound {
            code: error_code(&response.body),
        },
        429 => CallError::RateLimited {
            retry_after_secs: response.retry_after_secs,
        },
        500..=599 => CallError::Server {
            status: response.status,
            code: error_code(&response.body),
        },
        status => CallError::Refused {
            status,
            code: error_code(&response.body),
        },
    }
}

fn parse<W: DeserializeOwned>(response: &Response) -> Result<W, CallError> {
    serde_json::from_slice(&response.body).map_err(|_| CallError::BadResponse)
}

/// The account-service client. `T` is the transport: [`UreqTransport`] in the app, a capturing
/// fake in tests.
pub struct PlatformClient<T: Transport> {
    transport: T,
}

impl PlatformClient<UreqTransport> {
    /// The client for the pinned host, over the real transport.
    #[must_use]
    pub fn new() -> Self {
        Self::with_transport(UreqTransport::new())
    }
}

impl Default for PlatformClient<UreqTransport> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Transport> PlatformClient<T> {
    #[must_use]
    pub fn with_transport(transport: T) -> Self {
        Self { transport }
    }

    fn call(
        &self,
        method: Method,
        route: Route<'_>,
        bearer: Option<&Secret>,
        json_body: Option<&[u8]>,
    ) -> Result<Response, CallError> {
        let url = route.url();
        Ok(self.transport.send(&Request {
            method,
            url: &url,
            bearer: bearer.map(Secret::expose),
            json_body,
            headers: &[],
            response_cap: |_| MAX_RESPONSE_BYTES,
        })?)
    }

    /// `POST /v1/auth/magic-link {email}`. The body is exactly `{"email": ...}`. The code in the
    /// answer is for the person to read in the app and is never sent anywhere.
    ///
    /// # Errors
    /// [`CallError`]; a 400 is `Refused`, a 429 `RateLimited`, a 502 or 503 `Server`.
    pub fn begin_sign_in(&self, email: &str) -> Result<Begin, CallError> {
        let body = Zeroizing::new(
            serde_json::to_vec(&serde_json::json!({ "email": email }))
                .map_err(|_| CallError::BadResponse)?,
        );
        let response = self.call(Method::Post, Route::MagicLink, None, Some(&body))?;
        if response.status == 202 {
            parse(&response)
        } else {
            Err(failure(&response))
        }
    }

    /// `POST /v1/auth/poll {poll_token}`. One call; the caller owns the cadence.
    ///
    /// # Errors
    /// [`CallError`]; a dead link is `Refused` with `LinkBurned`, `LinkUsed`, `LinkExpired` or
    /// `LinkInvalid`.
    pub fn poll_sign_in(&self, poll_token: &Secret) -> Result<PollOutcome, CallError> {
        let body = Zeroizing::new(
            serde_json::to_vec(&serde_json::json!({ "poll_token": poll_token.expose() }))
                .map_err(|_| CallError::BadResponse)?,
        );
        let response = self.call(Method::Post, Route::Poll, None, Some(&body))?;
        match response.status {
            202 | 200 => {
                let wire: PollWire = parse(&response)?;
                match (response.status, wire.status.as_str()) {
                    (202, "pending") => Ok(PollOutcome::Pending {
                        poll_interval_ms: wire.poll_interval_ms.ok_or(CallError::BadResponse)?,
                    }),
                    (200, "complete") => Ok(PollOutcome::Complete(crate::wire::Collected {
                        account_id: wire.account_id.ok_or(CallError::BadResponse)?,
                        session: wire.session.ok_or(CallError::BadResponse)?,
                        expires_at: wire.expires_at.ok_or(CallError::BadResponse)?,
                        created: wire.created.ok_or(CallError::BadResponse)?,
                    })),
                    _ => Err(CallError::BadResponse),
                }
            }
            _ => Err(failure(&response)),
        }
    }

    /// `POST /v1/auth/sign-out` with the session as Bearer: 204, idempotent.
    ///
    /// # Errors
    /// [`CallError`]. The caller signs out locally whatever this returns (bridge contract 7).
    pub fn sign_out(&self, session: &Secret) -> Result<(), CallError> {
        let response = self.call(Method::Post, Route::SignOut, Some(session), None)?;
        if response.status == 204 {
            Ok(())
        } else {
            Err(failure(&response))
        }
    }

    /// `GET /v1/account`: who is signed in and which household, if any, they are in.
    ///
    /// # Errors
    /// [`CallError`]; `Unauthorized` means the stored credential is dead.
    pub fn account(&self, session: &Secret) -> Result<Account, CallError> {
        let response = self.call(Method::Get, Route::Account, Some(session), None)?;
        if response.status != 200 {
            return Err(failure(&response));
        }
        let wire: AccountWire = parse(&response)?;
        let household = match wire.household {
            None => None,
            Some(h) => Some(HouseholdLink {
                household_id: PlatformHouseholdId::parse(&h.household_id)
                    .map_err(|_| CallError::BadResponse)?,
                role: h.role,
            }),
        };
        Ok(Account {
            account_id: wire.account_id,
            household,
        })
    }

    /// `GET /v1/households/{id}/entitlement`. A 404 means the account is no longer a member.
    ///
    /// # Errors
    /// [`CallError`].
    pub fn entitlement(
        &self,
        session: &Secret,
        household: &PlatformHouseholdId,
    ) -> Result<Entitlement, CallError> {
        let response = self.call(
            Method::Get,
            Route::Entitlement(household),
            Some(session),
            None,
        )?;
        if response.status == 200 {
            parse(&response)
        } else {
            Err(failure(&response))
        }
    }

    /// `GET /v1/households/{id}/vault/devices`: the household's devices, revoked ones included.
    ///
    /// # Errors
    /// [`CallError`]; until the genesis is installed the service answers 404 `VaultNotBound`, which
    /// arrives as `NotFound { code: "VaultNotBound" }` (a household that exists and has no synced
    /// vault yet), as against a plain 404 `NotFound` (not a member).
    pub fn devices(
        &self,
        session: &Secret,
        household: &PlatformHouseholdId,
    ) -> Result<DeviceList, CallError> {
        let response = self.call(Method::Get, Route::Devices(household), Some(session), None)?;
        if response.status == 200 {
            parse(&response)
        } else {
            Err(failure(&response))
        }
    }

    /// `GET /v1/waitlist/status`: the account's own on-the-list state and nothing else.
    ///
    /// # Errors
    /// [`CallError`].
    pub fn waitlist_status(&self, session: &Secret) -> Result<WaitlistState, CallError> {
        let response = self.call(Method::Get, Route::WaitlistStatus, Some(session), None)?;
        if response.status == 200 {
            Ok(parse::<WaitlistWire>(&response)?.state)
        } else {
            Err(failure(&response))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct Checking(Cell<bool>);

    impl Transport for Checking {
        fn send(&self, request: &Request<'_>) -> Result<Response, TransportError> {
            assert!(request.headers.is_empty());
            for status in [200, 401, 409, 500] {
                assert_eq!((request.response_cap)(status), MAX_RESPONSE_BYTES);
            }
            self.0.set(true);
            Err(TransportError("stop"))
        }
    }

    #[test]
    fn an_account_call_adds_no_header_and_keeps_the_default_cap() {
        let fake = Checking(Cell::new(false));
        let session = Secret::new("tok".to_owned());
        let result = PlatformClient::with_transport(&fake).account(&session);
        assert_eq!(result.unwrap_err(), CallError::Network);
        assert!(fake.0.get());
    }
}
