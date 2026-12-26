//! Strongly typed identifiers, digests, URLs, and protocol values shared across Harutal.
//!
//! Every host identifier is a distinct type so identifiers cannot be mixed accidentally, and
//! serialized forms are canonical (for example `b0` block ids and lowercase SHA-256 hex digests).

use std::fmt;
use std::str::FromStr;

use derive_more::{AsRef, Display, From};
use jiff::{RoundMode, Timestamp, TimestampRound, Unit};
use newtype_uuid::{TypedUuid, TypedUuidKind, TypedUuidTag};
use nutype::nutype;
use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};
use sha2::{Digest as _, Sha256};
use url::Url;

use crate::error::CoreError;

pub use secrecy::SecretString;

/// A SHA-256 digest serialized as exactly 64 lowercase hex characters.
///
/// The value is path-safe (hex only) and is used for content-addressed image blobs and prompt
/// hashes. Deserialization is strict: uppercase hex, the `0x` prefix, wrong lengths, and
/// non-hex characters are rejected.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Sha256Digest([u8; 32]);

impl Sha256Digest {
    /// Hashes arbitrary bytes with SHA-256.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let digest = Sha256::digest(bytes);
        let mut output = [0u8; 32];
        output.copy_from_slice(&digest);
        Self(output)
    }

    /// Wraps an already-computed SHA-256 digest.
    #[must_use]
    pub const fn from_array(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Parses a strict 64-character lowercase hex digest.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidDigest`] when the input is not exactly 64 lowercase hex
    /// characters.
    pub fn from_hex(hex: &str) -> Result<Self, CoreError> {
        if hex.len() != 64 {
            return Err(CoreError::InvalidDigest {
                reason: format!("expected 64 lowercase hex characters, got {}", hex.len()),
            });
        }
        if !hex
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(CoreError::InvalidDigest {
                reason: "digest must contain only lowercase hex characters".to_owned(),
            });
        }
        let mut bytes = [0u8; 32];
        const_hex::decode_to_slice(hex, &mut bytes).map_err(|error| CoreError::InvalidDigest {
            reason: error.to_string(),
        })?;
        Ok(Self(bytes))
    }

    /// Returns the digest as 64 lowercase hex characters.
    #[must_use]
    pub fn to_hex(&self) -> String {
        const_hex::encode(self.0)
    }

    /// Borrows the raw digest bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Consumes the digest and returns the raw bytes.
    #[must_use]
    pub const fn into_bytes(self) -> [u8; 32] {
        self.0
    }
}

impl fmt::Display for Sha256Digest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.to_hex())
    }
}

impl fmt::Debug for Sha256Digest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Sha256Digest({})", self.to_hex())
    }
}

impl Serialize for Sha256Digest {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for Sha256Digest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let hex = String::deserialize(deserializer)?;
        Self::from_hex(&hex).map_err(de::Error::custom)
    }
}

impl FromStr for Sha256Digest {
    type Err = CoreError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        Self::from_hex(input)
    }
}

/// A 0-based, gap-free, monotonically increasing session event sequence number.
#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Display,
    From,
    AsRef,
    Serialize,
    Deserialize,
)]
#[serde(transparent)]
pub struct Seq(pub u64);

/// A 0-based block identifier displayed canonically as `block 0`, `block 1`, `block 2`, and so on.
///
/// Parsing also accepts the legacy `b0` spelling and an omitted space (`block14`). Leading zeros
/// (`block 01`), a missing prefix, non-digits, and values that overflow `u64` are rejected.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Display, From, AsRef)]
#[display("block {}", _0)]
pub struct BlockId(
    /// The 0-based numeric block value.
    pub u64,
);

impl BlockId {
    /// Creates a block identifier from its 0-based numeric value.
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Returns the 0-based numeric value.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    /// Parses a block identifier such as `block 14`, `block14`, or the legacy `b14`.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidBlockId`] when the input is not `block <n>` (or `b<n>`)
    /// followed by a decimal `u64` without leading zeros.
    pub fn parse(input: &str) -> Result<Self, CoreError> {
        let lowered = input.trim().to_ascii_lowercase();
        let digits = lowered
            .strip_prefix("block")
            .or_else(|| lowered.strip_prefix('b'))
            .map(str::trim_start)
            .ok_or_else(|| CoreError::InvalidBlockId {
                reason: format!(
                    "block id `{input}` must look like `block 14` (the legacy `b14` is accepted too)"
                ),
            })?;
        if digits.is_empty() {
            return Err(CoreError::InvalidBlockId {
                reason: "block id is missing its numeric part".to_owned(),
            });
        }
        if digits.len() > 1 && digits.starts_with('0') {
            return Err(CoreError::InvalidBlockId {
                reason: format!("block id `{input}` must not have leading zeros"),
            });
        }
        if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(CoreError::InvalidBlockId {
                reason: format!(
                    "block id `{input}` must contain only decimal digits after `block`"
                ),
            });
        }
        let value = digits
            .parse::<u64>()
            .map_err(|error| CoreError::InvalidBlockId {
                reason: format!("block id `{input}` is out of range: {error}"),
            })?;
        Ok(Self(value))
    }
}

