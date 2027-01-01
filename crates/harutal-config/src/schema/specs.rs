//! Setting schema types, validation rule metadata, and the static spec table.

use super::*;

/// Kind of a schema-driven GUI control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingType {
    /// Free-form string.
    String,
    /// Ordered list of strings.
    StringList,
    /// Positive or non-negative integer.
    Integer,
    /// Optional positive integer that may be left empty (unlimited).
    OptionalInteger,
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
    /// `[session_memory]`.
    SessionMemory,
    /// `[daemon]`.
    Daemon,
    /// `[skills]`.
    Skills,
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

pub(super) const PERMISSION_MODE_VALUES: &[&str] =
    &["read-only", "workspace-write", "danger-full-access"];
pub(super) const API_PROTOCOL_VALUES: &[&str] = &["responses", "chat_completions"];
pub(super) const RESPONSE_STATE_VALUES: &[&str] = &["autodetect", "stateless", "stateful"];
pub(super) const REASONING_REPLAY_REQUIREMENT_VALUES: &[&str] =
    &["none", "reasoning_content", "tool_call_signature"];
pub(super) const SHELL_PRIORITY_VALUES: &[&str] = &["low", "normal"];
pub(super) const WORKTREE_CARGO_TARGET_VALUES: &[&str] = &["isolated", "shared"];
pub(super) const ORDERED_RATIOS: &[&str] = &[
    "thresholds accept % (or 0..1 ratio) of native context W or an exact token count, and must satisfy reminder < hard_push < enforce < complete",
];
pub(super) const STATEFUL_ONLY_RESPONSES: &[&str] =
    &["stateful is accepted only when api = \"responses\"; Chat Completions is always stateless"];
pub(super) const TOOL_CALLING_TRUE: &[&str] =
    &["must be true in v1; code mode requires function tools"];
pub(super) const REASONING_LEVEL_RULE: &[&str] = &[
    "must be one of the selected model's reasoning levels, or empty/omitted for the model default",
];
pub(super) const REASONING_LEVELS_RULE: &[&str] = &[
    "non-empty, unique ordered levels",
    "default must be one of the levels when present",
];
pub(super) const MAX_RETRIES_RULE: &[&str] = &["must be between 0 and 10"];
pub(super) const TIMEOUT_RULE: &[&str] = &["must be greater than 0 and at most 600000 ms"];
pub(super) const PROGRAM_TIMEOUT_RULE: &[&str] =
    &["must be greater than 0, at most 600000 ms, and not exceed limits.max_timeout_ms"];
pub(super) const SHELL_TIMEOUT_RULE: &[&str] =
    &["must be greater than 0, at most 600000 ms, and not exceed limits.max_timeout_ms"];
pub(super) const IMAGE_TOTAL_RULE: &[&str] = &["must be at least limits.max_image_bytes"];
pub(super) const MEMORY_RATIO_RULE: &[&str] =
    &["must satisfy 0 < reminder_soft_ratio < reminder_hard_ratio <= 1"];
