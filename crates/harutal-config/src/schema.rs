//! Versioned typed configuration, setting metadata, and provenance.
//!
//! [`ConfigV1`] is the typed `config.toml` model for v1 (`version = 1`). Every user-facing v1
//! setting has a [`SettingSpec`] carrying its type, default, help text, validation rules, and
//! restart semantics. Model capability resolution applies the field-level precedence
//! `default < discovered < user` (design/skills-and-config.md).

use std::collections::BTreeMap;
use std::fmt;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;

use harutal_core::compaction::{
    CONTEXT_WINDOW_BASELINE, CompactionPolicy, CompactionThreshold, CompactionThresholds,
    CompactionWarning, DEFAULT_MAX_SUMMARY_CHARS, DEFAULT_OUTPUT_LIMIT_TOKENS,
    DEFAULT_REMINDER_INTERVAL_TOKENS, DEFAULT_SAFETY_MARGIN_TOKENS, Ratio,
};
use harutal_core::ids::{ApiProtocol, BaseUrl, ModelId, ProviderId, ReasoningLevel};
use harutal_core::llm::{
    DiscoveredModel, ModelCapabilities, Provenance, ReasoningCapability, RequestProtocol, Resolved,
    ResponsesRequestState,
};
use harutal_core::policy::PermissionMode;
use harutal_core::tools::RunLimits;
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

use crate::credentials::CredentialRef;

/// The only configuration schema version supported by this build.
pub const CONFIG_VERSION: u32 = 1;

/// Default agent provider key.
pub const DEFAULT_AGENT_PROVIDER: &str = "openai";
/// Default agent model id.
pub const DEFAULT_AGENT_MODEL: &str = "gpt-5.2";
/// Default editable system prompt.
pub const DEFAULT_SYSTEM_PROMPT: &str =
    "You are a careful coding agent working in the current workspace.";
/// Default maximum steps per turn.
pub const DEFAULT_MAX_STEPS_PER_TURN: u32 = 100;
/// Default provider request timeout in milliseconds.
pub const DEFAULT_PROVIDER_TIMEOUT_MS: u64 = 600_000;
/// Default transient-failure retry count.
pub const DEFAULT_MAX_RETRIES: u32 = 3;
/// Maximum allowed transient-failure retry count.
pub const MAX_RETRIES_LIMIT: u32 = 10;
/// Default program timeout in milliseconds.
pub const DEFAULT_PROGRAM_TIMEOUT_MS: u64 = 300_000;
/// Default maximum timeout in milliseconds.
pub const DEFAULT_MAX_TIMEOUT_MS: u64 = 600_000;
/// Default combined program log and result byte cap.
pub const DEFAULT_MAX_OUTPUT_BYTES: u64 = 67_108_864;
/// Default worker memory cap in mebibytes.
pub const DEFAULT_MAX_MEMORY_MB: u64 = 512;
/// Default host tool-call cap per program.
pub const DEFAULT_MAX_TOOL_CALLS: u32 = 2_048;
/// Default shell timeout in milliseconds.
pub const DEFAULT_SHELL_TIMEOUT_MS: u64 = 300_000;
/// Default shell output byte cap.
pub const DEFAULT_MAX_SHELL_OUTPUT_BYTES: u64 = 1_048_576;
/// Default maximum bytes per user image.
pub const DEFAULT_MAX_IMAGE_BYTES: u64 = 10_485_760;
/// Default maximum images per user message.
pub const DEFAULT_MAX_IMAGES_PER_MESSAGE: u32 = 8;
/// Default maximum total raw image bytes per user message.
pub const DEFAULT_MAX_MESSAGE_IMAGE_BYTES: u64 = 20_971_520;

/// Hard ceiling for program, shell, maximum, and provider timeout settings (600,000 ms).
pub const MAX_TIMEOUT_MS_CEILING: u64 = 600_000;
/// Hard ceiling for byte-cap settings (1 GiB).
pub const MAX_OUTPUT_BYTES_CEILING: u64 = 1_073_741_824;
/// Hard ceiling for worker memory in mebibytes (64 GiB).
pub const MAX_MEMORY_MB_CEILING: u64 = 65_536;
/// Hard ceiling for host tool calls per program.
pub const MAX_TOOL_CALLS_CEILING: u32 = 1_000_000;
/// Hard ceiling for images per user message.
pub const MAX_IMAGES_PER_MESSAGE_CEILING: u32 = 1_024;

/// One validation issue tied to a dotted setting path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigIssue {
    /// Dotted path of the offending setting, or empty for the whole document.
    pub path: String,
    /// Human-readable explanation.
    pub message: String,
}

impl ConfigIssue {
    /// Creates a validation issue.
    #[must_use]
    pub fn new(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for ConfigIssue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.path.is_empty() {
            formatter.write_str(&self.message)
        } else {
            write!(formatter, "{}: {}", self.path, self.message)
        }
    }
}

/// Kind of non-fatal configuration diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigDiagnosticKind {
    /// A key not recognized by the v1 schema; it is preserved on write.
    UnknownKey,
    /// A valid setting whose value deserves a visible warning.
    Warning,
}

/// A non-fatal configuration diagnostic surfaced to the GUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigDiagnostic {
    /// Diagnostic category.
    pub kind: ConfigDiagnosticKind,
    /// Dotted path of the affected key or setting.
    pub path: String,
    /// Human-readable explanation.
    pub message: String,
}

impl ConfigDiagnostic {
    /// Creates an unknown-key diagnostic.
    #[must_use]
    pub fn unknown_key(path: impl Into<String>) -> Self {
        let path = path.into();
        Self {
            kind: ConfigDiagnosticKind::UnknownKey,
            message: format!("unknown key `{path}` is preserved but ignored by v1"),
            path,
        }
    }

    /// Creates a warning diagnostic.
    #[must_use]
    pub fn warning(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: ConfigDiagnosticKind::Warning,
            path: path.into(),
            message: message.into(),
        }
    }
}

fn join_issues(issues: &[ConfigIssue]) -> String {
    issues
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

/// Typed configuration errors.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// No absolute home directory could be resolved.
    #[error("home directory is unavailable: {reason}")]
    HomeUnavailable {
        /// Why the home directory could not be resolved.
        reason: String,
    },
    /// Reading the configuration file failed.
    #[error("failed to read configuration at {}: {source}", path.display())]
    Read {
        /// Configuration file path.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// Writing the configuration file failed.
    #[error("failed to write configuration at {}: {source}", path.display())]
    Write {
        /// Configuration file path.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// The file is not syntactically valid TOML.
    #[error("invalid TOML configuration: {message}")]
    Parse {
        /// Parser error message.
        message: String,
    },
    /// The mandatory `version` key is absent.
    #[error("configuration is missing the mandatory `version` key")]
    MissingVersion,
    /// The `version` value is not a supported integer version.
    #[error("invalid configuration version: {found}")]
    InvalidVersion {
        /// The rejected version value as written.
        found: String,
    },
    /// The file uses a newer schema version and must be opened read-only.
    #[error(
        "configuration version {found} is newer than supported version {supported}; the file is read-only"
    )]
    UnsupportedVersion {
        /// Version found in the file.
        found: u64,
        /// Highest version supported by this build.
        supported: u64,
    },
    /// The configuration failed typed deserialization or semantic validation.
    #[error("invalid configuration: {}", join_issues(.issues))]
    Validation {
        /// All detected validation issues.
        issues: Vec<ConfigIssue>,
    },
    /// A targeted edit could not be applied.
    #[error("invalid configuration edit at {path}: {message}")]
    Edit {
        /// Dotted path of the edit target.
        path: String,
        /// Why the edit was rejected.
        message: String,
    },
    /// A write was refused because the file is read-only (unsupported version).
    #[error("configuration at {} is read-only", path.display())]
    ReadOnly {
        /// Configuration file path.
        path: PathBuf,
    },
}

impl ConfigError {
    /// Creates a single-issue validation error.
    #[must_use]
    pub fn validation(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Validation {
            issues: vec![ConfigIssue::new(path, message)],
        }
    }

    /// Returns whether this error means the file has an unsupported newer version and must be
    /// treated as read-only.
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        matches!(
            self,
            Self::UnsupportedVersion { .. } | Self::ReadOnly { .. }
        )
    }
}

fn nonzero(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).unwrap_or(NonZeroU64::MIN)
}

#[expect(clippy::expect_used, reason = "static default ratio is in (0, 1)")]
fn ratio(value: f64) -> Ratio {
    Ratio::try_new(value).expect("static default ratio is in (0, 1)")
}

#[expect(
    clippy::expect_used,
    reason = "static default provider id is non-empty"
)]
fn provider_id(value: &str) -> ProviderId {
    ProviderId::try_new(value.to_owned()).expect("static default provider id is non-empty")
}

#[expect(clippy::expect_used, reason = "static default model id is non-empty")]
fn model_id(value: &str) -> ModelId {
    ModelId::try_new(value.to_owned()).expect("static default model id is non-empty")
}

fn default_true() -> bool {
    true
}

fn default_agent_provider() -> ProviderId {
    provider_id(DEFAULT_AGENT_PROVIDER)
}

fn default_agent_model() -> ModelId {
    model_id(DEFAULT_AGENT_MODEL)
}

fn default_system_prompt() -> String {
    DEFAULT_SYSTEM_PROMPT.to_owned()
}

fn default_output_limit_tokens() -> NonZeroU64 {
    nonzero(DEFAULT_OUTPUT_LIMIT_TOKENS)
}

fn default_max_steps_per_turn() -> NonZeroU32 {
    NonZeroU32::new(DEFAULT_MAX_STEPS_PER_TURN).unwrap_or(NonZeroU32::MIN)
}

fn default_reminder_ratio() -> CompactionThreshold {
    CompactionThreshold::Ratio(ratio(0.40))
}

fn default_hard_push_ratio() -> CompactionThreshold {
    CompactionThreshold::Ratio(ratio(0.50))
}

fn default_enforce_ratio() -> CompactionThreshold {
    CompactionThreshold::Ratio(ratio(0.60))
}

fn default_complete_ratio() -> CompactionThreshold {
    CompactionThreshold::Ratio(ratio(0.80))
}

fn default_retain_ratio() -> Ratio {
    ratio(0.20)
}

fn default_safety_margin_tokens() -> u64 {
    DEFAULT_SAFETY_MARGIN_TOKENS
}

fn default_max_summary_chars() -> NonZeroU64 {
    nonzero(DEFAULT_MAX_SUMMARY_CHARS)
}

fn default_reminder_interval_tokens() -> u64 {
    DEFAULT_REMINDER_INTERVAL_TOKENS
}

fn default_program_timeout_ms() -> u64 {
    DEFAULT_PROGRAM_TIMEOUT_MS
}

fn default_max_timeout_ms() -> u64 {
    DEFAULT_MAX_TIMEOUT_MS
}

fn default_max_output_bytes() -> u64 {
    DEFAULT_MAX_OUTPUT_BYTES
}

fn default_max_memory_mb() -> u64 {
    DEFAULT_MAX_MEMORY_MB
}

fn default_max_tool_calls() -> u32 {
    DEFAULT_MAX_TOOL_CALLS
}

fn default_shell_timeout_ms() -> u64 {
    DEFAULT_SHELL_TIMEOUT_MS
}

