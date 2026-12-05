//! The sign-in loop (personal-cfo-2bxkg.6, the 2026-11-03 bridge contract): begin a magic link, then
//! poll for the session.
//!
//! This is a state machine, not a thread. [`SignInFlow::poll`] makes at most one request and says
//! how long to wait before the next one; the caller (the shell, later) sleeps and calls again, so
//! there is never more than one poll in flight and the whole loop runs on an injected [`Clock`]
//! with no real waiting in a test.
//!
//! RULES (each has a test):
//! - Cadence is the service's `poll_interval_ms`, clamped to [`MIN_INTERVAL_MS`]..=[`MAX_INTERVAL_MS`]
//!   so a bad value can neither spin nor stall the loop.
//! - A network failure, a 5xx or an answer outside the contract backs off: the delay doubles per
//!   consecutive failure from the interval, capped at [`BACKOFF_CAP_MS`], and resets on any answer.
//!   A 429 waits for `Retry-After` when the service sent one (capped at [`RETRY_AFTER_CAP_MS`]).
//! - The loop stops by itself at `expires_at` + [`GRACE_MS`] ([`Ending::TimedOut`]). A poll that
//!   races the approval at the very end of the link's life still gets its answer.
//! - A dead link is terminal and is never polled again: `LinkExpired`, `LinkBurned`, `LinkUsed`
//!   (the session was returned to a poll whose answer was lost, so the person signs in again),
//!   `LinkInvalid`; any other refusal ends the flow too ([`Ending::Rejected`]) rather than being
//!   hammered.
//! - Stop is LOCAL ONLY: it drops the poll token and sends nothing. A new sign-in is a new
//!   [`SignInFlow::begin`], which mints a new link.
//! - The session comes back exactly once, in [`Progress::Complete`]; the flow is over after that.
//! - The flow holds the poll token and the on-screen code as [`Secret`]s; it never holds the email.

use std::time::Duration;

use crate::client::{CallError, PlatformClient};
use crate::secret::Secret;
use crate::transport::Transport;
use crate::wire::{Begin, Collected, PollOutcome};

/// The shortest wait between two polls, whatever the service says.
pub const MIN_INTERVAL_MS: u64 = 500;
/// The longest the service's own interval may stretch a wait.
pub const MAX_INTERVAL_MS: u64 = 30_000;
/// The longest a failure backoff may grow to.
pub const BACKOFF_CAP_MS: u64 = 60_000;
/// The longest a `Retry-After` is honored for.
pub const RETRY_AFTER_CAP_MS: u64 = 300_000;
/// How long past `expires_at` the loop keeps asking before it gives up (five minutes).
pub const GRACE_MS: u64 = 300_000;

/// Wall-clock time in milliseconds since the Unix epoch, injected so no test waits.
pub trait Clock {
    fn now_ms(&self) -> u64;
}

/// The real clock.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    }
}

/// Why a flow is over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ending {
    /// The session was returned (see [`Progress::Complete`]).
    Completed,
    /// The service says the link has expired (`LinkExpired`).
    Expired,
    /// The link was burned by too many wrong attempts (`LinkBurned`).
    Burned,
    /// The link was already used: an earlier poll received the session and its answer was lost
    /// (`LinkUsed`). Sign in again.
    Used,
    /// The service does not know the link (`LinkInvalid`).
    Invalid,
    /// Any other refusal, or a 401 or 404 on poll: the contract does not allow it, so stop.
    Rejected,
    /// The person stopped it.
    Stopped,
    /// `expires_at` + five minutes passed with no answer.
    TimedOut,
}

/// What one [`SignInFlow::poll`] found.
#[derive(Debug)]
pub enum Progress {
    /// Not approved yet. Poll again after `retry_in`.
    Pending { retry_in: Duration },
    /// The service could not be reached or failed (the offline or server-error state). Poll again
    /// after `retry_in`, which has backed off.
    Offline { retry_in: Duration },
    /// The service asked for fewer requests (429). Poll again after `retry_in`.
    RateLimited { retry_in: Duration },
    /// Approved: the session, returned exactly once. The flow is over.
    Complete(Collected),
    /// Over, and not by success. Polling again sends nothing and returns this again.
    Ended(Ending),
}

enum State {
    Polling,
    Over(Ending),
}

/// A magic link that was begun and is being polled.
pub struct SignInFlow {
    poll_token: Option<Secret>,
    code: Option<Secret>,
    expires_at_ms: u64,
    interval_ms: u64,
    failures: u32,
    state: State,
}

impl std::fmt::Debug for SignInFlow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Fixed fields only: no token, no code, no time.
        f.debug_struct("SignInFlow")
            .field("over", &matches!(self.state, State::Over(_)))
            .finish_non_exhaustive()
    }
}

fn clamp_interval(ms: u64) -> u64 {
    ms.clamp(MIN_INTERVAL_MS, MAX_INTERVAL_MS)
}

