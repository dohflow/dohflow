//! Deterministic derived identifiers for rows minted while a command is applied
//! (ADR 0013 Addendum A, personal-cfo-1df8d; owned by personal-cfo-t2s4b).
//!
//! An id minted by `apply` must be a pure function of the command, so replaying the same
//! command on another device mints the same ids. A process-local counter cannot be part
//! of a replicated result; this module derives the id from the command's metadata, the
//! entity tag, the mint ordinal and a per-vault key instead:
//!
//! ```text
//! unix_ms = issued_at as Unix milliseconds
//! rand_a  = ordinal                               (12 bits, 0..=4095)
//! rand_b  = high 62 bits of HMAC-SHA256(id_key, command_id || u8(tag_len) || tag || u16_be(ordinal))
//! ```
//!
//! packed by `uuid::Builder::from_unix_timestamp_millis` into a UUIDv7. The byte grammar
//! is normative, and the ADR's two known-answer vectors are checked by this crate's tests
//! against the ADR text itself.
//!
//! The only way to mint is [`DerivedIds`], which hands out ordinals in order and never
//! repeats one. The function that derives an id from an explicit ordinal is private to
//! this crate: a public one would let an `apply` path pass a hand-picked ordinal and
//! bypass the counter, and a cloned allocator would restart from the same ordinal, so
//! `DerivedIds` is deliberately not `Clone` (both found by the adversarial review).
//!
//! The `id_key` is **not a secret**: it is `SHA-256("dohflow/derived-id-key/v1" ||
//! vault_id)`, an identifier-domain constant that every device derives from the vault id.
//! Within a command, ids keep creation order because the ordinal occupies the bits right
//! after the millisecond timestamp, so `ORDER BY id` reproduces mint order.

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::{Builder, Uuid};

use crate::IssuedAt;

/// The label hashed with the vault id to form the per-vault identifier key.
pub const ID_KEY_LABEL: &[u8] = b"dohflow/derived-id-key/v1";

/// The domain label of [`DerivedIdKey::content_id`].
const CONTENT_ID_LABEL: &[u8] = b"dohflow/content-id/v1";

/// The domain label of [`DerivedIdKey::keyed_id`].
const KEYED_ID_LABEL: &[u8] = b"dohflow/keyed-id/v1";

/// The domain label of [`DerivedIdKey::singleton_id`].
const SINGLETON_ID_LABEL: &[u8] = b"dohflow/singleton-id/v1";

/// The domain label of [`DerivedIdKey::provider_txn_id`] (ADR 0013 Addendum A, section 9).
const PROVIDER_TXN_ID_LABEL: &[u8] = b"dohflow/provider-txn-id/v1";

/// The domain label of [`DerivedIdKey::file_row_id`] (ADR 0013 Addendum A, section 12).
const FILE_ROW_ID_LABEL: &[u8] = b"dohflow/file-row-id/v1";

/// The longest provider account key or transaction id, in bytes (ADR 0013 Addendum A, section 9).
pub const MAX_PROVIDER_COMPONENT_LEN: usize = 1024;

/// How many ids one command may mint: ordinals `0..MAX_ORDINALS` fit `rand_a`'s 12 bits.
pub const MAX_ORDINALS: u32 = 4096;

/// The longest entity tag, in bytes: its length is a single octet in the HMAC message.
pub const MAX_TAG_LEN: usize = 255;

/// The largest `unix_ms` a UUIDv7 can carry (48 bits).
const MAX_UNIX_MILLIS: i64 = (1_i64 << 48) - 1;

