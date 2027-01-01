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
    DiscoveredModel, ModelCapabilities, Provenance, ReasoningCapability,
    ReasoningReplayRequirement, RequestProtocol, Resolved, ResponsesRequestState,
};
use harutal_core::memory::MemoryLimits;
use harutal_core::policy::PermissionMode;
use harutal_core::skills::{GitSkillRepoConfig, SkillAuthoringMode, SkillName};
use harutal_core::subagent::DEFAULT_MAX_DATA_BYTES;
pub use harutal_core::subagent::WorktreeCargoTarget;
use harutal_core::tools::RunLimits;
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

use crate::credentials::CredentialRef;

/// The only configuration schema version supported by this build.
pub const CONFIG_VERSION: u32 = 1;

/// Default agent provider key.
pub const DEFAULT_AGENT_PROVIDER: &str = "openai";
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
/// Default maximum RLM subagent recursion depth (ADR 0049).
pub const DEFAULT_SUBAGENT_MAX_DEPTH: u32 = 2;
/// Hard ceiling for RLM subagent recursion depth.
pub const MAX_SUBAGENT_DEPTH_CEILING: u32 = 8;
/// Default maximum active child subagents per root tree (ADR 0049, amended 2026-12-30).
pub const DEFAULT_SUBAGENT_MAX_ACTIVE: u32 = 16;
/// Hard ceiling for active child subagents per root tree.
pub const MAX_SUBAGENT_ACTIVE_CEILING: u32 = 32;
/// Default cap on consecutive autonomous worker-to-worker Swarm Board wakeups (ADR 0049).
pub const DEFAULT_SWARM_MAX_AUTONOMOUS_HOPS: u32 = 12;
/// Hard ceiling for `swarm_max_autonomous_hops`.
pub const MAX_SWARM_MAX_AUTONOMOUS_HOPS_CEILING: u32 = 100;
/// Default maximum bytes for one subagent `context` or `data` payload (8 MiB, ADR 0049).
pub const DEFAULT_SUBAGENT_MAX_DATA_BYTES: u64 = DEFAULT_MAX_DATA_BYTES.get();
/// Hard ceiling for one subagent `context` or `data` payload (64 MiB).
pub const MAX_SUBAGENT_DATA_BYTES_CEILING: u64 = 67_108_864;
/// Default step limit per `tools.agents.spawn_rlm` invocation (ADR 0049).
pub const DEFAULT_SUBAGENT_DEFAULT_MAX_STEPS: u32 = 80;
/// Hard ceiling for `subagent_default_max_steps`.
pub const MAX_SUBAGENT_DEFAULT_MAX_STEPS_CEILING: u32 = 1_000;
/// Default session memory maximum bytes for one value.
pub const DEFAULT_SESSION_MEMORY_MAX_VALUE_BYTES: u64 = 16_384;
/// Default session memory maximum total bytes.
pub const DEFAULT_SESSION_MEMORY_MAX_TOTAL_BYTES: u64 = 65_536;
/// Default session memory maximum value nesting depth.
pub const DEFAULT_SESSION_MEMORY_MAX_DEPTH: u32 = 8;
/// Default session memory maximum top-level keys.
pub const DEFAULT_SESSION_MEMORY_MAX_KEYS: u32 = 256;
/// Default session memory maximum key characters.
pub const DEFAULT_SESSION_MEMORY_MAX_KEY_CHARS: u32 = 128;
/// Default session memory soft reminder ratio.
pub const DEFAULT_SESSION_MEMORY_REMINDER_SOFT_RATIO: f64 = 0.60;
/// Default session memory hard reminder ratio.
pub const DEFAULT_SESSION_MEMORY_REMINDER_HARD_RATIO: f64 = 0.85;
/// Default `daemon.tray_icon` setting (ADR 0051).
pub const DEFAULT_DAEMON_TRAY_ICON: bool = true;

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

fn default_true() -> bool {
    true
}

fn default_agent_provider() -> ProviderId {
    provider_id(DEFAULT_AGENT_PROVIDER)
}