fn default_max_shell_output_bytes() -> u64 {
    DEFAULT_MAX_SHELL_OUTPUT_BYTES
}

fn default_max_image_bytes() -> u64 {
    DEFAULT_MAX_IMAGE_BYTES
}

fn default_max_images_per_message() -> u32 {
    DEFAULT_MAX_IMAGES_PER_MESSAGE
}

fn default_max_message_image_bytes() -> u64 {
    DEFAULT_MAX_MESSAGE_IMAGE_BYTES
}

fn default_api_protocol() -> ApiProtocol {
    ApiProtocol::Responses
}

fn default_provider_timeout_ms() -> u64 {
    DEFAULT_PROVIDER_TIMEOUT_MS
}

fn default_max_retries() -> u32 {
    DEFAULT_MAX_RETRIES
}

fn deserialize_reasoning_level<'de, D>(deserializer: D) -> Result<Option<ReasoningLevel>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    match value {
        None => Ok(None),
        Some(text) if text.is_empty() => Ok(None),
        Some(text) => ReasoningLevel::try_new(text)
            .map(Some)
            .map_err(serde::de::Error::custom),
    }
}

/// Whether a Responses provider stores provider-side response state (ADR 0026).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseState {
    /// Start stateful, then fall back to stateless when the provider rejects chain
    /// continuation (ADR 0026). Inert for Chat Completions, which is always stateless.
    #[default]
    Autodetect,
    /// `store: false` and full projected history on every request.
    Stateless,
    /// `store: true` plus `previous_response_id` chain continuation.
    Stateful,
}

impl ResponseState {
    /// Returns the canonical lowercase TOML value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Autodetect => "autodetect",
            Self::Stateless => "stateless",
            Self::Stateful => "stateful",
        }
    }

    /// Returns whether this mode requires `api = "responses"`.
    ///
    /// `autodetect` is accepted for any protocol and is inert for Chat Completions, which is
    /// always stateless.
    #[must_use]
    pub const fn is_responses_only(self) -> bool {
        matches!(self, Self::Stateful)
    }
}

/// Agent route, prompt, and step settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentConfig {
    /// Provider key in `[providers]`.
    #[serde(default = "default_agent_provider")]
    pub provider: ProviderId,
    /// Wire model id (discovered or manual).
    #[serde(default = "default_agent_model")]
    pub model: ModelId,
    /// Optional reasoning effort level; omitted or empty uses the model default.
    #[serde(
        default,
        deserialize_with = "deserialize_reasoning_level",
        skip_serializing_if = "Option::is_none"
    )]
    pub reasoning: Option<ReasoningLevel>,
    /// Editable system prompt (not the harness instructions or `AGENTS.md`).
    #[serde(default = "default_system_prompt")]
    pub system_prompt: String,
    /// Requested output tokens per request and compaction output reserve `O`.
    #[serde(default = "default_output_limit_tokens")]
    pub output_limit_tokens: NonZeroU64,
    /// Maximum top-level steps in one turn before ending with reason `limit`.
    #[serde(default = "default_max_steps_per_turn")]
    pub max_steps_per_turn: NonZeroU32,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            provider: default_agent_provider(),
            model: default_agent_model(),
            reasoning: None,
            system_prompt: default_system_prompt(),
            output_limit_tokens: default_output_limit_tokens(),
            max_steps_per_turn: default_max_steps_per_turn(),
        }
    }
}

/// Session-wide permission settings.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PermissionsConfig {
    /// Session-wide permission mode (default `workspace-write`).
    #[serde(default)]
    pub mode: PermissionMode,
}

/// Compaction thresholds and summary caps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionConfig {
    /// Whether automatic reminders and complete compaction are enabled.
    #[serde(default = "default_true")]
    pub auto: bool,
    /// Soft reminder threshold: ratio of native window `W` (default 0.40) or exact token count.
    #[serde(default = "default_reminder_ratio")]
    pub reminder_ratio: CompactionThreshold,
    /// Hard-push reminder threshold: ratio of `W` (default 0.50) or exact token count.
    #[serde(default = "default_hard_push_ratio")]
    pub hard_push_ratio: CompactionThreshold,
    /// Enforcement threshold: ratio of `W` (default 0.60) or exact token count.
    #[serde(default = "default_enforce_ratio")]
    pub enforce_ratio: CompactionThreshold,
    /// Complete-compaction threshold: ratio of `W` (default 0.80) or exact token count.
    #[serde(default = "default_complete_ratio")]
    pub complete_ratio: CompactionThreshold,
    /// Retained-tail ratio of projected characters (default 0.20).
    #[serde(default = "default_retain_ratio")]
    pub retain_ratio: Ratio,
    /// Safety margin `B` in `E = max(0, W - O - B)` (default 2,048).
    #[serde(default = "default_safety_margin_tokens")]
    pub safety_margin_tokens: u64,
    /// Exact Unicode character cap for summaries (default 128,000).
    #[serde(default = "default_max_summary_chars")]
    pub max_summary_chars: NonZeroU64,
    /// Minimum additional provider-reported input tokens before the same reminder tier repeats
    /// (default 50,000; `0` repeats on every due request).
    #[serde(default = "default_reminder_interval_tokens")]
    pub reminder_interval_tokens: u64,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            auto: true,
            reminder_ratio: default_reminder_ratio(),
            hard_push_ratio: default_hard_push_ratio(),
            enforce_ratio: default_enforce_ratio(),
            complete_ratio: default_complete_ratio(),
            retain_ratio: default_retain_ratio(),
            safety_margin_tokens: default_safety_margin_tokens(),
            max_summary_chars: default_max_summary_chars(),
            reminder_interval_tokens: default_reminder_interval_tokens(),
        }
    }
}

impl CompactionConfig {
    /// Builds validated core thresholds, enforcing `0 < reminder < hard_push < enforce < complete < 1`.
    ///
    /// # Errors
    ///
    /// Returns a validation error when the ratios are not strictly ascending.
    pub fn thresholds(&self) -> Result<CompactionThresholds, ConfigError> {
        CompactionThresholds::new(
            self.reminder_ratio,
            self.hard_push_ratio,
            self.enforce_ratio,
            self.complete_ratio,
            self.retain_ratio,
        )
        .map_err(|error| ConfigError::validation("compaction", error.to_string()))
    }

    /// Builds the core compaction policy from validated settings.
    ///
    /// # Errors
    ///
    /// Returns a validation error when the ratios are not strictly ascending.
    pub fn policy(&self) -> Result<CompactionPolicy, ConfigError> {
        Ok(CompactionPolicy {
            auto: self.auto,
            thresholds: self.thresholds()?,
            safety_margin_tokens: self.safety_margin_tokens,
            max_summary_chars: self.max_summary_chars,
            reminder_interval_tokens: self.reminder_interval_tokens,
        })
    }
}

/// Runtime, tool, shell, and image limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitsConfig {
    /// Default program timeout in milliseconds.
    #[serde(default = "default_program_timeout_ms")]
    pub program_timeout_ms: u64,
    /// Maximum program timeout in milliseconds.
    #[serde(default = "default_max_timeout_ms")]
    pub max_timeout_ms: u64,
    /// Combined program logs and result byte cap.
    #[serde(default = "default_max_output_bytes")]
    pub max_output_bytes: u64,
    /// Worker memory cap in mebibytes.
    #[serde(default = "default_max_memory_mb")]
    pub max_memory_mb: u64,
    /// Maximum host tool calls per program.
    #[serde(default = "default_max_tool_calls")]
    pub max_tool_calls: u32,
    /// Default shell command timeout in milliseconds.
    #[serde(default = "default_shell_timeout_ms")]
    pub shell_timeout_ms: u64,
    /// Maximum captured shell output bytes.
    #[serde(default = "default_max_shell_output_bytes")]
    pub max_shell_output_bytes: u64,
    /// Maximum bytes per user image.
    #[serde(default = "default_max_image_bytes")]
    pub max_image_bytes: u64,
    /// Maximum images per user message.
    #[serde(default = "default_max_images_per_message")]
    pub max_images_per_message: u32,
    /// Maximum total raw image bytes per user message.
    #[serde(default = "default_max_message_image_bytes")]
    pub max_message_image_bytes: u64,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            program_timeout_ms: default_program_timeout_ms(),
            max_timeout_ms: default_max_timeout_ms(),
            max_output_bytes: default_max_output_bytes(),
            max_memory_mb: default_max_memory_mb(),
            max_tool_calls: default_max_tool_calls(),
            shell_timeout_ms: default_shell_timeout_ms(),
            max_shell_output_bytes: default_max_shell_output_bytes(),
            max_image_bytes: default_max_image_bytes(),
            max_images_per_message: default_max_images_per_message(),
            max_message_image_bytes: default_max_message_image_bytes(),
        }
    }
}

impl LimitsConfig {
    /// Converts the relevant limits into the core runtime run limits.
    #[must_use]
    pub fn run_limits(&self) -> RunLimits {
        RunLimits {
            max_output_bytes: self.max_output_bytes,
            max_memory_mb: self.max_memory_mb,
            max_tool_calls: self.max_tool_calls,
        }
    }
}

/// User overrides for one model's capability fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelConfig {
    /// Context window `W` override; fallback 1,000,000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<NonZeroU64>,
    /// Maximum output tokens override; fallback 128,000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<NonZeroU64>,
    /// Tool-calling override; must be true in v1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calling: Option<bool>,
    /// Image-input override; fallback false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_input: Option<bool>,
    /// Reasoning capability override; fallback unsupported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningCapability>,
    /// Reasoning-replay requirement override; fallback false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_replay: Option<bool>,
}

/// One configured OpenAI-compatible provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderConfig {
    /// Display name shown in the GUI; defaults to the provider key when empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub display_name: String,
    /// Validated HTTP(S) base URL.
    pub base_url: BaseUrl,
    /// Explicit wire protocol; defaults to `responses`.
    #[serde(default = "default_api_protocol")]
    pub api: ApiProtocol,
    /// Responses state mode; defaults to `autodetect` and is valid only with `api = "responses"`.
    #[serde(default)]
    pub response_state: ResponseState,
    /// Typed `credential:<name>` or `env:<VAR>` reference resolved only in the host.
    pub credential: CredentialRef,
    /// Connect/read/total request timeout in milliseconds.
    #[serde(default = "default_provider_timeout_ms")]
    pub timeout_ms: u64,
    /// Transient-failure retry count (0..=10, default 3).
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
    /// Send a stable `prompt_cache_key` (the session id) on every request (ADR 0033).
    ///
    /// Off by default: the field is sent only to providers that document support for it.
    #[serde(default)]
    pub prompt_cache_key: bool,
    /// User capability overrides keyed by wire model id.
    #[serde(default)]
    pub models: BTreeMap<ModelId, ModelConfig>,
}

impl ProviderConfig {
    /// Returns the display name, falling back to the provider key when empty.
    #[must_use]
    pub fn effective_display_name<'a>(&'a self, provider: &'a ProviderId) -> &'a str {
        if self.display_name.is_empty() {
            provider.as_ref()
        } else {
            &self.display_name
        }
    }

