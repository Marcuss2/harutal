//! Provider-neutral requests, capabilities, history, and stream contracts.
//!
//! Harutal v1 supports only OpenAI-compatible Chat Completions and Responses. The protocol
//! types here make invalid combinations (such as Chat Completions with stateful continuation)
//! unrepresentable.

use std::collections::HashSet;
use std::fmt;
use std::num::NonZeroU64;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::compaction::{CONTEXT_WINDOW_BASELINE, DEFAULT_OUTPUT_LIMIT_TOKENS};
use crate::content::{AssistantPart, OriginIdentity, ProviderItem, UserContentPart};
use crate::error::CoreError;
use crate::ids::{
    BaseUrl, BlockRange, CallId, ModelId, PromptCacheKey, ProviderId, ReasoningLevel, ResponseId,
    SessionId,
};
use crate::tools::{OuterRunCodeCall, RunCodeArgs};

pub use crate::ids::ApiProtocol;

/// The only tool mode advertised to the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireToolMode {
    /// Static `run_code` schema with `parallel_tool_calls: false`.
    CodeMode,
    /// Complete-compaction summarizer: no tools are advertised.
    None,
}

/// The wire protocol for one request. Chat Completions is always stateless.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "api", rename_all = "snake_case")]
pub enum RequestProtocol {
    /// OpenAI-compatible Chat Completions (always stateless).
    ChatCompletions,
    /// OpenAI-compatible Responses, either stateless or explicitly stateful.
    Responses {
        /// Response state mode for the Responses request.
        state: ResponsesRequestState,
    },
}

/// State mode for a Responses request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResponsesRequestState {
    /// Send `store: false` and the full projected history.
    Stateless,
    /// Send `store: true`; continue a chain when a previous response id is present.
    Stateful {
        /// Previous accepted response id for chain continuation, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous_response_id: Option<ResponseId>,
    },
}

/// Source of a resolved capability value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provenance {
    /// Conservative fallback default for an unknown model.
    Default,
    /// Provider-reported discovery metadata.
    Discovered,
    /// Explicit user override.
    User,
}

/// A resolved capability value together with its provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolved<T> {
    /// The resolved value.
    pub value: T,
    /// Where the value came from.
    pub provenance: Provenance,
}

impl<T> Resolved<T> {
    /// Creates a resolved value with an explicit provenance.
    pub fn new(value: T, provenance: Provenance) -> Self {
        Self { value, provenance }
    }

    /// Creates a conservative fallback value with `Provenance::Default`.
    pub fn fallback(value: T) -> Self {
        Self {
            value,
            provenance: Provenance::Default,
        }
    }
}

/// Whether a route requires a specific replay carrier to be present in projected history.
///
/// Replay itself is always on: whenever a stored provider item exists for the current origin
/// and an untouched block, the adapters send it back. This capability only selects pre-HTTP
/// validation for routes where a missing carrier is a provider request error (ADR 0040).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ReasoningReplayRequirement {
    /// No preflight requirement; send whatever replay items exist.
    #[default]
    None,
    /// Chat Completions thinking-with-tools routes require non-empty `reasoning_content` on
    /// every projected prior assistant turn.
    ReasoningContent,
    /// Chat Completions routes require opaque extras on the first tool call of each assistant
    /// step in the current turn.
    ToolCallSignature,
}

impl ReasoningReplayRequirement {
    /// Returns the canonical lowercase TOML/serde string value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::ReasoningContent => "reasoning_content",
            Self::ToolCallSignature => "tool_call_signature",
        }
    }
}

impl fmt::Display for ReasoningReplayRequirement {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Serialize for ReasoningReplayRequirement {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ReasoningReplayRequirement {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl serde::de::Visitor<'_> for Visitor {
            type Value = ReasoningReplayRequirement;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter
                    .write_str("none, reasoning_content, tool_call_signature, or a legacy boolean")
            }

            fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
                Ok(if value {
                    ReasoningReplayRequirement::ReasoningContent
                } else {
                    ReasoningReplayRequirement::None
                })
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                match value {
                    "none" => Ok(ReasoningReplayRequirement::None),
                    "reasoning_content" => Ok(ReasoningReplayRequirement::ReasoningContent),
                    "tool_call_signature" => Ok(ReasoningReplayRequirement::ToolCallSignature),
                    other => Err(E::unknown_variant(
                        other,
                        &["none", "reasoning_content", "tool_call_signature"],
                    )),
                }
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// A provider and model route reference.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModelRef {
    /// Provider configuration key.
    pub provider: ProviderId,
    /// Wire model id.
    pub model: ModelId,
}

/// Reasoning capability for one model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReasoningCapability {
    /// The model does not support reasoning effort levels.
    Unsupported,
    /// The model supports an ordered, non-empty set of unique levels.
    Supported {
        /// Ordered reasoning levels accepted by the model.
        levels: Vec<ReasoningLevel>,
        /// Default level when the agent does not choose one; must be in `levels`.
        default: Option<ReasoningLevel>,
    },
}

impl ReasoningCapability {
    /// Returns the unsupported capability.
    #[must_use]
    pub fn unsupported() -> Self {
        Self::Unsupported
    }

    /// Creates a supported capability and validates its levels and default.
    ///
    /// # Errors
    ///
    /// Returns `CoreError::InvalidReasoningCapability` when `levels` is empty, contains
    /// duplicates, or `default` is not present in `levels`.
    pub fn supported(
        levels: Vec<ReasoningLevel>,
        default: Option<ReasoningLevel>,
    ) -> Result<Self, CoreError> {
        let capability = Self::Supported { levels, default };
        capability.validate()?;
        Ok(capability)
    }

    /// Validates that supported levels are non-empty and unique and that the default is a member.
    ///
    /// # Errors
    ///
    /// Returns `CoreError::InvalidReasoningCapability` for an empty or duplicate level set or a
    /// default level that is not in `levels`.
    pub fn validate(&self) -> Result<(), CoreError> {
        match self {
            Self::Unsupported => Ok(()),
            Self::Supported { levels, default } => {
                if levels.is_empty() {
                    return Err(CoreError::InvalidReasoningCapability {
                        reason: "reasoning levels must not be empty".to_owned(),
                    });
                }
                let mut seen = HashSet::new();
                for level in levels {
                    if !seen.insert(level) {
                        return Err(CoreError::InvalidReasoningCapability {
                            reason: "reasoning levels must be unique".to_owned(),
                        });
                    }
                }
                if let Some(default) = default
                    && !levels.contains(default)
                {
                    return Err(CoreError::InvalidReasoningCapability {
                        reason: "default reasoning level must be present in levels".to_owned(),
                    });
                }
                Ok(())
            }
        }
    }

    /// Returns whether a reasoning level is supported.
    #[must_use]
    pub fn supports(&self, level: &ReasoningLevel) -> bool {
        match self {
            Self::Unsupported => false,
            Self::Supported { levels, .. } => levels.contains(level),
        }
    }

    /// Returns the supported levels, or an empty slice when unsupported.
    #[must_use]
    pub fn levels(&self) -> &[ReasoningLevel] {
        match self {
            Self::Unsupported => &[],
            Self::Supported { levels, .. } => levels,
        }
    }

    /// Returns the configured default level, if any.
    #[must_use]
    pub fn default_level(&self) -> Option<&ReasoningLevel> {
        match self {
            Self::Unsupported => None,
            Self::Supported { default, .. } => default.as_ref(),
        }
    }
}

/// Wire shape for `ReasoningCapability` matching the config `reasoning` table.
#[derive(Serialize, Deserialize)]
struct ReasoningCapabilityWire {
    supported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    levels: Option<Vec<ReasoningLevel>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    default: Option<ReasoningLevel>,
}

