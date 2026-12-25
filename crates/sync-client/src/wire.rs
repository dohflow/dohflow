//! The JSON forms of sections 2.2 and 4, read strictly: a value outside its form fails the whole
//! answer. Unknown members are ignored, as 2.2 requires of a response.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde::de::{Deserializer, Error as _, IgnoredAny, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};

use crate::client::{MAX_ENVELOPE_CONTAINER_BYTES, MAX_MANIFEST_IDS};

// Derived struct decoders also accept positional arrays. Forward the actual
// map stream, preserving duplicate-key checks and bounded list decoding.
pub(crate) struct Object<T>(pub T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        object(d).map(Self)
    }
}

fn object<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<T, D::Error> {
    struct Record<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for Record<T> {
        type Value = T;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a JSON object")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
            T::deserialize(serde::de::value::MapAccessDeserializer::new(map))
        }
    }
    d.deserialize_map(Record(std::marker::PhantomData))
}

fn objects<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Vec<T>, D::Error> {
    Vec::<Object<T>>::deserialize(d).map(|items| items.into_iter().map(|item| item.0).collect())
}

/// What `getInfo` advertises (4.1).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Info {
    pub protocol_versions: Vec<u32>,
    pub suites: Vec<u32>,
    #[serde(deserialize_with = "object")]
    pub limits: Limits,
}

/// The operator limits of 7.2.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Limits {
    #[serde(deserialize_with = "decimal")]
    pub max_artifact_bytes: u64,
    pub push_batch_max_envelopes: u64,
    pub pull_page_max_entries: u64,
    #[serde(deserialize_with = "decimal")]
    pub pull_page_max_bytes: u64,
    pub orphan_grace_seconds: u64,
    pub superseded_root_window_seconds: u64,
    #[serde(default, deserialize_with = "advertised_bytes")]
    pub snapshot_single_request_max_bytes: Option<u64>,
    #[serde(default, deserialize_with = "advertised_bytes")]
    pub snapshot_part_max_bytes: Option<u64>,
    #[serde(default, deserialize_with = "advertised_seconds")]
    pub snapshot_upload_expiry_seconds: Option<u64>,
}

fn advertised_bytes<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    decimal(d).map(Some)
}

fn advertised_seconds<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    u64::deserialize(d).map(Some)
}

