//! Settings state types, rows, drafts, and shared data structures.

use super::*;

/// Application version shown in the Data & About section.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
/// License identifier shown in the Data & About section.
pub const LICENSE_NAME: &str = "GPL-3.0-only";

/// Top-level Settings section tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    /// OpenAI-compatible provider endpoints, protocols, and credentials.
    Providers,
    /// Per-provider model list, discovery picker, and capability overrides.
    Models,
    /// Agent route, prompt, and step settings.
    Agent,
    /// Permission mode selection.
    Permissions,
    /// Compaction thresholds and summary caps.
    Compaction,
    /// Runtime, tool, shell, and image limits.
    Limits,
    /// Opt-in local `harutald` daemon settings.
    Daemon,
    /// Resolved XDG paths, session count, version, license, and logs.
    DataAbout,
}

impl SettingsTab {
    /// All eight Settings tabs in display order.
    pub const ALL: [Self; 8] = [
        Self::Providers,
        Self::Models,
        Self::Agent,
        Self::Permissions,
        Self::Compaction,
        Self::Limits,
        Self::Daemon,
        Self::DataAbout,
    ];

    /// Returns the tab title.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Providers => "Providers",
            Self::Models => "Models",
            Self::Agent => "Agent",
            Self::Permissions => "Permissions",
            Self::Compaction => "Compaction",
            Self::Limits => "Limits",
            Self::Daemon => "Daemon",
            Self::DataAbout => "Data & About",
        }
    }

    /// Maps a schema section to the tab that renders it.
    #[must_use]
    pub const fn for_section(section: SettingSection) -> Self {
        match section {
            SettingSection::Root => Self::DataAbout,
            SettingSection::Agent | SettingSection::SessionMemory | SettingSection::Skills => {
                Self::Agent
            }
            SettingSection::Permissions => Self::Permissions,
            SettingSection::Compaction => Self::Compaction,
            SettingSection::Limits => Self::Limits,
            SettingSection::Daemon => Self::Daemon,
            SettingSection::Provider => Self::Providers,
            SettingSection::Model | SettingSection::ModelReasoning => Self::Models,
        }
    }
}

/// Input value for one schema setting edit.
#[derive(Debug, Clone, PartialEq)]
pub enum SettingInput {
    /// Boolean toggle.
    Bool(bool),
    /// Unsigned integer.
    Integer(u64),
    /// Floating-point or ratio value.
    Float(f64),
    /// Text, URL, enum, credential reference, or reasoning level.
    Text(String),
    /// Ordered string list.
    List(Vec<String>),
}

/// Result of a settings commit, reset, or CRUD action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitOutcome {
    /// The change was validated and written atomically.
    Applied,
    /// The change needs explicit user confirmation before writing.
    Pending(ConfirmationKind),
    /// The change was rejected; the configuration file is unchanged.
    Rejected(String),
    /// Nothing needed to change (for example resetting a non-overridden field).
    Unchanged,
}

/// Kind of pending confirmation dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmationKind {
    /// Mid-session provider, model, protocol, `response_state`, or ratio change warning.
    MidSessionSwitch,
    /// Explicit confirmation for enabling `danger-full-access`.
    DangerFullAccess,
}

/// Reason a mid-session change requires confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MidSessionReason {
    /// Selected agent provider changed.
    ProviderChanged,
    /// Selected agent model changed.
    ModelChanged,
    /// Active provider wire protocol changed.
    ProtocolChanged,
    /// Active provider Responses state mode changed.
    ResponseStateChanged,
    /// Active provider base URL changed.
    BaseUrlChanged,
    /// Compaction ratio changed.
    CompactionRatioChanged,
}

impl MidSessionReason {
    /// Short label used in the confirmation message.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ProviderChanged => "provider",
            Self::ModelChanged => "model",
            Self::ProtocolChanged => "API protocol",
            Self::ResponseStateChanged => "response_state",
            Self::BaseUrlChanged => "base URL",
            Self::CompactionRatioChanged => "compaction ratios",
        }
    }
}

