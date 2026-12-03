//! The DohFlow account-service client (personal-cfo-2bxkg.6, ADR 0066-A decisions 1 and 3).
//!
//! WHAT THIS IS. The single place the app builds a request to the account service. It makes the
//! calls the desktop account card needs (sign-in begin and poll, sign-out, the account and
//! household read, the plan, the device list, the waitlist status) and classifies what comes
//! back. The client itself has no policy and no state: the sign-in loop and the commands that
//! expose it to the shell are separate pieces that sit on top of it. The Keychain session
//! ([`SessionStore`]) is generic over `platform_traits::SecretStore`: one device-only item, never
//! an in-memory fallback, and a sign-in that cannot be stored is signed out at once.
//!
//! WHAT IT IS NOT. It does not depend on the vault, the kernel, a database or Tauri, and no
//! unlock path may depend on IT (ADR 0066-A: the account is a credential, never an unlock; the
//! source scan of 2bxkg.6 AC10 names this crate as the forbidden import). No local feature
//! changes with what it returns.
//!
//! RULES THE TESTS ENFORCE.
//! - The host is the compiled-in [`PINNED_BASE`]; there is no way to pass another one.
//! - Local household, member and vault ids are not in this crate's vocabulary (AC8). The only
//!   household id it can send is a [`PlatformHouseholdId`].
//! - A session token travels only in `Authorization`; a poll token only in the poll body; the
//!   sign-in code never leaves the app. No URL has a query string. A [`Secret`] prints as
//!   nothing, and no error or Debug string carries a secret or a URL.
//! - An answer outside the contract, or a value outside a closed set (a plan phase, a role, a
//!   waitlist state), is [`CallError::BadResponse`], never a guess.

mod client;
mod endpoint;
mod secret;
mod session;
mod transport;
mod wire;

pub use client::{CallError, PlatformClient};
pub use endpoint::{InvalidPlatformId, PlatformHouseholdId, PINNED_BASE};
pub use secret::Secret;
pub use session::{
    ActiveSession, Loaded, PendingRevoke, ServerSignOut, SessionStore, SignOutReport,
    StorageFailure, StorageProblem, SESSION_ACCOUNT, SESSION_SERVICE,
};
pub use transport::{
    Method, Request, Response, Transport, TransportError, UreqTransport, MAX_RESPONSE_BYTES,
};
pub use wire::{
    Account, Begin, Collected, Device, DeviceList, Entitlement, HouseholdLink, Phase, PollOutcome,
    Role, WaitlistState,
};