impl FromStr for BlockId {
    type Err = CoreError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        Self::parse(input)
    }
}

impl Serialize for BlockId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for BlockId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let input = String::deserialize(deserializer)?;
        Self::parse(&input).map_err(de::Error::custom)
    }
}

/// An inclusive block range whose invariant `from <= to` holds on construction and deserialization.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct BlockRange {
    /// The first block in the inclusive range.
    pub from: BlockId,
    /// The last block in the inclusive range.
    pub to: BlockId,
}

impl BlockRange {
    /// Creates an inclusive block range.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidBlockRange`] when `from` is after `to`.
    pub fn new(from: BlockId, to: BlockId) -> Result<Self, CoreError> {
        if from > to {
            return Err(CoreError::InvalidBlockRange {
                reason: format!("range start {from} is after end {to}"),
            });
        }
        Ok(Self { from, to })
    }

    /// Returns whether `id` lies inside this inclusive range.
    #[must_use]
    pub const fn contains(&self, id: BlockId) -> bool {
        self.from.0 <= id.0 && id.0 <= self.to.0
    }

    /// Returns whether every block in `other` lies inside this range.
    #[must_use]
    pub const fn contains_range(&self, other: &Self) -> bool {
        self.from.0 <= other.from.0 && other.to.0 <= self.to.0
    }

    /// Returns whether this range shares at least one block with `other`.
    #[must_use]
    pub const fn intersects(&self, other: &Self) -> bool {
        self.from.0 <= other.to.0 && other.from.0 <= self.to.0
    }
}

impl<'de> Deserialize<'de> for BlockRange {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawBlockRange {
            from: BlockId,
            to: BlockId,
        }

        let raw = RawBlockRange::deserialize(deserializer)?;
        Self::new(raw.from, raw.to).map_err(de::Error::custom)
    }
}

macro_rules! host_uuid_id {
    (
        $(#[$kind_meta:meta])*
        $kind:ident,
        $(#[$alias_meta:meta])*
        $alias:ident,
        $tag:literal
    ) => {
        $(#[$kind_meta])*
        #[expect(
            clippy::empty_enums,
            reason = "newtype-uuid marker types must be uninhabited"
        )]
        pub enum $kind {}

        impl TypedUuidKind for $kind {
            fn tag() -> TypedUuidTag {
                const TAG: TypedUuidTag = TypedUuidTag::new($tag);
                TAG
            }
        }

        $(#[$alias_meta])*
        pub type $alias = TypedUuid<$kind>;
    };
}

host_uuid_id!(
    /// Type-level marker for session identifiers.
    SessionIdKind,
    /// A host-generated `UUIDv7` session identifier.
    SessionId,
    "session"
);

host_uuid_id!(
    /// Type-level marker for turn identifiers.
    TurnIdKind,
    /// A host-generated `UUIDv7` turn identifier.
    TurnId,
    "turn"
);

host_uuid_id!(
    /// Type-level marker for step identifiers.
    StepIdKind,
    /// A host-generated `UUIDv7` step identifier.
    StepId,
    "step"
);

host_uuid_id!(
    /// Type-level marker for request identifiers.
    RequestIdKind,
    /// A host-generated `UUIDv7` provider request identifier.
    RequestId,
    "request"
);

host_uuid_id!(
    /// Type-level marker for approval identifiers.
    ApprovalIdKind,
    /// A host-generated `UUIDv7` approval identifier.
    ApprovalId,
    "approval"
);

host_uuid_id!(
    /// Type-level marker for compaction identifiers.
    CompactionIdKind,
    /// A host-generated `UUIDv7` compaction transaction identifier.
    CompactionId,
    "compaction"
);

host_uuid_id!(
    /// Type-level marker for stateful response chain identifiers.
    ChainIdKind,
    /// A host-generated `UUIDv7` stateful response chain identifier.
    ChainId,
    "chain"
);

macro_rules! non_empty_string_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[nutype(
            validate(not_empty),
            derive(
                Debug,
                Clone,
                PartialEq,
                Eq,
                PartialOrd,
                Ord,
                Hash,
                Display,
                AsRef,
                Serialize,
                Deserialize
            )
        )]
        pub struct $name(String);
    };
}

