//! Schema-generated live Settings panel with provenance, atomic saves, and offline-testable state.
//!
//! Every row is derived from [`harutal_config::schema::SettingSpec`] metadata: label, help text,
//! control kind, effective value, provenance badge, reset-to-default, and inline validation errors.
//! Writes go through [`ConfigStore`] (`toml_edit`, atomic) and are queued as next-request snapshots
//! via [`SettingsState::take_applied_configs`]; in-flight requests are never aborted.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::{Path, PathBuf};

use egui::{Color32, RichText};
use harutal_config::credentials::{
    CredentialPreview, CredentialRef, CredentialSource, CredentialStore, CredentialWarning,
    FallbackCleanup, SaveDestination, derive_provider_credential_name, derive_provider_env_var,
};
use harutal_config::schema::{
    self, ConfigDiagnostic, ConfigError, ConfigV1, ModelConfig, ProviderConfig, ResponseState,
    SettingDefault, SettingSection, SettingSpec, SettingType,
};
use harutal_config::store::{ConfigStore, LoadedConfig};
use harutal_config::xdg::XdgRoots;
use harutal_core::SecretString;
use harutal_core::compaction::{
    CONTEXT_WINDOW_BASELINE, CompactionThreshold, CompactionWarning, DEFAULT_OUTPUT_LIMIT_TOKENS,
    Ratio,
};
use harutal_core::ids::{ApiProtocol, BaseUrl, ModelId, ProviderId, ReasoningLevel};
use harutal_core::llm::{
    DiscoveredModel, ModelCapabilities, ModelDiscoveryRequest, Provenance, ProviderError,
    ProviderErrorKind, ReasoningCapability,
};
use harutal_core::policy::PermissionMode;
use harutal_core::traits::CancelToken;
use harutal_llm::{ModelDiscovery, cached_resolved_response_state};
use harutal_store::jsonl::JsonlLog;
use toml_edit::{Array, DocumentMut, Item, Table, TableLike, Value};

use crate::context_meter::format_count;
use crate::inspector::{ContextBarData, paint_context_bar};
use crate::os_theme::{
    BREAKPOINT_STACK_SETTINGS, CORNER_RADIUS_PX, HarutalTheme, SETTINGS_MAX_WIDTH, centered_column,
};
use crate::paradox_tooltip::TooltipLockMode;

/// Application version shown in the Data & About section.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
/// License identifier shown in the Data & About section.
pub const LICENSE_NAME: &str = "MITNC-1.1";

/// Top-level Settings section tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    /// Provider and model configuration.
    ProviderModel,
    /// Agent route, prompt, and step settings.
    Agent,
    /// Permission mode selection.
    Permissions,
    /// Compaction thresholds and summary caps.
    Compaction,
    /// Runtime, tool, shell, and image limits.
    Limits,
    /// Resolved XDG paths, session count, version, license, and logs.
    DataAbout,
}

impl SettingsTab {
    /// All six v1 Settings tabs in display order.
    pub const ALL: [Self; 6] = [
        Self::ProviderModel,
        Self::Agent,
        Self::Permissions,
        Self::Compaction,
        Self::Limits,
        Self::DataAbout,
    ];