/// Queued side effect for the application shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsAction {
    /// Open the resolved log directory in the system file manager.
    OpenLogs(PathBuf),
    /// Re-read the OS / Qt color scheme and font configuration.
    ReloadOsTheme,
    /// Toggle between dwell-to-lock and manual-only Paradox tooltip locking.
    ToggleTooltipLockMode,
}

/// Error returned when starting an explicit model refresh.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RefreshError {
    /// The provider is not configured.
    #[error("provider `{0}` is not configured")]
    UnknownProvider(String),
    /// A refresh is already running; cancel it first.
    #[error("a model refresh is already running")]
    AlreadyRunning,
    /// Writes are disabled (read-only or invalid configuration).
    #[error("configuration is read-only")]
    ReadOnly,
    /// The credential could not be resolved for the discovery request.
    #[error("credential unavailable: {0}")]
    CredentialUnavailable(String),
}

/// Public status of the explicit model refresh.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelRefreshStatus {
    /// No refresh has been started.
    Idle,
    /// A refresh is running and can be cancelled by Stop.
    Running {
        /// Provider being refreshed.
        provider: String,
        /// Generation identifier used to discard stale results.
        generation: u64,
    },
    /// The refresh completed with discovered models.
    Succeeded {
        /// Provider that was refreshed.
        provider: String,
        /// Number of discovered models.
        count: usize,
    },
    /// The refresh failed with a sanitized error.
    Failed {
        /// Provider that was refreshed.
        provider: String,
        /// Sanitized error message.
        message: String,
    },
    /// The refresh was cancelled (for example by Stop).
    Cancelled {
        /// Provider that was refreshed.
        provider: String,
    },
}

/// One explicit model discovery job for the application shell to execute.
///
/// The shell runs `ModelDiscovery::fetch` on its Tokio runtime with the request, credential, and
/// cancellation token, then reports the result through [`SettingsState::finish_model_refresh`].
pub struct ModelRefreshJob {
    pub(super) generation: u64,
    pub(super) provider: ProviderId,
    pub(super) request: ModelDiscoveryRequest,
    pub(super) credential: SecretString,
    pub(super) cancel: CancelToken,
}

impl ModelRefreshJob {
    /// Generation identifier to pass back to [`SettingsState::finish_model_refresh`].
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Provider being refreshed.
    #[must_use]
    pub fn provider(&self) -> &ProviderId {
        &self.provider
    }

    /// Discovery request (`GET {base_url}/models`).
    #[must_use]
    pub fn request(&self) -> &ModelDiscoveryRequest {
        &self.request
    }

    /// Resolved credential for the discovery request; never render or log it.
    #[must_use]
    pub fn credential(&self) -> &SecretString {
        &self.credential
    }

    /// Cancellation token shared with Stop handling.
    #[must_use]
    pub fn cancel(&self) -> CancelToken {
        self.cancel.clone()
    }
}

impl fmt::Debug for ModelRefreshJob {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ModelRefreshJob")
            .field("generation", &self.generation)
            .field("provider", &self.provider)
            .field("request", &self.request)
            .field("credential", &"[REDACTED]")
            .finish()
    }
}

/// Draft used to create a provider from the Settings UI.
/// Draft inputs for adding a new provider in Settings.
#[derive(Clone, PartialEq, Eq)]
pub struct NewProviderDraft {
    /// Provider key in `[providers]`.
    pub id: String,
    /// Optional display name; empty falls back to the provider key.
    pub display_name: String,
    /// HTTP(S) base URL.
    pub base_url: String,
    /// `responses` or `chat_completions`.
    pub api: String,
    /// `autodetect`, `stateless`, or `stateful` (Responses only).
    pub response_state: String,
    /// When `true`, read the API key from the derived `<PROVIDER_ID>_API_KEY` environment variable.
    pub use_env_var: bool,
    /// Optional write-only API key saved directly into the credential store when `use_env_var` is false.
    pub api_key: SecretDraft,
    /// Optional explicit `credential:<name>` or `env:<VAR>` override for programmatic callers.
    pub credential: String,
}

impl fmt::Debug for NewProviderDraft {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NewProviderDraft")
            .field("id", &self.id)
            .field("display_name", &self.display_name)
            .field("base_url", &self.base_url)
            .field("api", &self.api)
            .field("response_state", &self.response_state)
            .field("use_env_var", &self.use_env_var)
            .field("api_key", &"[REDACTED]")
            .field("credential", &self.credential)
            .finish()
    }
}