fn deserialize_optional_model_id<'de, D>(deserializer: D) -> Result<Option<ModelId>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    match value {
        None => Ok(None),
        Some(text) if text.trim().is_empty() => Ok(None),
        Some(text) => ModelId::try_new(text)
            .map(Some)
            .map_err(serde::de::Error::custom),
    }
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

fn default_subagent_max_depth() -> NonZeroU32 {
    NonZeroU32::new(DEFAULT_SUBAGENT_MAX_DEPTH).unwrap_or(NonZeroU32::MIN)
}

fn default_subagent_max_active() -> NonZeroU32 {
    NonZeroU32::new(DEFAULT_SUBAGENT_MAX_ACTIVE).unwrap_or(NonZeroU32::MIN)
}

fn default_swarm_max_autonomous_hops() -> NonZeroU32 {
    NonZeroU32::new(DEFAULT_SWARM_MAX_AUTONOMOUS_HOPS).unwrap_or(NonZeroU32::MIN)
}

fn default_subagent_max_data_bytes() -> NonZeroU64 {
    nonzero(DEFAULT_SUBAGENT_MAX_DATA_BYTES)
}

fn default_subagent_default_max_steps() -> NonZeroU32 {
    NonZeroU32::new(DEFAULT_SUBAGENT_DEFAULT_MAX_STEPS).unwrap_or(NonZeroU32::MIN)
}

fn default_session_memory_max_value_bytes() -> NonZeroU64 {
    nonzero(DEFAULT_SESSION_MEMORY_MAX_VALUE_BYTES)
}

fn default_session_memory_max_total_bytes() -> NonZeroU64 {
    nonzero(DEFAULT_SESSION_MEMORY_MAX_TOTAL_BYTES)
}

fn default_session_memory_max_depth() -> NonZeroU32 {
    NonZeroU32::new(DEFAULT_SESSION_MEMORY_MAX_DEPTH).unwrap_or(NonZeroU32::MIN)
}

fn default_session_memory_max_keys() -> NonZeroU32 {
    NonZeroU32::new(DEFAULT_SESSION_MEMORY_MAX_KEYS).unwrap_or(NonZeroU32::MIN)
}

fn default_session_memory_max_key_chars() -> NonZeroU32 {
    NonZeroU32::new(DEFAULT_SESSION_MEMORY_MAX_KEY_CHARS).unwrap_or(NonZeroU32::MIN)
}

#[expect(clippy::expect_used, reason = "static default ratio is in (0, 1)")]
fn default_session_memory_reminder_soft_ratio() -> Ratio {
    Ratio::try_new(DEFAULT_SESSION_MEMORY_REMINDER_SOFT_RATIO)
        .expect("static default ratio is in (0, 1)")
}

#[expect(clippy::expect_used, reason = "static default ratio is in (0, 1)")]
fn default_session_memory_reminder_hard_ratio() -> Ratio {
    Ratio::try_new(DEFAULT_SESSION_MEMORY_REMINDER_HARD_RATIO)
        .expect("static default ratio is in (0, 1)")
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

fn deserialize_optional_provider_id<'de, D>(deserializer: D) -> Result<Option<ProviderId>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    match value {
        None => Ok(None),
        Some(text) if text.trim().is_empty() => Ok(None),
        Some(text) => ProviderId::try_new(text)
            .map(Some)
            .map_err(serde::de::Error::custom),
    }
}

fn is_true(value: &bool) -> bool {
    *value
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

/// Scheduling priority for `shell.exec` child process groups (ADR 0048).
///
/// `low` is the default: the child process group runs at `nice +10` and, on Linux, under
/// best-effort I/O class 2 priority 7. `normal` runs the child at the host's own priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellPriority {
    /// Default low priority: `nice +10` and Linux best-effort I/O priority 7 (ADR 0048).
    #[default]
    Low,
    /// Host priority: no nice or `ionice` adjustment.
    Normal,
}