    /// Returns the tab title.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::ProviderModel => "Provider & model",
            Self::Agent => "Agent",
            Self::Permissions => "Permissions",
            Self::Compaction => "Compaction",
            Self::Limits => "Limits",
            Self::DataAbout => "Data & About",
        }
    }

    /// Maps a schema section to the tab that renders it.
    #[must_use]
    pub const fn for_section(section: SettingSection) -> Self {
        match section {
            SettingSection::Root => Self::DataAbout,
            SettingSection::Agent => Self::Agent,
            SettingSection::Permissions => Self::Permissions,
            SettingSection::Compaction => Self::Compaction,
            SettingSection::Limits => Self::Limits,
            SettingSection::Provider | SettingSection::Model | SettingSection::ModelReasoning => {
                Self::ProviderModel
            }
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
    generation: u64,
    provider: ProviderId,
    request: ModelDiscoveryRequest,
    credential: SecretString,
    cancel: CancelToken,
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
    pub api_key: String,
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
            api_key: String::new(),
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
struct ModelPicker {
    provider: ProviderId,
    query: String,
    selected: BTreeSet<ModelId>,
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

/// Recomputed compaction thresholds and warnings preview.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionPreview {
    /// Effective model context window `W`.
    pub context_window: u64,
    /// Model maximum output tokens.
    pub max_output_tokens: u64,
    /// Effective output reserve `O` after clamping.
    pub output_limit: u64,
    /// Safety margin `B`.
    pub safety_margin_tokens: u64,
    /// Effective input budget `E = max(0, W - O - B)`.
    pub effective_input_budget: u64,
    /// Soft reminder token threshold.
    pub reminder_threshold: u64,
    /// Hard-push token threshold.
    pub hard_push_threshold: u64,
    /// Enforcement token threshold.
    pub enforce_threshold: u64,
    /// Complete-compaction token threshold.
    pub complete_threshold: u64,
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
        let capabilities = config
            .resolve_agent_capabilities(discovered)
            .unwrap_or_else(|_| ModelCapabilities::conservative_fallback());
        let policy = config.compaction_policy().unwrap_or_default();
        let output_limit = config.effective_output_limit(&capabilities);
        let window = capabilities.context_window.value.get();
        let budget = policy.effective_input_budget(capabilities.context_window.value, output_limit);
        let thresholds = policy.thresholds.tier_thresholds(window, budget);
        let max_exceeding = policy
            .thresholds
            .max_threshold_exceeding_live_budget(window, budget);
        let warnings = policy.warnings(capabilities.context_window.value, output_limit);
        Self {
            context_window: window,
            max_output_tokens: capabilities.max_output_tokens.value.get(),
            output_limit: output_limit.get(),
            safety_margin_tokens: policy.safety_margin_tokens,
            effective_input_budget: budget,
            reminder_threshold: thresholds.reminder,
            hard_push_threshold: thresholds.hard_push,
            enforce_threshold: thresholds.enforce,
            complete_threshold: thresholds.complete,
            retain_ratio: policy.thresholds.retain.get(),
            max_threshold_exceeding_live_budget: max_exceeding,
            warnings,
        }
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

fn count_sessions(sessions_dir: &Path) -> usize {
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

fn count_sessions_for_workspace(sessions_dir: &Path, workspace: Option<&Path>) -> usize {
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
struct CredentialSaveStatus {
    destination: SaveDestination,
    fallback_cleanup: Option<FallbackCleanup>,
}

#[derive(Debug, Clone)]
enum RefreshState {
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
enum DocEdit {
    SetValue { segments: Vec<String>, value: Value },
    SetTable { segments: Vec<String>, table: Table },
    Remove { segments: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProviderRefresh {
    None,
    Credential(ProviderId),
    Origin(ProviderId),
    Full(ProviderId),
    Removed(ProviderId),
}

#[derive(Debug, Clone)]
struct PendingConfirmation {
    edits: Vec<DocEdit>,
    target_path: String,
    refresh: ProviderRefresh,
    reasons: Vec<MidSessionReason>,
    kind: ConfirmationKind,
    message: String,
}

#[derive(Debug, Clone)]
enum UiAction {
    SelectTab(SettingsTab),
    SelectProvider(String),
    SelectModel(String),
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

/// Schema-generated live Settings state.
///
/// This type owns no network or session state: it edits `config.toml` through [`ConfigStore`],
/// stores credentials through the injected [`CredentialStore`], queues next-request configuration
/// snapshots for the application shell, and exposes explicit model discovery jobs.
pub struct SettingsState {
    store: ConfigStore,
    credentials: CredentialStore,
    loaded: Option<LoadedConfig>,
    fallback_config: ConfigV1,
    load_error: Option<String>,
    read_only: bool,
    diagnostics: Vec<ConfigDiagnostic>,
    tab: SettingsTab,
    selected_provider: Option<ProviderId>,
    selected_model: Option<ModelId>,
    mid_session: bool,
    drafts: BTreeMap<String, String>,
    dirty_drafts: BTreeSet<String>,
    field_errors: BTreeMap<String, String>,
    pending: Option<PendingConfirmation>,
    credential_input: String,
    credential_previews: BTreeMap<ProviderId, Result<CredentialPreview, String>>,
    credential_save_status: BTreeMap<ProviderId, CredentialSaveStatus>,
    discovered: BTreeMap<ProviderId, Vec<DiscoveredModel>>,
    detected_response_states: BTreeMap<ProviderId, String>,
    detected_cache_modified: Option<std::time::SystemTime>,
    refresh: RefreshState,
    next_refresh_generation: u64,
    pending_refresh_job: Option<ModelRefreshJob>,
    applied_configs: Vec<ConfigV1>,
    actions: Vec<SettingsAction>,
    about: AboutInfo,
    new_provider: NewProviderDraft,
    add_provider_open: bool,
    new_model: String,
    model_picker: Option<ModelPicker>,
}

impl fmt::Debug for SettingsState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SettingsState")
            .field("tab", &self.tab)
            .field("read_only", &self.read_only)
            .field("mid_session", &self.mid_session)
            .field("credential_input", &"[REDACTED]")
            .field("pending", &self.pending.is_some())
            .finish_non_exhaustive()
    }
}

impl SettingsState {
    /// Opens Settings over the supplied stores and XDG roots.
    ///
    /// Loading failures (invalid TOML, validation failures, or newer schema versions) are surfaced
    /// through [`Self::load_error`] and block writes so the existing file is never overwritten.
    #[must_use]
    pub fn open(store: ConfigStore, credentials: CredentialStore, xdg: &XdgRoots) -> Self {
        let about = AboutInfo::from_xdg(xdg);
        let mut state = Self {
            store,
            credentials,
            loaded: None,
            fallback_config: ConfigV1::default(),
            load_error: None,
            read_only: false,
            diagnostics: Vec::new(),
            tab: SettingsTab::ProviderModel,
            selected_provider: None,
            selected_model: None,
            mid_session: false,
            drafts: BTreeMap::new(),
            dirty_drafts: BTreeSet::new(),
            field_errors: BTreeMap::new(),
            pending: None,
            credential_input: String::new(),
            credential_previews: BTreeMap::new(),
            credential_save_status: BTreeMap::new(),
            discovered: BTreeMap::new(),
            detected_response_states: BTreeMap::new(),
            detected_cache_modified: Some(std::time::SystemTime::UNIX_EPOCH),
            refresh: RefreshState::Idle,
            next_refresh_generation: 0,
            pending_refresh_job: None,
            applied_configs: Vec::new(),
            actions: Vec::new(),
            about,
            new_provider: NewProviderDraft::default(),
            add_provider_open: false,
            new_model: String::new(),
            model_picker: None,
        };
        state.reload();
        state
    }

    /// Updates the workspace-scoped session count shown in Data & About.
    pub fn set_workspace(&mut self, workspace: Option<&std::path::Path>) {
        self.about.workspace_session_count =
            count_sessions_for_workspace(&self.about.sessions_dir, workspace);
    }

    /// Reloads configuration from disk, refreshing diagnostics, previews, and selection.
    pub fn reload(&mut self) {
        self.load_error = None;
        self.read_only = false;
        self.loaded = None;
        self.diagnostics.clear();
        self.field_errors.clear();
        self.drafts.clear();
        self.dirty_drafts.clear();
        self.model_picker = None;
        match self.store.load() {
            Ok(loaded) => {
                self.diagnostics = loaded.diagnostics().to_vec();
                self.loaded = Some(loaded);
            }
            Err(error) => {
                self.read_only = error.is_read_only();
                self.load_error = Some(error.to_string());
            }
        }
        self.refresh_all_credential_previews();
        self.load_discovered_cache();
        self.load_response_state_cache();
        self.refresh_selected();
    }

    /// Returns the validated configuration in effect (defaults when loading failed).
    #[must_use]
    pub fn config(&self) -> &ConfigV1 {
        self.loaded
            .as_ref()
            .map_or(&self.fallback_config, LoadedConfig::config)
    }

    /// Returns the load error, if the existing configuration could not be opened.
    #[must_use]
    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    /// Returns whether the configuration file opened read-only (newer schema version).
    #[must_use]
    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// Returns non-fatal diagnostics (unknown keys and warnings).
    #[must_use]
    pub fn diagnostics(&self) -> &[ConfigDiagnostic] {
        &self.diagnostics
    }

    /// Returns the current tab.
    #[must_use]
    pub fn selected_tab(&self) -> SettingsTab {
        self.tab
    }

    /// Selects the visible tab.
    pub fn select_tab(&mut self, tab: SettingsTab) {
        if tab != SettingsTab::ProviderModel {
            self.model_picker = None;
        }
        self.tab = tab;
    }

    /// Returns whether mid-session confirmation is active.
    #[must_use]
    pub fn mid_session(&self) -> bool {
        self.mid_session
    }

    /// Sets whether a session is mid-conversation (enables switch confirmation).
    pub fn set_mid_session(&mut self, mid_session: bool) {
        self.mid_session = mid_session;
    }

    /// Returns the pending confirmation kind, if any.
    #[must_use]
    pub fn pending_confirmation(&self) -> Option<ConfirmationKind> {
        self.pending.as_ref().map(|pending| pending.kind)
    }

    /// Returns the reasons for the pending mid-session confirmation.
    #[must_use]
    pub fn confirmation_reasons(&self) -> &[MidSessionReason] {
        self.pending
            .as_ref()
            .map_or(&[], |pending| pending.reasons.as_slice())
    }

    /// Returns the pending confirmation dialog message.
    #[must_use]
    pub fn confirmation_message(&self) -> Option<&str> {
        self.pending
            .as_ref()
            .map(|pending| pending.message.as_str())
    }

    /// Returns the inline validation error for a concrete dotted path.
    #[must_use]
    pub fn field_error(&self, path: &str) -> Option<&str> {
        self.field_errors.get(path).map(String::as_str)
    }

    /// Returns the Data & About information.
    #[must_use]
    pub fn about(&self) -> &AboutInfo {
        &self.about
    }

    /// Returns the selected provider id.
    #[must_use]
    pub fn selected_provider(&self) -> Option<&ProviderId> {
        self.selected_provider.as_ref()
    }

    /// Returns the selected model id.
    #[must_use]
    pub fn selected_model(&self) -> Option<&ModelId> {
        self.selected_model.as_ref()
    }

    /// Selects a provider for the Provider & model editor.
    pub fn select_provider(&mut self, provider: &str) -> bool {
        let Ok(provider_id) = ProviderId::try_new(provider.to_owned()) else {
            return false;
        };
        if !self.config().providers.contains_key(&provider_id) {
            return false;
        }
        if self.selected_provider.as_ref() != Some(&provider_id) {
            self.credential_input.clear();
            self.model_picker = None;
        }
        self.selected_provider = Some(provider_id);
        self.selected_model = None;
        self.refresh_selected();
        true
    }

    /// Selects a model within the selected provider.
    pub fn select_model(&mut self, model: &str) -> bool {
        let Ok(model_id) = ModelId::try_new(model.to_owned()) else {
            return false;
        };
        let Some(provider) = self.selected_provider.clone() else {
            return false;
        };
        if !self.model_ids(&provider).contains(&model_id) {
            return false;
        }
        self.selected_model = Some(model_id);
        true
    }

    /// Returns summaries of configured providers.
    #[must_use]
    pub fn providers(&self) -> Vec<ProviderSummary> {
        self.config()
            .providers
            .iter()
            .map(|(id, provider)| ProviderSummary {
                id: id.clone(),
                display_name: provider.effective_display_name(id).to_owned(),
                api: provider.api,
                response_state: provider.response_state,
            })
            .collect()
    }

    /// Returns the configured model list for a provider (added models and the selected agent model).
    #[must_use]
    pub fn models_for_provider(&self, provider: &str) -> Vec<ModelSummary> {
        let Ok(provider_id) = ProviderId::try_new(provider.to_owned()) else {
            return Vec::new();
        };
        let Some(provider_config) = self.config().providers.get(&provider_id) else {
            return Vec::new();
        };
        let agent_model = if self.config().agent.provider == provider_id {
            Some(self.config().agent.model.clone())
        } else {
            None
        };
        self.model_ids(&provider_id)
            .into_iter()
            .map(|id| ModelSummary {
                has_override: provider_config.models.contains_key(&id),
                discovered: self.discovered_for(&provider_id, &id).is_some(),
                is_agent_model: agent_model.as_ref() == Some(&id),
                id,
            })
            .collect()
    }

    /// Returns the public model refresh status.
    #[must_use]
    pub fn model_refresh_status(&self) -> ModelRefreshStatus {
        match &self.refresh {
            RefreshState::Idle => ModelRefreshStatus::Idle,
            RefreshState::Running {
                provider,
                generation,
                ..
            } => ModelRefreshStatus::Running {
                provider: provider.to_string(),
                generation: *generation,
            },
            RefreshState::Succeeded { provider, count } => ModelRefreshStatus::Succeeded {
                provider: provider.to_string(),
                count: *count,
            },
            RefreshState::Failed { provider, message } => ModelRefreshStatus::Failed {
                provider: provider.to_string(),
                message: message.clone(),
            },
            RefreshState::Cancelled { provider } => ModelRefreshStatus::Cancelled {
                provider: provider.to_string(),
            },
        }
    }

    /// Returns the recomputed compaction thresholds preview for the current configuration.
    #[must_use]
    pub fn compaction_preview(&self) -> CompactionPreview {
        let config = self.config();
        let discovered = self.discovered_for(&config.agent.provider, &config.agent.model);
        CompactionPreview::from_config(config, discovered)
    }

    /// Returns the queued next-request configuration snapshots for `SessionCommand::UpdateSettings`.
    pub fn take_applied_configs(&mut self) -> Vec<ConfigV1> {
        std::mem::take(&mut self.applied_configs)
    }

    /// Returns queued side effects for the application shell.
    pub fn take_actions(&mut self) -> Vec<SettingsAction> {
        std::mem::take(&mut self.actions)
    }

    /// Queues the Open logs action for the resolved log directory.
    pub fn request_open_logs(&mut self) {
        self.actions
            .push(SettingsAction::OpenLogs(self.about.logs_dir.clone()));
    }

    /// Takes a pending explicit model discovery job for the application shell to execute.
    pub fn take_model_refresh_job(&mut self) -> Option<ModelRefreshJob> {
        self.pending_refresh_job.take()
    }

    /// Starts an explicit model refresh and returns its job.
    ///
    /// # Errors
    ///
    /// Returns [`RefreshError`] when the provider is unknown, another refresh is running,
    /// writes are disabled, or the credential cannot be resolved.
    pub fn prepare_model_refresh(
        &mut self,
        provider: &str,
    ) -> Result<ModelRefreshJob, RefreshError> {
        self.start_refresh(provider)?;
        self.pending_refresh_job
            .take()
            .ok_or(RefreshError::AlreadyRunning)
    }

    fn start_refresh(&mut self, provider: &str) -> Result<(), RefreshError> {
        if self.writes_blocked_reason().is_some() {
            return Err(RefreshError::ReadOnly);
        }
        if matches!(self.refresh, RefreshState::Running { .. }) {
            return Err(RefreshError::AlreadyRunning);
        }
        let Ok(provider_id) = ProviderId::try_new(provider.to_owned()) else {
            return Err(RefreshError::UnknownProvider(provider.to_owned()));
        };
        let Some(provider_config) = self.config().providers.get(&provider_id).cloned() else {
            return Err(RefreshError::UnknownProvider(provider.to_owned()));
        };
        let resolved = match self
            .credentials
            .resolve_with_source(&provider_config.credential)
        {
            Ok(resolved) => resolved,
            Err(error) => {
                let message = error.to_string();
                self.refresh = RefreshState::Failed {
                    provider: provider_id,
                    message: message.clone(),
                };
                return Err(RefreshError::CredentialUnavailable(message));
            }
        };
        self.next_refresh_generation = self.next_refresh_generation.saturating_add(1);
        let generation = self.next_refresh_generation;
        let cancel = CancelToken::new();
        self.refresh = RefreshState::Running {
            provider: provider_id.clone(),
            generation,
            cancel: cancel.clone(),
        };
        self.pending_refresh_job = Some(ModelRefreshJob {
            generation,
            provider: provider_id.clone(),
            request: ModelDiscoveryRequest {
                provider: provider_id,
                base_url: provider_config.base_url,
                api: provider_config.api,
            },
            credential: resolved.into_secret(),
            cancel,
        });
        Ok(())
    }

    /// Cancels an in-flight model refresh (Stop).
    pub fn cancel_model_refresh(&mut self) -> bool {
        if let RefreshState::Running {
            provider, cancel, ..
        } = &self.refresh
        {
            cancel.cancel();
            let provider = provider.clone();
            self.refresh = RefreshState::Cancelled { provider };
            true
        } else {
            false
        }
    }

    /// Completes a model refresh started with [`Self::prepare_model_refresh`].
    ///
    /// Stale generations and results after cancellation are ignored. Returns `true` when the
    /// result belonged to the active refresh.
    pub fn finish_model_refresh(
        &mut self,
        generation: u64,
        result: Result<Vec<DiscoveredModel>, ProviderError>,
    ) -> bool {
        let (provider, cancelled) = match &self.refresh {
            RefreshState::Running {
                provider,
                generation: current,
                cancel,
            } if *current == generation => (provider.clone(), cancel.is_cancelled()),
            _ => return false,
        };
        if cancelled {
            self.refresh = RefreshState::Cancelled { provider };
            return false;
        }
        match result {
            Ok(models) => {
                let count = models.len();
                self.discovered.insert(provider.clone(), models);
                self.refresh = RefreshState::Succeeded { provider, count };
                self.refresh_selected();
            }
            Err(error) => {
                if error.kind == ProviderErrorKind::Cancelled {
                    self.refresh = RefreshState::Cancelled { provider };
                } else {
                    self.refresh = RefreshState::Failed {
                        provider,
                        message: error.to_string(),
                    };
                }
            }
        }
        true
    }

    /// Sets the write-only credential input draft (never rendered back from storage).
    pub fn set_credential_input(&mut self, value: &str) {
        self.credential_input = value.to_owned();
    }

    /// Returns whether the write-only credential input draft is empty.
    #[must_use]
    pub fn credential_input_is_empty(&self) -> bool {
        self.credential_input.is_empty()
    }

    /// Returns the credential display state for a provider.
    #[must_use]
    pub fn credential_display(&self, provider: &str) -> Option<CredentialDisplay> {
        let provider_id = ProviderId::try_new(provider.to_owned()).ok()?;
        self.config()
            .providers
            .get(&provider_id)
            .map(|_| self.credential_display_for(&provider_id))
    }

    fn credential_display_for(&self, provider_id: &ProviderId) -> CredentialDisplay {
        let Some(provider) = self.config().providers.get(provider_id) else {
            return CredentialDisplay {
                reference: String::new(),
                configured: false,
                source: None,
                masked: "not configured".to_owned(),
                fallback_path: None,
                warnings: Vec::new(),
                preview_error: None,
                stale_cleanup: None,
                save_destination: None,
            };
        };
        let reference = provider.credential.to_string();
        let save = self.credential_save_status.get(provider_id);
        match self.credential_previews.get(provider_id) {
            Some(Ok(preview)) => CredentialDisplay {
                reference,
                configured: preview.configured,
                source: preview.source,
                masked: masked_preview(preview),
                fallback_path: preview.fallback_path.clone(),
                warnings: preview.warnings.clone(),
                preview_error: None,
                stale_cleanup: save.and_then(|status| status.fallback_cleanup.clone()),
                save_destination: save.map(|status| status.destination),
            },
            Some(Err(error)) => CredentialDisplay {
                reference,
                configured: false,
                source: None,
                masked: "unavailable".to_owned(),
                fallback_path: None,
                warnings: Vec::new(),
                preview_error: Some(error.clone()),
                stale_cleanup: save.and_then(|status| status.fallback_cleanup.clone()),
                save_destination: save.map(|status| status.destination),
            },
            None => CredentialDisplay {
                reference,
                configured: false,
                source: None,
                masked: "not checked".to_owned(),
                fallback_path: None,
                warnings: Vec::new(),
                preview_error: None,
                stale_cleanup: save.and_then(|status| status.fallback_cleanup.clone()),
                save_destination: save.map(|status| status.destination),
            },
        }
    }

    fn refresh_credential_preview(&mut self, provider_id: &ProviderId) {
        let Some(credential) = self
            .config()
            .providers
            .get(provider_id)
            .map(|provider| provider.credential.clone())
        else {
            self.credential_previews.remove(provider_id);
            return;
        };
        let preview = self
            .credentials
            .preview(&credential)
            .map_err(|error| error.to_string());
        self.credential_previews
            .insert(provider_id.clone(), preview);
    }

    fn refresh_all_credential_previews(&mut self) {
        self.credential_previews.clear();
        let ids: Vec<ProviderId> = self.config().providers.keys().cloned().collect();
        for id in ids {
            self.refresh_credential_preview(&id);
        }
    }

    fn load_discovered_cache(&mut self) {
        self.discovered.clear();
        if !self.about.models_cache_file.is_file() {
            return;
        }
        let discovery = ModelDiscovery::new(self.about.cache_dir.clone());
        let requests: Vec<(ProviderId, ModelDiscoveryRequest)> = self
            .config()
            .providers
            .iter()
            .map(|(id, provider)| {
                (
                    id.clone(),
                    ModelDiscoveryRequest {
                        provider: id.clone(),
                        base_url: provider.base_url.clone(),
                        api: provider.api,
                    },
                )
            })
            .collect();
        for (id, request) in requests {
            if let Some(models) = discovery.cached(&request) {
                self.discovered.insert(id, models);
            }
        }
    }

    fn refresh_discovered_for_provider(&mut self, provider_id: &ProviderId) {
        self.discovered.remove(provider_id);
        let Some(provider) = self.config().providers.get(provider_id) else {
            return;
        };
        if !self.about.models_cache_file.is_file() {
            return;
        }
        let discovery = ModelDiscovery::new(self.about.cache_dir.clone());
        let request = ModelDiscoveryRequest {
            provider: provider_id.clone(),
            base_url: provider.base_url.clone(),
            api: provider.api,
        };
        if let Some(models) = discovery.cached(&request) {
            self.discovered.insert(provider_id.clone(), models);
        }
    }

    /// Reloads detected `response_state = "autodetect"` results from the rebuildable cache.
    ///
    /// The read is skipped while the cache file is unchanged, so the settings panel can refresh
    /// the note on every frame without re-parsing JSON.
    pub fn refresh_detected_response_states(&mut self) {
        let path = self.about.response_state_cache_file.clone();
        let modified = fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .ok();
        if modified == self.detected_cache_modified {
            return;
        }
        self.detected_cache_modified = modified;
        self.detected_response_states.clear();
        if !path.is_file() {
            return;
        }
        let providers: Vec<(ProviderId, BaseUrl, ApiProtocol)> = self
            .config()
            .providers
            .iter()
            .map(|(id, provider)| (id.clone(), provider.base_url.clone(), provider.api))
            .collect();
        for (id, base_url, api) in providers {
            if let Some(resolved) = cached_resolved_response_state(&path, &id, &base_url, api) {
                self.detected_response_states.insert(id, resolved);
            }
        }
    }

    fn load_response_state_cache(&mut self) {
        self.detected_cache_modified = Some(std::time::SystemTime::UNIX_EPOCH);
        self.refresh_detected_response_states();
    }

    fn refresh_selected(&mut self) {
        let config = self.config().clone();
        let provider_ids: Vec<ProviderId> = config.providers.keys().cloned().collect();
        let provider_valid = self
            .selected_provider
            .as_ref()
            .is_some_and(|provider| provider_ids.contains(provider));
        if !provider_valid {
            self.selected_provider = if provider_ids.contains(&config.agent.provider) {
                Some(config.agent.provider.clone())
            } else {
                provider_ids.first().cloned()
            };
        }
        let Some(provider) = self.selected_provider.clone() else {
            self.selected_model = None;
            return;
        };
        let models = self.model_ids(&provider);
        let model_valid = self
            .selected_model
            .as_ref()
            .is_some_and(|model| models.contains(model));
        if !model_valid {
            let agent_model =
                if provider == config.agent.provider && models.contains(&config.agent.model) {
                    Some(config.agent.model.clone())
                } else {
                    None
                };
            self.selected_model = agent_model.or_else(|| models.first().cloned());
        }
    }

    fn model_ids(&self, provider_id: &ProviderId) -> Vec<ModelId> {
        let config = self.config();
        let mut ids = BTreeSet::new();
        if let Some(provider) = config.providers.get(provider_id) {
            ids.extend(provider.models.keys().cloned());
        }
        if config.agent.provider == *provider_id {
            ids.insert(config.agent.model.clone());
        }
        ids.into_iter().collect()
    }

    fn discovered_for(
        &self,
        provider_id: &ProviderId,
        model_id: &ModelId,
    ) -> Option<&DiscoveredModel> {
        let models = self.discovered.get(provider_id)?;
        models.iter().find(|model| model.id == *model_id)
    }

    fn discovered_for_segments(&self, segments: &[String]) -> Option<&DiscoveredModel> {
        if segments.len() >= 4 && segments[0] == "providers" && segments[2] == "models" {
            let provider = ProviderId::try_new(segments[1].clone()).ok()?;
            let model = ModelId::try_new(segments[3].clone()).ok()?;
            self.discovered_for(&provider, &model)
        } else {
            None
        }
    }

    fn provenance(&self, segments: &[String]) -> Provenance {
        let refs: Vec<&str> = segments.iter().map(String::as_str).collect();
        self.loaded
            .as_ref()
            .map_or(Provenance::Default, |loaded| loaded.provenance(&refs))
    }

    fn writes_blocked_reason(&self) -> Option<String> {
        if self.read_only {
            return Some("configuration is read-only (newer or unsupported version)".to_owned());
        }
        if let Some(error) = &self.load_error {
            return Some(format!("configuration could not be loaded: {error}"));
        }
        None
    }

    fn reject_at(&mut self, path: &str, message: &str) -> CommitOutcome {
        self.field_errors
            .insert(path.to_owned(), message.to_owned());
        CommitOutcome::Rejected(message.to_owned())
    }

    /// Applies one schema setting value, validating before writing.
    pub fn set_field(&mut self, segments: &[&str], input: SettingInput) -> CommitOutcome {
        let path = segments.join(".");
        if let Some(reason) = self.writes_blocked_reason() {
            return CommitOutcome::Rejected(reason);
        }
        let Some(spec) = spec_for_segments(segments) else {
            return self.reject_at(&path, &format!("unknown setting `{path}`"));
        };
        if !spec.user_editable {
            return self.reject_at(&path, "setting is not user editable");
        }
        self.field_errors.remove(&path);
        let mut proposed = self.config().clone();
        let owned_segments: Vec<String> = segments
            .iter()
            .map(|segment| (*segment).to_owned())
            .collect();
        let discovered = self.discovered_for_segments(&owned_segments).cloned();
        let mut edits = Vec::new();
        let mut refresh = ProviderRefresh::None;
        if let Err(message) = apply_input(
            &mut proposed,
            spec,
            &owned_segments,
            input,
            &mut edits,
            &mut refresh,
            discovered.as_ref(),
        ) {
            return self.reject_at(&path, &message);
        }
        if let Err(error) = proposed.validate() {
            let message = self.record_config_error(&path, &error);
            return CommitOutcome::Rejected(message);
        }
        if spec.value_type == SettingType::Threshold {
            let discovered_agent =
                self.discovered_for(&proposed.agent.provider, &proposed.agent.model);
            let capabilities = proposed
                .resolve_agent_capabilities(discovered_agent)
                .unwrap_or_else(|_| ModelCapabilities::conservative_fallback());
            if let Ok(thresholds) = proposed.compaction.thresholds()
                && let Err(error) =
                    thresholds.validate_for_window(capabilities.context_window.value)
            {
                return self.reject_at(&path, &error.to_string());
            }
        }
        if spec.path == "agent.reasoning" && proposed.agent.reasoning.is_some() {
            let discovered = self
                .discovered_for(&proposed.agent.provider, &proposed.agent.model)
                .cloned();
            if let Err(error) = proposed.resolve_agent_capabilities(discovered.as_ref()) {
                let message = self.record_config_error(&path, &error);
                return CommitOutcome::Rejected(message);
            }
        }
        let reasons = mid_session_reasons(self.config(), &proposed);
        if self.mid_session && !reasons.is_empty() {
            self.pending = Some(PendingConfirmation {
                edits,
                target_path: path,
                refresh,
                reasons: reasons.clone(),
                kind: ConfirmationKind::MidSessionSwitch,
                message: mid_session_message(&reasons),
            });
            return CommitOutcome::Pending(ConfirmationKind::MidSessionSwitch);
        }
        if requires_danger_confirmation(self.config(), &proposed) {
            self.pending = Some(PendingConfirmation {
                edits,
                target_path: path,
                refresh,
                reasons: Vec::new(),
                kind: ConfirmationKind::DangerFullAccess,
                message: danger_message().to_owned(),
            });
            return CommitOutcome::Pending(ConfirmationKind::DangerFullAccess);
        }
        self.commit_edits(&path, &edits, refresh)
    }

    /// Parses a text control value according to the setting's schema type and applies it.
    pub fn set_text_field(&mut self, segments: &[&str], raw: &str) -> CommitOutcome {
        let path = segments.join(".");
        if let Some(reason) = self.writes_blocked_reason() {
            return CommitOutcome::Rejected(reason);
        }
        let Some(spec) = spec_for_segments(segments) else {
            return self.reject_at(&path, &format!("unknown setting `{path}`"));
        };
        let input = match spec.value_type {
            SettingType::Boolean => match parse_bool(raw.trim()) {
                Some(value) => SettingInput::Bool(value),
                None => return self.reject_at(&path, "must be true or false"),
            },
            SettingType::Integer => match raw.trim().parse::<u64>() {
                Ok(value) => SettingInput::Integer(value),
                Err(_) => return self.reject_at(&path, "must be a non-negative whole number"),
            },
            SettingType::Float | SettingType::Ratio => match raw.trim().parse::<f64>() {
                Ok(value) if value.is_finite() => SettingInput::Float(value),
                _ => return self.reject_at(&path, "must be a finite number"),
            },
            SettingType::StringList => SettingInput::List(
                raw.split(',')
                    .map(str::trim)
                    .filter(|item| !item.is_empty())
                    .map(str::to_owned)
                    .collect(),
            ),
            _ => SettingInput::Text(raw.to_owned()),
        };
        self.set_field(segments, input)
    }

    /// Resets a setting to its default by removing the user override.
    pub fn reset_field(&mut self, segments: &[&str]) -> CommitOutcome {
        let path = segments.join(".");
        if let Some(reason) = self.writes_blocked_reason() {
            return CommitOutcome::Rejected(reason);
        }
        let Some(spec) = spec_for_segments(segments) else {
            return self.reject_at(&path, &format!("unknown setting `{path}`"));
        };
        if !spec.user_editable {
            return self.reject_at(&path, "setting is not user editable");
        }
        if matches!(spec.default, SettingDefault::Required) {
            return self.reject_at(&path, "required setting has no default to reset to");
        }
        let owned_segments: Vec<String> = segments
            .iter()
            .map(|segment| (*segment).to_owned())
            .collect();
        if self.provenance(&owned_segments) != Provenance::User {
            return CommitOutcome::Unchanged;
        }
        self.field_errors.remove(&path);
        let mut proposed = self.config().clone();
        let mut edits = Vec::new();
        let mut refresh = ProviderRefresh::None;
        if let Err(message) = apply_reset(
            &mut proposed,
            spec,
            &owned_segments,
            &mut edits,
            &mut refresh,
        ) {
            return self.reject_at(&path, &message);
        }
        if let Err(error) = proposed.validate() {
            let message = self.record_config_error(&path, &error);
            return CommitOutcome::Rejected(message);
        }
        if spec.value_type == SettingType::Threshold {
            let discovered_agent =
                self.discovered_for(&proposed.agent.provider, &proposed.agent.model);
            let capabilities = proposed
                .resolve_agent_capabilities(discovered_agent)
                .unwrap_or_else(|_| ModelCapabilities::conservative_fallback());
            if let Ok(thresholds) = proposed.compaction.thresholds()
                && let Err(error) =
                    thresholds.validate_for_window(capabilities.context_window.value)
            {
                return self.reject_at(&path, &error.to_string());
            }
        }
        let reasons = mid_session_reasons(self.config(), &proposed);
        if self.mid_session && !reasons.is_empty() {
            self.pending = Some(PendingConfirmation {
                edits,
                target_path: path,
                refresh,
                reasons: reasons.clone(),
                kind: ConfirmationKind::MidSessionSwitch,
                message: mid_session_message(&reasons),
            });
            return CommitOutcome::Pending(ConfirmationKind::MidSessionSwitch);
        }
        self.commit_edits(&path, &edits, refresh)
    }

    /// Adds a provider from a draft after validation.
    pub fn add_provider(&mut self, draft: &NewProviderDraft) -> CommitOutcome {
        let id_raw = draft.id.trim();
        let target = format!("providers.{id_raw}");
        if let Some(reason) = self.writes_blocked_reason() {
            return CommitOutcome::Rejected(reason);
        }
        if id_raw.is_empty() {
            return self.reject_at(&target, "provider id must not be empty");
        }
        let Ok(provider_id) = ProviderId::try_new(id_raw.to_owned()) else {
            return self.reject_at(&target, "provider id must not be empty");
        };
        let mut proposed = self.config().clone();
        if proposed.providers.contains_key(&provider_id) {
            return self.reject_at(&target, &format!("provider `{id_raw}` already exists"));
        }
        let base_url = match BaseUrl::parse(draft.base_url.trim()) {
            Ok(url) => url,
            Err(error) => return self.reject_at(&target, &error.to_string()),
        };
        let Some(api) = parse_api(draft.api.trim()) else {
            return self.reject_at(&target, "api must be responses or chat_completions");
        };
        let Some(response_state) = parse_response_state(draft.response_state.trim()) else {
            return self.reject_at(
                &target,
                "response_state must be autodetect, stateless or stateful",
            );
        };
        if response_state.is_responses_only() && api != ApiProtocol::Responses {
            return self.reject_at(
                &target,
                "stateful is accepted only when api = \"responses\"; Chat Completions is always stateless",
            );
        }
        let credential = if !draft.credential.trim().is_empty() {
            match CredentialRef::parse(draft.credential.trim()) {
                Ok(credential) => credential,
                Err(error) => return self.reject_at(&target, &error.to_string()),
            }
        } else if draft.use_env_var {
            CredentialRef::EnvVar(derive_provider_env_var(id_raw))
        } else {
            CredentialRef::KeychainOrFallback(derive_provider_credential_name(id_raw))
        };
        let initial_api_key = if !draft.use_env_var && !draft.api_key.is_empty() {
            Some(draft.api_key.clone())
        } else {
            None
        };
        let provider = ProviderConfig {
            display_name: draft.display_name.trim().to_owned(),
            base_url,
            api,
            response_state,
            credential: credential.clone(),
            timeout_ms: schema::DEFAULT_PROVIDER_TIMEOUT_MS,
            max_retries: schema::DEFAULT_MAX_RETRIES,
            prompt_cache_key: false,
            models: BTreeMap::new(),
        };
        proposed
            .providers
            .insert(provider_id.clone(), provider.clone());
        if let Err(error) = proposed.validate() {
            let message = self.record_config_error(&target, &error);
            return CommitOutcome::Rejected(message);
        }
        let edits = vec![DocEdit::SetTable {
            segments: vec!["providers".to_owned(), id_raw.to_owned()],
            table: provider_table(&provider),
        }];
        let reasons = mid_session_reasons(self.config(), &proposed);
        if self.mid_session && !reasons.is_empty() {
            self.pending = Some(PendingConfirmation {
                edits,
                target_path: target,
                refresh: ProviderRefresh::Full(provider_id),
                reasons: reasons.clone(),
                kind: ConfirmationKind::MidSessionSwitch,
                message: mid_session_message(&reasons),
            });
            return CommitOutcome::Pending(ConfirmationKind::MidSessionSwitch);
        }
        let outcome =
            self.commit_edits(&target, &edits, ProviderRefresh::Full(provider_id.clone()));
        if outcome == CommitOutcome::Applied {
            if let (Some(secret_text), CredentialRef::KeychainOrFallback(name)) =
                (initial_api_key, credential)
            {
                let secret = SecretString::from(secret_text);
                match self.credentials.save(&name, &secret) {
                    Ok(save_outcome) => {
                        self.credential_save_status.insert(
                            provider_id.clone(),
                            CredentialSaveStatus {
                                destination: save_outcome.destination,
                                fallback_cleanup: save_outcome.fallback_cleanup,
                            },
                        );
                    }
                    Err(error) => {
                        self.field_errors
                            .insert(format!("providers.{id_raw}.credential"), error.to_string());
                    }
                }
                self.refresh_credential_preview(&provider_id);
            }
            self.selected_provider = Some(provider_id);
            self.selected_model = None;
            self.credential_input.clear();
            self.new_provider = NewProviderDraft::default();
            self.add_provider_open = false;
            self.refresh_selected();
        }
        outcome
    }

    /// Deletes a configured provider.
    pub fn delete_provider(&mut self, provider: &str) -> CommitOutcome {
        let target = format!("providers.{provider}");
        if let Some(reason) = self.writes_blocked_reason() {
            return CommitOutcome::Rejected(reason);
        }
        let Ok(provider_id) = ProviderId::try_new(provider.to_owned()) else {
            return self.reject_at(&target, "provider id must not be empty");
        };
        if !self.config().providers.contains_key(&provider_id) {
            return self.reject_at(&target, &format!("provider `{provider}` is not configured"));
        }
        let mut proposed = self.config().clone();
        proposed.providers.remove(&provider_id);
        if let Err(error) = proposed.validate() {
            let message = self.record_config_error(&target, &error);
            return CommitOutcome::Rejected(message);
        }
        let edits = vec![DocEdit::Remove {
            segments: vec!["providers".to_owned(), provider.to_owned()],
        }];
        let reasons = mid_session_reasons(self.config(), &proposed);
        if self.mid_session && !reasons.is_empty() {
            self.pending = Some(PendingConfirmation {
                edits,
                target_path: target,
                refresh: ProviderRefresh::Removed(provider_id),
                reasons: reasons.clone(),
                kind: ConfirmationKind::MidSessionSwitch,
                message: mid_session_message(&reasons),
            });
            return CommitOutcome::Pending(ConfirmationKind::MidSessionSwitch);
        }
        let outcome = self.commit_edits(
            &target,
            &edits,
            ProviderRefresh::Removed(provider_id.clone()),
        );
        if outcome == CommitOutcome::Applied
            && self.selected_provider.as_ref() == Some(&provider_id)
        {
            self.selected_provider = None;
            self.selected_model = None;
            self.model_picker = None;
            self.refresh_selected();
        }
        outcome
    }

    /// Adds a model override entry under a provider.
    pub fn add_model(&mut self, provider: &str, model: &str) -> CommitOutcome {
        let target = format!("providers.{provider}.models.{model}");
        if let Some(reason) = self.writes_blocked_reason() {
            return CommitOutcome::Rejected(reason);
        }
        let Ok(provider_id) = ProviderId::try_new(provider.to_owned()) else {
            return self.reject_at(&target, "provider id must not be empty");
        };
        let model_raw = model.trim();
        if model_raw.is_empty() {
            return self.reject_at(&target, "model id must not be empty");
        }
        let Ok(model_id) = ModelId::try_new(model_raw.to_owned()) else {
            return self.reject_at(&target, "model id must not be empty");
        };
        let mut proposed = self.config().clone();
        let Some(provider_config) = proposed.providers.get_mut(&provider_id) else {
            return self.reject_at(&target, &format!("provider `{provider}` is not configured"));
        };
        if provider_config.models.contains_key(&model_id) {
            return self.reject_at(
                &target,
                &format!("model `{model_raw}` already has overrides"),
            );
        }
        provider_config
            .models
            .insert(model_id.clone(), ModelConfig::default());
        if let Err(error) = proposed.validate() {
            let message = self.record_config_error(&target, &error);
            return CommitOutcome::Rejected(message);
        }
        let edits = vec![DocEdit::SetTable {
            segments: vec![
                "providers".to_owned(),
                provider.to_owned(),
                "models".to_owned(),
                model_raw.to_owned(),
            ],
            table: Table::new(),
        }];
        let outcome = self.commit_edits(&target, &edits, ProviderRefresh::None);
        if outcome == CommitOutcome::Applied {
            self.selected_provider = Some(provider_id);
            self.selected_model = Some(model_id);
            self.new_model.clear();
        }
        outcome
    }

    /// Adds one or more models as configured model entries under a provider.
    ///
    /// Entries are created empty so discovered metadata keeps provenance `discovered` until the
    /// user overrides a field. Existing entries are left untouched.
    pub fn add_models(&mut self, provider: &str, models: &[ModelId]) -> CommitOutcome {
        let target = format!("providers.{provider}.models");
        if let Some(reason) = self.writes_blocked_reason() {
            return CommitOutcome::Rejected(reason);
        }
        let Ok(provider_id) = ProviderId::try_new(provider.to_owned()) else {
            return self.reject_at(&target, "provider id must not be empty");
        };
        let mut proposed = self.config().clone();
        let Some(provider_config) = proposed.providers.get_mut(&provider_id) else {
            return self.reject_at(&target, &format!("provider `{provider}` is not configured"));
        };
        let mut new_models = Vec::new();
        for model_id in models {
            if provider_config.models.contains_key(model_id) {
                continue;
            }
            provider_config
                .models
                .insert(model_id.clone(), ModelConfig::default());
            new_models.push(model_id.clone());
        }
        if new_models.is_empty() {
            return CommitOutcome::Unchanged;
        }
        if let Err(error) = proposed.validate() {
            let message = self.record_config_error(&target, &error);
            return CommitOutcome::Rejected(message);
        }
        let edits: Vec<DocEdit> = new_models
            .iter()
            .map(|model_id| DocEdit::SetTable {
                segments: vec![
                    "providers".to_owned(),
                    provider.to_owned(),
                    "models".to_owned(),
                    model_id.to_string(),
                ],
                table: Table::new(),
            })
            .collect();
        let outcome = self.commit_edits(&target, &edits, ProviderRefresh::None);
        if outcome == CommitOutcome::Applied {
            self.selected_provider = Some(provider_id);
            self.selected_model = new_models.first().cloned();
            self.model_picker = None;
        }
        outcome
    }

    /// Returns whether the searchable model-picker dialog is open.
    #[must_use]
    pub fn model_picker_open(&self) -> bool {
        self.model_picker.is_some()
    }

    /// Opens the searchable model-picker dialog for a provider (Refresh models).
    pub fn open_model_picker(&mut self, provider: &str) {
        let Ok(provider_id) = ProviderId::try_new(provider.to_owned()) else {
            return;
        };
        if !self.config().providers.contains_key(&provider_id) {
            return;
        }
        self.model_picker = Some(ModelPicker {
            provider: provider_id,
            query: String::new(),
            selected: BTreeSet::new(),
        });
    }

    /// Closes the model-picker dialog without adding models.
    pub fn close_model_picker(&mut self) {
        self.model_picker = None;
    }

    /// Returns the provider of the open model picker, if any.
    #[must_use]
    pub fn model_picker_provider(&self) -> Option<&ProviderId> {
        self.model_picker.as_ref().map(|picker| &picker.provider)
    }

    /// Returns the current model-picker search query.
    #[must_use]
    pub fn model_picker_query(&self) -> &str {
        self.model_picker
            .as_ref()
            .map_or("", |picker| picker.query.as_str())
    }

    /// Sets the model-picker search query.
    pub fn set_model_picker_query(&mut self, query: &str) {
        if let Some(picker) = self.model_picker.as_mut() {
            picker.query = query.to_owned();
        }
    }

    /// Returns discovered models shown in the picker, filtered by the search query.
    #[must_use]
    pub fn model_picker_entries(&self) -> Vec<ModelPickerEntry> {
        let Some(picker) = self.model_picker.as_ref() else {
            return Vec::new();
        };
        let needle = picker.query.trim().to_lowercase();
        let provider_models = self
            .config()
            .providers
            .get(&picker.provider)
            .map(|provider| &provider.models);
        let mut entries: Vec<ModelPickerEntry> = self
            .discovered
            .get(&picker.provider)
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter(|model| needle.is_empty() || model.id.as_ref().to_lowercase().contains(&needle))
            .map(|model| ModelPickerEntry {
                id: model.id.clone(),
                added: provider_models.is_some_and(|models| models.contains_key(&model.id)),
                selected: picker.selected.contains(&model.id),
                context_window: model.context_window.map(NonZeroU64::get),
                max_output_tokens: model.max_output_tokens.map(NonZeroU64::get),
                image_input: model.image_input,
                reasoning: model.reasoning.as_ref().is_some_and(|reasoning| {
                    matches!(reasoning, ReasoningCapability::Supported { .. })
                }),
            })
            .collect();
        entries.sort_by(|left, right| left.id.as_ref().cmp(right.id.as_ref()));
        entries
    }

    /// Returns the number of models checked in the open picker.
    #[must_use]
    pub fn model_picker_selection_count(&self) -> usize {
        self.model_picker
            .as_ref()
            .map_or(0, |picker| picker.selected.len())
    }

    /// Toggles one model's selection in the open picker.
    pub fn toggle_model_picker_selection(&mut self, model: &str) -> bool {
        let Ok(model_id) = ModelId::try_new(model.to_owned()) else {
            return false;
        };
        let Some(picker) = self.model_picker.as_mut() else {
            return false;
        };
        if !picker.selected.remove(&model_id) {
            picker.selected.insert(model_id);
        }
        true
    }

    /// Adds the checked models as configured entries and closes the picker.
    pub fn confirm_model_picker(&mut self) -> CommitOutcome {
        let Some(picker) = self.model_picker.clone() else {
            return CommitOutcome::Unchanged;
        };
        let models: Vec<ModelId> = picker.selected.iter().cloned().collect();
        if models.is_empty() {
            return CommitOutcome::Unchanged;
        }
        let outcome = self.add_models(picker.provider.as_ref(), &models);
        if outcome == CommitOutcome::Applied {
            self.model_picker = None;
        }
        outcome
    }

    /// Removes a model override entry from a provider.
    pub fn remove_model(&mut self, provider: &str, model: &str) -> CommitOutcome {
        let target = format!("providers.{provider}.models.{model}");
        if let Some(reason) = self.writes_blocked_reason() {
            return CommitOutcome::Rejected(reason);
        }
        let Ok(provider_id) = ProviderId::try_new(provider.to_owned()) else {
            return self.reject_at(&target, "provider id must not be empty");
        };
        let Ok(model_id) = ModelId::try_new(model.to_owned()) else {
            return self.reject_at(&target, "model id must not be empty");
        };
        let mut proposed = self.config().clone();
        let Some(provider_config) = proposed.providers.get_mut(&provider_id) else {
            return self.reject_at(&target, &format!("provider `{provider}` is not configured"));
        };
        if provider_config.models.remove(&model_id).is_none() {
            return self.reject_at(&target, "model has no user override to remove");
        }
        if let Err(error) = proposed.validate() {
            let message = self.record_config_error(&target, &error);
            return CommitOutcome::Rejected(message);
        }
        let edits = vec![DocEdit::Remove {
            segments: vec![
                "providers".to_owned(),
                provider.to_owned(),
                "models".to_owned(),
                model.to_owned(),
            ],
        }];
        let outcome = self.commit_edits(&target, &edits, ProviderRefresh::None);
        if outcome == CommitOutcome::Applied {
            self.refresh_selected();
        }
        outcome
    }

    /// Saves the write-only credential input into the host credential store.
    pub fn save_credential(&mut self, provider: &str) -> CommitOutcome {
        let target = format!("providers.{provider}.credential");
        if let Some(reason) = self.writes_blocked_reason() {
            return CommitOutcome::Rejected(reason);
        }
        let Ok(provider_id) = ProviderId::try_new(provider.to_owned()) else {
            return self.reject_at(&target, "provider id must not be empty");
        };
        let Some(credential) = self
            .config()
            .providers
            .get(&provider_id)
            .map(|provider_config| provider_config.credential.clone())
        else {
            return self.reject_at(&target, &format!("provider `{provider}` is not configured"));
        };
        let CredentialRef::KeychainOrFallback(name) = credential else {
            self.credential_input.clear();
            return self.reject_at(
                &target,
                "credential is an explicit env:<VAR> reference; change the reference to credential:<name> to store a key",
            );
        };
        let secret_text = std::mem::take(&mut self.credential_input);
        if secret_text.is_empty() {
            return self.reject_at(&target, "credential value must not be empty");
        }
        let secret = SecretString::from(secret_text);
        match self.credentials.save(&name, &secret) {
            Ok(outcome) => {
                self.field_errors.remove(&target);
                self.credential_save_status.insert(
                    provider_id.clone(),
                    CredentialSaveStatus {
                        destination: outcome.destination,
                        fallback_cleanup: outcome.fallback_cleanup,
                    },
                );
                self.refresh_credential_preview(&provider_id);
                CommitOutcome::Applied
            }
            Err(error) => {
                let message = error.to_string();
                self.field_errors.insert(target, message.clone());
                CommitOutcome::Rejected(message)
            }
        }
    }

    /// Clears Harutal-owned stored credentials for the provider's `credential:<name>` reference.
    pub fn clear_credential(&mut self, provider: &str) -> CommitOutcome {
        let target = format!("providers.{provider}.credential");
        if let Some(reason) = self.writes_blocked_reason() {
            return CommitOutcome::Rejected(reason);
        }
        let Ok(provider_id) = ProviderId::try_new(provider.to_owned()) else {
            return self.reject_at(&target, "provider id must not be empty");
        };
        let Some(credential) = self
            .config()
            .providers
            .get(&provider_id)
            .map(|provider_config| provider_config.credential.clone())
        else {
            return self.reject_at(&target, &format!("provider `{provider}` is not configured"));
        };
        let CredentialRef::KeychainOrFallback(name) = credential else {
            return self.reject_at(
                &target,
                "env:<VAR> references are cleared by changing the credential reference",
            );
        };
        match self.credentials.delete(&name) {
            Ok(()) => {
                self.field_errors.remove(&target);
                self.credential_save_status.remove(&provider_id);
                self.refresh_credential_preview(&provider_id);
                CommitOutcome::Applied
            }
            Err(error) => {
                let message = error.to_string();
                self.field_errors.insert(target, message.clone());
                CommitOutcome::Rejected(message)
            }
        }
    }

    /// Confirms the pending confirmation dialog and applies the change.
    pub fn confirm_pending(&mut self) -> CommitOutcome {
        let Some(pending) = self.pending.take() else {
            return CommitOutcome::Unchanged;
        };
        self.commit_edits(&pending.target_path, &pending.edits, pending.refresh)
    }

    /// Cancels the pending confirmation dialog without changing the configuration.
    pub fn cancel_pending(&mut self) {
        if let Some(pending) = self.pending.take() {
            self.drafts.remove(&pending.target_path);
            self.dirty_drafts.remove(&pending.target_path);
        }
    }

    fn commit_edits(
        &mut self,
        target_path: &str,
        edits: &[DocEdit],
        refresh: ProviderRefresh,
    ) -> CommitOutcome {
        match apply_doc_edits(&self.store, edits) {
            Ok(loaded) => {
                self.diagnostics = loaded.diagnostics().to_vec();
                self.loaded = Some(loaded);
                self.load_error = None;
                self.read_only = false;
                self.field_errors.remove(target_path);
                self.drafts.remove(target_path);
                self.dirty_drafts.remove(target_path);
                self.refresh_selected();
                self.apply_provider_refresh(refresh);
                if let Some(config) = self.loaded.as_ref().map(|loaded| loaded.config().clone()) {
                    self.applied_configs.push(config);
                }
                CommitOutcome::Applied
            }
            Err(error) => {
                let message = self.record_config_error(target_path, &error);
                CommitOutcome::Rejected(message)
            }
        }
    }

    fn apply_provider_refresh(&mut self, refresh: ProviderRefresh) {
        match refresh {
            ProviderRefresh::None => {}
            ProviderRefresh::Credential(provider) => self.refresh_credential_preview(&provider),
            ProviderRefresh::Origin(provider) => self.refresh_discovered_for_provider(&provider),
            ProviderRefresh::Full(provider) => {
                self.refresh_credential_preview(&provider);
                self.refresh_discovered_for_provider(&provider);
            }
            ProviderRefresh::Removed(provider) => {
                self.credential_previews.remove(&provider);
                self.credential_save_status.remove(&provider);
                self.discovered.remove(&provider);
            }
        }
    }

    fn record_config_error(&mut self, edited_path: &str, error: &ConfigError) -> String {
        if let ConfigError::Validation { issues } = error {
            let mut matched = false;
            for issue in issues {
                let issue_path = if issue.path.is_empty() {
                    edited_path.to_owned()
                } else {
                    issue.path.clone()
                };
                if paths_related(&issue_path, edited_path) {
                    matched = true;
                }
                self.field_errors.insert(issue_path, issue.message.clone());
            }
            let first = issues
                .first()
                .map_or_else(|| error.to_string(), |issue| issue.message.clone());
            if !matched
                || issues
                    .first()
                    .is_some_and(|issue| issue.path != edited_path)
            {
                self.field_errors
                    .insert(edited_path.to_owned(), first.clone());
            }
            first
        } else {
            let message = error.to_string();
            self.field_errors
                .insert(edited_path.to_owned(), message.clone());
            message
        }
    }

    /// Returns all schema rows for a static tab (`Agent`, `Permissions`, `Compaction`, `Limits`, `DataAbout`).
    #[must_use]
    pub fn static_rows(&self, tab: SettingsTab) -> Vec<SettingRow> {
        let mut rows = Vec::new();
        for spec in schema::setting_specs() {
            if matches!(
                spec.section,
                SettingSection::Provider | SettingSection::Model | SettingSection::ModelReasoning
            ) {
                continue;
            }
            if SettingsTab::for_section(spec.section) == tab {
                rows.push(self.static_row(spec));
            }
        }
        rows
    }

    /// Returns the Provider-section rows for one provider.
    #[must_use]
    pub fn provider_rows(&self, provider: &str) -> Vec<SettingRow> {
        let Ok(provider_id) = ProviderId::try_new(provider.to_owned()) else {
            return Vec::new();
        };
        let config = self.config();
        let Some(provider_config) = config.providers.get(&provider_id) else {
            return Vec::new();
        };
        let mut rows = Vec::new();
        for spec in schema::setting_specs() {
            if spec.section != SettingSection::Provider {
                continue;
            }
            let segments = vec![
                "providers".to_owned(),
                provider.to_owned(),
                spec.key.to_owned(),
            ];
            let path = segments.join(".");
            let provenance = self.provenance(&segments);
            let (control, effective, enabled, disabled_reason, warning) = match spec.key {
                "display_name" => {
                    let effective = provider_config
                        .effective_display_name(&provider_id)
                        .to_owned();
                    (
                        RowControl::Text {
                            value: effective.clone(),
                            multiline: false,
                        },
                        effective,
                        true,
                        None,
                        None,
                    )
                }
                "base_url" => {
                    let value = provider_config.base_url.as_str().to_owned();
                    (
                        RowControl::Url {
                            value: value.clone(),
                        },
                        value,
                        true,
                        None,
                        None,
                    )
                }
                "api" => {
                    let selected = provider_config.api.to_string();
                    (
                        RowControl::Enum {
                            options: vec!["responses".to_owned(), "chat_completions".to_owned()],
                            selected: selected.clone(),
                        },
                        selected,
                        true,
                        None,
                        None,
                    )
                }
                "response_state" => {
                    if provider_config.api == ApiProtocol::ChatCompletions {
                        (
                            RowControl::Enum {
                                options: vec!["stateless".to_owned()],
                                selected: "stateless".to_owned(),
                            },
                            "stateless".to_owned(),
                            false,
                            Some(
                                "Chat Completions is always stateless; stateful Responses requires api = responses."
                                    .to_owned(),
                            ),
                            None,
                        )
                    } else {
                        let selected = provider_config.response_state.as_str().to_owned();
                        let detected = self.detected_response_states.get(&provider_id);
                        let warning = match provider_config.response_state {
                            ResponseState::Stateful => Some(
                                "Stateful Responses stores provider-side state; provider retention and privacy policies apply. Recommended for media-heavy sessions; use stateless for ZDR-sensitive work."
                                    .to_owned(),
                            ),
                            ResponseState::Autodetect => Some(match detected {
                                Some(resolved) if resolved == "stateful" => "Autodetected: this provider validated stateful chain continuation, so requests use stateful Responses. The detection is cached per provider; choose an explicit mode to override it."
                                    .to_owned(),
                                Some(resolved) => format!(
                                    "Autodetected: this provider rejected stateful chain continuation, so requests use {resolved} Responses. The detection is cached per provider; choose an explicit mode to override it."
                                ),
                                None => "Autodetect starts stateful and falls back to stateless when the provider rejects chain continuation; provider retention and privacy policies apply while the chain is stateful."
                                    .to_owned(),
                            }),
                            ResponseState::Stateless => None,
                        };
                        (
                            RowControl::Enum {
                                options: vec![
                                    "autodetect".to_owned(),
                                    "stateless".to_owned(),
                                    "stateful".to_owned(),
                                ],
                                selected: selected.clone(),
                            },
                            selected,
                            true,
                            None,
                            warning,
                        )
                    }
                }
                "credential" => {
                    let display = self.credential_display_for(&provider_id);
                    let effective = credential_effective(&display);
                    (
                        RowControl::CredentialReference { display },
                        effective,
                        true,
                        None,
                        None,
                    )
                }
                "timeout_ms" => {
                    let value = provider_config.timeout_ms;
                    (
                        RowControl::Integer {
                            value,
                            min: Some(1),
                            max: Some(schema::MAX_TIMEOUT_MS_CEILING),
                        },
                        value.to_string(),
                        true,
                        None,
                        None,
                    )
                }
                "max_retries" => {
                    let value = u64::from(provider_config.max_retries);
                    (
                        RowControl::Integer {
                            value,
                            min: Some(0),
                            max: Some(u64::from(schema::MAX_RETRIES_LIMIT)),
                        },
                        value.to_string(),
                        true,
                        None,
                        None,
                    )
                }
                "prompt_cache_key" => {
                    let value = provider_config.prompt_cache_key;
                    (
                        RowControl::Bool { value },
                        value.to_string(),
                        true,
                        None,
                        None,
                    )
                }
                "models" => {
                    let overrides = provider_config.models.len();
                    let discovered = self.discovered.get(&provider_id).map_or(0, Vec::len);
                    (
                        RowControl::Group,
                        format!("{overrides} override(s), {discovered} discovered"),
                        false,
                        None,
                        None,
                    )
                }
                _ => (
                    RowControl::ReadOnly,
                    String::new(),
                    false,
                    Some("unsupported provider setting".to_owned()),
                    None,
                ),
            };
            rows.push(self.finish_row(
                spec,
                RowParts {
                    segments,
                    path,
                    provenance,
                    control,
                    effective,
                    enabled,
                    disabled_reason,
                    warning,
                },
            ));
        }
        rows
    }

    /// Returns the `Model` and `ModelReasoning` rows for one provider model.
    #[must_use]
    pub fn model_rows(&self, provider: &str, model: &str) -> Vec<SettingRow> {
        let Ok(provider_id) = ProviderId::try_new(provider.to_owned()) else {
            return Vec::new();
        };
        let Ok(model_id) = ModelId::try_new(model.to_owned()) else {
            return Vec::new();
        };
        let config = self.config();
        if !config.providers.contains_key(&provider_id) {
            return Vec::new();
        }
        let discovered = self.discovered_for(&provider_id, &model_id);
        let (capabilities, resolve_warning) =
            match config.resolve_model_capabilities(&provider_id, &model_id, discovered) {
                Ok(capabilities) => (capabilities, None),
                Err(error) => (
                    ModelCapabilities::conservative_fallback(),
                    Some(error.to_string()),
                ),
            };
        let mut rows = Vec::new();
        for spec in schema::setting_specs() {
            if !matches!(
                spec.section,
                SettingSection::Model | SettingSection::ModelReasoning
            ) {
                continue;
            }
            let segments: Vec<String> = spec
                .path
                .split('.')
                .map(|segment| match segment {
                    "<name>" => provider.to_owned(),
                    "<id>" => model.to_owned(),
                    other => other.to_owned(),
                })
                .collect();
            let path = segments.join(".");
            let (provenance, control, effective, enabled, disabled_reason, warning) = match spec.key
            {
                "context_window" => {
                    let value = capabilities.context_window.value.get();
                    let warning = if value < CONTEXT_WINDOW_BASELINE {
                        Some(format!(
                            "Context window {value} is below the 1,000,000-token baseline; compaction thresholds are recomputed from the configured window."
                        ))
                    } else {
                        None
                    };
                    (
                        capabilities.context_window.provenance,
                        RowControl::Integer {
                            value,
                            min: Some(1),
                            max: None,
                        },
                        value.to_string(),
                        true,
                        None,
                        warning,
                    )
                }
                "max_output_tokens" => {
                    let value = capabilities.max_output_tokens.value.get();
                    (
                        capabilities.max_output_tokens.provenance,
                        RowControl::Integer {
                            value,
                            min: Some(1),
                            max: None,
                        },
                        value.to_string(),
                        true,
                        None,
                        None,
                    )
                }
                "tool_calling" => {
                    let value = capabilities.tool_calling.value;
                    let warning = resolve_warning.clone().or_else(|| {
                        if value {
                            None
                        } else {
                            Some("tool_calling must be true in v1; code mode requires function tools.".to_owned())
                        }
                    });
                    (
                        capabilities.tool_calling.provenance,
                        RowControl::Bool { value },
                        value.to_string(),
                        true,
                        None,
                        warning,
                    )
                }
                "image_input" => {
                    let value = capabilities.image_input.value;
                    (
                        capabilities.image_input.provenance,
                        RowControl::Bool { value },
                        value.to_string(),
                        true,
                        None,
                        None,
                    )
                }
                "reasoning_replay" => {
                    let value = capabilities.reasoning_replay.value;
                    (
                        capabilities.reasoning_replay.provenance,
                        RowControl::Bool { value },
                        value.to_string(),
                        true,
                        None,
                        None,
                    )
                }
                "reasoning" => (
                    capabilities.reasoning.provenance,
                    RowControl::Group,
                    describe_reasoning(&capabilities.reasoning.value),
                    false,
                    None,
                    None,
                ),
                "supported" => {
                    let supported = matches!(
                        capabilities.reasoning.value,
                        ReasoningCapability::Supported { .. }
                    );
                    (
                        capabilities.reasoning.provenance,
                        RowControl::Bool { value: supported },
                        supported.to_string(),
                        true,
                        None,
                        None,
                    )
                }
                "levels" => {
                    let values: Vec<String> = capabilities
                        .reasoning
                        .value
                        .levels()
                        .iter()
                        .map(ToString::to_string)
                        .collect();
                    let effective = if values.is_empty() {
                        "(none)".to_owned()
                    } else {
                        values.join(", ")
                    };
                    (
                        capabilities.reasoning.provenance,
                        RowControl::StringList { values },
                        effective,
                        true,
                        None,
                        None,
                    )
                }
                "default" => {
                    let selected = capabilities
                        .reasoning
                        .value
                        .default_level()
                        .map(ToString::to_string)
                        .unwrap_or_default();
                    let effective = if selected.is_empty() {
                        "(model default)".to_owned()
                    } else {
                        selected.clone()
                    };
                    (
                        capabilities.reasoning.provenance,
                        RowControl::Text {
                            value: selected,
                            multiline: false,
                        },
                        effective,
                        true,
                        None,
                        None,
                    )
                }
                _ => (
                    Provenance::Default,
                    RowControl::ReadOnly,
                    String::new(),
                    false,
                    Some("unsupported model setting".to_owned()),
                    None,
                ),
            };
            rows.push(self.finish_row(
                spec,
                RowParts {
                    segments,
                    path,
                    provenance,
                    control,
                    effective,
                    enabled,
                    disabled_reason,
                    warning,
                },
            ));
        }
        rows
    }

    /// Returns every row across all sections, providers, and models.
    #[must_use]
    pub fn all_rows(&self) -> Vec<SettingRow> {
        let mut rows = Vec::new();
        for tab in [
            SettingsTab::DataAbout,
            SettingsTab::Agent,
            SettingsTab::Permissions,
            SettingsTab::Compaction,
            SettingsTab::Limits,
        ] {
            rows.extend(self.static_rows(tab));
        }
        let providers: Vec<String> = self
            .config()
            .providers
            .keys()
            .map(ToString::to_string)
            .collect();
        for provider in &providers {
            rows.extend(self.provider_rows(provider));
            if let Ok(provider_id) = ProviderId::try_new(provider.clone()) {
                let models: Vec<String> = self
                    .model_ids(&provider_id)
                    .iter()
                    .map(ToString::to_string)
                    .collect();
                for model in models {
                    rows.extend(self.model_rows(provider, &model));
                }
            }
        }
        rows
    }

    fn static_row(&self, spec: &'static SettingSpec) -> SettingRow {
        let config = self.config();
        let segments: Vec<String> = spec.path.split('.').map(str::to_owned).collect();
        let path = segments.join(".");
        let provenance = self.provenance(&segments);
        let (control, effective, enabled, disabled_reason, warning) = match spec.section {
            SettingSection::Root => (
                RowControl::ReadOnly,
                config.version.to_string(),
                false,
                None,
                None,
            ),
            SettingSection::Agent => self.agent_control(spec, config),
            SettingSection::Permissions => Self::permissions_control(config),
            SettingSection::Compaction => Self::compaction_control(spec, config),
            SettingSection::Limits => Self::limits_control(spec, config),
            SettingSection::Provider | SettingSection::Model | SettingSection::ModelReasoning => (
                RowControl::Group,
                String::new(),
                false,
                Some("dynamic section".to_owned()),
                None,
            ),
        };
        self.finish_row(
            spec,
            RowParts {
                segments,
                path,
                provenance,
                control,
                effective,
                enabled,
                disabled_reason,
                warning,
            },
        )
    }

    fn agent_control(
        &self,
        spec: &SettingSpec,
        config: &ConfigV1,
    ) -> (RowControl, String, bool, Option<String>, Option<String>) {
        match spec.key {
            "provider" => {
                let selected = config.agent.provider.to_string();
                let mut options: Vec<String> =
                    config.providers.keys().map(ToString::to_string).collect();
                if !options.contains(&selected) {
                    options.push(selected.clone());
                }
                let warning = if config.providers.contains_key(&config.agent.provider) {
                    None
                } else {
                    Some(
                        "Selected provider is not configured; requests fail until its [providers.<name>] entry exists."
                            .to_owned(),
                    )
                };
                (
                    RowControl::Choice {
                        options,
                        selected: selected.clone(),
                    },
                    selected,
                    true,
                    None,
                    warning,
                )
            }
            "model" => {
                let selected = config.agent.model.to_string();
                let mut options: Vec<String> = self
                    .model_ids(&config.agent.provider)
                    .iter()
                    .map(ToString::to_string)
                    .collect();
                if !options.contains(&selected) {
                    options.push(selected.clone());
                }
                (
                    RowControl::Choice {
                        options,
                        selected: selected.clone(),
                    },
                    selected,
                    true,
                    None,
                    None,
                )
            }
            "reasoning" => {
                let levels = self.agent_reasoning_levels(config);
                let selected = config
                    .agent
                    .reasoning
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default();
                let effective = if selected.is_empty() {
                    "(model default)".to_owned()
                } else {
                    selected.clone()
                };
                let enabled = !levels.is_empty();
                let disabled_reason = if enabled {
                    None
                } else {
                    Some("Selected model has no configured reasoning levels.".to_owned())
                };
                (
                    RowControl::ReasoningLevel {
                        options: levels,
                        selected,
                    },
                    effective,
                    enabled,
                    disabled_reason,
                    None,
                )
            }
            "system_prompt" => {
                let value = config.agent.system_prompt.clone();
                let effective = if value.is_empty() {
                    "(empty)".to_owned()
                } else {
                    value.clone()
                };
                (
                    RowControl::Text {
                        value,
                        multiline: true,
                    },
                    effective,
                    true,
                    None,
                    None,
                )
            }
            "output_limit_tokens" => {
                let value = config.agent.output_limit_tokens.get();
                let warning = self.agent_output_clamp_warning(config, value);
                (
                    RowControl::Integer {
                        value,
                        min: Some(1),
                        max: None,
                    },
                    value.to_string(),
                    true,
                    None,
                    warning,
                )
            }
            "max_steps_per_turn" => {
                let value = NonZeroU64::from(config.agent.max_steps_per_turn).get();
                (
                    RowControl::Integer {
                        value,
                        min: Some(1),
                        max: None,
                    },
                    value.to_string(),
                    true,
                    None,
                    None,
                )
            }
            _ => (
                RowControl::ReadOnly,
                String::new(),
                false,
                Some("unsupported agent setting".to_owned()),
                None,
            ),
        }
    }

    fn agent_reasoning_levels(&self, config: &ConfigV1) -> Vec<String> {
        let discovered = self.discovered_for(&config.agent.provider, &config.agent.model);
        match config.resolve_agent_capabilities(discovered) {
            Ok(capabilities) => capabilities
                .reasoning
                .value
                .levels()
                .iter()
                .map(ToString::to_string)
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    fn agent_output_clamp_warning(&self, config: &ConfigV1, requested: u64) -> Option<String> {
        let discovered = self.discovered_for(&config.agent.provider, &config.agent.model);
        let capabilities = config
            .resolve_agent_capabilities(discovered)
            .unwrap_or_else(|_| ModelCapabilities::conservative_fallback());
        let maximum = capabilities.max_output_tokens.value.get();
        if requested > maximum {
            Some(format!(
                "Requested output reserve is clamped to the model max_output_tokens ({maximum}) for requests."
            ))
        } else {
            None
        }
    }

    fn permissions_control(
        config: &ConfigV1,
    ) -> (RowControl, String, bool, Option<String>, Option<String>) {
        let selected = permission_mode_str(config.permissions.mode).to_owned();
        let warning = if config.permissions.mode == PermissionMode::DangerFullAccess {
            Some(danger_message().to_owned())
        } else {
            None
        };
        (
            RowControl::Enum {
                options: vec![
                    "read-only".to_owned(),
                    "workspace-write".to_owned(),
                    "danger-full-access".to_owned(),
                ],
                selected: selected.clone(),
            },
            selected,
            true,
            None,
            warning,
        )
    }

    fn compaction_control(
        spec: &SettingSpec,
        config: &ConfigV1,
    ) -> (RowControl, String, bool, Option<String>, Option<String>) {
        let compaction = &config.compaction;
        match spec.key {
            "auto" => (
                RowControl::Bool {
                    value: compaction.auto,
                },
                compaction.auto.to_string(),
                true,
                None,
                None,
            ),
            "reminder_ratio" => threshold_row(compaction.reminder_ratio),
            "hard_push_ratio" => threshold_row(compaction.hard_push_ratio),
            "enforce_ratio" => threshold_row(compaction.enforce_ratio),
            "complete_ratio" => threshold_row(compaction.complete_ratio),
            "retain_ratio" => float_row(compaction.retain_ratio.get()),
            "safety_margin_tokens" => {
                let value = compaction.safety_margin_tokens;
                (
                    RowControl::Integer {
                        value,
                        min: Some(0),
                        max: None,
                    },
                    value.to_string(),
                    true,
                    None,
                    None,
                )
            }
            "max_summary_chars" => {
                let value = compaction.max_summary_chars.get();
                (
                    RowControl::Integer {
                        value,
                        min: Some(1),
                        max: None,
                    },
                    value.to_string(),
                    true,
                    None,
                    None,
                )
            }
            "reminder_interval_tokens" => {
                let value = compaction.reminder_interval_tokens;
                (
                    RowControl::Integer {
                        value,
                        min: Some(0),
                        max: None,
                    },
                    value.to_string(),
                    true,
                    None,
                    None,
                )
            }
            _ => (
                RowControl::ReadOnly,
                String::new(),
                false,
                Some("unsupported compaction setting".to_owned()),
                None,
            ),
        }
    }

    fn limits_control(
        spec: &SettingSpec,
        config: &ConfigV1,
    ) -> (RowControl, String, bool, Option<String>, Option<String>) {
        let value = match spec.key {
            "program_timeout_ms" => Some(config.limits.program_timeout_ms),
            "max_timeout_ms" => Some(config.limits.max_timeout_ms),
            "max_output_bytes" => Some(config.limits.max_output_bytes),
            "max_memory_mb" => Some(config.limits.max_memory_mb),
            "max_tool_calls" => Some(u64::from(config.limits.max_tool_calls)),
            "shell_timeout_ms" => Some(config.limits.shell_timeout_ms),
            "max_shell_output_bytes" => Some(config.limits.max_shell_output_bytes),
            "max_image_bytes" => Some(config.limits.max_image_bytes),
            "max_images_per_message" => Some(u64::from(config.limits.max_images_per_message)),
            "max_message_image_bytes" => Some(config.limits.max_message_image_bytes),
            _ => None,
        };
        match value {
            Some(value) => (
                RowControl::Integer {
                    value,
                    min: spec.validation.min,
                    max: spec.validation.max,
                },
                value.to_string(),
                true,
                None,
                None,
            ),
            None => (
                RowControl::ReadOnly,
                String::new(),
                false,
                Some("unsupported limit setting".to_owned()),
                None,
            ),
        }
    }

    fn finish_row(&self, spec: &'static SettingSpec, parts: RowParts) -> SettingRow {
        let RowParts {
            segments,
            path,
            provenance,
            control,
            effective,
            enabled,
            disabled_reason,
            warning,
        } = parts;
        let editable = spec.user_editable
            && self.writes_blocked_reason().is_none()
            && enabled
            && !matches!(control, RowControl::Group | RowControl::ReadOnly);
        let can_reset = editable
            && provenance == Provenance::User
            && !matches!(spec.default, SettingDefault::Required);
        let validation_error = self.field_errors.get(&path).cloned();
        SettingRow {
            schema_path: spec.path,
            path,
            segments,
            section: spec.section,
            label: spec.label,
            help: spec.help,
            value_type: spec.value_type,
            effective,
            default_text: format_default(spec),
            provenance,
            editable,
            can_reset,
            control,
            enabled,
            disabled_reason,
            validation_error,
            warning,
        }
    }

    /// Renders the Settings panel into `ui`.
    pub fn ui(&mut self, ui: &mut egui::Ui) {
        self.ui_with_tooltip_mode(ui, TooltipLockMode::DwellAndMiddleClick);
    }

    /// Renders the centered, hairline-divided Settings panel with live OS theme & tooltip metadata.
    pub fn ui_with_tooltip_mode(&mut self, ui: &mut egui::Ui, tooltip_mode: TooltipLockMode) {
        let theme = HarutalTheme::from_ctx_arc(ui.ctx());
        let mut actions = Vec::new();
        let current_tab = self.tab;
        ui.add_space(6.0);
        centered_column(ui, SETTINGS_MAX_WIDTH, 12.0, |ui| {
            let strip_top = ui.cursor().top();
            let strip_x = ui.available_rect_before_wrap().x_range();
            ui.painter().hline(
                strip_x,
                strip_top + 34.0 - 0.5,
                egui::Stroke::new(1.0, theme.hairline),
            );
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), 34.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    for tab in SettingsTab::ALL {
                        if theme
                            .tab_button(ui, tab.title(), current_tab == tab)
                            .clicked()
                        {
                            actions.push(UiAction::SelectTab(tab));
                        }
                    }
                },
            );
            if self.read_only {
                ui.colored_label(
                    theme.danger,
                    "Configuration is read-only (newer schema version); edits are disabled.",
                );
            }
            if let Some(error) = &self.load_error {
                ui.colored_label(theme.danger, format!("Configuration error: {error}"));
            }
            if !self.diagnostics.is_empty() {
                egui::CollapsingHeader::new(format!("Diagnostics ({})", self.diagnostics.len()))
                    .show(ui, |ui| {
                        for diagnostic in &self.diagnostics {
                            ui.label(format!("{}: {}", diagnostic.path, diagnostic.message));
                        }
                    });
            }
        });
        egui::ScrollArea::vertical()
            .id_salt("harutal_settings_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                centered_column(ui, SETTINGS_MAX_WIDTH, 12.0, |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    self.render_current_tab(ui, &theme, tooltip_mode, &mut actions);
                    ui.add_space(16.0);
                });
            });
        self.render_confirmation(ui.ctx(), &theme, &mut actions);
        self.render_model_picker(ui.ctx(), &theme, &mut actions);
        for action in actions {
            self.apply_ui_action(action);
        }
    }

    fn render_current_tab(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        tooltip_mode: TooltipLockMode,
        actions: &mut Vec<UiAction>,
    ) {
        match self.tab {
            SettingsTab::ProviderModel => self.render_provider_model(ui, theme, actions),
            SettingsTab::Agent
            | SettingsTab::Permissions
            | SettingsTab::Compaction
            | SettingsTab::Limits => {
                let rows = self.static_rows(self.tab);
                for row in &rows {
                    self.render_row(ui, theme, row, actions);
                }
                if self.tab == SettingsTab::Compaction {
                    self.render_compaction_preview(ui, theme);
                }
            }
            SettingsTab::DataAbout => self.render_data_about(ui, theme, tooltip_mode, actions),
        }
    }

    fn render_provider_model(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        actions: &mut Vec<UiAction>,
    ) {
        let providers = self.providers();
        let selected_provider = self.selected_provider.clone();
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Provider").strong().color(theme.fg));
            let selected_label = selected_provider
                .as_ref()
                .and_then(|id| {
                    providers
                        .iter()
                        .find(|summary| &summary.id == id)
                        .map(|summary| summary.display_name.clone())
                })
                .unwrap_or_else(|| "No provider configured".to_owned());
            egui::ComboBox::from_id_salt("settings_provider_select")
                .selected_text(selected_label)
                .show_ui(ui, |ui| {
                    for summary in &providers {
                        let selected = selected_provider.as_ref() == Some(&summary.id);
                        if ui
                            .selectable_label(selected, &summary.display_name)
                            .clicked()
                        {
                            actions.push(UiAction::SelectProvider(summary.id.to_string()));
                        }
                    }
                });
            if ui.add(theme.secondary_button("Add provider")).clicked() {
                actions.push(UiAction::ToggleAddProvider);
            }
            if let Some(provider) = &selected_provider
                && ui
                    .add(theme.danger_outline_button("Delete provider"))
                    .clicked()
            {
                actions.push(UiAction::DeleteProvider {
                    provider: provider.to_string(),
                });
            }
        });
        if self.add_provider_open {
            self.render_add_provider_form(ui, theme, actions);
        }
        let Some(provider) = selected_provider else {
            ui.label(
                RichText::new("No provider configured yet. Add one to select a model.")
                    .color(theme.fg_muted),
            );
            return;
        };
        let rows = self.provider_rows(provider.as_ref());
        for row in &rows {
            self.render_row(ui, theme, row, actions);
        }
        let models = self.models_for_provider(provider.as_ref());
        let selected_model = self.selected_model.clone();
        ui.add_space(6.0);
        paint_settings_hairline(ui, theme.border);
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Model").strong().color(theme.fg));
            let selected_label = selected_model
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| "No model".to_owned());
            egui::ComboBox::from_id_salt("settings_model_select")
                .selected_text(selected_label)
                .show_ui(ui, |ui| {
                    for summary in &models {
                        let selected = selected_model.as_ref() == Some(&summary.id);
                        if ui.selectable_label(selected, summary.id.as_ref()).clicked() {
                            actions.push(UiAction::SelectModel(summary.id.to_string()));
                        }
                    }
                });
            ui.add(egui::TextEdit::singleline(&mut self.new_model).hint_text("model id"));
            if ui.add(theme.secondary_button("Add model")).clicked() {
                actions.push(UiAction::AddModel {
                    provider: provider.to_string(),
                });
            }
            let running = matches!(self.refresh, RefreshState::Running { .. });
            if ui
                .add_enabled(!running, theme.secondary_button("Refresh models"))
                .clicked()
            {
                actions.push(UiAction::RefreshModels {
                    provider: provider.to_string(),
                });
            }
            if running && ui.add(theme.danger_button("Cancel refresh")).clicked() {
                actions.push(UiAction::CancelRefresh);
            }
        });
        ui.label(
            RichText::new(self.refresh_status_text())
                .small()
                .color(theme.fg_muted),
        );
        if let Some(model) = selected_model {
            self.render_model_editor(ui, theme, provider.as_ref(), model.as_ref(), actions);
        } else {
            ui.label(
                RichText::new(
                    "No models added yet. Use Refresh models to pick models from the provider, or enter a model id.",
                )
                .small()
                .color(theme.fg_muted),
            );
        }
    }

    fn render_model_editor(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        provider: &str,
        model: &str,
        actions: &mut Vec<UiAction>,
    ) {
        let rows = self.model_rows(provider, model);
        let find = |key: &str| -> Option<&SettingRow> {
            let suffix = format!(".{key}");
            rows.iter().find(|row| row.schema_path.ends_with(&suffix))
        };
        let configured = ProviderId::try_new(provider.to_owned())
            .ok()
            .zip(ModelId::try_new(model.to_owned()).ok())
            .is_some_and(|(provider_id, model_id)| {
                self.config()
                    .providers
                    .get(&provider_id)
                    .is_some_and(|provider_config| provider_config.models.contains_key(&model_id))
            });
        ui.add_space(8.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.label(RichText::new("Model parameters").strong().color(theme.fg));
            ui.label(
                RichText::new(model)
                    .monospace()
                    .small()
                    .color(theme.fg_muted),
            );
            if configured && ui.add(theme.quiet_button("Remove model", false)).clicked() {
                actions.push(UiAction::RemoveModel {
                    provider: provider.to_owned(),
                    model: model.to_owned(),
                });
            }
        });

        render_model_group_header(ui, theme, "Context & output");
        if let Some(row) = find("context_window").cloned() {
            self.render_row(ui, theme, &row, actions);
        }
        if let Some(row) = find("max_output_tokens").cloned() {
            self.render_row(ui, theme, &row, actions);
        }

        render_model_group_header(ui, theme, "Input types");
        if let Some(row) = find("image_input").cloned() {
            Self::render_input_types_row(ui, theme, &row, actions);
        }

        render_model_group_header(ui, theme, "Reasoning levels");
        if let Some(row) = find("reasoning.supported").cloned() {
            self.render_row(ui, theme, &row, actions);
        }
        let levels_row = find("reasoning.levels").cloned();
        let levels: Vec<String> = levels_row
            .as_ref()
            .and_then(|row| match &row.control {
                RowControl::StringList { values } => Some(values.clone()),
                _ => None,
            })
            .unwrap_or_default();
        if let Some(row) = &levels_row {
            self.render_reasoning_levels_editor(ui, theme, row, actions);
        }
        if let Some(row) = find("reasoning.default").cloned() {
            Self::render_reasoning_default_row(ui, theme, &row, &levels, actions);
        }

        render_model_group_header(ui, theme, "Capabilities");
        if let Some(row) = find("tool_calling").cloned() {
            self.render_row(ui, theme, &row, actions);
        }
        if let Some(row) = find("reasoning_replay").cloned() {
            self.render_row(ui, theme, &row, actions);
        }
    }

    fn render_input_types_row(
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        row: &SettingRow,
        actions: &mut Vec<UiAction>,
    ) {
        let RowControl::Bool { value } = row.control else {
            return;
        };
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let mut text = true;
            ui.add_enabled(false, egui::Checkbox::new(&mut text, "Text"));
            let mut image = value;
            if ui
                .add_enabled(row.editable, egui::Checkbox::new(&mut image, "Image"))
                .changed()
            {
                actions.push(UiAction::SetFieldBool {
                    segments: row.segments.clone(),
                    value: image,
                });
            }
            render_provenance_pill(ui, theme, row.provenance);
            if row.can_reset
                && ui
                    .add(theme.quiet_button("Reset to default", false))
                    .clicked()
            {
                actions.push(UiAction::ResetField {
                    segments: row.segments.clone(),
                });
            }
        });
        ui.label(RichText::new(row.help).small().color(theme.fg_muted));
        render_effective_default_meta(ui, theme, &row.effective, &row.default_text);
        if let Some(error) = &row.validation_error {
            ui.colored_label(theme.danger, error);
        }
        if let Some(warning) = &row.warning {
            ui.colored_label(theme.warn, warning);
        }
        paint_settings_hairline(ui, theme.hairline);
    }

    fn render_reasoning_levels_editor(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        row: &SettingRow,
        actions: &mut Vec<UiAction>,
    ) {
        let levels: Vec<String> = match &row.control {
            RowControl::StringList { values } => values.clone(),
            _ => Vec::new(),
        };
        let path = row.path.clone();
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.label(RichText::new("Levels").strong().color(theme.fg));
            render_provenance_pill(ui, theme, row.provenance);
            if row.can_reset
                && ui
                    .add(theme.quiet_button("Reset to default", false))
                    .clicked()
            {
                actions.push(UiAction::ResetField {
                    segments: row.segments.clone(),
                });
            }
        });
        ui.label(RichText::new(row.help).small().color(theme.fg_muted));
        if levels.is_empty() {
            ui.label(
                RichText::new("No reasoning levels yet. Add a level to enable reasoning.")
                    .small()
                    .color(theme.fg_muted),
            );
        }
        for (index, level) in levels.iter().enumerate() {
            let draft_key = format!("{path}#level-{index}");
            let mut commit = false;
            let mut removed = false;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if !self.dirty_drafts.contains(&draft_key) {
                    self.drafts.insert(draft_key.clone(), level.clone());
                }
                let draft = self
                    .drafts
                    .entry(draft_key.clone())
                    .or_insert_with(|| level.clone());
                let response = ui.add_enabled(
                    row.editable,
                    egui::TextEdit::singleline(draft).desired_width(160.0),
                );
                if response.changed() {
                    self.dirty_drafts.insert(draft_key.clone());
                }
                if response.lost_focus() && self.dirty_drafts.contains(&draft_key) {
                    commit = true;
                }
                if ui
                    .add_enabled(row.editable, theme.quiet_button("Remove", false))
                    .clicked()
                {
                    removed = true;
                    let mut values = levels.clone();
                    values.remove(index);
                    actions.push(UiAction::SetFieldList {
                        segments: row.segments.clone(),
                        values,
                    });
                }
            });
            if commit && !removed {
                let edited = self.drafts.get(&draft_key).cloned().unwrap_or_default();
                let mut values = levels.clone();
                if let Some(slot) = values.get_mut(index) {
                    *slot = edited.trim().to_owned();
                }
                values.retain(|value| !value.is_empty());
                if values != levels {
                    actions.push(UiAction::SetFieldList {
                        segments: row.segments.clone(),
                        values,
                    });
                } else {
                    self.dirty_drafts.remove(&draft_key);
                }
            }
        }
        let new_key = format!("{path}#new");
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let draft = self.drafts.entry(new_key.clone()).or_default();
            ui.add_enabled(
                row.editable,
                egui::TextEdit::singleline(draft)
                    .hint_text("New level")
                    .desired_width(160.0),
            );
            let value = draft.trim().to_owned();
            if ui
                .add_enabled(row.editable, theme.secondary_button("Add level"))
                .clicked()
                && !value.is_empty()
            {
                let mut values = levels.clone();
                values.push(value);
                actions.push(UiAction::SetFieldList {
                    segments: row.segments.clone(),
                    values,
                });
            }
        });
        render_effective_default_meta(ui, theme, &row.effective, &row.default_text);
        if let Some(error) = &row.validation_error {
            ui.colored_label(theme.danger, error);
        }
        if let Some(warning) = &row.warning {
            ui.colored_label(theme.warn, warning);
        }
        paint_settings_hairline(ui, theme.hairline);
    }

    fn render_reasoning_default_row(
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        row: &SettingRow,
        levels: &[String],
        actions: &mut Vec<UiAction>,
    ) {
        let selected = match &row.control {
            RowControl::Text { value, .. } => value.clone(),
            _ => String::new(),
        };
        let mut current = selected.clone();
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.label(RichText::new("Default level").strong().color(theme.fg));
            render_provenance_pill(ui, theme, row.provenance);
            ui.add_enabled_ui(row.editable, |ui| {
                egui::ComboBox::from_id_salt(row.path.as_str())
                    .selected_text(if current.is_empty() {
                        "(model default)".to_owned()
                    } else {
                        current.clone()
                    })
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(current.is_empty(), "(model default)")
                            .clicked()
                        {
                            current.clear();
                        }
                        for option in levels {
                            if ui.selectable_label(&current == option, option).clicked() {
                                current = option.clone();
                            }
                        }
                    });
            });
            if row.can_reset
                && ui
                    .add(theme.quiet_button("Reset to default", false))
                    .clicked()
            {
                actions.push(UiAction::ResetField {
                    segments: row.segments.clone(),
                });
            }
        });
        ui.label(RichText::new(row.help).small().color(theme.fg_muted));
        render_effective_default_meta(ui, theme, &row.effective, &row.default_text);
        if let Some(error) = &row.validation_error {
            ui.colored_label(theme.danger, error);
        }
        if let Some(warning) = &row.warning {
            ui.colored_label(theme.warn, warning);
        }
        if current != selected {
            actions.push(UiAction::SetFieldText {
                segments: row.segments.clone(),
                raw: current,
            });
        }
        paint_settings_hairline(ui, theme.hairline);
    }

    fn render_model_picker(
        &mut self,
        ctx: &egui::Context,
        theme: &HarutalTheme,
        actions: &mut Vec<UiAction>,
    ) {
        let Some(picker) = self.model_picker.as_ref() else {
            return;
        };
        let provider = picker.provider.clone();
        let provider_name = self
            .config()
            .providers
            .get(&provider)
            .map(|config| config.effective_display_name(&provider).to_owned())
            .unwrap_or_else(|| provider.to_string());
        let status_text = self.refresh_status_text();
        let error_text = self
            .field_errors
            .get(&format!("providers.{provider}"))
            .cloned();
        let entries = self.model_picker_entries();
        let selection_count = self.model_picker_selection_count();
        let running = matches!(self.refresh, RefreshState::Running { .. });
        let editable = self.writes_blocked_reason().is_none();
        let mut next_query = self.model_picker_query().to_owned();
        let mut query_changed = false;
        let screen_width = ctx.content_rect().width();
        egui::Modal::new(egui::Id::unique("harutal-model-picker")).show(ctx, |ui| {
            ui.set_min_width((screen_width - 64.0).clamp(300.0, 520.0));
            ui.set_max_width((screen_width - 32.0).clamp(320.0, 620.0));
            ui.spacing_mut().item_spacing.y = 8.0;
            ui.label(
                RichText::new("Add models")
                    .strong()
                    .size(15.0)
                    .color(theme.fg),
            );
            ui.label(
                RichText::new(format!("Provider: {provider_name}"))
                    .small()
                    .color(theme.fg_muted),
            );
            ui.horizontal(|ui| {
                ui.label(RichText::new("Search").color(theme.fg_sec));
                let search_width = (ui.available_width() - 24.0).clamp(120.0, 340.0);
                let response = ui.add(
                    egui::TextEdit::singleline(&mut next_query)
                        .hint_text("Search models")
                        .desired_width(search_width),
                );
                if response.changed() {
                    query_changed = true;
                }
            });
            ui.label(RichText::new(&status_text).small().color(theme.fg_muted));
            if let Some(error) = &error_text {
                ui.colored_label(theme.danger, error);
            }
            if running && ui.add(theme.danger_button("Cancel refresh")).clicked() {
                actions.push(UiAction::CancelRefresh);
            }
            if entries.is_empty() {
                ui.label(
                    RichText::new(
                        "No discovered models match the search. Use Refresh models to fetch the provider's list.",
                    )
                    .small()
                    .color(theme.fg_muted),
                );
            } else {
                let row_height = ui.spacing().interact_size.y + 6.0;
                egui::ScrollArea::vertical()
                    .id_salt("harutal_model_picker_list")
                    .max_height(300.0)
                    .auto_shrink([false, true])
                    .show_rows(ui, row_height, entries.len(), |ui, range| {
                        for index in range {
                            let entry = &entries[index];
                            ui.allocate_ui_with_layout(
                                egui::vec2(ui.available_width(), row_height),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                                    if entry.added {
                                        ui.label(
                                            RichText::new("Added")
                                                .small()
                                                .color(theme.fg_muted),
                                        );
                                        ui.label(
                                            RichText::new(entry.id.as_ref())
                                                .monospace()
                                                .color(theme.fg_sec),
                                        );
                                    } else {
                                        let mut checked = entry.selected;
                                        if ui
                                            .add_enabled(
                                                editable,
                                                egui::Checkbox::new(
                                                    &mut checked,
                                                    entry.id.as_ref(),
                                                ),
                                            )
                                            .changed()
                                        {
                                            actions.push(UiAction::TogglePickerModel {
                                                model: entry.id.to_string(),
                                            });
                                        }
                                    }
                                    let mut meta = Vec::new();
                                    if let Some(context) = entry.context_window {
                                        meta.push(format!("context {}", format_count(context)));
                                    }
                                    if let Some(output) = entry.max_output_tokens {
                                        meta.push(format!("output {}", format_count(output)));
                                    }
                                    if entry.image_input == Some(true) {
                                        meta.push("image".to_owned());
                                    }
                                    if entry.reasoning {
                                        meta.push("reasoning".to_owned());
                                    }
                                    if !meta.is_empty() {
                                        ui.label(
                                            RichText::new(meta.join("  "))
                                                .small()
                                                .color(theme.fg_muted),
                                        );
                                    }
                                },
                            );
                        }
                    });
            }
            ui.horizontal(|ui| {
                let label = if selection_count == 0 {
                    "Add selected".to_owned()
                } else {
                    format!("Add selected ({selection_count})")
                };
                if ui
                    .add_enabled(
                        selection_count > 0 && editable,
                        theme.primary_button(&label),
                    )
                    .clicked()
                {
                    actions.push(UiAction::ConfirmModelPicker);
                }
                if ui.add(theme.secondary_button("Cancel")).clicked() {
                    actions.push(UiAction::CloseModelPicker);
                }
            });
        });
        if query_changed {
            self.set_model_picker_query(&next_query);
        }
    }

    fn render_add_provider_form(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        actions: &mut Vec<UiAction>,
    ) {
        egui::Frame::new()
            .fill(theme.view_alt)
            .stroke(egui::Stroke::new(1.0, theme.border))
            .corner_radius(egui::CornerRadius::same(CORNER_RADIUS_PX))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.strong("Add provider");
                ui.horizontal(|ui| {
                    ui.label("Provider id");
                    ui.add(egui::TextEdit::singleline(&mut self.new_provider.id));
                });
                ui.horizontal(|ui| {
                    ui.label("Display name");
                    ui.add(egui::TextEdit::singleline(
                        &mut self.new_provider.display_name,
                    ));
                });
                ui.horizontal(|ui| {
                    ui.label("Base URL");
                    ui.add(egui::TextEdit::singleline(&mut self.new_provider.base_url));
                });
                ui.horizontal(|ui| {
                    ui.label("API protocol");
                    egui::ComboBox::from_id_salt("settings_new_provider_api")
                        .selected_text(self.new_provider.api.clone())
                        .show_ui(ui, |ui| {
                            for option in ["responses", "chat_completions"] {
                                if ui
                                    .selectable_label(self.new_provider.api == option, option)
                                    .clicked()
                                {
                                    self.new_provider.api = option.to_owned();
                                }
                            }
                        });
                });
                ui.horizontal(|ui| {
                    ui.label("Response state");
                    let stateful_enabled = self.new_provider.api == "responses";
                    ui.add_enabled_ui(stateful_enabled, |ui| {
                        egui::ComboBox::from_id_salt("settings_new_provider_state")
                            .selected_text(self.new_provider.response_state.clone())
                            .show_ui(ui, |ui| {
                                for option in ["autodetect", "stateless", "stateful"] {
                                    if ui
                                        .selectable_label(
                                            self.new_provider.response_state == option,
                                            option,
                                        )
                                        .clicked()
                                    {
                                        self.new_provider.response_state = option.to_owned();
                                    }
                                }
                            });
                    });
                    if !stateful_enabled {
                        self.new_provider.response_state = "stateless".to_owned();
                    }
                });
                let derived_env = if self.new_provider.id.trim().is_empty() {
                    "<PROVIDER_ID>_API_KEY".to_owned()
                } else {
                    derive_provider_env_var(self.new_provider.id.trim()).to_string()
                };
                ui.horizontal_wrapped(|ui| {
                    ui.checkbox(
                        &mut self.new_provider.use_env_var,
                        "Use environment variable",
                    );
                    ui.label(
                        RichText::new(&derived_env)
                            .monospace()
                            .small()
                            .color(theme.accent),
                    );
                });
                if !self.new_provider.use_env_var {
                    ui.horizontal(|ui| {
                        ui.label("API key");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.new_provider.api_key)
                                .password(true)
                                .hint_text("Optional — save now or later"),
                        );
                    });
                }
                ui.horizontal(|ui| {
                    if ui.add(theme.primary_button("Create provider")).clicked() {
                        actions.push(UiAction::AddProvider);
                    }
                    if ui.add(theme.secondary_button("Cancel")).clicked() {
                        actions.push(UiAction::ToggleAddProvider);
                    }
                });
            });
    }

    fn refresh_status_text(&self) -> String {
        match &self.refresh {
            RefreshState::Idle => {
                "Model discovery is explicit; no automatic polling or network calls.".to_owned()
            }
            RefreshState::Running { provider, .. } => {
                format!("Refreshing models for {provider}... (Stop cancels)")
            }
            RefreshState::Succeeded { provider, count } => {
                format!("Discovered {count} model(s) for {provider}.")
            }
            RefreshState::Failed { provider, message } => {
                format!("Model refresh failed for {provider}: {message}")
            }
            RefreshState::Cancelled { provider } => {
                format!("Model refresh cancelled for {provider}.")
            }
        }
    }

    fn render_compaction_preview(&self, ui: &mut egui::Ui, theme: &HarutalTheme) {
        let preview = self.compaction_preview();
        let policy = self.config().compaction_policy().unwrap_or_default();
        ui.add_space(8.0);
        egui::Frame::new()
            .fill(theme.view_alt)
            .stroke(egui::Stroke::new(1.0, theme.border))
            .corner_radius(egui::CornerRadius::same(CORNER_RADIUS_PX))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                ui.label(
                    RichText::new("Resolved thresholds")
                        .strong()
                        .color(theme.fg),
                );
                paint_context_bar(
                    ui,
                    ui.available_width().min(540.0),
                    7.0,
                    ContextBarData {
                        context_window: preview.context_window,
                        effective_input_tokens: preview.effective_input_budget,
                        last_input_tokens: None,
                        last_cached_input_tokens: None,
                    },
                    &policy,
                    theme,
                );
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 14.0;
                    for (label, value) in [
                        ("Window W", format_count(preview.context_window)),
                        ("Reserve O", format_count(preview.output_limit)),
                        ("Margin B", format_count(preview.safety_margin_tokens)),
                        ("Live budget E", format_count(preview.effective_input_budget)),
                    ] {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            ui.label(RichText::new(label).small().color(theme.fg_muted));
                            ui.label(
                                RichText::new(value)
                                    .monospace()
                                    .small()
                                    .color(theme.fg_sec),
                            );
                        });
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 14.0;
                    for (label, value) in [
                        ("Reminder", format_count(preview.reminder_threshold)),
                        ("Hard push", format_count(preview.hard_push_threshold)),
                        ("Enforce", format_count(preview.enforce_threshold)),
                        ("Complete", format_count(preview.complete_threshold)),
                        ("Retain", format!("{:.2}", preview.retain_ratio)),
                    ] {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            ui.label(RichText::new(label).small().color(theme.fg_muted));
                            ui.label(
                                RichText::new(value)
                                    .monospace()
                                    .small()
                                    .color(theme.fg_muted),
                            );
                        });
                    }
                });
                if let Some(max_raw) = preview.max_threshold_exceeding_live_budget {
                    ui.colored_label(
                        theme.warn,
                        format!(
                            "Threshold(s) up to {} exceed live input budget E = {} and are capped to E.",
                            format_count(max_raw),
                            format_count(preview.effective_input_budget),
                        ),
                    );
                }
                for warning in &preview.warnings {
                    ui.colored_label(theme.warn, compaction_warning_text(warning));
                }
            });
    }

    fn render_data_about(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        tooltip_mode: TooltipLockMode,
        actions: &mut Vec<UiAction>,
    ) {
        let rows = self.static_rows(SettingsTab::DataAbout);
        for row in &rows {
            self.render_row(ui, theme, row, actions);
        }

        // Desktop appearance (native Qt / KDE OS palette & font inheritance).
        ui.add_space(10.0);
        ui.label(
            RichText::new("Desktop appearance (OS / Qt)")
                .strong()
                .color(theme.fg),
        );
        ui.label(
            RichText::new(
                "Harutal inherits your Linux Qt/KDE color palette and OS font sizes instead of imposing a bundled theme.",
            )
            .small()
            .color(theme.fg_muted),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new(format!("Color palette: {}", theme.source_label))
                .monospace()
                .small()
                .color(theme.fg_sec),
        );
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            ui.label(RichText::new("Fonts:").small().color(theme.fg_muted));
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.label(RichText::new("UI").small().color(theme.fg_muted));
                ui.label(
                    RichText::new(&theme.ui_font_label)
                        .monospace()
                        .small()
                        .color(theme.fg_sec),
                );
            });
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.label(RichText::new("Mono").small().color(theme.fg_muted));
                ui.label(
                    RichText::new(&theme.mono_font_label)
                        .monospace()
                        .small()
                        .color(theme.fg_sec),
                );
            });
        });
        ui.horizontal_wrapped(|ui| {
            if ui.add(theme.secondary_button("Reload OS theme")).clicked() {
                actions.push(UiAction::ReloadOsTheme);
            }
            let mode_label = match tooltip_mode {
                TooltipLockMode::DwellAndMiddleClick => {
                    "Tooltip lock: Dwell (450 ms) + middle-click"
                }
                TooltipLockMode::ManualOnly => "Tooltip lock: Manual only (middle/right-click)",
            };
            if ui.add(theme.secondary_button(mode_label)).clicked() {
                actions.push(UiAction::ToggleTooltipLockMode);
            }
        });

        paint_settings_hairline(ui, theme.hairline);
        let about = self.about.clone();
        ui.add_space(10.0);
        ui.label(RichText::new("Data & About").strong().color(theme.fg));
        ui.add_space(4.0);
        let about_rows: [(&str, String); 11] = [
            ("Config directory", about.config_dir.display().to_string()),
            ("Config file", about.config_file.display().to_string()),
            ("Data directory", about.data_dir.display().to_string()),
            (
                "Fallback credentials file",
                about.credentials_file.display().to_string(),
            ),
            ("State directory", about.state_dir.display().to_string()),
            ("Cache directory", about.cache_dir.display().to_string()),
            (
                "Model discovery cache",
                about.models_cache_file.display().to_string(),
            ),
            (
                "Sessions directory",
                about.sessions_dir.display().to_string(),
            ),
            (
                "Workspace session count",
                about.workspace_session_count.to_string(),
            ),
            ("Log folder", about.logs_dir.display().to_string()),
            (
                "Version",
                format!("{} ({})", about.app_version, about.license),
            ),
        ];
        let two_col = ui.available_width() >= BREAKPOINT_STACK_SETTINGS;
        for (label, value) in &about_rows {
            if two_col {
                let total_w = ui.available_width();
                let left_w = (total_w * 0.30).clamp(180.0, 220.0);
                let right_w = (total_w - left_w - 16.0).max(160.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 16.0;
                    ui.allocate_ui_with_layout(
                        egui::vec2(left_w, 22.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.set_min_width(left_w);
                            ui.label(RichText::new(*label).small().color(theme.fg_muted));
                        },
                    );
                    ui.vertical(|ui| {
                        ui.set_width(right_w);
                        ui.set_max_width(right_w);
                        ui.add(
                            egui::Label::new(
                                RichText::new(value).monospace().small().color(theme.fg_sec),
                            )
                            .selectable(true)
                            .wrap(),
                        );
                    });
                });
            } else {
                ui.label(
                    RichText::new(format!("{label}: {value}"))
                        .monospace()
                        .small()
                        .color(theme.fg_sec),
                );
            }
            paint_settings_hairline(ui, theme.hairline);
        }
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            if ui.add(theme.secondary_button("Open logs")).clicked() {
                actions.push(UiAction::OpenLogs);
            }
            ui.label(
                RichText::new("No telemetry or update checks in v1.")
                    .small()
                    .color(theme.fg_muted),
            );
        });
    }

    fn render_row(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        row: &SettingRow,
        actions: &mut Vec<UiAction>,
    ) {
        let total_w = ui.available_width();
        let two_col = total_w >= BREAKPOINT_STACK_SETTINGS;
        egui::Frame::NONE
            .inner_margin(egui::Margin::symmetric(0, 10))
            .show(ui, |ui| {
                if two_col {
                    let left_w = (total_w * 0.42).clamp(220.0, 340.0);
                    let right_w = (total_w - left_w - 24.0).max(220.0);
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 24.0;
                        ui.vertical(|ui| {
                            ui.set_width(left_w);
                            ui.set_max_width(left_w);
                            ui.spacing_mut().item_spacing.y = 4.0;
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                ui.label(RichText::new(row.label).strong().color(theme.fg));
                                render_provenance_pill(ui, theme, row.provenance);
                            });
                            ui.add(
                                egui::Label::new(
                                    RichText::new(row.help).small().color(theme.fg_muted),
                                )
                                .wrap(),
                            );
                        });
                        ui.vertical(|ui| {
                            ui.set_width(right_w);
                            ui.set_max_width(right_w);
                            ui.spacing_mut().item_spacing.y = 4.0;
                            self.render_row_control_column(ui, theme, row, actions);
                        });
                    });
                } else {
                    ui.spacing_mut().item_spacing.y = 5.0;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.label(RichText::new(row.label).strong().color(theme.fg));
                        render_provenance_pill(ui, theme, row.provenance);
                    });
                    ui.add(
                        egui::Label::new(RichText::new(row.help).small().color(theme.fg_muted))
                            .wrap(),
                    );
                    self.render_row_control_column(ui, theme, row, actions);
                }
            });
        paint_settings_hairline(ui, theme.hairline);
    }

    fn render_row_control_column(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        row: &SettingRow,
        actions: &mut Vec<UiAction>,
    ) {
        match &row.control {
            RowControl::Group | RowControl::ReadOnly => {
                ui.label(
                    RichText::new(format!("Effective: {}", row.effective))
                        .monospace()
                        .small()
                        .color(theme.fg_sec),
                );
            }
            RowControl::Bool { value } => {
                let mut current = *value;
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(row.editable, egui::Checkbox::new(&mut current, ""))
                        .changed()
                    {
                        actions.push(UiAction::SetFieldBool {
                            segments: row.segments.clone(),
                            value: current,
                        });
                    }
                    ui.label(
                        RichText::new(format!("Effective: {}", row.effective))
                            .monospace()
                            .small()
                            .color(theme.fg_sec),
                    );
                    if row.can_reset
                        && ui
                            .add(theme.quiet_button("Reset to default", false))
                            .clicked()
                    {
                        actions.push(UiAction::ResetField {
                            segments: row.segments.clone(),
                        });
                    }
                });
            }
            RowControl::Integer { value, .. } => {
                self.render_text_control(ui, theme, row, &value.to_string(), false, actions);
                render_effective_default_meta(ui, theme, &row.effective, &row.default_text);
            }
            RowControl::Float { value } => {
                self.render_text_control(ui, theme, row, &format!("{value:.2}"), false, actions);
                render_effective_default_meta(ui, theme, &row.effective, &row.default_text);
            }
            RowControl::Threshold { value } => {
                self.render_threshold_control(ui, theme, row, *value, actions);
                let preview = self.compaction_preview();
                let raw_tokens = value.resolve_raw(preview.context_window);
                let resolved_tokens = raw_tokens.min(preview.effective_input_budget);
                let resolved_note = if raw_tokens > preview.effective_input_budget
                    && preview.effective_input_budget > 0
                {
                    format!(
                        "{} tokens (capped to E = {})",
                        format_count(resolved_tokens),
                        format_count(preview.effective_input_budget)
                    )
                } else {
                    format!("{} tokens", format_count(resolved_tokens))
                };
                let effective = format!("{} ({resolved_note})", row.effective);
                render_effective_default_meta(ui, theme, &effective, &row.default_text);
            }
            RowControl::Text { value, multiline } => {
                self.render_text_control(ui, theme, row, value, *multiline, actions);
                render_effective_default_meta(ui, theme, &row.effective, &row.default_text);
            }
            RowControl::Url { value } => {
                self.render_text_control(ui, theme, row, value, false, actions);
                render_effective_default_meta(ui, theme, &row.effective, &row.default_text);
            }
            RowControl::StringList { values } => {
                let initial = values.join(", ");
                self.render_text_control(ui, theme, row, &initial, false, actions);
                render_effective_default_meta(ui, theme, &row.effective, &row.default_text);
            }
            RowControl::Enum { options, selected } => {
                let mut current = selected.clone();
                ui.horizontal_wrapped(|ui| {
                    ui.add_enabled_ui(row.editable, |ui| {
                        egui::ComboBox::from_id_salt(row.path.as_str())
                            .selected_text(current.clone())
                            .show_ui(ui, |ui| {
                                for option in options {
                                    if ui.selectable_label(&current == option, option).clicked() {
                                        current = option.clone();
                                    }
                                }
                            });
                    });
                    if row.can_reset
                        && ui
                            .add(theme.quiet_button("Reset to default", false))
                            .clicked()
                    {
                        actions.push(UiAction::ResetField {
                            segments: row.segments.clone(),
                        });
                    }
                });
                render_effective_default_meta(ui, theme, &row.effective, &row.default_text);
                if current != *selected {
                    actions.push(UiAction::SetFieldEnum {
                        segments: row.segments.clone(),
                        value: current,
                    });
                }
            }
            RowControl::ReasoningLevel { options, selected } => {
                let mut current = selected.clone();
                ui.horizontal_wrapped(|ui| {
                    ui.add_enabled_ui(row.editable, |ui| {
                        egui::ComboBox::from_id_salt(row.path.as_str())
                            .selected_text(if current.is_empty() {
                                "(model default)".to_owned()
                            } else {
                                current.clone()
                            })
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_label(current.is_empty(), "(model default)")
                                    .clicked()
                                {
                                    current.clear();
                                }
                                for option in options {
                                    if ui.selectable_label(&current == option, option).clicked() {
                                        current = option.clone();
                                    }
                                }
                            });
                    });
                    if row.can_reset
                        && ui
                            .add(theme.quiet_button("Reset to default", false))
                            .clicked()
                    {
                        actions.push(UiAction::ResetField {
                            segments: row.segments.clone(),
                        });
                    }
                });
                render_effective_default_meta(ui, theme, &row.effective, &row.default_text);
                if current != *selected {
                    actions.push(UiAction::SetFieldText {
                        segments: row.segments.clone(),
                        raw: current,
                    });
                }
            }
            RowControl::Choice { options, selected } => {
                let mut current = selected.clone();
                ui.horizontal_wrapped(|ui| {
                    ui.add_enabled_ui(row.editable, |ui| {
                        egui::ComboBox::from_id_salt(row.path.as_str())
                            .selected_text(current.clone())
                            .show_ui(ui, |ui| {
                                for option in options {
                                    if ui.selectable_label(&current == option, option).clicked() {
                                        current = option.clone();
                                    }
                                }
                            });
                    });
                    if row.can_reset
                        && ui
                            .add(theme.quiet_button("Reset to default", false))
                            .clicked()
                    {
                        actions.push(UiAction::ResetField {
                            segments: row.segments.clone(),
                        });
                    }
                });
                render_effective_default_meta(ui, theme, &row.effective, &row.default_text);
                if current != *selected {
                    actions.push(UiAction::SetFieldText {
                        segments: row.segments.clone(),
                        raw: current,
                    });
                }
            }
            RowControl::CredentialReference { display } => {
                self.render_credential_control(ui, theme, row, display, actions);
            }
        }
        if matches!(
            row.control,
            RowControl::Group | RowControl::ReadOnly | RowControl::Bool { .. }
        ) {
            ui.label(
                RichText::new(format!("Default: {}", row.default_text))
                    .small()
                    .color(theme.fg_muted),
            );
        }
        if let Some(reason) = &row.disabled_reason {
            ui.label(RichText::new(reason).small().color(theme.fg_muted));
        }
        if let Some(error) = &row.validation_error {
            ui.colored_label(theme.danger, error);
        }
        if let Some(warning) = &row.warning {
            ui.colored_label(theme.warn, warning);
        }
    }

    fn render_text_control(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        row: &SettingRow,
        initial: &str,
        multiline: bool,
        actions: &mut Vec<UiAction>,
    ) {
        let path = row.path.clone();
        let mut commit = false;
        ui.horizontal_wrapped(|ui| {
            {
                let draft = self
                    .drafts
                    .entry(path.clone())
                    .or_insert_with(|| initial.to_owned());
                let field_w = (ui.available_width() - if row.can_reset { 224.0 } else { 84.0 })
                    .clamp(128.0, 260.0);
                let response = if multiline {
                    ui.add_enabled(
                        row.editable,
                        egui::TextEdit::multiline(draft)
                            .desired_width(field_w)
                            .desired_rows(4),
                    )
                } else {
                    ui.add_enabled(
                        row.editable,
                        egui::TextEdit::singleline(draft).desired_width(field_w),
                    )
                };
                if response.changed() {
                    self.dirty_drafts.insert(path.clone());
                }
                if response.lost_focus() && self.dirty_drafts.contains(&path) {
                    self.dirty_drafts.remove(&path);
                    commit = true;
                }
            }
            if row.editable && ui.add(theme.secondary_button("Apply")).clicked() {
                commit = true;
            }
            if row.can_reset
                && ui
                    .add(theme.quiet_button("Reset to default", false))
                    .clicked()
            {
                actions.push(UiAction::ResetField {
                    segments: row.segments.clone(),
                });
            }
        });
        if commit {
            let raw = self.drafts.get(&path).cloned().unwrap_or_default();
            actions.push(UiAction::SetFieldText {
                segments: row.segments.clone(),
                raw,
            });
        }
    }

    fn render_threshold_control(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        row: &SettingRow,
        initial: CompactionThreshold,
        actions: &mut Vec<UiAction>,
    ) {
        let path = row.path.clone();
        let initial_text = initial.display_label();
        let mut commit = false;
        let mut focused_rect: Option<egui::Rect> = None;
        ui.horizontal_wrapped(|ui| {
            {
                let draft = self
                    .drafts
                    .entry(path.clone())
                    .or_insert_with(|| initial_text.clone());
                let field_w = (ui.available_width() - if row.can_reset { 224.0 } else { 84.0 })
                    .clamp(128.0, 260.0);
                let response = ui.add_enabled(
                    row.editable,
                    egui::TextEdit::singleline(draft)
                        .desired_width(field_w)
                        .hint_text("e.g. 40% or 400000"),
                );
                if response.has_focus() {
                    focused_rect = Some(response.rect);
                }
                if response.changed() {
                    self.dirty_drafts.insert(path.clone());
                }
                if response.lost_focus() && self.dirty_drafts.contains(&path) {
                    self.dirty_drafts.remove(&path);
                    commit = true;
                }
            }
            if row.editable && ui.add(theme.secondary_button("Apply")).clicked() {
                commit = true;
            }
            if row.can_reset
                && ui
                    .add(theme.quiet_button("Reset to default", false))
                    .clicked()
            {
                actions.push(UiAction::ResetField {
                    segments: row.segments.clone(),
                });
            }
        });
        if let Some(input_rect) = focused_rect {
            let draft_text = self.drafts.get(&path).cloned().unwrap_or(initial_text);
            let preview = self.compaction_preview();
            render_threshold_typing_tooltip(
                ui.ctx(),
                theme,
                &path,
                input_rect,
                &draft_text,
                preview.context_window,
                preview.effective_input_budget,
            );
        }
        if commit {
            let raw = self.drafts.get(&path).cloned().unwrap_or_default();
            actions.push(UiAction::SetFieldText {
                segments: row.segments.clone(),
                raw,
            });
        }
    }

    fn render_credential_control(
        &mut self,
        ui: &mut egui::Ui,
        theme: &HarutalTheme,
        row: &SettingRow,
        display: &CredentialDisplay,
        actions: &mut Vec<UiAction>,
    ) {
        let provider = row.segments.get(1).cloned().unwrap_or_default();
        let derived_env = derive_provider_env_var(&provider);
        let derived_cred = derive_provider_credential_name(&provider);
        let active_env_var = display.reference.strip_prefix("env:");
        let mut use_env = active_env_var.is_some();

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let checkbox = ui.add_enabled(
                row.editable,
                egui::Checkbox::new(&mut use_env, "Use environment variable"),
            );
            ui.label(
                RichText::new(derived_env.as_str())
                    .monospace()
                    .small()
                    .color(theme.accent),
            );
            if checkbox.changed() {
                let next_ref = if use_env {
                    format!("env:{derived_env}")
                } else {
                    format!("credential:{derived_cred}")
                };
                actions.push(UiAction::SetFieldText {
                    segments: row.segments.clone(),
                    raw: next_ref,
                });
            }
        });

        if use_env {
            let var_name = active_env_var.unwrap_or(derived_env.as_str());
            if let Some(error) = &display.preview_error {
                ui.colored_label(theme.danger, format!("Credential error: {error}"));
            } else if display.configured {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    egui::Frame::new()
                        .fill(theme.pos_soft)
                        .corner_radius(egui::CornerRadius::same(3))
                        .inner_margin(egui::Margin::symmetric(5, 1))
                        .show(ui, |ui| {
                            ui.label(RichText::new(var_name).monospace().small().color(theme.pos));
                        });
                    ui.label(
                        RichText::new("from environment")
                            .small()
                            .color(theme.fg_muted),
                    );
                    ui.label(
                        RichText::new(&display.masked)
                            .monospace()
                            .small()
                            .color(theme.fg_sec),
                    );
                });
            } else {
                ui.label(
                    RichText::new(format!("{var_name} is not set in the current environment."))
                        .small()
                        .color(theme.fg_muted),
                );
            }
            if var_name != derived_env.as_str() {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!("Custom env var `{var_name}` from config.toml."))
                            .small()
                            .color(theme.fg_muted),
                    );
                    if row.editable
                        && ui
                            .add(theme.quiet_button(format!("Use {derived_env}"), false))
                            .clicked()
                    {
                        actions.push(UiAction::SetFieldText {
                            segments: row.segments.clone(),
                            raw: format!("env:{derived_env}"),
                        });
                    }
                });
            }
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled(
                    row.editable,
                    egui::TextEdit::singleline(&mut self.credential_input)
                        .password(true)
                        .desired_width(190.0)
                        .hint_text("Enter API key…"),
                );
                if ui
                    .add_enabled(row.editable, theme.primary_button("Save key"))
                    .clicked()
                {
                    actions.push(UiAction::SaveCredential {
                        provider: provider.clone(),
                    });
                }
                if ui
                    .add_enabled(
                        row.editable && display.configured,
                        theme
                            .danger_outline_button("Clear")
                            .with_accessible_label("Clear stored key"),
                    )
                    .clicked()
                {
                    actions.push(UiAction::ClearCredential { provider });
                }
            });
            if let Some(error) = &display.preview_error {
                ui.colored_label(theme.danger, format!("Credential error: {error}"));
            } else if display.configured {
                let store_label = match display.source {
                    Some(CredentialSource::Keychain) => "OS keychain",
                    Some(CredentialSource::File) => "fallback file",
                    Some(CredentialSource::Env) => "environment",
                    None => "credential store",
                };
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    egui::Frame::new()
                        .fill(theme.code_bg)
                        .stroke(egui::Stroke::new(1.0, theme.hairline))
                        .corner_radius(egui::CornerRadius::same(3))
                        .inner_margin(egui::Margin::symmetric(5, 1))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(format!("Saved in {store_label}"))
                                    .small()
                                    .color(theme.fg_sec),
                            );
                        });
                    ui.label(
                        RichText::new(&display.masked)
                            .monospace()
                            .small()
                            .color(theme.fg_sec),
                    );
                });
            } else {
                ui.label(
                    RichText::new(
                        "No API key saved yet. Keys stay in the OS keychain (or 0600 fallback file), never in config.toml.",
                    )
                    .small()
                    .color(theme.fg_muted),
                );
            }
        }

        for warning in &display.warnings {
            ui.colored_label(theme.warn, credential_warning_text(warning));
        }
        if let Some(cleanup) = &display.stale_cleanup {
            match cleanup {
                FallbackCleanup::Removed { path } => {
                    ui.label(
                        RichText::new(format!(
                            "Stale fallback credential entry removed: {}",
                            path.display()
                        ))
                        .small()
                        .color(theme.fg_muted),
                    );
                }
                FallbackCleanup::Failed { path, error } => {
                    ui.colored_label(
                        theme.warn,
                        format!(
                            "Stale fallback cleanup failed for {}: {error}",
                            path.display()
                        ),
                    );
                }
                FallbackCleanup::NothingToRemove => {}
            }
        }
        if display.save_destination == Some(SaveDestination::FallbackFile)
            && let Some(path) = &display.fallback_path
        {
            ui.colored_label(
                theme.warn,
                format!(
                    "Saved to the unencrypted fallback credentials file {}.",
                    path.display()
                ),
            );
        }
    }

    fn render_confirmation(
        &self,
        ctx: &egui::Context,
        theme: &HarutalTheme,
        actions: &mut Vec<UiAction>,
    ) {
        let Some(pending) = &self.pending else {
            return;
        };
        let title = match pending.kind {
            ConfirmationKind::MidSessionSwitch => "Confirm mid-session settings change",
            ConfirmationKind::DangerFullAccess => "Enable danger-full-access?",
        };
        let confirm_label = match pending.kind {
            ConfirmationKind::MidSessionSwitch => "Switch anyway",
            ConfirmationKind::DangerFullAccess => "Enable danger-full-access",
        };
        egui::Modal::new(egui::Id::unique("settings-confirmation")).show(ctx, |ui| {
            ui.set_max_width(480.0);
            ui.spacing_mut().item_spacing.y = 10.0;
            ui.label(RichText::new(title).strong().size(15.0).color(theme.fg));
            ui.add(egui::Label::new(RichText::new(&pending.message).color(theme.fg_sec)).wrap());
            ui.horizontal(|ui| {
                let confirm_btn = match pending.kind {
                    ConfirmationKind::DangerFullAccess => theme.danger_button(confirm_label),
                    ConfirmationKind::MidSessionSwitch => theme.primary_button(confirm_label),
                };
                if ui.add(confirm_btn).clicked() {
                    actions.push(UiAction::ConfirmPending);
                }
                if ui.add(theme.secondary_button("Cancel")).clicked() {
                    actions.push(UiAction::CancelPending);
                }
            });
        });
    }

    fn apply_ui_action(&mut self, action: UiAction) {
        match action {
            UiAction::SelectTab(tab) => self.tab = tab,
            UiAction::SelectProvider(provider) => {
                let _ = self.select_provider(&provider);
            }
            UiAction::SelectModel(model) => {
                let _ = self.select_model(&model);
            }
            UiAction::SetFieldText { segments, raw } => {
                let refs = segment_refs(&segments);
                let _ = self.set_text_field(&refs, &raw);
            }
            UiAction::SetFieldBool { segments, value } => {
                let refs = segment_refs(&segments);
                let _ = self.set_field(&refs, SettingInput::Bool(value));
            }
            UiAction::SetFieldEnum { segments, value } => {
                let refs = segment_refs(&segments);
                let _ = self.set_field(&refs, SettingInput::Text(value));
            }
            UiAction::SetFieldList { segments, values } => {
                let refs = segment_refs(&segments);
                let outcome = self.set_field(&refs, SettingInput::List(values));
                if outcome == CommitOutcome::Applied {
                    let path = segments.join(".");
                    let prefix = format!("{path}#");
                    self.drafts.retain(|key, _| !key.starts_with(&prefix));
                    self.dirty_drafts.retain(|key| !key.starts_with(&prefix));
                }
            }
            UiAction::ResetField { segments } => {
                let refs = segment_refs(&segments);
                let _ = self.reset_field(&refs);
            }
            UiAction::SaveCredential { provider } => {
                let _ = self.save_credential(&provider);
            }
            UiAction::ClearCredential { provider } => {
                let _ = self.clear_credential(&provider);
            }
            UiAction::RefreshModels { provider } => {
                self.open_model_picker(&provider);
                if let Err(error) = self.start_refresh(&provider)
                    && !matches!(error, RefreshError::AlreadyRunning)
                {
                    self.field_errors
                        .insert(format!("providers.{provider}"), error.to_string());
                }
            }
            UiAction::TogglePickerModel { model } => {
                let _ = self.toggle_model_picker_selection(&model);
            }
            UiAction::ConfirmModelPicker => {
                let _ = self.confirm_model_picker();
            }
            UiAction::CloseModelPicker => self.close_model_picker(),
            UiAction::CancelRefresh => {
                let _ = self.cancel_model_refresh();
            }
            UiAction::ToggleAddProvider => {
                self.add_provider_open = !self.add_provider_open;
            }
            UiAction::AddProvider => {
                let draft = self.new_provider.clone();
                let _ = self.add_provider(&draft);
            }
            UiAction::DeleteProvider { provider } => {
                let _ = self.delete_provider(&provider);
            }
            UiAction::AddModel { provider } => {
                let model = self.new_model.clone();
                let _ = self.add_model(&provider, &model);
            }
            UiAction::RemoveModel { provider, model } => {
                let _ = self.remove_model(&provider, &model);
            }
            UiAction::ConfirmPending => {
                let _ = self.confirm_pending();
            }
            UiAction::CancelPending => self.cancel_pending(),
            UiAction::OpenLogs => self.request_open_logs(),
            UiAction::ReloadOsTheme => self.actions.push(SettingsAction::ReloadOsTheme),
            UiAction::ToggleTooltipLockMode => {
                self.actions.push(SettingsAction::ToggleTooltipLockMode);
            }
        }
    }
}