impl Serialize for ReasoningCapability {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let wire = match self {
            Self::Unsupported => ReasoningCapabilityWire {
                supported: false,
                levels: None,
                default: None,
            },
            Self::Supported { levels, default } => ReasoningCapabilityWire {
                supported: true,
                levels: Some(levels.clone()),
                default: default.clone(),
            },
        };
        wire.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ReasoningCapability {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = ReasoningCapabilityWire::deserialize(deserializer)?;
        if !wire.supported {
            return Ok(Self::Unsupported);
        }
        let levels = wire.levels.unwrap_or_default();
        Self::supported(levels, wire.default).map_err(serde::de::Error::custom)
    }
}

/// Resolved capabilities for one model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCapabilities {
    /// Context window `W` (fallback 1,000,000).
    pub context_window: Resolved<NonZeroU64>,
    /// Maximum output tokens (fallback 128,000).
    pub max_output_tokens: Resolved<NonZeroU64>,
    /// Whether the model supports tool calling (required to be true in v1).
    pub tool_calling: Resolved<bool>,
    /// Whether the model accepts image input (default false).
    pub image_input: Resolved<bool>,
    /// Reasoning capability (default unsupported).
    pub reasoning: Resolved<ReasoningCapability>,
    /// Preflight replay requirement (default none; never inferred from provider or model names).
    pub reasoning_replay: Resolved<ReasoningReplayRequirement>,
}

impl ModelCapabilities {
    /// Returns the conservative fallback capabilities for an unknown model.
    #[must_use]
    pub fn conservative_fallback() -> Self {
        Self {
            context_window: Resolved::fallback(nonzero_or_min(CONTEXT_WINDOW_BASELINE)),
            max_output_tokens: Resolved::fallback(nonzero_or_min(DEFAULT_OUTPUT_LIMIT_TOKENS)),
            tool_calling: Resolved::fallback(true),
            image_input: Resolved::fallback(false),
            reasoning: Resolved::fallback(ReasoningCapability::Unsupported),
            reasoning_replay: Resolved::fallback(ReasoningReplayRequirement::None),
        }
    }

    /// Clamps a requested output reserve to the model's maximum output tokens.
    #[must_use]
    pub fn effective_output_limit(&self, requested: NonZeroU64) -> NonZeroU64 {
        requested.min(self.max_output_tokens.value)
    }

    /// Returns whether the effective context window is below the 1,000,000-token baseline.
    #[must_use]
    pub fn context_window_below_baseline(&self) -> bool {
        self.context_window.value.get() < CONTEXT_WINDOW_BASELINE
    }
}

/// Converts a constant token count into `NonZeroU64` without panicking.
fn nonzero_or_min(value: u64) -> NonZeroU64 {
    match NonZeroU64::new(value) {
        Some(nonzero) => nonzero,
        None => NonZeroU64::MIN,
    }
}

/// One item in the projected model history.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HistoryItem {
    /// Pinned project instructions (`AGENTS.md` chain) placed after system prompt and tools.
    ProjectInstructions {
        /// Rendered instruction text without the host tag.
        text: String,
    },
    /// A non-shadowed user message.
    User {
        /// Ordered text and image parts.
        content: Vec<UserContentPart>,
    },
    /// A completed assistant message with its block-scoped provider items and outer calls.
    Assistant {
        /// Ordered text and reasoning parts.
        content: Vec<AssistantPart>,
        /// Opaque non-tool-call provider items valid for this block.
        provider_items: Vec<ProviderItem>,
        /// Outer `run_code` calls committed in this step.
        tool_calls: Vec<OuterRunCodeCall>,
    },
    /// A model-visible outer `run_code` result, already truncated and footered.
    ToolResult {
        /// Outer call id this result answers.
        call_id: CallId,
        /// Truncated result text including any frozen block footer.
        content: String,
        /// Host runtime or reminder suffixes to append after truncation and footer.
        suffix_notices: Vec<String>,
    },
    /// A live compaction summary with its immutable host tag.
    CompactedSummary {
        /// Original block range folded into the summary.
        block_range: BlockRange,
        /// Summary body text.
        text: String,
        /// Bare host tag such as `[summary b0-b39]`.
        tag: String,
    },
    /// A host runtime reset notice.
    RuntimeNotice {
        /// Notice text without the host tag.
        text: String,
    },
}