impl Default for NewProviderDraft {
    fn default() -> Self {
        Self {
            id: String::new(),
            display_name: String::new(),
            base_url: String::new(),
            api: "responses".to_owned(),
            response_state: "autodetect".to_owned(),
            use_env_var: false,
            api_key: SecretDraft::default(),
            credential: String::new(),
        }
    }
}

/// Summary of one configured provider for selectors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSummary {
    /// Provider key.
    pub id: ProviderId,
    /// Effective display name.
    pub display_name: String,
    /// Explicit wire protocol.
    pub api: ApiProtocol,
    /// Responses state mode.
    pub response_state: ResponseState,
}

/// Summary of one model in the provider's model list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSummary {
    /// Wire model id.
    pub id: ModelId,
    /// Effective local display name: the user alias, else the wire-id tail.
    pub display_name: String,
    /// Whether the user has a model override table in config.
    pub has_override: bool,
    /// Whether discovery metadata exists for the model.
    pub discovered: bool,
    /// Whether this is the selected agent model.
    pub is_agent_model: bool,
}

/// One row of the model-picker dialog: a discovered model plus whether it is already added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPickerEntry {
    /// Wire model id.
    pub id: ModelId,
    /// Whether the model already has a configured entry (added).
    pub added: bool,
    /// Whether the model is currently checked for adding.
    pub selected: bool,
    /// Discovered context window, when reported.
    pub context_window: Option<u64>,
    /// Discovered maximum output tokens, when reported.
    pub max_output_tokens: Option<u64>,
    /// Discovered image-input capability, when reported.
    pub image_input: Option<bool>,
    /// Whether discovered metadata reports supported reasoning levels.
    pub reasoning: bool,
}

/// Open state of the searchable model-picker dialog opened by Refresh models.
#[derive(Debug, Clone)]
pub(super) struct ModelPicker {
    pub(super) provider: ProviderId,
    pub(super) query: String,
    pub(super) selected: BTreeSet<ModelId>,
}

/// Host-generated write-only credential display state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialDisplay {
    /// Configured reference (`credential:<name>` or `env:<VAR>`).
    pub reference: String,
    /// Whether a value exists in the effective source.
    pub configured: bool,
    /// Effective source when configured.
    pub source: Option<CredentialSource>,
    /// Host-generated masked preview (never the secret).
    pub masked: String,
    /// Fallback credentials file path when relevant.
    pub fallback_path: Option<PathBuf>,
    /// Warnings such as the unencrypted fallback notice.
    pub warnings: Vec<CredentialWarning>,
    /// Preview error message when the fallback file is insecure or malformed.
    pub preview_error: Option<String>,
    /// Stale fallback cleanup status from the latest save.
    pub stale_cleanup: Option<FallbackCleanup>,
    /// Destination of the latest save.
    pub save_destination: Option<SaveDestination>,
}

/// Control kind for one schema-driven Settings row.
#[derive(Debug, Clone, PartialEq)]
pub enum RowControl {
    /// Group header for table/map settings.
    Group,
    /// Read-only value.
    ReadOnly,
    /// Boolean checkbox.
    Bool {
        /// Current value.
        value: bool,
    },
    /// Integer field.
    Integer {
        /// Current value.
        value: u64,
        /// Inclusive minimum from schema validation.
        min: Option<u64>,
        /// Inclusive maximum from schema validation.
        max: Option<u64>,
    },
    /// Floating-point or ratio field.
    Float {
        /// Current value.
        value: f64,
    },
    /// Compaction threshold accepting either a percentage/ratio of `W` or an exact token count.
    Threshold {
        /// Current threshold value.
        value: CompactionThreshold,
    },
    /// Single- or multi-line text field.
    Text {
        /// Current value.
        value: String,
        /// Whether to render a multi-line editor.
        multiline: bool,
    },
    /// Fixed enumeration selector.
    Enum {
        /// Allowed values.
        options: Vec<String>,
        /// Selected value.
        selected: String,
    },
    /// Ordered string list.
    StringList {
        /// Current values.
        values: Vec<String>,
    },
    /// HTTP(S) URL field.
    Url {
        /// Current value.
        value: String,
    },
    /// Write-only credential reference and key entry.
    CredentialReference {
        /// Host-generated credential display state.
        display: CredentialDisplay,
    },
    /// Reasoning level selector (empty means model default).
    ReasoningLevel {
        /// Available levels.
        options: Vec<String>,
        /// Selected level or empty.
        selected: String,
    },
    /// Dynamic selector for provider or model ids.
    Choice {
        /// Available ids.
        options: Vec<String>,
        /// Display labels parallel to `options`; an empty entry shows the id itself.
        labels: Vec<String>,
        /// Selected id.
        selected: String,
    },
}

