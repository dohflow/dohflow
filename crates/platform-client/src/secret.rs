//! A value that prints as nothing: the session token, the poll token and the sign-in code.

use serde::{Deserialize, Deserializer};
use zeroize::Zeroizing;

/// A secret string. It has no `Clone`, no `Display` and no `Serialize`, its `Debug` is fixed text,
/// and its bytes are zeroed when it drops. The one way to read it is [`Secret::expose`], so
/// every place a secret is used is a place a reader can find.
pub struct Secret(Zeroizing<String>);

impl Secret {
    #[must_use]
    pub fn new(value: String) -> Self {
        Self(Zeroizing::new(value))
    }

    /// The value, for the one call that must send or store it.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret([redacted])")
    }
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Secret::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_prints_no_part_of_the_value() {
        let secret = Secret::new("s3cr3t-session-value".to_owned());
        let shown = format!("{secret:?}");
        assert_eq!(shown, "Secret([redacted])");
        assert!(!shown.contains("s3cr3t"));
        assert_eq!(secret.expose(), "s3cr3t-session-value");
    }

    #[test]
    fn a_struct_holding_one_prints_it_redacted() {
        #[derive(Debug)]
        #[allow(dead_code)]
        struct Holder {
            token: Secret,
        }
        let shown = format!(
            "{:?}",
            Holder {
                token: Secret::new("tok-123".to_owned())
            }
        );
        assert!(!shown.contains("tok-123"), "{shown}");
    }
}