/// A provider-neutral generation request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GenerateRequest {
    /// Origin identity used to filter opaque provider items.
    pub origin: OriginIdentity,
    /// Wire protocol and state mode.
    pub protocol: RequestProtocol,
    /// Rendered system prompt (harness + agent prompt + generated SDK).
    pub system: String,
    /// Projected history (or the new delta when continuing a stateful chain).
    pub history: Vec<HistoryItem>,
    /// Tool mode advertised to the model.
    pub tool_mode: WireToolMode,
    /// Requested reasoning level, validated against the model capability.
    pub reasoning: Option<ReasoningLevel>,
    /// Requested output token limit (clamped to the model maximum).
    pub output_limit: NonZeroU64,
    /// Stable per-conversation prompt-cache routing key, sent only when the provider opts in
    /// (`providers.<name>.prompt_cache_key = true`; ADR 0033).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<PromptCacheKey>,
    /// Host session identifier for the conversation this request belongs to.
    ///
    /// Base-URL overrides that require a stable per-conversation routing id (the `OpenCode`
    /// `x-opencode-session` header, ADR 0039) derive it from this value; it is never sent as
    /// a wire field on its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
}

/// Exact provider-reported token usage for one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UsageStats {
    /// Prompt input tokens reported by the provider.
    pub input_tokens: u64,
    /// Completion output tokens reported by the provider.
    pub output_tokens: u64,
    /// Reasoning tokens reported by the provider, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    /// Cached input tokens reported by the provider, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
}

impl UsageStats {
    /// Returns total non-cached-adjusted token spend (`input_tokens + output_tokens`), saturating on overflow.
    #[must_use]
    pub const fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    /// Returns the saturating sum of two usage records, combining optional telemetry only when
    /// either side reported it (`None` stays `None` only when both are `None`).
    #[must_use]
    pub fn saturating_add(self, other: Self) -> Self {
        let reasoning_tokens = match (self.reasoning_tokens, other.reasoning_tokens) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0).saturating_add(b.unwrap_or(0))),
        };
        let cached_input_tokens = match (self.cached_input_tokens, other.cached_input_tokens) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0).saturating_add(b.unwrap_or(0))),
        };
        Self {
            input_tokens: self.input_tokens.saturating_add(other.input_tokens),
            output_tokens: self.output_tokens.saturating_add(other.output_tokens),
            reasoning_tokens,
            cached_input_tokens,
        }
    }
}

/// Terminal finish reason for a completed response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    /// Normal completion.
    Stop,
    /// Output token limit reached.
    Length,
    /// The model requested one or more tool calls.
    ToolCalls,
    /// Content was filtered by the provider.
    ContentFilter,
}

/// One event emitted by a provider stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum StreamEvent {
    /// Provisional assistant text delta.
    TextDelta(String),
    /// Provisional reasoning delta.
    ReasoningDelta(String),
    /// A `run_code` tool call started.
    ToolCallStart {
        /// Provider call id.
        id: CallId,
    },
    /// A chunk of tool-call argument JSON.
    ToolCallArgsDelta {
        /// Provider call id.
        id: CallId,
        /// Raw argument JSON fragment.
        delta: String,
    },
    /// A `run_code` tool call completed with validated typed arguments.
    ToolCallDone {
        /// Provider call id.
        id: CallId,
        /// Validated `run_code` arguments.
        args: RunCodeArgs,
    },
    /// An opaque non-tool-call provider output item.
    ItemDone(ProviderItem),
    /// Exact provider usage.
    Usage(UsageStats),
    /// The response completed normally.
    Completed {
        /// Terminal finish reason.
        finish_reason: FinishReason,
        /// Response id, present only for a completed Responses response.
        response_id: Option<ResponseId>,
    },
    /// The response ended incomplete.
    Incomplete {
        /// Provider-provided incomplete reason.
        reason: String,
    },
    /// The stream failed with a normalized provider error.
    Failed(ProviderError),
}