fn render_model_group_header(ui: &mut egui::Ui, theme: &HarutalTheme, title: &str) {
    ui.add_space(8.0);
    ui.label(RichText::new(title).small().strong().color(theme.fg_sec));
}

fn render_provenance_pill(ui: &mut egui::Ui, theme: &HarutalTheme, provenance: Provenance) {
    let label = provenance_label(provenance);
    let (fg, bg, border) = match provenance {
        Provenance::User => (theme.accent, theme.accent_soft, theme.border),
        Provenance::Discovered => (theme.pos, theme.pos_soft, theme.border),
        Provenance::Default => {
            ui.label(RichText::new(label).small().color(theme.fg_muted));
            return;
        }
    };
    theme.paint_pill(ui, label, fg, bg, border);
}

fn paint_settings_hairline(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), egui::Sense::hover());
    ui.painter().line_segment(
        [
            egui::pos2(rect.left(), rect.center().y),
            egui::pos2(rect.right(), rect.center().y),
        ],
        egui::Stroke::new(1.0, color),
    );
}

fn segment_refs(segments: &[String]) -> Vec<&str> {
    segments.iter().map(String::as_str).collect()
}

struct RowParts {
    segments: Vec<String>,
    path: String,
    provenance: Provenance,
    control: RowControl,
    effective: String,
    enabled: bool,
    disabled_reason: Option<String>,
    warning: Option<String>,
}

