//! What the service answers, as this crate reads it. Unknown fields are ignored; an unknown
//! VALUE of a closed set (a phase, a role, a waitlist state) is a parse failure, so the app
//! never shows a state it does not know (an unknown phase is a server-error state, never a
//! remembered or guessed one).

use serde::Deserialize;

use crate::endpoint::PlatformHouseholdId;
use crate::secret::Secret;

/// The household roles. There are exactly two (owner decision 2026-10-30, 2bxkg.14 option C):
/// no viewer, no read-only, nothing else reaches the UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Primary,
    Partner,
}

/// The plan phases the client can show (entitlements.md 10.3 and 10.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    None,
    Active,
    Grace,
    Retention,
    Erased,
}

/// `GET /v1/waitlist/status`: one of three words and nothing else.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitlistState {
    CompGranted,
    OnTheList,
    NotOnTheList,
}

/// `POST /v1/auth/magic-link`, 202.
#[derive(Debug, Deserialize)]
pub struct Begin {
    pub poll_token: Secret,
    pub code: Secret,
    pub expires_at: String,
    pub poll_interval_ms: u64,
}

/// What a poll that did not fail answers.
#[derive(Debug)]
pub enum PollOutcome {
    /// Not approved yet: ask again after this many milliseconds.
    Pending { poll_interval_ms: u64 },
    /// Approved: the session, returned exactly once.
    Complete(Collected),
}

#[derive(Debug, Deserialize)]
pub struct Collected {
    pub account_id: String,
    pub session: Secret,
    pub expires_at: String,
    pub created: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct PollWire {
    pub status: String,
    pub poll_interval_ms: Option<u64>,
    pub account_id: Option<String>,
    pub session: Option<Secret>,
    pub expires_at: Option<String>,
    pub created: Option<bool>,
}

/// The account's household link: the PLATFORM's household id and this account's role in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HouseholdLink {
    pub household_id: PlatformHouseholdId,
    pub role: Role,
}

#[derive(Deserialize)]
pub(crate) struct HouseholdWire {
    pub household_id: String,
    pub role: Role,
}

impl std::fmt::Debug for HouseholdWire {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HouseholdWire")
            .field("household_id", &"[redacted]")
            .field("role", &self.role)
            .finish()
    }
}

/// `GET /v1/account`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub account_id: String,
    /// `None` is the household-null state: signed in, in no household yet.
    pub household: Option<HouseholdLink>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct AccountWire {
    pub account_id: String,
    pub household: Option<HouseholdWire>,
}

/// `GET /v1/households/{id}/entitlement`. The dates are ISO-8601 text, as the service sends them.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Entitlement {
    pub phase: Phase,
    pub term_end: Option<String>,
    pub grace_ends_at: Option<String>,
    pub erase_at: Option<String>,
}

/// One device of the household's vault chain, list-only (2bxkg.6 AC3).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Device {
    pub device_id: String,
    pub device_key_fingerprint: String,
    pub added_at_version: u64,
    pub revoked_at_version: Option<u64>,
    pub enrolled_at: String,
    pub revoked_at: Option<String>,
}

impl Device {
    #[must_use]
    pub fn is_revoked(&self) -> bool {
        self.revoked_at_version.is_some() || self.revoked_at.is_some()
    }
}

/// `GET /v1/households/{id}/vault/devices`. Revoked devices are included.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct DeviceList {
    pub device_limit: u64,
    pub devices: Vec<Device>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WaitlistWire {
    pub state: WaitlistState,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ErrorEnvelope {
    pub error: ErrorBody,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ErrorBody {
    pub code: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wire_household_prints_its_id_redacted() {
        let wire: HouseholdWire = serde_json::from_str(
            r#"{"household_id":"5b0f7c1e-3a44-4d8e-9a21-0c6e2f9d7a11","role":"primary"}"#,
        )
        .unwrap();
        let alone = format!("{wire:?}");
        let inside = format!(
            "{:?}",
            AccountWire {
                account_id: "a".to_owned(),
                household: Some(wire)
            }
        );
        let shown = format!("{alone} | {inside}");
        assert!(!shown.contains("5b0f7c1e"), "{shown}");
        assert!(shown.contains("[redacted]"), "{shown}");
    }
}