/// Why an identifier could not be derived. All are validation errors raised before any
/// database write.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum DerivedIdError {
    /// The entity tag is empty.
    #[error("a derived-id tag must not be empty")]
    EmptyTag,
    /// The entity tag is longer than 255 bytes.
    #[error("a derived-id tag is at most {MAX_TAG_LEN} bytes, got {len}")]
    TagTooLong {
        /// The tag's length in bytes.
        len: usize,
    },
    /// The entity tag has a byte outside printable US-ASCII (`0x21..=0x7e`).
    #[error("a derived-id tag must be printable US-ASCII without spaces")]
    TagNotPrintableAscii,
    /// The command already minted its 4,096 ids (`DerivedIdOrdinalOverflow`).
    #[error(
        "command {command_id} minted more than {MAX_ORDINALS} ids (attempted ordinal {attempted})"
    )]
    OrdinalOverflow {
        /// The command that ran out of ordinals.
        command_id: Uuid,
        /// The ordinal that was refused (always 4096).
        attempted: u32,
    },
    /// `issued_at` is before the Unix epoch or past what 48 bits of milliseconds hold.
    #[error("issued_at is outside the range a UUIDv7 timestamp can carry")]
    IssuedAtOutOfRange,
    /// A genesis snapshot carried an id key that is not the one its vault id derives.
    #[error("the genesis id key does not match the key derived from the vault id")]
    GenesisKeyMismatch,
    /// A provider identifier is empty, longer than 1,024 bytes, or holds a C0 control character or
    /// DEL: the transaction has no provider identity (ADR 0013 Addendum A, section 9).
    #[error("the provider {component} must be 1 to {MAX_PROVIDER_COMPONENT_LEN} bytes with no control character")]
    ProviderComponentInvalid {
        /// Which component failed: `"account key"` or `"transaction id"`.
        component: &'static str,
    },
    /// A file fingerprint is not `sha256:` followed by 64 lowercase hexadecimal characters: the row
    /// has no file-row identity (ADR 0013 Addendum A, section 12).
    #[error(
        "a file fingerprint must be \"sha256:\" followed by 64 lowercase hexadecimal characters"
    )]
    FileFingerprintInvalid,
    /// A file row ordinal is zero: ordinals count from 1.
    #[error("a file row ordinal counts from 1")]
    RowOrdinalZero,
}

/// The content fingerprint of an imported file, as its 32 decoded digest bytes.
///
/// The stored form is the text `sha256:` plus 64 lowercase hexadecimal characters (the content
/// fingerprint of `importer-core`, over the file's raw bytes only). [`Self::parse`] accepts exactly
/// that form: an uppercase digest, another prefix, a different length, or no fingerprint at all (a
/// connector batch) gives no file-row identity (ADR 0013 Addendum A, section 12).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileFingerprint([u8; 32]);

impl FileFingerprint {
    /// The fingerprint from its stored text form.
    ///
    /// # Errors
    /// [`DerivedIdError::FileFingerprintInvalid`] for anything but `sha256:` and 64 lowercase hex.
    pub fn parse(text: &str) -> Result<Self, DerivedIdError> {
        let hex = text
            .strip_prefix("sha256:")
            .ok_or(DerivedIdError::FileFingerprintInvalid)?;
        if hex.len() != 64 {
            return Err(DerivedIdError::FileFingerprintInvalid);
        }
        let mut bytes = [0_u8; 32];
        let (pairs, _) = hex.as_bytes().as_chunks::<2>();
        for (slot, [high, low]) in bytes.iter_mut().zip(pairs) {
            *slot = (lower_hex(*high)? << 4) | lower_hex(*low)?;
        }
        Ok(Self(bytes))
    }

    /// The fingerprint of 32 digest bytes.
    #[must_use]
    pub const fn from_digest(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// The 32 digest bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl std::fmt::Debug for FileFingerprint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FileFingerprint(..)")
    }
}

fn lower_hex(digit: u8) -> Result<u8, DerivedIdError> {
    match digit {
        b'0'..=b'9' => Ok(digit - b'0'),
        b'a'..=b'f' => Ok(digit - b'a' + 10),
        _ => Err(DerivedIdError::FileFingerprintInvalid),
    }
}