fn spec_for_segments(segments: &[&str]) -> Option<&'static SettingSpec> {
    schema::setting_specs().iter().find(|spec| {
        let template: Vec<&str> = spec.path.split('.').collect();
        template.len() == segments.len()
            && template.iter().zip(segments).all(|(expected, actual)| {
                if expected.starts_with('<') && expected.ends_with('>') {
                    !actual.is_empty()
                } else {
                    expected == actual
                }
            })
    })
}

fn apply_input(
    config: &mut ConfigV1,
    spec: &SettingSpec,
    segments: &[String],
    input: SettingInput,
    edits: &mut Vec<DocEdit>,
    refresh: &mut ProviderRefresh,
    discovered: Option<&DiscoveredModel>,
) -> Result<(), String> {
    match spec.section {
        SettingSection::Root => Err("configuration version is not editable".to_owned()),
        SettingSection::Agent => apply_agent_input(config, spec, segments, input, edits),
        SettingSection::Permissions => apply_permissions_input(config, input, edits),
        SettingSection::Compaction => apply_compaction_input(config, spec, input, edits),
        SettingSection::Limits => apply_limits_input(config, spec, input, edits),
        SettingSection::Provider => {
            apply_provider_input(config, spec, segments, input, edits, refresh)
        }
        SettingSection::Model | SettingSection::ModelReasoning => {
            apply_model_input(config, spec, segments, input, edits, discovered)
        }
    }
}