non_empty_string_id!(
    /// A non-empty provider-issued tool call identifier.
    CallId
);
non_empty_string_id!(
    /// A non-empty provider-issued response identifier.
    ResponseId
);
non_empty_string_id!(
    /// A non-empty configured provider identifier.
    ProviderId
);
non_empty_string_id!(
    /// A non-empty configured model identifier.
    ModelId
);
non_empty_string_id!(
    /// A non-empty canonical host tool name such as `fs.read`.
    ToolName
);
non_empty_string_id!(
    /// A non-empty configured reasoning effort level.
    ReasoningLevel
);
non_empty_string_id!(
    /// A non-empty prompt-cache routing key sent as `prompt_cache_key` (ADR 0033).
    ///
    /// Harutal uses the session id so every request in one conversation shares a key.
    PromptCacheKey
);

/// A normalized HTTP(S) base URL used for provider origin identity.
///
/// Only `http` and `https` URLs are accepted. One trailing slash is stripped from non-root paths
/// on construction so `https://api.example.com/v1/` and `https://api.example.com/v1` compare and
/// hash identically. Root paths stay `/` because `url::Url` always serializes an empty HTTP path
/// as `/`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, AsRef)]
pub struct BaseUrl(Url);

impl BaseUrl {
    /// Parses and normalizes an HTTP(S) base URL.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidBaseUrl`] when the input is not a valid `http` or `https`
    /// URL with a host.
    pub fn parse(input: &str) -> Result<Self, CoreError> {
        let url = Url::parse(input).map_err(|error| CoreError::InvalidBaseUrl {
            reason: format!("invalid URL: {error}"),
        })?;
        Self::from_url(url)
    }

    /// Normalizes an already-parsed URL.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidBaseUrl`] when the URL scheme is not `http` or `https` or
    /// the URL has no host.
    pub fn from_url(mut url: Url) -> Result<Self, CoreError> {
        match url.scheme() {
            "http" | "https" => {}
            scheme => {
                return Err(CoreError::InvalidBaseUrl {
                    reason: format!("unsupported URL scheme `{scheme}`; expected http or https"),
                });
            }
        }
        if url.host_str().is_none() {
            return Err(CoreError::InvalidBaseUrl {
                reason: "base URL must include a host".to_owned(),
            });
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(CoreError::InvalidBaseUrl {
                reason: "base URL must not include credentials; use a credential reference instead"
                    .to_owned(),
            });
        }
        let path = url.path();
        if path.len() > 1 && path.ends_with('/') {
            let trimmed = path[..path.len() - 1].to_owned();
            url.set_path(&trimmed);
        }
        Ok(Self(url))
    }

    /// Borrows the normalized underlying URL.
    #[must_use]
    pub const fn as_url(&self) -> &Url {
        &self.0
    }

    /// Returns the normalized URL as a string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// Consumes the base URL and returns the underlying URL.
    #[must_use]
    pub fn into_url(self) -> Url {
        self.0
    }
}

impl fmt::Display for BaseUrl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0.as_str())
    }
}

impl Serialize for BaseUrl {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for BaseUrl {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let input = String::deserialize(deserializer)?;
        Self::parse(&input).map_err(de::Error::custom)
    }
}

impl FromStr for BaseUrl {
    type Err = CoreError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        Self::parse(input)
    }
}

impl TryFrom<Url> for BaseUrl {
    type Error = CoreError;

    fn try_from(url: Url) -> Result<Self, Self::Error> {
        Self::from_url(url)
    }
}

impl From<BaseUrl> for Url {
    fn from(base_url: BaseUrl) -> Self {
        base_url.into_url()
    }
}

/// The OpenAI-compatible wire protocol used for a provider request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiProtocol {
    /// Chat Completions, always stateless.
    ChatCompletions,
    /// Responses, stateless or stateful depending on configuration.
    Responses,
}

impl fmt::Display for ApiProtocol {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::ChatCompletions => "chat_completions",
            Self::Responses => "responses",
        })
    }
}

/// Serde helper that encodes `std::time::Duration` as integer milliseconds.
///
/// Apply it to a field with `#[serde(with = "crate::ids::duration_millis")]`. The field name in
/// event JSON carries the `_ms` suffix.
pub mod duration_millis {
    use std::time::Duration;

    use serde::{Deserializer, Serializer};
    use serde_with::{DeserializeAs as _, DurationMilliSeconds, SerializeAs as _};

    /// Serializes a duration as an integer number of milliseconds.
    ///
    /// # Errors
    ///
    /// Returns a serializer error when the duration cannot be represented.
    pub fn serialize<S>(value: &Duration, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        DurationMilliSeconds::<u64>::serialize_as(value, serializer)
    }

    /// Deserializes an integer number of milliseconds into a duration.
    ///
    /// # Errors
    ///
    /// Returns a deserializer error for negative or overflowing values.
    pub fn deserialize<'de, D>(deserializer: D) -> Result<Duration, D::Error>
    where
        D: Deserializer<'de>,
    {
        DurationMilliSeconds::<u64>::deserialize_as(deserializer)
    }
}