/// A standard-Rust stream of `StreamEvent` values with no async-runtime dependency.
pub trait EventStream: Send {
    /// Polls the next stream event.
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<StreamEvent>>;
}

/// Normalized provider error categories.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderErrorKind {
    /// Authentication or authorization failure.
    Auth,
    /// Model or endpoint not found.
    NotFound,
    /// A stateful Responses continuation referenced an unknown or expired previous response.
    ///
    /// The session actor, not the wire client, rebuilds a full projected history before its
    /// single permitted chain-restart request.
    ExpiredPreviousResponseId,
    /// The provider explicitly rejected stateful Responses parameters (`store` or
    /// `previous_response_id`) as unsupported.
    StatefulUnsupported,
    /// Invalid request payload or parameters.
    InvalidRequest,
    /// Content policy or refusal.
    ContentPolicy,
    /// Rate limited, optionally carrying a provider retry-after delay.
    RateLimit {
        /// Parsed retry-after delay, if the provider supplied one.
        #[serde(
            default,
            rename = "retry_after_ms",
            skip_serializing_if = "Option::is_none",
            with = "retry_after_ms"
        )]
        retry_after: Option<Duration>,
    },
    /// Server error (5xx).
    Server,
    /// Provider overloaded.
    Overload,
    /// Context window overflow.
    ContextOverflow,
    /// Stream ended without a terminal event.
    StreamInterrupted,
    /// Malformed provider payload, unknown tool, or invalid tool arguments.
    Parse,
    /// Request cancelled by Stop.
    Cancelled,
    /// Request timed out.
    Timeout,
    /// Model capability mismatch (for example images on a text-only model).
    CapabilityMismatch,
}

/// Serializes an optional duration as integer milliseconds.
mod retry_after_ms {
    use std::time::Duration;

    use serde::Deserialize as _;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        value: &Option<Duration>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(duration) => {
                let millis = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
                serializer.serialize_some(&millis)
            }
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Duration>, D::Error> {
        let millis = Option::<u64>::deserialize(deserializer)?;
        Ok(millis.map(Duration::from_millis))
    }
}

impl ProviderErrorKind {
    /// Returns the provider retry-after delay for rate-limit errors.
    #[must_use]
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::RateLimit { retry_after } => *retry_after,
            _ => None,
        }
    }

    /// Returns whether this error class is transient and may be retried before any output.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::Server | Self::Overload | Self::RateLimit { .. } | Self::Timeout
        )
    }
}

impl fmt::Display for ProviderErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Auth => "auth",
            Self::NotFound => "not_found",
            Self::ExpiredPreviousResponseId => "expired_previous_response_id",
            Self::StatefulUnsupported => "stateful_unsupported",
            Self::InvalidRequest => "invalid_request",
            Self::ContentPolicy => "content_policy",
            Self::RateLimit { .. } => "rate_limit",
            Self::Server => "server",
            Self::Overload => "overload",
            Self::ContextOverflow => "context_overflow",
            Self::StreamInterrupted => "stream_interrupted",
            Self::Parse => "parse",
            Self::Cancelled => "cancelled",
            Self::Timeout => "timeout",
            Self::CapabilityMismatch => "capability_mismatch",
        };
        f.write_str(name)
    }
}

/// A normalized, redacted provider error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderError {
    /// Normalized error category.
    pub kind: ProviderErrorKind,
    /// Redacted human-readable message.
    pub message: String,
    /// HTTP status code, when the failure came from an HTTP response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    /// Provider-assigned request id, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_request_id: Option<String>,
}