fn apply_agent_input(
    config: &mut ConfigV1,
    spec: &SettingSpec,
    segments: &[String],
    input: SettingInput,
    edits: &mut Vec<DocEdit>,
) -> Result<(), String> {
    match spec.key {
        "provider" => {
            let raw = input_text(input)?.trim().to_owned();
            let provider = ProviderId::try_new(raw)
                .map_err(|_error| "provider must not be empty".to_owned())?;
            let value = Value::from(provider.to_string());
            config.agent.provider = provider;
            edits.push(DocEdit::SetValue {
                segments: segments.to_vec(),
                value,
            });
        }
        "model" => {
            let raw = input_text(input)?.trim().to_owned();
            let model =
                ModelId::try_new(raw).map_err(|_error| "model must not be empty".to_owned())?;
            let value = Value::from(model.to_string());
            config.agent.model = model;
            edits.push(DocEdit::SetValue {
                segments: segments.to_vec(),
                value,
            });
        }
        "reasoning" => {
            let raw = input_text(input)?;
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                config.agent.reasoning = None;
                edits.push(DocEdit::Remove {
                    segments: segments.to_vec(),
                });
            } else {
                let level = ReasoningLevel::try_new(trimmed.to_owned())
                    .map_err(|_error| "reasoning level must not be empty".to_owned())?;
                let value = Value::from(level.to_string());
                config.agent.reasoning = Some(level);
                edits.push(DocEdit::SetValue {
                    segments: segments.to_vec(),
                    value,
                });
            }
        }
        "system_prompt" => {
            let raw = input_text(input)?;
            config.agent.system_prompt = raw.clone();
            edits.push(DocEdit::SetValue {
                segments: segments.to_vec(),
                value: Value::from(raw),
            });
        }
        "output_limit_tokens" => {
            let value = input_u64(input)?;
            let nonzero =
                NonZeroU64::new(value).ok_or_else(|| "must be greater than 0".to_owned())?;
            config.agent.output_limit_tokens = nonzero;
            edits.push(DocEdit::SetValue {
                segments: segments.to_vec(),
                value: integer_value(value)?,
            });
        }
        "max_steps_per_turn" => {
            let value = input_u64(input)?;
            let value = u32::try_from(value).map_err(|_error| "value is too large".to_owned())?;
            let nonzero =
                NonZeroU32::new(value).ok_or_else(|| "must be greater than 0".to_owned())?;
            config.agent.max_steps_per_turn = nonzero;
            edits.push(DocEdit::SetValue {
                segments: segments.to_vec(),
                value: integer_value(u64::from(value))?,
            });
        }
        _ => return Err(format!("unsupported agent setting `{}`", spec.path)),
    }
    Ok(())
}

fn apply_permissions_input(
    config: &mut ConfigV1,
    input: SettingInput,
    edits: &mut Vec<DocEdit>,
) -> Result<(), String> {
    let raw = input_text(input)?;
    let mode = parse_permission_mode(raw.trim())
        .ok_or_else(|| "must be read-only, workspace-write, or danger-full-access".to_owned())?;
    config.permissions.mode = mode;
    edits.push(DocEdit::SetValue {
        segments: vec!["permissions".to_owned(), "mode".to_owned()],
        value: Value::from(permission_mode_str(mode).to_owned()),
    });
    Ok(())
}

fn apply_compaction_input(
    config: &mut ConfigV1,
    spec: &SettingSpec,
    input: SettingInput,
    edits: &mut Vec<DocEdit>,
) -> Result<(), String> {
    let segments = vec!["compaction".to_owned(), spec.key.to_owned()];
    match spec.key {
        "auto" => {
            let value = input_bool(input)?;
            config.compaction.auto = value;
            edits.push(DocEdit::SetValue {
                segments,
                value: Value::from(value),
            });
        }
        "reminder_ratio" => {
            let value = threshold_value(input)?;
            config.compaction.reminder_ratio = value;
            edits.push(DocEdit::SetValue {
                segments,
                value: threshold_toml_value(value)?,
            });
        }
        "hard_push_ratio" => {
            let value = threshold_value(input)?;
            config.compaction.hard_push_ratio = value;
            edits.push(DocEdit::SetValue {
                segments,
                value: threshold_toml_value(value)?,
            });
        }
        "enforce_ratio" => {
            let value = threshold_value(input)?;
            config.compaction.enforce_ratio = value;
            edits.push(DocEdit::SetValue {
                segments,
                value: threshold_toml_value(value)?,
            });
        }
        "complete_ratio" => {
            let value = threshold_value(input)?;
            config.compaction.complete_ratio = value;
            edits.push(DocEdit::SetValue {
                segments,
                value: threshold_toml_value(value)?,
            });
        }
        "retain_ratio" => {
            let value = ratio_value(input)?;
            config.compaction.retain_ratio = value;
            edits.push(DocEdit::SetValue {
                segments,
                value: Value::from(value.get()),
            });
        }
        "safety_margin_tokens" => {
            let value = input_u64(input)?;
            config.compaction.safety_margin_tokens = value;
            edits.push(DocEdit::SetValue {
                segments,
                value: integer_value(value)?,
            });
        }
        "max_summary_chars" => {
            let value = input_u64(input)?;
            let nonzero =
                NonZeroU64::new(value).ok_or_else(|| "must be greater than 0".to_owned())?;
            config.compaction.max_summary_chars = nonzero;
            edits.push(DocEdit::SetValue {
                segments,
                value: integer_value(value)?,
            });
        }
        "reminder_interval_tokens" => {
            let value = input_u64(input)?;
            config.compaction.reminder_interval_tokens = value;
            edits.push(DocEdit::SetValue {
                segments,
                value: integer_value(value)?,
            });
        }
        _ => return Err(format!("unsupported compaction setting `{}`", spec.path)),
    }
    Ok(())
}

fn apply_limits_input(
    config: &mut ConfigV1,
    spec: &SettingSpec,
    input: SettingInput,
    edits: &mut Vec<DocEdit>,
) -> Result<(), String> {
    let value = input_u64(input)?;
    let segments = vec!["limits".to_owned(), spec.key.to_owned()];
    match spec.key {
        "program_timeout_ms" => config.limits.program_timeout_ms = value,
        "max_timeout_ms" => config.limits.max_timeout_ms = value,
        "max_output_bytes" => config.limits.max_output_bytes = value,
        "max_memory_mb" => config.limits.max_memory_mb = value,
        "max_tool_calls" => {
            config.limits.max_tool_calls =
                u32::try_from(value).map_err(|_error| "value is too large".to_owned())?;
        }
        "shell_timeout_ms" => config.limits.shell_timeout_ms = value,
        "max_shell_output_bytes" => config.limits.max_shell_output_bytes = value,
        "max_image_bytes" => config.limits.max_image_bytes = value,
        "max_images_per_message" => {
            config.limits.max_images_per_message =
                u32::try_from(value).map_err(|_error| "value is too large".to_owned())?;
        }
        "max_message_image_bytes" => config.limits.max_message_image_bytes = value,
        _ => return Err(format!("unsupported limit setting `{}`", spec.path)),
    }
    edits.push(DocEdit::SetValue {
        segments,
        value: integer_value(value)?,
    });
    Ok(())
}

fn apply_provider_input(
    config: &mut ConfigV1,
    spec: &SettingSpec,
    segments: &[String],
    input: SettingInput,
    edits: &mut Vec<DocEdit>,
    refresh: &mut ProviderRefresh,
) -> Result<(), String> {
    let provider_id = provider_id_from_segment(segments)?;
    let Some(provider) = config.providers.get_mut(&provider_id) else {
        return Err(format!("provider `{provider_id}` is not configured"));
    };
    match spec.key {
        "display_name" => {
            let raw = input_text(input)?;
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                provider.display_name.clear();
                edits.push(DocEdit::Remove {
                    segments: segments.to_vec(),
                });
            } else {
                provider.display_name = trimmed.to_owned();
                edits.push(DocEdit::SetValue {
                    segments: segments.to_vec(),
                    value: Value::from(trimmed.to_owned()),
                });
            }
        }
        "base_url" => {
            let raw = input_text(input)?;
            let base_url = BaseUrl::parse(raw.trim()).map_err(|error| error.to_string())?;
            let normalized = base_url.as_str().to_owned();
            provider.base_url = base_url;
            edits.push(DocEdit::SetValue {
                segments: segments.to_vec(),
                value: Value::from(normalized),
            });
            *refresh = ProviderRefresh::Origin(provider_id);
        }
        "api" => {
            let raw = input_text(input)?;
            let api = parse_api(raw.trim())
                .ok_or_else(|| "must be responses or chat_completions".to_owned())?;
            provider.api = api;
            edits.push(DocEdit::SetValue {
                segments: segments.to_vec(),
                value: Value::from(api.to_string()),
            });
            if api == ApiProtocol::ChatCompletions && provider.response_state.is_responses_only() {
                provider.response_state = ResponseState::Stateless;
                edits.push(DocEdit::SetValue {
                    segments: vec![
                        "providers".to_owned(),
                        provider_id.to_string(),
                        "response_state".to_owned(),
                    ],
                    value: Value::from("stateless".to_owned()),
                });
            }
            *refresh = ProviderRefresh::Origin(provider_id);
        }
        "response_state" => {
            let raw = input_text(input)?;
            let state = parse_response_state(raw.trim())
                .ok_or_else(|| "must be autodetect, stateless, or stateful".to_owned())?;
            if state.is_responses_only() && provider.api != ApiProtocol::Responses {
                return Err(
                    "stateful is accepted only when api = \"responses\"; Chat Completions is always stateless"
                        .to_owned(),
                );
            }
            provider.response_state = state;
            edits.push(DocEdit::SetValue {
                segments: segments.to_vec(),
                value: Value::from(state.as_str().to_owned()),
            });
        }
        "credential" => {
            let raw = input_text(input)?;
            let credential = CredentialRef::parse(raw.trim()).map_err(|error| error.to_string())?;
            provider.credential = credential;
            edits.push(DocEdit::SetValue {
                segments: segments.to_vec(),
                value: Value::from(provider.credential.to_string()),
            });
            *refresh = ProviderRefresh::Credential(provider_id);
        }
        "timeout_ms" => {
            let value = input_u64(input)?;
            provider.timeout_ms = value;
            edits.push(DocEdit::SetValue {
                segments: segments.to_vec(),
                value: integer_value(value)?,
            });
        }
        "max_retries" => {
            let value = input_u64(input)?;
            let value = u32::try_from(value).map_err(|_error| "value is too large".to_owned())?;
            provider.max_retries = value;
            edits.push(DocEdit::SetValue {
                segments: segments.to_vec(),
                value: integer_value(u64::from(value))?,
            });
        }
        "prompt_cache_key" => {
            let value = input_bool(input)?;
            provider.prompt_cache_key = value;
            edits.push(DocEdit::SetValue {
                segments: segments.to_vec(),
                value: Value::from(value),
            });
        }
        "models" => return Err("model overrides are edited in the model list".to_owned()),
        _ => return Err(format!("unsupported provider setting `{}`", spec.path)),
    }
    Ok(())
}

fn apply_model_input(
    config: &mut ConfigV1,
    spec: &SettingSpec,
    segments: &[String],
    input: SettingInput,
    edits: &mut Vec<DocEdit>,
    discovered: Option<&DiscoveredModel>,
) -> Result<(), String> {
    let provider_id = provider_id_from_segment(segments)?;
    let model_id = model_id_from_segment(segments)?;
    if !config.providers.contains_key(&provider_id) {
        return Err(format!("provider `{provider_id}` is not configured"));
    }
    if spec.section == SettingSection::ModelReasoning {
        let existing = config
            .providers
            .get(&provider_id)
            .and_then(|provider| provider.models.get(&model_id))
            .and_then(|model| model.reasoning.clone());
        let base = match existing {
            Some(capability) => capability,
            None => match discovered {
                Some(model) => model
                    .reasoning
                    .clone()
                    .unwrap_or(ReasoningCapability::Unsupported),
                None => ReasoningCapability::Unsupported,
            },
        };
        let capability = apply_reasoning_input(spec, &base, input)?;
        capability.validate().map_err(|error| error.to_string())?;
        let Some(provider) = config.providers.get_mut(&provider_id) else {
            return Err(format!("provider `{provider_id}` is not configured"));
        };
        let model = provider.models.entry(model_id.clone()).or_default();
        model.reasoning = Some(capability.clone());
        let mut reasoning_segments = segments.to_vec();
        reasoning_segments.pop();
        edits.push(DocEdit::SetTable {
            segments: reasoning_segments,
            table: reasoning_table(&capability),
        });
        return Ok(());
    }
    let Some(provider) = config.providers.get_mut(&provider_id) else {
        return Err(format!("provider `{provider_id}` is not configured"));
    };
    let model = provider.models.entry(model_id).or_default();
    match spec.key {
        "context_window" => {
            let value = input_u64(input)?;
            let nonzero =
                NonZeroU64::new(value).ok_or_else(|| "must be greater than 0".to_owned())?;
            model.context_window = Some(nonzero);
            edits.push(DocEdit::SetValue {
                segments: segments.to_vec(),
                value: integer_value(value)?,
            });
        }
        "max_output_tokens" => {
            let value = input_u64(input)?;
            let nonzero =
                NonZeroU64::new(value).ok_or_else(|| "must be greater than 0".to_owned())?;
            model.max_output_tokens = Some(nonzero);
            edits.push(DocEdit::SetValue {
                segments: segments.to_vec(),
                value: integer_value(value)?,
            });
        }
        "tool_calling" => {
            let value = input_bool(input)?;
            model.tool_calling = Some(value);
            edits.push(DocEdit::SetValue {
                segments: segments.to_vec(),
                value: Value::from(value),
            });
        }
        "image_input" => {
            let value = input_bool(input)?;
            model.image_input = Some(value);
            edits.push(DocEdit::SetValue {
                segments: segments.to_vec(),
                value: Value::from(value),
            });
        }
        "reasoning_replay" => {
            let value = input_bool(input)?;
            model.reasoning_replay = Some(value);
            edits.push(DocEdit::SetValue {
                segments: segments.to_vec(),
                value: Value::from(value),
            });
        }
        "reasoning" => {
            return Err(
                "reasoning capability is edited through its supported, levels, and default fields"
                    .to_owned(),
            );
        }
        _ => return Err(format!("unsupported model setting `{}`", spec.path)),
    }
    Ok(())
}

fn apply_reasoning_input(
    spec: &SettingSpec,
    base: &ReasoningCapability,
    input: SettingInput,
) -> Result<ReasoningCapability, String> {
    match spec.key {
        "supported" => {
            let supported = input_bool(input)?;
            if !supported {
                return Ok(ReasoningCapability::Unsupported);
            }
            match base {
                ReasoningCapability::Supported { levels, default } if !levels.is_empty() => {
                    Ok(ReasoningCapability::Supported {
                        levels: levels.clone(),
                        default: default.clone(),
                    })
                }
                _ => Err("reasoning levels must not be empty; add at least one level".to_owned()),
            }
        }
        "levels" => {
            let raw = input_list(input)?;
            let mut levels = Vec::new();
            for item in raw {
                let trimmed = item.trim();
                if trimmed.is_empty() {
                    continue;
                }
                levels.push(
                    ReasoningLevel::try_new(trimmed.to_owned())
                        .map_err(|_error| "reasoning level must not be empty".to_owned())?,
                );
            }
            if levels.is_empty() {
                return Err("reasoning levels must not be empty".to_owned());
            }
            let default = match base {
                ReasoningCapability::Supported { default, .. } => {
                    default.clone().filter(|level| levels.contains(level))
                }
                ReasoningCapability::Unsupported => None,
            };
            Ok(ReasoningCapability::Supported { levels, default })
        }
        "default" => {
            let raw = input_text(input)?;
            let trimmed = raw.trim();
            let levels = base.levels().to_vec();
            if levels.is_empty() {
                return Err("reasoning levels must not be empty".to_owned());
            }
            let default = if trimmed.is_empty() {
                None
            } else {
                let level = ReasoningLevel::try_new(trimmed.to_owned())
                    .map_err(|_error| "default reasoning level must not be empty".to_owned())?;
                if !levels.contains(&level) {
                    return Err("must be one of reasoning.levels".to_owned());
                }
                Some(level)
            };
            Ok(ReasoningCapability::Supported { levels, default })
        }
        _ => Err("unsupported reasoning setting".to_owned()),
    }
}