/// One rendered Settings row with schema metadata, effective value, provenance, and state.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingRow {
    /// Template path from [`SettingSpec`].
    pub schema_path: &'static str,
    /// Concrete dotted path with dynamic provider/model segments resolved.
    pub path: String,
    /// Concrete path segments used for writes and provenance lookups.
    pub segments: Vec<String>,
    /// Schema section.
    pub section: SettingSection,
    /// Short GUI label.
    pub label: &'static str,
    /// Help text.
    pub help: &'static str,
    /// Schema control type.
    pub value_type: SettingType,
    /// Formatted effective value.
    pub effective: String,
    /// Formatted default metadata.
    pub default_text: String,
    /// Effective provenance badge.
    pub provenance: Provenance,
    /// Whether the row may be edited now.
    pub editable: bool,
    /// Whether reset-to-default is available.
    pub can_reset: bool,
    /// Control kind and current value.
    pub control: RowControl,
    /// Whether the control is enabled.
    pub enabled: bool,
    /// Why the control is disabled.
    pub disabled_reason: Option<String>,
    /// Inline validation error for this row.
    pub validation_error: Option<String>,
    /// Non-fatal warning for this row.
    pub warning: Option<String>,
}

/// Recomputed compaction thresholds, provenance, and warnings preview.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionPreview {
    /// Effective model context window `W`.
    pub context_window: u64,
    /// Where `W` came from (`default`, `discovered`, or `user`).
    pub context_window_provenance: Provenance,
    /// Model maximum output tokens.
    pub max_output_tokens: u64,
    /// Where the model maximum output came from.
    pub max_output_tokens_provenance: Provenance,
    /// Requested output reserve before clamping to the model maximum.
    pub requested_output_limit: u64,
    /// Where the requested `agent.output_limit_tokens` came from.
    pub requested_output_limit_provenance: Provenance,
    /// Effective output reserve `O` after clamping.
    pub output_limit: u64,
    /// Effective provenance of `O` (the requested source, or the model maximum when clamped).
    pub output_limit_provenance: Provenance,
    /// Whether the requested reserve was clamped to `max_output_tokens`.
    pub output_limit_clamped: bool,
    /// Safety margin `B`.
    pub safety_margin_tokens: u64,
    /// Where `compaction.safety_margin_tokens` came from.
    pub safety_margin_tokens_provenance: Provenance,
    /// Remaining input budget `E = max(0, W - O - B)`.
    pub effective_input_budget: u64,
    /// Soft reminder token threshold (capped to `E`).
    pub reminder_threshold: u64,
    /// Hard-push token threshold (capped to `E`).
    pub hard_push_threshold: u64,
    /// Enforcement token threshold (capped to `E`).
    pub enforce_threshold: u64,
    /// Complete-compaction token threshold (capped to `E`).
    pub complete_threshold: u64,
    /// Uncapped soft reminder threshold before capping to `E`.
    pub raw_reminder_threshold: u64,
    /// Uncapped hard-push threshold before capping to `E`.
    pub raw_hard_push_threshold: u64,
    /// Uncapped enforcement threshold before capping to `E`.
    pub raw_enforce_threshold: u64,
    /// Uncapped complete-compaction threshold before capping to `E`.
    pub raw_complete_threshold: u64,
    /// Escalation tiers whose configured threshold was capped to `E` (collapsed).
    pub capped_tiers: Vec<CompactionTier>,
    /// Retain ratio.
    pub retain_ratio: f64,
    /// Highest configured raw threshold exceeding live input budget `E` (capped to `E`), if any.
    pub max_threshold_exceeding_live_budget: Option<u64>,
    /// Visible compaction warnings (sub-1M window, `O >= W - B`).
    pub warnings: Vec<CompactionWarning>,
}