impl ShellPriority {
    /// Returns the canonical lowercase TOML value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Normal => "normal",
        }
    }

    /// Returns whether the host lowers the child process group's priority.
    #[must_use]
    pub const fn is_low(self) -> bool {
        matches!(self, Self::Low)
    }
}

impl fmt::Display for ShellPriority {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Agent route, prompt, and step settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentConfig {
    /// Provider key in `[providers]`.
    #[serde(default = "default_agent_provider")]
    pub provider: ProviderId,
    /// Wire model id (discovered or manual); `None` until the user selects a model.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_model_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub model: Option<ModelId>,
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
    /// Whether RLM subagents (`tools.agents.*`) are exposed in the SDK and harness prompt (ADR 0049).
    #[serde(default = "default_true")]
    pub subagents_enabled: bool,
    /// Whether structural AST tools (`tools.ast.*`) are exposed when `ast-grep` is on `PATH` (ADR 0058).
    #[serde(default = "default_true")]
    pub ast_tools_enabled: bool,
    /// Optional default provider override for RLM subagents (`None` = inherit main agent).
    #[serde(
        default,
        deserialize_with = "deserialize_optional_provider_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub subagent_provider: Option<ProviderId>,
    /// Optional default wire model id override for RLM subagents (`None` = inherit main agent).
    #[serde(
        default,
        deserialize_with = "deserialize_optional_model_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub subagent_model: Option<ModelId>,
    /// Optional default reasoning effort override for RLM subagents (`None` = model default).
    #[serde(
        default,
        deserialize_with = "deserialize_reasoning_level",
        skip_serializing_if = "Option::is_none"
    )]
    pub subagent_reasoning: Option<ReasoningLevel>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            provider: default_agent_provider(),
            model: None,
            reasoning: None,
            system_prompt: default_system_prompt(),
            output_limit_tokens: default_output_limit_tokens(),
            max_steps_per_turn: default_max_steps_per_turn(),
            subagents_enabled: true,
            ast_tools_enabled: true,
            subagent_provider: None,
            subagent_model: None,
            subagent_reasoning: None,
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

/// Session-scoped JSON memory dict caps and reminder ratios (ADR 0042).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMemoryConfig {
    /// Maximum exact bytes for one value.
    #[serde(default = "default_session_memory_max_value_bytes")]
    pub max_value_bytes: NonZeroU64,
    /// Maximum exact bytes for the whole dict.
    #[serde(default = "default_session_memory_max_total_bytes")]
    pub max_total_bytes: NonZeroU64,
    /// Maximum container nesting depth of one value.
    #[serde(default = "default_session_memory_max_depth")]
    pub max_depth: NonZeroU32,
    /// Maximum top-level keys.
    #[serde(default = "default_session_memory_max_keys")]
    pub max_keys: NonZeroU32,
    /// Maximum Unicode characters in a top-level key.
    #[serde(default = "default_session_memory_max_key_chars")]
    pub max_key_chars: NonZeroU32,
    /// Soft reminder ratio of the caps.
    #[serde(default = "default_session_memory_reminder_soft_ratio")]
    pub reminder_soft_ratio: Ratio,
    /// Hard reminder ratio of the caps.
    #[serde(default = "default_session_memory_reminder_hard_ratio")]
    pub reminder_hard_ratio: Ratio,
}

impl Default for SessionMemoryConfig {
    fn default() -> Self {
        Self {
            max_value_bytes: default_session_memory_max_value_bytes(),
            max_total_bytes: default_session_memory_max_total_bytes(),
            max_depth: default_session_memory_max_depth(),
            max_keys: default_session_memory_max_keys(),
            max_key_chars: default_session_memory_max_key_chars(),
            reminder_soft_ratio: default_session_memory_reminder_soft_ratio(),
            reminder_hard_ratio: default_session_memory_reminder_hard_ratio(),
        }
    }
}