fn apply_reset(
    config: &mut ConfigV1,
    spec: &SettingSpec,
    segments: &[String],
    edits: &mut Vec<DocEdit>,
    refresh: &mut ProviderRefresh,
) -> Result<(), String> {
    match spec.section {
        SettingSection::Root => Err("configuration version cannot be reset".to_owned()),
        SettingSection::Agent => {
            match spec.key {
                "provider" => {
                    config.agent.provider =
                        ProviderId::try_new(schema::DEFAULT_AGENT_PROVIDER.to_owned())
                            .map_err(|_error| "invalid default provider".to_owned())?;
                }
                "model" => {
                    config.agent.model = ModelId::try_new(schema::DEFAULT_AGENT_MODEL.to_owned())
                        .map_err(|_error| "invalid default model".to_owned())?;
                }
                "reasoning" => config.agent.reasoning = None,
                "system_prompt" => {
                    config.agent.system_prompt = schema::DEFAULT_SYSTEM_PROMPT.to_owned();
                }
                "output_limit_tokens" => {
                    config.agent.output_limit_tokens = NonZeroU64::new(DEFAULT_OUTPUT_LIMIT_TOKENS)
                        .ok_or_else(|| "invalid default output limit".to_owned())?;
                }
                "max_steps_per_turn" => {
                    config.agent.max_steps_per_turn =
                        NonZeroU32::new(schema::DEFAULT_MAX_STEPS_PER_TURN)
                            .ok_or_else(|| "invalid default max steps".to_owned())?;
                }
                _ => return Err(format!("unsupported agent setting `{}`", spec.path)),
            }
            edits.push(DocEdit::Remove {
                segments: segments.to_vec(),
            });
            Ok(())
        }
        SettingSection::Permissions => {
            config.permissions.mode = PermissionMode::WorkspaceWrite;
            edits.push(DocEdit::Remove {
                segments: segments.to_vec(),
            });
            Ok(())
        }
        SettingSection::Compaction => {
            let defaults = harutal_config::schema::CompactionConfig::default();
            match spec.key {
                "auto" => config.compaction.auto = defaults.auto,
                "reminder_ratio" => config.compaction.reminder_ratio = defaults.reminder_ratio,
                "hard_push_ratio" => config.compaction.hard_push_ratio = defaults.hard_push_ratio,
                "enforce_ratio" => config.compaction.enforce_ratio = defaults.enforce_ratio,
                "complete_ratio" => config.compaction.complete_ratio = defaults.complete_ratio,
                "retain_ratio" => config.compaction.retain_ratio = defaults.retain_ratio,
                "safety_margin_tokens" => {
                    config.compaction.safety_margin_tokens = defaults.safety_margin_tokens;
                }
                "max_summary_chars" => {
                    config.compaction.max_summary_chars = defaults.max_summary_chars;
                }
                "reminder_interval_tokens" => {
                    config.compaction.reminder_interval_tokens = defaults.reminder_interval_tokens;
                }
                _ => return Err(format!("unsupported compaction setting `{}`", spec.path)),
            }
            edits.push(DocEdit::Remove {
                segments: segments.to_vec(),
            });
            Ok(())
        }
        SettingSection::Limits => {
            let defaults = harutal_config::schema::LimitsConfig::default();
            match spec.key {
                "program_timeout_ms" => {
                    config.limits.program_timeout_ms = defaults.program_timeout_ms;
                }
                "max_timeout_ms" => {
                    config.limits.max_timeout_ms = defaults.max_timeout_ms;
                }
                "max_output_bytes" => {
                    config.limits.max_output_bytes = defaults.max_output_bytes;
                }
                "max_memory_mb" => {
                    config.limits.max_memory_mb = defaults.max_memory_mb;
                }
                "max_tool_calls" => {
                    config.limits.max_tool_calls = defaults.max_tool_calls;
                }
                "shell_timeout_ms" => {
                    config.limits.shell_timeout_ms = defaults.shell_timeout_ms;
                }
                "max_shell_output_bytes" => {
                    config.limits.max_shell_output_bytes = defaults.max_shell_output_bytes;
                }
                "max_image_bytes" => {
                    config.limits.max_image_bytes = defaults.max_image_bytes;
                }
                "max_images_per_message" => {
                    config.limits.max_images_per_message = defaults.max_images_per_message;
                }
                "max_message_image_bytes" => {
                    config.limits.max_message_image_bytes = defaults.max_message_image_bytes;
                }
                _ => return Err(format!("unsupported limit setting `{}`", spec.path)),
            }
            edits.push(DocEdit::Remove {
                segments: segments.to_vec(),
            });
            Ok(())
        }
        SettingSection::Provider => {
            let provider_id = provider_id_from_segment(segments)?;
            let Some(provider) = config.providers.get_mut(&provider_id) else {
                return Err(format!("provider `{provider_id}` is not configured"));
            };
            match spec.key {
                "display_name" => provider.display_name.clear(),
                "api" => {
                    provider.api = ApiProtocol::Responses;
                    *refresh = ProviderRefresh::Origin(provider_id);
                }
                "response_state" => provider.response_state = ResponseState::default(),
                "timeout_ms" => provider.timeout_ms = schema::DEFAULT_PROVIDER_TIMEOUT_MS,
                "max_retries" => provider.max_retries = schema::DEFAULT_MAX_RETRIES,
                "prompt_cache_key" => provider.prompt_cache_key = false,
                "base_url" | "credential" => {
                    return Err("required setting has no default to reset to".to_owned());
                }
                "models" => return Err("model overrides are edited in the model list".to_owned()),
                _ => return Err(format!("unsupported provider setting `{}`", spec.path)),
            }
            edits.push(DocEdit::Remove {
                segments: segments.to_vec(),
            });
            Ok(())
        }
        SettingSection::Model => {
            let provider_id = provider_id_from_segment(segments)?;
            let model_id = model_id_from_segment(segments)?;
            let Some(provider) = config.providers.get_mut(&provider_id) else {
                return Err(format!("provider `{provider_id}` is not configured"));
            };
            let Some(model) = provider.models.get_mut(&model_id) else {
                return Ok(());
            };
            match spec.key {
                "context_window" => model.context_window = None,
                "max_output_tokens" => model.max_output_tokens = None,
                "tool_calling" => model.tool_calling = None,
                "image_input" => model.image_input = None,
                "reasoning_replay" => model.reasoning_replay = None,
                "reasoning" => {
                    return Err("reasoning capability is edited through its supported, levels, and default fields".to_owned());
                }
                _ => return Err(format!("unsupported model setting `{}`", spec.path)),
            }
            edits.push(DocEdit::Remove {
                segments: segments.to_vec(),
            });
            Ok(())
        }
        SettingSection::ModelReasoning => {
            let provider_id = provider_id_from_segment(segments)?;
            let model_id = model_id_from_segment(segments)?;
            let Some(provider) = config.providers.get_mut(&provider_id) else {
                return Err(format!("provider `{provider_id}` is not configured"));
            };
            if let Some(model) = provider.models.get_mut(&model_id) {
                model.reasoning = None;
            }
            let mut reasoning_segments = segments.to_vec();
            reasoning_segments.pop();
            edits.push(DocEdit::Remove {
                segments: reasoning_segments,
            });
            Ok(())
        }
    }
}

fn provider_id_from_segment(segments: &[String]) -> Result<ProviderId, String> {
    let raw = segments
        .get(1)
        .ok_or_else(|| "missing provider id".to_owned())?;
    ProviderId::try_new(raw.clone()).map_err(|_error| "provider id must not be empty".to_owned())
}

fn model_id_from_segment(segments: &[String]) -> Result<ModelId, String> {
    let raw = segments
        .get(3)
        .ok_or_else(|| "missing model id".to_owned())?;
    ModelId::try_new(raw.clone()).map_err(|_error| "model id must not be empty".to_owned())
}

fn input_text(input: SettingInput) -> Result<String, String> {
    match input {
        SettingInput::Text(value) => Ok(value),
        _ => Err("expected a text value".to_owned()),
    }
}

fn input_bool(input: SettingInput) -> Result<bool, String> {
    match input {
        SettingInput::Bool(value) => Ok(value),
        other => {
            drop(other);
            Err("expected a boolean value".to_owned())
        }
    }
}

fn input_u64(input: SettingInput) -> Result<u64, String> {
    match input {
        SettingInput::Integer(value) => Ok(value),
        other => {
            drop(other);
            Err("expected an integer value".to_owned())
        }
    }
}

fn input_list(input: SettingInput) -> Result<Vec<String>, String> {
    match input {
        SettingInput::List(values) => Ok(values),
        _ => Err("expected a list value".to_owned()),
    }
}

fn ratio_value(input: SettingInput) -> Result<Ratio, String> {
    let value = match input {
        SettingInput::Float(value) => value,
        SettingInput::Integer(value) => value as f64,
        other => {
            drop(other);
            return Err("expected a number".to_owned());
        }
    };
    Ratio::try_new(value).map_err(|_error| "must be finite and strictly between 0 and 1".to_owned())
}

fn threshold_value(input: SettingInput) -> Result<CompactionThreshold, String> {
    match input {
        SettingInput::Float(value) => CompactionThreshold::ratio(value)
            .map_err(|_error| "ratio must be finite and strictly between 0 and 1".to_owned()),
        SettingInput::Integer(value) => NonZeroU64::new(value)
            .map(CompactionThreshold::Tokens)
            .ok_or_else(|| "token threshold must be greater than 0".to_owned()),
        SettingInput::Text(raw) => CompactionThreshold::parse(&raw),
        other => {
            drop(other);
            Err(
                "enter a percentage like 40% (or 0.40), or an exact token count like 400000"
                    .to_owned(),
            )
        }
    }
}

fn threshold_toml_value(value: CompactionThreshold) -> Result<Value, String> {
    match value {
        CompactionThreshold::Ratio(ratio) => Ok(Value::from(ratio.get())),
        CompactionThreshold::Tokens(tokens) => integer_value(tokens.get()),
    }
}

fn render_threshold_typing_tooltip(
    ctx: &egui::Context,
    theme: &HarutalTheme,
    path: &str,
    input_rect: egui::Rect,
    draft: &str,
    context_window: u64,
    effective_input_budget: u64,
) {
    let screen = ctx.content_rect();
    let tip_w = 340.0_f32.min((screen.width() - 24.0).max(220.0));
    let height_key = egui::Id::unique(("harutal_threshold_tip_h", path));
    let prev_h = ctx.data(|d| d.get_temp::<f32>(height_key).unwrap_or(84.0));
    let left = input_rect
        .left()
        .min((screen.right() - tip_w - 12.0).max(screen.left() + 12.0))
        .max(screen.left() + 12.0);
    // Position directly ABOVE the focused threshold input (fall below only if clipped at top).
    let above_top = input_rect.top() - prev_h - 6.0;
    let top = if above_top >= screen.top() + 8.0 {
        above_top
    } else {
        (input_rect.bottom() + 6.0).min((screen.bottom() - prev_h - 8.0).max(screen.top() + 8.0))
    };

    let area_resp = egui::Area::new(egui::Id::unique(("harutal_threshold_tip", path)))
        .order(egui::Order::Tooltip)
        .fixed_pos(egui::pos2(left, top))
        .interactable(false)
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(theme.tip_bg)
                .stroke(egui::Stroke::new(1.0, theme.accent))
                .corner_radius(egui::CornerRadius::same(CORNER_RADIUS_PX))
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_min_width(tip_w - 20.0);
                    ui.set_max_width(tip_w - 20.0);
                    ui.spacing_mut().item_spacing.y = 4.0;
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "Enter % (or 0.xx) for a fraction of model context W, or a regular number for exact input tokens.",
                            )
                            .small()
                            .color(theme.tip_fg),
                        )
                        .wrap(),
                    );
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.label(RichText::new("Examples:").small().color(theme.fg_muted));
                        for sample in ["40%", "0.40", "400000"] {
                            egui::Frame::new()
                                .fill(theme.code_bg)
                                .stroke(egui::Stroke::new(1.0, theme.hairline))
                                .corner_radius(egui::CornerRadius::same(3))
                                .inner_margin(egui::Margin::symmetric(5, 1))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(sample)
                                            .monospace()
                                            .small()
                                            .color(theme.tip_fg),
                                    );
                                });
                        }
                    });
                    match CompactionThreshold::parse(draft) {
                        Ok(CompactionThreshold::Ratio(ratio)) => {
                            let raw_tokens =
                                CompactionThreshold::Ratio(ratio).resolve_raw(context_window);
                            let cap_suffix = if effective_input_budget > 0
                                && raw_tokens > effective_input_budget
                            {
                                format!(
                                    " (capped to live budget E = {})",
                                    format_count(effective_input_budget)
                                )
                            } else {
                                String::new()
                            };
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!(
                                        "→ {} of {} = {} tokens{cap_suffix}",
                                        CompactionThreshold::Ratio(ratio).display_label(),
                                        format_count(context_window),
                                        format_count(raw_tokens),
                                    ))
                                    .monospace()
                                    .small()
                                    .color(theme.accent),
                                )
                                .wrap(),
                            );
                        }
                        Ok(CompactionThreshold::Tokens(tokens)) => {
                            let n = tokens.get();
                            let pct = n as f64 / context_window.max(1) as f64 * 100.0;
                            let cap_suffix =
                                if effective_input_budget > 0 && n > effective_input_budget {
                                    format!(
                                        " (capped to live budget E = {})",
                                        format_count(effective_input_budget)
                                    )
                                } else {
                                    String::new()
                                };
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!(
                                        "→ {} tokens ({pct:.1}% of {}){cap_suffix}",
                                        format_count(n),
                                        format_count(context_window),
                                    ))
                                    .monospace()
                                    .small()
                                    .color(theme.accent),
                                )
                                .wrap(),
                            );
                        }
                        Err(err) => {
                            ui.add(
                                egui::Label::new(RichText::new(err).small().color(theme.danger))
                                    .wrap(),
                            );
                        }
                    }
                });
        });

    let measured_h = area_resp.response.rect.height();
    if (measured_h - prev_h).abs() > 1.0 && measured_h > 10.0 {
        ctx.data_mut(|d| d.insert_temp(height_key, measured_h));
        ctx.request_discard("threshold typing tooltip height");
    }
}

fn integer_value(value: u64) -> Result<Value, String> {
    i64::try_from(value)
        .map(Value::from)
        .map_err(|_error| "value is too large".to_owned())
}

fn parse_bool(raw: &str) -> Option<bool> {
    match raw {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn parse_api(raw: &str) -> Option<ApiProtocol> {
    match raw {
        "responses" => Some(ApiProtocol::Responses),
        "chat_completions" => Some(ApiProtocol::ChatCompletions),
        _ => None,
    }
}

fn parse_response_state(raw: &str) -> Option<ResponseState> {
    match raw {
        "autodetect" => Some(ResponseState::Autodetect),
        "stateless" => Some(ResponseState::Stateless),
        "stateful" => Some(ResponseState::Stateful),
        _ => None,
    }
}

fn parse_permission_mode(raw: &str) -> Option<PermissionMode> {
    match raw {
        "read-only" => Some(PermissionMode::ReadOnly),
        "workspace-write" => Some(PermissionMode::WorkspaceWrite),
        "danger-full-access" => Some(PermissionMode::DangerFullAccess),
        _ => None,
    }
}

fn permission_mode_str(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::ReadOnly => "read-only",
        PermissionMode::WorkspaceWrite => "workspace-write",
        PermissionMode::DangerFullAccess => "danger-full-access",
    }
}

fn provider_table(provider: &ProviderConfig) -> Table {
    let mut table = Table::new();
    if !provider.display_name.is_empty() {
        table.insert(
            "display_name",
            Item::Value(Value::from(provider.display_name.clone())),
        );
    }
    table.insert(
        "base_url",
        Item::Value(Value::from(provider.base_url.as_str().to_owned())),
    );
    if provider.api != ApiProtocol::Responses {
        table.insert("api", Item::Value(Value::from(provider.api.to_string())));
    }
    if provider.response_state != ResponseState::default() {
        table.insert(
            "response_state",
            Item::Value(Value::from(provider.response_state.as_str().to_owned())),
        );
    }
    table.insert(
        "credential",
        Item::Value(Value::from(provider.credential.to_string())),
    );
    if provider.timeout_ms != schema::DEFAULT_PROVIDER_TIMEOUT_MS
        && let Ok(timeout) = i64::try_from(provider.timeout_ms)
    {
        table.insert("timeout_ms", Item::Value(Value::from(timeout)));
    }
    if provider.max_retries != schema::DEFAULT_MAX_RETRIES {
        table.insert(
            "max_retries",
            Item::Value(Value::from(i64::from(provider.max_retries))),
        );
    }
    if provider.prompt_cache_key {
        table.insert("prompt_cache_key", Item::Value(Value::from(true)));
    }
    table
}

fn reasoning_table(capability: &ReasoningCapability) -> Table {
    let mut table = Table::new();
    match capability {
        ReasoningCapability::Unsupported => {
            table.insert("supported", Item::Value(Value::from(false)));
        }
        ReasoningCapability::Supported { levels, default } => {
            table.insert("supported", Item::Value(Value::from(true)));
            let mut array = Array::new();
            for level in levels {
                array.push(level.to_string());
            }
            table.insert("levels", Item::Value(Value::Array(array)));
            if let Some(default) = default {
                table.insert("default", Item::Value(Value::from(default.to_string())));
            }
        }
    }
    table
}

fn apply_doc_edits(store: &ConfigStore, edits: &[DocEdit]) -> Result<LoadedConfig, ConfigError> {
    store.edit(|document| {
        for edit in edits {
            apply_doc_edit(document, edit)?;
        }
        Ok(())
    })
}

fn apply_doc_edit(document: &mut DocumentMut, edit: &DocEdit) -> Result<(), ConfigError> {
    match edit {
        DocEdit::SetValue { segments, value } => {
            let Some((last, parents)) = segments.split_last() else {
                return Err(ConfigError::Edit {
                    path: String::new(),
                    message: "setting path must not be empty".to_owned(),
                });
            };
            let parent = ensure_table_like(document.as_table_mut(), parents)?;
            set_value_preserving_decor(parent, last, value.clone());
        }
        DocEdit::SetTable { segments, table } => {
            let Some((last, parents)) = segments.split_last() else {
                return Err(ConfigError::Edit {
                    path: String::new(),
                    message: "setting path must not be empty".to_owned(),
                });
            };
            let parent = ensure_table_like(document.as_table_mut(), parents)?;
            let existing_is_table = matches!(
                parent.get(last),
                Some(existing) if existing.as_table_like().is_some()
            );
            if existing_is_table {
                if let Some(existing) = parent.get_mut(last).and_then(Item::as_table_like_mut) {
                    merge_table_like(existing, table, segments);
                }
            } else {
                parent.insert(last, Item::Table(table.clone()));
            }
        }
        DocEdit::Remove { segments } => {
            let Some((last, parents)) = segments.split_last() else {
                return Err(ConfigError::Edit {
                    path: String::new(),
                    message: "setting path must not be empty".to_owned(),
                });
            };
            if let Some(parent) = lookup_table_like_mut(document.as_table_mut(), parents) {
                parent.remove(last);
            }
        }
    }
    Ok(())
}

fn ensure_table_like<'a>(
    table: &'a mut dyn TableLike,
    segments: &[String],
) -> Result<&'a mut dyn TableLike, ConfigError> {
    let Some((first, rest)) = segments.split_first() else {
        return Ok(table);
    };
    let existing_is_table =
        matches!(table.get(first), Some(existing) if existing.as_table_like().is_some());
    if !existing_is_table {
        if table.get(first).is_some() {
            return Err(ConfigError::Edit {
                path: segments.join("."),
                message: format!("parent setting `{first}` is not a table"),
            });
        }
        table.insert(first, Item::Table(Table::new()));
    }
    let Some(child) = table.get_mut(first).and_then(Item::as_table_like_mut) else {
        return Err(ConfigError::Edit {
            path: segments.join("."),
            message: format!("parent setting `{first}` is not a table"),
        });
    };
    ensure_table_like(child, rest)
}

fn lookup_table_like_mut<'a>(
    table: &'a mut dyn TableLike,
    segments: &[String],
) -> Option<&'a mut dyn TableLike> {
    let Some((first, rest)) = segments.split_first() else {
        return Some(table);
    };
    let child = table.get_mut(first).and_then(Item::as_table_like_mut)?;
    lookup_table_like_mut(child, rest)
}

fn set_value_preserving_decor(target: &mut dyn TableLike, key: &str, mut value: Value) {
    if let Some(existing) = target.get_mut(key) {
        if let Some(old_value) = existing.as_value() {
            *value.decor_mut() = old_value.decor().clone();
        }
        *existing = Item::Value(value);
    } else {
        target.insert(key, Item::Value(value));
    }
}

fn schema_table_keys(segments: &[String]) -> Vec<&'static str> {
    schema::setting_specs()
        .iter()
        .filter_map(|spec| {
            let (parent, _) = spec.path.rsplit_once('.')?;
            path_matches_template(parent, segments).then_some(spec.key)
        })
        .collect()
}

fn path_matches_template(template: &str, segments: &[String]) -> bool {
    let template_parts: Vec<&str> = template.split('.').collect();
    template_parts.len() == segments.len()
        && template_parts
            .iter()
            .zip(segments)
            .all(|(template, segment)| {
                matches!(*template, "<name>" | "<id>") || *template == segment.as_str()
            })
}

fn merge_table_like(target: &mut dyn TableLike, new_table: &dyn TableLike, path: &[String]) {
    let known_keys = schema_table_keys(path);
    let new_keys: Vec<String> = new_table.iter().map(|(key, _)| key.to_owned()).collect();
    let existing_keys: Vec<String> = target.iter().map(|(key, _)| key.to_owned()).collect();
    for key in existing_keys {
        if known_keys.contains(&key.as_str()) && !new_keys.contains(&key) {
            target.remove(&key);
        }
    }
    for (key, item) in new_table.iter() {
        if let Some(value) = item.as_value() {
            set_value_preserving_decor(target, key, value.clone());
        } else if let Some(child) = item.as_table_like() {
            let existing_is_table =
                matches!(target.get(key), Some(existing) if existing.as_table_like().is_some());
            if !existing_is_table {
                target.insert(key, Item::Table(Table::new()));
            }
            if let Some(existing) = target.get_mut(key).and_then(Item::as_table_like_mut) {
                let mut child_path = path.to_vec();
                child_path.push(key.to_owned());
                merge_table_like(existing, child, &child_path);
            }
        }
    }
}

fn mid_session_reasons(old: &ConfigV1, new: &ConfigV1) -> Vec<MidSessionReason> {
    let mut reasons = Vec::new();
    if old.agent.provider != new.agent.provider {
        reasons.push(MidSessionReason::ProviderChanged);
    }
    if old.agent.model != new.agent.model {
        reasons.push(MidSessionReason::ModelChanged);
    }
    let active_providers = [&old.agent.provider, &new.agent.provider];
    for provider_id in active_providers {
        let old_provider = old.providers.get(provider_id);
        let new_provider = new.providers.get(provider_id);
        match (old_provider, new_provider) {
            (Some(old_provider), Some(new_provider)) => {
                if old_provider.api != new_provider.api
                    && !reasons.contains(&MidSessionReason::ProtocolChanged)
                {
                    reasons.push(MidSessionReason::ProtocolChanged);
                }
                if old_provider.response_state != new_provider.response_state
                    && !reasons.contains(&MidSessionReason::ResponseStateChanged)
                {
                    reasons.push(MidSessionReason::ResponseStateChanged);
                }
                if old_provider.base_url != new_provider.base_url
                    && !reasons.contains(&MidSessionReason::BaseUrlChanged)
                {
                    reasons.push(MidSessionReason::BaseUrlChanged);
                }
            }
            (Some(_), None) | (None, Some(_)) => {
                if !reasons.contains(&MidSessionReason::ProviderChanged) {
                    reasons.push(MidSessionReason::ProviderChanged);
                }
            }
            (None, None) => {}
        }
    }
    let old_compaction = &old.compaction;
    let new_compaction = &new.compaction;
    if old_compaction.reminder_ratio != new_compaction.reminder_ratio
        || old_compaction.hard_push_ratio != new_compaction.hard_push_ratio
        || old_compaction.enforce_ratio != new_compaction.enforce_ratio
        || old_compaction.complete_ratio != new_compaction.complete_ratio
        || old_compaction.retain_ratio != new_compaction.retain_ratio
    {
        reasons.push(MidSessionReason::CompactionRatioChanged);
    }
    reasons
}

fn requires_danger_confirmation(old: &ConfigV1, new: &ConfigV1) -> bool {
    old.permissions.mode != PermissionMode::DangerFullAccess
        && new.permissions.mode == PermissionMode::DangerFullAccess
}

fn mid_session_message(reasons: &[MidSessionReason]) -> String {
    let labels: Vec<&str> = reasons.iter().map(|reason| reason.label()).collect();
    format!(
        "Changing {} mid-session applies to the next request; the in-flight request is not aborted and keeps its current snapshot. The prompt cache/prefix is invalidated, opaque reasoning items (ProviderItems) from the old provider/model origin are dropped, and any stateful Responses chain is invalidated and reset.",
        labels.join(", ")
    )
}

fn danger_message() -> &'static str {
    "danger-full-access disables approval prompts for file tools and shell commands and grants unrestricted filesystem access. There is no OS sandbox in v1. Enable it only if you trust the model and workspace."
}

fn paths_related(a: &str, b: &str) -> bool {
    a == b || a.starts_with(&format!("{b}.")) || b.starts_with(&format!("{a}."))
}

fn provenance_label(provenance: Provenance) -> &'static str {
    match provenance {
        Provenance::Default => "default",
        Provenance::Discovered => "discovered",
        Provenance::User => "user",
    }
}

fn format_default(spec: &SettingSpec) -> String {
    match spec.default {
        SettingDefault::Required => "required".to_owned(),
        SettingDefault::Optional => "not set".to_owned(),
        SettingDefault::Bool(value) => value.to_string(),
        SettingDefault::Integer(value) => value.to_string(),
        SettingDefault::Float(value) if spec.value_type == SettingType::Threshold => {
            CompactionThreshold::ratio(value).map_or_else(
                |_| format!("{value:.2}"),
                CompactionThreshold::display_label,
            )
        }
        SettingDefault::Float(value) => format!("{value:.2}"),
        SettingDefault::String(value) | SettingDefault::Enum(value) => value.to_owned(),
        SettingDefault::Version(value) => value.to_string(),
        SettingDefault::Computed(value) => format!("{value} (computed)"),
    }
}

fn float_row(value: f64) -> (RowControl, String, bool, Option<String>, Option<String>) {
    (
        RowControl::Float { value },
        format!("{value:.2}"),
        true,
        None,
        None,
    )
}

fn threshold_row(
    value: CompactionThreshold,
) -> (RowControl, String, bool, Option<String>, Option<String>) {
    (
        RowControl::Threshold { value },
        value.display_label(),
        true,
        None,
        None,
    )
}

fn render_effective_default_meta(
    ui: &mut egui::Ui,
    theme: &HarutalTheme,
    effective: &str,
    default_text: &str,
) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 12.0;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.label(RichText::new("Effective:").small().color(theme.fg_muted));
            ui.label(
                RichText::new(effective)
                    .monospace()
                    .small()
                    .color(theme.fg_sec),
            );
        });
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.label(RichText::new("Default:").small().color(theme.fg_muted));
            ui.label(
                RichText::new(default_text)
                    .monospace()
                    .small()
                    .color(theme.fg_muted),
            );
        });
    });
}

fn describe_reasoning(capability: &ReasoningCapability) -> String {
    match capability {
        ReasoningCapability::Unsupported => "unsupported".to_owned(),
        ReasoningCapability::Supported { levels, default } => {
            let levels: Vec<String> = levels.iter().map(ToString::to_string).collect();
            let default = default
                .as_ref()
                .map_or_else(|| "(none)".to_owned(), ToString::to_string);
            format!("supported: {} (default: {default})", levels.join(", "))
        }
    }
}

fn masked_preview(preview: &CredentialPreview) -> String {
    if !preview.configured {
        return "not configured".to_owned();
    }
    match &preview.last_4 {
        Some(last_4) => format!("••••{last_4} ({} chars)", preview.len),
        None => format!("•••• ({} chars)", preview.len),
    }
}

fn source_label(source: CredentialSource) -> &'static str {
    match source {
        CredentialSource::Keychain => "keychain",
        CredentialSource::File => "file",
        CredentialSource::Env => "env",
    }
}

fn credential_effective(display: &CredentialDisplay) -> String {
    if let Some(error) = &display.preview_error {
        return format!("{} (preview error: {error})", display.reference);
    }
    match display.source {
        Some(source) => format!(
            "{} ({}, {})",
            display.reference,
            source_label(source),
            display.masked
        ),
        None => format!("{} (not configured)", display.reference),
    }
}

fn credential_warning_text(warning: &CredentialWarning) -> String {
    match warning {
        CredentialWarning::FallbackFileUnencrypted { path } => format!(
            "Warning: fallback credentials file {} is unencrypted and protected only by user-only permissions.",
            path.display()
        ),
        CredentialWarning::KeychainUnavailable => {
            "Warning: the OS keychain is unavailable; the fallback credentials file is used."
                .to_owned()
        }
    }
}

