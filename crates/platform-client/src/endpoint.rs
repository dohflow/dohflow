//! Where requests go: the pinned host (ADR 0066-A decision 1) and the routes under it.
//!
//! The host is a compiled-in constant and there is NO constructor that takes another one: the
//! Settings-only, trust-prompted override of ADR 0066-A decision 2 belongs to the Sync client
//! work (personal-cfo-elciw) and lands with its prompt, not before. Until then the only way to
//! change where this app sends account traffic is an app update.

/// The account service's pinned default host. Changes only through an app update.
pub const PINNED_BASE: &str = "https://account.dohflow.app";

/// A household id issued by the PLATFORM (a lower-case hyphenated UUID). It is the only
/// household identifier this crate can put in a URL. The in-vault `households.id` is a
/// different value, derived from the vault id and local only (2bxkg.6 AC8); it has no type here.
///
/// The check is a path-safety rule as well: a server-sent id is interpolated into a path, so
/// anything that is not 36 characters of `[0-9a-f-]` in the UUID layout is refused.
#[derive(Clone, PartialEq, Eq)]
pub struct PlatformHouseholdId(String);

/// The id is shown to the owner on the account card (for support and the comp allowlist) and is
/// never logged or put in a diagnostic (2bxkg.6 AC2 and AC11), so its `Debug` prints nothing and
/// the one way to read it is [`PlatformHouseholdId::as_str`].
impl std::fmt::Debug for PlatformHouseholdId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PlatformHouseholdId([redacted])")
    }
}

/// The id is not a lower-case hyphenated UUID.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("not a platform household id")]
pub struct InvalidPlatformId;

impl PlatformHouseholdId {
    /// # Errors
    /// [`InvalidPlatformId`] unless `value` is a lower-case hyphenated UUID (8-4-4-4-12).
    pub fn parse(value: &str) -> Result<Self, InvalidPlatformId> {
        let bytes = value.as_bytes();
        let shaped = bytes.len() == 36
            && bytes.iter().enumerate().all(|(i, b)| match i {
                8 | 13 | 18 | 23 => *b == b'-',
                _ => b.is_ascii_digit() || (b'a'..=b'f').contains(b),
            });
        if shaped {
            Ok(Self(value.to_owned()))
        } else {
            Err(InvalidPlatformId)
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The routes this crate calls. Each builds its own path; none has a query string.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Route<'a> {
    MagicLink,
    Poll,
    SignOut,
    Account,
    Entitlement(&'a PlatformHouseholdId),
    Devices(&'a PlatformHouseholdId),
    WaitlistStatus,
}

impl Route<'_> {
    pub(crate) fn url(self) -> String {
        match self {
            Route::MagicLink => format!("{PINNED_BASE}/v1/auth/magic-link"),
            Route::Poll => format!("{PINNED_BASE}/v1/auth/poll"),
            Route::SignOut => format!("{PINNED_BASE}/v1/auth/sign-out"),
            Route::Account => format!("{PINNED_BASE}/v1/account"),
            Route::Entitlement(id) => {
                format!("{PINNED_BASE}/v1/households/{}/entitlement", id.as_str())
            }
            Route::Devices(id) => {
                format!("{PINNED_BASE}/v1/households/{}/vault/devices", id.as_str())
            }
            Route::WaitlistStatus => format!("{PINNED_BASE}/v1/waitlist/status"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pinned_host_is_https_and_has_no_path() {
        assert_eq!(PINNED_BASE, "https://account.dohflow.app");
    }

    #[test]
    fn accepts_a_lower_case_hyphenated_uuid() {
        assert!(PlatformHouseholdId::parse("0b6f2d3c-7a41-4e58-9c1d-2f7a8e6b5c40").is_ok());
    }

    #[test]
    fn refuses_anything_that_could_change_a_path() {
        for bad in [
            "",
            "0b6f2d3c7a414e589c1d2f7a8e6b5c40",
            "0B6F2D3C-7A41-4E58-9C1D-2F7A8E6B5C40",
            "0b6f2d3c-7a41-4e58-9c1d-2f7a8e6b5c4",
            "0b6f2d3c-7a41-4e58-9c1d-2f7a8e6b5c40/",
            "../0b6f2d3c-7a41-4e58-9c1d-2f7a8e6b5c40",
            "0b6f2d3c-7a41-4e58-9c1d-2f7a8e6b5c4?",
            "0b6f2d3c-7a41-4e58-9c1d-2f7a8e6b5c4g",
            "0b6f2d3c-7a41-4e58-9c1d-2f7a8e6b5c40 ",
        ] {
            assert_eq!(
                PlatformHouseholdId::parse(bad),
                Err(InvalidPlatformId),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn every_route_starts_at_the_pinned_host_and_has_no_query() {
        let id = PlatformHouseholdId::parse("0b6f2d3c-7a41-4e58-9c1d-2f7a8e6b5c40").unwrap();
        for route in [
            Route::MagicLink,
            Route::Poll,
            Route::SignOut,
            Route::Account,
            Route::Entitlement(&id),
            Route::Devices(&id),
            Route::WaitlistStatus,
        ] {
            let url = route.url();
            assert!(url.starts_with("https://account.dohflow.app/v1/"), "{url}");
            assert!(!url.contains('?') && !url.contains('#'), "{url}");
        }
    }
}
