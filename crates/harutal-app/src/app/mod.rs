//! Native eframe application shell and panel coordination.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui::{Color32, Key, Margin, Modifiers, Order, Rect, RichText, Sense, Stroke};
use egui_phosphor::regular as icon;
use harutal_agent::protocol::{
    ChildSessionObserver, SessionCommand, SessionStatus, SourceReattachment, UiEvent,
};
use harutal_agent::tools::pipeline::{EventSink, ProgramClockPause};
use harutal_agent::{
    ContextBudget, ContextTools, MontyRuntime, MontyRuntimeConfig, SecretRedactor, SessionActor,
    SessionActorConfig, SessionEventSink, SessionResetSink,
};
use harutal_config::credentials::CredentialStore;
use harutal_config::schema::{ConfigError, ConfigV1};
use harutal_config::store::ConfigStore;
use harutal_config::xdg::XdgRoots;
use harutal_core::SecretString;
use harutal_core::content::ImageRef;
use harutal_core::error::ToolError;
use harutal_core::events::{EventEnvelope, SessionEvent, SessionHeader};
use harutal_core::ids::Sha256Digest;
use harutal_core::ids::{BlockId, ModelId, ProviderId, ReasoningLevel, Seq, SessionId};
use harutal_core::llm::{
    DiscoveredModel, ModelCapabilities, ModelDiscoveryRequest, ProviderError, ProviderErrorKind,
    UsageStats,
};
use harutal_core::policy::{ApprovalDecision, PermissionMode};
use harutal_core::tools::{ContextSourceArgs, ContextSourceOutput};
use harutal_core::traits::{CancelToken, CodeRuntime, LlmClient};
use harutal_host::{HostService, HostServiceConfig, InProcessHost};
use harutal_host_proto::{HostClient, HostEvent};
use harutal_llm::{
    ConcurrencyLimitedLlmClient, HttpLlmClient, ModelConcurrencyGate, ModelDiscovery,
    ProviderResolver,
};
use harutal_store::fs::SessionDir;
use harutal_store::jsonl::{JsonlLog, JsonlWriter, LogCursor};
use harutal_store::lock::SessionLock;
use harutal_store::projection::{SessionSummary, read_session_summary};
use secrecy::ExposeSecret as _;
use thiserror::Error;
use tokio::sync::mpsc;

use crate::approval_card::{
    ApprovalCardAction, ApprovalCardData, ApprovalCardState, show_approval_card_with_tooltips,
};
use crate::composer::{
    ComposerEnvironment, ComposerFooterControls, ComposerImageLimits, ComposerModelOption,
    ComposerOutput, ComposerServices, ComposerState, PendingImage, SendRequest, WorkState,
    show_with_footer as show_composer,
};
use crate::context_meter::{ContextMeterModel, FullCompactionOutcome, FullCompactionState};
use crate::context_tape::{ContextTapeAction, ContextTapeState, show_context_tape};
use crate::inspector::{collect_session_file_changes_for_workspace, latest_turn_id};
use crate::mission::{
    MissionAction, MissionApprovalReviewState, SIDEBAR_MEDIUM_WIDTH, show_mission_approval_review,
};
use crate::os_theme::{
    BREAKPOINT_SIDEBAR_DRAWER, HarutalTheme, PortalAppearance, READING_MAX_WIDTH,
    SIDEBAR_DEFAULT_WIDTH, centered_column, install_fonts_for_theme, paint_brand_wordmark,
    paint_pinch_h_logo, spawn_portal_theme_watcher,
};
use crate::paradox_tooltip::{ParadoxTooltipState, TooltipAction, TooltipData};
use crate::review::{ReviewAction, ReviewState, show_review};
use crate::session_bridge::SessionBridge;
use crate::settings::{
    CommitOutcome, ModelRefreshJob, ModelRefreshStatus, SettingsAction, SettingsState, SettingsTab,
};
use crate::sidebar::{
    MAX_SESSION_TITLE_CHARS, SessionTopBarOptions, SidebarAction, SidebarNavState, SidebarOptions,
    TopBarAction, WorkspaceMode, pick_workspace_folder, sanitize_untrusted_text,
    show_session_top_bar, show_sidebar_with_options, show_utility_top_bar, workspace_display_name,
};
use crate::skills_browser::{SkillsBrowserState, show_skills_browser};
use crate::suggestion_popover::{SuggestionPopoverState, show_suggestion_popover};
use crate::timeline::{
    TimelineAction, TimelineOptions, request_block_jump, request_summary_jump,
    show_timeline_with_options,
};
use crate::view_model::{
    AppViewModel, Notice, SessionListItem, SessionLoadError, SessionUiStatus, SessionViewModel,
    SourceCandidate, format_reattached_source_block,
};
use crate::warnings_drawer::{WarningsDrawerState, show_warnings_drawer};

/// Unicode-character page size for the bounded verbatim user-source viewer.
const SOURCE_VIEWER_PAGE_CHARS: u64 = 8_000;
/// Shortest wait between two durable session reloads triggered by appended events.
const RELOAD_MIN_INTERVAL: Duration = Duration::from_millis(120);
/// A reload must be followed by this many times its own cost before the next one starts, so a
/// long session cannot spend the whole UI thread re-deriving its projection.
const RELOAD_COST_FACTOR: u32 = 4;

/// Largest share of the central pane the composer bottom panel may occupy.
///
/// The panel is content-sized, so an unbounded draft would otherwise grow it past the viewport
/// and leave the timeline with no height at all.
const COMPOSER_MAX_HEIGHT_FRACTION: f32 = 0.45;
/// Floor for the composer panel cap so short viewports still show a usable composer card.
const COMPOSER_MAX_HEIGHT_FLOOR: f32 = 240.0;

/// Minimum width of the docked left sidebar while side-by-side with the session canvas.
const SIDEBAR_MIN_WIDTH: f32 = 200.0;
/// Minimum central stage width preserved while dragging the sidebar side-by-side.
/// Dragging past this readability floor snaps cleanly into full-width expanded mode.
const SIDEBAR_MIN_STAGE_WIDTH: f32 = 420.0;
/// Maximum fraction of the viewport the sidebar can occupy side-by-side before snapping.
const SIDEBAR_SNAP_FRACTION: f32 = 0.65;
/// Extra drag distance past the side-by-side limit before snapping to full-width overview.
const SIDEBAR_SNAP_PULL_PX: f32 = 24.0;
/// Upper cap for the remembered side-by-side width restored when collapsing from full-width.
const SIDEBAR_SAVED_WIDTH_CAP: f32 = 560.0;

/// Installs Harutal's bundled OFL-1.1 brand & fallback fonts plus host system-font fallback
/// (`egui_system_font_provider`) for native and headless contexts.
pub fn install_system_fonts(context: &egui::Context) {
    install_fonts_for_theme(context, &HarutalTheme::breeze_dark());
}