fn compaction_warning_text(warning: &CompactionWarning) -> String {
    match warning {
        CompactionWarning::ContextWindowBelowBaseline { context_window, .. } => format!(
            "Context window {} is below the 1,000,000-token baseline; thresholds were recomputed from the configured window.",
            context_window.get()
        ),
        CompactionWarning::OutputLimitExceedsInputBudget {
            context_window,
            output_limit,
            safety_margin_tokens,
        } => format!(
            "Output limit {} is at least W - B ({} - {} = {}); the effective input budget is zero.",
            output_limit.get(),
            context_window.get(),
            safety_margin_tokens,
            context_window.get().saturating_sub(*safety_margin_tokens)
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::{Arc, Mutex};

    use harutal_config::credentials::{
        CredentialName, EnvSource, EnvVarName, KeychainBackend, KeychainError,
    };
    use tempfile::TempDir;

    use super::*;

    const BASE_CONFIG: &str = r#"version = 1

[agent]
provider = "openai"
model = "gpt-5.2"

[providers.openai]
display_name = "OpenAI"
base_url = "https://api.openai.com/v1"
api = "responses"
response_state = "stateless"
credential = "credential:openai"
"#;

    #[derive(Default)]
    struct FakeKeychainState {
        available: bool,
        fail_delete: bool,
        entries: BTreeMap<String, SecretString>,
    }

    struct FakeKeychain {
        state: Mutex<FakeKeychainState>,
    }

    impl FakeKeychain {
        fn new(available: bool) -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(FakeKeychainState {
                    available,
                    fail_delete: false,
                    entries: BTreeMap::new(),
                }),
            })
        }

        fn set_available(&self, available: bool) {
            self.state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .available = available;
        }

        fn insert_raw(&self, name: &str, secret: &str) {
            self.state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .entries
                .insert(name.to_owned(), SecretString::from(secret.to_owned()));
        }
    }

    struct SharedKeychain(Arc<FakeKeychain>);

    impl KeychainBackend for SharedKeychain {
        fn get(&self, name: &CredentialName) -> Result<SecretString, KeychainError> {
            let state = self
                .0
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !state.available {
                return Err(KeychainError::Unavailable);
            }
            state
                .entries
                .get(name.as_str())
                .cloned()
                .ok_or(KeychainError::Missing)
        }

        fn set(&self, name: &CredentialName, secret: &SecretString) -> Result<(), KeychainError> {
            let mut state = self
                .0
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !state.available {
                return Err(KeychainError::Unavailable);
            }
            state
                .entries
                .insert(name.as_str().to_owned(), secret.clone());
            Ok(())
        }

        fn delete(&self, name: &CredentialName) -> Result<(), KeychainError> {
            let mut state = self
                .0
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !state.available {
                return Err(KeychainError::Unavailable);
            }
            if state.fail_delete {
                return Err(KeychainError::PlatformFailure);
            }
            match state.entries.remove(name.as_str()) {
                Some(_) => Ok(()),
                None => Err(KeychainError::Missing),
            }
        }
    }

    #[derive(Default)]
    struct FakeEnv {
        values: BTreeMap<String, SecretString>,
    }

    impl FakeEnv {
        fn new(pairs: &[(&str, &str)]) -> Self {
            let mut values = BTreeMap::new();
            for (key, value) in pairs {
                values.insert((*key).to_owned(), SecretString::from((*value).to_owned()));
            }
            Self { values }
        }
    }

    impl EnvSource for FakeEnv {
        fn get(&self, variable: &EnvVarName) -> Option<SecretString> {
            self.values.get(variable.as_str()).cloned()
        }
    }

    struct TestEnv {
        _dir: TempDir,
        xdg: XdgRoots,
        store: ConfigStore,
        keychain: Arc<FakeKeychain>,
    }

    impl TestEnv {
        fn new(config_text: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            fs::create_dir_all(&home).unwrap();
            let xdg = XdgRoots::for_home(&home).unwrap();
            if !config_text.is_empty() {
                fs::create_dir_all(xdg.config_dir()).unwrap();
                fs::write(xdg.config_file(), config_text).unwrap();
            }
            let store = ConfigStore::from_roots(&xdg);
            Self {
                _dir: dir,
                xdg,
                store,
                keychain: FakeKeychain::new(true),
            }
        }

        fn open(&self) -> SettingsState {
            self.open_with_env(FakeEnv::default())
        }

        fn open_with_env(&self, env: FakeEnv) -> SettingsState {
            let credentials = CredentialStore::with_env(
                self.xdg.credentials_file(),
                Box::new(SharedKeychain(Arc::clone(&self.keychain))),
                Box::new(env),
            );
            SettingsState::open(self.store.clone(), credentials, &self.xdg)
        }

        fn config_text(&self) -> String {
            fs::read_to_string(self.xdg.config_file()).unwrap_or_default()
        }
    }

    fn discovered_gpt52(context_window: u64) -> DiscoveredModel {
        DiscoveredModel {
            id: ModelId::try_new("gpt-5.2".to_owned()).unwrap(),
            context_window: NonZeroU64::new(context_window),
            max_output_tokens: NonZeroU64::new(64_000),
            tool_calling: Some(true),
            image_input: Some(true),
            reasoning: Some(ReasoningCapability::Supported {
                levels: vec![
                    ReasoningLevel::try_new("low".to_owned()).unwrap(),
                    ReasoningLevel::try_new("high".to_owned()).unwrap(),
                ],
                default: Some(ReasoningLevel::try_new("low".to_owned()).unwrap()),
            }),
            reasoning_replay: Some(true),
        }
    }

    #[test]
    fn schema_rows_cover_every_setting_spec_and_section() {
        let env = TestEnv::new(BASE_CONFIG);
        let state = env.open();
        let rows = state.all_rows();
        let rendered: BTreeSet<&str> = rows.iter().map(|row| row.schema_path).collect();
        let specs: BTreeSet<&str> = schema::setting_specs()
            .iter()
            .map(|spec| spec.path)
            .collect();
        assert_eq!(rendered, specs);
        assert_eq!(SettingsTab::ALL.len(), 6);
        for spec in schema::setting_specs() {
            if matches!(
                spec.section,
                SettingSection::Provider | SettingSection::Model | SettingSection::ModelReasoning
            ) {
                continue;
            }
            let tab = SettingsTab::for_section(spec.section);
            assert!(
                state
                    .static_rows(tab)
                    .iter()
                    .any(|row| row.schema_path == spec.path),
                "missing {} in tab {}",
                spec.path,
                tab.title()
            );
        }
        for row in &rows {
            if matches!(row.control, RowControl::ReadOnly | RowControl::Group) {
                continue;
            }
            let mapped = matches!(
                (row.value_type, &row.control),
                (SettingType::Boolean, RowControl::Bool { .. })
                    | (SettingType::Integer, RowControl::Integer { .. })
                    | (
                        SettingType::Float | SettingType::Ratio,
                        RowControl::Float { .. }
                    )
                    | (SettingType::Threshold, RowControl::Threshold { .. })
                    | (SettingType::Enum(_), RowControl::Enum { .. })
                    | (SettingType::StringList, RowControl::StringList { .. })
                    | (SettingType::Url, RowControl::Url { .. })
                    | (
                        SettingType::CredentialReference,
                        RowControl::CredentialReference { .. }
                    )
                    | (SettingType::Table | SettingType::Map, RowControl::Group)
                    | (
                        SettingType::String,
                        RowControl::Text { .. } | RowControl::Choice { .. } | RowControl::ReadOnly
                    )
                    | (
                        SettingType::ReasoningLevel,
                        RowControl::ReasoningLevel { .. }
                    )
            );
            assert!(
                mapped,
                "unexpected control mapping: {:?}",
                (row.value_type, &row.control)
            );
        }
        assert!(
            rows.iter()
                .any(|row| row.path == "providers.openai.base_url")
        );
        assert!(
            rows.iter()
                .any(|row| row.path == "providers.openai.models.gpt-5.2.context_window")
        );
        for tab in SettingsTab::ALL {
            assert!(!tab.title().is_empty());
        }
    }

    #[test]
    fn provenance_badges_reset_and_discovered_override() {
        let env = TestEnv::new(BASE_CONFIG);
        env.keychain.insert_raw("openai", "sk-test-1234");
        let mut state = env.open();
        let agent_model = state
            .static_rows(SettingsTab::Agent)
            .into_iter()
            .find(|row| row.schema_path == "agent.model")
            .unwrap();
        assert_eq!(agent_model.provenance, Provenance::User);
        assert!(agent_model.can_reset);
        assert_eq!(agent_model.effective, "gpt-5.2");
        assert_eq!(
            state.reset_field(&["agent", "model"]),
            CommitOutcome::Applied
        );
        assert!(!env.config_text().contains("model = \"gpt-5.2\""));
        let agent_model = state
            .static_rows(SettingsTab::Agent)
            .into_iter()
            .find(|row| row.schema_path == "agent.model")
            .unwrap();
        assert_eq!(agent_model.provenance, Provenance::Default);
        assert!(!agent_model.can_reset);
        assert_eq!(agent_model.effective, "gpt-5.2");
        assert_eq!(state.take_applied_configs().len(), 1);

        let job = state.prepare_model_refresh("openai").unwrap();
        assert!(state.finish_model_refresh(job.generation(), Ok(vec![discovered_gpt52(500_000)])));
        let context = state
            .model_rows("openai", "gpt-5.2")
            .into_iter()
            .find(|row| row.schema_path == "providers.<name>.models.<id>.context_window")
            .unwrap();
        assert_eq!(context.provenance, Provenance::Discovered);
        assert_eq!(context.effective, "500000");
        assert!(context.warning.unwrap_or_default().contains("1,000,000"));
        assert_eq!(
            state.model_refresh_status(),
            ModelRefreshStatus::Succeeded {
                provider: "openai".to_owned(),
                count: 1,
            }
        );
        assert_eq!(
            state.set_field(
                &["providers", "openai", "models", "gpt-5.2", "context_window"],
                SettingInput::Integer(400_000)
            ),
            CommitOutcome::Applied
        );
        let context = state
            .model_rows("openai", "gpt-5.2")
            .into_iter()
            .find(|row| row.schema_path == "providers.<name>.models.<id>.context_window")
            .unwrap();
        assert_eq!(context.provenance, Provenance::User);
        assert!(context.can_reset);
        assert_eq!(context.effective, "400000");
        assert_eq!(
            state.reset_field(&["providers", "openai", "models", "gpt-5.2", "context_window"]),
            CommitOutcome::Applied
        );
        let context = state
            .model_rows("openai", "gpt-5.2")
            .into_iter()
            .find(|row| row.schema_path == "providers.<name>.models.<id>.context_window")
            .unwrap();
        assert_eq!(context.provenance, Provenance::Discovered);
        assert_eq!(context.effective, "500000");
    }

    #[test]
    fn invalid_field_edit_keeps_config_intact_and_reports_inline_error() {
        let env = TestEnv::new(BASE_CONFIG);
        let mut state = env.open();
        let before = env.config_text();
        let outcome = state.set_field(&["compaction", "reminder_ratio"], SettingInput::Float(0.95));
        assert!(matches!(outcome, CommitOutcome::Rejected(_)));
        assert_eq!(env.config_text(), before);
        assert!(state.field_error("compaction.reminder_ratio").is_some());
        assert!(state.take_applied_configs().is_empty());
        let outcome = state.set_text_field(&["limits", "max_memory_mb"], "abc");
        assert!(matches!(outcome, CommitOutcome::Rejected(_)));
        assert_eq!(env.config_text(), before);
        assert!(state.field_error("limits.max_memory_mb").is_some());
        let outcome = state.set_field(
            &["providers", "openai", "base_url"],
            SettingInput::Text("not a url".to_owned()),
        );
        assert!(matches!(outcome, CommitOutcome::Rejected(_)));
        assert_eq!(env.config_text(), before);
        let outcome = state.set_field(
            &["providers", "openai", "models", "gpt-5.2", "tool_calling"],
            SettingInput::Bool(false),
        );
        assert!(matches!(outcome, CommitOutcome::Rejected(_)));
        assert_eq!(env.config_text(), before);
        assert!(
            state
                .field_error("providers.openai.models.gpt-5.2.tool_calling")
                .is_some()
        );
        let outcome = state.set_field(&["compaction", "complete_ratio"], SettingInput::Float(1.5));
        assert!(matches!(outcome, CommitOutcome::Rejected(_)));
        assert_eq!(env.config_text(), before);
        let outcome = state.set_field(
            &["limits", "image_token_estimate"],
            SettingInput::Integer(1),
        );
        assert!(matches!(outcome, CommitOutcome::Rejected(_)));
        assert_eq!(env.config_text(), before);
        assert!(state.field_error("limits.image_token_estimate").is_some());
    }

    #[test]
    fn invalid_existing_config_surfaces_error_and_stays_intact() {
        let invalid =
            "version = 1\n\n[compaction]\nreminder_ratio = 0.90\nhard_push_ratio = 0.50\n";
        let env = TestEnv::new(invalid);
        let mut state = env.open();
        assert!(state.load_error().is_some());
        let before = env.config_text();
        let outcome = state.set_field(&["agent", "model"], SettingInput::Text("other".to_owned()));
        assert!(matches!(outcome, CommitOutcome::Rejected(_)));
        assert_eq!(env.config_text(), before);
        let newer = "version = 2\n";
        let env2 = TestEnv::new(newer);
        let mut state2 = env2.open();
        assert!(state2.read_only());
        assert!(state2.load_error().unwrap().contains("read-only"));
        let outcome = state2.set_field(&["agent", "model"], SettingInput::Text("other".to_owned()));
        assert!(matches!(outcome, CommitOutcome::Rejected(_)));
        assert_eq!(env2.config_text(), newer);
    }

    #[test]
    fn reminder_interval_tokens_row_round_trips_through_config() {
        let env = TestEnv::new(BASE_CONFIG);
        let mut state = env.open();
        let row = state
            .static_rows(SettingsTab::Compaction)
            .into_iter()
            .find(|row| row.schema_path == "compaction.reminder_interval_tokens")
            .expect("reminder_interval_tokens row");
        assert!(row.editable);
        assert_eq!(row.effective, "50000");
        assert!(matches!(
            row.control,
            RowControl::Integer {
                value: 50_000,
                min: Some(0),
                ..
            }
        ));
        assert_eq!(
            state.set_field(
                &["compaction", "reminder_interval_tokens"],
                SettingInput::Integer(0),
            ),
            CommitOutcome::Applied
        );
        assert!(
            env.config_text().contains("reminder_interval_tokens = 0"),
            "{}",
            env.config_text()
        );
        assert_eq!(
            state.reset_field(&["compaction", "reminder_interval_tokens"]),
            CommitOutcome::Applied
        );
        assert!(!env.config_text().contains("reminder_interval_tokens"));
        let row = state
            .static_rows(SettingsTab::Compaction)
            .into_iter()
            .find(|row| row.schema_path == "compaction.reminder_interval_tokens")
            .expect("reminder_interval_tokens row");
        assert_eq!(row.effective, "50000");
    }

    #[test]
    fn prompt_cache_key_is_off_by_default_and_opt_in_per_provider() {
        let env = TestEnv::new(BASE_CONFIG);
        let mut state = env.open();
        let row = state
            .provider_rows("openai")
            .into_iter()
            .find(|row| row.schema_path == "providers.<name>.prompt_cache_key")
            .expect("prompt_cache_key row");
        assert!(row.editable);
        assert_eq!(row.effective, "false");
        assert_eq!(row.provenance, Provenance::Default);
        assert!(matches!(row.control, RowControl::Bool { value: false }));
        assert!(
            row.help.contains("session id"),
            "the help explains the key value: {}",
            row.help
        );
        assert_eq!(
            state.set_field(
                &["providers", "openai", "prompt_cache_key"],
                SettingInput::Bool(true),
            ),
            CommitOutcome::Applied
        );
        assert!(
            env.config_text().contains("prompt_cache_key = true"),
            "the opt-in is written to config: {}",
            env.config_text()
        );
        let row = state
            .provider_rows("openai")
            .into_iter()
            .find(|row| row.schema_path == "providers.<name>.prompt_cache_key")
            .expect("prompt_cache_key row");
        assert!(matches!(row.control, RowControl::Bool { value: true }));
        assert_eq!(row.provenance, Provenance::User);
        assert_eq!(
            state.reset_field(&["providers", "openai", "prompt_cache_key"]),
            CommitOutcome::Applied
        );
        assert!(!env.config_text().contains("prompt_cache_key"));
        let row = state
            .provider_rows("openai")
            .into_iter()
            .find(|row| row.schema_path == "providers.<name>.prompt_cache_key")
            .expect("prompt_cache_key row");
        assert_eq!(row.effective, "false");
    }

    #[test]
    fn stateful_disabled_on_chat_and_opt_in_caveat_on_responses() {
        let config = r#"version = 1

[agent]
provider = "openai"
model = "gpt-5.2"

[providers.openai]
base_url = "https://api.openai.com/v1"
api = "chat_completions"
credential = "credential:openai"
"#;
        let env = TestEnv::new(config);
        let mut state = env.open();
        let row = state
            .provider_rows("openai")
            .into_iter()
            .find(|row| row.schema_path == "providers.<name>.response_state")
            .unwrap();
        assert!(!row.enabled);
        assert!(!row.editable);
        assert_eq!(row.effective, "stateless");
        assert!(row.disabled_reason.unwrap().contains("Chat Completions"));
        assert!(matches!(
            &row.control,
            RowControl::Enum { options, .. }
                if options.len() == 1 && options[0] == "stateless"
        ));
        let before = env.config_text();
        let outcome = state.set_field(
            &["providers", "openai", "response_state"],
            SettingInput::Text("stateful".to_owned()),
        );
        assert!(matches!(outcome, CommitOutcome::Rejected(_)));
        assert_eq!(env.config_text(), before);
        assert!(
            state
                .field_error("providers.openai.response_state")
                .unwrap()
                .contains("stateful")
        );
        assert_eq!(
            state.set_field(
                &["providers", "openai", "api"],
                SettingInput::Text("responses".to_owned())
            ),
            CommitOutcome::Applied
        );
        let row = state
            .provider_rows("openai")
            .into_iter()
            .find(|row| row.schema_path == "providers.<name>.response_state")
            .unwrap();
        assert!(row.enabled);
        assert_eq!(
            row.effective, "autodetect",
            "autodetect is the default Responses state mode"
        );
        assert_eq!(row.provenance, Provenance::Default);
        assert!(
            row.warning
                .as_deref()
                .is_some_and(|warning| warning.contains("falls back to stateless")),
            "autodetect explains the fallback before any detection exists"
        );
        assert!(matches!(
            &row.control,
            RowControl::Enum { options, .. }
                if options == &vec![
                    "autodetect".to_owned(),
                    "stateless".to_owned(),
                    "stateful".to_owned(),
                ]
        ));
        assert_eq!(
            state.set_field(
                &["providers", "openai", "response_state"],
                SettingInput::Text("stateful".to_owned())
            ),
            CommitOutcome::Applied
        );
        let row = state
            .provider_rows("openai")
            .into_iter()
            .find(|row| row.schema_path == "providers.<name>.response_state")
            .unwrap();
        assert_eq!(row.provenance, Provenance::User);
        assert!(row.warning.unwrap().contains("retention"));
        assert!(env.config_text().contains("response_state = \"stateful\""));
        assert_eq!(
            state.set_field(
                &["providers", "openai", "api"],
                SettingInput::Text("chat_completions".to_owned())
            ),
            CommitOutcome::Applied
        );
        let saved = env.config_text();
        assert!(saved.contains("api = \"chat_completions\""));
        assert!(!saved.contains("response_state = \"stateful\""));
        let row = state
            .provider_rows("openai")
            .into_iter()
            .find(|row| row.schema_path == "providers.<name>.response_state")
            .unwrap();
        assert!(!row.enabled);
        assert_eq!(row.effective, "stateless");
    }

    #[test]
    fn autodetect_note_refreshes_when_the_detection_cache_appears() {
        let config = r#"version = 1

[agent]
provider = "openai"
model = "gpt-5.2"

[providers.openai]
base_url = "https://api.openai.com/v1"
api = "responses"
credential = "credential:openai"
"#;
        let env = TestEnv::new(config);
        let mut state = env.open();
        let note = |state: &SettingsState| {
            state
                .provider_rows("openai")
                .into_iter()
                .find(|row| row.schema_path == "providers.<name>.response_state")
                .unwrap()
                .warning
                .unwrap_or_default()
        };
        assert!(note(&state).contains("falls back to stateless"));
        let detected = r#"{"version":1,"providers":{"openai":{"base_url":"https://api.openai.com/v1","api":"responses","resolved_response_state":"stateless","detected_at_unix_secs":1}}}"#;
        fs::create_dir_all(env.xdg.cache_dir()).unwrap();
        fs::write(env.xdg.response_state_cache_file(), detected).unwrap();
        state.refresh_detected_response_states();
        assert!(
            note(&state).contains("Autodetected"),
            "a new detection is picked up without reopening settings"
        );
    }

    #[test]
    fn autodetect_note_reports_the_detected_stateless_fallback() {
        let config = r#"version = 1

[agent]
provider = "openai"
model = "gpt-5.2"

[providers.openai]
base_url = "https://api.openai.com/v1"
api = "responses"
credential = "credential:openai"
"#;
        let env = TestEnv::new(config);
        let detected = r#"{"version":1,"providers":{"openai":{"base_url":"https://api.openai.com/v1","api":"responses","resolved_response_state":"stateless","detected_at_unix_secs":1}}}"#;
        fs::create_dir_all(env.xdg.cache_dir()).unwrap();
        fs::write(env.xdg.response_state_cache_file(), detected).unwrap();
        let state = env.open();
        let row = state
            .provider_rows("openai")
            .into_iter()
            .find(|row| row.schema_path == "providers.<name>.response_state")
            .unwrap();
        assert_eq!(row.effective, "autodetect");
        let warning = row.warning.expect("autodetect note");
        assert!(
            warning.contains("Autodetected"),
            "the setting explains what was autodetected: {warning}"
        );
        assert!(warning.contains("stateless"));
        let about = state.about();
        assert_eq!(
            about.response_state_cache_file,
            env.xdg.response_state_cache_file()
        );
    }

    #[test]
    fn autodetect_note_reports_the_validated_stateful_result() {
        let config = r#"version = 1

[agent]
provider = "openai"
model = "gpt-5.2"

[providers.openai]
base_url = "https://api.openai.com/v1"
api = "responses"
credential = "credential:openai"
"#;
        let env = TestEnv::new(config);
        let detected = r#"{"version":1,"providers":{"openai":{"base_url":"https://api.openai.com/v1","api":"responses","resolved_response_state":"stateful","detected_at_unix_secs":1}}}"#;
        fs::create_dir_all(env.xdg.cache_dir()).unwrap();
        fs::write(env.xdg.response_state_cache_file(), detected).unwrap();
        let state = env.open();
        let row = state
            .provider_rows("openai")
            .into_iter()
            .find(|row| row.schema_path == "providers.<name>.response_state")
            .unwrap();
        let warning = row.warning.expect("autodetect note");
        assert!(
            warning.contains("Autodetected")
                && warning.contains("validated")
                && warning.contains("stateful"),
            "the setting explains the positive autodetect result: {warning}"
        );
    }

    #[test]
    fn credential_is_write_only_with_fallback_warning_and_stale_cleanup() {
        let env = TestEnv::new(BASE_CONFIG);
        env.keychain.set_available(false);
        let mut state = env.open();
        let secret = "sk-canary-secret-1234";
        state.set_credential_input(secret);
        assert_eq!(state.save_credential("openai"), CommitOutcome::Applied);
        assert!(state.credential_input_is_empty());
        assert!(!env.config_text().contains(secret));
        assert!(!format!("{state:?}").contains(secret));
        let fallback_text = fs::read_to_string(env.xdg.credentials_file()).unwrap();
        assert!(fallback_text.contains("openai"));
        assert!(fallback_text.contains(secret));
        assert_eq!(
            fs::metadata(env.xdg.credentials_file())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let display = state.credential_display("openai").unwrap();
        assert!(display.configured);
        assert_eq!(display.source, Some(CredentialSource::File));
        assert!(display.masked.contains("1234"));
        assert!(!display.masked.contains(secret));
        assert!(
            display.warnings.iter().any(|warning| matches!(
                warning,
                CredentialWarning::FallbackFileUnencrypted { .. }
            ))
        );
        assert_eq!(
            display.save_destination,
            Some(SaveDestination::FallbackFile)
        );
        let credential_row = state
            .provider_rows("openai")
            .into_iter()
            .find(|row| row.schema_path == "providers.<name>.credential")
            .unwrap();
        assert!(!format!("{credential_row:?}").contains(secret));
        env.keychain.set_available(true);
        state.set_credential_input("sk-second-secret-5678");
        assert_eq!(state.save_credential("openai"), CommitOutcome::Applied);
        let display = state.credential_display("openai").unwrap();
        assert_eq!(display.source, Some(CredentialSource::Keychain));
        assert_eq!(
            display.stale_cleanup,
            Some(FallbackCleanup::Removed {
                path: env.xdg.credentials_file(),
            })
        );
        assert!(display.warnings.is_empty());
        let fallback_text = fs::read_to_string(env.xdg.credentials_file()).unwrap();
        assert!(!fallback_text.contains("openai"));
        assert!(!fallback_text.contains("sk-second-secret-5678"));
        assert_eq!(state.clear_credential("openai"), CommitOutcome::Applied);
        let display = state.credential_display("openai").unwrap();
        assert!(!display.configured);
        assert!(display.source.is_none());
        assert_eq!(
            state.set_field(
                &["providers", "openai", "credential"],
                SettingInput::Text("env:OPENAI_API_KEY".to_owned())
            ),
            CommitOutcome::Applied
        );
        state.set_credential_input("ignored-secret");
        assert!(matches!(
            state.save_credential("openai"),
            CommitOutcome::Rejected(_)
        ));
        assert!(state.credential_input_is_empty());
    }

    #[test]
    fn fallback_cleanup_failure_is_surfaced_and_retried_next_save() {
        let env = TestEnv::new(BASE_CONFIG);
        env.keychain.set_available(false);
        let mut state = env.open();
        state.set_credential_input("sk-first-1234");
        assert_eq!(state.save_credential("openai"), CommitOutcome::Applied);
        env.keychain.set_available(true);
        let path = env.xdg.credentials_file();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        state.set_credential_input("sk-second-5678");
        assert_eq!(state.save_credential("openai"), CommitOutcome::Applied);
        let display = state.credential_display("openai").unwrap();
        assert!(matches!(
            display.stale_cleanup,
            Some(FallbackCleanup::Failed { .. })
        ));
        assert!(display.preview_error.is_some());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        state.set_credential_input("sk-third-9012");
        assert_eq!(state.save_credential("openai"), CommitOutcome::Applied);
        let display = state.credential_display("openai").unwrap();
        assert_eq!(
            display.stale_cleanup,
            Some(FallbackCleanup::Removed { path }),
        );
        assert_eq!(display.source, Some(CredentialSource::Keychain));
    }

    #[test]
    fn env_reference_previews_env_source_without_secret_entry() {
        let config = r#"version = 1

[agent]
provider = "openai"
model = "gpt-5.2"

[providers.openai]
base_url = "https://api.openai.com/v1"
credential = "env:OPENAI_API_KEY"
"#;
        let env = TestEnv::new(config);
        let state = env.open_with_env(FakeEnv::new(&[("OPENAI_API_KEY", "sk-env-canary-9876")]));
        let display = state.credential_display("openai").unwrap();
        assert!(display.configured);
        assert_eq!(display.source, Some(CredentialSource::Env));
        assert!(display.warnings.is_empty());
        assert!(!display.masked.contains("sk-env-canary-9876"));
    }

    #[test]
    fn mid_session_switch_requires_confirmation_and_cancel_keeps_config() {
        let env = TestEnv::new(BASE_CONFIG);
        let mut state = env.open();
        assert_eq!(state.add_model("openai", "gpt-5.3"), CommitOutcome::Applied);
        let _ = state.take_applied_configs();
        state.set_mid_session(true);
        let before = env.config_text();
        let outcome = state.set_field(
            &["agent", "model"],
            SettingInput::Text("gpt-5.3".to_owned()),
        );
        assert_eq!(
            outcome,
            CommitOutcome::Pending(ConfirmationKind::MidSessionSwitch)
        );
        assert_eq!(
            state.pending_confirmation(),
            Some(ConfirmationKind::MidSessionSwitch)
        );
        assert!(
            state
                .confirmation_reasons()
                .contains(&MidSessionReason::ModelChanged)
        );
        let message = state.confirmation_message().unwrap();
        assert!(message.contains("cache"));
        assert!(message.contains("opaque reasoning items"));
        assert!(message.contains("stateful Responses chain"));
        assert_eq!(env.config_text(), before);
        assert!(state.take_applied_configs().is_empty());
        state.cancel_pending();
        assert!(state.pending_confirmation().is_none());
        assert_eq!(env.config_text(), before);
        let outcome = state.set_field(
            &["agent", "model"],
            SettingInput::Text("gpt-5.3".to_owned()),
        );
        assert_eq!(
            outcome,
            CommitOutcome::Pending(ConfirmationKind::MidSessionSwitch)
        );
        assert_eq!(state.confirm_pending(), CommitOutcome::Applied);
        assert!(state.pending_confirmation().is_none());
        assert!(env.config_text().contains("model = \"gpt-5.3\""));
        let applied = state.take_applied_configs();
        assert_eq!(applied.len(), 1);
        assert_eq!(applied[0].agent.model.as_ref(), "gpt-5.3");

        let before_protocol = env.config_text();
        let outcome = state.set_field(
            &["providers", "openai", "api"],
            SettingInput::Text("chat_completions".to_owned()),
        );
        assert_eq!(
            outcome,
            CommitOutcome::Pending(ConfirmationKind::MidSessionSwitch)
        );
        assert!(
            state
                .confirmation_reasons()
                .contains(&MidSessionReason::ProtocolChanged)
        );
        state.cancel_pending();
        assert_eq!(env.config_text(), before_protocol);

        let outcome = state.set_field(
            &["providers", "openai", "response_state"],
            SettingInput::Text("stateful".to_owned()),
        );
        assert_eq!(
            outcome,
            CommitOutcome::Pending(ConfirmationKind::MidSessionSwitch)
        );
        assert!(
            state
                .confirmation_reasons()
                .contains(&MidSessionReason::ResponseStateChanged)
        );
        assert_eq!(state.confirm_pending(), CommitOutcome::Applied);
        assert!(env.config_text().contains("response_state = \"stateful\""));

        let outcome = state.set_field(&["compaction", "reminder_ratio"], SettingInput::Float(0.45));
        assert_eq!(
            outcome,
            CommitOutcome::Pending(ConfirmationKind::MidSessionSwitch)
        );
        assert!(
            state
                .confirmation_reasons()
                .contains(&MidSessionReason::CompactionRatioChanged)
        );
        assert_eq!(state.confirm_pending(), CommitOutcome::Applied);
        assert!(env.config_text().contains("reminder_ratio = 0.45"));

        assert_eq!(
            state.set_field(
                &["providers", "openai", "display_name"],
                SettingInput::Text("Renamed".to_owned())
            ),
            CommitOutcome::Applied
        );
        assert!(state.pending_confirmation().is_none());
        let other = NewProviderDraft {
            id: "other".to_owned(),
            display_name: "Other".to_owned(),
            base_url: "https://other.example.com/v1".to_owned(),
            api: "responses".to_owned(),
            response_state: "stateless".to_owned(),
            ..NewProviderDraft::default()
        };
        assert_eq!(state.add_provider(&other), CommitOutcome::Applied);
        let outcome = state.set_field(
            &["agent", "provider"],
            SettingInput::Text("other".to_owned()),
        );
        assert_eq!(
            outcome,
            CommitOutcome::Pending(ConfirmationKind::MidSessionSwitch)
        );
        assert!(
            state
                .confirmation_reasons()
                .contains(&MidSessionReason::ProviderChanged)
        );
        state.cancel_pending();
        state.set_mid_session(false);
        assert_eq!(
            state.set_field(
                &["agent", "provider"],
                SettingInput::Text("other".to_owned())
            ),
            CommitOutcome::Applied
        );
    }

    #[test]
    fn danger_full_access_requires_confirmation() {
        let env = TestEnv::new(BASE_CONFIG);
        let mut state = env.open();
        let before = env.config_text();
        let outcome = state.set_field(
            &["permissions", "mode"],
            SettingInput::Text("danger-full-access".to_owned()),
        );
        assert_eq!(
            outcome,
            CommitOutcome::Pending(ConfirmationKind::DangerFullAccess)
        );
        assert_eq!(env.config_text(), before);
        assert!(
            state
                .confirmation_message()
                .unwrap()
                .contains("no OS sandbox")
        );
        state.cancel_pending();
        assert_eq!(env.config_text(), before);
        assert!(state.pending_confirmation().is_none());
        let outcome = state.set_field(
            &["permissions", "mode"],
            SettingInput::Text("danger-full-access".to_owned()),
        );
        assert_eq!(
            outcome,
            CommitOutcome::Pending(ConfirmationKind::DangerFullAccess)
        );
        assert_eq!(state.confirm_pending(), CommitOutcome::Applied);
        assert!(env.config_text().contains("mode = \"danger-full-access\""));
        let row = state
            .static_rows(SettingsTab::Permissions)
            .into_iter()
            .find(|row| row.schema_path == "permissions.mode")
            .unwrap();
        assert!(row.warning.unwrap().contains("danger-full-access"));
        assert_eq!(
            state.set_field(
                &["permissions", "mode"],
                SettingInput::Text("read-only".to_owned())
            ),
            CommitOutcome::Applied
        );
    }

    #[test]
    fn compaction_preview_recomputes_thresholds_and_warns_below_baseline() {
        let env = TestEnv::new(BASE_CONFIG);
        let mut state = env.open();
        let preview = state.compaction_preview();
        assert_eq!(preview.context_window, 1_000_000);
        assert_eq!(preview.max_output_tokens, 128_000);
        assert_eq!(preview.output_limit, 128_000);
        assert_eq!(preview.safety_margin_tokens, 2_048);
        assert_eq!(preview.effective_input_budget, 869_952);
        let expected = harutal_core::compaction::CompactionThresholds::default()
            .tier_thresholds(1_000_000, 869_952);
        assert_eq!(preview.reminder_threshold, expected.reminder);
        assert_eq!(preview.hard_push_threshold, expected.hard_push);
        assert_eq!(preview.enforce_threshold, expected.enforce);
        assert_eq!(preview.complete_threshold, expected.complete);
        assert!(preview.warnings.is_empty());
        assert_eq!(
            state.set_field(
                &["providers", "openai", "models", "gpt-5.2", "context_window"],
                SettingInput::Integer(500_000)
            ),
            CommitOutcome::Applied
        );
        let preview = state.compaction_preview();
        assert_eq!(preview.context_window, 500_000);
        assert_eq!(preview.effective_input_budget, 500_000 - 128_000 - 2_048);
        let expected = harutal_core::compaction::CompactionThresholds::default()
            .tier_thresholds(preview.context_window, preview.effective_input_budget);
        assert_eq!(preview.reminder_threshold, expected.reminder);
        assert!(preview.warnings.iter().any(|warning| matches!(
            warning,
            CompactionWarning::ContextWindowBelowBaseline { .. }
        )));
        let row = state
            .model_rows("openai", "gpt-5.2")
            .into_iter()
            .find(|row| row.schema_path == "providers.<name>.models.<id>.context_window")
            .unwrap();
        assert!(row.warning.unwrap().contains("below"));
        assert_eq!(
            state.set_field(
                &["providers", "openai", "models", "gpt-5.2", "context_window"],
                SettingInput::Integer(100_000)
            ),
            CommitOutcome::Applied
        );
        let preview = state.compaction_preview();
        assert_eq!(preview.effective_input_budget, 0);
        assert!(preview.warnings.iter().any(|warning| matches!(
            warning,
            CompactionWarning::OutputLimitExceedsInputBudget { .. }
        )));
        let before = env.config_text();
        let outcome = state.set_field(&["compaction", "complete_ratio"], SettingInput::Float(0.55));
        assert!(matches!(outcome, CommitOutcome::Rejected(_)));
        assert_eq!(env.config_text(), before);
        assert!(state.field_error("compaction.complete_ratio").is_some());
        assert_eq!(
            state.set_field(&["compaction", "reminder_ratio"], SettingInput::Float(0.35)),
            CommitOutcome::Applied
        );
        let preview = state.compaction_preview();
        let thresholds = state.config().compaction.thresholds().unwrap();
        assert_eq!(
            preview.reminder_threshold,
            thresholds
                .tier_thresholds(preview.context_window, preview.effective_input_budget)
                .reminder
        );
    }

    #[test]
    fn limits_rows_have_no_image_token_estimator() {
        let env = TestEnv::new(BASE_CONFIG);
        let mut state = env.open();
        let rows = state.static_rows(SettingsTab::Limits);
        let specs: Vec<&SettingSpec> = schema::setting_specs()
            .iter()
            .filter(|spec| spec.section == SettingSection::Limits)
            .collect();
        assert_eq!(rows.len(), specs.len());
        assert_eq!(rows.len(), 10);
        for row in &rows {
            let text = format!(
                "{} {} {} {:?}",
                row.schema_path, row.label, row.help, row.control
            );
            assert!(!text.contains("image_token"));
            assert!(!text.to_lowercase().contains("estimate"));
            assert!(row.editable);
            assert!(matches!(row.control, RowControl::Integer { .. }));
        }
        let before = env.config_text();
        let outcome = state.set_field(
            &["limits", "image_token_estimate"],
            SettingInput::Integer(1024),
        );
        assert!(matches!(outcome, CommitOutcome::Rejected(_)));
        assert_eq!(env.config_text(), before);
        assert_eq!(
            state.set_field(
                &["limits", "max_images_per_message"],
                SettingInput::Integer(4)
            ),
            CommitOutcome::Applied
        );
        assert!(env.config_text().contains("max_images_per_message = 4"));
    }

    #[test]
    fn provider_and_model_crud_preserves_valid_config() {
        let env = TestEnv::new("version = 1\n");
        let mut state = env.open();
        assert!(state.providers().is_empty());
        let draft = NewProviderDraft {
            id: "local".to_owned(),
            display_name: "Local".to_owned(),
            base_url: "https://api.example.com/v1/".to_owned(),
            api: "responses".to_owned(),
            response_state: "stateful".to_owned(),
            ..NewProviderDraft::default()
        };
        assert_eq!(state.add_provider(&draft), CommitOutcome::Applied);
        let saved = env.config_text();
        assert!(saved.contains("[providers.local]"));
        assert!(saved.contains("base_url = \"https://api.example.com/v1\""));
        assert!(saved.contains("credential = \"credential:local\""));
        assert!(saved.contains("response_state = \"stateful\""));
        assert_eq!(
            state
                .selected_provider()
                .map(ToString::to_string)
                .as_deref(),
            Some("local")
        );
        let before = env.config_text();
        assert!(matches!(
            state.add_provider(&draft),
            CommitOutcome::Rejected(_)
        ));
        assert_eq!(env.config_text(), before);
        let bad = NewProviderDraft {
            id: "bad".to_owned(),
            base_url: "ftp://example.com".to_owned(),
            ..NewProviderDraft::default()
        };
        assert!(matches!(
            state.add_provider(&bad),
            CommitOutcome::Rejected(_)
        ));
        assert_eq!(env.config_text(), before);
        assert_eq!(state.add_model("local", "model-a"), CommitOutcome::Applied);
        assert_eq!(
            state.selected_model().map(ToString::to_string).as_deref(),
            Some("model-a")
        );
        let reloaded = env.store.load().unwrap();
        let provider_id = ProviderId::try_new("local".to_owned()).unwrap();
        let model_id = ModelId::try_new("model-a".to_owned()).unwrap();
        assert!(
            reloaded.config().providers[&provider_id]
                .models
                .contains_key(&model_id)
        );
        assert!(matches!(
            state.add_model("local", "model-a"),
            CommitOutcome::Rejected(_)
        ));
        assert_eq!(
            state.remove_model("local", "model-a"),
            CommitOutcome::Applied
        );
        let reloaded = env.store.load().unwrap();
        assert!(reloaded.config().providers[&provider_id].models.is_empty());
        assert_eq!(state.delete_provider("local"), CommitOutcome::Applied);
        let reloaded = env.store.load().unwrap();
        assert!(reloaded.config().providers.is_empty());
        assert!(state.selected_provider().is_none());
        let bad_state = NewProviderDraft {
            id: "chatty".to_owned(),
            base_url: "https://api.example.com/v1".to_owned(),
            api: "chat_completions".to_owned(),
            response_state: "stateful".to_owned(),
            ..NewProviderDraft::default()
        };
        assert!(matches!(
            state.add_provider(&bad_state),
            CommitOutcome::Rejected(_)
        ));
    }

    #[test]
    fn about_info_reports_xdg_paths_license_logs_and_session_count() {
        let env = TestEnv::new(BASE_CONFIG);
        let sessions = env.xdg.sessions_dir();
        fs::create_dir_all(sessions.join("s1")).unwrap();
        fs::write(sessions.join("s1").join("events.jsonl"), "{}\n").unwrap();
        fs::create_dir_all(sessions.join("s2")).unwrap();
        fs::write(sessions.join("s2").join("events.jsonl"), "{}\n").unwrap();
        fs::create_dir_all(sessions.join("empty")).unwrap();
        let mut state = env.open();
        let about = state.about().clone();
        assert_eq!(about.config_dir, env.xdg.config_dir());
        assert_eq!(about.config_file, env.xdg.config_file());
        assert_eq!(about.data_dir, env.xdg.data_dir());
        assert_eq!(about.credentials_file, env.xdg.credentials_file());
        assert_eq!(about.state_dir, env.xdg.state_dir());
        assert_eq!(about.logs_dir, env.xdg.logs_dir());
        assert_eq!(about.cache_dir, env.xdg.cache_dir());
        assert_eq!(about.models_cache_file, env.xdg.models_cache_file());
        assert_eq!(about.sessions_dir, env.xdg.sessions_dir());
        assert_eq!(about.workspace_session_count, 2);
        assert_eq!(about.app_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(about.license, "MITNC-1.1");
        assert!(!about.telemetry_enabled());
        assert!(!about.update_checks_enabled());
        state.request_open_logs();
        assert_eq!(
            state.take_actions(),
            vec![SettingsAction::OpenLogs(env.xdg.logs_dir())]
        );
    }

    #[test]
    fn reasoning_table_edits_preserve_unknown_keys() {
        let env = TestEnv::new(&format!(
            "{BASE_CONFIG}\n[providers.openai.models.\"gpt-5.2\".reasoning]\nsupported = true\nlevels = [\"low\"]\ncustom = \"keep\"\n"
        ));
        let state = env.open();
        let segments = vec![
            "providers".to_owned(),
            "openai".to_owned(),
            "models".to_owned(),
            "gpt-5.2".to_owned(),
            "reasoning".to_owned(),
        ];
        let mut table = Table::new();
        table.insert("supported", Item::Value(Value::from(false)));
        apply_doc_edits(
            &state.store,
            &[DocEdit::SetTable {
                segments: segments.clone(),
                table,
            }],
        )
        .unwrap();
        let text = fs::read_to_string(state.store.path()).unwrap();
        assert!(text.contains("custom = \"keep\""));
        assert!(text.contains("supported = false"));
        assert!(!text.contains("levels ="));
    }

    #[test]
    fn about_workspace_count_uses_headers_and_refreshes() {
        let env = TestEnv::new(BASE_CONFIG);
        let sessions = env.xdg.sessions_dir();
        let workspace = env._dir.path().to_path_buf();
        for (index, workspace) in [&workspace, &workspace, &workspace.join("other")]
            .into_iter()
            .enumerate()
        {
            let session_id = harutal_core::ids::SessionId::from_u128(index as u128 + 1);
            let dir = harutal_store::fs::SessionDir::for_session(&sessions, &session_id);
            dir.ensure_layout().unwrap();
            JsonlLog::for_session(&dir)
                .create(&harutal_core::events::SessionHeader::new(
                    session_id,
                    jiff::Timestamp::now(),
                    workspace.clone(),
                    "0.0.0",
                ))
                .unwrap();
        }
        let mut state = env.open();
        state.set_workspace(Some(&workspace));
        assert_eq!(state.about().workspace_session_count, 2);
        state.set_workspace(Some(&workspace.join("other")));
        assert_eq!(state.about().workspace_session_count, 1);
        state.set_workspace(None);
        assert_eq!(state.about().workspace_session_count, 0);
    }

    #[test]
    fn model_refresh_is_cancellable_and_capability_overrides_work() {
        let env = TestEnv::new(BASE_CONFIG);
        env.keychain.insert_raw("openai", "sk-test-1234");
        let mut state = env.open();
        let job = state.prepare_model_refresh("openai").unwrap();
        assert!(matches!(
            state.model_refresh_status(),
            ModelRefreshStatus::Running { .. }
        ));
        assert!(state.prepare_model_refresh("openai").is_err());
        assert!(state.cancel_model_refresh());
        assert!(matches!(
            state.model_refresh_status(),
            ModelRefreshStatus::Cancelled { .. }
        ));
        assert!(job.cancel().is_cancelled());
        assert!(!state.finish_model_refresh(job.generation(), Ok(vec![])));
        assert!(matches!(
            state.model_refresh_status(),
            ModelRefreshStatus::Cancelled { .. }
        ));
        let job = state.prepare_model_refresh("openai").unwrap();
        assert!(state.finish_model_refresh(job.generation(), Ok(vec![discovered_gpt52(750_000)])));
        assert_eq!(
            state.model_refresh_status(),
            ModelRefreshStatus::Succeeded {
                provider: "openai".to_owned(),
                count: 1,
            }
        );
        let rows = state.model_rows("openai", "gpt-5.2");
        let row = |path: &str| {
            rows.iter()
                .find(|row| row.schema_path == path)
                .unwrap()
                .clone()
        };
        assert_eq!(
            row("providers.<name>.models.<id>.context_window").effective,
            "750000"
        );
        assert_eq!(
            row("providers.<name>.models.<id>.image_input").effective,
            "true"
        );
        assert_eq!(
            row("providers.<name>.models.<id>.reasoning_replay").effective,
            "true"
        );
        assert_eq!(
            state.set_field(
                &["providers", "openai", "models", "gpt-5.2", "context_window"],
                SettingInput::Integer(1_000_000)
            ),
            CommitOutcome::Applied
        );
        assert_eq!(
            state.set_field(
                &[
                    "providers",
                    "openai",
                    "models",
                    "gpt-5.2",
                    "max_output_tokens"
                ],
                SettingInput::Integer(32_000)
            ),
            CommitOutcome::Applied
        );
        assert_eq!(
            state.set_field(
                &["providers", "openai", "models", "gpt-5.2", "image_input"],
                SettingInput::Bool(true)
            ),
            CommitOutcome::Applied
        );
        assert_eq!(
            state.set_field(
                &[
                    "providers",
                    "openai",
                    "models",
                    "gpt-5.2",
                    "reasoning",
                    "levels"
                ],
                SettingInput::List(vec![
                    "low".to_owned(),
                    "medium".to_owned(),
                    "high".to_owned(),
                ])
            ),
            CommitOutcome::Applied
        );
        assert_eq!(
            state.set_field(
                &[
                    "providers",
                    "openai",
                    "models",
                    "gpt-5.2",
                    "reasoning",
                    "default"
                ],
                SettingInput::Text("medium".to_owned())
            ),
            CommitOutcome::Applied
        );
        let rows = state.model_rows("openai", "gpt-5.2");
        let levels = rows
            .iter()
            .find(|row| row.schema_path == "providers.<name>.models.<id>.reasoning.levels")
            .unwrap();
        assert_eq!(levels.effective, "low, medium, high");
        assert_eq!(levels.provenance, Provenance::User);
        let default = rows
            .iter()
            .find(|row| row.schema_path == "providers.<name>.models.<id>.reasoning.default")
            .unwrap();
        assert_eq!(default.effective, "medium");
        let before = env.config_text();
        let outcome = state.set_field(
            &[
                "providers",
                "openai",
                "models",
                "gpt-5.2",
                "reasoning",
                "default",
            ],
            SettingInput::Text("xhigh".to_owned()),
        );
        assert!(matches!(outcome, CommitOutcome::Rejected(_)));
        assert_eq!(env.config_text(), before);
        assert_eq!(
            state.reset_field(&[
                "providers",
                "openai",
                "models",
                "gpt-5.2",
                "reasoning",
                "supported"
            ]),
            CommitOutcome::Applied
        );
        let rows = state.model_rows("openai", "gpt-5.2");
        let supported = rows
            .iter()
            .find(|row| row.schema_path == "providers.<name>.models.<id>.reasoning.supported")
            .unwrap();
        assert_eq!(supported.effective, "true");
        assert_eq!(supported.provenance, Provenance::Discovered);
        assert_eq!(
            state.add_model("openai", "manual-model"),
            CommitOutcome::Applied
        );
        assert!(
            state
                .models_for_provider("openai")
                .iter()
                .any(|model| model.id.as_ref() == "manual-model" && model.has_override)
        );
        let job = state.prepare_model_refresh("openai").unwrap();
        assert!(state.cancel_model_refresh());
        let cancelled = ProviderError::new(ProviderErrorKind::Cancelled, "cancelled");
        assert!(!state.finish_model_refresh(job.generation(), Err(cancelled)));
        assert!(matches!(
            state.model_refresh_status(),
            ModelRefreshStatus::Cancelled { .. }
        ));
    }

    #[test]
    fn model_picker_filters_and_adds_selected_models() {
        let env = TestEnv::new(BASE_CONFIG);
        env.keychain.insert_raw("openai", "sk-test-1234");
        let mut state = env.open();
        state.open_model_picker("openai");
        assert!(state.model_picker_open());
        let job = state.prepare_model_refresh("openai").unwrap();
        let mut o3 = discovered_gpt52(500_000);
        o3.id = ModelId::try_new("o3-mini".to_owned()).unwrap();
        let mut gpt53 = discovered_gpt52(2_000_000);
        gpt53.id = ModelId::try_new("gpt-5.3".to_owned()).unwrap();
        assert!(state.finish_model_refresh(
            job.generation(),
            Ok(vec![discovered_gpt52(1_000_000), o3, gpt53]),
        ));
        assert_eq!(state.model_picker_entries().len(), 3);
        let configured: Vec<String> = state
            .models_for_provider("openai")
            .into_iter()
            .map(|model| model.id.to_string())
            .collect();
        assert_eq!(
            configured,
            vec!["gpt-5.2".to_owned()],
            "discovered-only models stay out of the model selector until added"
        );
        state.set_model_picker_query("O3");
        let entries = state.model_picker_entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id.as_ref(), "o3-mini");
        assert!(!entries[0].added);
        assert!(state.toggle_model_picker_selection("o3-mini"));
        assert_eq!(state.model_picker_selection_count(), 1);
        state.set_model_picker_query("");
        assert_eq!(state.confirm_model_picker(), CommitOutcome::Applied);
        assert!(!state.model_picker_open());
        let provider_id = ProviderId::try_new("openai".to_owned()).unwrap();
        let model_id = ModelId::try_new("o3-mini".to_owned()).unwrap();
        let saved = env.store.load().unwrap();
        assert!(
            saved.config().providers[&provider_id]
                .models
                .contains_key(&model_id),
            "picked model is written as a configured entry"
        );
        let configured: Vec<String> = state
            .models_for_provider("openai")
            .into_iter()
            .map(|model| model.id.to_string())
            .collect();
        assert_eq!(configured, vec!["gpt-5.2".to_owned(), "o3-mini".to_owned()]);
        let summary = state
            .models_for_provider("openai")
            .into_iter()
            .find(|model| model.id.as_ref() == "o3-mini")
            .unwrap();
        assert!(summary.has_override && summary.discovered);
        assert_eq!(
            state.selected_model().map(ToString::to_string).as_deref(),
            Some("o3-mini")
        );
        state.open_model_picker("openai");
        let entries = state.model_picker_entries();
        let added = entries
            .iter()
            .find(|entry| entry.id.as_ref() == "o3-mini")
            .unwrap();
        assert!(added.added);
        assert_eq!(state.confirm_model_picker(), CommitOutcome::Unchanged);
        assert!(state.model_picker_open());
        state.close_model_picker();
        assert!(!state.model_picker_open());
    }

    #[test]
    fn model_picker_dialog_filters_and_adds_from_ui() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;

        let env = TestEnv::new(BASE_CONFIG);
        env.keychain.insert_raw("openai", "sk-test-1234");
        let mut state = env.open();
        state.open_model_picker("openai");
        let job = state.prepare_model_refresh("openai").unwrap();
        let mut o3 = discovered_gpt52(500_000);
        o3.id = ModelId::try_new("o3-mini".to_owned()).unwrap();
        let mut gpt53 = discovered_gpt52(2_000_000);
        gpt53.id = ModelId::try_new("gpt-5.3".to_owned()).unwrap();
        assert!(state.finish_model_refresh(
            job.generation(),
            Ok(vec![discovered_gpt52(1_000_000), o3, gpt53]),
        ));
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1024.0, 760.0))
            .with_accessibility_check(false)
            .with_context_setup(|ctx| {
                let theme = HarutalTheme::breeze_dark();
                crate::os_theme::install_fonts_for_theme(ctx, &theme);
                theme.apply_to_ctx(ctx);
            })
            .build_ui_state(
                |ui, settings: &mut SettingsState| {
                    settings.ui(ui);
                },
                state,
            );
        harness.step();
        assert!(harness.query_by_label("Add models").is_some());
        assert!(harness.query_by_label("Search").is_some());
        assert!(harness.query_by_label("gpt-5.3").is_some());
        assert!(harness.query_by_label("o3-mini").is_some());
        harness.state_mut().set_model_picker_query("o3");
        harness.step();
        assert!(
            harness.query_by_label("gpt-5.3").is_none(),
            "search filters discovered models"
        );
        assert!(harness.query_by_label("o3-mini").is_some());
        harness.get_by_label("o3-mini").click_accesskit();
        harness.step();
        harness.step();
        harness.get_by_label("Add selected (1)").click_accesskit();
        harness.step();
        assert!(!harness.state().model_picker_open());
        let provider_id = ProviderId::try_new("openai".to_owned()).unwrap();
        let saved = env.store.load().unwrap();
        assert!(
            saved.config().providers[&provider_id]
                .models
                .contains_key(&ModelId::try_new("o3-mini".to_owned()).unwrap())
        );
    }

    #[test]
    fn model_parameter_editor_renders_groups_and_updates_capabilities() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;

        let env = TestEnv::new(BASE_CONFIG);
        let mut state = env.open();
        assert_eq!(state.add_model("openai", "gpt-5.2"), CommitOutcome::Applied);
        assert_eq!(
            state.set_field(
                &[
                    "providers",
                    "openai",
                    "models",
                    "gpt-5.2",
                    "reasoning",
                    "levels"
                ],
                SettingInput::List(vec!["low".to_owned(), "high".to_owned()])
            ),
            CommitOutcome::Applied
        );
        assert_eq!(
            state.set_field(
                &[
                    "providers",
                    "openai",
                    "models",
                    "gpt-5.2",
                    "reasoning",
                    "default"
                ],
                SettingInput::Text("low".to_owned())
            ),
            CommitOutcome::Applied
        );
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1024.0, 900.0))
            .with_accessibility_check(false)
            .with_context_setup(|ctx| {
                let theme = HarutalTheme::breeze_dark();
                crate::os_theme::install_fonts_for_theme(ctx, &theme);
                theme.apply_to_ctx(ctx);
            })
            .build_ui_state(
                |ui, settings: &mut SettingsState| {
                    settings.ui(ui);
                },
                state,
            );
        harness.step();
        for label in [
            "Model parameters",
            "Context window",
            "Max output tokens",
            "Input types",
            "Text",
            "Image",
            "Reasoning levels",
            "Reasoning supported",
            "Levels",
            "Add level",
            "Default level",
            "Capabilities",
            "Tool calling",
            "Reasoning replay",
        ] {
            assert!(
                harness.query_by_label(label).is_some(),
                "model parameter editor must render {label}"
            );
        }
        assert!(
            harness.query_by_label("Context & output").is_some(),
            "model parameter editor renders its Context & output group heading"
        );
        harness.get_by_label("Image").click_accesskit();
        harness.step();
        assert!(
            env.config_text().contains("image_input = true"),
            "Image checkbox writes the image_input override"
        );
        let levels_path = "providers.openai.models.gpt-5.2.reasoning.levels";
        harness
            .state_mut()
            .drafts
            .insert(format!("{levels_path}#new"), "max".to_owned());
        harness.get_by_label("Add level").click_accesskit();
        harness.step();
        let rows = harness.state().model_rows("openai", "gpt-5.2");
        let levels = rows
            .iter()
            .find(|row| row.schema_path.ends_with(".reasoning.levels"))
            .unwrap();
        assert_eq!(levels.effective, "low, high, max");
        harness
            .get_all_by_label("Remove")
            .next()
            .unwrap()
            .click_accesskit();
        harness.step();
        let rows = harness.state().model_rows("openai", "gpt-5.2");
        let levels = rows
            .iter()
            .find(|row| row.schema_path.ends_with(".reasoning.levels"))
            .unwrap();
        assert_eq!(levels.effective, "high, max");
    }

    #[test]
    fn headless_ui_renders_all_tabs_and_dialogs() {
        let env = TestEnv::new(BASE_CONFIG);
        let mut state = env.open();
        for tab in SettingsTab::ALL {
            state.select_tab(tab);
            let ctx = egui::Context::default();
            crate::app::install_system_fonts(&ctx);
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                state.ui(ui);
            });
            output.textures_delta.clear();
        }
        assert_eq!(state.add_model("openai", "gpt-5.3"), CommitOutcome::Applied);
        state.set_mid_session(true);
        let outcome = state.set_field(
            &["agent", "model"],
            SettingInput::Text("gpt-5.3".to_owned()),
        );
        assert_eq!(
            outcome,
            CommitOutcome::Pending(ConfirmationKind::MidSessionSwitch)
        );
        let ctx = egui::Context::default();
        crate::app::install_system_fonts(&ctx);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            state.ui(ui);
        });
        output.textures_delta.clear();
    }

    #[test]
    fn exact_token_threshold_inputs_and_typing_tooltip_render_above_field() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;

        let env = TestEnv::new(BASE_CONFIG);
        let mut state = env.open();

        // Exact token count via text field persists as TOML integer.
        assert_eq!(
            state.set_text_field(&["compaction", "reminder_ratio"], "350000"),
            CommitOutcome::Applied
        );
        assert!(env.config_text().contains("reminder_ratio = 350000"));
        // Percentage string persists as TOML float ratio.
        assert_eq!(
            state.set_text_field(&["compaction", "hard_push_ratio"], "55%"),
            CommitOutcome::Applied
        );
        assert!(env.config_text().contains("hard_push_ratio = 0.55"));
        let preview = state.compaction_preview();
        assert_eq!(preview.reminder_threshold, 350_000);
        assert_eq!(preview.hard_push_threshold, 550_000);

        // Focusing a threshold field displays the syntax + live meaning tooltip strictly above it.
        state.select_tab(SettingsTab::Compaction);
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1024.0, 760.0))
            .with_accessibility_check(false)
            .with_context_setup(|ctx| {
                let theme = HarutalTheme::breeze_dark();
                crate::os_theme::install_fonts_for_theme(ctx, &theme);
                theme.apply_to_ctx(ctx);
            })
            .build_ui_state(
                |ui, settings: &mut SettingsState| {
                    settings.ui(ui);
                },
                state,
            );
        harness.step();
        let input_node = harness
            .query_all_by_role(egui::accesskit::Role::TextInput)
            .next()
            .expect("reminder threshold input");
        let input_rect = input_node.rect();
        input_node.click();
        harness.step();
        harness.step();
        let tip_label = harness
            .query_by_label_contains("Enter % (or 0.xx)")
            .expect("typing tooltip must appear while threshold input is focused");
        assert!(
            tip_label.rect().bottom() <= input_rect.top(),
            "threshold typing tooltip {:?} must render above the focused input {:?}",
            tip_label.rect(),
            input_rect
        );
        assert!(
            harness
                .query_by_label_contains("350,000 tokens (35.0% of 1,000,000)")
                .is_some(),
            "typing tooltip should preview live resolved meaning"
        );
    }

    #[test]
    fn provider_api_key_ui_hides_raw_env_syntax_and_toggles_derived_env_var() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;

        let env = TestEnv::new("version = 1\n");
        let mut state = env.open();
        let draft = NewProviderDraft {
            id: "fireworks-nexus".to_owned(),
            display_name: "Fireworks Nexus".to_owned(),
            base_url: "https://api.fireworks.ai/inference/v1".to_owned(),
            api: "responses".to_owned(),
            response_state: "autodetect".to_owned(),
            use_env_var: false,
            api_key: "sk-fireworks-test-9999".to_owned(),
            credential: String::new(),
        };
        assert_eq!(state.add_provider(&draft), CommitOutcome::Applied);
        assert!(!env.config_text().contains("sk-fireworks-test-9999"));
        assert!(
            env.config_text()
                .contains("credential = \"credential:fireworks-nexus\"")
        );
        let display = state.credential_display("fireworks-nexus").unwrap();
        assert!(display.configured);
        assert!(display.masked.contains("9999"));

        state.select_tab(SettingsTab::ProviderModel);
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1024.0, 760.0))
            .with_accessibility_check(false)
            .with_context_setup(|ctx| {
                let theme = HarutalTheme::breeze_dark();
                crate::os_theme::install_fonts_for_theme(ctx, &theme);
                theme.apply_to_ctx(ctx);
            })
            .build_ui_state(
                |ui, settings: &mut SettingsState| {
                    settings.ui(ui);
                },
                state,
            );
        harness.step();
        assert!(
            harness.query_by_label("FIREWORKS_NEXUS_API_KEY").is_some(),
            "Settings must display derived env var name FIREWORKS_NEXUS_API_KEY"
        );
        assert!(
            harness
                .query_by_label_contains("credential:fireworks-nexus")
                .is_none(),
            "Settings GUI must not show raw credential: reference syntax"
        );
        harness.get_by_label("Use environment variable").click();
        harness.step();
        harness.step();
        assert!(
            env.config_text()
                .contains("credential = \"env:FIREWORKS_NEXUS_API_KEY\""),
            "checking Use environment variable must persist env:FIREWORKS_NEXUS_API_KEY"
        );
        harness.get_by_label("Use environment variable").click();
        harness.step();
        harness.step();
        assert!(
            env.config_text()
                .contains("credential = \"credential:fireworks-nexus\""),
            "unchecking Use environment variable must return to stored API key"
        );
    }
}