impl SignInFlow {
    /// Begins a sign-in: `POST /v1/auth/magic-link`, then holds what the polls need.
    ///
    /// # Errors
    /// [`CallError`] from the begin call. An `expires_at` that is not `YYYY-MM-DDTHH:MM:SS[.fff]Z`
    /// is `BadResponse`: a loop that cannot be bounded is not started.
    pub fn begin<T: Transport>(client: &PlatformClient<T>, email: &str) -> Result<Self, CallError> {
        let Begin {
            poll_token,
            code,
            expires_at,
            poll_interval_ms,
        } = client.begin_sign_in(email)?;
        let expires_at_ms = parse_iso_utc_ms(&expires_at).ok_or(CallError::BadResponse)?;
        Ok(Self {
            poll_token: Some(poll_token),
            code: Some(code),
            expires_at_ms,
            interval_ms: clamp_interval(poll_interval_ms),
            failures: 0,
            state: State::Polling,
        })
    }

    /// The code the person reads in the app and compares with the one in the email. It is never
    /// sent anywhere. `None` once the flow is over, so a stopped or finished flow shows nothing.
    #[must_use]
    pub fn code(&self) -> Option<&Secret> {
        self.code.as_ref()
    }

    /// Whether the flow still holds the poll token or the on-screen code. `false` from the moment
    /// it is over, however it ended.
    #[must_use]
    pub fn holds_secrets(&self) -> bool {
        self.poll_token.is_some() || self.code.is_some()
    }

    /// The wait before the next poll, as the service last set it (clamped). It is the wait before
    /// the FIRST poll right after [`SignInFlow::begin`].
    #[must_use]
    pub fn interval(&self) -> Duration {
        Duration::from_millis(self.interval_ms)
    }

    /// When the link expires, in Unix milliseconds.
    #[must_use]
    pub fn expires_at_ms(&self) -> u64 {
        self.expires_at_ms
    }

    /// When the loop gives up by itself, in Unix milliseconds.
    #[must_use]
    pub fn give_up_at_ms(&self) -> u64 {
        self.expires_at_ms.saturating_add(GRACE_MS)
    }

    /// Stops the flow locally: the poll token is dropped and nothing is sent (the service has no
    /// cancel, and the link simply dies unused). Idempotent, and a no-op once the flow is over.
    pub fn stop(&mut self) {
        if matches!(self.state, State::Polling) {
            self.over(Ending::Stopped);
        }
    }

    fn over(&mut self, ending: Ending) {
        self.poll_token = None;
        self.code = None;
        self.state = State::Over(ending);
    }

    /// The wait after the failure just counted: the interval doubled per consecutive failure.
    fn backoff_ms(&self) -> u64 {
        let doublings = self.failures.saturating_sub(1).min(16);
        self.interval_ms
            .saturating_mul(1u64 << doublings)
            .min(BACKOFF_CAP_MS)
    }

    /// A wait that never lands after the give-up time, so the next call ends the flow on time.
    fn wait(&self, ms: u64, now: u64) -> Duration {
        Duration::from_millis(ms.min(self.give_up_at_ms().saturating_sub(now)))
    }

    /// One poll, or none: at or after the give-up time the flow ends without a request, and after
    /// it is over nothing is sent.
    pub fn poll<T: Transport, C: Clock>(
        &mut self,
        client: &PlatformClient<T>,
        clock: &C,
    ) -> Progress {
        if let State::Over(ending) = self.state {
            return Progress::Ended(ending);
        }
        let now = clock.now_ms();
        if now >= self.give_up_at_ms() {
            self.over(Ending::TimedOut);
            return Progress::Ended(Ending::TimedOut);
        }
        let Some(token) = self.poll_token.as_ref() else {
            // Unreachable while polling; fail closed rather than send nothing and spin.
            self.over(Ending::Stopped);
            return Progress::Ended(Ending::Stopped);
        };
        match client.poll_sign_in(token) {
            Ok(PollOutcome::Pending { poll_interval_ms }) => {
                self.failures = 0;
                self.interval_ms = clamp_interval(poll_interval_ms);
                Progress::Pending {
                    retry_in: self.wait(self.interval_ms, now),
                }
            }
            Ok(PollOutcome::Complete(collected)) => {
                self.over(Ending::Completed);
                Progress::Complete(collected)
            }
            Err(CallError::Refused { code, .. }) => {
                let ending = match code.as_str() {
                    "LinkExpired" => Ending::Expired,
                    "LinkBurned" => Ending::Burned,
                    "LinkUsed" => Ending::Used,
                    "LinkInvalid" => Ending::Invalid,
                    _ => Ending::Rejected,
                };
                self.over(ending);
                Progress::Ended(ending)
            }
            Err(CallError::Unauthorized | CallError::NotFound { .. }) => {
                self.over(Ending::Rejected);
                Progress::Ended(Ending::Rejected)
            }
            Err(CallError::RateLimited { retry_after_secs }) => {
                self.failures = self.failures.saturating_add(1);
                let asked = retry_after_secs
                    .map_or(0, |s| s.saturating_mul(1000))
                    .min(RETRY_AFTER_CAP_MS);
                Progress::RateLimited {
                    retry_in: self.wait(asked.max(self.backoff_ms()), now),
                }
            }
            Err(CallError::Network | CallError::Server { .. } | CallError::BadResponse) => {
                self.failures = self.failures.saturating_add(1);
                Progress::Offline {
                    retry_in: self.wait(self.backoff_ms(), now),
                }
            }
        }
    }
}