impl ProviderError {
    /// Creates a provider error with no HTTP status or provider request id.
    #[must_use]
    pub fn new(kind: ProviderErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            status_code: None,
            provider_request_id: None,
        }
    }

    /// Sets the HTTP status code.
    #[must_use]
    pub fn with_status_code(mut self, status_code: u16) -> Self {
        self.status_code = Some(status_code);
        self
    }

    /// Sets the provider request id.
    #[must_use]
    pub fn with_provider_request_id(mut self, provider_request_id: impl Into<String>) -> Self {
        self.provider_request_id = Some(provider_request_id.into());
        self
    }

    /// Returns whether this error class is transient and may be retried before any output.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        self.kind.is_transient()
    }

    /// Returns the provider retry-after delay for rate-limit errors.
    #[must_use]
    pub fn retry_after(&self) -> Option<Duration> {
        self.kind.retry_after()
    }

    /// Returns the serializable, log-safe summary of this error.
    #[must_use]
    pub fn summary(&self) -> ProviderErrorSummary {
        ProviderErrorSummary {
            kind: self.kind.clone(),
            message: self.message.clone(),
            status_code: self.status_code,
            provider_request_id: self.provider_request_id.clone(),
        }
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "provider error ({})", self.kind)?;
        if let Some(status_code) = self.status_code {
            write!(f, " status {status_code}")?;
        }
        write!(f, ": {}", self.message)
    }
}

impl std::error::Error for ProviderError {}

/// Log-safe summary of a `ProviderError` recorded in session events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderErrorSummary {
    /// Normalized error category.
    pub kind: ProviderErrorKind,
    /// Redacted human-readable message.
    pub message: String,
    /// HTTP status code, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    /// Provider-assigned request id, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_request_id: Option<String>,
}

impl From<&ProviderError> for ProviderErrorSummary {
    fn from(error: &ProviderError) -> Self {
        error.summary()
    }
}

impl From<ProviderError> for ProviderErrorSummary {
    fn from(error: ProviderError) -> Self {
        Self {
            kind: error.kind,
            message: error.message,
            status_code: error.status_code,
            provider_request_id: error.provider_request_id,
        }
    }
}

/// Core-owned description of a model discovery request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelDiscoveryRequest {
    /// Provider configuration key.
    pub provider: ProviderId,
    /// Normalized provider base URL.
    pub base_url: BaseUrl,
    /// Explicit wire protocol for the provider.
    pub api: ApiProtocol,
}