/// A UTC timestamp normalized to exact millisecond precision with canonical RFC 3339 serde.
///
/// [`jiff::Timestamp`] preserves nanoseconds and its default serde emits the minimum number of
/// fractional digits, so direct serde cannot express the session-log contract of UTC RFC 3339
/// with exactly three fractional digits. This wrapper floors any instant to whole milliseconds on
/// construction and deserialization and always serializes as `YYYY-MM-DDTHH:MM:SS.mmmZ`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MillisTimestamp(Timestamp);

impl MillisTimestamp {
    /// Floors a timestamp to exact millisecond precision.
    ///
    /// Sub-millisecond input is rounded down on the timeline (toward the earlier instant),
    /// including before the Unix epoch. The full `jiff::Timestamp` range is preserved.
    #[must_use]
    pub fn new(timestamp: Timestamp) -> Self {
        Self(
            timestamp
                .round(
                    TimestampRound::new()
                        .smallest(Unit::Millisecond)
                        .mode(RoundMode::Trunc),
                )
                .unwrap_or(timestamp),
        )
    }

    /// Returns the normalized underlying timestamp.
    #[must_use]
    pub const fn as_timestamp(self) -> Timestamp {
        self.0
    }

    /// Consumes the wrapper and returns the normalized underlying timestamp.
    #[must_use]
    pub const fn into_timestamp(self) -> Timestamp {
        self.0
    }
}

impl From<Timestamp> for MillisTimestamp {
    fn from(timestamp: Timestamp) -> Self {
        Self::new(timestamp)
    }
}

impl From<MillisTimestamp> for Timestamp {
    fn from(timestamp: MillisTimestamp) -> Self {
        timestamp.into_timestamp()
    }
}

impl fmt::Display for MillisTimestamp {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let timestamp = self.0;
        write!(formatter, "{timestamp:.3}")
    }
}

impl Serialize for MillisTimestamp {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for MillisTimestamp {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let timestamp = Timestamp::deserialize(deserializer)?;
        Ok(Self::new(timestamp))
    }
}

/// Serde helpers that normalize [`Timestamp`] values to exact millisecond precision.
///
/// Apply `#[serde(with = "crate::ids::timestamp_millis")]` to a `jiff::Timestamp` field to
/// floor it on deserialization and serialize it as UTC RFC 3339 with exactly three fractional
/// digits and `Z`. Use [`MillisTimestamp`] when a distinct value type is preferable.
pub mod timestamp_millis {
    use jiff::Timestamp;
    use serde::{Deserialize as _, Deserializer, Serialize as _, Serializer};

    use super::MillisTimestamp;

    /// Floors a timestamp to exact millisecond precision.
    #[must_use]
    pub fn normalize(timestamp: Timestamp) -> Timestamp {
        MillisTimestamp::new(timestamp).into_timestamp()
    }

    /// Formats a timestamp as UTC RFC 3339 with exactly three fractional digits and `Z`.
    #[must_use]
    pub fn format(timestamp: Timestamp) -> String {
        MillisTimestamp::new(timestamp).to_string()
    }

    /// Serializes a timestamp field as normalized UTC RFC 3339 milliseconds.
    ///
    /// # Errors
    ///
    /// Returns a serializer error when the formatted timestamp cannot be serialized.
    pub fn serialize<S>(value: &Timestamp, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        MillisTimestamp::new(*value).serialize(serializer)
    }