impl CompactionPreview {
    /// Computes the preview for a configuration and optional discovered model metadata.
    #[must_use]
    pub fn from_config(config: &ConfigV1, discovered: Option<&DiscoveredModel>) -> Self {
        let requested_provenance =
            if config.agent.output_limit_tokens.get() == DEFAULT_OUTPUT_LIMIT_TOKENS {
                Provenance::Default
            } else {
                Provenance::User
            };
        let safety_provenance =
            if config.compaction.safety_margin_tokens == DEFAULT_SAFETY_MARGIN_TOKENS {
                Provenance::Default
            } else {
                Provenance::User
            };
        Self::from_config_with_provenance(
            config,
            discovered,
            requested_provenance,
            safety_provenance,
        )
    }

    /// Computes the preview with exact configuration provenance for the requested output reserve
    /// and safety margin (as tracked by the Settings store).
    #[must_use]
    pub fn from_config_with_provenance(
        config: &ConfigV1,
        discovered: Option<&DiscoveredModel>,
        requested_output_limit_provenance: Provenance,
        safety_margin_tokens_provenance: Provenance,
    ) -> Self {
        // Budget preview mirrors request-builder capability resolution: model capabilities are
        // resolved independently of the agent reasoning-level validity check so the preview can
        // never fall back to defaults while requests would use the real model limits.
        let capabilities = config
            .agent
            .model
            .as_ref()
            .and_then(|model| {
                config
                    .resolve_model_capabilities(&config.agent.provider, model, discovered)
                    .ok()
            })
            .unwrap_or_else(ModelCapabilities::conservative_fallback);
        let policy = config.compaction_policy().unwrap_or_default();
        let requested_output_limit = config.agent.output_limit_tokens.get();
        let output_limit = config.effective_output_limit(&capabilities);
        let output_limit_clamped =
            requested_output_limit > capabilities.max_output_tokens.value.get();
        let output_limit_provenance = if output_limit_clamped {
            capabilities.max_output_tokens.provenance
        } else {
            requested_output_limit_provenance
        };
        let window = capabilities.context_window.value.get();
        let budget = policy.effective_input_budget(capabilities.context_window.value, output_limit);
        let thresholds = policy.thresholds.tier_thresholds(window, budget);
        let raw = policy.thresholds.raw_tier_thresholds(window);
        let capped_tiers = policy.thresholds.capped_tiers(window, budget);
        let max_exceeding = policy
            .thresholds
            .max_threshold_exceeding_live_budget(window, budget);
        let warnings = policy.warnings(capabilities.context_window.value, output_limit);
        Self {
            context_window: window,
            context_window_provenance: capabilities.context_window.provenance,
            max_output_tokens: capabilities.max_output_tokens.value.get(),
            max_output_tokens_provenance: capabilities.max_output_tokens.provenance,
            requested_output_limit,
            requested_output_limit_provenance,
            output_limit: output_limit.get(),
            output_limit_provenance,
            output_limit_clamped,
            safety_margin_tokens: policy.safety_margin_tokens,
            safety_margin_tokens_provenance,
            effective_input_budget: budget,
            reminder_threshold: thresholds.reminder,
            hard_push_threshold: thresholds.hard_push,
            enforce_threshold: thresholds.enforce,
            complete_threshold: thresholds.complete,
            raw_reminder_threshold: raw.reminder,
            raw_hard_push_threshold: raw.hard_push,
            raw_enforce_threshold: raw.enforce,
            raw_complete_threshold: raw.complete,
            capped_tiers,
            retain_ratio: policy.thresholds.retain.get(),
            max_threshold_exceeding_live_budget: max_exceeding,
            warnings,
        }
    }

    /// Returns the remaining input budget `E` available to projected input after `O` and `B`.
    #[must_use]
    pub const fn remaining_input_tokens(&self) -> u64 {
        self.effective_input_budget
    }