impl SessionMemoryConfig {
    /// Builds validated core memory limits.
    ///
    /// # Errors
    ///
    /// Returns a validation error when `reminder_soft_ratio < reminder_hard_ratio` is violated.
    pub fn limits(&self) -> Result<MemoryLimits, ConfigError> {
        if self.reminder_soft_ratio.get() >= self.reminder_hard_ratio.get() {
            return Err(ConfigError::validation(
                "session_memory",
                "session memory ratios must satisfy 0 < reminder_soft_ratio < reminder_hard_ratio <= 1",
            ));
        }
        Ok(MemoryLimits {
            max_value_bytes: self.max_value_bytes,
            max_total_bytes: self.max_total_bytes,
            max_depth: self.max_depth,
            max_keys: self.max_keys,
            max_key_chars: self.max_key_chars,
            reminder_soft_ratio: self.reminder_soft_ratio,
            reminder_hard_ratio: self.reminder_hard_ratio,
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
    /// Scheduling priority for `shell.exec` child process groups (default `low`, ADR 0048).
    #[serde(default)]
    pub shell_priority: ShellPriority,
    /// Maximum bytes per user image.
    #[serde(default = "default_max_image_bytes")]
    pub max_image_bytes: u64,
    /// Maximum images per user message.
    #[serde(default = "default_max_images_per_message")]
    pub max_images_per_message: u32,
    /// Maximum total raw image bytes per user message.
    #[serde(default = "default_max_message_image_bytes")]
    pub max_message_image_bytes: u64,
    /// Maximum RLM subagent nesting depth (default 2, ADR 0049).
    #[serde(default = "default_subagent_max_depth")]
    pub subagent_max_depth: NonZeroU32,
    /// Maximum active child subagents per root tree (default 16, ADR 0049).
    #[serde(default = "default_subagent_max_active")]
    pub subagent_max_active: NonZeroU32,
    /// Maximum consecutive autonomous worker-to-worker Swarm Board wakeups (default 12, ADR 0049).
    #[serde(default = "default_swarm_max_autonomous_hops")]
    pub swarm_max_autonomous_hops: NonZeroU32,
    /// Maximum serialized JSON bytes for one subagent `context` or `data` payload (default 8 MiB).
    #[serde(default = "default_subagent_max_data_bytes")]
    pub subagent_max_data_bytes: NonZeroU64,
    /// Optional aggregate subagent tree token cap across root and all descendants (`input_tokens + output_tokens`); `None` = unlimited.
    /// Once total tree tokens reach or exceed it, new spawns and autonomous board wakeups are rejected (ADR 0049).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_tree_max_tokens: Option<NonZeroU64>,
    /// Default maximum steps per `tools.agents.spawn_rlm` invocation (default 80, ADR 0049).
    #[serde(default = "default_subagent_default_max_steps")]
    pub subagent_default_max_steps: NonZeroU32,
    /// Strategy for `CARGO_TARGET_DIR` inside worktree subagents (default `isolated`).
    #[serde(default)]
    pub worktree_cargo_target: WorktreeCargoTarget,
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
            shell_priority: ShellPriority::Low,
            max_image_bytes: default_max_image_bytes(),
            max_images_per_message: default_max_images_per_message(),
            max_message_image_bytes: default_max_message_image_bytes(),
            subagent_max_depth: default_subagent_max_depth(),
            subagent_max_active: default_subagent_max_active(),
            swarm_max_autonomous_hops: default_swarm_max_autonomous_hops(),
            subagent_max_data_bytes: default_subagent_max_data_bytes(),
            subagent_tree_max_tokens: None,
            subagent_default_max_steps: default_subagent_default_max_steps(),
            worktree_cargo_target: WorktreeCargoTarget::Isolated,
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelConfig {
    /// Optional local display alias shown in the GUI; never sent to the provider.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub display_name: String,
    /// Context window `W` override; fallback 1,000,000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<NonZeroU64>,
    /// Maximum output tokens override; fallback 128,000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<NonZeroU64>,
    /// Tool-calling override; must be true in v1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calling: Option<bool>,
    /// Whether this model may be used by RLM subagents (`tools.agents.*`, ADR 0049; default true).
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub rlm_enabled: bool,
    /// Per-model concurrent provider request cap (`None` = unlimited; ADR 0049).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_requests: Option<NonZeroU32>,
    /// Image-input override; fallback false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_input: Option<bool>,
    /// Reasoning capability override; fallback unsupported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningCapability>,
    /// Reasoning-replay preflight requirement override; fallback none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_replay: Option<ReasoningReplayRequirement>,
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            display_name: String::new(),
            context_window: None,
            max_output_tokens: None,
            tool_calling: None,
            rlm_enabled: true,
            max_concurrent_requests: None,
            image_input: None,
            reasoning: None,
            reasoning_replay: None,
        }
    }
}

impl ModelConfig {
    /// Returns the local display alias, falling back to the compact wire-id tail.
    #[must_use]
    pub fn effective_display_name<'a>(&'a self, model: &'a ModelId) -> &'a str {
        if self.display_name.is_empty() {
            default_model_display_name(model)
        } else {
            &self.display_name
        }
    }
}

/// Returns the default display name for a wire model id: its final `/` segment.
///
/// Providers such as `Fireworks` and `OpenRouter` publish model ids with long slash-qualified
/// prefixes (`accounts/fireworks/models/deepseek-v4p1`); the GUI shows the tail unless the
/// user sets a local display alias.
#[must_use]
pub fn default_model_display_name(model: &ModelId) -> &str {
    short_model_id(model.as_ref())
}

/// Returns the final `/` segment of a wire model id, falling back to the whole id.
#[must_use]
pub fn short_model_id(id: &str) -> &str {
    id.rsplit('/')
        .next()
        .filter(|segment| !segment.is_empty())
        .unwrap_or(id)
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

/// Opt-in local `harutald` daemon settings (ADR 0051).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonConfig {
    /// Whether `harutald` shows a Linux `StatusNotifierItem` tray icon (default `true`).
    #[serde(default = "default_true")]
    pub tray_icon: bool,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            tray_icon: DEFAULT_DAEMON_TRAY_ICON,
        }
    }
}