/// `YYYY-MM-DDTHH:MM:SS[.f{1,9}]Z` (what a JavaScript `toISOString` gives) as Unix milliseconds,
/// or `None` for anything else: an offset, a lowercase `z`, a day the month does not have, a leap
/// second, a year before 1970.
#[must_use]
pub fn parse_iso_utc_ms(text: &str) -> Option<u64> {
    let b = text.as_bytes();
    let digits = |from: usize, len: usize| -> Option<u64> {
        let part = b.get(from..from + len)?;
        part.iter()
            .all(u8::is_ascii_digit)
            .then(|| part.iter().fold(0u64, |n, d| n * 10 + u64::from(d - b'0')))
    };
    let (year, month, day) = (digits(0, 4)?, digits(5, 2)?, digits(8, 2)?);
    let (hour, minute, second) = (digits(11, 2)?, digits(14, 2)?, digits(17, 2)?);
    if *b.get(4)? != b'-'
        || *b.get(7)? != b'-'
        || *b.get(10)? != b'T'
        || *b.get(13)? != b':'
        || *b.get(16)? != b':'
    {
        return None;
    }
    let mut millis = 0u64;
    let mut i = 19;
    if b.get(i) == Some(&b'.') {
        let start = i + 1;
        let mut end = start;
        while b.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
        let places = end - start;
        if !(1..=9).contains(&places) {
            return None;
        }
        for k in 0..3 {
            millis = millis * 10
                + b.get(start + k)
                    .filter(|_| k < places)
                    .map_or(0, |d| u64::from(d - b'0'));
        }
        i = end;
    }
    if b.get(i) != Some(&b'Z') || i + 1 != b.len() {
        return None;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if year < 1970 || !(1..=days_in_month).contains(&day) || hour > 23 || minute > 59 || second > 59
    {
        return None;
    }
    // Days from 1970-01-01 (Howard Hinnant's days_from_civil, for a year >= 1970).
    let (y, m) = if month <= 2 {
        (year - 1, month + 9)
    } else {
        (year, month - 3)
    };
    let era = y / 400;
    let yoe = y - era * 400;
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 24 + hour) * 60 + minute) * 60_000 + second * 1000 + millis)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_system_clock_is_wall_time_in_milliseconds() {
        let now = SystemClock.now_ms();
        // After 2023-11 and before 2100, in milliseconds (not seconds, not microseconds).
        assert!(
            (1_700_000_000_000..4_107_542_400_000).contains(&now),
            "{now}"
        );
        assert!(SystemClock.now_ms() >= now);
    }

    #[test]
    fn iso_times_parse_to_the_right_millisecond() {
        for (text, ms) in [
            ("2026-12-03T00:00:00Z", 1_796_256_000_000),
            ("2026-12-03T00:00:00.000Z", 1_796_256_000_000),
            ("2026-12-03T10:15:30Z", 1_796_292_930_000),
            ("2026-12-03T10:15:30.123Z", 1_796_292_930_123),
            ("2026-12-03T10:15:30.5Z", 1_796_292_930_500),
            ("2026-12-03T10:15:30.123456789Z", 1_796_292_930_123),
            ("1970-01-01T00:00:00Z", 0),
            ("2000-02-29T23:59:59Z", 951_868_799_000),
            ("2100-03-01T00:00:00Z", 4_107_542_400_000),
            ("9999-12-31T23:59:59Z", 253_402_300_799_000),
        ] {
            assert_eq!(parse_iso_utc_ms(text), Some(ms), "{text}");
        }
    }

    #[test]
    fn anything_else_is_refused() {
        for text in [
            "",
            "2026-12-03",
            "2026-12-03T10:15:30",
            "2026-12-03T10:15:30z",
            "2026-12-03T10:15:30+00:00",
            "2026-12-03T10:15:30-05:00Z",
            "2026-12-03 10:15:30Z",
            "2026-12-03T10:15:30.Z",
            "2026-12-03T10:15:30.1234567890Z",
            "2026-12-03T10:15:30ZZ",
            "2026-12-03T10:15:30Z ",
            "2026-13-03T10:15:30Z",
            "2026-00-03T10:15:30Z",
            "2026-02-29T10:15:30Z",
            "2100-02-29T10:15:30Z",
            "2026-04-31T10:15:30Z",
            "2026-12-00T10:15:30Z",
            "2026-12-03T24:00:00Z",
            "2026-12-03T10:60:00Z",
            "2026-12-03T10:15:60Z",
            "1969-12-31T23:59:59Z",
            "2026/12-03T10:15:30Z",
            "2026-12/03T10:15:30Z",
            "2026-12-03t10:15:30Z",
            "2026-12-03T10-15:30Z",
            "2026-12-03T10:15-30Z",
            "2026-1-03T10:15:30Z",
            "+026-12-03T10:15:30Z",
        ] {
            assert_eq!(parse_iso_utc_ms(text), None, "{text:?}");
        }
    }
}