/// A provider identifier: 1 to 1,024 bytes (a `&str` is already valid UTF-8) with no C0 control
/// character and no DEL. Byte for byte as the adapter received it; nothing is folded or normalized.
fn validate_provider_component(value: &str, component: &'static str) -> Result<(), DerivedIdError> {
    let bytes = value.as_bytes();
    if bytes.is_empty()
        || bytes.len() > MAX_PROVIDER_COMPONENT_LEN
        || bytes.iter().any(|b| *b <= 0x1f || *b == 0x7f)
    {
        return Err(DerivedIdError::ProviderComponentInvalid { component });
    }
    Ok(())
}

/// The last step of every UUID version 8 derivation here: the first sixteen digest bytes with the
/// version nibble set to 8 and the variant bits to `10`.
fn uuid_v8_from_digest(digest: &[u8; 32]) -> Uuid {
    let mut bytes: [u8; 16] = digest[..16].try_into().expect("sixteen bytes");
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

/// The per-vault, non-secret key that identifiers are derived under.
///
/// `SHA-256("dohflow/derived-id-key/v1" || vault_id.bytes)`. Genesis carries this value
/// beside `vault_id`, and a receiver recomputes it and rejects a mismatch.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct DerivedIdKey([u8; 32]);

impl DerivedIdKey {
    /// The key for a vault.
    #[must_use]
    pub fn for_vault(vault_id: &Uuid) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(ID_KEY_LABEL);
        hasher.update(vault_id.as_bytes());
        Self(hasher.finalize().into())
    }

    /// The key a genesis snapshot carries beside its `vault_id`, checked: a receiver
    /// recomputes the key from the vault id and refuses a mismatch before applying the
    /// snapshot. This is the only way to build a key from received bytes.
    ///
    /// # Errors
    /// [`DerivedIdError::GenesisKeyMismatch`] if `bytes` is not the key `vault_id` derives.
    pub fn from_genesis(vault_id: &Uuid, bytes: [u8; 32]) -> Result<Self, DerivedIdError> {
        let derived = Self::for_vault(vault_id);
        if derived.0 == bytes {
            Ok(derived)
        } else {
            Err(DerivedIdError::GenesisKeyMismatch)
        }
    }

    /// A KEYED id: the id of a row minted under a BASE-DEPENDENT branch of a command, derived
    /// from the command, an entity tag and the row's natural key rather than from an ordinal, so
    /// the number of ordinals a command consumes depends only on its payload (ADR 0013-A section
    /// 10(a)). Re-applying the same command on another base mints the same id for the same
    /// natural key; another command (a second reversal, a later scenario apply) mints another.
    ///
    /// ```text
    /// mac = HMAC-SHA256(id_key, "dohflow/keyed-id/v1" || command_id || u8(tag_len) || tag
    ///                           || for each part: u32_be(len) || part)
    /// id  = mac[0..16] with the version nibble set to 8 and the variant bits to 10
    /// ```
    ///
    /// Every part is length-prefixed, so `("ab", "c")` and `("a", "bc")` differ. A UUIDv8 layout,
    /// disjoint from the UUIDv7 ordinal ids.
    ///
    /// # Errors
    /// [`DerivedIdError`] for an invalid tag, or a part longer than `u32::MAX` bytes.
    pub fn keyed_id(
        &self,
        command_id: &Uuid,
        tag: &str,
        natural_key: &[&[u8]],
    ) -> Result<Uuid, DerivedIdError> {
        let tag = tag.as_bytes();
        validate_tag(tag)?;
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&self.0)
            .expect("HMAC accepts a key of any length");
        mac.update(KEYED_ID_LABEL);
        mac.update(command_id.as_bytes());
        mac.update(&[u8::try_from(tag.len()).expect("tag length at most 255")]);
        mac.update(tag);
        for part in natural_key {
            let length = u32::try_from(part.len())
                .map_err(|_| DerivedIdError::TagTooLong { len: part.len() })?;
            mac.update(&length.to_be_bytes());
            mac.update(part);
        }
        let out: [u8; 32] = mac.finalize().into_bytes().into();
        let mut bytes: [u8; 16] = out[..16].try_into().expect("sixteen bytes");
        bytes[6] = (bytes[6] & 0x0f) | 0x80;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        Ok(Uuid::from_bytes(bytes))
    }

    /// A CONTENT id: the id of a row whose identity is its natural key and nothing about the
    /// command that wrote it (a connector balance observation per account and day, an upserted
    /// row that later commands update in place). The same natural key gives the same id on every
    /// device and under every command, so an update by a later command keeps one row.
    ///
    /// ```text
    /// mac = HMAC-SHA256(id_key, "dohflow/content-id/v1" || u8(tag_len) || tag
    ///                           || for each part: u32_be(len) || part)
    /// id  = mac[0..16] with the version nibble set to 8 and the variant bits to 10
    /// ```
    ///
    /// Domain-separated from [`Self::keyed_id`] (which includes the command id) and from the
    /// UUIDv7 ordinal ids. For local use only, like every id derived from the vault id.
    ///
    /// # Errors
    /// [`DerivedIdError`] for an invalid tag, or a part longer than `u32::MAX` bytes.
    pub fn content_id(&self, tag: &str, natural_key: &[&[u8]]) -> Result<Uuid, DerivedIdError> {
        let tag = tag.as_bytes();
        validate_tag(tag)?;
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&self.0)
            .expect("HMAC accepts a key of any length");
        mac.update(CONTENT_ID_LABEL);
        mac.update(&[u8::try_from(tag.len()).expect("tag length at most 255")]);
        mac.update(tag);
        for part in natural_key {
            let length = u32::try_from(part.len())
                .map_err(|_| DerivedIdError::TagTooLong { len: part.len() })?;
            mac.update(&length.to_be_bytes());
            mac.update(part);
        }
        let out: [u8; 32] = mac.finalize().into_bytes().into();
        let mut bytes: [u8; 16] = out[..16].try_into().expect("sixteen bytes");
        bytes[6] = (bytes[6] & 0x0f) | 0x80;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        Ok(Uuid::from_bytes(bytes))
    }

    /// The id of a per-vault SINGLETON row (one household, one primary member, a system
    /// account): a pure function of the vault and a fixed label, so two devices that create
    /// or migrate the same vault independently agree, and a replica inherits it through
    /// bootstrap instead of seeding its own.
    ///
    /// ```text
    /// mac = HMAC-SHA256(id_key, "dohflow/singleton-id/v1" || u8(label_len) || label)
    /// id  = mac[0..16] with the version nibble set to 8 and the variant bits to 10
    /// ```
    ///
    /// A UUIDv8 (custom) layout, distinct from the UUIDv7 command-derived ids. The id is for
    /// LOCAL use: it is derived from the sync-visible `vault_id` and so must never be sent to
    /// the platform service, which would otherwise be able to link records by recomputing it.
    ///
    /// # Errors
    /// [`DerivedIdError`] for an empty, over-long or non-printable label.
    pub fn singleton_id(&self, label: &str) -> Result<Uuid, DerivedIdError> {
        let label = label.as_bytes();
        validate_tag(label)?;
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&self.0)
            .expect("HMAC accepts a key of any length");
        mac.update(SINGLETON_ID_LABEL);
        mac.update(&[u8::try_from(label.len()).expect("label length at most 255")]);
        mac.update(label);
        let out: [u8; 32] = mac.finalize().into_bytes().into();
        let mut bytes: [u8; 16] = out[..16].try_into().expect("sixteen bytes");
        bytes[6] = (bytes[6] & 0x0f) | 0x80;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        Ok(Uuid::from_bytes(bytes))
    }

    /// The id of a PROVIDER transaction (ADR 0013 Addendum A, section 9): the same on every device
    /// that fetches the transaction from the provider, whichever command carries it and whenever it
    /// was fetched. Computed when the commit command is constructed and carried in its payload;
    /// never derived from `issued_at`, a command id or an ordinal.
    ///
    /// ```text
    /// message = u8(26) || "dohflow/provider-txn-id/v1" || connection_id.bytes
    ///        || u16_be(len(account_key)) || account_key || u16_be(len(txn_id)) || txn_id
    /// id      = HMAC-SHA256(id_key, message)[0..16] with the version nibble 8 and the variant bits 10
    /// ```
    ///
    /// The two strings are used byte for byte as the adapter received them. The id carries no time,
    /// so nothing may rely on `ORDER BY id` for creation order of provider-derived rows.
    ///
    /// # Errors
    /// [`DerivedIdError::ProviderComponentInvalid`] if either string is empty, longer than 1,024
    /// bytes, or holds a C0 control character or DEL. Such a transaction has no provider identity.
    pub fn provider_txn_id(
        &self,
        connection_id: &Uuid,
        account_key: &str,
        txn_id: &str,
    ) -> Result<Uuid, DerivedIdError> {
        validate_provider_component(account_key, "account key")?;
        validate_provider_component(txn_id, "transaction id")?;
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&self.0)
            .expect("HMAC accepts a key of any length");
        mac.update(&[u8::try_from(PROVIDER_TXN_ID_LABEL.len()).expect("label is 26 bytes")]);
        mac.update(PROVIDER_TXN_ID_LABEL);
        mac.update(connection_id.as_bytes());
        for part in [account_key, txn_id] {
            let length = u16::try_from(part.len()).expect("at most 1,024 bytes, checked above");
            mac.update(&length.to_be_bytes());
            mac.update(part.as_bytes());
        }
        Ok(uuid_v8_from_digest(&mac.finalize().into_bytes().into()))
    }

    /// The identity of one ROW of an imported FILE (ADR 0013 Addendum A, section 12), not the
    /// ledger id of the transaction committed for it. Computed when the commit command is
    /// constructed and carried in its payload; never derived from `issued_at`, a command id or an
    /// ordinal.
    ///
    /// ```text
    /// message = u8(22) || "dohflow/file-row-id/v1" || fingerprint (32 bytes) || u32_be(row_ordinal)
    /// id      = HMAC-SHA256(id_key, message)[0..16] with the version nibble 8 and the variant bits 10
    /// ```
    ///
    /// The row ordinal depends on the parser version and, for a routed import, on the account map,
    /// so a consumer compares what the identity names rather than trusting it.
    ///
    /// # Errors
    /// [`DerivedIdError::RowOrdinalZero`] for an ordinal of zero.
    pub fn file_row_id(
        &self,
        fingerprint: &FileFingerprint,
        row_ordinal: u32,
    ) -> Result<Uuid, DerivedIdError> {
        if row_ordinal == 0 {
            return Err(DerivedIdError::RowOrdinalZero);
        }
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&self.0)
            .expect("HMAC accepts a key of any length");
        mac.update(&[u8::try_from(FILE_ROW_ID_LABEL.len()).expect("label is 22 bytes")]);
        mac.update(FILE_ROW_ID_LABEL);
        mac.update(fingerprint.as_bytes());
        mac.update(&row_ordinal.to_be_bytes());
        Ok(uuid_v8_from_digest(&mac.finalize().into_bytes().into()))
    }

    /// The 32 key bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl std::fmt::Debug for DerivedIdKey {
    // Not a secret, but there is no reason to print 32 bytes in a log line.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DerivedIdKey(..)")
    }
}