/// `[skills]` configuration for skill discovery, authoring, status overrides, and Git repos.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillsConfig {
    /// Whether the model may call `tools.skills.suggest` (default `suggest`).
    #[serde(default)]
    pub agent_authoring: SkillAuthoringMode,
    /// Additional read-only global skill directories (rank 200).
    #[serde(default)]
    pub extra_paths: Vec<PathBuf>,
    /// Disabled skill keys (`<scope>:<name>` or `<name>`).
    #[serde(default)]
    pub disabled: Vec<String>,
    /// Locked/pinned skill keys (`<scope>:<name>` or `<name>`).
    #[serde(default)]
    pub locked: Vec<String>,
    /// Subscribed Git skill repositories (`[[skills.repos]]`).
    #[serde(default)]
    pub repos: Vec<GitSkillRepoConfig>,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            agent_authoring: SkillAuthoringMode::Suggest,
            extra_paths: Vec::new(),
            disabled: Vec::new(),
            locked: Vec::new(),
            repos: Vec::new(),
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
    /// Session memory dict caps and reminder ratios (ADR 0042).
    #[serde(default)]
    pub session_memory: SessionMemoryConfig,
    /// Opt-in local `harutald` daemon settings (ADR 0051).
    #[serde(default)]
    pub daemon: DaemonConfig,
    /// Skills discovery, authoring, status overrides, and Git repositories (ADRs 0005/0013).
    #[serde(default)]
    pub skills: SkillsConfig,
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
            session_memory: SessionMemoryConfig::default(),
            daemon: DaemonConfig::default(),
            skills: SkillsConfig::default(),
            providers: BTreeMap::new(),
        }
    }
}