    /// Returns whether no input budget remains for a model request.
    #[must_use]
    pub const fn has_zero_input(&self) -> bool {
        self.effective_input_budget == 0
    }

    /// Returns a concrete recovery hint when the resolved budget leaves no input room.
    #[must_use]
    pub fn recovery_hint(&self) -> Option<String> {
        if !self.has_zero_input() {
            return None;
        }
        Some(format!(
            "No input budget remains: output reserve {} + safety margin {} fills context window {}. Lower agent.output_limit_tokens or raise this model's context_window / max_output_tokens in Settings before sending; requests are not blocked or clamped automatically.",
            format_count(self.output_limit),
            format_count(self.safety_margin_tokens),
            format_count(self.context_window)
        ))
    }
}

/// Resolved XDG paths and static application information for Data & About.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AboutInfo {
    /// Resolved config directory.
    pub config_dir: PathBuf,
    /// Resolved `config.toml` path.
    pub config_file: PathBuf,
    /// Resolved data directory.
    pub data_dir: PathBuf,
    /// Resolved fallback credentials file path.
    pub credentials_file: PathBuf,
    /// Resolved state directory.
    pub state_dir: PathBuf,
    /// Resolved log directory.
    pub logs_dir: PathBuf,
    /// Resolved cache directory.
    pub cache_dir: PathBuf,
    /// Resolved model discovery cache file.
    pub models_cache_file: PathBuf,
    /// Resolved Responses state detection cache file.
    pub response_state_cache_file: PathBuf,
    /// Resolved sessions root.
    pub sessions_dir: PathBuf,
    /// Number of session directories containing an `events.jsonl`.
    pub workspace_session_count: usize,
    /// Application version.
    pub app_version: String,
    /// License identifier.
    pub license: &'static str,
}

impl AboutInfo {
    /// Builds the Data & About information from resolved XDG roots.
    #[must_use]
    pub fn from_xdg(xdg: &XdgRoots) -> Self {
        let sessions_dir = xdg.sessions_dir();
        Self {
            config_dir: xdg.config_dir(),
            config_file: xdg.config_file(),
            data_dir: xdg.data_dir(),
            credentials_file: xdg.credentials_file(),
            state_dir: xdg.state_dir(),
            logs_dir: xdg.logs_dir(),
            cache_dir: xdg.cache_dir(),
            models_cache_file: xdg.models_cache_file(),
            response_state_cache_file: xdg.response_state_cache_file(),
            workspace_session_count: count_sessions(&sessions_dir),
            sessions_dir,
            app_version: APP_VERSION.to_owned(),
            license: LICENSE_NAME,
        }
    }

    /// Telemetry is never enabled in v1.
    #[must_use]
    pub const fn telemetry_enabled(&self) -> bool {
        false
    }

    /// Update checks are never enabled in v1.
    #[must_use]
    pub const fn update_checks_enabled(&self) -> bool {
        false
    }
}

pub(super) fn count_sessions(sessions_dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(sessions_dir) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false)
                && entry.path().join("events.jsonl").is_file()
        })
        .count()
}

pub(super) fn count_sessions_for_workspace(sessions_dir: &Path, workspace: Option<&Path>) -> usize {
    let Some(workspace) = workspace else {
        return 0;
    };
    let Ok(entries) = fs::read_dir(sessions_dir) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false)
                && entry.path().join("events.jsonl").is_file()
                && JsonlLog::for_session(&harutal_store::fs::SessionDir::new(entry.path()))
                    .read_header()
                    .is_ok_and(|header| header.workspace.as_path() == workspace)
        })
        .count()
}

#[derive(Debug, Clone)]
pub(super) struct CredentialSaveStatus {
    pub(super) destination: SaveDestination,
    pub(super) fallback_cleanup: Option<FallbackCleanup>,
}

#[derive(Debug, Clone)]
pub(super) enum RefreshState {
    Idle,
    Running {
        provider: ProviderId,
        generation: u64,
        cancel: CancelToken,
    },
    Succeeded {
        provider: ProviderId,
        count: usize,
    },
    Failed {
        provider: ProviderId,
        message: String,
    },
    Cancelled {
        provider: ProviderId,
    },
}