    /// Deserializes a timestamp field and floors it to exact millisecond precision.
    ///
    /// # Errors
    ///
    /// Returns a deserializer error when the input is not a valid timestamp string.
    pub fn deserialize<'de, D>(deserializer: D) -> Result<Timestamp, D::Error>
    where
        D: Deserializer<'de>,
    {
        MillisTimestamp::deserialize(deserializer).map(MillisTimestamp::into_timestamp)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::time::Duration;

    use newtype_uuid::GenericUuid as _;
    use serde_json::json;

    use super::*;
    use crate::test_support::{fixed_timestamp, fixed_uuid};

    #[test]
    fn sha256_digest_hashes_known_input() {
        let digest = Sha256Digest::from_bytes(b"");
        assert_eq!(
            digest.to_hex(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            Sha256Digest::from_bytes(b"abc").to_hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(digest.as_bytes().len(), 32);
        assert_eq!(Sha256Digest::from_array(digest.into_bytes()), digest);
        assert_eq!(digest.to_string(), digest.to_hex());
    }

    #[test]
    fn sha256_digest_hex_is_strict_lowercase_64_chars() {
        let hex = "ab".repeat(32);
        let digest = Sha256Digest::from_hex(&hex).unwrap();
        assert_eq!(digest.to_hex(), hex);
        assert_eq!(hex.parse::<Sha256Digest>().unwrap(), digest);
        assert!(Sha256Digest::from_hex(&hex.to_uppercase()).is_err());
        assert!(Sha256Digest::from_hex(&hex[..63]).is_err());
        assert!(Sha256Digest::from_hex(&format!("{hex}0")).is_err());
        assert!(Sha256Digest::from_hex(&format!("0x{}", &hex[2..])).is_err());
        assert!(Sha256Digest::from_hex(&format!("{}zz", &hex[..62])).is_err());
        assert!(Sha256Digest::from_hex(&format!(" {}", &hex[..63])).is_err());
        assert!(Sha256Digest::from_hex("").is_err());
    }

    #[test]
    fn sha256_digest_serde_round_trip_is_strict() {
        let digest = Sha256Digest::from_bytes(b"harutal");
        let json = serde_json::to_string(&digest).unwrap();
        assert_eq!(json, format!("\"{}\"", digest.to_hex()));
        let decoded: Sha256Digest = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, digest);
        assert!(
            serde_json::from_str::<Sha256Digest>(&format!(
                "\"{}\"",
                digest.to_hex().to_uppercase()
            ))
            .is_err()
        );
        assert!(serde_json::from_str::<Sha256Digest>("42").is_err());
    }

    #[test]
    fn sha256_digest_debug_prints_hex() {
        let digest = Sha256Digest::from_bytes(b"");
        let debug = format!("{digest:?}");
        assert!(debug.starts_with("Sha256Digest("));
        assert!(debug.contains(&digest.to_hex()));
    }

    #[test]
    fn seq_is_transparent_zero_based_u64() {
        assert_eq!(Seq::default().0, 0);
        assert_eq!(Seq::from(7).0, 7);
        assert_eq!(Seq(42).to_string(), "42");
        assert!(Seq(1) < Seq(2));
        assert_eq!(serde_json::to_string(&Seq(9)).unwrap(), "9");
        assert_eq!(serde_json::from_str::<Seq>("9").unwrap(), Seq(9));
        let mut values = HashSet::new();
        values.insert(Seq(0));
        assert!(values.contains(&Seq(0)));
    }

    #[test]
    fn block_id_parses_canonical_values() {
        assert_eq!(BlockId::parse("block 0").unwrap(), BlockId::new(0));
        assert_eq!(BlockId::parse("block 1").unwrap(), BlockId::new(1));
        assert_eq!(BlockId::parse("block 12").unwrap(), BlockId::new(12));
        assert_eq!(BlockId::parse("block14").unwrap(), BlockId::new(14));
        assert_eq!(BlockId::parse("Block 14").unwrap(), BlockId::new(14));
        assert_eq!(BlockId::parse("  block 14  ").unwrap(), BlockId::new(14));
        assert_eq!(BlockId::parse("b14").unwrap(), BlockId::new(14));
        assert_eq!(
            BlockId::parse("block 18446744073709551615").unwrap(),
            BlockId::new(u64::MAX)
        );
        assert_eq!("block 42".parse::<BlockId>().unwrap(), BlockId::from(42));
        assert_eq!("b42".parse::<BlockId>().unwrap(), BlockId::from(42));
        assert_eq!(BlockId::new(7).to_string(), "block 7");
        assert_eq!(BlockId::new(7).as_u64(), 7);
        assert_eq!(BlockId::from(3), BlockId::new(3));
        assert_eq!(
            serde_json::to_string(&BlockId::new(3)).unwrap(),
            "\"block 3\""
        );
        assert_eq!(
            serde_json::from_str::<BlockId>("\"block 3\"").unwrap(),
            BlockId::new(3)
        );
        assert_eq!(
            serde_json::from_str::<BlockId>("\"b3\"").unwrap(),
            BlockId::new(3)
        );
    }

    #[test]
    fn block_id_rejects_noncanonical_values() {
        for invalid in [
            "",
            "b",
            "block",
            "0",
            "1",
            "14",
            "block 00",
            "block 01",
            "block 007",
            "block -1",
            "block +1",
            "block 1x",
            "block 0x10",
            "block 18446744073709551616",
            "b00",
            "b01",
            "b-1",
            "b1x",
            "blocks 1",
        ] {
            assert!(
                BlockId::parse(invalid).is_err(),
                "expected {invalid:?} to be rejected"
            );
        }
        assert!(serde_json::from_str::<BlockId>("\"b01\"").is_err());
        assert!(serde_json::from_str::<BlockId>("1").is_err());
    }

    #[test]
    fn block_id_ordering_is_numeric() {
        assert!(BlockId::new(2) < BlockId::new(10));
        assert!(BlockId::new(0) < BlockId::new(1));
        let mut ids = vec![BlockId::new(10), BlockId::new(2), BlockId::new(0)];
        ids.sort();
        assert_eq!(
            ids,
            vec![BlockId::new(0), BlockId::new(2), BlockId::new(10)]
        );
    }

    #[test]
    fn block_range_invariants_and_queries() {
        let range = BlockRange::new(BlockId::new(2), BlockId::new(5)).unwrap();
        assert_eq!(range.from, BlockId::new(2));
        assert_eq!(range.to, BlockId::new(5));
        assert!(BlockRange::new(BlockId::new(3), BlockId::new(3)).is_ok());
        assert!(BlockRange::new(BlockId::new(6), BlockId::new(5)).is_err());

        assert!(!range.contains(BlockId::new(1)));
        assert!(range.contains(BlockId::new(2)));
        assert!(range.contains(BlockId::new(3)));
        assert!(range.contains(BlockId::new(5)));
        assert!(!range.contains(BlockId::new(6)));

        let inner = BlockRange::new(BlockId::new(3), BlockId::new(4)).unwrap();
        let same = BlockRange::new(BlockId::new(2), BlockId::new(5)).unwrap();
        let wider = BlockRange::new(BlockId::new(1), BlockId::new(6)).unwrap();
        let left_overlap = BlockRange::new(BlockId::new(0), BlockId::new(2)).unwrap();
        let right_overlap = BlockRange::new(BlockId::new(5), BlockId::new(7)).unwrap();
        let disjoint = BlockRange::new(BlockId::new(6), BlockId::new(8)).unwrap();

        assert!(range.contains_range(&inner));
        assert!(range.contains_range(&same));
        assert!(!range.contains_range(&wider));
        assert!(!range.contains_range(&left_overlap));

        assert!(range.intersects(&inner));
        assert!(range.intersects(&same));
        assert!(range.intersects(&wider));
        assert!(range.intersects(&left_overlap));
        assert!(range.intersects(&right_overlap));
        assert!(!range.intersects(&disjoint));
        assert!(!disjoint.intersects(&range));
    }

    #[test]
    fn block_range_serde_round_trip_and_validation() {
        let range = BlockRange::new(BlockId::new(0), BlockId::new(3)).unwrap();
        let value = serde_json::to_value(range).unwrap();
        assert_eq!(value, json!({ "from": "block 0", "to": "block 3" }));
        let decoded: BlockRange = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, range);
        assert!(serde_json::from_value::<BlockRange>(json!({ "from": "b4", "to": "b3" })).is_err());
        assert!(
            serde_json::from_value::<BlockRange>(json!({ "from": "b01", "to": "b3" })).is_err()
        );
        assert!(serde_json::from_value::<BlockRange>(json!({ "from": "b0" })).is_err());
        assert_eq!(
            serde_json::from_value::<BlockRange>(json!({ "from": "b0", "to": "b3" })).unwrap(),
            range
        );
    }

    #[test]
    fn host_uuid_ids_are_uuidv7_and_round_trip() {
        let timestamp = uuid::Timestamp::from_unix(uuid::NoContext, 1, 0);
        let session = SessionId::new_v7(timestamp);
        let turn = TurnId::new_v7(timestamp);
        let step = StepId::new_v7(timestamp);
        let request = RequestId::new_v7(timestamp);
        let approval = ApprovalId::new_v7(timestamp);
        let compaction = CompactionId::new_v7(timestamp);
        let chain = ChainId::new_v7(timestamp);
        for id in [
            session.to_string(),
            turn.to_string(),
            step.to_string(),
            request.to_string(),
            approval.to_string(),
            compaction.to_string(),
            chain.to_string(),
        ] {
            assert_eq!(id.len(), 36);
        }
        assert_eq!(session.get_version_num(), 7);
        let encoded = serde_json::to_string(&session).unwrap();
        let decoded: SessionId = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, session);
        assert_eq!(session.to_string(), encoded.trim_matches('"'));
    }