/// Everything derived from one set of inputs, for the known-answer tests.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct DerivationTrace {
    /// The HMAC input: `command_id || u8(tag_len) || tag || u16_be(ordinal)`.
    pub(crate) message: Vec<u8>,
    /// The full HMAC-SHA256 output.
    pub(crate) hmac: [u8; 32],
    /// The ten bytes handed to `uuid::Builder::from_unix_timestamp_millis`.
    pub(crate) counter_random_bytes: [u8; 10],
    /// The derived identifier.
    pub(crate) uuid: Uuid,
}

fn validate_tag(tag: &[u8]) -> Result<(), DerivedIdError> {
    if tag.is_empty() {
        return Err(DerivedIdError::EmptyTag);
    }
    if tag.len() > MAX_TAG_LEN {
        return Err(DerivedIdError::TagTooLong { len: tag.len() });
    }
    if !tag.iter().all(|b| (0x21..=0x7e).contains(b)) {
        return Err(DerivedIdError::TagNotPrintableAscii);
    }
    Ok(())
}

/// Derive an identifier and return every intermediate value.
///
/// Private to the crate on purpose: it takes an explicit ordinal, so exposing it would let
/// a caller bypass [`DerivedIds`]' counter.
///
/// # Errors
/// [`DerivedIdError`] for an invalid tag, an ordinal of 4096 or more, or an `issued_at`
/// outside the 48-bit millisecond range.
pub(crate) fn derive_id_traced(
    key: &DerivedIdKey,
    issued_at: IssuedAt,
    command_id: &Uuid,
    tag: &str,
    ordinal: u32,
) -> Result<DerivationTrace, DerivedIdError> {
    let tag = tag.as_bytes();
    validate_tag(tag)?;
    if ordinal >= MAX_ORDINALS {
        return Err(DerivedIdError::OrdinalOverflow {
            command_id: *command_id,
            attempted: ordinal,
        });
    }
    let unix_ms = issued_at.as_unix_millis();
    // The supported range is the receiver's, so a received command never reaches this error; the
    // 48-bit check stays as defense in depth for a caller that builds an `IssuedAt` itself.
    if !issued_at.is_supported() || !(0..=MAX_UNIX_MILLIS).contains(&unix_ms) {
        return Err(DerivedIdError::IssuedAtOutOfRange);
    }
    // Both conversions are in range: the ordinal is below 4096 and the tag length is at
    // most 255 (checked above).
    let ordinal = u16::try_from(ordinal).expect("ordinal below 4096");
    let tag_len = u8::try_from(tag.len()).expect("tag length at most 255");
    let unix_ms = u64::try_from(unix_ms).expect("unix_ms is non-negative");

    let mut message = Vec::with_capacity(16 + 1 + tag.len() + 2);
    message.extend_from_slice(command_id.as_bytes());
    message.push(tag_len);
    message.extend_from_slice(tag);
    message.extend_from_slice(&ordinal.to_be_bytes());

    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key.as_bytes())
        .expect("HMAC accepts a key of any length");
    mac.update(&message);
    let hmac: [u8; 32] = mac.finalize().into_bytes().into();

    // The high 62 bits of the digest as a right-aligned big-endian integer. Copying the
    // raw first eight digest bytes into the builder instead would be a different id.
    let high = u64::from_be_bytes(hmac[0..8].try_into().expect("eight bytes"));
    let rand_b = high >> 2;

    let mut counter_random_bytes = [0_u8; 10];
    counter_random_bytes[0] = u8::try_from((ordinal >> 8) & 0x0f).expect("masked to four bits");
    counter_random_bytes[1] = u8::try_from(ordinal & 0xff).expect("masked to eight bits");
    counter_random_bytes[2..10].copy_from_slice(&rand_b.to_be_bytes());

    let uuid = Builder::from_unix_timestamp_millis(unix_ms, &counter_random_bytes).into_uuid();
    Ok(DerivationTrace {
        message,
        hmac,
        counter_random_bytes,
        uuid,
    })
}