/// Validates a `[skills].disabled` / `[skills].locked` key: `<scope>:<name>` or `<name>`.
fn validate_skill_key(raw: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed != raw || raw.is_empty() {
        return Err("skill key must be non-empty without surrounding whitespace".to_owned());
    }
    if raw.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return Err("skill key must not contain whitespace or control characters".to_owned());
    }
    let (scope, name) = match raw.split_once(':') {
        Some((scope, name)) => (Some(scope), name),
        None => (None, raw),
    };
    if let Some(scope) = scope
        && !matches!(scope, "project" | "global")
    {
        return Err(format!(
            "skill key scope `{scope}` must be `project` or `global`"
        ));
    }
    if SkillName::try_new(name.to_owned()).is_err() {
        return Err(format!(
            "skill key name `{name}` must be a valid Agent Skills name"
        ));
    }
    Ok(())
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
                    .and_then(|provider| provider.models.get(self.agent.model.as_ref()?))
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
        if self.session_memory.reminder_soft_ratio.get()
            >= self.session_memory.reminder_hard_ratio.get()
        {
            issues.push(ConfigIssue::new(
                "session_memory",
                "session memory ratios must satisfy 0 < reminder_soft_ratio < reminder_hard_ratio <= 1",
            ));
        }

        if let Some(level) = &self.agent.reasoning {
            self.validate_agent_reasoning(level, &mut issues);
        }
        self.validate_subagent_default(&mut issues);
        self.validate_skills(&mut issues);

        for (provider_id, provider) in &self.providers {
            Self::validate_provider(provider_id, provider, &mut issues);
        }

        if issues.is_empty() {
            Ok(())
        } else {
            Err(ConfigError::Validation { issues })
        }
    }

    fn validate_skills(&self, issues: &mut Vec<ConfigIssue>) {
        for (index, path) in self.skills.extra_paths.iter().enumerate() {
            if path.as_os_str().is_empty() {
                issues.push(ConfigIssue::new(
                    format!("skills.extra_paths.{index}"),
                    "extra skill path must not be empty",
                ));
            } else if !path.is_absolute() {
                issues.push(ConfigIssue::new(
                    format!("skills.extra_paths.{index}"),
                    "extra skill path must be absolute",
                ));
            }
        }
        for (field, keys) in [
            ("skills.disabled", &self.skills.disabled),
            ("skills.locked", &self.skills.locked),
        ] {
            for (index, key) in keys.iter().enumerate() {
                if let Err(reason) = validate_skill_key(key) {
                    issues.push(ConfigIssue::new(format!("{field}.{index}"), reason));
                }
            }
        }
        let mut seen_ids: BTreeMap<&str, usize> = BTreeMap::new();
        for (index, repo) in self.skills.repos.iter().enumerate() {
            if let Some(previous) = seen_ids.insert(repo.id.as_ref(), index) {
                issues.push(ConfigIssue::new(
                    format!("skills.repos.{index}.id"),
                    format!(
                        "duplicate repository id `{}` (first declared at skills.repos.{previous})",
                        repo.id.as_ref()
                    ),
                ));
            }
            if let Some(label) = &repo.label
                && (label.trim().is_empty()
                    || label
                        .chars()
                        .any(|ch| ch.is_control() || ch == '\n' || ch == '\r'))
            {
                issues.push(ConfigIssue::new(
                    format!("skills.repos.{index}.label"),
                    "repository label must be a non-empty single line",
                ));
            }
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
        if limits.subagent_max_depth.get() > MAX_SUBAGENT_DEPTH_CEILING {
            issues.push(ConfigIssue::new(
                "limits.subagent_max_depth",
                format!("subagent max depth must be in 1..={MAX_SUBAGENT_DEPTH_CEILING}"),
            ));
        }
        if limits.subagent_max_active.get() > MAX_SUBAGENT_ACTIVE_CEILING {
            issues.push(ConfigIssue::new(
                "limits.subagent_max_active",
                format!("subagent max active must be in 1..={MAX_SUBAGENT_ACTIVE_CEILING}"),
            ));
        }
        if limits.swarm_max_autonomous_hops.get() > MAX_SWARM_MAX_AUTONOMOUS_HOPS_CEILING {
            issues.push(ConfigIssue::new(
                "limits.swarm_max_autonomous_hops",
                format!(
                    "swarm max autonomous hops must be in 1..={MAX_SWARM_MAX_AUTONOMOUS_HOPS_CEILING}"
                ),
            ));
        }
        if limits.subagent_max_data_bytes.get() > MAX_SUBAGENT_DATA_BYTES_CEILING {
            issues.push(ConfigIssue::new(
                "limits.subagent_max_data_bytes",
                format!("subagent max data bytes must be in 1..={MAX_SUBAGENT_DATA_BYTES_CEILING}"),
            ));
        }
        if limits.subagent_default_max_steps.get() > MAX_SUBAGENT_DEFAULT_MAX_STEPS_CEILING {
            issues.push(ConfigIssue::new(
                "limits.subagent_default_max_steps",
                format!(
                    "subagent default max steps must be in 1..={MAX_SUBAGENT_DEFAULT_MAX_STEPS_CEILING}"
                ),
            ));
        }
    }

    fn validate_subagent_default(&self, issues: &mut Vec<ConfigIssue>) {
        match (&self.agent.subagent_provider, &self.agent.subagent_model) {
            (None, None) => {
                if self.agent.subagent_reasoning.is_some() {
                    issues.push(ConfigIssue::new(
                        "agent.subagent_reasoning",
                        "subagent_reasoning requires agent.subagent_provider and agent.subagent_model to be set",
                    ));
                }
            }
            (Some(_), None) => issues.push(ConfigIssue::new(
                "agent.subagent_model",
                "agent.subagent_model must be set when agent.subagent_provider is configured",
            )),
            (None, Some(_)) => issues.push(ConfigIssue::new(
                "agent.subagent_provider",
                "agent.subagent_provider must be set when agent.subagent_model is configured",
            )),
            (Some(provider_id), Some(model_id)) => {
                let Some(provider) = self.providers.get(provider_id) else {
                    issues.push(ConfigIssue::new(
                        "agent.subagent_provider",
                        format!("provider `{provider_id}` is not configured"),
                    ));
                    return;
                };
                if let Some(model) = provider.models.get(model_id) {
                    // `rlm_enabled` is a safety kill-switch: never block saving Settings when it
                    // is turned off for the configured default RLM model. Spawn-time model
                    // resolution fails explicitly and `warnings()` surfaces a non-fatal hint.
                    if let Some(level) = &self.agent.subagent_reasoning
                        && let Some(capability) = &model.reasoning
                    {
                        match capability {
                            ReasoningCapability::Unsupported => issues.push(ConfigIssue::new(
                                "agent.subagent_reasoning",
                                format!(
                                    "model `{}` does not support reasoning levels",
                                    model_id.as_ref()
                                ),
                            )),
                            ReasoningCapability::Supported { levels, .. } => {
                                if !levels.contains(level) {
                                    issues.push(ConfigIssue::new(
                                        "agent.subagent_reasoning",
                                        format!(
                                            "reasoning level `{level}` is not one of the configured levels for model `{}`",
                                            model_id.as_ref()
                                        ),
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    fn validate_agent_reasoning(&self, level: &ReasoningLevel, issues: &mut Vec<ConfigIssue>) {
        let Some(provider) = self.providers.get(&self.agent.provider) else {
            return;
        };
        let Some(model_id) = self.agent.model.as_ref() else {
            return;
        };
        let Some(model) = provider.models.get(model_id) else {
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
                    model_id.as_ref()
                ),
            )),
            ReasoningCapability::Supported { levels, .. } => {
                if !levels.contains(level) {
                    issues.push(ConfigIssue::new(
                        "agent.reasoning",
                        format!(
                            "reasoning level `{level}` is not one of the configured levels for model `{}`",
                            model_id.as_ref()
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
        let model_id = self.agent.model.as_ref().ok_or_else(|| {
            ConfigError::validation(
                "agent.model",
                "no model is selected; choose a model in Settings",
            )
        })?;
        let capabilities =
            self.resolve_model_capabilities(&self.agent.provider, model_id, discovered)?;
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
                        model_id.as_ref()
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
    /// sub-1,000,000 configured context windows, stateful Responses retention caveats, duplicate
    /// RLM display names, and an RLM-disabled default subagent model.
    #[must_use]
    pub fn warnings(&self) -> Vec<ConfigDiagnostic> {
        let mut warnings = Vec::new();
        if let (Some(sub_provider), Some(sub_model)) = (
            self.agent.subagent_provider.as_ref(),
            self.agent.subagent_model.as_ref(),
        ) && let Some(model) = self
            .providers
            .get(sub_provider)
            .and_then(|provider| provider.models.get(sub_model))
            && !model.rlm_enabled
        {
            warnings.push(ConfigDiagnostic::warning(
                "agent.subagent_model",
                format!(
                    "default RLM model `{}` is disabled for RLM subagents (`rlm_enabled = false`); spawning without an explicit `model=` override fails until `rlm_enabled` is re-enabled or another RLM model is selected",
                    self.model_display_name(sub_provider, sub_model)
                ),
            ));
        }
        for (provider_id, provider) in &self.providers {
            match provider.response_state {
                ResponseState::Stateful => warnings.push(ConfigDiagnostic::warning(
                    provider_path(provider_id, "response_state"),
                    "stateful Responses sends a minimal synthetic preflight probe before the first stateful request and stores provider-side response state; provider retention and privacy policies apply (stateless is available for ZDR-sensitive work)",
                )),
                ResponseState::Autodetect => warnings.push(ConfigDiagnostic::warning(
                    provider_path(provider_id, "response_state"),
                    "autodetect starts stateful, probes with a minimal synthetic preflight request, and falls back to stateless when the provider rejects or ignores chain continuation; provider retention and privacy policies apply while the chain is stateful",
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
        for (lower_name, matches) in self.duplicate_rlm_display_names() {
            let routes: Vec<String> = matches
                .iter()
                .map(|(provider_id, model_id)| {
                    format!(
                        "{}/{}",
                        provider_id.as_ref(),
                        self.model_display_name(provider_id, model_id)
                    )
                })
                .collect();
            for (provider_id, model_id) in matches {
                warnings.push(ConfigDiagnostic::warning(
                    model_path(&provider_id, &model_id, "display_name"),
                    format!(
                        "duplicate RLM model display name `{lower_name}` matches multiple enabled models ({}); subagents will require `provider/display_name` disambiguation until renamed",
                        routes.join(", ")
                    ),
                ));
            }
        }
        warnings
    }

    /// Returns the effective display name for `(provider_id, model_id)` using configured overrides
    /// or falling back to the compact wire-id tail.
    #[must_use]
    pub fn model_display_name(&self, provider_id: &ProviderId, model_id: &ModelId) -> String {
        self.providers
            .get(provider_id)
            .and_then(|provider| provider.models.get(model_id))
            .map_or_else(
                || default_model_display_name(model_id).to_owned(),
                |model| model.effective_display_name(model_id).to_owned(),
            )
    }

    /// Returns lowercase display names that collide across two or more RLM-enabled configured models.
    #[must_use]
    pub fn duplicate_rlm_display_names(&self) -> BTreeMap<String, Vec<(ProviderId, ModelId)>> {
        let mut grouped: BTreeMap<String, Vec<(ProviderId, ModelId)>> = BTreeMap::new();
        for (provider_id, provider) in &self.providers {
            for (model_id, model) in &provider.models {
                if !model.rlm_enabled || model.tool_calling == Some(false) {
                    continue;
                }
                let key = model
                    .effective_display_name(model_id)
                    .trim()
                    .to_ascii_lowercase();
                grouped
                    .entry(key)
                    .or_default()
                    .push((provider_id.clone(), model_id.clone()));
            }
        }
        grouped.retain(|_, entries| entries.len() > 1);
        grouped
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

mod specs;

pub use specs::*;

#[cfg(test)]
mod tests;