    /// Converts the provider's protocol and state settings into the protocol for the first
    /// request of a session.
    ///
    /// `autodetect` starts stateful; the agent downgrades it to stateless for the rest of the
    /// session — and remembers the provider in the rebuildable response-state cache — when the
    /// provider rejects chain continuation (ADR 0026).
    #[must_use]
    pub fn request_protocol(&self) -> RequestProtocol {
        match self.api {
            ApiProtocol::ChatCompletions => RequestProtocol::ChatCompletions,
            ApiProtocol::Responses => RequestProtocol::Responses {
                state: match self.response_state {
                    ResponseState::Stateless => ResponsesRequestState::Stateless,
                    ResponseState::Autodetect | ResponseState::Stateful => {
                        ResponsesRequestState::Stateful {
                            previous_response_id: None,
                        }
                    }
                },
            },
        }
    }
}

/// Complete typed v1 configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigV1 {
    /// Mandatory configuration schema version; must be 1.
    pub version: u32,
    /// Agent route, prompt, and step settings.
    #[serde(default)]
    pub agent: AgentConfig,
    /// Session-wide permission settings.
    #[serde(default)]
    pub permissions: PermissionsConfig,
    /// Compaction thresholds and summary caps.
    #[serde(default)]
    pub compaction: CompactionConfig,
    /// Runtime, tool, shell, and image limits.
    #[serde(default)]
    pub limits: LimitsConfig,
    /// Configured providers keyed by provider id.
    #[serde(default)]
    pub providers: BTreeMap<ProviderId, ProviderConfig>,
}

impl Default for ConfigV1 {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            agent: AgentConfig::default(),
            permissions: PermissionsConfig::default(),
            compaction: CompactionConfig::default(),
            limits: LimitsConfig::default(),
            providers: BTreeMap::new(),
        }
    }
}

fn provider_path(provider: &ProviderId, key: &str) -> String {
    format!("providers.{}.{key}", provider.as_ref())
}

fn model_path(provider: &ProviderId, model: &ModelId, key: &str) -> String {
    format!(
        "providers.{}.models.{}.{key}",
        provider.as_ref(),
        model.as_ref()
    )
}

impl ConfigV1 {
    /// Validates every v1 setting and cross-field constraint.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Validation`] with every detected issue.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let mut issues = Vec::new();
        if self.version != CONFIG_VERSION {
            issues.push(ConfigIssue::new(
                "version",
                format!("version must be {CONFIG_VERSION}, found {}", self.version),
            ));
        }

        match self.compaction.thresholds() {
            Ok(thresholds) => {
                let active_window = self
                    .providers
                    .get(&self.agent.provider)
                    .and_then(|provider| provider.models.get(&self.agent.model))
                    .and_then(|model| model.context_window)
                    .unwrap_or_else(|| nonzero(CONTEXT_WINDOW_BASELINE));
                if let Err(error) = thresholds.validate_for_window(active_window) {
                    issues.push(ConfigIssue::new("compaction", error.to_string()));
                }
            }
            Err(ConfigError::Validation {
                issues: threshold_issues,
            }) => issues.extend(threshold_issues),
            Err(error) => issues.push(ConfigIssue::new("compaction", error.to_string())),
        }

        self.validate_limits(&mut issues);

        if let Some(level) = &self.agent.reasoning {
            self.validate_agent_reasoning(level, &mut issues);
        }

        for (provider_id, provider) in &self.providers {
            Self::validate_provider(provider_id, provider, &mut issues);
        }

        if issues.is_empty() {
            Ok(())
        } else {
            Err(ConfigError::Validation { issues })
        }
    }

    fn validate_limits(&self, issues: &mut Vec<ConfigIssue>) {
        let limits = &self.limits;
        if limits.program_timeout_ms == 0 {
            issues.push(ConfigIssue::new(
                "limits.program_timeout_ms",
                "program timeout must be greater than 0 ms",
            ));
        }
        if limits.program_timeout_ms > MAX_TIMEOUT_MS_CEILING {
            issues.push(ConfigIssue::new(
                "limits.program_timeout_ms",
                format!("program timeout must not exceed {MAX_TIMEOUT_MS_CEILING} ms"),
            ));
        }
        if limits.max_timeout_ms == 0 {
            issues.push(ConfigIssue::new(
                "limits.max_timeout_ms",
                "maximum timeout must be greater than 0 ms",
            ));
        }
        if limits.max_timeout_ms > MAX_TIMEOUT_MS_CEILING {
            issues.push(ConfigIssue::new(
                "limits.max_timeout_ms",
                format!("maximum timeout must not exceed {MAX_TIMEOUT_MS_CEILING} ms"),
            ));
        }
        if limits.max_timeout_ms < limits.program_timeout_ms {
            issues.push(ConfigIssue::new(
                "limits.max_timeout_ms",
                "maximum timeout must be greater than or equal to the program timeout",
            ));
        }
        if limits.max_output_bytes == 0 || limits.max_output_bytes > MAX_OUTPUT_BYTES_CEILING {
            issues.push(ConfigIssue::new(
                "limits.max_output_bytes",
                format!("max output bytes must be in 1..={MAX_OUTPUT_BYTES_CEILING}"),
            ));
        }
        if limits.max_memory_mb == 0 || limits.max_memory_mb > MAX_MEMORY_MB_CEILING {
            issues.push(ConfigIssue::new(
                "limits.max_memory_mb",
                format!("max memory must be in 1..={MAX_MEMORY_MB_CEILING} MiB"),
            ));
        }
        if limits.max_tool_calls == 0 || limits.max_tool_calls > MAX_TOOL_CALLS_CEILING {
            issues.push(ConfigIssue::new(
                "limits.max_tool_calls",
                format!("max tool calls must be in 1..={MAX_TOOL_CALLS_CEILING}"),
            ));
        }
        if limits.shell_timeout_ms == 0 {
            issues.push(ConfigIssue::new(
                "limits.shell_timeout_ms",
                "shell timeout must be greater than 0 ms",
            ));
        }
        if limits.shell_timeout_ms > MAX_TIMEOUT_MS_CEILING {
            issues.push(ConfigIssue::new(
                "limits.shell_timeout_ms",
                format!("shell timeout must not exceed {MAX_TIMEOUT_MS_CEILING} ms"),
            ));
        }
        if limits.shell_timeout_ms > limits.max_timeout_ms {
            issues.push(ConfigIssue::new(
                "limits.shell_timeout_ms",
                "shell timeout must not exceed the maximum timeout",
            ));
        }
        if limits.max_shell_output_bytes == 0
            || limits.max_shell_output_bytes > MAX_OUTPUT_BYTES_CEILING
        {
            issues.push(ConfigIssue::new(
                "limits.max_shell_output_bytes",
                format!("max shell output bytes must be in 1..={MAX_OUTPUT_BYTES_CEILING}"),
            ));
        }
        if limits.max_image_bytes == 0 || limits.max_image_bytes > MAX_OUTPUT_BYTES_CEILING {
            issues.push(ConfigIssue::new(
                "limits.max_image_bytes",
                format!("max image bytes must be in 1..={MAX_OUTPUT_BYTES_CEILING}"),
            ));
        }
        if limits.max_images_per_message == 0
            || limits.max_images_per_message > MAX_IMAGES_PER_MESSAGE_CEILING
        {
            issues.push(ConfigIssue::new(
                "limits.max_images_per_message",
                format!("max images per message must be in 1..={MAX_IMAGES_PER_MESSAGE_CEILING}"),
            ));
        }
        if limits.max_message_image_bytes == 0
            || limits.max_message_image_bytes > MAX_OUTPUT_BYTES_CEILING
        {
            issues.push(ConfigIssue::new(
                "limits.max_message_image_bytes",
                format!("max message image bytes must be in 1..={MAX_OUTPUT_BYTES_CEILING}"),
            ));
        } else if limits.max_message_image_bytes < limits.max_image_bytes {
            issues.push(ConfigIssue::new(
                "limits.max_message_image_bytes",
                "max message image bytes must be at least the per-image limit",
            ));
        }
    }

    fn validate_agent_reasoning(&self, level: &ReasoningLevel, issues: &mut Vec<ConfigIssue>) {
        let Some(provider) = self.providers.get(&self.agent.provider) else {
            return;
        };
        let Some(model) = provider.models.get(&self.agent.model) else {
            return;
        };
        let Some(capability) = &model.reasoning else {
            return;
        };
        match capability {
            ReasoningCapability::Unsupported => issues.push(ConfigIssue::new(
                "agent.reasoning",
                format!(
                    "model `{}` does not support reasoning levels",
                    self.agent.model.as_ref()
                ),
            )),
            ReasoningCapability::Supported { levels, .. } => {
                if !levels.contains(level) {
                    issues.push(ConfigIssue::new(
                        "agent.reasoning",
                        format!(
                            "reasoning level `{level}` is not one of the configured levels for model `{}`",
                            self.agent.model.as_ref()
                        ),
                    ));
                }
            }
        }
    }

    fn validate_provider(
        provider_id: &ProviderId,
        provider: &ProviderConfig,
        issues: &mut Vec<ConfigIssue>,
    ) {
        if provider.response_state == ResponseState::Stateful
            && provider.api != ApiProtocol::Responses
        {
            issues.push(ConfigIssue::new(
                provider_path(provider_id, "response_state"),
                "stateful response state is supported only with api = \"responses\"; Chat Completions is always stateless",
            ));
        }
        if provider.timeout_ms == 0 || provider.timeout_ms > MAX_TIMEOUT_MS_CEILING {
            issues.push(ConfigIssue::new(
                provider_path(provider_id, "timeout_ms"),
                format!("timeout must be in 1..={MAX_TIMEOUT_MS_CEILING} ms"),
            ));
        }
        if provider.max_retries > MAX_RETRIES_LIMIT {
            issues.push(ConfigIssue::new(
                provider_path(provider_id, "max_retries"),
                format!("max_retries must be in 0..={MAX_RETRIES_LIMIT}"),
            ));
        }
        for (model_id, model) in &provider.models {
            if model.tool_calling == Some(false) {
                issues.push(ConfigIssue::new(
                    model_path(provider_id, model_id, "tool_calling"),
                    "tool_calling must be true in v1; code mode requires function tools",
                ));
            }
            if let Some(capability) = &model.reasoning
                && let Err(error) = capability.validate()
            {
                issues.push(ConfigIssue::new(
                    model_path(provider_id, model_id, "reasoning"),
                    error.to_string(),
                ));
            }
        }
    }

    /// Returns the core compaction policy built from validated settings.
    ///
    /// # Errors
    ///
    /// Returns a validation error when the ratios are not strictly ascending.
    pub fn compaction_policy(&self) -> Result<CompactionPolicy, ConfigError> {
        self.compaction.policy()
    }

    /// Returns the core runtime run limits.
    #[must_use]
    pub fn run_limits(&self) -> RunLimits {
        self.limits.run_limits()
    }

    /// Returns the configured session permission mode.
    #[must_use]
    pub fn permission_mode(&self) -> PermissionMode {
        self.permissions.mode
    }

    /// Resolves field-level capabilities for one configured model.
    ///
    /// Precedence is conservative fallback < discovered metadata < user override.
    ///
    /// # Errors
    ///
    /// Returns a validation error when the provider is not configured or the resolved
    /// `tool_calling` capability is false.
    pub fn resolve_model_capabilities(
        &self,
        provider_id: &ProviderId,
        model_id: &ModelId,
        discovered: Option<&DiscoveredModel>,
    ) -> Result<ModelCapabilities, ConfigError> {
        let provider = self.providers.get(provider_id).ok_or_else(|| {
            ConfigError::validation(
                format!("providers.{}", provider_id.as_ref()),
                format!("provider `{}` is not configured", provider_id.as_ref()),
            )
        })?;
        resolve_model_capabilities(provider_id, provider, model_id, discovered)
    }

    /// Resolves capabilities for the agent's selected provider and model.
    ///
    /// # Errors
    ///
    /// Returns a validation error when the selected provider is not configured, the resolved
    /// tool capability is false, or the selected reasoning level is unsupported.
    pub fn resolve_agent_capabilities(
        &self,
        discovered: Option<&DiscoveredModel>,
    ) -> Result<ModelCapabilities, ConfigError> {
        let capabilities =
            self.resolve_model_capabilities(&self.agent.provider, &self.agent.model, discovered)?;
        if let Some(level) = &self.agent.reasoning {
            let supported = match &capabilities.reasoning.value {
                ReasoningCapability::Unsupported => false,
                ReasoningCapability::Supported { levels, .. } => levels.contains(level),
            };
            if !supported {
                return Err(ConfigError::validation(
                    "agent.reasoning",
                    format!(
                        "reasoning level `{level}` is not supported by model `{}`",
                        self.agent.model.as_ref()
                    ),
                ));
            }
        }
        Ok(capabilities)
    }

    /// Returns the effective output reserve after clamping the requested limit to the model's
    /// maximum output tokens.
    #[must_use]
    pub fn effective_output_limit(&self, capabilities: &ModelCapabilities) -> NonZeroU64 {
        capabilities.effective_output_limit(self.agent.output_limit_tokens)
    }

    /// Reports visible compaction warnings for the resolved model capabilities, including the
    /// sub-1,000,000 context-window warning (thresholds are recomputed from the effective window).
    ///
    /// # Errors
    ///
    /// Returns a validation error when the configured ratios are not strictly ascending.
    pub fn compaction_warnings(
        &self,
        capabilities: &ModelCapabilities,
    ) -> Result<Vec<CompactionWarning>, ConfigError> {
        let policy = self.compaction_policy()?;
        let output_limit = self.effective_output_limit(capabilities);
        Ok(policy.warnings(capabilities.context_window.value, output_limit))
    }

    /// Returns non-fatal configuration warnings that do not require resolved model capabilities:
    /// sub-1,000,000 configured context windows and stateful Responses retention caveats.
    #[must_use]
    pub fn warnings(&self) -> Vec<ConfigDiagnostic> {
        let mut warnings = Vec::new();
        for (provider_id, provider) in &self.providers {
            match provider.response_state {
                ResponseState::Stateful => warnings.push(ConfigDiagnostic::warning(
                    provider_path(provider_id, "response_state"),
                    "stateful Responses stores provider-side response state; provider retention and privacy policies apply (stateless is available for ZDR-sensitive work)",
                )),
                ResponseState::Autodetect => warnings.push(ConfigDiagnostic::warning(
                    provider_path(provider_id, "response_state"),
                    "autodetect starts stateful and falls back to stateless when the provider rejects chain continuation; provider retention and privacy policies apply while the chain is stateful",
                )),
                ResponseState::Stateless => {}
            }
            for (model_id, model) in &provider.models {
                if let Some(window) = model.context_window
                    && window.get() < CONTEXT_WINDOW_BASELINE
                {
                    warnings.push(ConfigDiagnostic::warning(
                        model_path(provider_id, model_id, "context_window"),
                        format!(
                            "context window {} is below the {CONTEXT_WINDOW_BASELINE}-token baseline; thresholds are recomputed from the configured window",
                            window.get()
                        ),
                    ));
                }
            }
        }
        warnings
    }
}