/// The server's view of a vault (4.2).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct VaultStatus {
    #[serde(deserialize_with = "decimal")]
    pub head_seq: u64,
    #[serde(deserialize_with = "decimal")]
    pub floor_seq: u64,
    #[serde(deserialize_with = "decimal")]
    pub key_epoch: u64,
    #[serde(deserialize_with = "digest")]
    pub membership_head: [u8; 32],
    #[serde(deserialize_with = "decimal")]
    pub membership_version: u64,
    #[serde(deserialize_with = "digest")]
    pub epoch_head: [u8; 32],
    #[serde(deserialize_with = "object")]
    pub latest_snapshot: SnapshotRef,
    #[serde(deserialize_with = "objects")]
    pub devices: Vec<Device>,
    pub fork_count: u64,
    #[serde(deserialize_with = "object")]
    pub usage: Usage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct SnapshotRef {
    #[serde(deserialize_with = "id")]
    pub snapshot_id: [u8; 16],
    #[serde(deserialize_with = "decimal")]
    pub base_seq: u64,
    #[serde(deserialize_with = "decimal")]
    pub key_epoch: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Device {
    #[serde(deserialize_with = "id")]
    pub device_id: [u8; 16],
    #[serde(deserialize_with = "digest")]
    pub device_key_fingerprint: [u8; 32],
    #[serde(deserialize_with = "decimal")]
    pub last_ack_seq: u64,
    pub revoked: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct Usage {
    #[serde(deserialize_with = "decimal")]
    pub ciphertext_bytes: u64,
    #[serde(default, deserialize_with = "optional_decimal")]
    pub ciphertext_bytes_limit: Option<u64>,
}

/// One log object of a page (4.7). The bytes are as received: not yet authenticated.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "EntryWire")]
pub enum LogEntry {
    Envelope {
        seq: u64,
        /// The `DFSY` container.
        container: Vec<u8>,
        artifact_manifest: Vec<[u8; 32]>,
    },
    Epoch {
        position: u64,
        ordinal: u64,
        record_id: [u8; 32],
    },
}

/// The members of both kinds of entry, decoded as they arrive. A tagged enum would first buffer the
/// whole entry, so a list's bound would apply only after all of it had been held.
#[derive(Deserialize)]
struct EntryWire {
    #[serde(rename = "type", deserialize_with = "entry_kind")]
    kind: EntryKind,
    seq: Option<Decimal>,
    envelope: Option<Container>,
    artifact_manifest: Option<Digests>,
    position: Option<Decimal>,
    ordinal: Option<Decimal>,
    epoch_record_id: Option<Digest>,
}

enum EntryKind {
    Envelope,
    Epoch,
}

// A derived enum also accepts externally tagged objects, not just the strings of §4.7.
fn entry_kind<'de, D: Deserializer<'de>>(d: D) -> Result<EntryKind, D::Error> {
    form(d, |text| match text {
        "envelope" => Some(EntryKind::Envelope),
        "epoch" => Some(EntryKind::Epoch),
        _ => None,
    })
}

#[derive(Deserialize)]
struct Decimal(#[serde(deserialize_with = "decimal")] u64);

#[derive(Deserialize)]
struct Digest(#[serde(deserialize_with = "digest")] [u8; 32]);

#[derive(Deserialize)]
struct Digests(#[serde(deserialize_with = "digests")] Vec<[u8; 32]>);

#[derive(Deserialize)]
struct Container(#[serde(deserialize_with = "envelope")] Vec<u8>);

impl TryFrom<EntryWire> for LogEntry {
    type Error = &'static str;

    fn try_from(wire: EntryWire) -> Result<Self, Self::Error> {
        const MISSING: &str = "a log entry lacks a member of its kind";
        Ok(match wire.kind {
            EntryKind::Envelope => Self::Envelope {
                seq: wire.seq.ok_or(MISSING)?.0,
                container: wire.envelope.ok_or(MISSING)?.0,
                artifact_manifest: wire.artifact_manifest.ok_or(MISSING)?.0,
            },
            EntryKind::Epoch => Self::Epoch {
                position: wire.position.ok_or(MISSING)?.0,
                ordinal: wire.ordinal.ok_or(MISSING)?.0,
                record_id: wire.epoch_record_id.ok_or(MISSING)?.0,
            },
        })
    }
}

/// A page of the log, checked to continue the sequence asked for without a gap or a repeat.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullPage {
    pub head_seq: u64,
    pub floor_seq: u64,
    pub has_more: bool,
    pub entries: Vec<LogEntry>,
}

#[derive(Deserialize)]
pub(crate) struct PullWire {
    #[serde(deserialize_with = "decimal")]
    pub head_seq: u64,
    #[serde(deserialize_with = "decimal")]
    pub floor_seq: u64,
    pub has_more: bool,
    #[serde(deserialize_with = "objects")]
    pub entries: Vec<LogEntry>,
    #[serde(default, deserialize_with = "present")]
    pub voids: bool,
}

/// One accepted envelope: its position and the server's opaque result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushResult {
    pub command_id: [u8; 16],
    pub seq: u64,
    pub result_ref: Option<Vec<u8>>,
    /// The index already held it: an exact retry.
    pub duplicate: bool,
}

/// A successful push, one result per envelope in request order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushAccepted {
    pub head_seq: u64,
    pub results: Vec<PushResult>,
}

#[derive(Deserialize)]
pub(crate) struct PushWire {
    #[serde(deserialize_with = "decimal")]
    pub head_seq: u64,
    #[serde(deserialize_with = "objects")]
    pub results: Vec<ResultWire>,
}

#[derive(Deserialize)]
pub(crate) struct ResultWire {
    #[serde(deserialize_with = "id")]
    pub command_id: [u8; 16],
    #[serde(deserialize_with = "decimal")]
    pub seq: u64,
    #[serde(deserialize_with = "result_ref")]
    pub result_ref: Option<Vec<u8>>,
    pub duplicate: bool,
    #[serde(default, deserialize_with = "present")]
    pub void_claims: bool,
}

#[derive(Deserialize)]
pub(crate) struct AcceptedWire {
    #[serde(deserialize_with = "id")]
    pub command_id: [u8; 16],
    #[serde(deserialize_with = "decimal")]
    pub seq: u64,
    #[serde(deserialize_with = "result_ref")]
    pub result_ref: Option<Vec<u8>>,
    #[serde(default, deserialize_with = "present")]
    pub void_claims: bool,
}

/// What a stale push carries (4.6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadMismatch {
    pub head_seq: u64,
    pub floor_seq: u64,
    /// Submitted envelopes the server already held. `duplicate` is true for each.
    pub accepted: Vec<PushResult>,
    /// The log after the request's `base_seq`, bounded as a pull page.
    pub entries: Vec<LogEntry>,
    pub has_more: bool,
    /// The tail is gone: start from the latest snapshot.
    pub snapshot_required: bool,
}

#[derive(Deserialize)]
pub(crate) struct MismatchWire {
    #[serde(deserialize_with = "decimal")]
    pub head_seq: u64,
    #[serde(deserialize_with = "decimal")]
    pub floor_seq: u64,
    #[serde(deserialize_with = "objects")]
    pub accepted: Vec<AcceptedWire>,
    #[serde(deserialize_with = "objects")]
    pub entries: Vec<LogEntry>,
    pub has_more: bool,
    pub snapshot_required: bool,
    #[serde(default, deserialize_with = "present")]
    pub voids: bool,
}

#[derive(Deserialize)]
pub(crate) struct AckWire {
    #[serde(deserialize_with = "decimal")]
    pub last_ack_seq: u64,
}

#[derive(Deserialize)]
pub(crate) struct CodeWire {
    #[serde(deserialize_with = "object")]
    pub error: CodeOnly,
}

#[derive(Deserialize)]
pub(crate) struct CodeOnly {
    pub code: String,
    #[serde(rename = "details", deserialize_with = "object")]
    _details: IgnoredAny,
}

#[derive(Deserialize)]
pub(crate) struct SupportedWire {
    pub supported: Vec<u32>,
}

#[derive(Deserialize)]
pub(crate) struct DetailsWire<D> {
    pub error: Object<Details<D>>,
}

#[derive(Deserialize)]
pub(crate) struct Details<D> {
    pub details: Object<D>,
}

#[derive(Deserialize)]
pub(crate) struct TruncatedWire {
    #[serde(deserialize_with = "object")]
    pub latest_snapshot: SnapshotRef,
}

#[derive(Deserialize)]
pub(crate) struct RejectedWire {
    pub index: usize,
    #[serde(deserialize_with = "optional_id")]
    pub command_id: Option<[u8; 16]>,
    #[serde(deserialize_with = "optional_decimal")]
    pub accepted_seq: Option<u64>,
}

#[derive(Deserialize)]
pub(crate) struct MissingWire {
    pub index: usize,
    #[serde(deserialize_with = "decimal")]
    pub key_epoch: u64,
    #[serde(deserialize_with = "digests")]
    pub missing: Vec<[u8; 32]>,
}

#[derive(Serialize)]
pub(crate) struct PushBody {
    pub base_seq: String,
    pub envelopes: Vec<EnvelopeBody>,
}

#[derive(Serialize)]
pub(crate) struct EnvelopeBody {
    pub envelope: String,
    pub artifact_manifest: Vec<String>,
}

#[derive(Serialize)]
pub(crate) struct AckBody {
    pub seq: String,
}

pub(crate) fn encode_base64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub(crate) fn encode_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn encode_id(id: &[u8; 16]) -> String {
    uuid::Uuid::from_bytes(*id).hyphenated().to_string()
}

/// `0|[1-9][0-9]*` within `u64`. Every integer read here is unsigned.
fn parse_decimal(text: &str) -> Option<u64> {
    let canonical = text == "0" || !text.starts_with('0');
    if !canonical || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn parse_digest(text: &str) -> Option<[u8; 32]> {
    let nibble = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    };
    let text = text.as_bytes();
    if text.len() != 64 {
        return None;
    }
    let mut out = [0; 32];
    let (pairs, _) = text.as_chunks::<2>();
    for (byte, pair) in out.iter_mut().zip(pairs) {
        *byte = (nibble(pair[0])? << 4) | nibble(pair[1])?;
    }
    Some(out)
}

/// Lowercase hyphenated text only.
fn parse_id(text: &str) -> Option<[u8; 16]> {
    let id = uuid::Uuid::try_parse(text).ok()?;
    (id.hyphenated().to_string() == text).then(|| id.into_bytes())
}

/// Reads a string where it lies, so that an over-long one is refused without first being copied.
struct Text<F>(F);

impl<T, F: FnOnce(&str) -> Option<T>> Visitor<'_> for Text<F> {
    type Value = T;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a string in its form")
    }

    fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<T, E> {
        (self.0)(text).ok_or_else(|| E::custom("value outside its form"))
    }
}