    #[test]
    fn non_empty_string_ids_reject_empty_and_round_trip() {
        assert!(CallId::try_new(String::new()).is_err());
        assert!(ResponseId::try_new(String::new()).is_err());
        assert!(ProviderId::try_new(String::new()).is_err());
        assert!(ModelId::try_new(String::new()).is_err());
        assert!(ToolName::try_new(String::new()).is_err());
        assert!(ReasoningLevel::try_new(String::new()).is_err());

        let call = CallId::try_new("call_1".to_owned()).unwrap();
        assert_eq!(call.to_string(), "call_1");
        assert_eq!(call.as_ref(), "call_1");
        assert_eq!(call.clone().into_inner(), "call_1");
        assert_eq!(serde_json::to_string(&call).unwrap(), "\"call_1\"");
        assert_eq!(serde_json::from_str::<CallId>("\"call_1\"").unwrap(), call);
        assert!(serde_json::from_str::<CallId>("\"\"").is_err());

        let tool = ToolName::try_new("fs.read".to_owned()).unwrap();
        assert_eq!(tool.to_string(), "fs.read");
        let mut tools = std::collections::BTreeMap::new();
        tools.insert(tool.clone(), 1u32);
        assert_eq!(
            tools.get(&ToolName::try_new("fs.read".to_owned()).unwrap()),
            Some(&1)
        );
    }