/// Resolves field-level capabilities for one model from user overrides, discovered metadata, and
/// conservative fallbacks (`default < discovered < user`).
///
/// # Errors
///
/// Returns a validation error when the resolved `tool_calling` capability is false.
pub fn resolve_model_capabilities(
    provider_id: &ProviderId,
    provider: &ProviderConfig,
    model_id: &ModelId,
    discovered: Option<&DiscoveredModel>,
) -> Result<ModelCapabilities, ConfigError> {
    let model = provider.models.get(model_id);
    let discovered = discovered.filter(|entry| entry.id == *model_id);
    let fallback = ModelCapabilities::conservative_fallback();
    let capabilities = ModelCapabilities {
        context_window: resolve_value(
            model.and_then(|entry| entry.context_window.as_ref()),
            discovered.and_then(|entry| entry.context_window.as_ref()),
            fallback.context_window.value,
        ),
        max_output_tokens: resolve_value(
            model.and_then(|entry| entry.max_output_tokens.as_ref()),
            discovered.and_then(|entry| entry.max_output_tokens.as_ref()),
            fallback.max_output_tokens.value,
        ),
        tool_calling: resolve_value(
            model.and_then(|entry| entry.tool_calling.as_ref()),
            discovered.and_then(|entry| entry.tool_calling.as_ref()),
            fallback.tool_calling.value,
        ),
        image_input: resolve_value(
            model.and_then(|entry| entry.image_input.as_ref()),
            discovered.and_then(|entry| entry.image_input.as_ref()),
            fallback.image_input.value,
        ),
        reasoning: resolve_value(
            model.and_then(|entry| entry.reasoning.as_ref()),
            discovered.and_then(|entry| entry.reasoning.as_ref()),
            fallback.reasoning.value,
        ),
        reasoning_replay: resolve_value(
            model.and_then(|entry| entry.reasoning_replay.as_ref()),
            discovered.and_then(|entry| entry.reasoning_replay.as_ref()),
            fallback.reasoning_replay.value,
        ),
    };
    if !capabilities.tool_calling.value {
        return Err(ConfigError::validation(
            model_path(provider_id, model_id, "tool_calling"),
            "tool_calling must be true in v1; code mode requires function tools",
        ));
    }
    Ok(capabilities)
}

fn resolve_value<T: Clone>(user: Option<&T>, discovered: Option<&T>, fallback: T) -> Resolved<T> {
    if let Some(value) = user {
        Resolved::new(value.clone(), Provenance::User)
    } else if let Some(value) = discovered {
        Resolved::new(value.clone(), Provenance::Discovered)
    } else {
        Resolved::fallback(fallback)
    }
}

/// Kind of a schema-driven GUI control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingType {
    /// Free-form string.
    String,
    /// Ordered list of strings.
    StringList,
    /// Positive or non-negative integer.
    Integer,
    /// Floating-point number.
    Float,
    /// Boolean toggle.
    Boolean,
    /// Finite ratio strictly between 0 and 1.
    Ratio,
    /// Compaction threshold accepting either a percentage/ratio of `W` or an exact token integer.
    Threshold,
    /// One value from a fixed enumeration.
    Enum(&'static [&'static str]),
    /// HTTP(S) URL.
    Url,
    /// `credential:<name>` or `env:<VAR>` reference.
    CredentialReference,
    /// One of the selected model's reasoning levels.
    ReasoningLevel,
    /// Table of settings.
    Table,
    /// Map from dynamic keys to tables.
    Map,
}

/// Default value metadata for one setting.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SettingDefault {
    /// Required setting with no default.
    Required,
    /// Optional setting with no value until the user sets it.
    Optional,
    /// Boolean default.
    Bool(bool),
    /// Integer default.
    Integer(u64),
    /// Floating-point default.
    Float(f64),
    /// String default.
    String(&'static str),
    /// Enum default.
    Enum(&'static str),
    /// Configuration schema version.
    Version(u32),
    /// Computed default described in text (for example the provider key).
    Computed(&'static str),
}

/// Validation metadata for one setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingValidation {
    /// Inclusive minimum for integer settings.
    pub min: Option<u64>,
    /// Inclusive maximum for integer settings.
    pub max: Option<u64>,
    /// Human-readable rules for values that are not a simple integer range.
    pub rules: &'static [&'static str],
}

impl SettingValidation {
    /// No additional constraints.
    pub const ANY: Self = Self {
        min: None,
        max: None,
        rules: &[],
    };

    /// Must be a non-empty string.
    pub const NON_EMPTY: Self = Self {
        min: None,
        max: None,
        rules: &["must not be empty"],
    };

    /// Must be a ratio strictly between 0 and 1.
    pub const RATIO: Self = Self {
        min: None,
        max: None,
        rules: &["must be finite and strictly between 0 and 1"],
    };

    /// Must be a valid HTTP(S) URL.
    pub const URL: Self = Self {
        min: None,
        max: None,
        rules: &["must be a valid http or https URL"],
    };

    /// Must be a valid credential reference.
    pub const CREDENTIAL: Self = Self {
        min: None,
        max: None,
        rules: &["must be credential:<name> or env:<VAR>"],
    };
}

/// Which configuration section a setting belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingSection {
    /// Top-level document.
    Root,
    /// `[agent]`.
    Agent,
    /// `[permissions]`.
    Permissions,
    /// `[compaction]`.
    Compaction,
    /// `[limits]`.
    Limits,
    /// `[providers.<name>]`.
    Provider,
    /// `[providers.<name>.models.<id>]`.
    Model,
    /// `[providers.<name>.models.<id>.reasoning]`.
    ModelReasoning,
}

/// Restart semantics for one setting. Every v1 setting is live for the next model request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingRestart {
    /// Applies to the next model request without restarting Harutal.
    Live,
    /// Requires an application restart.
    RestartRequired,
}

/// Schema and help metadata for one user-facing v1 setting.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SettingSpec {
    /// Canonical dotted path; `<name>` and `<id>` are dynamic provider/model segments.
    pub path: &'static str,
    /// Configuration section containing the setting.
    pub section: SettingSection,
    /// TOML key name.
    pub key: &'static str,
    /// Short GUI label.
    pub label: &'static str,
    /// GUI control type.
    pub value_type: SettingType,
    /// Default value metadata.
    pub default: SettingDefault,
    /// Help text shown in the GUI.
    pub help: &'static str,
    /// Validation rules.
    pub validation: SettingValidation,
    /// Restart semantics.
    pub restart: SettingRestart,
    /// Whether the user may edit the setting in the GUI.
    pub user_editable: bool,
}

const PERMISSION_MODE_VALUES: &[&str] = &["read-only", "workspace-write", "danger-full-access"];
const API_PROTOCOL_VALUES: &[&str] = &["responses", "chat_completions"];
const RESPONSE_STATE_VALUES: &[&str] = &["autodetect", "stateless", "stateful"];
const ORDERED_RATIOS: &[&str] = &[
    "thresholds accept % (or 0..1 ratio) of native context W or an exact token count, and must satisfy reminder < hard_push < enforce < complete",
];
const STATEFUL_ONLY_RESPONSES: &[&str] =
    &["stateful is accepted only when api = \"responses\"; Chat Completions is always stateless"];
const TOOL_CALLING_TRUE: &[&str] = &["must be true in v1; code mode requires function tools"];
const REASONING_LEVEL_RULE: &[&str] = &[
    "must be one of the selected model's reasoning levels, or empty/omitted for the model default",
];
const REASONING_LEVELS_RULE: &[&str] = &[
    "non-empty, unique ordered levels",
    "default must be one of the levels when present",
];
const MAX_RETRIES_RULE: &[&str] = &["must be between 0 and 10"];
const TIMEOUT_RULE: &[&str] = &["must be greater than 0 and at most 600000 ms"];
const PROGRAM_TIMEOUT_RULE: &[&str] =
    &["must be greater than 0, at most 600000 ms, and not exceed limits.max_timeout_ms"];