pub(crate) fn form<'de, D: Deserializer<'de>, T>(
    deserializer: D,
    parse: impl FnOnce(&str) -> Option<T>,
) -> Result<T, D::Error> {
    deserializer.deserialize_str(Text(parse))
}

fn optional_form<'de, D: Deserializer<'de>, T>(
    deserializer: D,
    parse: impl FnOnce(&str) -> Option<T>,
) -> Result<Option<T>, D::Error> {
    Option::<String>::deserialize(deserializer)?
        .map(|text| parse(&text).ok_or_else(|| D::Error::custom("value outside its form")))
        .transpose()
}

pub(crate) fn decimal<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    form(d, parse_decimal)
}

fn optional_decimal<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    optional_form(d, parse_decimal)
}

pub(crate) fn digest<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
    form(d, parse_digest)
}

/// A list of at most `max_artifact_manifest_ids` digests, refused at the first one over.
struct DigestList;

impl<'de> Visitor<'de> for DigestList {
    type Value = Vec<[u8; 32]>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a list of digests")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut ids = Vec::new();
        while let Some(Digest(id)) = seq.next_element()? {
            if ids.len() == MAX_MANIFEST_IDS {
                return Err(serde::de::Error::custom("an id list is over its maximum"));
            }
            ids.push(id);
        }
        Ok(ids)
    }
}

fn digests<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<[u8; 32]>, D::Error> {
    d.deserialize_seq(DigestList)
}

pub(crate) fn id<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 16], D::Error> {
    form(d, parse_id)
}

fn optional_id<'de, D: Deserializer<'de>>(d: D) -> Result<Option<[u8; 16]>, D::Error> {
    optional_form(d, parse_id)
}

/// An envelope over the protocol maximum is refused before it is decoded.
fn envelope<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
    form(d, |text| {
        let longest = (MAX_ENVELOPE_CONTAINER_BYTES * 4).div_ceil(3);
        if text.len() > longest {
            return None;
        }
        URL_SAFE_NO_PAD.decode(text).ok()
    })
}

/// An opaque result of 1 to 64 bytes, or null.
fn result_ref<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<u8>>, D::Error> {
    optional_form(d, |text| {
        let bytes = URL_SAFE_NO_PAD.decode(text).ok()?;
        (1..=sync_core::accepted::MAX_RESULT_REF)
            .contains(&bytes.len())
            .then_some(bytes)
    })
}

/// True when the member is there at all, even as `null`.
pub(crate) fn present<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    IgnoredAny::deserialize(d).map(|_| true)
}
