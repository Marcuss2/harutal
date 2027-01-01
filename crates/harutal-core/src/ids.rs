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

/// A reference to one original `user/message` event by its 0-based event sequence number.
///
/// Block ids and user-message refs are distinct address spaces: a user message is never given a
/// synthetic `block N` id (ADR 0046).
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, From, AsRef, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct UserMessageRef(
    /// The 0-based `user/message` event sequence number.
    pub Seq,
);

impl UserMessageRef {
    /// Creates a user-message reference from an event sequence.
    #[must_use]
    pub const fn new(seq: Seq) -> Self {
        Self(seq)
    }

    /// Returns the referenced event sequence.
    #[must_use]
    pub const fn seq(self) -> Seq {
        self.0
    }
}

impl fmt::Display for UserMessageRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "user seq {}", self.0.0)
    }
}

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

host_uuid_id!(
    /// Type-level marker for Swarm Board post identifiers.
    SwarmPostIdKind,
    /// A host-generated `UUIDv7` identifier for one Swarm Board post (ADR 0049).
    SwarmPostId,
    "swarm_post"
);

host_uuid_id!(
    /// Type-level marker for skill suggestion identifiers.
    SkillSuggestionIdKind,
    /// A host-generated `UUIDv7` pending skill-suggestion identifier.
    SkillSuggestionId,
    "skill_suggestion"
);

host_uuid_id!(
    /// Type-level marker for skill Trash identifiers.
    SkillTrashIdKind,
    /// A host-generated `UUIDv7` skill Trash entry identifier.
    SkillTrashId,
    "skill_trash"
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
/// A trimmed, non-empty model reference passed by callers (display name, `provider/display_name`,
/// or wire model id) before resolution to a configured `(ProviderId, ModelId)`.
#[nutype(
    sanitize(trim),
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
pub struct ModelSelector(String);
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

/// Strictly positive duration serialized as integer milliseconds (`>= 1 ms`).
///
/// Rejects `0` at construction and deserialization so timeouts cannot silently expire immediately.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PositiveDuration(std::num::NonZeroU64);

impl PositiveDuration {
    /// Creates a positive duration from a non-zero millisecond count.
    #[must_use]
    pub const fn from_millis(millis: std::num::NonZeroU64) -> Self {
        Self(millis)
    }

    /// Creates a positive duration from a raw millisecond count, rejecting `0`.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidDuration`] when `millis == 0`.
    pub fn try_from_millis(millis: u64) -> Result<Self, CoreError> {
        std::num::NonZeroU64::new(millis)
            .map(Self)
            .ok_or_else(|| CoreError::InvalidDuration {
                reason: "duration must be at least 1 ms".to_owned(),
            })
    }

    /// Converts a [`std::time::Duration`] into a [`PositiveDuration`], rejecting zero or overflow.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidDuration`] when the millisecond length is `0` or exceeds `u64::MAX`.
    pub fn try_from_duration(duration: std::time::Duration) -> Result<Self, CoreError> {
        let millis = u64::try_from(duration.as_millis()).map_err(|_overflow| {
            CoreError::InvalidDuration {
                reason: "duration exceeds u64 milliseconds".to_owned(),
            }
        })?;
        Self::try_from_millis(millis)
    }

    /// Returns the non-zero millisecond count.
    #[must_use]
    pub const fn as_millis(self) -> std::num::NonZeroU64 {
        self.0
    }

    /// Converts back into a [`std::time::Duration`].
    #[must_use]
    pub const fn as_duration(self) -> std::time::Duration {
        std::time::Duration::from_millis(self.0.get())
    }
}

impl fmt::Display for PositiveDuration {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}ms", self.0)
    }
}

impl From<PositiveDuration> for std::time::Duration {
    fn from(value: PositiveDuration) -> Self {
        value.as_duration()
    }
}

#[cfg(test)]
mod tests;