const SHELL_TIMEOUT_RULE: &[&str] =
    &["must be greater than 0, at most 600000 ms, and not exceed limits.max_timeout_ms"];
const IMAGE_TOTAL_RULE: &[&str] = &["must be at least limits.max_image_bytes"];
const PROVIDER_KEY_RULE: &[&str] = &["must name an existing [providers.<name>] entry"];
const MODEL_ID_RULE: &[&str] = &["wire model id discovered or entered manually"];

/// Schema metadata for every user-facing v1 setting.
pub static SETTING_SPECS: &[SettingSpec] = &[
    SettingSpec {
        path: "version",
        section: SettingSection::Root,
        key: "version",
        label: "Config version",
        value_type: SettingType::Integer,
        default: SettingDefault::Version(CONFIG_VERSION),
        help: "Mandatory configuration schema version; must be 1. Newer versions open read-only.",
        validation: SettingValidation {
            min: Some(1),
            max: Some(1),
            rules: &["must be 1"],
        },
        restart: SettingRestart::Live,
        user_editable: false,
    },
    SettingSpec {
        path: "agent.provider",
        section: SettingSection::Agent,
        key: "provider",
        label: "Provider",
        value_type: SettingType::String,
        default: SettingDefault::String(DEFAULT_AGENT_PROVIDER),
        help: "Key of the provider entry in [providers] used for agent requests.",
        validation: SettingValidation {
            min: None,
            max: None,
            rules: PROVIDER_KEY_RULE,
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "agent.model",
        section: SettingSection::Agent,
        key: "model",
        label: "Model",
        value_type: SettingType::String,
        default: SettingDefault::String(DEFAULT_AGENT_MODEL),
        help: "Wire model id sent to the selected provider.",
        validation: SettingValidation {
            min: None,
            max: None,
            rules: MODEL_ID_RULE,
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "agent.reasoning",
        section: SettingSection::Agent,
        key: "reasoning",
        label: "Reasoning level",
        value_type: SettingType::ReasoningLevel,
        default: SettingDefault::Computed("model default"),
        help: "Optional reasoning effort level; omit or set empty to use the model default.",
        validation: SettingValidation {
            min: None,
            max: None,
            rules: REASONING_LEVEL_RULE,
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "agent.system_prompt",
        section: SettingSection::Agent,
        key: "system_prompt",
        label: "System prompt",
        value_type: SettingType::String,
        default: SettingDefault::String(DEFAULT_SYSTEM_PROMPT),
        help: "Editable agent system prompt; harness instructions and AGENTS.md are separate.",
        validation: SettingValidation::ANY,
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "agent.output_limit_tokens",
        section: SettingSection::Agent,
        key: "output_limit_tokens",
        label: "Output limit tokens",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_OUTPUT_LIMIT_TOKENS),
        help: "Requested output tokens per request and compaction reserve O; clamped to the model maximum.",
        validation: SettingValidation {
            min: Some(1),
            max: None,
            rules: &["must be greater than 0"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "agent.max_steps_per_turn",
        section: SettingSection::Agent,
        key: "max_steps_per_turn",
        label: "Max steps per turn",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_MAX_STEPS_PER_TURN as u64),
        help: "Maximum top-level steps in one turn before ending with reason limit.",
        validation: SettingValidation {
            min: Some(1),
            max: None,
            rules: &["must be greater than 0"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "permissions.mode",
        section: SettingSection::Permissions,
        key: "mode",
        label: "Permission mode",
        value_type: SettingType::Enum(PERMISSION_MODE_VALUES),
        default: SettingDefault::Enum("workspace-write"),
        help: "Session-wide permission mode for file tools, shell, and outside-workspace paths.",
        validation: SettingValidation {
            min: None,
            max: None,
            rules: &["must be read-only, workspace-write, or danger-full-access"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "compaction.auto",
        section: SettingSection::Compaction,
        key: "auto",
        label: "Automatic compaction",
        value_type: SettingType::Boolean,
        default: SettingDefault::Bool(true),
        help: "Enable automatic reminders and host complete compaction.",
        validation: SettingValidation::ANY,
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "compaction.reminder_ratio",
        section: SettingSection::Compaction,
        key: "reminder_ratio",
        label: "Reminder threshold",
        value_type: SettingType::Threshold,
        default: SettingDefault::Float(0.40),
        help: "Soft reminder threshold: percentage of model context W (e.g. 40% or 0.40) or exact token count (e.g. 400000).",
        validation: SettingValidation {
            min: None,
            max: None,
            rules: ORDERED_RATIOS,
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "compaction.hard_push_ratio",
        section: SettingSection::Compaction,
        key: "hard_push_ratio",
        label: "Hard-push threshold",
        value_type: SettingType::Threshold,
        default: SettingDefault::Float(0.50),
        help: "Harsher reminder threshold: percentage of model context W or exact token count.",
        validation: SettingValidation {
            min: None,
            max: None,
            rules: ORDERED_RATIOS,
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "compaction.enforce_ratio",
        section: SettingSection::Compaction,
        key: "enforce_ratio",
        label: "Enforcement threshold",
        value_type: SettingType::Threshold,
        default: SettingDefault::Float(0.60),
        help: "Enforcement tier threshold requiring a committed context.compact: percentage of W or exact token count.",
        validation: SettingValidation {
            min: None,
            max: None,
            rules: ORDERED_RATIOS,
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "compaction.complete_ratio",
        section: SettingSection::Compaction,
        key: "complete_ratio",
        label: "Complete threshold",
        value_type: SettingType::Threshold,
        default: SettingDefault::Float(0.80),
        help: "Host complete compaction threshold: percentage of model context W or exact token count.",
        validation: SettingValidation {
            min: None,
            max: None,
            rules: ORDERED_RATIOS,
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "compaction.retain_ratio",
        section: SettingSection::Compaction,
        key: "retain_ratio",
        label: "Retain ratio",
        value_type: SettingType::Ratio,
        default: SettingDefault::Float(0.20),
        help: "Recent tail kept verbatim by complete compaction as a ratio of projected characters.",
        validation: SettingValidation {
            min: None,
            max: None,
            rules: &["must be finite and strictly between 0 and 1"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "compaction.safety_margin_tokens",
        section: SettingSection::Compaction,
        key: "safety_margin_tokens",
        label: "Safety margin tokens",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_SAFETY_MARGIN_TOKENS),
        help: "Safety margin B in E = max(0, W - O - B).",
        validation: SettingValidation {
            min: Some(0),
            max: None,
            rules: &["must be a non-negative integer"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "compaction.max_summary_chars",
        section: SettingSection::Compaction,
        key: "max_summary_chars",
        label: "Max summary characters",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_MAX_SUMMARY_CHARS),
        help: "Exact Unicode character cap for compaction summaries.",
        validation: SettingValidation {
            min: Some(1),
            max: None,
            rules: &["must be greater than 0"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "compaction.reminder_interval_tokens",
        section: SettingSection::Compaction,
        key: "reminder_interval_tokens",
        label: "Reminder interval tokens",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_REMINDER_INTERVAL_TOKENS),
        help: "Minimum additional provider-reported input tokens before the same compaction reminder tier is sent again; 0 repeats on every due request.",
        validation: SettingValidation {
            min: Some(0),
            max: None,
            rules: &["must be a non-negative integer"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "limits.program_timeout_ms",
        section: SettingSection::Limits,
        key: "program_timeout_ms",
        label: "Program timeout (ms)",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_PROGRAM_TIMEOUT_MS),
        help: "Default timeout for one Python program run.",
        validation: SettingValidation {
            min: Some(1),
            max: Some(MAX_TIMEOUT_MS_CEILING),
            rules: PROGRAM_TIMEOUT_RULE,
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "limits.max_timeout_ms",
        section: SettingSection::Limits,
        key: "max_timeout_ms",
        label: "Max timeout (ms)",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_MAX_TIMEOUT_MS),
        help: "Hard ceiling for program and shell timeouts.",
        validation: SettingValidation {
            min: Some(1),
            max: Some(MAX_TIMEOUT_MS_CEILING),
            rules: TIMEOUT_RULE,
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "limits.max_output_bytes",
        section: SettingSection::Limits,
        key: "max_output_bytes",
        label: "Max output bytes",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_MAX_OUTPUT_BYTES),
        help: "Cap on combined program logs and result bytes.",
        validation: SettingValidation {
            min: Some(1),
            max: Some(MAX_OUTPUT_BYTES_CEILING),
            rules: &["must be greater than 0"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "limits.max_memory_mb",
        section: SettingSection::Limits,
        key: "max_memory_mb",
        label: "Max memory (MiB)",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_MAX_MEMORY_MB),
        help: "Worker memory cap in mebibytes.",
        validation: SettingValidation {
            min: Some(1),
            max: Some(MAX_MEMORY_MB_CEILING),
            rules: &["must be greater than 0"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "limits.max_tool_calls",
        section: SettingSection::Limits,
        key: "max_tool_calls",
        label: "Max tool calls",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_MAX_TOOL_CALLS as u64),
        help: "Maximum host tool calls per program, including failures and denials.",
        validation: SettingValidation {
            min: Some(1),
            max: Some(MAX_TOOL_CALLS_CEILING as u64),
            rules: &["must be greater than 0"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "limits.shell_timeout_ms",
        section: SettingSection::Limits,
        key: "shell_timeout_ms",
        label: "Shell timeout (ms)",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_SHELL_TIMEOUT_MS),
        help: "Default timeout for one shell.exec command.",
        validation: SettingValidation {
            min: Some(1),
            max: Some(MAX_TIMEOUT_MS_CEILING),
            rules: SHELL_TIMEOUT_RULE,
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "limits.max_shell_output_bytes",
        section: SettingSection::Limits,
        key: "max_shell_output_bytes",
        label: "Max shell output bytes",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_MAX_SHELL_OUTPUT_BYTES),
        help: "Cap on captured shell output bytes.",
        validation: SettingValidation {
            min: Some(1),
            max: Some(MAX_OUTPUT_BYTES_CEILING),
            rules: &["must be greater than 0"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "limits.max_image_bytes",
        section: SettingSection::Limits,
        key: "max_image_bytes",
        label: "Max image bytes",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_MAX_IMAGE_BYTES),
        help: "Maximum bytes for one user-attached PNG, JPEG, or WebP image.",
        validation: SettingValidation {
            min: Some(1),
            max: Some(MAX_OUTPUT_BYTES_CEILING),
            rules: &["must be greater than 0"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "limits.max_images_per_message",
        section: SettingSection::Limits,
        key: "max_images_per_message",
        label: "Max images per message",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_MAX_IMAGES_PER_MESSAGE as u64),
        help: "Maximum images attached to one user message.",
        validation: SettingValidation {
            min: Some(1),
            max: Some(MAX_IMAGES_PER_MESSAGE_CEILING as u64),
            rules: &["must be greater than 0"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "limits.max_message_image_bytes",
        section: SettingSection::Limits,
        key: "max_message_image_bytes",
        label: "Max message image bytes",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_MAX_MESSAGE_IMAGE_BYTES),
        help: "Maximum total raw image bytes across one user message.",
        validation: SettingValidation {
            min: Some(1),
            max: Some(MAX_OUTPUT_BYTES_CEILING),
            rules: IMAGE_TOTAL_RULE,
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "providers.<name>.display_name",
        section: SettingSection::Provider,
        key: "display_name",
        label: "Display name",
        value_type: SettingType::String,
        default: SettingDefault::Computed("provider key"),
        help: "Name shown in the GUI; defaults to the provider key.",
        validation: SettingValidation::ANY,
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "providers.<name>.base_url",
        section: SettingSection::Provider,
        key: "base_url",
        label: "Base URL",
        value_type: SettingType::Url,
        default: SettingDefault::Required,
        help: "OpenAI-compatible API base URL; HTTP(S) only, trailing slash normalized.",
        validation: SettingValidation::URL,
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "providers.<name>.api",
        section: SettingSection::Provider,
        key: "api",
        label: "API protocol",
        value_type: SettingType::Enum(API_PROTOCOL_VALUES),
        default: SettingDefault::Enum("responses"),
        help: "Explicit OpenAI-compatible wire protocol for this provider; no automatic fallback.",
        validation: SettingValidation {
            min: None,
            max: None,
            rules: &["must be responses or chat_completions"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "providers.<name>.response_state",
        section: SettingSection::Provider,
        key: "response_state",
        label: "Response state",
        value_type: SettingType::Enum(RESPONSE_STATE_VALUES),
        default: SettingDefault::Enum("autodetect"),
        help: "Responses state mode; autodetect starts stateful and falls back to stateless when the provider rejects chain continuation, remembering the result per provider. Stateful keeps provider-side state with retention implications.",
        validation: SettingValidation {
            min: None,
            max: None,
            rules: STATEFUL_ONLY_RESPONSES,
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "providers.<name>.credential",
        section: SettingSection::Provider,
        key: "credential",
        label: "API key",
        value_type: SettingType::CredentialReference,
        default: SettingDefault::Required,
        help: "API key stored in the OS keychain (or 0600 fallback file), or read from the provider's derived environment variable; secrets never live in config.",
        validation: SettingValidation::CREDENTIAL,
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "providers.<name>.timeout_ms",
        section: SettingSection::Provider,
        key: "timeout_ms",
        label: "Request timeout (ms)",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_PROVIDER_TIMEOUT_MS),
        help: "Connect/read/total request timeout in milliseconds.",
        validation: SettingValidation {
            min: Some(1),
            max: Some(MAX_TIMEOUT_MS_CEILING),
            rules: TIMEOUT_RULE,
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "providers.<name>.max_retries",
        section: SettingSection::Provider,
        key: "max_retries",
        label: "Max retries",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_MAX_RETRIES as u64),
        help: "Retries for transient failures before output; exponential backoff from 2 s with jitter.",
        validation: SettingValidation {
            min: Some(0),
            max: Some(MAX_RETRIES_LIMIT as u64),
            rules: MAX_RETRIES_RULE,
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "providers.<name>.prompt_cache_key",
        section: SettingSection::Provider,
        key: "prompt_cache_key",
        label: "Prompt cache key",
        value_type: SettingType::Boolean,
        default: SettingDefault::Bool(false),
        help: "Send a stable prompt_cache_key (the session id) on every request so providers with automatic prefix caching can reuse the conversation prefix; enable only for providers that support the field.",
        validation: SettingValidation::ANY,
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "providers.<name>.models",
        section: SettingSection::Provider,
        key: "models",
        label: "Model overrides",
        value_type: SettingType::Map,
        default: SettingDefault::Optional,
        help: "User capability overrides keyed by wire model id; omitted fields come from discovery or fallback.",
        validation: SettingValidation::ANY,
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "providers.<name>.models.<id>.context_window",
        section: SettingSection::Model,
        key: "context_window",
        label: "Context window",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(CONTEXT_WINDOW_BASELINE),
        help: "User override for model context window W; unknown models fall back to 1,000,000 tokens. Windows below 1,000,000 warn.",
        validation: SettingValidation {
            min: Some(1),
            max: None,
            rules: &["must be a positive 64-bit integer"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "providers.<name>.models.<id>.max_output_tokens",
        section: SettingSection::Model,
        key: "max_output_tokens",
        label: "Max output tokens",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_OUTPUT_LIMIT_TOKENS),
        help: "User override for maximum output tokens; unknown models fall back to 128,000.",
        validation: SettingValidation {
            min: Some(1),
            max: None,
            rules: &["must be a positive 64-bit integer"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "providers.<name>.models.<id>.tool_calling",
        section: SettingSection::Model,
        key: "tool_calling",
        label: "Tool calling",
        value_type: SettingType::Boolean,
        default: SettingDefault::Bool(true),
        help: "Whether the model supports function tools; must be true in v1 because code mode requires run_code.",
        validation: SettingValidation {
            min: None,
            max: None,
            rules: TOOL_CALLING_TRUE,
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "providers.<name>.models.<id>.image_input",
        section: SettingSection::Model,
        key: "image_input",
        label: "Image input",
        value_type: SettingType::Boolean,
        default: SettingDefault::Bool(false),
        help: "Whether the model accepts user-attached image input; enables composer image attachments.",
        validation: SettingValidation::ANY,
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "providers.<name>.models.<id>.reasoning_replay",
        section: SettingSection::Model,
        key: "reasoning_replay",
        label: "Reasoning replay",
        value_type: SettingType::Boolean,
        default: SettingDefault::Bool(false),
        help: "Whether the route requires prior reasoning_content replay for every assistant turn when tools are active; defaults to false and is never inferred from provider or model names.",
        validation: SettingValidation::ANY,
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "providers.<name>.models.<id>.reasoning",
        section: SettingSection::Model,
        key: "reasoning",
        label: "Reasoning capability",
        value_type: SettingType::Table,
        default: SettingDefault::Computed("unsupported"),
        help: "Typed reasoning capability; defaults to unsupported when omitted.",
        validation: SettingValidation::ANY,
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "providers.<name>.models.<id>.reasoning.supported",
        section: SettingSection::ModelReasoning,
        key: "supported",
        label: "Reasoning supported",
        value_type: SettingType::Boolean,
        default: SettingDefault::Bool(false),
        help: "Whether the model supports reasoning effort levels.",
        validation: SettingValidation::ANY,
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "providers.<name>.models.<id>.reasoning.levels",
        section: SettingSection::ModelReasoning,
        key: "levels",
        label: "Reasoning levels",
        value_type: SettingType::StringList,
        default: SettingDefault::Optional,
        help: "Ordered, non-empty, unique reasoning levels accepted by the model.",
        validation: SettingValidation {
            min: None,
            max: None,
            rules: REASONING_LEVELS_RULE,
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "providers.<name>.models.<id>.reasoning.default",
        section: SettingSection::ModelReasoning,
        key: "default",
        label: "Default reasoning level",
        value_type: SettingType::String,
        default: SettingDefault::Optional,
        help: "Default reasoning level; must be one of the configured levels when present.",
        validation: SettingValidation {
            min: None,
            max: None,
            rules: &["must be one of reasoning.levels"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
];

/// Returns the schema metadata for every user-facing v1 setting.
#[must_use]
pub fn setting_specs() -> &'static [SettingSpec] {
    SETTING_SPECS
}

/// Looks up the schema metadata for a setting path.
///
/// Dynamic provider and model segments may be given literally or as `*`; template paths using
/// `<name>` and `<id>` match as well.
#[must_use]
pub fn setting_spec(path: &str) -> Option<&'static SettingSpec> {
    if let Some(spec) = SETTING_SPECS.iter().find(|spec| spec.path == path) {
        return Some(spec);
    }
    let input: Vec<&str> = path.split('.').collect();
    SETTING_SPECS
        .iter()
        .find(|spec| path_matches(spec.path, &input))
}

fn path_matches(template: &str, input: &[&str]) -> bool {
    let template_segments: Vec<&str> = template.split('.').collect();
    if template_segments.len() != input.len() {
        return false;
    }
    template_segments
        .iter()
        .zip(input)
        .all(|(expected, actual)| {
            if expected.starts_with('<') && expected.ends_with('>') {
                !actual.is_empty()
            } else {
                expected == actual
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn credential() -> CredentialRef {
        CredentialRef::parse("credential:openai").unwrap()
    }

    fn provider(api: ApiProtocol, state: ResponseState) -> ProviderConfig {
        ProviderConfig {
            display_name: "OpenAI".to_owned(),
            base_url: BaseUrl::parse("https://api.openai.com/v1/").unwrap(),
            api,
            response_state: state,
            credential: credential(),
            timeout_ms: DEFAULT_PROVIDER_TIMEOUT_MS,
            max_retries: DEFAULT_MAX_RETRIES,
            prompt_cache_key: false,
            models: BTreeMap::new(),
        }
    }

    fn model_with_tool_calling(tool_calling: bool) -> ModelConfig {
        ModelConfig {
            tool_calling: Some(tool_calling),
            ..ModelConfig::default()
        }
    }

    #[test]
    fn defaults_match_v1_spec() {
        let config = ConfigV1::default();
        assert_eq!(config.version, 1);
        assert_eq!(config.agent.provider.as_ref(), "openai");
        assert_eq!(config.agent.model.as_ref(), "gpt-5.2");
        assert_eq!(config.agent.reasoning, None);
        assert_eq!(config.agent.output_limit_tokens.get(), 128_000);
        assert_eq!(config.agent.max_steps_per_turn.get(), 100);
        assert_eq!(config.permissions.mode, PermissionMode::WorkspaceWrite);
        assert_eq!(
            config.compaction.reminder_ratio,
            CompactionThreshold::ratio(0.40).unwrap()
        );
        assert_eq!(
            config.compaction.hard_push_ratio,
            CompactionThreshold::ratio(0.50).unwrap()
        );
        assert_eq!(
            config.compaction.enforce_ratio,
            CompactionThreshold::ratio(0.60).unwrap()
        );
        assert_eq!(
            config.compaction.complete_ratio,
            CompactionThreshold::ratio(0.80).unwrap()
        );
        assert_eq!(config.compaction.retain_ratio.get(), 0.20);
        assert_eq!(config.compaction.safety_margin_tokens, 2_048);
        assert_eq!(config.compaction.max_summary_chars.get(), 128_000);
        assert_eq!(config.compaction.reminder_interval_tokens, 50_000);
        assert_eq!(config.limits.program_timeout_ms, 300_000);
        assert_eq!(config.limits.max_timeout_ms, 600_000);
        assert_eq!(config.limits.max_output_bytes, 67_108_864);
        assert_eq!(config.limits.max_memory_mb, 512);
        assert_eq!(config.limits.max_tool_calls, 2_048);
        assert_eq!(config.limits.shell_timeout_ms, 300_000);
        assert_eq!(config.limits.max_shell_output_bytes, 1_048_576);
        assert_eq!(config.limits.max_image_bytes, 10_485_760);
        assert_eq!(config.limits.max_images_per_message, 8);
        assert_eq!(config.limits.max_message_image_bytes, 20_971_520);
        config.validate().unwrap();
    }

    #[test]
    fn toml_round_trip_preserves_typed_values() {
        let mut config = ConfigV1::default();
        config.providers.insert(
            provider_id("openai"),
            provider(ApiProtocol::Responses, ResponseState::Stateful),
        );
        config.agent.reasoning = Some(ReasoningLevel::try_new("medium").unwrap());
        let text = toml::to_string(&config).unwrap();
        let parsed: ConfigV1 = toml::from_str(&text).unwrap();
        assert_eq!(parsed, config);
        assert!(text.contains("version = 1"));
        assert!(text.contains("response_state = \"stateful\""));
    }

    #[test]
    fn empty_reasoning_string_means_model_default() {
        let config: ConfigV1 = toml::from_str("version = 1\n[agent]\nreasoning = \"\"\n").unwrap();
        assert_eq!(config.agent.reasoning, None);
    }

    #[test]
    fn version_must_be_one() {
        let error = ConfigV1 {
            version: 2,
            ..ConfigV1::default()
        }
        .validate()
        .unwrap_err();
        assert!(matches!(error, ConfigError::Validation { .. }));
    }

    #[test]
    fn invalid_ratio_ordering_is_rejected() {
        let mut config = ConfigV1::default();
        config.compaction.reminder_ratio = CompactionThreshold::ratio(0.70).unwrap();
        let error = config.validate().unwrap_err();
        match error {
            ConfigError::Validation { issues } => {
                assert!(issues.iter().any(|issue| issue.path == "compaction"));
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn ratios_outside_open_unit_interval_fail_deserialization() {
        for bad in ["0.0", "1.0", "1.5", "-0.1", "0", "-5"] {
            let text = format!("version = 1\n[compaction]\nreminder_ratio = {bad}\n");
            assert!(
                toml::from_str::<ConfigV1>(&text).is_err(),
                "threshold {bad}"
            );
        }
    }

    #[test]
    fn exact_token_thresholds_round_trip_and_validate_mixed_ordering() {
        let toml_text = r#"
version = 1

[compaction]
reminder_ratio = 350000
hard_push_ratio = 0.50
enforce_ratio = 650000
complete_ratio = 0.80
"#;
        let config: ConfigV1 = toml::from_str(toml_text).unwrap();
        assert_eq!(
            config.compaction.reminder_ratio,
            CompactionThreshold::Tokens(nonzero(350_000))
        );
        assert_eq!(
            config.compaction.hard_push_ratio,
            CompactionThreshold::ratio(0.50).unwrap()
        );
        assert_eq!(
            config.compaction.enforce_ratio,
            CompactionThreshold::Tokens(nonzero(650_000))
        );
        assert_eq!(
            config.compaction.complete_ratio,
            CompactionThreshold::ratio(0.80).unwrap()
        );
        config.validate().unwrap();

        let serialized = toml::to_string(&config).unwrap();
        assert!(serialized.contains("reminder_ratio = 350000"));
        assert!(serialized.contains("enforce_ratio = 650000"));
        let reparsed: ConfigV1 = toml::from_str(&serialized).unwrap();
        assert_eq!(reparsed, config);

        // Mixed ordering violation on default 1M window: 550,000 >= 0.50 (500,000).
        let bad_mixed = r#"
version = 1

[compaction]
reminder_ratio = 550000
hard_push_ratio = 0.50
"#;
        let bad_cfg: ConfigV1 = toml::from_str(bad_mixed).unwrap();
        assert!(bad_cfg.validate().is_err());
    }

    #[test]
    fn stateful_responses_is_rejected_for_chat_completions() {
        let mut config = ConfigV1::default();
        config.providers.insert(
            provider_id("openai"),
            provider(ApiProtocol::ChatCompletions, ResponseState::Stateful),
        );
        let error = config.validate().unwrap_err();
        match error {
            ConfigError::Validation { issues } => {
                assert!(
                    issues
                        .iter()
                        .any(|issue| issue.path == "providers.openai.response_state")
                );
            }
            other => panic!("unexpected error: {other}"),
        }
        config
            .providers
            .get_mut(&provider_id("openai"))
            .unwrap()
            .response_state = ResponseState::Stateless;
        config.validate().unwrap();
    }

    #[test]
    fn prompt_cache_key_defaults_off_and_round_trips_when_enabled() {
        let config: ConfigV1 = toml::from_str(
            "version = 1\n[providers.p]\nbase_url = \"https://example.com/v1\"\ncredential = \"credential:p\"\n",
        )
        .unwrap();
        assert!(!config.providers[&provider_id("p")].prompt_cache_key);
        let mut enabled = ConfigV1::default();
        let mut entry = provider(ApiProtocol::Responses, ResponseState::Autodetect);
        entry.prompt_cache_key = true;
        enabled.providers.insert(provider_id("p"), entry);
        enabled.validate().unwrap();
        let text = toml::to_string(&enabled).unwrap();
        assert!(text.contains("prompt_cache_key = true"));
        let parsed: ConfigV1 = toml::from_str(&text).unwrap();
        assert!(parsed.providers[&provider_id("p")].prompt_cache_key);
        let spec = setting_spec("providers.<name>.prompt_cache_key").expect("spec");
        assert_eq!(spec.value_type, SettingType::Boolean);
        assert_eq!(spec.default, SettingDefault::Bool(false));
    }

    #[test]
    fn autodetect_is_the_default_responses_state_and_starts_stateful() {
        let config: ConfigV1 = toml::from_str(
            "version = 1\n[providers.p]\nbase_url = \"https://example.com/v1\"\ncredential = \"credential:p\"\n",
        )
        .unwrap();
        let provider = &config.providers[&provider_id("p")];
        assert_eq!(provider.response_state, ResponseState::Autodetect);
        assert_eq!(ResponseState::default(), ResponseState::Autodetect);
        assert_eq!(ResponseState::Autodetect.as_str(), "autodetect");
        assert_eq!(
            provider.request_protocol(),
            RequestProtocol::Responses {
                state: ResponsesRequestState::Stateful {
                    previous_response_id: None,
                },
            },
            "autodetect starts stateful before any detection exists"
        );
        config.validate().unwrap();
    }

    #[test]
    fn autodetect_is_inert_for_chat_completions_but_stateful_is_rejected() {
        let mut config = ConfigV1::default();
        config.providers.insert(
            provider_id("openai"),
            provider(ApiProtocol::ChatCompletions, ResponseState::Autodetect),
        );
        config.validate().unwrap();
        assert_eq!(
            config.providers[&provider_id("openai")].request_protocol(),
            RequestProtocol::ChatCompletions
        );
        assert!(
            !ResponseState::Autodetect.is_responses_only(),
            "autodetect is accepted for any protocol"
        );
        assert!(ResponseState::Stateful.is_responses_only());
        config
            .providers
            .get_mut(&provider_id("openai"))
            .unwrap()
            .response_state = ResponseState::Stateful;
        assert!(config.validate().is_err());
    }

    #[test]
    fn autodetect_responses_emits_a_retention_and_fallback_warning() {
        let mut config = ConfigV1::default();
        config.providers.insert(
            provider_id("openai"),
            provider(ApiProtocol::Responses, ResponseState::Autodetect),
        );
        let warnings = config.warnings();
        let warning = warnings
            .iter()
            .find(|warning| warning.path == "providers.openai.response_state")
            .expect("autodetect warning");
        assert!(warning.message.contains("falls back to stateless"));
    }

    #[test]
    fn stateful_responses_is_allowed_with_responses_api() {
        let mut config = ConfigV1::default();
        config.providers.insert(
            provider_id("openai"),
            provider(ApiProtocol::Responses, ResponseState::Stateful),
        );
        config.validate().unwrap();
        assert_eq!(
            config.providers[&provider_id("openai")].request_protocol(),
            RequestProtocol::Responses {
                state: ResponsesRequestState::Stateful {
                    previous_response_id: None,
                },
            }
        );
    }

    #[test]
    fn tool_calling_false_is_rejected() {
        let mut config = ConfigV1::default();
        let mut openai = provider(ApiProtocol::Responses, ResponseState::Stateless);
        openai
            .models
            .insert(model_id("gpt-5.2"), model_with_tool_calling(false));
        config.providers.insert(provider_id("openai"), openai);
        let error = config.validate().unwrap_err();
        match error {
            ConfigError::Validation { issues } => {
                assert!(
                    issues
                        .iter()
                        .any(|issue| issue.path == "providers.openai.models.gpt-5.2.tool_calling")
                );
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn limits_validation_rejects_impossible_combinations() {
        let mut config = ConfigV1::default();
        config.limits.max_timeout_ms = 1_000;
        config.limits.program_timeout_ms = 2_000;
        config.limits.max_image_bytes = 100;
        config.limits.max_message_image_bytes = 50;
        let error = config.validate().unwrap_err();
        match error {
            ConfigError::Validation { issues } => {
                let paths: Vec<&str> = issues.iter().map(|issue| issue.path.as_str()).collect();
                assert!(paths.contains(&"limits.max_timeout_ms"));
                assert!(paths.contains(&"limits.max_message_image_bytes"));
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn reasoning_level_must_be_one_of_explicit_model_levels() {
        let mut config = ConfigV1::default();
        config.agent.reasoning = Some(ReasoningLevel::try_new("xhigh").unwrap());
        let mut openai = provider(ApiProtocol::Responses, ResponseState::Stateless);
        let levels = vec![
            ReasoningLevel::try_new("low").unwrap(),
            ReasoningLevel::try_new("medium").unwrap(),
        ];
        openai.models.insert(
            model_id("gpt-5.2"),
            ModelConfig {
                reasoning: Some(
                    ReasoningCapability::supported(
                        levels,
                        Some(ReasoningLevel::try_new("low").unwrap()),
                    )
                    .unwrap(),
                ),
                ..ModelConfig::default()
            },
        );
        config.providers.insert(provider_id("openai"), openai);
        let error = config.validate().unwrap_err();
        match error {
            ConfigError::Validation { issues } => {
                assert!(issues.iter().any(|issue| issue.path == "agent.reasoning"));
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn capability_precedence_is_default_then_discovered_then_user() {
        let mut openai = provider(ApiProtocol::Responses, ResponseState::Stateless);
        openai.models.insert(
            model_id("gpt-5.2"),
            ModelConfig {
                context_window: Some(nonzero(500_000)),
                image_input: Some(true),
                ..ModelConfig::default()
            },
        );
        let discovered = DiscoveredModel {
            id: model_id("gpt-5.2"),
            context_window: Some(nonzero(1_000_000)),
            max_output_tokens: Some(nonzero(64_000)),
            tool_calling: Some(true),
            image_input: Some(false),
            reasoning: Some(ReasoningCapability::Unsupported),
            reasoning_replay: Some(true),
        };
        let caps = resolve_model_capabilities(
            &provider_id("openai"),
            &openai,
            &model_id("gpt-5.2"),
            Some(&discovered),
        )
        .unwrap();
        // User override wins over discovered and default.
        assert_eq!(caps.context_window.value.get(), 500_000);
        assert_eq!(caps.context_window.provenance, Provenance::User);
        assert!(caps.image_input.value);
        assert_eq!(caps.image_input.provenance, Provenance::User);
        // Discovered wins over default when no user override exists.
        assert_eq!(caps.max_output_tokens.value.get(), 64_000);
        assert_eq!(caps.max_output_tokens.provenance, Provenance::Discovered);
        assert_eq!(caps.tool_calling.provenance, Provenance::Discovered);
        assert_eq!(caps.reasoning.provenance, Provenance::Discovered);
        assert!(caps.reasoning_replay.value);
        assert_eq!(caps.reasoning_replay.provenance, Provenance::Discovered);
    }

    #[test]
    fn capability_fallback_is_one_million_context_and_128k_output() {
        let openai = provider(ApiProtocol::Responses, ResponseState::Stateless);
        let caps =
            resolve_model_capabilities(&provider_id("openai"), &openai, &model_id("unknown"), None)
                .unwrap();
        assert_eq!(caps.context_window.value.get(), 1_000_000);
        assert_eq!(caps.context_window.provenance, Provenance::Default);
        assert_eq!(caps.max_output_tokens.value.get(), 128_000);
        assert_eq!(caps.max_output_tokens.provenance, Provenance::Default);
        assert!(caps.tool_calling.value);
        assert_eq!(caps.tool_calling.provenance, Provenance::Default);
        assert!(!caps.image_input.value);
        assert_eq!(caps.reasoning.value, ReasoningCapability::Unsupported);
        assert!(!caps.reasoning_replay.value);
        assert_eq!(caps.reasoning_replay.provenance, Provenance::Default);
    }

    #[test]
    fn discovered_tool_calling_false_is_rejected() {
        let openai = provider(ApiProtocol::Responses, ResponseState::Stateless);
        let discovered = DiscoveredModel {
            id: model_id("gpt-5.2"),
            context_window: None,
            max_output_tokens: None,
            tool_calling: Some(false),
            image_input: None,
            reasoning: None,
            reasoning_replay: None,
        };
        let error = resolve_model_capabilities(
            &provider_id("openai"),
            &openai,
            &model_id("gpt-5.2"),
            Some(&discovered),
        )
        .unwrap_err();
        assert!(matches!(error, ConfigError::Validation { .. }));
    }

    #[test]
    fn reasoning_replay_precedence_metadata_and_toml_override() {
        let spec = setting_spec("providers.<name>.models.<id>.reasoning_replay").unwrap();
        assert_eq!(spec.section, SettingSection::Model);
        assert_eq!(spec.value_type, SettingType::Boolean);
        assert_eq!(spec.default, SettingDefault::Bool(false));
        assert_eq!(spec.validation, SettingValidation::ANY);
        assert!(spec.user_editable);
        assert_eq!(spec.restart, SettingRestart::Live);
        assert!(
            spec.help.contains("never inferred"),
            "help must state names are never inspected: {}",
            spec.help
        );
        assert_eq!(
            setting_spec("providers.p.models.m.reasoning_replay")
                .unwrap()
                .path,
            "providers.<name>.models.<id>.reasoning_replay"
        );

        let mut openai = provider(ApiProtocol::ChatCompletions, ResponseState::Stateless);
        openai.models.insert(
            model_id("gpt-5.2"),
            ModelConfig {
                reasoning_replay: Some(false),
                ..ModelConfig::default()
            },
        );
        let discovered = DiscoveredModel {
            id: model_id("gpt-5.2"),
            context_window: None,
            max_output_tokens: None,
            tool_calling: None,
            image_input: None,
            reasoning: None,
            reasoning_replay: Some(true),
        };
        let caps = resolve_model_capabilities(
            &provider_id("openai"),
            &openai,
            &model_id("gpt-5.2"),
            Some(&discovered),
        )
        .unwrap();
        assert!(
            !caps.reasoning_replay.value,
            "user override must win over discovery"
        );
        assert_eq!(caps.reasoning_replay.provenance, Provenance::User);

        let mut config = ConfigV1::default();
        let mut configured = provider(ApiProtocol::ChatCompletions, ResponseState::Stateless);
        configured.models.insert(
            model_id("gpt-5.2"),
            ModelConfig {
                reasoning_replay: Some(true),
                ..ModelConfig::default()
            },
        );
        config.providers.insert(provider_id("openai"), configured);
        config.validate().unwrap();
        let caps = config
            .resolve_model_capabilities(&provider_id("openai"), &model_id("gpt-5.2"), None)
            .unwrap();
        assert!(caps.reasoning_replay.value);
        assert_eq!(caps.reasoning_replay.provenance, Provenance::User);

        let parsed: ConfigV1 = toml::from_str(
            "version = 1\n[providers.p]\nbase_url = \"https://example.com/v1\"\ncredential = \"credential:p\"\n[providers.p.models.m]\nreasoning_replay = true\n",
        )
        .unwrap();
        assert_eq!(
            parsed.providers[&provider_id("p")].models[&model_id("m")].reasoning_replay,
            Some(true)
        );
    }

    #[test]
    fn every_v1_setting_has_schema_metadata_with_help_and_default() {
        let specs = setting_specs();
        for required in [
            "version",
            "agent.provider",
            "agent.model",
            "agent.reasoning",
            "agent.system_prompt",
            "agent.output_limit_tokens",
            "agent.max_steps_per_turn",
            "permissions.mode",
            "compaction.auto",
            "compaction.reminder_ratio",
            "compaction.hard_push_ratio",
            "compaction.enforce_ratio",
            "compaction.complete_ratio",
            "compaction.retain_ratio",
            "compaction.safety_margin_tokens",
            "compaction.max_summary_chars",
            "compaction.reminder_interval_tokens",
            "limits.program_timeout_ms",
            "limits.max_timeout_ms",
            "limits.max_output_bytes",
            "limits.max_memory_mb",
            "limits.max_tool_calls",
            "limits.shell_timeout_ms",
            "limits.max_shell_output_bytes",
            "limits.max_image_bytes",
            "limits.max_images_per_message",
            "limits.max_message_image_bytes",
            "providers.<name>.display_name",
            "providers.<name>.base_url",
            "providers.<name>.api",
            "providers.<name>.response_state",
            "providers.<name>.credential",
            "providers.<name>.timeout_ms",
            "providers.<name>.max_retries",
            "providers.<name>.prompt_cache_key",
            "providers.<name>.models.<id>.context_window",
            "providers.<name>.models.<id>.max_output_tokens",
            "providers.<name>.models.<id>.tool_calling",
            "providers.<name>.models.<id>.image_input",
            "providers.<name>.models.<id>.reasoning_replay",
            "providers.<name>.models.<id>.reasoning",
            "providers.<name>.models.<id>.reasoning.supported",
            "providers.<name>.models.<id>.reasoning.levels",
            "providers.<name>.models.<id>.reasoning.default",
        ] {
            let spec = setting_spec(required).unwrap_or_else(|| panic!("missing spec {required}"));
            assert!(!spec.help.is_empty(), "empty help for {required}");
            assert!(!spec.label.is_empty(), "empty label for {required}");
            assert_eq!(spec.restart, SettingRestart::Live);
        }
        assert!(!specs.is_empty());
        assert_eq!(
            setting_spec("providers.openai.models.gpt.context_window")
                .unwrap()
                .path,
            "providers.<name>.models.<id>.context_window"
        );
        assert_eq!(
            setting_spec("providers.*.models.*.image_input")
                .unwrap()
                .path,
            "providers.<name>.models.<id>.image_input"
        );
        assert!(setting_spec("agent.unknown").is_none());
        // No approximate per-image token estimator exists in v1.
        assert!(
            specs
                .iter()
                .all(|spec| !spec.path.contains("token_estimate"))
        );
    }

    #[test]
    fn schema_enum_values_match_serde_values() {
        for value in PERMISSION_MODE_VALUES {
            let text = format!("version = 1\n[permissions]\nmode = \"{value}\"\n");
            let _: ConfigV1 = toml::from_str(&text).unwrap();
        }
        for value in API_PROTOCOL_VALUES {
            let text = format!(
                "version = 1\n[providers.p]\nbase_url = \"https://example.com/v1\"\ncredential = \"credential:p\"\napi = \"{value}\"\n"
            );
            let _: ConfigV1 = toml::from_str(&text).unwrap();
        }
        for value in RESPONSE_STATE_VALUES {
            let text = format!(
                "version = 1\n[providers.p]\nbase_url = \"https://example.com/v1\"\ncredential = \"credential:p\"\nresponse_state = \"{value}\"\n"
            );
            let _: ConfigV1 = toml::from_str(&text).unwrap();
        }
    }

    #[test]
    fn timeout_ceiling_is_600_000_ms_for_program_shell_max_and_provider() {
        assert_eq!(MAX_TIMEOUT_MS_CEILING, 600_000);
        // Defaults preserve the 300_000 / 600_000 relationship and are valid.
        let defaults = ConfigV1::default();
        assert_eq!(defaults.limits.program_timeout_ms, 300_000);
        assert_eq!(defaults.limits.max_timeout_ms, 600_000);
        assert_eq!(defaults.limits.shell_timeout_ms, 300_000);
        assert_eq!(defaults.providers.get(&provider_id("openai")), None);
        defaults.validate().unwrap();

        // 600_000 is accepted by every timeout setting.
        let mut at_ceiling = ConfigV1::default();
        at_ceiling.limits.program_timeout_ms = 600_000;
        at_ceiling.limits.max_timeout_ms = 600_000;
        at_ceiling.limits.shell_timeout_ms = 600_000;
        let mut openai = provider(ApiProtocol::Responses, ResponseState::Stateless);
        openai.timeout_ms = 600_000;
        at_ceiling.providers.insert(provider_id("openai"), openai);
        at_ceiling.validate().unwrap();

        // 600_001 is rejected for each timeout setting at its own path.
        let mut over_program = ConfigV1::default();
        over_program.limits.max_timeout_ms = 600_000;
        over_program.limits.program_timeout_ms = 600_001;
        assert_issue_path(&over_program, "limits.program_timeout_ms");

        let mut over_max = ConfigV1::default();
        over_max.limits.max_timeout_ms = 600_001;
        over_max.limits.program_timeout_ms = 300_000;
        assert_issue_path(&over_max, "limits.max_timeout_ms");

        let mut over_shell = ConfigV1::default();
        over_shell.limits.shell_timeout_ms = 600_001;
        assert_issue_path(&over_shell, "limits.shell_timeout_ms");

        let mut over_provider = ConfigV1::default();
        let mut openai = provider(ApiProtocol::Responses, ResponseState::Stateless);
        openai.timeout_ms = 600_001;
        over_provider
            .providers
            .insert(provider_id("openai"), openai);
        assert_issue_path(&over_provider, "providers.openai.timeout_ms");

        // Schema metadata advertises the same 600_000 ms cap for all four settings.
        for path in [
            "limits.program_timeout_ms",
            "limits.max_timeout_ms",
            "limits.shell_timeout_ms",
            "providers.<name>.timeout_ms",
        ] {
            let spec = setting_spec(path).unwrap();
            assert_eq!(spec.validation.max, Some(600_000), "cap for {path}");
        }
        assert_eq!(
            setting_spec("limits.max_timeout_ms").unwrap().default,
            SettingDefault::Integer(600_000)
        );
        assert_eq!(
            setting_spec("limits.program_timeout_ms").unwrap().default,
            SettingDefault::Integer(300_000)
        );
        assert_eq!(
            setting_spec("providers.<name>.timeout_ms").unwrap().default,
            SettingDefault::Integer(600_000)
        );
    }

    fn assert_issue_path(config: &ConfigV1, expected: &str) {
        match config.validate().unwrap_err() {
            ConfigError::Validation { issues } => {
                assert!(
                    issues.iter().any(|issue| issue.path == expected),
                    "missing issue {expected}: {issues:?}"
                );
            }
            other => panic!("unexpected error: {other}"),
        }
    }
}