#[derive(Debug, Clone)]
pub(super) enum DocEdit {
    SetValue { segments: Vec<String>, value: Value },
    SetTable { segments: Vec<String>, table: Table },
    Remove { segments: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ProviderRefresh {
    None,
    Credential(ProviderId),
    Origin(ProviderId),
    Full(ProviderId),
    Removed(ProviderId),
}

#[derive(Debug, Clone)]
pub(super) struct PendingConfirmation {
    pub(super) edits: Vec<DocEdit>,
    pub(super) target_path: String,
    pub(super) refresh: ProviderRefresh,
    pub(super) reasons: Vec<MidSessionReason>,
    pub(super) kind: ConfirmationKind,
    pub(super) message: String,
}

#[derive(Debug, Clone)]
pub(super) enum UiAction {
    SelectTab(SettingsTab),
    SelectProvider(String),
    SelectModel(String),
    CollapseModel,
    ToggleAddModel,
    SetFieldText {
        segments: Vec<String>,
        raw: String,
    },
    SetFieldBool {
        segments: Vec<String>,
        value: bool,
    },
    SetFieldEnum {
        segments: Vec<String>,
        value: String,
    },
    SetFieldList {
        segments: Vec<String>,
        values: Vec<String>,
    },
    ResetField {
        segments: Vec<String>,
    },
    SaveCredential {
        provider: String,
    },
    ClearCredential {
        provider: String,
    },
    RefreshModels {
        provider: String,
    },
    TogglePickerModel {
        model: String,
    },
    ConfirmModelPicker,
    CloseModelPicker,
    CancelRefresh,
    ToggleAddProvider,
    AddProvider,
    DeleteProvider {
        provider: String,
    },
    AddModel {
        provider: String,
    },
    RemoveModel {
        provider: String,
        model: String,
    },
    ConfirmPending,
    CancelPending,
    OpenLogs,
    ReloadOsTheme,
    ToggleTooltipLockMode,
}

/// Typed autodetected Responses-state cache outcome for one `(provider, model)` route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectedResponseState {
    /// Endpoint validated stateful `previous_response_id` chain continuation.
    Stateful,
    /// Endpoint rejected or ignored stateful continuation; requests fall back to stateless.
    Stateless,
}

impl DetectedResponseState {
    /// Parses the canonical cached string from `response_state.json`.
    #[must_use]
    pub fn from_cached(raw: &str) -> Option<Self> {
        match raw {
            "stateful" => Some(Self::Stateful),
            "stateless" => Some(Self::Stateless),
            _ => None,
        }
    }

    /// Returns the canonical lowercase label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stateful => "stateful",
            Self::Stateless => "stateless",
        }
    }
}

/// Zeroized, Debug-redacted secret text buffer compatible with `egui::TextEdit`.
pub struct SecretDraft(secrecy::SecretBox<String>);

impl Clone for SecretDraft {
    fn clone(&self) -> Self {
        use secrecy::ExposeSecret as _;
        Self::new(self.0.expose_secret().as_str())
    }
}

impl PartialEq for SecretDraft {
    fn eq(&self, other: &Self) -> bool {
        use secrecy::ExposeSecret as _;
        self.0.expose_secret() == other.0.expose_secret()
    }
}

impl Eq for SecretDraft {}

impl Default for SecretDraft {
    fn default() -> Self {
        Self(secrecy::SecretBox::new(Box::new(String::new())))
    }
}

impl fmt::Debug for SecretDraft {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("[REDACTED]")
    }
}

impl SecretDraft {
    /// Creates a new zeroized secret draft initialized with `value`.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(secrecy::SecretBox::new(Box::new(value.into())))
    }

    /// Replaces the buffered secret value in place.
    pub fn set(&mut self, value: &str) {
        use secrecy::ExposeSecretMut as _;
        let buf = self.0.expose_secret_mut();
        buf.clear();
        buf.push_str(value);
    }

    /// Clears the buffered secret value.
    pub fn clear(&mut self) {
        use secrecy::ExposeSecretMut as _;
        self.0.expose_secret_mut().clear();
    }

    /// Returns `true` when no secret text is buffered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        use secrecy::ExposeSecret as _;
        self.0.expose_secret().is_empty()
    }

    /// Borrows the currently buffered secret text.
    #[must_use]
    pub fn expose(&self) -> &str {
        use secrecy::ExposeSecret as _;
        self.0.expose_secret().as_str()
    }

    /// Moves out the buffered secret and clears the draft.
    pub fn take_secret(&mut self) -> Option<SecretString> {
        use secrecy::ExposeSecretMut as _;
        let text = std::mem::take(self.0.expose_secret_mut());
        (!text.is_empty()).then(|| SecretString::from(text))
    }
}