/// Failure to initialize the native application shell.
#[derive(Debug, Error)]
pub enum AppInitError {
    /// XDG paths could not be resolved from the environment.
    #[error("failed to resolve XDG paths: {0}")]
    Xdg(#[from] ConfigError),
    /// The current directory or worker path could not be read.
    #[error("filesystem access failed: {0}")]
    Io(#[source] std::io::Error),
    /// The Tokio runtime could not be started.
    #[error("failed to start the Tokio runtime: {0}")]
    Runtime(#[source] std::io::Error),
    /// The Harutal-owned Monty worker binary was not found.
    #[error("Monty worker binary not found near {0}; build harutal-monty-worker")]
    WorkerMissing(PathBuf),
}

type OpenLogsHandler = Box<dyn FnMut(&Path)>;
type ModelRefreshResult = (u64, Result<Vec<DiscoveredModel>, ProviderError>);

/// Forwards live UI events emitted by child subagent sessions into the GUI event loop.
struct AppChildSessionObserver {
    sender: mpsc::UnboundedSender<(SessionId, UiEvent)>,
    ctx: egui::Context,
}

impl ChildSessionObserver for AppChildSessionObserver {
    fn on_child_event(&self, child_session_id: SessionId, event: UiEvent) {
        if self.sender.send((child_session_id, event)).is_err() {
            // The GUI event loop is gone (shutdown); drop the event without panicking.
            return;
        }
        self.ctx.request_repaint();
    }
}

/// Resolves per-provider credentials and capabilities from live configuration.
struct AppProviderResolver {
    config: std::sync::RwLock<ConfigV1>,
    credentials: CredentialStore,
    discovery: ModelDiscovery,
}

impl AppProviderResolver {
    fn new(config: ConfigV1, credentials: CredentialStore, cache_dir: PathBuf) -> Self {
        Self {
            config: std::sync::RwLock::new(config),
            credentials,
            discovery: ModelDiscovery::new(cache_dir),
        }
    }

    fn set_config(&self, config: ConfigV1) {
        let mut guard = self
            .config
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = config;
    }

    fn config_snapshot(&self) -> ConfigV1 {
        self.config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn discovered_for(
        &self,
        config: &ConfigV1,
        provider_id: &ProviderId,
        model_id: &ModelId,
    ) -> Option<DiscoveredModel> {
        let provider = config.providers.get(provider_id)?;
        let request = ModelDiscoveryRequest {
            provider: provider_id.clone(),
            base_url: provider.base_url.clone(),
            api: provider.api,
        };
        let models = self.discovery.cached(&request)?;
        models.into_iter().find(|entry| entry.id == *model_id)
    }

    fn capabilities_for(
        &self,
        config: &ConfigV1,
        provider_id: &ProviderId,
        model_id: &ModelId,
    ) -> ModelCapabilities {
        let discovered = self.discovered_for(config, provider_id, model_id);
        config
            .resolve_model_capabilities(provider_id, model_id, discovered.as_ref())
            .unwrap_or_else(|_| ModelCapabilities::conservative_fallback())
    }

    fn agent_capabilities(&self, config: &ConfigV1) -> ModelCapabilities {
        let Some(model_id) = config.agent.model.as_ref() else {
            return ModelCapabilities::conservative_fallback();
        };
        let discovered = self.discovered_for(config, &config.agent.provider, model_id);
        match config.resolve_agent_capabilities(discovered.as_ref()) {
            Ok(capabilities) => capabilities,
            Err(_) => self.capabilities_for(config, &config.agent.provider, model_id),
        }
    }

    /// Builds the host redactor from every currently resolvable provider credential.
    ///
    /// Matches the actor's redactor initialization so GUI source retrieval and staging redact
    /// the same resolved secret values before anything is shown or sent.
    fn resolved_redactor(&self) -> Result<SecretRedactor, String> {
        let config = self.config_snapshot();
        let mut redactor = SecretRedactor::empty();
        for provider_id in config.providers.keys() {
            if let Ok(secret) = ProviderResolver::credential(self, provider_id) {
                let value = secret.expose_secret();
                if !value.is_empty() {
                    redactor.add_secret(value).map_err(|error| {
                        format!("failed to initialize the secret redactor: {error}")
                    })?;
                }
            }
        }
        Ok(redactor)
    }
}

impl ProviderResolver for AppProviderResolver {
    fn credential(&self, provider: &ProviderId) -> Result<SecretString, ProviderError> {
        let config = self.config_snapshot();
        let Some(provider_config) = config.providers.get(provider) else {
            return Err(ProviderError::new(
                ProviderErrorKind::Auth,
                format!("provider `{}` is not configured", provider.as_ref()),
            ));
        };
        self.credentials
            .resolve_with_source(&provider_config.credential)
            .map(|resolved| resolved.into_secret())
            .map_err(|error| {
                ProviderError::new(
                    ProviderErrorKind::Auth,
                    format!("credential unavailable: {error}"),
                )
            })
    }

    fn capabilities(&self, provider: &ProviderId, model: &ModelId) -> ModelCapabilities {
        let config = self.config_snapshot();
        self.capabilities_for(&config, provider, model)
    }

    fn max_retries(&self, provider: &ProviderId) -> u32 {
        let config = self.config_snapshot();
        config
            .providers
            .get(provider)
            .map_or(0, |entry| entry.max_retries)
    }

    fn timeout(&self, provider: &ProviderId) -> Duration {
        let config = self.config_snapshot();
        let millis = config
            .providers
            .get(provider)
            .map_or(600_000, |entry| entry.timeout_ms);
        if millis == 0 {
            Duration::from_secs(600)
        } else {
            Duration::from_millis(millis)
        }
    }
}

struct AppParts {
    ctx: egui::Context,
    xdg: XdgRoots,
    workspace: Option<PathBuf>,
    runtime: tokio::runtime::Handle,
    owned_runtime: Option<tokio::runtime::Runtime>,
    worker_binary: PathBuf,
    settings: SettingsState,
    resolver: Arc<AppProviderResolver>,
    llm: Arc<HttpLlmClient>,
    host_client: Option<Arc<dyn HostClient>>,
    open_logs: OpenLogsHandler,
    portal_theme_rx: Option<mpsc::UnboundedReceiver<PortalAppearance>>,
}

/// Bounded verbatim viewer state for one original user-message source.
#[derive(Debug, Clone)]
struct SourceViewer {
    /// Session owning the source event.
    session_id: SessionId,
    /// Typed source event sequence being viewed.
    seq: Seq,
    /// Current Unicode-character page offset.
    offset: u64,
    /// Page size in Unicode characters.
    limit: u64,
    /// Last loaded page, when readable.
    output: Option<ContextSourceOutput>,
    /// Typed unavailable reason when archived sealed history cannot be read.
    unavailable: Option<String>,
    /// Other read error, shown without enabling staging.
    error: Option<String>,
}

/// Image shown in the in-app lightbox preview modal.
#[derive(Debug, Clone)]
struct LightboxPreview {
    /// Metadata rendered in the modal header and chips.
    image: ImageRef,
    /// Encoded bytes for a staged composer attachment that is not in the session blob store yet.
    inline_bytes: Option<Vec<u8>>,
}

impl LightboxPreview {
    /// Builds a preview for a committed session image read from the session blob store.
    fn from_session(image: ImageRef) -> Self {
        Self {
            image,
            inline_bytes: None,
        }
    }

    /// Builds a preview for a staged composer attachment held only in memory.
    fn from_attachment(attachment: &PendingImage) -> Self {
        let bytes = attachment.bytes();
        let image = ImageRef {
            sha256: Sha256Digest::from_bytes(bytes),
            media_type: attachment.media_type(),
            bytes: attachment.byte_len(),
            width: attachment.width(),
            height: attachment.height(),
            name: attachment.name().map(str::to_owned),
        };
        Self {
            image,
            inline_bytes: Some(bytes.to_vec()),
        }
    }
}

/// Mutually exclusive blocking modal currently open over the main workspace.
#[derive(Debug, Clone)]
enum ActiveModal {
    /// Full-resolution in-app image lightbox.
    Lightbox(LightboxPreview),
    /// Bounded verbatim viewer for one original user-message source.
    SourceViewer(SourceViewer),
}

struct FullCompactionTracking {
    state: FullCompactionState,
}

/// Cached sidebar summary plus the log-file identity it was derived from.
struct CachedSessionSummary {
    file_len: u64,
    modified: Option<std::time::SystemTime>,
    summary: SessionSummary,
}

struct CachedFileChanges {
    session_id: SessionId,
    durable_revision: u64,
    timeline_len: usize,
    workspace: Option<PathBuf>,
    changes: Arc<Vec<crate::inspector::SessionFileChange>>,
}

/// Cached per-block review source candidates keyed on the session revision they were built from.
struct CachedReviewSources {
    session_id: SessionId,
    durable_revision: u64,
    timeline_len: usize,
    block_ids: Vec<BlockId>,
    sources: Arc<BTreeMap<BlockId, Vec<SourceCandidate>>>,
}

/// Cached composer reasoning levels keyed on the applied config revision.
struct CachedReasoningLevels {
    revision: u64,
    levels: Vec<ReasoningLevel>,
}

/// Native `eframe` application shell owning one open workspace and its session panels.
pub struct HarutalApp {
    ctx: egui::Context,
    xdg: XdgRoots,
    theme: HarutalTheme,
    view: AppViewModel,
    settings: SettingsState,
    settings_open: bool,
    skills_open: bool,
    warnings_drawer: WarningsDrawerState,
    suggestion_popover: SuggestionPopoverState,
    skills_browser: SkillsBrowserState,
    host_client: Option<Arc<dyn HostClient>>,
    skills_async_tx: mpsc::UnboundedSender<skills::SkillsAsyncResult>,
    skills_async_rx: mpsc::UnboundedReceiver<skills::SkillsAsyncResult>,
    host_subscriptions: BTreeMap<SessionId, mpsc::Receiver<HostEvent>>,
    workspace_mode: WorkspaceMode,
    sidebar_open: bool,
    sidebar_expanded: bool,
    sidebar_width: f32,
    sidebar_saved_width: f32,
    context_tape: ContextTapeState,
    review: ReviewState,
    cached_file_changes: Option<CachedFileChanges>,
    cached_review_sources: Option<CachedReviewSources>,
    cached_reasoning_levels: Option<CachedReasoningLevels>,
    config_revision: u64,
    sidebar_drawer_open: bool,
    sidebar_nav: SidebarNavState,
    active_modal: Option<ActiveModal>,
    tooltips: ParadoxTooltipState,
    composer_services: ComposerServices,
    composers: BTreeMap<SessionId, ComposerState>,
    approval_state: ApprovalCardState,
    mission_review: MissionApprovalReviewState,
    runtime: tokio::runtime::Handle,
    owned_runtime: Option<tokio::runtime::Runtime>,
    worker_binary: PathBuf,
    resolver: Arc<AppProviderResolver>,
    llm: Arc<dyn LlmClient>,
    concurrency_gate: Arc<ModelConcurrencyGate>,
    open_logs: OpenLogsHandler,
    child_observer: Arc<dyn ChildSessionObserver>,
    child_observer_rx: mpsc::UnboundedReceiver<(SessionId, UiEvent)>,
    pending_child_events: BTreeMap<SessionId, Vec<UiEvent>>,
    bridges: BTreeMap<SessionId, SessionBridge>,
    session_runtimes: BTreeMap<SessionId, Arc<MontyRuntime>>,
    in_memory_sessions: BTreeMap<SessionId, SessionListItem>,
    full_compaction: BTreeMap<SessionId, FullCompactionTracking>,
    /// Where the GUI stopped reading each session log, so a reload reads only appended events.
    session_cursors: BTreeMap<SessionId, LogCursor>,
    /// Sidebar summaries keyed by session, reused while the log file is unchanged so a list
    /// refresh never re-parses every session log on the UI thread.
    session_summaries: BTreeMap<SessionId, CachedSessionSummary>,
    /// Sessions whose appended events still need a durable reload, and whether the reload is
    /// forced past the reload interval (the session just went idle or ended a turn).
    pending_reloads: BTreeMap<SessionId, bool>,
    last_reload_at: Option<Instant>,
    last_reload_cost: Duration,
    model_refresh_rx: Option<mpsc::UnboundedReceiver<ModelRefreshResult>>,
    portal_theme_rx: Option<mpsc::UnboundedReceiver<PortalAppearance>>,
    closed: bool,
    #[cfg(test)]
    observed_stream_deltas: usize,
    #[cfg(test)]
    observed_stream_text: String,
}

impl HarutalApp {
    /// Creates the native application from the current environment and working directory.
    ///
    /// Startup reads configuration and session logs only; it never performs network requests.
    ///
    /// # Errors
    ///
    /// Returns [`AppInitError`] when XDG paths, the workspace directory, the Tokio runtime, or
    /// the Monty worker binary cannot be resolved.
    pub fn new(cc: &eframe::CreationContext<'_>) -> Result<Self, AppInitError> {
        let xdg = XdgRoots::from_env()?;
        let cwd = std::env::current_dir().map_err(AppInitError::Io)?;
        let workspace = canonicalize_or(cwd);
        let worker_binary = resolve_worker_binary()?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(AppInitError::Runtime)?;
        let handle = runtime.handle().clone();
        let settings = SettingsState::open(
            ConfigStore::from_roots(&xdg),
            CredentialStore::with_os_keychain(xdg.credentials_file()),
            &xdg,
        );
        let config = settings.config().clone();
        let resolver = Arc::new(AppProviderResolver::new(
            config,
            CredentialStore::with_os_keychain(xdg.credentials_file()),
            xdg.cache_dir(),
        ));
        let resolver_trait: Arc<dyn ProviderResolver> =
            Arc::<AppProviderResolver>::clone(&resolver);
        let llm = Arc::new(HttpLlmClient::new(resolver_trait, xdg.cache_dir()));
        let host_cfg = HostServiceConfig {
            worker_binary: Some(worker_binary.clone()),
            ..HostServiceConfig::new(xdg.clone())
        };
        let host_llm: Arc<dyn LlmClient> = Arc::clone(&llm) as Arc<dyn LlmClient>;
        let host_client: Option<Arc<dyn HostClient>> = HostService::with_llm(
            host_cfg,
            host_llm,
            CredentialStore::with_os_keychain(xdg.credentials_file()),
            CredentialStore::with_os_keychain(xdg.credentials_file()),
        )
        .ok()
        .map(|service| Arc::new(InProcessHost::new(service)) as Arc<dyn HostClient>);
        let open_logs: OpenLogsHandler = Box::new(|path: &Path| open_logs_with_system(path));
        let portal_theme_rx = Some(spawn_portal_theme_watcher(&handle, cc.egui_ctx.clone()));
        Ok(Self::from_parts(AppParts {
            ctx: cc.egui_ctx.clone(),
            xdg,
            workspace: Some(workspace),
            runtime: handle,
            owned_runtime: Some(runtime),
            worker_binary,
            settings,
            resolver,
            llm,
            host_client,
            open_logs,
            portal_theme_rx,
        }))
    }

    fn from_parts(parts: AppParts) -> Self {
        let AppParts {
            ctx,
            xdg,
            workspace,
            runtime,
            owned_runtime,
            worker_binary,
            settings,
            resolver,
            llm,
            host_client,
            open_logs,
            portal_theme_rx,
        } = parts;
        let (skills_async_tx, skills_async_rx) = mpsc::unbounded_channel();
        let config = settings.config().clone();
        resolver.set_config(config.clone());
        let concurrency_gate = Arc::new(ModelConcurrencyGate::new());
        concurrency_gate.apply_limits(&model_concurrency_limits(&config));
        let llm: Arc<dyn LlmClient> = Arc::new(ConcurrencyLimitedLlmClient::new(
            llm,
            Arc::clone(&concurrency_gate),
        ));
        let (child_observer_tx, child_observer_rx) = mpsc::unbounded_channel();
        let child_observer: Arc<dyn ChildSessionObserver> = Arc::new(AppChildSessionObserver {
            sender: child_observer_tx,
            ctx: ctx.clone(),
        });
        let mut view = AppViewModel::new();
        let capabilities = resolver.agent_capabilities(&config);
        if let Err(error) = view.apply_config(&config, &capabilities) {
            view.push_notice(Notice::error(format!("Configuration error: {error}")));
        }
        let prefer_light = ctx.theme() == egui::Theme::Light;
        let theme = HarutalTheme::detect_from_env(prefer_light);
        theme.apply_to_ctx(&ctx);
        let mut app = Self {
            ctx,
            xdg,
            theme,
            view,
            settings,
            settings_open: false,
            skills_open: false,
            warnings_drawer: WarningsDrawerState::default(),
            suggestion_popover: SuggestionPopoverState::default(),
            skills_browser: SkillsBrowserState::default(),
            host_client,
            skills_async_tx,
            skills_async_rx,
            host_subscriptions: BTreeMap::new(),
            workspace_mode: WorkspaceMode::Session,
            sidebar_open: true,
            sidebar_expanded: false,
            sidebar_width: SIDEBAR_DEFAULT_WIDTH,
            sidebar_saved_width: SIDEBAR_DEFAULT_WIDTH,
            context_tape: ContextTapeState::default(),
            review: ReviewState::default(),
            cached_file_changes: None,
            cached_review_sources: None,
            cached_reasoning_levels: None,
            config_revision: 0,
            sidebar_drawer_open: false,
            sidebar_nav: SidebarNavState::default(),
            active_modal: None,
            tooltips: ParadoxTooltipState::default(),
            composer_services: ComposerServices::native(&runtime),
            composers: BTreeMap::new(),
            approval_state: ApprovalCardState::default(),
            mission_review: MissionApprovalReviewState::default(),
            runtime,
            owned_runtime,
            worker_binary,
            resolver,
            llm,
            concurrency_gate,
            open_logs,
            child_observer,
            child_observer_rx,
            pending_child_events: BTreeMap::new(),
            bridges: BTreeMap::new(),
            session_runtimes: BTreeMap::new(),
            in_memory_sessions: BTreeMap::new(),
            full_compaction: BTreeMap::new(),
            session_cursors: BTreeMap::new(),
            session_summaries: BTreeMap::new(),
            pending_reloads: BTreeMap::new(),
            last_reload_at: None,
            last_reload_cost: Duration::ZERO,
            model_refresh_rx: None,
            portal_theme_rx,
            closed: false,
            #[cfg(test)]
            observed_stream_deltas: 0,
            #[cfg(test)]
            observed_stream_text: String::new(),
        };
        if let Some(workspace) = workspace {
            app.open_workspace(workspace);
        } else {
            app.refresh_skills_and_warnings();
        }
        app
    }

    /// Closes every session actor and runtime and shuts down an owned Tokio runtime.
    pub fn shutdown(&mut self) {
        if self.closed {
            return;
        }
        self.close_all_sessions();
        self.closed = true;
        if let Some(runtime) = self.owned_runtime.take() {
            drop(runtime);
        }
    }

    fn open_workspace(&mut self, path: PathBuf) {
        let canonical = canonicalize_or(path);
        self.settings.set_workspace(Some(&canonical));
        self.close_all_sessions();
        self.composers.clear();
        self.in_memory_sessions.clear();
        self.full_compaction.clear();
        self.view.open_workspace(canonical);
        self.refresh_session_list();
        self.refresh_skills_and_warnings();
        let first = self.view.sessions.first().map(|item| item.session_id);
        if let Some(session_id) = first {
            self.select_session(session_id);
        } else {
            self.new_session();
        }
    }

    fn open_workspace_from_picker(&mut self) {
        if let Some(path) = pick_workspace_folder(&self.runtime) {
            self.open_workspace(path);
        }
    }

    fn refresh_session_list(&mut self) {
        let Some(workspace) = self.view.workspace.clone() else {
            self.view.set_sessions(Vec::new());
            return;
        };
        let sessions_root = self.xdg.sessions_dir();
        let mut all_summaries: Vec<SessionSummary> = Vec::new();
        match fs::read_dir(&sessions_root) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if !path.is_dir() {
                        continue;
                    }
                    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                        continue;
                    };
                    let Ok(session_id) = name.parse::<SessionId>() else {
                        continue;
                    };
                    let events_path = path.join("events.jsonl");
                    let Ok(metadata) = fs::metadata(&events_path) else {
                        continue;
                    };
                    if !metadata.is_file() {
                        continue;
                    }
                    let file_len = metadata.len();
                    let modified = metadata.modified().ok();
                    let summary = match self.session_summaries.get(&session_id) {
                        Some(cached)
                            if cached.file_len == file_len && cached.modified == modified =>
                        {
                            cached.summary.clone()
                        }
                        _ => {
                            let log = JsonlLog::new(events_path);
                            let Ok(summary) = read_session_summary(&log) else {
                                continue;
                            };
                            self.session_summaries.insert(
                                session_id,
                                CachedSessionSummary {
                                    file_len,
                                    modified,
                                    summary: summary.clone(),
                                },
                            );
                            summary
                        }
                    };
                    all_summaries.push(summary);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                self.view.push_notice(Notice::error(format!(
                    "Could not read sessions directory: {error}"
                )));
            }
        }
        let workspace_roots: BTreeSet<SessionId> = all_summaries
            .iter()
            .filter(|summary| {
                summary.lineage.is_none() && canonicalize_or(summary.workspace.clone()) == workspace
            })
            .map(|summary| summary.session_id)
            .collect();
        let mut items: Vec<SessionListItem> = Vec::new();
        let mut seen: BTreeSet<SessionId> = BTreeSet::new();
        for summary in &all_summaries {
            let belongs_to_workspace = canonicalize_or(summary.workspace.clone()) == workspace
                || summary
                    .lineage
                    .as_ref()
                    .is_some_and(|lineage| workspace_roots.contains(&lineage.root_session_id));
            if belongs_to_workspace {
                seen.insert(summary.session_id);
                items.push(SessionListItem::from(summary));
            }
        }
        self.in_memory_sessions.retain(|id, _| !seen.contains(id));
        for (id, item) in &self.in_memory_sessions {
            if !seen.contains(id) && item.workspace == workspace {
                items.push(item.clone());
            }
        }
        self.view.set_sessions(items);
    }

    fn new_session(&mut self) {
        let Some(workspace) = self.view.workspace.clone() else {
            return;
        };
        let session_id = SessionId::from_u128(uuid::Uuid::now_v7().as_u128());
        let now = jiff::Timestamp::now();
        let item = SessionListItem {
            session_id,
            workspace: workspace.clone(),
            created_at: now,
            updated_at: now,
            preview: None,
            preview_role: None,
            title: None,
            running: false,
            lineage: None,
        };
        self.in_memory_sessions.insert(session_id, item.clone());
        self.view.upsert_session_list_item(item);
        self.view
            .upsert_session(SessionViewModel::from_events(session_id, workspace, &[]));
        self.view.select_session(session_id);
        self.view.set_session_load_error(None);
        if let Some(composer) = self.composers.get_mut(&session_id) {
            composer.set_draft(String::new());
            composer.request_focus();
        } else {
            let mut composer = ComposerState::new();
            composer.request_focus();
            self.composers.insert(session_id, composer);
        }
    }

    fn select_session(&mut self, session_id: SessionId) {
        self.view.select_session(session_id);
        self.view.set_session_load_error(None);
        if self.view.session(session_id).is_none() {
            self.load_session_from_log(session_id);
        } else if !self.bridges.contains_key(&session_id)
            && self
                .view
                .sessions
                .iter()
                .find(|item| item.session_id == session_id)
                .and_then(|item| item.lineage.as_ref())
                .is_some()
        {
            // An unbridged child view may carry live `Running` state from forwarded events;
            // force a full active-context re-read on selection so settled state always refreshes
            // from the source of truth without creating an actor. In-memory-only child views
            // (no log on disk yet) keep their cached state.
            let dir = SessionDir::for_session(&self.xdg.sessions_dir(), &session_id);
            if dir.events_path().is_file() {
                self.session_cursors.remove(&session_id);
                self.reload_session(session_id);
            }
        }
        let should_focus = self
            .view
            .session(session_id)
            .is_some_and(|view| view.is_empty());
        let composer = self.composers.entry(session_id).or_default();
        if should_focus {
            composer.request_focus();
        }
    }

    fn load_session_from_log(&mut self, session_id: SessionId) {
        let dir = SessionDir::for_session(&self.xdg.sessions_dir(), &session_id);
        let log = JsonlLog::for_session(&dir);
        match log.read_context_prefix() {
            Ok(context) => {
                let prefix = context.prefix;
                if let Some(error) = context.sealed_history_error {
                    self.view.push_notice(Notice::warning(format!(
                        "Sealed session history is unavailable; continuing from the active segment's checkpoint. {error}"
                    )));
                }
                self.session_cursors
                    .insert(session_id, LogCursor::after_prefix(&prefix));
                let workspace = self
                    .view
                    .workspace
                    .clone()
                    .unwrap_or(prefix.header.workspace);
                self.view
                    .apply_session_events(session_id, workspace, &prefix.events);
                let sealed_usage = compute_sealed_usage(&log, &prefix.events);
                if let Some(view) = self.view.session_mut(session_id) {
                    view.set_sealed_usage(sealed_usage);
                }
                self.view.set_session_load_error(None);
            }
            Err(error) => {
                let filename = format!("{session_id}/events.jsonl");
                self.view.set_session_load_error(Some(SessionLoadError::new(
                    Some(session_id),
                    filename,
                    error.to_string(),
                    error.is_repairable(),
                )));
            }
        }
    }

    /// Applies events appended to a session log since the last read.
    ///
    /// The GUI reloads durable state on every batch of appended events, so re-reading and
    /// re-parsing the whole `events.jsonl` each time is quadratic in the session length. The
    /// cursor makes that read proportional to what was appended; anything the cursor cannot
    /// describe (a repaired, rewritten, or damaged log) falls back to an active-context read,
    /// which uses only the active segment and never decompresses sealed history.
    fn reload_session(&mut self, session_id: SessionId) {
        let dir = SessionDir::for_session(&self.xdg.sessions_dir(), &session_id);
        let log = JsonlLog::for_session(&dir);
        if let Some(mut cursor) = self.session_cursors.get(&session_id).copied()
            && let Ok(suffix) = log.read_suffix(cursor)
            && suffix.trailing.is_none()
        {
            if !suffix.events.is_empty() {
                cursor.advance(&suffix);
                self.session_cursors.insert(session_id, cursor);
                self.view
                    .apply_appended_session_events(session_id, &suffix.events);
                self.view.set_session_load_error(None);
            }
            return;
        }
        match log.read_context_prefix() {
            Ok(context) => {
                let prefix = context.prefix;
                if let Some(error) = context.sealed_history_error {
                    self.view.push_notice(Notice::warning(format!(
                        "Sealed session history is unavailable; continuing from the active segment's checkpoint. {error}"
                    )));
                }
                self.session_cursors
                    .insert(session_id, LogCursor::after_prefix(&prefix));
                let workspace = self
                    .view
                    .workspace
                    .clone()
                    .unwrap_or(prefix.header.workspace);
                self.view
                    .apply_session_events(session_id, workspace, &prefix.events);
                let sealed_usage = compute_sealed_usage(&log, &prefix.events);
                if let Some(view) = self.view.session_mut(session_id) {
                    view.set_sealed_usage(sealed_usage);
                }
                self.view.set_session_load_error(None);
            }
            Err(error) => {
                self.session_cursors.remove(&session_id);
                let filename = format!("{session_id}/events.jsonl");
                self.view.set_session_load_error(Some(SessionLoadError::new(
                    Some(session_id),
                    filename,
                    error.to_string(),
                    error.is_repairable(),
                )));
            }
        }
    }

    /// Explicitly repairs a repairable truncated session log for the active session.
    ///
    /// Repair is refused unless the active session's load error is marked repairable. Any open
    /// actor/bridge for the session is closed first so no writer or lock can race the repair.
    /// The store preserves the exact unreadable trailing bytes in `events.jsonl.truncated` and
    /// truncates only the trailing bytes; an existing artifact is never overwritten.
    fn repair_active_session_log(&mut self, session_id: SessionId) {
        if self.view.active_session_id != Some(session_id) {
            return;
        }
        let Some(error) = self.view.session_load_error.as_ref() else {
            return;
        };
        if error.session_id != Some(session_id) || !error.repairable {
            return;
        }
        if self.bridges.contains_key(&session_id) || self.session_runtimes.contains_key(&session_id)
        {
            self.close_session(session_id);
        }
        let dir = SessionDir::for_session(&self.xdg.sessions_dir(), &session_id);
        let log = JsonlLog::for_session(&dir);
        let _writer_lock = match SessionLock::acquire_writer(&dir) {
            Ok(lock) => lock,
            Err(error) => {
                self.view.push_notice(Notice::error(format!(
                    "Could not lock the session for repair: {error}"
                )));
                return;
            }
        };
        match log.repair_truncated_tail() {
            Ok(report) => {
                let message = match report.preserved_artifact.as_deref() {
                    Some(artifact) => format!(
                        "Repaired truncated log: preserved {} bytes in {} and truncated events.jsonl to {} bytes ({} valid events).",
                        report.preserved_bytes,
                        artifact.display(),
                        report.valid_bytes,
                        report.valid_events,
                    ),
                    None => format!(
                        "Log was already intact ({} valid events); no bytes were removed.",
                        report.valid_events,
                    ),
                };
                self.push_session_notice(session_id, Notice::success(message));
                self.reload_session(session_id);
                self.refresh_session_list();
            }
            Err(error) => {
                self.view.push_notice(Notice::error(format!(
                    "Could not repair the truncated log: {error}"
                )));
            }
        }
    }

    fn ensure_bridge(&mut self, session_id: SessionId) -> Result<(), String> {
        if self.bridges.contains_key(&session_id) {
            return Ok(());
        }
        let Some(workspace) = self.view.workspace.clone() else {
            return Err("no workspace is open".to_owned());
        };
        let config = self.settings.config().clone();
        config.validate().map_err(|error| error.to_string())?;
        let dir = SessionDir::for_session(&self.xdg.sessions_dir(), &session_id);
        dir.ensure_layout().map_err(|error| error.to_string())?;
        let log = JsonlLog::for_session(&dir);
        let sink = Arc::new(SessionEventSink::new(log));
        let sink_trait: Arc<dyn EventSink> = Arc::clone(&sink) as Arc<dyn EventSink>;
        let reset_sink = Arc::new(SessionResetSink::new(session_id, Arc::clone(&sink_trait)));
        let tools =
            harutal_agent::tools::active_descriptors(&workspace, config.agent.subagents_enabled);
        let worker_binary = self.worker_binary.clone();
        let runtime_handle = self.runtime.clone();
        let reset_sink_for_runtime = Arc::clone(&reset_sink);
        let runtime = runtime_handle
            .block_on(async move {
                MontyRuntime::new(
                    MontyRuntimeConfig::new(worker_binary)
                        .with_tools(tools)
                        .with_reset_sink(reset_sink_for_runtime),
                )
                .await
            })
            .map_err(|error| error.to_string())?;
        let runtime = Arc::new(runtime);
        let cancel = Arc::new(Mutex::new(CancelToken::new()));
        let resolver: Arc<dyn ProviderResolver> = Arc::<AppProviderResolver>::clone(&self.resolver);
        let llm: Arc<dyn LlmClient> = Arc::clone(&self.llm);
        let runtime_trait: Arc<dyn CodeRuntime> = Arc::<MontyRuntime>::clone(&runtime);
        let clock: Arc<dyn ProgramClockPause> = Arc::<MontyRuntime>::clone(&runtime);
        let actor_config = SessionActorConfig {
            session_id,
            workspace,
            xdg: self.xdg.clone(),
            config,
            worker_binary: self.worker_binary.clone(),
            resolver,
            llm,
            runtime: runtime_trait,
            clock,
            sink: sink_trait,
            cancel: Arc::clone(&cancel),
            reset_sink,
            child_observer: Some(Arc::clone(&self.child_observer)),
        };
        let actor = SessionActor::new(actor_config).map_err(|error| error.to_string())?;
        let bridge = SessionBridge::spawn(actor, &self.runtime, self.ctx.clone(), cancel);
        self.session_runtimes.insert(session_id, runtime);
        self.bridges.insert(session_id, bridge);
        Ok(())
    }

    /// Deletes one session from disk and the UI after the user holds its delete control.
    ///
    /// Any open actor/runtime is closed first so its writer lock is released; deletion then
    /// takes the writer lock itself so a concurrent writer cannot append while the directory is
    /// removed. On failure the session stays listed and a notice explains why.
    fn delete_session(&mut self, session_id: SessionId) {
        self.close_session(session_id);
        let dir = SessionDir::for_session(&self.xdg.sessions_dir(), &session_id);
        if dir.root().exists() {
            let _writer_lock = match SessionLock::acquire_writer(&dir) {
                Ok(lock) => lock,
                Err(error) => {
                    self.push_session_notice(
                        session_id,
                        Notice::error(format!("Could not delete the session: {error}")),
                    );
                    return;
                }
            };
            if let Err(error) = dir.remove_all() {
                self.push_session_notice(
                    session_id,
                    Notice::error(format!("Could not delete the session: {error}")),
                );
                return;
            }
        }
        self.composers.remove(&session_id);
        self.in_memory_sessions.remove(&session_id);
        self.session_summaries.remove(&session_id);
        self.full_compaction.remove(&session_id);
        if self
            .cached_file_changes
            .as_ref()
            .is_some_and(|cached| cached.session_id == session_id)
        {
            self.cached_file_changes = None;
        }
        let was_active = self.view.active_session_id == Some(session_id);
        self.view.remove_session(session_id);
        if was_active {
            if let Some(next) = self.view.sessions.first().map(|item| item.session_id) {
                self.select_session(next);
            } else {
                self.new_session();
            }
        }
    }

    /// Renames one session by appending a `session/renamed` event.
    ///
    /// An empty title clears the custom name. An open actor serializes the append under its
    /// writer lock; otherwise the GUI takes the writer lock and appends directly, creating the
    /// log first for an in-memory session that has never been sent a message.
    fn rename_session(&mut self, session_id: SessionId, raw_title: &str) {
        let title = sanitize_untrusted_text(raw_title, MAX_SESSION_TITLE_CHARS);
        let title_option = if title.is_empty() {
            None
        } else {
            Some(title.clone())
        };
        let current = self
            .view
            .sessions
            .iter()
            .find(|item| item.session_id == session_id)
            .and_then(|item| item.title.clone());
        if current == title_option {
            return;
        }
        if self.bridges.contains_key(&session_id) {
            let failed = self.bridges.get(&session_id).is_none_or(|bridge| {
                bridge
                    .send(SessionCommand::RenameSession {
                        title: title.clone(),
                    })
                    .is_err()
            });
            if failed {
                self.push_session_notice(
                    session_id,
                    Notice::error("The session actor stopped before the title could be saved."),
                );
            } else {
                self.view.set_session_title(session_id, title_option);
            }
            return;
        }
        match self.append_session_rename_direct(session_id, &title) {
            Ok(()) => {
                self.view.set_session_title(session_id, title_option);
                self.refresh_session_list();
            }
            Err(error) => {
                self.push_session_notice(
                    session_id,
                    Notice::error(format!("Could not rename the session: {error}")),
                );
            }
        }
    }

    fn append_session_rename_direct(
        &self,
        session_id: SessionId,
        title: &str,
    ) -> Result<(), String> {
        let Some(workspace) = self.view.workspace.clone() else {
            return Err("no workspace is open".to_owned());
        };
        let dir = SessionDir::for_session(&self.xdg.sessions_dir(), &session_id);
        dir.ensure_layout().map_err(|error| error.to_string())?;
        let _writer_lock = SessionLock::acquire_writer(&dir).map_err(|error| error.to_string())?;
        let log = JsonlLog::for_session(&dir);
        if !log.path().exists() {
            log.create(&SessionHeader::new(
                session_id,
                jiff::Timestamp::now(),
                workspace,
                env!("CARGO_PKG_VERSION"),
            ))
            .map_err(|error| error.to_string())?;
        }
        let mut writer = JsonlWriter::open(log).map_err(|error| error.to_string())?;
        let envelope = EventEnvelope::new(
            writer.next_seq(),
            jiff::Timestamp::now(),
            SessionEvent::SessionRenamed {
                title: title.to_owned(),
            },
        );
        writer
            .append_batch(&[envelope])
            .map_err(|error| error.to_string())?;
        dir.write_title(title).map_err(|error| error.to_string())?;
        Ok(())
    }

    fn close_session(&mut self, session_id: SessionId) {
        self.full_compaction.remove(&session_id);
        self.session_cursors.remove(&session_id);
        self.pending_reloads.remove(&session_id);
        if let Some(bridge) = self.bridges.remove(&session_id) {
            let _ignored = self.runtime.block_on(bridge.close());
        }
        if let Some(runtime) = self.session_runtimes.remove(&session_id) {
            self.runtime.block_on(runtime.close());
        }
    }

    fn close_all_sessions(&mut self) {
        let bridge_ids: Vec<SessionId> = self.bridges.keys().copied().collect();
        for session_id in bridge_ids {
            self.close_session(session_id);
        }
        let runtime_ids: Vec<SessionId> = self.session_runtimes.keys().copied().collect();
        for session_id in runtime_ids {
            if let Some(runtime) = self.session_runtimes.remove(&session_id) {
                self.runtime.block_on(runtime.close());
            }
        }
    }

    fn push_session_notice(&mut self, session_id: SessionId, notice: Notice) {
        if let Some(view) = self.view.session_mut(session_id) {
            view.push_notice(notice);
        } else {
            self.view.push_notice(notice);
        }
    }

    /// Builds context tools with the live resolved-credential redactor.
    fn source_tools(&self) -> Result<ContextTools, String> {
        let redactor = self.resolver.resolved_redactor()?;
        Ok(ContextTools::new(
            self.xdg.sessions_dir(),
            redactor,
            ContextBudget::default(),
        ))
    }

    fn source_viewer(&self) -> Option<&SourceViewer> {
        match self.active_modal.as_ref() {
            Some(ActiveModal::SourceViewer(viewer)) => Some(viewer),
            _ => None,
        }
    }

    fn source_viewer_mut(&mut self) -> Option<&mut SourceViewer> {
        match self.active_modal.as_mut() {
            Some(ActiveModal::SourceViewer(viewer)) => Some(viewer),
            _ => None,
        }
    }

    #[cfg(test)]
    fn lightbox_image(&self) -> Option<&LightboxPreview> {
        match self.active_modal.as_ref() {
            Some(ActiveModal::Lightbox(preview)) => Some(preview),
            _ => None,
        }
    }

    /// Opens the bounded verbatim viewer for one original user-message source.
    ///
    /// Selecting a source never stages or sends text; the user must explicitly confirm in the
    /// viewer after inspecting the exact redacted page that will be attached.
    fn open_source_viewer(&mut self, session_id: SessionId, seq: Seq, ctx: &egui::Context) {
        self.active_modal = Some(ActiveModal::SourceViewer(SourceViewer {
            session_id,
            seq,
            offset: 0,
            limit: SOURCE_VIEWER_PAGE_CHARS,
            output: None,
            unavailable: None,
            error: None,
        }));
        self.load_source_viewer(ctx);
    }

    /// Loads the current viewer page with the host redactor applied before display/staging.
    fn load_source_viewer(&mut self, ctx: &egui::Context) {
        let Some((session_id, seq, offset, limit)) = self
            .source_viewer()
            .map(|viewer| (viewer.session_id, viewer.seq, viewer.offset, viewer.limit))
        else {
            return;
        };
        let tools = match self.source_tools() {
            Ok(tools) => tools,
            Err(error) => {
                if let Some(viewer) = self.source_viewer_mut() {
                    viewer.output = None;
                    viewer.unavailable = None;
                    viewer.error = Some(error);
                }
                return;
            }
        };
        let result = tools.source_for_session(
            session_id,
            &ContextSourceArgs {
                seq,
                offset: Some(offset),
                limit: Some(limit),
            },
        );
        let Some(viewer) = self.source_viewer_mut() else {
            return;
        };
        match result {
            Ok(output) => {
                viewer.output = Some(output);
                viewer.unavailable = None;
                viewer.error = None;
            }
            Err(error) => {
                viewer.output = None;
                if let ToolError::SourceUnavailable { reason } = &error {
                    viewer.unavailable = Some(reason.clone());
                    viewer.error = None;
                } else {
                    viewer.unavailable = None;
                    viewer.error = Some(error.to_string());
                }
            }
        }
        ctx.request_repaint();
    }

    /// Moves the source viewer one bounded Unicode-character page forward or backward.
    fn page_source_viewer(&mut self, forward: bool, ctx: &egui::Context) {
        let Some(viewer) = self.source_viewer_mut() else {
            return;
        };
        let Some(output) = &viewer.output else {
            return;
        };
        if forward {
            if !output.truncated {
                return;
            }
            let returned = u64::try_from(output.text.chars().count()).unwrap_or(u64::MAX);
            viewer.offset = viewer.offset.saturating_add(returned.max(1));
        } else {
            if viewer.offset == 0 {
                return;
            }
            viewer.offset = viewer.offset.saturating_sub(viewer.limit);
        }
        self.load_source_viewer(ctx);
    }

    /// Explicitly stages the viewer's currently displayed redacted page on the composer.
    fn stage_source_viewer(&mut self, ctx: &egui::Context) {
        let Some(viewer) = self.source_viewer() else {
            return;
        };
        if viewer.unavailable.is_some() || viewer.error.is_some() {
            return;
        }
        let Some(output) = viewer.output.clone() else {
            return;
        };
        let session_id = viewer.session_id;
        let partial = output.truncated || output.offset > 0;
        let prompt_text = format_reattached_source_block(
            output.source,
            output.state,
            &output.text,
            output.offset,
            partial,
            output.redacted,
        );
        let label = format!(
            "reattach {} ({}){}{}",
            output.source,
            output.state.label(),
            if output.offset > 0 {
                format!(" (from char {})", output.offset)
            } else {
                String::new()
            },
            if output.truncated { " (truncated)" } else { "" }
        );
        let reattachment = SourceReattachment {
            source: output.source,
            state: output.state,
            quote: output.text,
            truncated: partial,
            redacted: output.redacted,
        };
        if let Some(composer) = self.composers.get_mut(&session_id) {
            composer.push_staged_source(label, prompt_text, reattachment);
            composer.request_focus();
        }
        self.active_modal = None;
        ctx.request_repaint();
    }

    fn dispatch_send(&mut self, request: SendRequest, ctx: &egui::Context) {
        let Some(session_id) = self.view.active_session_id else {
            self.view
                .push_notice(Notice::error("Select a session before sending a message."));
            return;
        };
        if self.view.session_load_error.is_some() {
            return;
        }
        if self.host_subscriptions.contains_key(&session_id)
            && !self.bridges.contains_key(&session_id)
            && let Some(client) = self.host_client.as_ref().map(Arc::clone)
        {
            if !request.images.is_empty() || !request.reattachments.is_empty() {
                self.push_session_notice(
                    session_id,
                    Notice::warning(
                        "Images and reattachments on host-managed handoff sessions are not yet supported; send text or wait for completion.",
                    ),
                );
                return;
            }
            self.reload_session(session_id);
            self.refresh_session_list();
            let expected_last_seq = self
                .view
                .session(session_id)
                .and_then(|s| s.raw_events().last().map(|e| e.seq));
            self.view.apply_ui_event(
                session_id,
                &UiEvent::StatusChanged(SessionStatus::RunningTurn),
            );
            self.view.set_session_running(session_id, true);
            let repaint_ctx = ctx.clone();
            self.runtime.spawn(async move {
                let _ignored = client
                    .send_message(harutal_host_proto::SendMessageRequest {
                        session_id,
                        expected_last_seq,
                        text: request.text,
                        attachments: Vec::new(),
                        reattachments: Vec::new(),
                    })
                    .await;
                repaint_ctx.request_repaint();
            });
            ctx.request_repaint();
            return;
        }
        if let Err(error) = self.ensure_bridge(session_id) {
            self.push_session_notice(session_id, Notice::error(error));
            return;
        }
        self.reload_session(session_id);
        self.refresh_session_list();
        self.view.apply_ui_event(
            session_id,
            &UiEvent::StatusChanged(SessionStatus::RunningTurn),
        );
        self.view.set_session_running(session_id, true);
        let command = if request.reattachments.is_empty() {
            SessionCommand::SendMessage {
                text: request.text,
                images: request.images,
            }
        } else {
            SessionCommand::SendMessageWithSources {
                text: request.text,
                images: request.images,
                reattachments: request.reattachments,
            }
        };
        let failed = self
            .bridges
            .get(&session_id)
            .is_none_or(|bridge| bridge.send(command).is_err());
        if failed {
            self.view
                .apply_ui_event(session_id, &UiEvent::StatusChanged(SessionStatus::Idle));
            self.view.set_session_running(session_id, false);
            self.push_session_notice(
                session_id,
                Notice::error("The session actor stopped before the message could be sent."),
            );
        }
        ctx.request_repaint();
    }

    fn decide_approval(&mut self, action: ApprovalCardAction, ctx: &egui::Context) {
        let Some(session_id) = self.view.active_session_id else {
            return;
        };
        self.decide_approval_for_session(session_id, action.approval_id, action.decision, ctx);
    }

    fn decide_approval_for_session(
        &mut self,
        session_id: SessionId,
        approval_id: harutal_core::ids::ApprovalId,
        decision: ApprovalDecision,
        ctx: &egui::Context,
    ) {
        let Some(view) = self.view.session_mut(session_id) else {
            return;
        };
        if !view
            .pending_approvals
            .iter()
            .any(|pending| pending.approval_id == Some(approval_id))
        {
            // The displayed approval was cancelled or replaced before this decision was
            // dispatched; never retarget the decision to a different pending call.
            return;
        }
        view.pending_approvals
            .retain(|pending| pending.approval_id != Some(approval_id));
        self.view.apply_ui_event(
            session_id,
            &UiEvent::StatusChanged(SessionStatus::RunningTurn),
        );
        let failed = if let Some(bridge) = self.bridges.get(&session_id) {
            bridge
                .send(SessionCommand::DecideApproval {
                    approval_id,
                    decision,
                })
                .is_err()
        } else if self.host_subscriptions.contains_key(&session_id)
            && let Some(client) = self.host_client.as_ref().map(Arc::clone)
        {
            let ctx = ctx.clone();
            self.runtime.spawn(async move {
                let _ignored = client
                    .decide_approval(session_id, approval_id, decision)
                    .await;
                ctx.request_repaint();
            });
            false
        } else {
            true
        };
        if failed {
            self.push_session_notice(
                session_id,
                Notice::error("No active session actor could receive the approval decision."),
            );
        }
        ctx.request_repaint();
    }

    /// Stops the work owned by the active session (and any running model discovery).
    ///
    /// Sessions run concurrently and each has its own Stop, so stopping one session never
    /// cancels another session's turn.
    fn request_stop(&mut self, ctx: &egui::Context) {
        let mut stopped_any = false;
        if matches!(
            self.settings.model_refresh_status(),
            ModelRefreshStatus::Running { .. }
        ) {
            stopped_any |= self.settings.cancel_model_refresh();
        }
        if let Some(session_id) = self.view.active_session_id {
            let active = self
                .view
                .session(session_id)
                .is_some_and(|view| view.is_active())
                || self
                    .full_compaction
                    .get(&session_id)
                    .is_some_and(|track| track.state.is_in_progress());
            if active {
                if let Some(bridge) = self.bridges.get(&session_id) {
                    let _ignored = bridge.stop();
                    stopped_any = true;
                } else if self.host_subscriptions.contains_key(&session_id)
                    && let Some(client) = self.host_client.as_ref().map(Arc::clone)
                {
                    let ctx = ctx.clone();
                    self.runtime.spawn(async move {
                        let _ignored = client.stop_session(session_id).await;
                        ctx.request_repaint();
                    });
                    stopped_any = true;
                }
            }
        }
        if stopped_any {
            ctx.request_repaint();
        }
    }

    fn request_full_compaction(&mut self, ctx: &egui::Context) {
        let Some(session_id) = self.view.active_session_id else {
            return;
        };
        if self
            .view
            .session(session_id)
            .is_none_or(|view| view.status != SessionUiStatus::Idle)
        {
            return;
        }
        if let Err(error) = self.ensure_bridge(session_id) {
            self.push_session_notice(session_id, Notice::error(error));
            return;
        }
        self.reload_session(session_id);
        self.full_compaction.insert(
            session_id,
            FullCompactionTracking {
                state: FullCompactionState::InProgress,
            },
        );
        self.view.apply_ui_event(
            session_id,
            &UiEvent::StatusChanged(SessionStatus::Compacting),
        );
        let failed = self
            .bridges
            .get(&session_id)
            .is_none_or(|bridge| bridge.send(SessionCommand::FullCompaction).is_err());
        if failed {
            self.full_compaction.insert(
                session_id,
                FullCompactionTracking {
                    state: FullCompactionState::Finished(FullCompactionOutcome::Error {
                        message: "the session actor stopped before compaction could start"
                            .to_owned(),
                    }),
                },
            );
            self.view
                .apply_ui_event(session_id, &UiEvent::StatusChanged(SessionStatus::Idle));
        }
        ctx.request_repaint();
    }

    fn active_approval_data(&self) -> Option<ApprovalCardData> {
        let pending = self.view.active_session()?.pending_approval()?;
        let approval_id = pending.approval_id?;
        let grant_key = pending.grant_key.clone()?;
        Some(ApprovalCardData {
            approval_id,
            prompt: pending.prompt(),
            grant_key,
        })
    }

    fn composer_environment(&self, session_id: SessionId) -> ComposerEnvironment {
        let config = self.settings.config();
        let summary = self.view.config_summary();
        let status_to_work = |status: &SessionUiStatus| match status {
            SessionUiStatus::Idle => None,
            SessionUiStatus::Streaming => Some(WorkState::Streaming),
            SessionUiStatus::Running => Some(WorkState::ProgramRunning),
            SessionUiStatus::WaitingForChildren { .. } => Some(WorkState::WaitingForChildren),
            SessionUiStatus::AwaitingApproval => Some(WorkState::AwaitingApproval),
            SessionUiStatus::Compacting => Some(WorkState::Compacting),
            SessionUiStatus::Retrying { .. } => Some(WorkState::RetryWait),
        };
        let mut work = if matches!(
            self.settings.model_refresh_status(),
            ModelRefreshStatus::Running { .. }
        ) {
            WorkState::ModelDiscovery
        } else {
            WorkState::Idle
        };
        if work == WorkState::Idle
            && let Some(active) = self.view.session(session_id)
            && let Some(active_work) = status_to_work(&active.status)
        {
            work = active_work;
        }
        if work == WorkState::Idle
            && self
                .full_compaction
                .get(&session_id)
                .is_some_and(|track| track.state.is_in_progress())
        {
            work = WorkState::Compacting;
        }
        let budget = summary.context_budget();
        let effective_input_tokens = budget
            .policy
            .effective_input_budget(budget.context_window, budget.output_limit_tokens);
        ComposerEnvironment {
            provider_model_configured: summary.provider_model_configured,
            image_input: summary.image_input,
            effective_input_tokens,
            limits: ComposerImageLimits::from(&config.limits),
            work,
        }
    }

    fn context_meter_model_for(&self, session_id: SessionId) -> Option<ContextMeterModel> {
        let session = self.view.session(session_id)?;
        let budget = self.view.config_summary().context_budget();
        let stats = session.context_stats(&budget);
        let idle = session.status == SessionUiStatus::Idle;
        let full_compaction = self
            .full_compaction
            .get(&session_id)
            .map_or(FullCompactionState::Idle, |track| track.state.clone());
        Some(ContextMeterModel::new(
            stats,
            budget.policy,
            idle,
            full_compaction,
        ))
    }

    fn mid_session_active(&self) -> bool {
        if !self.bridges.is_empty() {
            return true;
        }
        self.view
            .active_session()
            .is_some_and(|view| !view.is_empty() || view.is_active())
    }

    fn change_permission_mode(&mut self, mode: PermissionMode) {
        if mode == self.view.top_bar.permission_mode {
            return;
        }
        let raw = permission_mode_label(mode);
        let outcome = self.settings.set_text_field(&["permissions", "mode"], raw);
        self.handle_inline_settings_outcome(outcome, "Permission");
    }

    fn change_agent_model(&mut self, provider: &str, model: &str) {
        let outcome = self.settings.set_agent_model(provider, model);
        self.handle_inline_settings_outcome(outcome, "Model");
    }

    fn change_agent_reasoning(&mut self, level: Option<&str>) {
        let raw = level.unwrap_or("");
        let outcome = self.settings.set_text_field(&["agent", "reasoning"], raw);
        self.handle_inline_settings_outcome(outcome, "Reasoning");
    }

    fn handle_inline_settings_outcome(&mut self, outcome: CommitOutcome, label: &str) {
        match outcome {
            CommitOutcome::Applied => {
                let ctx = self.ctx.clone();
                self.process_settings_effects(&ctx);
            }
            CommitOutcome::Rejected(message) => {
                self.view
                    .push_notice(Notice::error(format!("{label} change rejected: {message}")));
            }
            // Inline changes from the composer or permission selector keep the user on the
            // current screen; a pending confirmation renders over it instead of opening Settings.
            CommitOutcome::Pending(_) | CommitOutcome::Unchanged => {}
        }
    }

    fn composer_model_options(&self) -> Vec<ComposerModelOption> {
        let mut options = Vec::new();
        for provider in self.settings.providers() {
            for model in self.settings.models_for_provider(provider.id.as_ref()) {
                options.push(ComposerModelOption {
                    provider: provider.id.clone(),
                    provider_name: provider.display_name.clone(),
                    model: model.id.clone(),
                    display_name: model.display_name.clone(),
                });
            }
        }
        options
    }

    fn composer_reasoning_levels(&mut self) -> Vec<ReasoningLevel> {
        if let Some(cached) = &self.cached_reasoning_levels
            && cached.revision == self.config_revision
        {
            return cached.levels.clone();
        }
        let config = self.settings.config();
        let capabilities = self.resolver.agent_capabilities(config);
        let levels: Vec<ReasoningLevel> = capabilities.reasoning.value.levels().to_vec();
        self.cached_reasoning_levels = Some(CachedReasoningLevels {
            revision: self.config_revision,
            levels: levels.clone(),
        });
        levels
    }

    fn process_settings_effects(&mut self, ctx: &egui::Context) {
        let actions = self.settings.take_actions();
        for action in actions {
            match action {
                SettingsAction::OpenLogs(path) => {
                    (self.open_logs)(&path);
                }
                SettingsAction::ReloadOsTheme => {
                    let prefer_light = ctx.theme() == egui::Theme::Light;
                    self.theme = HarutalTheme::detect_from_env(prefer_light);
                    install_fonts_for_theme(ctx, &self.theme);
                    self.theme.apply_to_ctx(ctx);
                }
                SettingsAction::ToggleTooltipLockMode => {
                    self.tooltips.mode = self.tooltips.mode.toggled();
                }
            }
        }
        let configs = self.settings.take_applied_configs();
        for config in configs {
            self.apply_config_snapshot(&config);
            let mut closed = Vec::new();
            for (session_id, bridge) in &self.bridges {
                if bridge
                    .send(SessionCommand::UpdateSettings(Box::new(config.clone())))
                    .is_err()
                {
                    closed.push(*session_id);
                }
            }
            for session_id in closed {
                self.close_session(session_id);
            }
        }
        if let Some(job) = self.settings.take_model_refresh_job() {
            self.start_model_refresh(&job, ctx);
        }
    }

    fn apply_config_snapshot(&mut self, config: &ConfigV1) {
        self.resolver.set_config(config.clone());
        self.concurrency_gate
            .apply_limits(&model_concurrency_limits(config));
        for (session_id, runtime) in &self.session_runtimes {
            let workspace = self
                .view
                .session(*session_id)
                .map(|session| &session.workspace)
                .or(self.view.workspace.as_ref());
            if let Some(workspace) = workspace {
                let runtime_tools = harutal_agent::tools::active_descriptors(
                    workspace,
                    config.agent.subagents_enabled,
                );
                runtime.set_tools(runtime_tools);
            }
        }
        self.config_revision = self.config_revision.saturating_add(1);
        self.cached_reasoning_levels = None;
        let capabilities = self.resolver.agent_capabilities(config);
        if let Err(error) = self.view.apply_config(config, &capabilities) {
            self.view
                .push_notice(Notice::error(format!("Configuration error: {error}")));
        }
    }

    fn refresh_config_summary(&mut self) {
        let config = self.settings.config().clone();
        self.apply_config_snapshot(&config);
    }

    fn start_model_refresh(&mut self, job: &ModelRefreshJob, ctx: &egui::Context) {
        let generation = job.generation();
        let request = job.request().clone();
        let credential = job.credential().clone();
        let cancel = job.cancel();
        let discovery = ModelDiscovery::new(self.xdg.cache_dir());
        let (sender, receiver) = mpsc::unbounded_channel();
        let repaint_ctx = ctx.clone();
        self.runtime.spawn(async move {
            let result = discovery.fetch(&request, &credential, cancel).await;
            let _ignored = sender.send((generation, result));
            repaint_ctx.request_repaint();
        });
        self.model_refresh_rx = Some(receiver);
    }

    fn poll_background(&mut self, ctx: &egui::Context) {
        self.drain_bridges(ctx);
        self.drain_child_events(ctx);
        self.poll_skills_and_host(ctx);
        self.poll_model_refresh();
        self.poll_portal_theme(ctx);
        self.process_settings_effects(ctx);
        self.settings.set_mid_session(self.mid_session_active());
    }

    fn poll_portal_theme(&mut self, ctx: &egui::Context) {
        let mut latest = None;
        let mut disconnected = false;
        if let Some(receiver) = self.portal_theme_rx.as_mut() {
            loop {
                match receiver.try_recv() {
                    Ok(appearance) => latest = Some(appearance),
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if disconnected {
            self.portal_theme_rx = None;
        }
        if let Some(appearance) = latest {
            let prefer_light = ctx.theme() == egui::Theme::Light;
            let next_theme =
                HarutalTheme::detect_from_env_with_portal(prefer_light, Some(appearance));
            if next_theme != self.theme {
                self.theme = next_theme;
                self.theme.apply_to_ctx(ctx);
            }
        }
    }

    fn poll_model_refresh(&mut self) {
        let mut finished = Vec::new();
        let mut disconnected = false;
        if let Some(receiver) = self.model_refresh_rx.as_mut() {
            loop {
                match receiver.try_recv() {
                    Ok((generation, result)) => finished.push((generation, result)),
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if disconnected {
            self.model_refresh_rx = None;
        }
        for (generation, result) in finished {
            if self.settings.finish_model_refresh(generation, result) {
                self.refresh_config_summary();
            }
        }
    }

    fn drain_bridges(&mut self, ctx: &egui::Context) {
        let mut batch: Vec<(SessionId, UiEvent)> = Vec::new();
        let mut disconnected: Vec<SessionId> = Vec::new();
        for (session_id, bridge) in &mut self.bridges {
            loop {
                match bridge.try_recv() {
                    Ok(event) => batch.push((*session_id, event)),
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        disconnected.push(*session_id);
                        break;
                    }
                }
            }
        }
        let mut durable: BTreeMap<SessionId, bool> = BTreeMap::new();
        let mut refresh_list = false;
        for (session_id, event) in batch {
            self.handle_ui_event(session_id, &event, &mut durable, &mut refresh_list);
        }
        for (session_id, force) in durable {
            self.pending_reloads
                .entry(session_id)
                .and_modify(|pending| *pending |= force)
                .or_insert(force);
        }
        self.flush_pending_reloads(ctx);
        for session_id in disconnected {
            self.close_session(session_id);
        }
        if refresh_list {
            self.refresh_session_list();
        }
    }

    /// Drains live UI events forwarded by child subagent actors into the same update path as
    /// bridged root sessions, keeping child views and sidebar rows live without a child bridge.
    fn drain_child_events(&mut self, ctx: &egui::Context) {
        let mut batch: Vec<(SessionId, UiEvent)> = Vec::new();
        let mut disconnected = false;
        loop {
            match self.child_observer_rx.try_recv() {
                Ok(event) => batch.push(event),
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        let mut durable: BTreeMap<SessionId, bool> = BTreeMap::new();
        let mut refresh_list = false;
        let ready_children: Vec<SessionId> = self
            .pending_child_events
            .keys()
            .copied()
            .filter(|id| {
                self.view.session(*id).is_some()
                    || self.view.sessions.iter().any(|item| item.session_id == *id)
            })
            .collect();
        let mut ordered: Vec<(SessionId, UiEvent)> = Vec::new();
        for child_id in ready_children {
            if let Some(buffered) = self.pending_child_events.remove(&child_id) {
                for event in buffered {
                    ordered.push((child_id, event));
                }
            }
        }
        ordered.append(&mut batch);
        let batch = ordered;
        for (child_session_id, event) in batch {
            // Events for a child whose view is cached still apply; otherwise create a minimal
            // cached view so live context usage and status stay visible in Mission Control until
            // the durable reload fills in history.
            if self.view.session(child_session_id).is_none() {
                let workspace = self
                    .view
                    .sessions
                    .iter()
                    .find(|item| item.session_id == child_session_id)
                    .map(|item| item.workspace.clone());
                let Some(workspace) = workspace else {
                    // Child events can arrive before the root bridge's `SubagentSpawned` triggers
                    // `refresh_session_list()`. Buffer them briefly (bounded) so early live state
                    // is not dropped.
                    const MAX_PENDING_CHILD_SESSIONS: usize = 64;
                    const MAX_PENDING_CHILD_EVENTS: usize = 64;
                    if !self.pending_child_events.contains_key(&child_session_id)
                        && self.pending_child_events.len() >= MAX_PENDING_CHILD_SESSIONS
                        && let Some(oldest) = self.pending_child_events.keys().next().copied()
                    {
                        self.pending_child_events.remove(&oldest);
                    }
                    let queue = self
                        .pending_child_events
                        .entry(child_session_id)
                        .or_default();
                    if queue.len() >= MAX_PENDING_CHILD_EVENTS {
                        queue.remove(0);
                    }
                    queue.push(event);
                    continue;
                };
                self.view.upsert_session(SessionViewModel::from_events(
                    child_session_id,
                    workspace,
                    &[],
                ));
            }
            self.handle_ui_event(child_session_id, &event, &mut durable, &mut refresh_list);
        }
        for (session_id, force) in durable {
            self.pending_reloads
                .entry(session_id)
                .and_modify(|pending| *pending |= force)
                .or_insert(force);
        }
        self.flush_pending_reloads(ctx);
        if refresh_list {
            self.refresh_session_list();
        }
        if disconnected {
            // The sender was dropped (for example during teardown); do not spin on a closed
            // channel. Recreate the observer channel so a later bridge can still forward events.
            let (sender, receiver) = mpsc::unbounded_channel();
            self.child_observer_rx = receiver;
            self.child_observer = Arc::new(AppChildSessionObserver {
                sender,
                ctx: ctx.clone(),
            });
        }
    }

    /// Reloads durable session state for the sessions that received appended events.
    ///
    /// Reloading re-derives the whole UI projection from the log, which is linear in the session
    /// length, so reloads are coalesced: a burst of appended events triggers one reload, and the
    /// next reload waits until the previous one's cost has been amortized. A session that just
    /// ended a turn or went idle bypasses the wait so its final state is shown immediately.
    fn flush_pending_reloads(&mut self, ctx: &egui::Context) {
        if self.pending_reloads.is_empty() {
            return;
        }
        let forced = self.pending_reloads.values().any(|force| *force);
        if !forced && let Some(last) = self.last_reload_at {
            let interval =
                RELOAD_MIN_INTERVAL.max(self.last_reload_cost.saturating_mul(RELOAD_COST_FACTOR));
            let elapsed = last.elapsed();
            if let Some(wait) = interval.checked_sub(elapsed) {
                ctx.request_repaint_after(wait);
                return;
            }
        }
        let started = Instant::now();
        for (session_id, _) in std::mem::take(&mut self.pending_reloads) {
            self.reload_session(session_id);
        }
        self.last_reload_cost = started.elapsed();
        self.last_reload_at = Some(Instant::now());
    }

    fn handle_ui_event(
        &mut self,
        session_id: SessionId,
        event: &UiEvent,
        durable: &mut BTreeMap<SessionId, bool>,
        refresh_list: &mut bool,
    ) {
        self.view.apply_ui_event(session_id, event);
        match event {
            UiEvent::StreamDelta { text, .. } => {
                #[cfg(test)]
                {
                    self.observed_stream_deltas += 1;
                    self.observed_stream_text.push_str(text);
                }
                #[cfg(not(test))]
                {
                    let _ignored = text;
                }
            }
            UiEvent::EventAppended(envelope) => {
                let session_event = &envelope.event;
                if matches!(
                    session_event,
                    SessionEvent::SessionRenamed { .. }
                        | SessionEvent::SubagentSpawned { .. }
                        | SessionEvent::SubagentSettled { .. }
                ) {
                    *refresh_list = true;
                }
                if matches!(session_event, SessionEvent::SkillSuggested { .. }) {
                    self.refresh_pending_suggestions();
                }
                if let SessionEvent::SubagentSettled {
                    child_session_id, ..
                } = session_event
                    && self.view.session(*child_session_id).is_some()
                {
                    // A settled child must never stay stuck blue/`Running` in Mission Control:
                    // force an immediate durable reload of its cached view.
                    durable
                        .entry(*child_session_id)
                        .and_modify(|force| *force = true)
                        .or_insert(true);
                }
                let ends_turn = matches!(session_event, SessionEvent::TurnEnd { .. });
                durable
                    .entry(session_id)
                    .and_modify(|force| *force |= ends_turn)
                    .or_insert(ends_turn);
                if ends_turn {
                    *refresh_list = true;
                }
            }
            UiEvent::StatusChanged(status) => match status {
                SessionStatus::WaitingForChildren { .. } => {
                    self.view.set_session_running(session_id, true);
                    // A waiting root still has active child work; show its durable state now.
                    durable.insert(session_id, true);
                }
                SessionStatus::Idle | SessionStatus::Closed => {
                    self.view.set_session_running(session_id, false);
                    // An idle session shows its final durable state immediately.
                    durable.insert(session_id, true);
                }
                SessionStatus::Compacting
                | SessionStatus::RunningTurn
                | SessionStatus::AwaitingApproval => {}
            },
            UiEvent::CompactionProgress { status } => {
                self.full_compaction.insert(
                    session_id,
                    FullCompactionTracking {
                        state: FullCompactionState::Finished(FullCompactionOutcome::from_status(
                            status,
                        )),
                    },
                );
            }
            UiEvent::Error(message) => {
                self.view
                    .apply_ui_event(session_id, &UiEvent::StatusChanged(SessionStatus::Idle));
                self.view.set_session_running(session_id, false);
                if let Some(track) = self.full_compaction.get_mut(&session_id)
                    && track.state.is_in_progress()
                {
                    track.state = FullCompactionState::Finished(FullCompactionOutcome::Error {
                        message: message.clone(),
                    });
                }
            }
            UiEvent::CommandError { kind, message } => {
                self.view
                    .apply_ui_event(session_id, &UiEvent::StatusChanged(SessionStatus::Idle));
                self.view.set_session_running(session_id, false);
                if let Some(track) = self.full_compaction.get_mut(&session_id)
                    && track.state.is_in_progress()
                {
                    track.state = FullCompactionState::Finished(match kind {
                        harutal_agent::protocol::CommandErrorKind::NoopCompaction => {
                            FullCompactionOutcome::Noop {
                                reason: message.clone(),
                            }
                        }
                        harutal_agent::protocol::CommandErrorKind::Cancelled => {
                            FullCompactionOutcome::Cancelled
                        }
                        harutal_agent::protocol::CommandErrorKind::Other => {
                            FullCompactionOutcome::Error {
                                message: message.clone(),
                            }
                        }
                    });
                }
            }
            UiEvent::ApprovalRequired { .. }
            | UiEvent::ApprovalDecided { .. }
            | UiEvent::Warning(_)
            | UiEvent::RetryScheduled { .. } => {}
        }
    }

    fn sidebar_max_side_by_side(viewport_width: f32) -> f32 {
        let floor_cap = viewport_width - SIDEBAR_MIN_STAGE_WIDTH;
        let frac_cap = viewport_width * SIDEBAR_SNAP_FRACTION;
        floor_cap.min(frac_cap).max(SIDEBAR_MIN_WIDTH)
    }

    fn toggle_sidebar_expand(&mut self, viewport_width: f32) {
        if self.sidebar_expanded {
            self.collapse_sidebar_if_expanded(viewport_width);
        } else {
            self.sidebar_saved_width = self
                .sidebar_width
                .clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_SAVED_WIDTH_CAP);
            self.sidebar_expanded = true;
            self.sidebar_open = true;
            self.sidebar_drawer_open = false;
            self.settings_open = false;
        }
    }

    fn collapse_sidebar_if_expanded(&mut self, viewport_width: f32) {
        if self.sidebar_expanded {
            self.sidebar_expanded = false;
            self.sidebar_open = true;
            let max_w = Self::sidebar_max_side_by_side(viewport_width);
            self.sidebar_width = self.sidebar_saved_width.clamp(SIDEBAR_MIN_WIDTH, max_w);
        }
    }

    fn handle_sidebar_action(&mut self, action: &SidebarAction) {
        let viewport_width = self.ctx.content_rect().width().max(1.0);
        match action {
            SidebarAction::OpenWorkspace => {
                self.sidebar_drawer_open = false;
                self.open_workspace_from_picker();
            }
            SidebarAction::NewSession => {
                self.sidebar_drawer_open = false;
                self.settings_open = false;
                self.skills_open = false;
                self.collapse_sidebar_if_expanded(viewport_width);
                self.workspace_mode = WorkspaceMode::Session;
                self.new_session();
            }
            SidebarAction::SelectSession(session_id) => {
                self.sidebar_drawer_open = false;
                self.settings_open = false;
                self.skills_open = false;
                self.collapse_sidebar_if_expanded(viewport_width);
                self.select_session(*session_id);
            }
            SidebarAction::RenameSession(session_id, title) => {
                self.rename_session(*session_id, title);
            }
            SidebarAction::DeleteSession(session_id) => {
                self.delete_session(*session_id);
            }
            SidebarAction::ToggleExpand => {
                self.toggle_sidebar_expand(viewport_width);
            }
            SidebarAction::DecideApproval {
                session_id,
                approval_id,
                decision,
            } => {
                let ctx = self.ctx.clone();
                self.decide_approval_for_session(*session_id, *approval_id, *decision, &ctx);
            }
            SidebarAction::ToggleSettings => {
                self.sidebar_drawer_open = false;
                self.collapse_sidebar_if_expanded(viewport_width);
                self.skills_open = false;
                self.settings_open = !self.settings_open;
            }
            SidebarAction::ToggleSkills => {
                self.sidebar_drawer_open = false;
                self.collapse_sidebar_if_expanded(viewport_width);
                self.settings_open = false;
                self.suggestion_popover.open = false;
                self.skills_open = !self.skills_open;
                if self.skills_open {
                    self.refresh_skills_browser_all();
                }
            }
            SidebarAction::CloseDrawer => {
                self.sidebar_drawer_open = false;
            }
        }
    }

    fn cached_active_file_changes(&mut self) -> Arc<Vec<crate::inspector::SessionFileChange>> {
        let Some(session) = self.view.active_session() else {
            self.cached_file_changes = None;
            return Arc::new(Vec::new());
        };
        let session_id = session.session_id;
        let durable_revision = session.durable_revision();
        let timeline_len = session.timeline().len();
        if let Some(cached) = &self.cached_file_changes
            && cached.session_id == session_id
            && cached.durable_revision == durable_revision
            && cached.timeline_len == timeline_len
            && cached.workspace == self.view.workspace
        {
            return Arc::clone(&cached.changes);
        }
        let changes = Arc::new(collect_session_file_changes_for_workspace(
            session,
            self.view.workspace.as_deref(),
        ));
        self.cached_file_changes = Some(CachedFileChanges {
            session_id,
            durable_revision,
            timeline_len,
            workspace: self.view.workspace.clone(),
            changes: Arc::clone(&changes),
        });
        changes
    }

    fn cached_review_sources(
        &mut self,
        file_changes: &[crate::inspector::SessionFileChange],
    ) -> Arc<BTreeMap<BlockId, Vec<SourceCandidate>>> {
        let Some(session) = self.view.active_session() else {
            self.cached_review_sources = None;
            return Arc::new(BTreeMap::new());
        };
        let session_id = session.session_id;
        let durable_revision = session.durable_revision();
        let timeline_len = session.timeline().len();
        let mut block_ids: Vec<BlockId> = Vec::new();
        let mut seen: BTreeSet<BlockId> = BTreeSet::new();
        for change in file_changes {
            for block in &change.blocks {
                if let Some(block_id) = block.block_id
                    && seen.insert(block_id)
                {
                    block_ids.push(block_id);
                }
            }
        }
        if let Some(cached) = &self.cached_review_sources
            && cached.session_id == session_id
            && cached.durable_revision == durable_revision
            && cached.timeline_len == timeline_len
            && cached.block_ids == block_ids
        {
            return Arc::clone(&cached.sources);
        }
        let requested: BTreeSet<BlockId> = block_ids.iter().copied().collect();
        let sources = Arc::new(session.source_candidates_for_blocks(&requested));
        self.cached_review_sources = Some(CachedReviewSources {
            session_id,
            durable_revision,
            timeline_len,
            block_ids,
            sources: Arc::clone(&sources),
        });
        sources
    }

    fn session_breadcrumb_label(item: &SessionListItem) -> String {
        if let Some(lineage) = &item.lineage {
            return lineage.name.to_string();
        }
        if let Some(title) = item.title.as_deref() {
            let cleaned = sanitize_untrusted_text(title, 36);
            if !cleaned.is_empty() {
                return cleaned;
            }
        }
        if let Some(preview) = item.preview.as_deref() {
            let cleaned = sanitize_untrusted_text(&clean_session_title(preview), 36);
            if !cleaned.is_empty() {
                return cleaned;
            }
        }
        workspace_display_name(&item.workspace)
    }

    fn active_lineage_trail(&self) -> Vec<(SessionId, String)> {
        let Some(active_id) = self.view.active_session_id else {
            return Vec::new();
        };
        let mut trail = Vec::new();
        let mut visited = BTreeSet::new();
        visited.insert(active_id);
        let mut current_parent = self
            .view
            .sessions
            .iter()
            .find(|entry| entry.session_id == active_id)
            .and_then(|entry| entry.lineage.as_ref().map(|l| l.parent_session_id));

        while let Some(parent_id) = current_parent {
            if trail.len() >= 8 || !visited.insert(parent_id) {
                break;
            }
            let Some(parent_item) = self
                .view
                .sessions
                .iter()
                .find(|entry| entry.session_id == parent_id)
            else {
                break;
            };
            trail.push((parent_id, Self::session_breadcrumb_label(parent_item)));
            current_parent = parent_item
                .lineage
                .as_ref()
                .map(|lineage| lineage.parent_session_id);
        }
        trail.reverse();
        trail
    }

    fn active_session_title(&self) -> String {
        if let Some(active_id) = self.view.active_session_id
            && let Some(item) = self
                .view
                .sessions
                .iter()
                .find(|entry| entry.session_id == active_id)
        {
            if let Some(lineage) = &item.lineage {
                return lineage.name.to_string();
            }
            if let Some(title) = item.title.as_deref() {
                let cleaned = sanitize_untrusted_text(title, 72);
                if !cleaned.is_empty() {
                    return cleaned;
                }
            }
            if let Some(preview) = item.preview.as_deref() {
                let cleaned = clean_session_title(preview);
                if !cleaned.is_empty() {
                    return cleaned;
                }
            }
        }
        self.view
            .workspace
            .as_deref()
            .map(workspace_display_name)
            .unwrap_or_else(|| "Harutal".to_owned())
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context, viewport_width: f32) {
        let new_session = ctx.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::N));
        let focus_composer = ctx.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::K));
        let toggle_settings =
            ctx.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::Comma));
        let toggle_sidebar = ctx.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::B));
        let toggle_expand = ctx.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::Num0));
        let toggle_review = ctx.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::D));
        let open_project = ctx.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::O));
        if new_session {
            self.settings_open = false;
            self.collapse_sidebar_if_expanded(viewport_width);
            self.workspace_mode = WorkspaceMode::Session;
            self.new_session();
        }
        if focus_composer {
            self.settings_open = false;
            self.collapse_sidebar_if_expanded(viewport_width);
            if let Some(session_id) = self.view.active_session_id
                && let Some(composer) = self.composers.get_mut(&session_id)
            {
                composer.request_focus();
            }
        }
        if toggle_settings {
            self.collapse_sidebar_if_expanded(viewport_width);
            self.settings_open = !self.settings_open;
        }
        if toggle_sidebar {
            if viewport_width < BREAKPOINT_SIDEBAR_DRAWER {
                self.sidebar_drawer_open = !self.sidebar_drawer_open;
            } else if self.sidebar_expanded {
                self.collapse_sidebar_if_expanded(viewport_width);
            } else {
                self.sidebar_open = !self.sidebar_open;
            }
        }
        if toggle_expand {
            self.toggle_sidebar_expand(viewport_width);
        }
        if toggle_review && !self.settings_open && self.view.active_session_id.is_some() {
            self.collapse_sidebar_if_expanded(viewport_width);
            self.workspace_mode = if self.workspace_mode == WorkspaceMode::Review {
                WorkspaceMode::Session
            } else {
                WorkspaceMode::Review
            };
        }
        if open_project {
            self.open_workspace_from_picker();
        }
    }
}