    #[test]
    fn base_url_normalizes_http_and_https() {
        let with_slash = BaseUrl::parse("https://api.example.com/v1/").unwrap();
        let without_slash = BaseUrl::parse("https://api.example.com/v1").unwrap();
        assert_eq!(with_slash, without_slash);
        assert_eq!(with_slash.to_string(), "https://api.example.com/v1");
        assert_eq!(with_slash.as_str(), "https://api.example.com/v1");

        let root = BaseUrl::parse("https://api.example.com/").unwrap();
        let root_no_slash = BaseUrl::parse("https://api.example.com").unwrap();
        assert_eq!(root, root_no_slash);
        assert_eq!(root.as_str(), "https://api.example.com/");

        let double = BaseUrl::parse("https://api.example.com/v1//").unwrap();
        assert_eq!(double.as_str(), "https://api.example.com/v1/");
        assert_ne!(double, without_slash);

        let http = BaseUrl::parse("http://localhost:8080/").unwrap();
        assert_eq!(http.as_str(), "http://localhost:8080/");

        let mut set = HashSet::new();
        set.insert(with_slash);
        assert!(set.contains(&without_slash));

        let encoded = serde_json::to_string(&root).unwrap();
        assert_eq!(encoded, "\"https://api.example.com/\"");
        assert_eq!(serde_json::from_str::<BaseUrl>(&encoded).unwrap(), root);
    }

    #[test]
    fn base_url_rejects_non_http_and_malformed_urls() {
        for invalid in [
            "",
            "not a url",
            "ftp://example.com",
            "file:///tmp/base",
            "mailto:user@example.com",
            "https://",
            "ws://example.com/v1",
            "https://user:pass@example.com/v1",
            "https://user@example.com/v1",
            "https://:pass@example.com/v1",
        ] {
            assert!(
                BaseUrl::parse(invalid).is_err(),
                "expected {invalid:?} to be rejected"
            );
        }
        assert!(serde_json::from_str::<BaseUrl>("\"ftp://example.com\"").is_err());
        assert!(serde_json::from_str::<BaseUrl>("42").is_err());
    }

    #[test]
    fn api_protocol_serde_and_display() {
        assert_eq!(
            serde_json::to_string(&ApiProtocol::ChatCompletions).unwrap(),
            "\"chat_completions\""
        );
        assert_eq!(
            serde_json::to_string(&ApiProtocol::Responses).unwrap(),
            "\"responses\""
        );
        assert_eq!(ApiProtocol::ChatCompletions.to_string(), "chat_completions");
        assert_eq!(
            serde_json::from_str::<ApiProtocol>("\"responses\"").unwrap(),
            ApiProtocol::Responses
        );
        assert!(serde_json::from_str::<ApiProtocol>("\"chat\"").is_err());
    }