/// Derive the identifier for the `ordinal`-th entity of kind `tag` minted by a command.
///
/// A pure function of its arguments: the same command on any device, in any process,
/// derives the same id. Private to the crate, like [`derive_id_traced`].
///
/// # Errors
/// See [`derive_id_traced`].
pub(crate) fn derive_id(
    key: &DerivedIdKey,
    issued_at: IssuedAt,
    command_id: &Uuid,
    tag: &str,
    ordinal: u32,
) -> Result<Uuid, DerivedIdError> {
    derive_id_traced(key, issued_at, command_id, tag, ordinal).map(|trace| trace.uuid)
}

/// The id allocator one command's apply carries: the ordinal counter and the 4,096 cap.
///
/// Ordinals are handed out in the order an apply path would otherwise mint ids, so
/// `ORDER BY id` keeps creation order within the command. Once the cap is hit every
/// further call fails, so a command can never silently wrap or reuse an ordinal.
///
/// Not `Clone`: a copy would restart from the same ordinal and mint the same ids twice.
///
/// ```compile_fail,E0277
/// fn needs_clone<T: Clone>() {}
/// needs_clone::<core_ids::DerivedIds>();
/// ```
///
/// There is no public function that derives an id from an explicit ordinal either (this
/// guards the crate-root re-export; the function itself is `pub(crate)`):
///
/// ```compile_fail,E0425
/// let _ = core_ids::derive_id;
/// ```
#[derive(Debug)]
pub struct DerivedIds {
    key: DerivedIdKey,
    issued_at: IssuedAt,
    command_id: Uuid,
    next_ordinal: u32,
}

