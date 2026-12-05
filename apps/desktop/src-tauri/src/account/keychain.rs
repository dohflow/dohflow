//! The Keychain the account session lives in (personal-cfo-2bxkg.6).
//!
//! The same macOS store the Touch ID item uses, under the app's own keychain access group. A build
//! that has no valid group (an unsigned or development build) and every other platform get a store
//! that is typed `Unavailable` on every call: the session is then never kept anywhere, and
//! `SessionStore::ready_for_sign_in` refuses a sign-in before a link is begun.

use platform_traits::{
    AccessPolicy, AuthPrompt, PublicTag, SecretError, SecretKey, SecretStore, SecretValue,
    StoreCapabilities, UnavailableReason,
};

/// The production secret store for the one session item, behind a trait object so the two
/// implementations (the macOS keychain, the absent store) are one type.
pub(crate) struct Keychain(Box<dyn SecretStore>);

impl Keychain {
    /// The store for this build. Reads the app's own code signature (a system call), so it is built
    /// on the first account command and never at startup.
    pub(crate) fn production(bundle_id: &str) -> Self {
        #[cfg(target_os = "macos")]
        {
            match platform_macos::own_access_group(bundle_id) {
                Some(group) => Self(Box::new(platform_macos::MacSecretStore::new(group))),
                None => Self(Box::new(Absent(UnavailableReason::MissingEntitlement))),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = bundle_id;
            Self(Box::new(Absent(UnavailableReason::Unsupported)))
        }
    }
}

impl SecretStore for Keychain {
    fn store_secret_tagged(
        &self,
        key: &SecretKey,
        value: &SecretValue,
        policy: AccessPolicy,
        tag: Option<&PublicTag>,
    ) -> Result<(), SecretError> {
        self.0.store_secret_tagged(key, value, policy, tag)
    }

    fn public_tag(&self, key: &SecretKey) -> Result<Option<PublicTag>, SecretError> {
        self.0.public_tag(key)
    }

    fn load_secret(
        &self,
        key: &SecretKey,
        prompt: &AuthPrompt,
    ) -> Result<SecretValue, SecretError> {
        self.0.load_secret(key, prompt)
    }

    fn update_public_tag(
        &self,
        key: &SecretKey,
        tag: Option<&PublicTag>,
    ) -> Result<(), SecretError> {
        self.0.update_public_tag(key, tag)
    }

    fn delete_secret(&self, key: &SecretKey) -> Result<(), SecretError> {
        self.0.delete_secret(key)
    }

    fn capabilities(&self) -> StoreCapabilities {
        self.0.capabilities()
    }
}

/// A store that cannot keep or read anything, and says why.
pub(crate) struct Absent(pub(crate) UnavailableReason);

impl SecretStore for Absent {
    fn store_secret_tagged(
        &self,
        _key: &SecretKey,
        _value: &SecretValue,
        _policy: AccessPolicy,
        _tag: Option<&PublicTag>,
    ) -> Result<(), SecretError> {
        Err(SecretError::Unavailable(self.0))
    }

    fn public_tag(&self, _key: &SecretKey) -> Result<Option<PublicTag>, SecretError> {
        Err(SecretError::Unavailable(self.0))
    }

    fn load_secret(
        &self,
        _key: &SecretKey,
        _prompt: &AuthPrompt,
    ) -> Result<SecretValue, SecretError> {
        Err(SecretError::Unavailable(self.0))
    }

    fn update_public_tag(
        &self,
        _key: &SecretKey,
        _tag: Option<&PublicTag>,
    ) -> Result<(), SecretError> {
        Err(SecretError::Unavailable(self.0))
    }

    fn delete_secret(&self, _key: &SecretKey) -> Result<(), SecretError> {
        Err(SecretError::Unavailable(self.0))
    }

    fn capabilities(&self) -> StoreCapabilities {
        StoreCapabilities {
            device_only_class: false,
            biometry_current_set: false,
            roams_to_other_device: platform_traits::Roaming::Never,
            rollback_resistant: false,
        }
    }
}