    #[test]
    fn secret_string_debug_is_redacted_and_value_is_explicit() {
        use secrecy::ExposeSecret as _;

        let secret = SecretString::from("super-secret-value".to_owned());
        let debug = format!("{secret:?}");
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains("super-secret-value"));
        assert_eq!(secret.expose_secret(), "super-secret-value");
        let from_str = SecretString::from("another-secret");
        assert_eq!(from_str.expose_secret(), "another-secret");
    }

    #[test]
    fn duration_millis_round_trips_as_integer_milliseconds() {
        #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
        struct Sample {
            #[serde(with = "crate::ids::duration_millis")]
            duration_ms: Duration,
        }

        let sample = Sample {
            duration_ms: Duration::from_millis(1500),
        };
        let encoded = serde_json::to_string(&sample).unwrap();
        assert_eq!(encoded, "{\"duration_ms\":1500}");
        assert_eq!(serde_json::from_str::<Sample>(&encoded).unwrap(), sample);
        assert!(serde_json::from_str::<Sample>("{\"duration_ms\":-1}").is_err());
    }

    #[test]
    fn millis_timestamp_normalizes_sub_millisecond_input_and_formats_exactly() {
        let sub_ms: Timestamp = "2026-01-02T03:04:05.006789123Z".parse().unwrap();
        let normalized = MillisTimestamp::new(sub_ms);
        assert_eq!(
            normalized.to_string(),
            "2026-01-02T03:04:05.006Z",
            "sub-millisecond input floors to exactly three fractional digits"
        );
        assert_eq!(
            normalized.as_timestamp(),
            "2026-01-02T03:04:05.006Z".parse::<Timestamp>().unwrap(),
            "normalized instant is exact milliseconds"
        );
        assert_eq!(
            normalized.as_timestamp().subsec_nanosecond(),
            6_000_000,
            "nanoseconds below one millisecond are cleared"
        );
        assert_eq!(
            MillisTimestamp::new("2026-01-02T03:04:05Z".parse().unwrap()).to_string(),
            "2026-01-02T03:04:05.000Z",
            "whole seconds keep exactly three fractional digits"
        );
        assert_eq!(
            MillisTimestamp::new("2026-01-02T03:04:05.120999Z".parse().unwrap()).to_string(),
            "2026-01-02T03:04:05.120Z",
            "trailing fractional zeros are preserved"
        );
        assert_eq!(
            MillisTimestamp::new("1969-12-31T23:59:59.999999999Z".parse().unwrap()).to_string(),
            "1969-12-31T23:59:59.999Z",
            "pre-epoch sub-millisecond input floors toward the earlier instant"
        );
        assert_eq!(
            MillisTimestamp::new("1969-12-31T23:59:59.9994Z".parse().unwrap()).to_string(),
            "1969-12-31T23:59:59.999Z",
            "pre-epoch fractional milliseconds floor instead of truncating toward zero"
        );
    }

    #[test]
    fn millis_timestamp_normalization_preserves_instant_ordering() {
        let earlier: Timestamp = "2026-01-02T03:04:05.006100Z".parse().unwrap();
        let later: Timestamp = "2026-01-02T03:04:05.006900Z".parse().unwrap();
        assert!(earlier < later, "raw timestamps are ordered");
        assert_eq!(
            MillisTimestamp::new(earlier),
            MillisTimestamp::new(later),
            "sub-millisecond instants in one millisecond collapse deterministically"
        );
        let next_ms: Timestamp = "2026-01-02T03:04:05.007000Z".parse().unwrap();
        assert!(
            MillisTimestamp::new(later).as_timestamp()
                < MillisTimestamp::new(next_ms).as_timestamp(),
            "normalized ordering is monotonic across millisecond boundaries"
        );
        assert_eq!(
            MillisTimestamp::new(Timestamp::MIN)
                .as_timestamp()
                .subsec_nanosecond(),
            0,
            "minimum timestamp normalizes to exact milliseconds"
        );
        assert_eq!(
            MillisTimestamp::new(Timestamp::MAX).to_string(),
            "9999-12-30T22:00:00.999Z",
            "maximum timestamp floors to exact milliseconds"
        );
    }

    #[test]
    fn millis_timestamp_serde_round_trips_and_helper_matches() {
        let sub_ms: Timestamp = "2026-01-02T03:04:05.006789123Z".parse().unwrap();
        let normalized = MillisTimestamp::new(sub_ms);
        let encoded = serde_json::to_string(&normalized).unwrap();
        assert_eq!(
            encoded, "\"2026-01-02T03:04:05.006Z\"",
            "wrapper serializes exactly three fractional digits"
        );
        assert_eq!(
            serde_json::from_str::<MillisTimestamp>(&encoded).unwrap(),
            normalized,
            "wrapper round-trips"
        );
        assert_eq!(
            serde_json::from_str::<MillisTimestamp>("\"2026-01-02T03:04:05.006789123Z\"").unwrap(),
            normalized,
            "wrapper deserialization floors sub-millisecond input"
        );
        assert_eq!(
            serde_json::from_str::<MillisTimestamp>("\"2026-01-02T04:04:05.006789123+01:00\"")
                .unwrap(),
            normalized,
            "wrapper deserialization normalizes offsets to UTC"
        );
        assert!(
            serde_json::from_str::<MillisTimestamp>("\"not-a-timestamp\"").is_err(),
            "invalid timestamp is rejected"
        );
        assert_eq!(
            timestamp_millis::format(sub_ms),
            "2026-01-02T03:04:05.006Z",
            "helper formats exactly three fractional digits"
        );
        assert_eq!(
            timestamp_millis::normalize(sub_ms),
            normalized.as_timestamp(),
            "helper normalizes to exact milliseconds"
        );

        #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
        struct Sample {
            #[serde(with = "crate::ids::timestamp_millis")]
            created_at: Timestamp,
        }

        let sample = Sample { created_at: sub_ms };
        let encoded = serde_json::to_string(&sample).unwrap();
        assert_eq!(
            encoded, "{\"created_at\":\"2026-01-02T03:04:05.006Z\"}",
            "field helper serializes normalized milliseconds"
        );
        let parsed: Sample =
            serde_json::from_str("{\"created_at\":\"2026-01-02T03:04:05.006789123Z\"}").unwrap();
        assert_eq!(
            parsed.created_at,
            normalized.as_timestamp(),
            "field helper deserialization floors sub-millisecond input"
        );
        assert_eq!(
            serde_json::from_str::<Sample>(&encoded).unwrap(),
            Sample {
                created_at: normalized.as_timestamp(),
            },
            "field helper round-trips"
        );
    }

    #[test]
    fn test_support_fixtures_are_usable_with_ids() {
        let timestamp = fixed_timestamp();
        assert_eq!(timestamp.to_string(), "2026-01-02T03:04:05.006Z");
        let raw = fixed_uuid(7);
        let id = SessionId::from_untyped_uuid(raw);
        assert_eq!(id.to_string(), raw.to_string());
    }
}