impl DerivedIds {
    /// An allocator for one command, starting at ordinal 0.
    #[must_use]
    pub const fn new(key: DerivedIdKey, issued_at: IssuedAt, command_id: Uuid) -> Self {
        Self {
            key,
            issued_at,
            command_id,
            next_ordinal: 0,
        }
    }

    /// Mint the next identifier, consuming one ordinal.
    ///
    /// # Errors
    /// [`DerivedIdError::OrdinalOverflow`] (`attempted: 4096`) for the 4,097th id, and the
    /// tag and range errors of [`derive_id`]. A failed call consumes no ordinal.
    pub fn next(&mut self, tag: &str) -> Result<Uuid, DerivedIdError> {
        let id = derive_id(
            &self.key,
            self.issued_at,
            &self.command_id,
            tag,
            self.next_ordinal,
        )?;
        self.next_ordinal += 1;
        Ok(id)
    }

    /// A keyed id for this command (see [`DerivedIdKey::keyed_id`]): consumes NO ordinal, so a
    /// mint under a base-dependent branch never shifts the ordinals of the ids after it.
    ///
    /// # Errors
    /// See [`DerivedIdKey::keyed_id`].
    pub fn keyed(&self, tag: &str, natural_key: &[&[u8]]) -> Result<Uuid, DerivedIdError> {
        self.key.keyed_id(&self.command_id, tag, natural_key)
    }