impl Drop for HarutalApp {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn canonicalize_or(path: PathBuf) -> PathBuf {
    fs::canonicalize(&path).unwrap_or(path)
}

fn model_concurrency_limits(
    config: &ConfigV1,
) -> Vec<(
    (harutal_core::ids::ProviderId, harutal_core::ids::ModelId),
    Option<std::num::NonZeroU32>,
)> {
    let mut entries = Vec::new();
    for (provider_id, provider) in &config.providers {
        for (model_id, model) in &provider.models {
            entries.push((
                (provider_id.clone(), model_id.clone()),
                model.max_concurrent_requests,
            ));
        }
    }
    entries
}

fn permission_mode_label(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::ReadOnly => "read-only",
        PermissionMode::WorkspaceWrite => "workspace-write",
        PermissionMode::DangerFullAccess => "danger-full-access",
    }
}

fn clean_session_title(raw: &str) -> String {
    let mut parts = Vec::new();
    for word in raw.split_whitespace() {
        if word.chars().all(|ch| ch == '#') {
            continue;
        }
        let cleaned: String = word.chars().filter(|&ch| ch != '`').collect();
        let trimmed = cleaned.trim_matches('*');
        if !trimmed.is_empty() {
            parts.push(trimmed.to_owned());
        }
    }
    sanitize_untrusted_text(&parts.join(" "), 72)
}