pub(super) const PROVIDER_KEY_RULE: &[&str] = &["must name an existing [providers.<name>] entry"];
pub(super) const MODEL_ID_RULE: &[&str] = &["wire model id discovered or entered manually"];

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
        default: SettingDefault::Optional,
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
        path: "agent.subagents_enabled",
        section: SettingSection::Agent,
        key: "subagents_enabled",
        label: "RLM subagents",
        value_type: SettingType::Boolean,
        default: SettingDefault::Bool(true),
        help: "Expose tools.agents.* in the Monty SDK and harness prompt. Disable for clean single-agent benchmarks.",
        validation: SettingValidation::ANY,
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "agent.ast_tools_enabled",
        section: SettingSection::Agent,
        key: "ast_tools_enabled",
        label: "AST search and replace tools",
        value_type: SettingType::Boolean,
        default: SettingDefault::Bool(true),
        help: "Expose tools.ast.search and tools.ast.replace when ast-grep (or sg) is available on PATH.",
        validation: SettingValidation::ANY,
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "agent.subagent_provider",
        section: SettingSection::Agent,
        key: "subagent_provider",
        label: "Default RLM provider",
        value_type: SettingType::String,
        default: SettingDefault::Optional,
        help: "Optional default provider for RLM subagents; leave unset to inherit the main agent model.",
        validation: SettingValidation::ANY,
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "agent.subagent_model",
        section: SettingSection::Agent,
        key: "subagent_model",
        label: "Default RLM model",
        value_type: SettingType::String,
        default: SettingDefault::Optional,
        help: "Optional default model for RLM subagents; leave unset to inherit the main agent model.",
        validation: SettingValidation::ANY,
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "agent.subagent_reasoning",
        section: SettingSection::Agent,
        key: "subagent_reasoning",
        label: "Default RLM reasoning",
        value_type: SettingType::ReasoningLevel,
        default: SettingDefault::Computed("model default"),
        help: "Optional default reasoning effort level for RLM subagents; omit to use the model default.",
        validation: SettingValidation {
            min: None,
            max: None,
            rules: REASONING_LEVEL_RULE,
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
        path: "limits.shell_priority",
        section: SettingSection::Limits,
        key: "shell_priority",
        label: "Shell priority",
        value_type: SettingType::Enum(SHELL_PRIORITY_VALUES),
        default: SettingDefault::Enum("low"),
        help: "Scheduling priority for shell.exec child process groups: low runs them at nice +10 and Linux best-effort I/O priority 7 so builds stay in the background; normal uses the host's own priority.",
        validation: SettingValidation {
            min: None,
            max: None,
            rules: &["must be low or normal"],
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
        path: "limits.subagent_max_depth",
        section: SettingSection::Limits,
        key: "subagent_max_depth",
        label: "Subagent max depth",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_SUBAGENT_MAX_DEPTH as u64),
        help: "Maximum RLM subagent recursion depth below a root session.",
        validation: SettingValidation {
            min: Some(1),
            max: Some(MAX_SUBAGENT_DEPTH_CEILING as u64),
            rules: &["must be in 1..=8"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "limits.subagent_max_active",
        section: SettingSection::Limits,
        key: "subagent_max_active",
        label: "Subagent max active",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_SUBAGENT_MAX_ACTIVE as u64),
        help: "Maximum active child subagents running concurrently in one root tree (default 16).",
        validation: SettingValidation {
            min: Some(1),
            max: Some(MAX_SUBAGENT_ACTIVE_CEILING as u64),
            rules: &["must be in 1..=32"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "limits.swarm_max_autonomous_hops",
        section: SettingSection::Limits,
        key: "swarm_max_autonomous_hops",
        label: "Swarm max autonomous hops",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_SWARM_MAX_AUTONOMOUS_HOPS as u64),
        help: "Maximum consecutive autonomous worker-to-worker Swarm Board wakeups without root or user intervention.",
        validation: SettingValidation {
            min: Some(1),
            max: Some(MAX_SWARM_MAX_AUTONOMOUS_HOPS_CEILING as u64),
            rules: &["must be in 1..=100"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "limits.subagent_max_data_bytes",
        section: SettingSection::Limits,
        key: "subagent_max_data_bytes",
        label: "Subagent max data bytes",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_SUBAGENT_MAX_DATA_BYTES),
        help: "Maximum serialized JSON bytes for one parent-to-child context or child-to-parent data payload (payloads above 64 KiB offload to BlobStore).",
        validation: SettingValidation {
            min: Some(1),
            max: Some(MAX_SUBAGENT_DATA_BYTES_CEILING),
            rules: &["must be in 1..=67108864"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "limits.subagent_tree_max_tokens",
        section: SettingSection::Limits,
        key: "subagent_tree_max_tokens",
        label: "Subagent tree max tokens",
        value_type: SettingType::OptionalInteger,
        default: SettingDefault::Optional,
        help: "Optional total subagent tree token cap (input + output tokens summed across root and all descendants). Leave empty for unlimited; once reached, new spawns and autonomous board wakeups are rejected.",
        validation: SettingValidation {
            min: Some(1),
            max: None,
            rules: &["must be a positive integer or empty (unlimited)"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "limits.subagent_default_max_steps",
        section: SettingSection::Limits,
        key: "subagent_default_max_steps",
        label: "Subagent default max steps",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_SUBAGENT_DEFAULT_MAX_STEPS as u64),
        help: "Default maximum steps per tools.agents.spawn_rlm invocation when max_steps is omitted (default 80).",
        validation: SettingValidation {
            min: Some(1),
            max: Some(MAX_SUBAGENT_DEFAULT_MAX_STEPS_CEILING as u64),
            rules: &["must be in 1..=1000"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "limits.worktree_cargo_target",
        section: SettingSection::Limits,
        key: "worktree_cargo_target",
        label: "Worktree Cargo target",
        value_type: SettingType::Enum(WORKTREE_CARGO_TARGET_VALUES),
        default: SettingDefault::Enum("isolated"),
        help: "Cargo target strategy for worktree subagents: isolated (default) sets per-worktree CARGO_TARGET_DIR=<worktree>/target and automatically sets RUSTC_WRAPPER=<sccache> when sccache is on PATH (preventing cross-worktree .rmeta clobbering and stale CARGO_MANIFEST_DIR); shared exports CARGO_TARGET_DIR=<root>/target (opt-in only for non-overlapping crates).",
        validation: SettingValidation {
            min: None,
            max: None,
            rules: &["must be isolated or shared"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "session_memory.max_value_bytes",
        section: SettingSection::SessionMemory,
        key: "max_value_bytes",
        label: "Memory value byte cap",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_SESSION_MEMORY_MAX_VALUE_BYTES),
        help: "Maximum canonical JSON bytes for one memory.session value.",
        validation: SettingValidation {
            min: Some(1),
            max: None,
            rules: &["must be greater than 0"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "session_memory.max_total_bytes",
        section: SettingSection::SessionMemory,
        key: "max_total_bytes",
        label: "Memory total byte cap",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_SESSION_MEMORY_MAX_TOTAL_BYTES),
        help: "Maximum canonical JSON bytes for the whole memory.session dict.",
        validation: SettingValidation {
            min: Some(1),
            max: None,
            rules: &["must be greater than 0"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "session_memory.max_depth",
        section: SettingSection::SessionMemory,
        key: "max_depth",
        label: "Memory value depth cap",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_SESSION_MEMORY_MAX_DEPTH as u64),
        help: "Maximum container nesting depth for one memory.session value.",
        validation: SettingValidation {
            min: Some(1),
            max: None,
            rules: &["must be greater than 0"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "session_memory.max_keys",
        section: SettingSection::SessionMemory,
        key: "max_keys",
        label: "Memory key cap",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_SESSION_MEMORY_MAX_KEYS as u64),
        help: "Maximum number of top-level memory.session keys.",
        validation: SettingValidation {
            min: Some(1),
            max: None,
            rules: &["must be greater than 0"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "session_memory.max_key_chars",
        section: SettingSection::SessionMemory,
        key: "max_key_chars",
        label: "Memory key character cap",
        value_type: SettingType::Integer,
        default: SettingDefault::Integer(DEFAULT_SESSION_MEMORY_MAX_KEY_CHARS as u64),
        help: "Maximum Unicode characters in one memory.session top-level key.",
        validation: SettingValidation {
            min: Some(1),
            max: None,
            rules: &["must be greater than 0"],
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "session_memory.reminder_soft_ratio",
        section: SettingSection::SessionMemory,
        key: "reminder_soft_ratio",
        label: "Memory soft reminder ratio",
        value_type: SettingType::Ratio,
        default: SettingDefault::Float(DEFAULT_SESSION_MEMORY_REMINDER_SOFT_RATIO),
        help: "Deliver a soft memory size reminder when bytes or keys reach this ratio of the caps.",
        validation: SettingValidation {
            min: None,
            max: None,
            rules: MEMORY_RATIO_RULE,
        },
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "session_memory.reminder_hard_ratio",
        section: SettingSection::SessionMemory,
        key: "reminder_hard_ratio",
        label: "Memory hard reminder ratio",
        value_type: SettingType::Ratio,
        default: SettingDefault::Float(DEFAULT_SESSION_MEMORY_REMINDER_HARD_RATIO),
        help: "Deliver a hard memory size reminder when bytes or keys reach this ratio of the caps.",
        validation: SettingValidation {
            min: None,
            max: None,
            rules: MEMORY_RATIO_RULE,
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
        help: "Responses state mode; autodetect starts stateful, probes with a minimal synthetic preflight request, and falls back to stateless when the provider rejects or ignores chain continuation, remembering the result per provider. Explicit stateless never probes or sends provider-side response state. Stateful keeps provider-side state with retention implications.",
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
        path: "providers.<name>.models.<id>.display_name",
        section: SettingSection::Model,
        key: "display_name",
        label: "Display name",
        value_type: SettingType::String,
        default: SettingDefault::Computed("last model id segment"),
        help: "Local alias shown in Settings and the model selector; never sent to the provider. Defaults to the last `/` segment of the wire model id.",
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
        path: "providers.<name>.models.<id>.rlm_enabled",
        section: SettingSection::Model,
        key: "rlm_enabled",
        label: "RLM subagent",
        value_type: SettingType::Boolean,
        default: SettingDefault::Bool(true),
        help: "Allow RLM subagents (tools.agents.*) to select this model. Disable to prevent subagents from spawning expensive or unsuitable models.",
        validation: SettingValidation::ANY,
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "providers.<name>.models.<id>.max_concurrent_requests",
        section: SettingSection::Model,
        key: "max_concurrent_requests",
        label: "Max concurrent requests",
        value_type: SettingType::OptionalInteger,
        default: SettingDefault::Optional,
        help: "Optional per-model concurrent provider request cap across all root sessions and subagents (empty = unlimited). Waiting for a permit is cooperatively cancellable by Stop.",
        validation: SettingValidation {
            min: Some(1),
            max: None,
            rules: &["must be a positive integer or empty"],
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
        label: "Reasoning replay requirement",
        value_type: SettingType::Enum(REASONING_REPLAY_REQUIREMENT_VALUES),
        default: SettingDefault::Enum("none"),
        help: "Always-on replay sends stored items whenever valid; this selects pre-HTTP validation: none, reasoning_content (every prior turn with tools), or tool_call_signature (current-turn first tool call); is never inferred from provider or model names.",
        validation: SettingValidation {
            min: None,
            max: None,
            rules: &["must be none, reasoning_content, or tool_call_signature"],
        },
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
    SettingSpec {
        path: "daemon.tray_icon",
        section: SettingSection::Daemon,
        key: "tray_icon",
        label: "System tray icon",
        value_type: SettingType::Boolean,
        default: SettingDefault::Bool(DEFAULT_DAEMON_TRAY_ICON),
        help: "Show a Linux system tray icon when the optional harutald background daemon is running (not in default standalone harutal-app mode). Use `mise run daemon` to start harutald; --no-tray always disables the tray.",
        validation: SettingValidation::ANY,
        restart: SettingRestart::RestartRequired,
        user_editable: true,
    },
    SettingSpec {
        path: "skills.agent_authoring",
        section: SettingSection::Skills,
        key: "agent_authoring",
        label: "Agent skill authoring",
        value_type: SettingType::Enum(&["suggest", "off"]),
        default: SettingDefault::Enum("suggest"),
        help: "Whether the model may call tools.skills.suggest to propose reusable skills with cited block ranges.",
        validation: SettingValidation::ANY,
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "skills.extra_paths",
        section: SettingSection::Skills,
        key: "extra_paths",
        label: "Extra skill paths",
        value_type: SettingType::StringList,
        default: SettingDefault::Optional,
        help: "Additional read-only global skill directories scanned after project skills and before the native data-root store.",
        validation: SettingValidation::ANY,
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "skills.disabled",
        section: SettingSection::Skills,
        key: "disabled",
        label: "Disabled skills",
        value_type: SettingType::StringList,
        default: SettingDefault::Optional,
        help: "Skill keys to disable (\"<scope>:<name>\" or \"<name>\").",
        validation: SettingValidation::ANY,
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "skills.locked",
        section: SettingSection::Skills,
        key: "locked",
        label: "Locked skills",
        value_type: SettingType::StringList,
        default: SettingDefault::Optional,
        help: "Skill keys to lock/pin (\"<scope>:<name>\" or \"<name>\").",
        validation: SettingValidation::ANY,
        restart: SettingRestart::Live,
        user_editable: true,
    },
    SettingSpec {
        path: "skills.repos",
        section: SettingSection::Skills,
        key: "repos",
        label: "Git skill repositories",
        value_type: SettingType::Table,
        default: SettingDefault::Optional,
        help: "Subscribed Git repositories with commit-SHA pinning for the Discover Skills tab ([[skills.repos]]).",
        validation: SettingValidation::ANY,
        restart: SettingRestart::Live,
        user_editable: false,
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

pub(super) fn path_matches(template: &str, input: &[&str]) -> bool {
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