    /// A content id (see [`DerivedIdKey::content_id`]): independent of the command and consuming
    /// no ordinal.
    ///
    /// # Errors
    /// See [`DerivedIdKey::content_id`].
    pub fn content(&self, tag: &str, natural_key: &[&[u8]]) -> Result<Uuid, DerivedIdError> {
        self.key.content_id(tag, natural_key)
    }

    /// A provider-transaction id (see [`DerivedIdKey::provider_txn_id`]): independent of the command
    /// and consuming no ordinal.
    ///
    /// # Errors
    /// See [`DerivedIdKey::provider_txn_id`].
    pub fn provider_txn_id(
        &self,
        connection_id: &Uuid,
        account_key: &str,
        txn_id: &str,
    ) -> Result<Uuid, DerivedIdError> {
        self.key.provider_txn_id(connection_id, account_key, txn_id)
    }

    /// A file-row id (see [`DerivedIdKey::file_row_id`]): independent of the command and consuming
    /// no ordinal.
    ///
    /// # Errors
    /// See [`DerivedIdKey::file_row_id`].
    pub fn file_row_id(
        &self,
        fingerprint: &FileFingerprint,
        row_ordinal: u32,
    ) -> Result<Uuid, DerivedIdError> {
        self.key.file_row_id(fingerprint, row_ordinal)
    }

    /// How many identifiers this command has minted so far.
    #[must_use]
    pub const fn minted(&self) -> u32 {
        self.next_ordinal
    }

    /// How many more identifiers this command may mint.
    #[must_use]
    pub const fn remaining(&self) -> u32 {
        MAX_ORDINALS - self.next_ordinal
    }
}

#[cfg(test)]
mod tests;