fn resolve_worker_binary() -> Result<PathBuf, AppInitError> {
    if let Some(path) = std::env::var_os("HARUTAL_MONTY_WORKER_BIN") {
        let candidate = PathBuf::from(path);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    let executable = std::env::current_exe().map_err(AppInitError::Io)?;
    if let Some(parent) = executable.parent() {
        let candidate = parent.join("harutal-monty-worker");
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    let mut directory = executable.parent();
    while let Some(path) = directory {
        if matches!(
            path.file_name().and_then(|name| name.to_str()),
            Some("debug" | "release")
        ) {
            let candidate = path.join("harutal-monty-worker");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
        directory = path.parent();
    }
    Err(AppInitError::WorkerMissing(executable))
}

fn compute_sealed_usage(log: &JsonlLog, active_events: &[EventEnvelope]) -> UsageStats {
    let Some(first_active_seq) = active_events.first().map(|event| event.seq) else {
        return UsageStats::default();
    };
    if first_active_seq == Seq(0) {
        return UsageStats::default();
    }
    let Ok(context) = log.read_full_history_context_prefix() else {
        return UsageStats::default();
    };
    context
        .prefix
        .events
        .iter()
        .filter(|envelope| envelope.seq < first_active_seq)
        .fold(UsageStats::default(), |total, envelope| {
            match &envelope.event {
                SessionEvent::Usage {
                    input_tokens,
                    output_tokens,
                    reasoning_tokens,
                    cached_input_tokens,
                    ..
                } => total.saturating_add(UsageStats {
                    input_tokens: *input_tokens,
                    output_tokens: *output_tokens,
                    reasoning_tokens: *reasoning_tokens,
                    cached_input_tokens: *cached_input_tokens,
                }),
                _ => total,
            }
        })
}

fn open_logs_with_system(path: &Path) {
    let _ignored = open::that_detached(path);
}

mod render;
mod skills;

#[cfg(test)]
mod tests;