impl egui::TextBuffer for SecretDraft {
    fn is_mutable(&self) -> bool {
        true
    }

    fn as_str(&self) -> &str {
        use secrecy::ExposeSecret as _;
        self.0.expose_secret().as_str()
    }

    fn insert_text(&mut self, text: &str, char_index: egui::text::CharIndex) -> usize {
        use secrecy::ExposeSecretMut as _;
        self.0.expose_secret_mut().insert_text(text, char_index)
    }

    fn delete_char_range(&mut self, char_range: std::ops::Range<egui::text::CharIndex>) {
        use secrecy::ExposeSecretMut as _;
        self.0.expose_secret_mut().delete_char_range(char_range);
    }

    fn type_id(&self) -> std::any::TypeId {
        std::any::TypeId::of::<Self>()
    }
}

/// Mutually exclusive inline form or picker dialog open inside Settings.
pub(super) enum SettingsDialog {
    /// Inline form for creating a new provider.
    AddProvider(NewProviderDraft),
    /// Inline form for entering one manual wire model id under the selected provider.
    AddModel { draft: String },
    /// Searchable multi-select picker over discovered models for one provider.
    ModelPicker(ModelPicker),
}

/// Schema-generated live Settings state.
///
/// This type owns no network or session state: it edits `config.toml` through [`ConfigStore`],
/// stores credentials through the injected [`CredentialStore`], queues next-request configuration
/// snapshots for the application shell, and exposes explicit model discovery jobs.
pub struct SettingsState {
    pub(super) store: ConfigStore,
    pub(super) credentials: CredentialStore,
    pub(super) loaded: Option<LoadedConfig>,
    pub(super) fallback_config: ConfigV1,
    pub(super) load_error: Option<String>,
    pub(super) read_only: bool,
    pub(super) diagnostics: Vec<ConfigDiagnostic>,
    pub(super) tab: SettingsTab,
    pub(super) selected_provider: Option<ProviderId>,
    pub(super) selected_model: Option<ModelId>,
    pub(super) mid_session: bool,
    pub(super) drafts: BTreeMap<String, String>,
    pub(super) dirty_drafts: BTreeSet<String>,
    pub(super) field_errors: BTreeMap<String, String>,
    pub(super) pending: Option<PendingConfirmation>,
    pub(super) credential_input: SecretDraft,
    pub(super) credential_previews: BTreeMap<ProviderId, Result<CredentialPreview, String>>,
    pub(super) credential_save_status: BTreeMap<ProviderId, CredentialSaveStatus>,
    pub(super) discovered: BTreeMap<ProviderId, Vec<DiscoveredModel>>,
    pub(super) detected_response_states: BTreeMap<(ProviderId, ModelId), DetectedResponseState>,
    pub(super) detected_cache_modified: Option<std::time::SystemTime>,
    pub(super) detected_cache_checked_at: Option<std::time::Instant>,
    pub(super) refresh: RefreshState,
    pub(super) next_refresh_generation: u64,
    pub(super) pending_refresh_job: Option<ModelRefreshJob>,
    pub(super) applied_configs: Vec<ConfigV1>,
    pub(super) actions: Vec<SettingsAction>,
    pub(super) about: AboutInfo,
    pub(super) dialog: Option<SettingsDialog>,
}

impl fmt::Debug for SettingsState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SettingsState")
            .field("tab", &self.tab)
            .field("read_only", &self.read_only)
            .field("mid_session", &self.mid_session)
            .field("credential_input", &self.credential_input)
            .field("pending", &self.pending.is_some())
            .finish_non_exhaustive()
    }
}