/// One model reported by an explicit `GET /models` discovery call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredModel {
    /// Wire model id.
    pub id: ModelId,
    /// Provider-reported context window, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<NonZeroU64>,
    /// Provider-reported maximum output tokens, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<NonZeroU64>,
    /// Provider-reported tool-calling capability, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calling: Option<bool>,
    /// Provider-reported image-input capability, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_input: Option<bool>,
    /// Provider-reported reasoning capability, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningCapability>,
    /// Provider-reported replay requirement, if present. Legacy booleans map `true` to
    /// `reasoning_content` and `false` to `none`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_replay: Option<ReasoningReplayRequirement>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nonzero(value: u64) -> NonZeroU64 {
        NonZeroU64::new(value).unwrap()
    }

    fn level(name: &str) -> ReasoningLevel {
        ReasoningLevel::try_new(name).unwrap()
    }

    #[test]
    fn conservative_capability_fallbacks_match_the_baseline() {
        let caps = ModelCapabilities::conservative_fallback();
        assert_eq!(caps.context_window.value.get(), 1_000_000);
        assert_eq!(caps.context_window.provenance, Provenance::Default);
        assert_eq!(caps.max_output_tokens.value.get(), 128_000);
        assert_eq!(caps.max_output_tokens.provenance, Provenance::Default);
        assert!(caps.tool_calling.value);
        assert_eq!(caps.tool_calling.provenance, Provenance::Default);
        assert!(!caps.image_input.value);
        assert_eq!(caps.image_input.provenance, Provenance::Default);
        assert_eq!(caps.reasoning.value, ReasoningCapability::Unsupported);
        assert_eq!(caps.reasoning.provenance, Provenance::Default);
        assert_eq!(
            caps.reasoning_replay.value,
            ReasoningReplayRequirement::None
        );
        assert_eq!(caps.reasoning_replay.provenance, Provenance::Default);
        assert!(!caps.context_window_below_baseline());
    }

    #[test]
    fn discovered_model_reasoning_replay_is_explicit_and_optional() {
        let minimal: DiscoveredModel = serde_json::from_str(r#"{"id":"model-a"}"#).unwrap();
        assert_eq!(minimal.id.as_ref(), "model-a");
        assert_eq!(minimal.reasoning_replay, None);

        let explicit: DiscoveredModel =
            serde_json::from_str(r#"{"id":"model-a","reasoning_replay":true}"#).unwrap();
        assert_eq!(
            explicit.reasoning_replay,
            Some(ReasoningReplayRequirement::ReasoningContent)
        );
        let value = serde_json::to_value(&explicit).unwrap();
        assert_eq!(
            value["reasoning_replay"],
            serde_json::json!("reasoning_content")
        );
        let signature: DiscoveredModel =
            serde_json::from_str(r#"{"id":"model-b","reasoning_replay":"tool_call_signature"}"#)
                .unwrap();
        assert_eq!(
            signature.reasoning_replay,
            Some(ReasoningReplayRequirement::ToolCallSignature)
        );
    }

    #[test]
    fn output_limit_clamps_to_model_maximum() {
        let caps = ModelCapabilities::conservative_fallback();
        assert_eq!(caps.effective_output_limit(nonzero(200_000)).get(), 128_000);
        assert_eq!(caps.effective_output_limit(nonzero(64_000)).get(), 64_000);
        assert_eq!(caps.effective_output_limit(nonzero(128_000)).get(), 128_000);

        let mut small = caps;
        small.context_window = Resolved::new(nonzero(128_000), Provenance::User);
        assert!(small.context_window_below_baseline());
    }

    #[test]
    fn request_protocol_makes_invalid_modes_unrepresentable_and_serializes() {
        let chat = RequestProtocol::ChatCompletions;
        assert_eq!(
            serde_json::to_value(&chat).unwrap(),
            serde_json::json!({ "api": "chat_completions" })
        );

        let stateless = RequestProtocol::Responses {
            state: ResponsesRequestState::Stateless,
        };
        assert_eq!(
            serde_json::to_value(&stateless).unwrap(),
            serde_json::json!({ "api": "responses", "state": { "kind": "stateless" } })
        );

        let response_id = ResponseId::try_new("resp_123").unwrap();
        let stateful = RequestProtocol::Responses {
            state: ResponsesRequestState::Stateful {
                previous_response_id: Some(response_id),
            },
        };
        let value = serde_json::to_value(&stateful).unwrap();
        assert_eq!(value["api"], "responses");
        assert_eq!(value["state"]["kind"], "stateful");
        assert_eq!(value["state"]["previous_response_id"], "resp_123");
        let parsed: RequestProtocol = serde_json::from_value(value).unwrap();
        assert_eq!(parsed, stateful);

        let fresh = RequestProtocol::Responses {
            state: ResponsesRequestState::Stateful {
                previous_response_id: None,
            },
        };
        let value = serde_json::to_value(&fresh).unwrap();
        assert!(value["state"].get("previous_response_id").is_none());
        let parsed: RequestProtocol = serde_json::from_value(value).unwrap();
        assert_eq!(parsed, fresh);
    }

    #[test]
    fn finish_reason_serializes_snake_case() {
        for (reason, expected) in [
            (FinishReason::Stop, "stop"),
            (FinishReason::Length, "length"),
            (FinishReason::ToolCalls, "tool_calls"),
            (FinishReason::ContentFilter, "content_filter"),
        ] {
            assert_eq!(serde_json::to_value(reason).unwrap(), expected);
            let parsed: FinishReason = serde_json::from_str(&format!("\"{expected}\"")).unwrap();
            assert_eq!(parsed, reason);
        }
    }

    #[test]
    fn reasoning_capability_validates_levels_and_default() {
        assert!(ReasoningCapability::supported(Vec::new(), None).is_err());
        assert!(ReasoningCapability::supported(vec![level("low"), level("low")], None).is_err());
        assert!(ReasoningCapability::supported(vec![level("low")], Some(level("high"))).is_err());

        let capability =
            ReasoningCapability::supported(vec![level("low"), level("medium")], Some(level("low")))
                .unwrap();
        assert!(capability.supports(&level("low")));
        assert!(!capability.supports(&level("high")));
        assert_eq!(capability.levels().len(), 2);
        assert_eq!(capability.default_level(), Some(&level("low")));
        assert!(capability.validate().is_ok());
    }

    #[test]
    fn reasoning_capability_serde_round_trips() {
        let unsupported = ReasoningCapability::Unsupported;
        let value = serde_json::to_value(&unsupported).unwrap();
        assert_eq!(value, serde_json::json!({ "supported": false }));
        let parsed: ReasoningCapability = serde_json::from_value(value).unwrap();
        assert_eq!(parsed, unsupported);

        let supported =
            ReasoningCapability::supported(vec![level("low"), level("high")], Some(level("high")))
                .unwrap();
        let value = serde_json::to_value(&supported).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "supported": true,
                "levels": ["low", "high"],
                "default": "high"
            })
        );
        let parsed: ReasoningCapability = serde_json::from_value(value).unwrap();
        assert_eq!(parsed, supported);

        let invalid = serde_json::json!({ "supported": true, "levels": [] });
        assert!(serde_json::from_value::<ReasoningCapability>(invalid).is_err());
    }

    #[test]
    fn provider_error_serde_round_trip_and_summary() {
        let error = ProviderError::new(
            ProviderErrorKind::RateLimit {
                retry_after: Some(Duration::from_millis(1_500)),
            },
            "slow down",
        )
        .with_status_code(429)
        .with_provider_request_id("req_abc");
        assert!(error.is_transient());
        assert_eq!(error.retry_after(), Some(Duration::from_millis(1_500)));

        let value = serde_json::to_value(&error).unwrap();
        assert_eq!(value["kind"]["kind"], "rate_limit");
        assert_eq!(value["kind"]["retry_after_ms"], 1_500);
        assert_eq!(value["status_code"], 429);
        assert_eq!(value["provider_request_id"], "req_abc");
        let parsed: ProviderError = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(parsed, error);

        let summary = error.summary();
        let summary_value = serde_json::to_value(&summary).unwrap();
        assert_eq!(summary_value, value);
        let parsed_summary: ProviderErrorSummary = serde_json::from_value(summary_value).unwrap();
        assert_eq!(parsed_summary, summary);
        assert_eq!(ProviderErrorSummary::from(&error), summary);

        assert!(!ProviderError::new(ProviderErrorKind::Auth, "nope").is_transient());
        assert!(!ProviderError::new(ProviderErrorKind::ContextOverflow, "full").is_transient());
        assert!(!ProviderError::new(ProviderErrorKind::StreamInterrupted, "cut").is_transient());
        assert!(ProviderError::new(ProviderErrorKind::Timeout, "slow").is_transient());
    }

    #[test]
    fn provider_error_kind_round_trips_all_variants() {
        let kinds = [
            ProviderErrorKind::Auth,
            ProviderErrorKind::NotFound,
            ProviderErrorKind::ExpiredPreviousResponseId,
            ProviderErrorKind::StatefulUnsupported,
            ProviderErrorKind::InvalidRequest,
            ProviderErrorKind::ContentPolicy,
            ProviderErrorKind::RateLimit { retry_after: None },
            ProviderErrorKind::Server,
            ProviderErrorKind::Overload,
            ProviderErrorKind::ContextOverflow,
            ProviderErrorKind::StreamInterrupted,
            ProviderErrorKind::Parse,
            ProviderErrorKind::Cancelled,
            ProviderErrorKind::Timeout,
            ProviderErrorKind::CapabilityMismatch,
        ];
        for kind in kinds {
            let json = serde_json::to_string(&kind).unwrap();
            let parsed: ProviderErrorKind = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, kind);
        }
    }

    #[test]
    fn usage_stats_serde_round_trip() {
        let usage = UsageStats {
            input_tokens: 1_234_567,
            output_tokens: 4_321,
            reasoning_tokens: Some(100),
            cached_input_tokens: Some(1_000_000),
        };
        let json = serde_json::to_string(&usage).unwrap();
        let parsed: UsageStats = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, usage);
    }
}
