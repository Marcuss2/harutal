//! Native eframe application shell and panel coordination.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui::{Color32, Key, Margin, Modifiers, Order, Pos2, Rect, RichText, Sense, Stroke};
use egui_phosphor::regular as icon;
use harutal_agent::protocol::{SessionCommand, SessionStatus, UiEvent};
use harutal_agent::tools::pipeline::{EventSink, ProgramClockPause};
use harutal_agent::{
    MontyRuntime, MontyRuntimeConfig, SessionActor, SessionActorConfig, SessionEventSink,
    SessionResetSink,
};
use harutal_config::credentials::CredentialStore;
use harutal_config::schema::{ConfigError, ConfigV1};
use harutal_config::store::ConfigStore;
use harutal_config::xdg::XdgRoots;
use harutal_core::SecretString;
use harutal_core::content::ImageRef;
use harutal_core::events::{EventEnvelope, SessionEvent, SessionHeader};
use harutal_core::ids::{ModelId, ProviderId, SessionId};
use harutal_core::llm::{
    DiscoveredModel, ModelCapabilities, ModelDiscoveryRequest, ProviderError, ProviderErrorKind,
};
use harutal_core::policy::{ApprovalDecision, PermissionMode};
use harutal_core::traits::{CancelToken, CodeRuntime, LlmClient};
use harutal_llm::{HttpLlmClient, ModelDiscovery, ProviderResolver};
use harutal_store::fs::SessionDir;
use harutal_store::jsonl::{JsonlLog, JsonlWriter, LogCursor};
use harutal_store::lock::SessionLock;
use harutal_store::projection::read_session_summary;
use thiserror::Error;
use tokio::sync::mpsc;

use crate::approval_card::{
    ApprovalCardAction, ApprovalCardData, ApprovalCardState, show_approval_card_with_tooltips,
};
use crate::composer::{
    ComposerEnvironment, ComposerFooterControls, ComposerImageLimits, ComposerOutput,
    ComposerServices, ComposerState, SendRequest, WorkState, show_with_footer as show_composer,
};
use crate::context_meter::{
    ContextMeterAction, ContextMeterModel, ContextMeterState, FullCompactionOutcome,
    FullCompactionState,
};
use crate::inspector::{
    InspectorAction, InspectorState, InspectorTab, collect_session_file_changes_for_workspace,
    show_inspector,
};
use crate::os_theme::{
    BREAKPOINT_INSPECTOR_OVERLAY, BREAKPOINT_SIDEBAR_DRAWER, HarutalTheme, INSPECTOR_DEFAULT_WIDTH,
    PortalAppearance, READING_MAX_WIDTH, SIDEBAR_DEFAULT_WIDTH, centered_column,
    install_fonts_for_theme, paint_brand_wordmark, paint_pinch_h_logo, spawn_portal_theme_watcher,
};
use crate::paradox_tooltip::{ParadoxTooltipState, TooltipAction, TooltipData};
use crate::session_bridge::SessionBridge;
use crate::settings::{
    CommitOutcome, ModelRefreshJob, ModelRefreshStatus, SettingsAction, SettingsState, SettingsTab,
};
use crate::sidebar::{
    MAX_SESSION_TITLE_CHARS, SessionTopBarOptions, SidebarAction, TopBarAction,
    pick_workspace_folder, sanitize_untrusted_text, show_session_top_bar,
    show_sidebar_with_options, show_utility_top_bar, workspace_display_name,
};
use crate::timeline::{TimelineAction, TimelineOptions, show_timeline_with_options};
use crate::view_model::{
    AppViewModel, Notice, SessionListItem, SessionLoadError, SessionUiStatus, SessionViewModel,
};

/// Shortest wait between two durable session reloads triggered by appended events.
const RELOAD_MIN_INTERVAL: Duration = Duration::from_millis(120);
/// A reload must be followed by this many times its own cost before the next one starts, so a
/// long session cannot spend the whole UI thread re-deriving its projection.
const RELOAD_COST_FACTOR: u32 = 4;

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
        let discovered = self.discovered_for(config, &config.agent.provider, &config.agent.model);
        match config.resolve_agent_capabilities(discovered.as_ref()) {
            Ok(capabilities) => capabilities,
            Err(_) => self.capabilities_for(config, &config.agent.provider, &config.agent.model),
        }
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
    open_logs: OpenLogsHandler,
    portal_theme_rx: Option<mpsc::UnboundedReceiver<PortalAppearance>>,
}

struct FullCompactionTracking {
    state: FullCompactionState,
    drive_sent: bool,
}

struct CachedFileChanges {
    session_id: SessionId,
    durable_revision: u64,
    timeline_len: usize,
    workspace: Option<PathBuf>,
    changes: Arc<Vec<crate::inspector::SessionFileChange>>,
}

/// Native `eframe` application shell owning one open workspace and its session panels.
pub struct HarutalApp {
    ctx: egui::Context,
    xdg: XdgRoots,
    theme: HarutalTheme,
    view: AppViewModel,
    settings: SettingsState,
    settings_open: bool,
    inspector: InspectorState,
    inspector_pref: Option<bool>,
    cached_file_changes: Option<CachedFileChanges>,
    sidebar_drawer_open: bool,
    lightbox_image: Option<ImageRef>,
    tooltips: ParadoxTooltipState,
    composer_services: ComposerServices,
    composers: BTreeMap<SessionId, ComposerState>,
    approval_state: ApprovalCardState,
    context_meter_state: ContextMeterState,
    runtime: tokio::runtime::Handle,
    owned_runtime: Option<tokio::runtime::Runtime>,
    worker_binary: PathBuf,
    resolver: Arc<AppProviderResolver>,
    llm: Arc<HttpLlmClient>,
    open_logs: OpenLogsHandler,
    bridges: BTreeMap<SessionId, SessionBridge>,
    session_runtimes: BTreeMap<SessionId, Arc<MontyRuntime>>,
    in_memory_sessions: BTreeMap<SessionId, SessionListItem>,
    full_compaction: BTreeMap<SessionId, FullCompactionTracking>,
    /// Where the GUI stopped reading each session log, so a reload reads only appended events.
    session_cursors: BTreeMap<SessionId, LogCursor>,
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
            open_logs,
            portal_theme_rx,
        } = parts;
        let config = settings.config().clone();
        resolver.set_config(config.clone());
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
            inspector: InspectorState::default(),
            inspector_pref: None,
            cached_file_changes: None,
            sidebar_drawer_open: false,
            lightbox_image: None,
            tooltips: ParadoxTooltipState::default(),
            composer_services: ComposerServices::native(&runtime),
            composers: BTreeMap::new(),
            approval_state: ApprovalCardState::default(),
            context_meter_state: ContextMeterState::default(),
            runtime,
            owned_runtime,
            worker_binary,
            resolver,
            llm,
            open_logs,
            bridges: BTreeMap::new(),
            session_runtimes: BTreeMap::new(),
            in_memory_sessions: BTreeMap::new(),
            full_compaction: BTreeMap::new(),
            session_cursors: BTreeMap::new(),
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
        let mut items: Vec<SessionListItem> = Vec::new();
        let mut seen: BTreeSet<SessionId> = BTreeSet::new();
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
                    if !events_path.is_file() {
                        continue;
                    }
                    let log = JsonlLog::new(events_path);
                    if let Ok(summary) = read_session_summary(&log)
                        && canonicalize_or(summary.workspace.clone()) == workspace
                    {
                        seen.insert(session_id);
                        items.push(SessionListItem::from(&summary));
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                self.view.push_notice(Notice::error(format!(
                    "Could not read sessions directory: {error}"
                )));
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
        self.view.set_session_draft(session_id, String::new());
    }

    fn select_session(&mut self, session_id: SessionId) {
        if let Some(active) = self.view.active_session_id
            && let Some(composer) = self.composers.get(&active)
        {
            let draft = composer.draft().to_owned();
            self.view.set_session_draft(active, draft);
        }
        self.view.select_session(session_id);
        self.view.set_session_load_error(None);
        if self.view.session(session_id).is_none() {
            self.load_session_from_log(session_id);
        }
        let draft = self.view.active_draft().to_owned();
        let should_focus = self
            .view
            .session(session_id)
            .is_some_and(|view| view.is_empty());
        let composer = self.composers.entry(session_id).or_default();
        composer.set_draft(draft);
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
    /// describe (a repaired, rewritten, or damaged log) falls back to a context read, which uses
    /// the full chain when intact and the active checkpoint when sealed history is unavailable.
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
        let mut tools = harutal_agent::tools::fs::descriptors();
        tools.push(harutal_agent::tools::shell::shell_descriptor());
        tools.extend(harutal_agent::tools::context_read::descriptors());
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
        let llm: Arc<dyn LlmClient> = Arc::<HttpLlmClient>::clone(&self.llm);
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

    fn dispatch_send(&mut self, request: SendRequest, ctx: &egui::Context) {
        let Some(session_id) = self.view.active_session_id else {
            self.view
                .push_notice(Notice::error("Select a session before sending a message."));
            return;
        };
        if self.view.session_load_error.is_some() {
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
        let command = SessionCommand::SendMessage {
            text: request.text,
            images: request.images,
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
        if let Some(view) = self.view.session_mut(session_id) {
            view.pending_approvals
                .retain(|pending| pending.approval_id != Some(action.approval_id));
        }
        self.view.apply_ui_event(
            session_id,
            &UiEvent::StatusChanged(SessionStatus::RunningTurn),
        );
        let command = SessionCommand::DecideApproval {
            approval_id: action.approval_id,
            decision: action.decision,
        };
        let failed = self
            .bridges
            .get(&session_id)
            .is_none_or(|bridge| bridge.send(command).is_err());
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
            if active && let Some(bridge) = self.bridges.get(&session_id) {
                let _ignored = bridge.stop();
                stopped_any = true;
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
                drive_sent: false,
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
                    drive_sent: false,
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
        ComposerEnvironment {
            provider_model_configured: summary.provider_model_configured,
            image_input: summary.image_input,
            limits: ComposerImageLimits::from(&config.limits),
            work,
        }
    }

    fn context_meter_model_for(&self, session_id: SessionId) -> Option<ContextMeterModel> {
        let session = self.view.session(session_id)?;
        let budget = self.view.config_summary().context_budget();
        let stats = session.context_stats(&budget);
        let tier = session.projection.context.active_reminder_tier;
        let idle = session.status == SessionUiStatus::Idle;
        let full_compaction = self
            .full_compaction
            .get(&session_id)
            .map_or(FullCompactionState::Idle, |track| track.state.clone());
        Some(ContextMeterModel::new(
            stats,
            budget.policy,
            tier,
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
        self.handle_permission_outcome(outcome);
    }

    fn handle_permission_outcome(&mut self, outcome: CommitOutcome) {
        match outcome {
            CommitOutcome::Applied => {
                let ctx = self.ctx.clone();
                self.process_settings_effects(&ctx);
            }
            CommitOutcome::Pending(_) => {
                self.settings_open = true;
                self.settings.select_tab(SettingsTab::Permissions);
            }
            CommitOutcome::Rejected(message) => {
                self.view.push_notice(Notice::error(format!(
                    "Permission change rejected: {message}"
                )));
            }
            CommitOutcome::Unchanged => {}
        }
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
        let mut follow_up: Vec<(SessionId, SessionCommand)> = Vec::new();
        for (session_id, event) in batch {
            self.handle_ui_event(
                session_id,
                &event,
                &mut durable,
                &mut refresh_list,
                &mut follow_up,
            );
        }
        for (session_id, force) in durable {
            self.pending_reloads
                .entry(session_id)
                .and_modify(|pending| *pending |= force)
                .or_insert(force);
        }
        self.flush_pending_reloads(ctx);
        for (session_id, command) in follow_up {
            if matches!(command, SessionCommand::FullCompaction)
                && self
                    .full_compaction
                    .get(&session_id)
                    .is_none_or(|track| !track.state.is_in_progress())
            {
                continue;
            }
            let failed = self
                .bridges
                .get(&session_id)
                .is_none_or(|bridge| bridge.send(command).is_err());
            if failed {
                if let Some(track) = self.full_compaction.get_mut(&session_id) {
                    track.state = FullCompactionState::Finished(FullCompactionOutcome::Error {
                        message: "the session actor stopped before compaction could continue"
                            .to_owned(),
                    });
                    track.drive_sent = false;
                }
                self.push_session_notice(
                    session_id,
                    Notice::error("The session actor stopped before compaction could continue."),
                );
            }
        }
        for session_id in disconnected {
            self.close_session(session_id);
        }
        if refresh_list {
            self.refresh_session_list();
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
        follow_up: &mut Vec<(SessionId, SessionCommand)>,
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
            UiEvent::EventAppended(session_event) => {
                if matches!(session_event, SessionEvent::SessionRenamed { .. }) {
                    *refresh_list = true;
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
                SessionStatus::Compacting => {
                    if let Some(track) = self.full_compaction.get_mut(&session_id)
                        && track.state.is_in_progress()
                        && !track.drive_sent
                    {
                        track.drive_sent = true;
                        follow_up.push((session_id, SessionCommand::FullCompaction));
                    }
                }
                SessionStatus::Idle | SessionStatus::Closed => {
                    self.view.set_session_running(session_id, false);
                    // An idle session shows its final durable state immediately.
                    durable.insert(session_id, true);
                }
                SessionStatus::RunningTurn | SessionStatus::AwaitingApproval => {}
            },
            UiEvent::CompactionProgress { status } => {
                self.full_compaction.insert(
                    session_id,
                    FullCompactionTracking {
                        state: FullCompactionState::Finished(FullCompactionOutcome::from_status(
                            status,
                        )),
                        drive_sent: false,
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
                    track.drive_sent = false;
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
                    track.drive_sent = false;
                }
            }
            UiEvent::ApprovalRequired(_) | UiEvent::Warning(_) => {}
        }
    }

    fn handle_sidebar_action(&mut self, action: &SidebarAction) {
        match action {
            SidebarAction::OpenWorkspace => {
                self.sidebar_drawer_open = false;
                self.open_workspace_from_picker();
            }
            SidebarAction::NewSession => {
                self.sidebar_drawer_open = false;
                self.settings_open = false;
                self.new_session();
            }
            SidebarAction::SelectSession(session_id) => {
                self.sidebar_drawer_open = false;
                self.settings_open = false;
                self.select_session(*session_id);
            }
            SidebarAction::RenameSession(session_id, title) => {
                self.rename_session(*session_id, title);
            }
            SidebarAction::DeleteSession(session_id) => {
                self.delete_session(*session_id);
            }
            SidebarAction::ToggleSettings => {
                self.sidebar_drawer_open = false;
                self.settings_open = !self.settings_open;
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

    fn toggle_inspector(&mut self, viewport_width: f32) {
        let currently_open = self
            .inspector_pref
            .unwrap_or(viewport_width >= BREAKPOINT_INSPECTOR_OVERLAY);
        self.inspector_pref = Some(!currently_open);
    }

    fn active_session_title(&self) -> String {
        if let Some(active_id) = self.view.active_session_id
            && let Some(item) = self
                .view
                .sessions
                .iter()
                .find(|entry| entry.session_id == active_id)
        {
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
        let toggle_inspector =
            ctx.input_mut(|input| input.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::I));
        if new_session {
            self.settings_open = false;
            self.new_session();
        }
        if focus_composer {
            self.settings_open = false;
            if let Some(session_id) = self.view.active_session_id
                && let Some(composer) = self.composers.get_mut(&session_id)
            {
                composer.request_focus();
            }
        }
        if toggle_settings {
            self.settings_open = !self.settings_open;
        }
        if toggle_inspector {
            self.toggle_inspector(viewport_width);
        }
    }
}

impl eframe::App for HarutalApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_background(&ctx);
        let viewport_rect = ctx.content_rect();
        let viewport_width = viewport_rect.width().max(1.0);
        self.handle_shortcuts(&ctx, viewport_width);
        self.tooltips.begin_frame();

        let active_id = self.view.active_session_id;
        let meter_model = active_id.and_then(|id| self.context_meter_model_for(id));
        let is_session_view = !self.settings_open
            && self.view.workspace.is_some()
            && self.view.session_load_error.is_none()
            && active_id.is_some();
        let narrow_sidebar = viewport_width < BREAKPOINT_SIDEBAR_DRAWER;
        if !narrow_sidebar {
            self.sidebar_drawer_open = false;
        }

        let inspector_open = is_session_view
            && self
                .inspector_pref
                .unwrap_or(viewport_width >= BREAKPOINT_INSPECTOR_OVERLAY);
        let docked_inspector = inspector_open && viewport_width >= BREAKPOINT_INSPECTOR_OVERLAY;

        let file_changes = self.cached_active_file_changes();

        // Approval keyboard intercept runs first when the approval card holds focus.
        if let Some(data) = self.active_approval_data()
            && self.approval_state.has_focus(&ctx)
        {
            let enter = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter));
            let escape = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape));
            if enter || escape {
                let action = ApprovalCardAction {
                    approval_id: data.approval_id,
                    decision: if enter {
                        ApprovalDecision::Once
                    } else {
                        ApprovalDecision::Deny
                    },
                    consumed_enter: enter,
                    consumed_escape: escape,
                };
                self.decide_approval(action, &ctx);
            }
        }

        // 1. FIRST: Full-height left sidebar (`>= 880 px`; collapses to overlay drawer `< 880 px`).
        let mut sidebar_actions = Vec::new();
        if !narrow_sidebar {
            let panel_actions = egui::Panel::left("harutal_sidebar")
                .resizable(true)
                .default_size(SIDEBAR_DEFAULT_WIDTH)
                .size_range(190.0..=360.0)
                .show_separator_line(true)
                .frame(
                    egui::Frame::new()
                        .fill(self.theme.win_alt)
                        .inner_margin(Margin::ZERO),
                )
                .show(ui, |ui| {
                    show_sidebar_with_options(
                        ui,
                        &self.view,
                        self.settings_open,
                        false,
                        Some(&mut self.tooltips),
                    )
                })
                .inner;
            sidebar_actions.extend(panel_actions);
        }

        // 2. SECOND: Full-height right Inspector (`>= 1320 px` docked on session view only; hidden on Settings/Empty/Error).
        let mut inspector_action =
            if docked_inspector && let Some(session) = self.view.active_session() {
                egui::Panel::right("harutal_inspector")
                    .resizable(true)
                    .default_size(INSPECTOR_DEFAULT_WIDTH)
                    .size_range(280.0..=560.0)
                    .show_separator_line(true)
                    .frame(
                        egui::Frame::new()
                            .fill(self.theme.win_alt)
                            .inner_margin(Margin::ZERO),
                    )
                    .show(ui, |ui| {
                        show_inspector(
                            ui,
                            &mut self.inspector,
                            &self.theme,
                            session,
                            meter_model.as_ref(),
                            &file_changes,
                            &mut self.tooltips,
                        )
                    })
                    .inner
            } else {
                None
            };

        // 3. THIRD: Central workspace pane owning top bar, approval gate, unified composer, and timeline.
        let mut top_bar_actions: Vec<TopBarAction> = Vec::new();
        let mut composer_output = ComposerOutput::default();
        let mut approval_action: Option<ApprovalCardAction> = None;
        let mut open_workspace_clicked = false;
        let mut open_settings_clicked = false;
        let mut timeline_actions: Vec<TimelineAction> = Vec::new();

        let central_frame = egui::Frame::new()
            .fill(self.theme.win_bg)
            .inner_margin(Margin::ZERO);
        egui::CentralPanel::default()
            .frame(central_frame)
            .show(ui, |ui| {
                // Slim 42 px contextual top bar inside the workspace column.
                let session_title = self.active_session_title();
                let utility_title = if self.settings_open {
                    Some("Settings")
                } else if self.view.workspace.is_none() {
                    Some("Workspace")
                } else if let Some(err) = &self.view.session_load_error {
                    Some(if err.repairable {
                        "Log recovery"
                    } else {
                        "Corrupted log"
                    })
                } else {
                    None
                };

                egui::Panel::top("harutal_central_top_bar")
                    .show_separator_line(false)
                    .frame(egui::Frame::NONE)
                    .show(ui, |ui| {
                        if let Some(title) = utility_title {
                            let back = if self.settings_open && self.view.workspace.is_some() {
                                Some("Back to session")
                            } else {
                                None
                            };
                            top_bar_actions = show_utility_top_bar(ui, title, narrow_sidebar, back);
                        } else {
                            top_bar_actions = show_session_top_bar(
                                ui,
                                &self.view.top_bar,
                                &session_title,
                                SessionTopBarOptions {
                                    narrow_sidebar,
                                    inspector_open,
                                    file_changes_count: file_changes.len(),
                                },
                            );
                        }
                    });

                if self.view.workspace.is_none() && !self.settings_open {
                    // Centered No-Workspace welcome view with 64×64 Pinch H logo and brand wordmark.
                    ui.vertical_centered(|ui| {
                        ui.add_space(64.0);
                        let (logo_rect, _) =
                            ui.allocate_exact_size(egui::vec2(64.0, 64.0), Sense::hover());
                        paint_pinch_h_logo(
                            ui.painter(),
                            logo_rect,
                            self.theme.fg,
                            self.theme.accent,
                        );
                        ui.add_space(10.0);
                        paint_brand_wordmark(ui, 16.0, self.theme.fg_sec);
                        ui.add_space(10.0);
                        ui.label(
                            RichText::new("Open a workspace")
                                .size(18.0)
                                .strong()
                                .color(self.theme.fg),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(
                                "Choose a local project folder to begin a coding session.",
                            )
                            .color(self.theme.fg_muted),
                        );
                        ui.add_space(16.0);
                        ui.horizontal(|ui| {
                            let btn_row_w = 296.0_f32;
                            let pad = ((ui.available_width() - btn_row_w) * 0.5).max(0.0);
                            ui.add_space(pad);
                            if ui
                                .add(
                                    self.theme
                                        .primary_button("Open workspace…")
                                        .with_icon(icon::FOLDER),
                                )
                                .clicked()
                            {
                                open_workspace_clicked = true;
                            }
                            if ui
                                .add(
                                    self.theme
                                        .secondary_button("Open Settings")
                                        .with_icon(icon::GEAR),
                                )
                                .clicked()
                            {
                                open_settings_clicked = true;
                            }
                        });
                    });
                } else if self.settings_open {
                    self.settings.refresh_detected_response_states();
                    self.settings.ui_with_tooltip_mode(ui, self.tooltips.mode);
                } else if self.view.session_load_error.is_some() {
                    let session_dir = active_session_dir(&self.xdg, self.view.active_session_id);
                    timeline_actions = show_timeline_with_options(
                        ui,
                        &self.view,
                        session_dir.as_deref(),
                        &[],
                        TimelineOptions::blueprint(),
                    );
                } else {
                    let central_w = ui.available_width();
                    let min_pad = if central_w < 560.0 { 8.0 } else { 16.0 };

                    // Unified composer + instrument footer pinned to the bottom of the central pane.
                    if let Some(session_id) = active_id {
                        let env = self.composer_environment(session_id);
                        let model_label = bottom_model_summary(&self.view);
                        let perm_mode = self.view.top_bar.permission_mode;
                        let composers = &mut self.composers;
                        let services = &mut self.composer_services;
                        let meter_state = &mut self.context_meter_state;
                        let tooltips = &mut self.tooltips;
                        let bg = self.theme.win_bg;
                        composer_output = egui::Panel::bottom("harutal_composer")
                            .show_separator_line(false)
                            .frame(egui::Frame::new().fill(bg).inner_margin(Margin {
                                left: 0,
                                right: 0,
                                top: 6,
                                bottom: 10,
                            }))
                            .show(ui, |ui| {
                                centered_column(ui, READING_MAX_WIDTH, min_pad, |ui| {
                                    composers.get_mut(&session_id).map_or_else(
                                        ComposerOutput::default,
                                        |composer| {
                                            show_composer(
                                                ui,
                                                composer,
                                                &env,
                                                services,
                                                Some(ComposerFooterControls {
                                                    permission_mode: perm_mode,
                                                    meter_state,
                                                    meter_model: meter_model.as_ref(),
                                                    model_label: &model_label,
                                                    tooltips: Some(tooltips),
                                                }),
                                            )
                                        },
                                    )
                                })
                            })
                            .inner;
                        if let Some(composer) = self.composers.get(&session_id) {
                            let draft = composer.draft().to_owned();
                            self.view.set_session_draft(session_id, draft);
                        }
                    }

                    // Approval gate directly above the composer when a host approval is pending.
                    if let Some(data) = self.active_approval_data() {
                        let bg = self.theme.win_bg;
                        let max_approval_h = (ui.available_height() * 0.68).max(320.0);
                        approval_action = egui::Panel::bottom("harutal_approval")
                            .resizable(false)
                            .size_range(0.0..=max_approval_h)
                            .show_separator_line(false)
                            .frame(egui::Frame::new().fill(bg).inner_margin(Margin {
                                left: 0,
                                right: 0,
                                top: 6,
                                bottom: 4,
                            }))
                            .show(ui, |ui| {
                                centered_column(ui, READING_MAX_WIDTH, min_pad, |ui| {
                                    show_approval_card_with_tooltips(
                                        ui,
                                        &mut self.approval_state,
                                        &data,
                                        Some(&mut self.tooltips),
                                    )
                                })
                            })
                            .inner;
                    }

                    // Main conversation timeline occupying remaining central space.
                    let session_dir = active_session_dir(&self.xdg, self.view.active_session_id);
                    timeline_actions = show_timeline_with_options(
                        ui,
                        &self.view,
                        session_dir.as_deref(),
                        &[],
                        TimelineOptions::blueprint(),
                    );
                }
            });

        // Process top-bar drawer toggles immediately so overlay Areas begin mounting on the click frame.
        for action in top_bar_actions {
            match action {
                TopBarAction::ToggleSidebarDrawer => {
                    self.sidebar_drawer_open = !self.sidebar_drawer_open;
                }
                TopBarAction::ToggleInspector => self.toggle_inspector(viewport_width),
                TopBarAction::BackToSession => self.settings_open = false,
                TopBarAction::OpenSettings => self.settings_open = true,
            }
        }
        let inspector_open_now = is_session_view
            && !self.settings_open
            && self
                .inspector_pref
                .unwrap_or(viewport_width >= BREAKPOINT_INSPECTOR_OVERLAY);
        let overlay_inspector = inspector_open_now && viewport_width < BREAKPOINT_INSPECTOR_OVERLAY;

        // Overlay Sidebar Drawer (< 880 px) with click-away dimmed scrim.
        if narrow_sidebar && self.sidebar_drawer_open {
            if render_overlay_scrim(&ctx, "harutal_sidebar_scrim", viewport_rect) {
                self.sidebar_drawer_open = false;
            }
            let drawer_w = SIDEBAR_DEFAULT_WIDTH.min((viewport_width - 40.0).max(200.0));
            let drawer_size = egui::vec2(drawer_w, viewport_rect.height());
            let drawer_actions = egui::Area::new(egui::Id::unique("harutal_sidebar_drawer"))
                .order(Order::Foreground)
                .fade_in(false)
                .fixed_pos(viewport_rect.left_top())
                .default_size(drawer_size)
                .show(&ctx, |ui| {
                    egui::Frame::new()
                        .fill(self.theme.win_alt)
                        .stroke(Stroke::new(1.0, self.theme.border_strong))
                        .inner_margin(Margin::ZERO)
                        .show(ui, |ui| {
                            ui.set_width(drawer_w);
                            ui.set_height(viewport_rect.height());
                            show_sidebar_with_options(
                                ui,
                                &self.view,
                                self.settings_open,
                                true,
                                Some(&mut self.tooltips),
                            )
                        })
                        .inner
                })
                .inner;
            sidebar_actions.extend(drawer_actions);
        }

        // Overlay Inspector Drawer (< 1320 px when toggled open) with click-away dimmed scrim.
        if overlay_inspector && let Some(session) = self.view.active_session() {
            if render_overlay_scrim(&ctx, "harutal_inspector_scrim", viewport_rect) {
                self.inspector_pref = Some(false);
            }
            let drawer_w = INSPECTOR_DEFAULT_WIDTH.min((viewport_width - 32.0).max(260.0));
            let drawer_size = egui::vec2(drawer_w, viewport_rect.height());
            let x = (viewport_rect.right() - drawer_w).max(viewport_rect.left());
            let overlay_act = egui::Area::new(egui::Id::unique("harutal_inspector_drawer"))
                .order(Order::Foreground)
                .fade_in(false)
                .fixed_pos(Pos2::new(x, viewport_rect.top()))
                .default_size(drawer_size)
                .show(&ctx, |ui| {
                    egui::Frame::new()
                        .fill(self.theme.win_alt)
                        .stroke(Stroke::new(1.0, self.theme.border_strong))
                        .inner_margin(Margin::ZERO)
                        .show(ui, |ui| {
                            ui.set_width(drawer_w);
                            ui.set_height(viewport_rect.height());
                            show_inspector(
                                ui,
                                &mut self.inspector,
                                &self.theme,
                                session,
                                meter_model.as_ref(),
                                &file_changes,
                                &mut self.tooltips,
                            )
                        })
                        .inner
                })
                .inner;
            if overlay_act.is_some() {
                inspector_action = overlay_act;
            }
        }

        // Dispatch emitted actions cleanly after panel layout completes.
        for action in &sidebar_actions {
            self.handle_sidebar_action(action);
        }
        if let Some(action) = inspector_action {
            match action {
                InspectorAction::Close => self.inspector_pref = Some(false),
                InspectorAction::RequestFullCompaction => self.request_full_compaction(&ctx),
                InspectorAction::StopCompaction => self.request_stop(&ctx),
            }
        }
        if let Some(action) = composer_output.meter_action {
            match action {
                ContextMeterAction::RequestFullCompaction => {
                    self.request_full_compaction(&ctx);
                }
                ContextMeterAction::StopCompaction => self.request_stop(&ctx),
                ContextMeterAction::ToggleInspectorContext => {
                    self.tooltips.close_all();
                    let currently_open_on_context =
                        inspector_open && self.inspector.tab == InspectorTab::Context;
                    if currently_open_on_context {
                        self.inspector_pref = Some(false);
                    } else {
                        self.inspector.tab = InspectorTab::Context;
                        self.inspector_pref = Some(true);
                    }
                }
            }
        }
        if let Some(mode) = composer_output.permission_change {
            self.change_permission_mode(mode);
        }
        if let Some(request) = composer_output.send {
            self.dispatch_send(request, &ctx);
        }
        if composer_output.stop {
            self.request_stop(&ctx);
        }
        if composer_output.open_settings || open_settings_clicked {
            self.settings_open = true;
        }
        if let Some(action) = approval_action {
            self.decide_approval(action, &ctx);
        }
        if open_workspace_clicked {
            self.open_workspace_from_picker();
        }
        for action in timeline_actions {
            match action {
                TimelineAction::OpenLogs => {
                    let logs_dir = self.xdg.logs_dir();
                    (self.open_logs)(&logs_dir);
                }
                TimelineAction::RepairTruncatedLog => {
                    if let Some(session_id) = self.view.active_session_id {
                        self.repair_active_session_log(session_id);
                    }
                }
                TimelineAction::OpenFileInInspector(path) => {
                    self.inspector.tab = InspectorTab::Changes;
                    self.inspector.selected_file = Some(path);
                    self.inspector_pref = Some(true);
                }
                TimelineAction::OpenImageLightbox(image) => {
                    self.lightbox_image = Some(image);
                }
            }
        }

        // In-app Image Lightbox modal (zoomed view of attached session image).
        if let Some(image) = self.lightbox_image.clone() {
            let session_dir = active_session_dir(&self.xdg, self.view.active_session_id);
            if render_image_lightbox(&ctx, &self.theme, session_dir.as_deref(), &image) {
                self.lightbox_image = None;
            }
        }

        // Paradox nested lockable tooltips (rendered above all chrome, zero repaint when idle).
        let tooltip_action = {
            let data = build_tooltip_data(&self.view, self.settings.config(), meter_model.as_ref());
            self.tooltips.show(&ctx, &self.theme, &data)
        };
        if let Some(action) = tooltip_action {
            match action {
                TooltipAction::OpenSettings(tab) => {
                    self.settings.select_tab(tab);
                    self.settings_open = true;
                }
                TooltipAction::OpenInspectorContext => {
                    self.inspector.tab = InspectorTab::Context;
                    self.inspector_pref = Some(true);
                }
            }
            ctx.request_repaint();
        }

        // Global Escape hierarchy (Lightbox -> Settings confirmation -> Model picker ->
        // Paradox tooltip -> Overlay drawer -> Active model refresh -> Close Settings).
        if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
            if self.lightbox_image.is_some() {
                self.lightbox_image = None;
            } else if self.settings_open && self.settings.pending_confirmation().is_some() {
                self.settings.cancel_pending();
            } else if self.settings.model_picker_open() {
                self.settings.close_model_picker();
                if matches!(
                    self.settings.model_refresh_status(),
                    ModelRefreshStatus::Running { .. }
                ) {
                    let _ignored = self.settings.cancel_model_refresh();
                }
            } else if self.tooltips.pop_layer() {
                // Popped one tooltip layer.
            } else if self.sidebar_drawer_open {
                self.sidebar_drawer_open = false;
            } else if overlay_inspector {
                self.inspector_pref = Some(false);
            } else if self.settings_open {
                if matches!(
                    self.settings.model_refresh_status(),
                    ModelRefreshStatus::Running { .. }
                ) {
                    let _ignored = self.settings.cancel_model_refresh();
                } else {
                    self.settings_open = false;
                }
            }
        }

        if !self.settings_open {
            self.settings.close_model_picker();
        }
        self.process_settings_effects(&ctx);
        if self.approval_state.is_active() && self.active_approval_data().is_none() {
            self.approval_state.release(&ctx);
        }
    }

    fn on_exit(&mut self) {
        self.shutdown();
    }
}

fn build_tooltip_data<'a>(
    view: &'a AppViewModel,
    config: &ConfigV1,
    meter_model: Option<&ContextMeterModel>,
) -> TooltipData<'a> {
    let top = &view.top_bar;
    let policy = meter_model.map_or_else(Default::default, |m| m.policy);
    let (summaries_count, summaries_chars) = meter_model.map_or((0, 0), |m| {
        (m.stats.summaries.count, m.stats.summaries.chars)
    });
    let (agents_md_files, agents_md_chars) = view
        .active_session()
        .and_then(SessionViewModel::instructions)
        .map_or_else(
            || (Vec::new(), 0usize),
            |inst| {
                let files = inst
                    .files
                    .iter()
                    .map(|p| {
                        p.file_name().map_or_else(
                            || p.display().to_string(),
                            |n| n.to_string_lossy().into_owned(),
                        )
                    })
                    .collect();
                (files, inst.text.chars().count())
            },
        );
    let limits = &config.limits;
    TooltipData {
        last_input_tokens: top.last_input_tokens,
        last_cached_input_tokens: top.last_cached_input_tokens,
        effective_input_tokens: top.effective_input_tokens,
        context_window: top.context_window,
        output_limit_tokens: top.output_limit_tokens,
        policy,
        summaries_count,
        summaries_chars,
        provider: top.provider.as_deref(),
        model: top.model.as_deref(),
        reasoning: top.reasoning.as_deref(),
        stateful_responses: top.stateful_responses,
        agents_md_files,
        agents_md_chars,
        workspace_path: top.workspace.as_deref(),
        session_count: view.sessions.len(),
        max_image_bytes: limits.max_image_bytes,
        max_images_per_message: limits.max_images_per_message,
        max_message_image_bytes: limits.max_message_image_bytes,
    }
}

fn render_overlay_scrim(ctx: &egui::Context, id: &'static str, rect: Rect) -> bool {
    let mut dismissed = false;
    egui::Area::new(egui::Id::unique(id))
        .order(Order::Middle)
        .fade_in(false)
        .fixed_pos(rect.left_top())
        .default_size(rect.size())
        .show(ctx, |ui| {
            let resp = ui.allocate_rect(rect, Sense::click());
            ui.painter()
                .rect_filled(rect, 0.0, Color32::from_black_alpha(120));
            if resp.clicked() {
                dismissed = true;
            }
        });
    dismissed
}

fn render_image_lightbox(
    ctx: &egui::Context,
    theme: &HarutalTheme,
    session_dir: Option<&Path>,
    image: &ImageRef,
) -> bool {
    let mut close = false;
    let name = image.name.as_deref().map_or_else(
        || "Attached image".to_owned(),
        |raw| sanitize_untrusted_text(raw, 80),
    );
    egui::Modal::new(egui::Id::unique("harutal_image_lightbox")).show(ctx, |ui| {
        ui.set_max_width(720.0);
        ui.spacing_mut().item_spacing.y = 8.0;
        ui.horizontal(|ui| {
            ui.label(RichText::new(&name).strong().color(theme.fg));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add(theme.quiet_button("Close preview", false)).clicked() {
                    close = true;
                }
            });
        });
        if let Some(dir) = session_dir {
            let blob_path = SessionDir::new(dir).blob_path(&image.sha256);
            if let Ok(bytes) = fs::read(&blob_path)
                && let Some(decoded) = crate::composer::decode_preview(&bytes)
            {
                let tex = ctx.load_texture(
                    format!("harutal-lightbox-{}", image.sha256),
                    decoded,
                    egui::TextureOptions::LINEAR,
                );
                let sz = tex.resolution_vec2();
                let scale = (680.0 / sz.x.max(1.0)).min(480.0 / sz.y.max(1.0)).min(2.0);
                ui.add(egui::Image::new((tex.id(), sz * scale)));
            }
        }
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            for chip in [
                format!("{}×{}", image.width.get(), image.height.get()),
                format!("{} bytes", image.bytes.get()),
                image.media_type.as_str().to_owned(),
            ] {
                egui::Frame::new()
                    .fill(theme.code_bg)
                    .stroke(Stroke::new(1.0, theme.hairline))
                    .corner_radius(egui::CornerRadius::same(3))
                    .inner_margin(Margin::symmetric(5, 1))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(chip)
                                .monospace()
                                .small()
                                .color(theme.fg_muted),
                        );
                    });
            }
            ui.add(
                egui::Label::new(
                    RichText::new(format!("sha256 {}", image.sha256))
                        .monospace()
                        .small()
                        .color(theme.fg_muted),
                )
                .selectable(true),
            );
        });
    });
    close
}

impl Drop for HarutalApp {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn canonicalize_or(path: PathBuf) -> PathBuf {
    fs::canonicalize(&path).unwrap_or(path)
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

fn bottom_model_summary(view: &AppViewModel) -> String {
    let top_bar = &view.top_bar;
    match (&top_bar.provider, &top_bar.model) {
        (Some(provider), Some(model)) => {
            let mut text = format!("{provider} / {model}");
            if let Some(reasoning) = &top_bar.reasoning {
                text.push_str(&format!(" (reasoning: {reasoning})"));
            }
            text
        }
        _ => "No provider/model configured".to_owned(),
    }
}

fn active_session_dir(xdg: &XdgRoots, session_id: Option<SessionId>) -> Option<PathBuf> {
    let session_id = session_id?;
    Some(
        SessionDir::for_session(&xdg.sessions_dir(), &session_id)
            .root()
            .to_path_buf(),
    )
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

fn open_logs_with_system(path: &Path) {
    let _ignored = open::that_detached(path);
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write as _};
    use std::time::Instant;

    use egui_kittest::Harness;
    use egui_kittest::kittest::{By, Queryable as _};
    use harutal_config::credentials::{
        CredentialName, CredentialRef, EnvSource, EnvVarName, KeychainBackend, KeychainError,
        SaveDestination,
    };
    use harutal_config::schema::{ModelConfig, ProviderConfig, ResponseState};
    use harutal_core::content::{AssistantPart, UserContentPart};
    use harutal_core::events::{
        CompactionStatus, EventEnvelope, SessionEvent, SessionHeader, TurnEndReason,
    };
    use harutal_core::ids::{ApiProtocol, BaseUrl};
    use harutal_core::ids::{Seq, TurnId};
    use harutal_llm::test_support::{MockOpenAiServer, MockResponse};
    use harutal_store::projection::UiTimelineItem;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::*;
    use crate::composer::LocalImageCandidate;
    use crate::view_model::NoticeLevel;

    struct NoKeychain;

    impl KeychainBackend for NoKeychain {
        fn get(&self, _name: &CredentialName) -> Result<SecretString, KeychainError> {
            Err(KeychainError::Unavailable)
        }

        fn set(&self, _name: &CredentialName, _secret: &SecretString) -> Result<(), KeychainError> {
            Err(KeychainError::Unavailable)
        }

        fn delete(&self, _name: &CredentialName) -> Result<(), KeychainError> {
            Err(KeychainError::Unavailable)
        }
    }

    struct NoEnv;

    impl EnvSource for NoEnv {
        fn get(&self, _variable: &EnvVarName) -> Option<SecretString> {
            None
        }
    }

    struct TestEnv {
        _temp: TempDir,
        xdg: XdgRoots,
        workspace: PathBuf,
        runtime: tokio::runtime::Runtime,
        server: MockOpenAiServer,
        config: ConfigV1,
        opened_logs: Arc<Mutex<Vec<PathBuf>>>,
    }

    impl TestEnv {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let workspace = canonicalize_or(temp.path().join("workspace"));
            fs::create_dir_all(workspace.join("src")).unwrap();
            fs::write(
                workspace.join("src/lib.rs"),
                "pub fn answer() -> i32 {\n    41\n}\n",
            )
            .unwrap();
            let xdg = XdgRoots::for_home(temp.path()).unwrap();
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            let server = runtime.block_on(MockOpenAiServer::start(true)).unwrap();
            let provider_id = ProviderId::try_new("mock".to_owned()).unwrap();
            let model_id = ModelId::try_new("mock-model".to_owned()).unwrap();
            let model = ModelConfig {
                image_input: Some(true),
                reasoning_replay: Some(false),
                ..ModelConfig::default()
            };
            let provider = ProviderConfig {
                display_name: "Offline Mock".to_owned(),
                base_url: BaseUrl::parse(&server.base_url()).unwrap(),
                api: ApiProtocol::Responses,
                response_state: ResponseState::Stateless,
                credential: CredentialRef::parse("credential:offline").unwrap(),
                timeout_ms: 5_000,
                max_retries: 0,
                prompt_cache_key: false,
                models: BTreeMap::from([(model_id.clone(), model)]),
            };
            let mut config = ConfigV1::default();
            config.agent.provider = provider_id.clone();
            config.agent.model = model_id;
            config.providers.insert(provider_id, provider);
            config.validate().unwrap();
            ConfigStore::from_roots(&xdg).save(&config).unwrap();
            let credentials = CredentialStore::with_env(
                xdg.credentials_file(),
                Box::new(NoKeychain),
                Box::new(NoEnv),
            );
            let name = CredentialName::parse("offline").unwrap();
            let outcome = credentials
                .save(&name, &SecretString::from("offline-test-secret"))
                .unwrap();
            assert_eq!(outcome.destination, SaveDestination::FallbackFile);
            Self {
                _temp: temp,
                xdg,
                workspace,
                runtime,
                server,
                config,
                opened_logs: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn harness(&self, open_workspace: bool) -> Harness<'static, HarutalApp> {
            let xdg = self.xdg.clone();
            let config = self.config.clone();
            let workspace = self.workspace.clone();
            let runtime = self.runtime.handle().clone();
            let opened_logs = Arc::clone(&self.opened_logs);
            let worker_binary = resolve_worker_binary().unwrap();
            Harness::builder()
                .with_size(egui::Vec2::new(1280.0, 900.0))
                .with_context_setup(install_system_fonts)
                .allow_missing_glyphs()
                .build_eframe(move |cc| {
                    let settings = SettingsState::open(
                        ConfigStore::from_roots(&xdg),
                        CredentialStore::with_env(
                            xdg.credentials_file(),
                            Box::new(NoKeychain),
                            Box::new(NoEnv),
                        ),
                        &xdg,
                    );
                    let resolver = Arc::new(AppProviderResolver::new(
                        config.clone(),
                        CredentialStore::with_env(
                            xdg.credentials_file(),
                            Box::new(NoKeychain),
                            Box::new(NoEnv),
                        ),
                        xdg.cache_dir(),
                    ));
                    let resolver_trait: Arc<dyn ProviderResolver> =
                        Arc::<AppProviderResolver>::clone(&resolver);
                    let llm = Arc::new(HttpLlmClient::new(resolver_trait, xdg.cache_dir()));
                    let logs = Arc::clone(&opened_logs);
                    let open_logs: OpenLogsHandler = Box::new(move |path: &Path| {
                        logs.lock().unwrap().push(path.to_path_buf());
                    });
                    HarutalApp::from_parts(AppParts {
                        ctx: cc.egui_ctx.clone(),
                        xdg: xdg.clone(),
                        workspace: open_workspace.then(|| workspace.clone()),
                        runtime: runtime.clone(),
                        owned_runtime: None,
                        worker_binary: worker_binary.clone(),
                        settings,
                        resolver,
                        llm,
                        open_logs,
                        portal_theme_rx: None,
                    })
                })
        }

        fn log_events(&self, session_id: SessionId) -> Vec<EventEnvelope> {
            let dir = SessionDir::for_session(&self.xdg.sessions_dir(), &session_id);
            JsonlLog::for_session(&dir)
                .read_valid_prefix()
                .unwrap()
                .events
        }
    }

    fn sse_frame(event: &str, data: &Value) -> String {
        format!("event: {event}\ndata: {data}\n\n")
    }

    fn completed_frame(response_id: &str, input_tokens: u64) -> String {
        sse_frame(
            "response.completed",
            &json!({
                "type": "response.completed",
                "response": {
                    "id": response_id,
                    "status": "completed",
                    "usage": {
                        "input_tokens": input_tokens,
                        "output_tokens": 20,
                        "total_tokens": input_tokens + 20,
                    },
                },
            }),
        )
    }

    fn tool_call_sse(
        response_id: &str,
        call_id: &str,
        item_id: &str,
        code: &str,
        input_tokens: u64,
    ) -> String {
        let arguments = serde_json::to_string(&json!({"code": code})).unwrap();
        let mut sse = String::new();
        sse.push_str(&sse_frame(
            "response.output_item.done",
            &json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "id": item_id,
                    "type": "function_call",
                    "call_id": call_id,
                    "name": "run_code",
                    "arguments": arguments,
                },
            }),
        ));
        sse.push_str(&completed_frame(response_id, input_tokens));
        sse
    }

    fn final_text_sse(response_id: &str, text: &str, input_tokens: u64) -> String {
        let mut sse = String::new();
        sse.push_str(&sse_frame(
            "response.output_text.delta",
            &json!({
                "type": "response.output_text.delta",
                "item_id": "msg_final",
                "output_index": 0,
                "delta": text,
            }),
        ));
        sse.push_str(&sse_frame(
            "response.output_item.done",
            &json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "id": "msg_final",
                    "type": "message",
                    "role": "assistant",
                    "status": "completed",
                    "content": [{"type": "output_text", "text": text}],
                },
            }),
        ));
        sse.push_str(&completed_frame(response_id, input_tokens));
        sse
    }

    fn slow_stream_sse(response_id: &str, input_tokens: u64) -> String {
        let mut sse = String::new();
        for part in ["Partial ", "stream ", "tail"] {
            sse.push_str(&sse_frame(
                "response.output_text.delta",
                &json!({
                    "type": "response.output_text.delta",
                    "item_id": "msg_slow",
                    "output_index": 0,
                    "delta": part,
                }),
            ));
        }
        sse.push_str(&completed_frame(response_id, input_tokens));
        sse
    }

    fn sample_png() -> Vec<u8> {
        let buffer = image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]));
        let mut cursor = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(buffer)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .unwrap();
        cursor.into_inner()
    }

    fn click_button(harness: &mut Harness<'_, HarutalApp>, label: &str) {
        harness
            .get(By::new().role(egui::accesskit::Role::Button).label(label))
            .click_accesskit();
        harness.step();
    }

    fn click_button_contains(harness: &mut Harness<'_, HarutalApp>, label: &str) {
        harness
            .get(
                By::new()
                    .role(egui::accesskit::Role::Button)
                    .label_contains(label),
            )
            .click_accesskit();
        harness.step();
    }

    fn pump_until(
        harness: &mut Harness<'_, HarutalApp>,
        timeout: Duration,
        mut condition: impl FnMut(&HarutalApp) -> bool,
    ) {
        let deadline = Instant::now() + timeout;
        loop {
            harness.step();
            if condition(harness.state()) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for the application state"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn scroll_timeline_to_top(harness: &mut Harness<'_, HarutalApp>) {
        for _ in 0..40 {
            let pointer = egui::pos2(640.0, 450.0);
            harness
                .input_mut()
                .events
                .push(egui::Event::PointerMoved(pointer));
            harness.input_mut().events.push(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, 400.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: egui::Modifiers::NONE,
            });
            harness.step();
        }
    }

    fn has_label_contains(harness: &Harness<'_, HarutalApp>, needle: &str) -> bool {
        harness.query_all_by_label_contains(needle).next().is_some()
    }

    fn timeline_has_text(view: &SessionViewModel, needle: &str) -> bool {
        view.timeline().iter().any(|item| match item {
            UiTimelineItem::AssistantMessage { content, .. } => {
                content.iter().any(|part| match part {
                    AssistantPart::Text { text } => text.contains(needle),
                    AssistantPart::Reasoning { .. } => false,
                })
            }
            _ => false,
        })
    }

    fn write_truncated_session_log(env: &TestEnv, tail: &[u8]) -> (SessionId, PathBuf, Vec<u8>) {
        let session_id = SessionId::from_u128(uuid::Uuid::now_v7().as_u128());
        let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &session_id);
        dir.ensure_layout().unwrap();
        let log = JsonlLog::for_session(&dir);
        log.create(&SessionHeader::new(
            session_id,
            jiff::Timestamp::now(),
            env.workspace.clone(),
            "0.0.0",
        ))
        .unwrap();
        let turn_id = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1, 0));
        log.append_batch(&[EventEnvelope::new(
            Seq(0),
            jiff::Timestamp::now(),
            SessionEvent::TurnStart { turn_id },
        )])
        .unwrap();
        let valid_prefix = fs::read(log.path()).unwrap();
        let mut damaged = valid_prefix.clone();
        damaged.extend_from_slice(tail);
        fs::write(log.path(), &damaged).unwrap();
        (session_id, log.path().to_path_buf(), valid_prefix)
    }

    #[test]
    fn headless_full_loop_open_attach_stream_approve_compact_stop_and_replay() {
        let env = TestEnv::new();
        let workspace = env.workspace.clone();
        let source_path = workspace.join("src/lib.rs");
        let program = concat!(
            "edit = await tools.fs.edit(path=\"src/lib.rs\", old_string=\"41\", new_string=\"42\")\n",
            "proc = await tools.shell.exec(command=\"cat src/lib.rs\")\n",
            "return {\"replacements\": edit[\"replacements\"], \"stdout\": proc[\"stdout\"]}"
        );
        env.server.push(
            "/v1/responses",
            MockResponse::sse(&tool_call_sse(
                "resp_step_1",
                "call_run_1",
                "fc_1",
                program,
                120,
            )),
        );
        env.server.push(
            "/v1/responses",
            MockResponse::sse(&final_text_sse("resp_step_2", "Done.", 200)),
        );
        env.server.push(
            "/v1/responses",
            MockResponse::sse(&final_text_sse("resp_summary", "SUMMARY_MARKER", 300)),
        );
        let mut slow = MockResponse::sse(&slow_stream_sse("resp_slow", 400));
        slow.chunk_delay = Duration::from_millis(300);
        env.server.push("/v1/responses", slow);

        let mut harness = env.harness(false);
        harness.step();
        harness.state_mut().open_workspace(workspace.clone());
        harness.step();
        let session_id = harness.state().view.active_session_id.unwrap();
        assert_eq!(harness.state().view.sessions.len(), 1);
        assert_eq!(
            harness.state().view.active_session().unwrap().status,
            SessionUiStatus::Idle
        );
        assert!(
            env.server.captured_requests().is_empty(),
            "startup must not perform network calls"
        );

        let composer_env = harness.state().composer_environment(session_id);
        let composer = harness.state_mut().composers.get_mut(&session_id).unwrap();
        composer
            .attach_candidates(
                vec![LocalImageCandidate::from_encoded(
                    Some("shot.png".to_owned()),
                    sample_png(),
                )],
                &composer_env,
            )
            .unwrap();
        composer.set_draft("Edit the file and inspect it");
        harness.step();
        assert_eq!(
            harness.state().composers[&session_id].attachments().len(),
            1
        );
        click_button(&mut harness, "Send");
        pump_until(&mut harness, Duration::from_secs(10), |app| {
            app.active_approval_data().is_some()
        });
        harness.step();
        let approval = harness.state().active_approval_data().unwrap();
        assert_eq!(approval.prompt.tool.as_ref(), "shell.exec");
        assert!(harness.query_by_label("Approval required").is_some());
        assert!(has_label_contains(&harness, "cat src/lib.rs"));
        assert!(harness.query_by_label("Allow once").is_some());
        click_button(&mut harness, "Allow once");
        pump_until(&mut harness, Duration::from_secs(10), |app| {
            let Some(view) = app.view.active_session() else {
                return false;
            };
            view.status == SessionUiStatus::Idle && timeline_has_text(view, "Done.")
        });
        assert_eq!(
            fs::read_to_string(&source_path).unwrap(),
            "pub fn answer() -> i32 {\n    42\n}\n"
        );
        assert!(
            harness.state().observed_stream_deltas > 0,
            "stream deltas must reach the app"
        );
        assert!(harness.state().observed_stream_text.contains("Done."));

        let events = env.log_events(session_id);
        let image_ref = events
            .iter()
            .find_map(|envelope| match &envelope.event {
                SessionEvent::UserMessage { content, .. } => {
                    content.iter().find_map(|part| match part {
                        UserContentPart::Image(image) => Some(image.clone()),
                        UserContentPart::Text { .. } => None,
                    })
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(image_ref.name.as_deref(), Some("shot.png"));
        let blob_path = SessionDir::for_session(&env.xdg.sessions_dir(), &session_id)
            .blob_path(&image_ref.sha256);
        assert!(blob_path.is_file());
        scroll_timeline_to_top(&mut harness);
        assert!(
            has_label_contains(&harness, "shot.png"),
            "timeline shows the image caption"
        );

        // Clicking the borderless composer context meter toggles the Inspector Context tab directly.
        click_button_contains(&mut harness, "Context ");
        harness.step();
        assert_eq!(
            harness.state().inspector_pref,
            Some(true),
            "clicking composer context meter should open Inspector on Context tab"
        );
        assert_eq!(harness.state().inspector.tab, InspectorTab::Context);
        harness.step();
        click_button(&mut harness, "Run full compaction");
        pump_until(&mut harness, Duration::from_secs(10), |app| {
            app.full_compaction.get(&session_id).is_some_and(|track| {
                matches!(
                    track.state,
                    FullCompactionState::Finished(FullCompactionOutcome::Completed)
                )
            })
        });
        let events = env.log_events(session_id);
        assert!(events.iter().any(|envelope| matches!(
            &envelope.event,
            SessionEvent::CompactionEnd {
                status: CompactionStatus::Ok,
                ..
            }
        )));
        assert!(events.iter().any(|envelope| matches!(
            &envelope.event,
            SessionEvent::CompactionSummary { text, .. } if text == "SUMMARY_MARKER"
        )));
        let view = harness.state().view.active_session().unwrap();
        assert!(view.timeline().iter().any(|item| matches!(
            item,
            UiTimelineItem::Compaction(card)
                if card.summaries.iter().any(|summary| summary.text == "SUMMARY_MARKER")
        )));

        let composer = harness.state_mut().composers.get_mut(&session_id).unwrap();
        composer.set_draft("Stream slowly");
        harness.step();
        click_button(&mut harness, "Send");
        pump_until(&mut harness, Duration::from_secs(10), |_| {
            env.server.captured_requests().len() >= 4
        });
        std::thread::sleep(Duration::from_millis(350));
        harness.step();
        assert!(
            harness.query_by_label("Stop").is_some(),
            "composer shows Stop while a turn is active"
        );
        harness.key_press(egui::Key::Escape);
        harness.step();
        pump_until(&mut harness, Duration::from_secs(10), |app| {
            app.view
                .active_session()
                .is_some_and(|view| view.status == SessionUiStatus::Idle)
        });
        let events = env.log_events(session_id);
        assert!(events.iter().any(|envelope| matches!(
            &envelope.event,
            SessionEvent::TurnEnd {
                reason: TurnEndReason::Cancelled,
                ..
            }
        )));
        assert!(!events.iter().any(|envelope| matches!(
            &envelope.event,
            SessionEvent::AssistantMessage { content, .. }
                if serde_json::to_string(content)
                    .is_ok_and(|text| text.contains("Partial"))
        )));

        let requests_before_reopen = env.server.captured_requests().len();
        harness.state_mut().shutdown();
        drop(harness);
        let mut reopened = env.harness(true);
        reopened.step();
        reopened.step();
        assert_eq!(
            env.server.captured_requests().len(),
            requests_before_reopen,
            "reopen must not perform network calls"
        );
        let app = reopened.state();
        assert_eq!(app.view.active_session_id, Some(session_id));
        assert!(app.view.session_load_error.is_none());
        let view = app.view.active_session().unwrap();
        assert!(timeline_has_text(view, "Done."));
        assert!(view.timeline().iter().any(|item| matches!(
            item,
            UiTimelineItem::Compaction(card)
                if card.summaries.iter().any(|summary| summary.text == "SUMMARY_MARKER")
        )));
        assert_eq!(view.raw_events().len(), events.len());
        assert_eq!(view.status, SessionUiStatus::Idle);
        scroll_timeline_to_top(&mut reopened);
        assert!(has_label_contains(&reopened, "shot.png"));
        reopened.state_mut().shutdown();
    }

    #[test]
    fn idle_settings_change_applies_to_next_turn_first_request() {
        let env = TestEnv::new();
        env.server.push(
            "/v1/responses",
            MockResponse::sse(&final_text_sse("resp_idle_one", "first reply", 100)),
        );
        env.server.push(
            "/v1/responses",
            MockResponse::sse(&final_text_sse("resp_idle_two", "second reply", 120)),
        );
        let mut harness = env.harness(true);
        harness.step();
        harness.step();
        let session_id = harness.state().view.active_session_id.unwrap();
        let ctx = harness.ctx.clone();
        harness.state_mut().dispatch_send(
            SendRequest {
                text: "first message".to_owned(),
                images: Vec::new(),
            },
            &ctx,
        );
        pump_until(&mut harness, Duration::from_secs(10), |app| {
            app.view
                .session(session_id)
                .is_some_and(|view| !view.is_active())
                && env.server.captured_requests().len() == 1
        });
        let outcome = harness
            .state_mut()
            .settings
            .set_text_field(&["agent", "system_prompt"], "APP_IDLE_SETTINGS_MARKER");
        assert_eq!(outcome, CommitOutcome::Applied);
        harness.step();
        harness.step();
        let ctx = harness.ctx.clone();
        harness.state_mut().dispatch_send(
            SendRequest {
                text: "second message".to_owned(),
                images: Vec::new(),
            },
            &ctx,
        );
        pump_until(&mut harness, Duration::from_secs(10), |app| {
            app.view
                .session(session_id)
                .is_some_and(|view| !view.is_active())
                && env.server.captured_requests().len() == 2
        });
        let requests = env.server.captured_requests();
        assert_eq!(requests.len(), 2);
        assert!(
            !String::from_utf8_lossy(&requests[0].body).contains("APP_IDLE_SETTINGS_MARKER"),
            "first request must use the original system prompt"
        );
        assert!(
            String::from_utf8_lossy(&requests[1].body).contains("APP_IDLE_SETTINGS_MARKER"),
            "second request must use the idle settings change"
        );
        harness.state_mut().shutdown();
    }

    #[test]
    fn keyboard_shortcuts_settings_open_logs_and_model_refresh_stop() {
        let env = TestEnv::new();
        env.server.push(
            "/v1/models",
            MockResponse::json(
                200,
                json!({"data": [{"id": "mock-model"}, {"id": "extra-model"}]}),
            ),
        );
        let mut delayed = MockResponse::json(200, json!({"data": []}));
        delayed.chunk_delay = Duration::from_millis(600);
        env.server.push("/v1/models", delayed);

        let mut harness = env.harness(true);
        harness.step();
        harness.step();
        assert!(env.server.captured_requests().is_empty());
        assert_eq!(harness.state().view.sessions.len(), 1);
        let first_session = harness.state().view.active_session_id.unwrap();

        assert!(
            harness.query_by_label("Harutal").is_some(),
            "docked sidebar shows Harutal brand at desktop width"
        );
        harness.set_pixels_per_point(2.0);
        harness.step();
        assert_eq!(harness.output().pixels_per_point, 2.0);
        // At 2x scale on a 1280px framebuffer (640 logical px < 880 px), sidebar collapses behind ☰.
        click_button(&mut harness, "☰");
        harness.step();
        assert!(
            harness.query_by_label("Harutal").is_some(),
            "overlay sidebar drawer shows Harutal brand at narrow HiDPI width"
        );
        harness.key_press(egui::Key::Escape);
        harness.step();
        for _ in 0..4 {
            harness.step();
        }
        let repaint_delay = harness
            .output()
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map_or(Duration::ZERO, |output| output.repaint_delay);
        assert!(
            repaint_delay >= Duration::from_millis(100),
            "idle frames must not request continuous repaint, got {repaint_delay:?}"
        );

        harness.key_press_modifiers(Modifiers::COMMAND, egui::Key::N);
        harness.step();
        assert_eq!(harness.state().view.sessions.len(), 2);
        let second_session = harness.state().view.active_session_id.unwrap();
        assert_ne!(first_session, second_session);

        harness.key_press_modifiers(Modifiers::COMMAND, egui::Key::K);
        harness.step();
        harness.step();
        harness.event(egui::Event::Text("hello".to_owned()));
        harness.step();
        assert_eq!(harness.state().composers[&second_session].draft(), "hello");

        harness.key_press_modifiers(Modifiers::COMMAND, egui::Key::Comma);
        harness.step();
        assert!(harness.state().settings_open);
        assert!(has_label_contains(&harness, "Settings"));
        harness.key_press_modifiers(Modifiers::COMMAND, egui::Key::Comma);
        harness.step();
        assert!(!harness.state().settings_open);

        harness.key_press_modifiers(Modifiers::COMMAND, egui::Key::Comma);
        harness.step();
        click_button(&mut harness, "Data & About");
        harness.step();
        click_button(&mut harness, "Open logs");
        harness.step();
        assert!(
            env.opened_logs
                .lock()
                .unwrap()
                .iter()
                .any(|path| *path == env.xdg.logs_dir())
        );

        click_button(&mut harness, "Provider & model");
        harness.step();
        click_button(&mut harness, "Refresh models");
        pump_until(&mut harness, Duration::from_secs(10), |app| {
            matches!(
                app.settings.model_refresh_status(),
                ModelRefreshStatus::Succeeded { count: 2, .. }
            )
        });
        assert!(
            env.server
                .captured_requests()
                .iter()
                .any(|request| { request.path == "/v1/models" })
        );
        harness.step();
        harness.step();
        assert!(
            harness.state().settings.model_picker_open(),
            "Refresh models opens the searchable model picker"
        );
        assert!(harness.query_by_label("Add models").is_some());
        assert!(harness.query_by_label("Search").is_some());
        // mock-model is already configured; extra-model is selectable.
        assert!(harness.query_by_label("Added").is_some());
        harness.get_by_label("extra-model").click_accesskit();
        harness.step();
        harness.step();
        click_button(&mut harness, "Add selected (1)");
        harness.step();
        assert!(!harness.state().settings.model_picker_open());
        let saved = ConfigStore::from_roots(&env.xdg).load().unwrap();
        let provider = &saved.config().providers[&ProviderId::try_new("mock".to_owned()).unwrap()];
        assert!(
            provider
                .models
                .contains_key(&ModelId::try_new("extra-model".to_owned()).unwrap()),
            "picked model is added to config.toml"
        );

        click_button(&mut harness, "Refresh models");
        pump_until(&mut harness, Duration::from_secs(10), |app| {
            matches!(
                app.settings.model_refresh_status(),
                ModelRefreshStatus::Running { .. }
            )
        });
        harness.key_press(egui::Key::Escape);
        harness.step();
        assert!(matches!(
            harness.state().settings.model_refresh_status(),
            ModelRefreshStatus::Cancelled { .. }
        ));
        assert!(
            !harness.state().settings.model_picker_open(),
            "Escape closes the picker and cancels the running refresh"
        );
        harness.state_mut().shutdown();
    }

    #[test]
    fn reload_applies_only_appended_events_and_falls_back_on_a_rewritten_log() {
        let env = TestEnv::new();
        let session_id = SessionId::from_u128(uuid::Uuid::now_v7().as_u128());
        let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &session_id);
        dir.ensure_layout().unwrap();
        let log = JsonlLog::for_session(&dir);
        log.create(&SessionHeader::new(
            session_id,
            jiff::Timestamp::now(),
            env.workspace.clone(),
            "0.0.0",
        ))
        .unwrap();
        let turn_id = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1, 0));
        let message = |seq: u64, text: &str| {
            EventEnvelope::new(
                Seq(seq),
                jiff::Timestamp::now(),
                SessionEvent::UserMessage {
                    turn_id,
                    content: vec![UserContentPart::Text {
                        text: text.to_owned(),
                    }],
                },
            )
        };
        log.append_batch(&[message(0, "FIRST_MARKER")]).unwrap();

        let has_user_text = |view: &SessionViewModel, needle: &str| {
            view.timeline().iter().any(|item| match item {
                UiTimelineItem::UserMessage { content, .. } => {
                    content.iter().any(|part| match part {
                        UserContentPart::Text { text } => text.contains(needle),
                        UserContentPart::Image(_) => false,
                    })
                }
                _ => false,
            })
        };
        let mut harness = env.harness(true);
        harness.step();
        harness.step();
        let view = harness.state().view.active_session().unwrap();
        assert!(has_user_text(view, "FIRST_MARKER"));
        let cursor = harness
            .state()
            .session_cursors
            .get(&session_id)
            .copied()
            .expect("opening a session records a log cursor");
        assert_eq!(
            cursor.valid_bytes(),
            fs::metadata(log.path()).unwrap().len()
        );
        assert_eq!(cursor.next_seq(), Seq(1));

        log.append_batch(&[message(1, "SECOND_MARKER")]).unwrap();
        harness.state_mut().reload_session(session_id);
        let view = harness.state().view.active_session().unwrap();
        assert!(has_user_text(view, "SECOND_MARKER"));
        assert!(has_user_text(view, "FIRST_MARKER"));
        let advanced = harness
            .state()
            .session_cursors
            .get(&session_id)
            .copied()
            .unwrap();
        assert_eq!(advanced.next_seq(), Seq(2));
        assert_eq!(
            advanced.valid_bytes(),
            fs::metadata(log.path()).unwrap().len()
        );

        // A log that no longer matches the cursor falls back to a full read instead of failing.
        let valid = fs::read(log.path()).unwrap();
        let mut damaged = valid.clone();
        damaged.extend_from_slice(b"{\"partial\":12");
        fs::write(log.path(), &damaged).unwrap();
        harness.state_mut().reload_session(session_id);
        assert!(harness.state().view.session_load_error.is_some());
        assert!(
            !harness.state().session_cursors.contains_key(&session_id),
            "an unreadable tail drops the cursor"
        );
        fs::write(log.path(), &valid).unwrap();
        harness.state_mut().reload_session(session_id);
        assert!(harness.state().view.session_load_error.is_none());
        let view = harness.state().view.active_session().unwrap();
        assert!(has_user_text(view, "SECOND_MARKER"));
        harness.state_mut().shutdown();
    }

    #[test]
    fn damaged_session_shows_load_error_and_opens_logs() {
        let env = TestEnv::new();
        let session_id = SessionId::from_u128(uuid::Uuid::now_v7().as_u128());
        let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &session_id);
        dir.ensure_layout().unwrap();
        let log = JsonlLog::for_session(&dir);
        log.create(&SessionHeader::new(
            session_id,
            jiff::Timestamp::now(),
            env.workspace.clone(),
            "0.0.0",
        ))
        .unwrap();
        let original = fs::read(log.path()).unwrap();
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(log.path())
            .unwrap();
        file.write_all(b"{not-json\n").unwrap();
        drop(file);
        let damaged = fs::read(log.path()).unwrap();

        let mut harness = env.harness(true);
        harness.step();
        harness.step();
        assert_eq!(harness.state().view.active_session_id, Some(session_id));
        assert!(harness.state().view.session_load_error.is_some());
        assert!(
            harness
                .query_by_label("Session could not be loaded")
                .is_some()
        );
        click_button(&mut harness, "Open logs");
        harness.step();
        assert!(
            env.opened_logs
                .lock()
                .unwrap()
                .iter()
                .any(|path| *path == env.xdg.logs_dir())
        );
        assert_eq!(fs::read(log.path()).unwrap(), damaged);
        assert_ne!(original, damaged);
        harness.state_mut().shutdown();
    }

    #[test]
    fn repairable_truncated_log_repair_preserves_tail_and_reloads_session() {
        let env = TestEnv::new();
        let tail: &[u8] = b"{\"partial\":12";
        let (session_id, path, valid_prefix) = write_truncated_session_log(&env, tail);
        let artifact = path.with_file_name("events.jsonl.truncated");
        let mut harness = env.harness(true);
        harness.step();
        harness.step();
        assert_eq!(harness.state().view.active_session_id, Some(session_id));
        let load_error = harness.state().view.session_load_error.as_ref().unwrap();
        assert!(load_error.repairable);
        assert!(harness.query_by_label("Repair truncated log").is_some());
        click_button(&mut harness, "Repair truncated log");
        harness.step();
        assert_eq!(fs::read(&path).unwrap(), valid_prefix);
        assert_eq!(fs::read(&artifact).unwrap(), tail);
        assert!(harness.state().view.session_load_error.is_none());
        assert!(harness.state().view.session(session_id).is_some());
        assert!(
            harness
                .state()
                .view
                .sessions
                .iter()
                .any(|item| item.session_id == session_id)
        );
        let success = harness
            .state()
            .view
            .notices
            .iter()
            .find(|notice| notice.level == NoticeLevel::Success)
            .unwrap();
        assert!(
            success.message.contains("events.jsonl.truncated"),
            "{}",
            success.message
        );
        harness.state_mut().shutdown();
    }

    #[test]
    fn repair_failure_keeps_log_and_existing_artifact_untouched() {
        let env = TestEnv::new();
        let tail: &[u8] = b"{torn trailing line\n";
        let (session_id, path, _valid_prefix) = write_truncated_session_log(&env, tail);
        let artifact = path.with_file_name("events.jsonl.truncated");
        let existing: &[u8] = b"older preserved bytes";
        fs::write(&artifact, existing).unwrap();
        let damaged = fs::read(&path).unwrap();
        let mut harness = env.harness(true);
        harness.step();
        harness.step();
        assert_eq!(harness.state().view.active_session_id, Some(session_id));
        assert!(
            harness
                .state()
                .view
                .session_load_error
                .as_ref()
                .is_some_and(|error| error.repairable)
        );
        click_button(&mut harness, "Repair truncated log");
        harness.step();
        assert_eq!(fs::read(&path).unwrap(), damaged);
        assert_eq!(fs::read(&artifact).unwrap(), existing);
        assert!(
            harness
                .state()
                .view
                .session_load_error
                .as_ref()
                .is_some_and(|error| error.repairable)
        );
        assert!(harness.state().view.session(session_id).is_none());
        assert!(harness.state().view.notices.iter().any(|notice| {
            notice.level == NoticeLevel::Error && notice.message.contains("Could not repair")
        }));
        harness.state_mut().shutdown();
    }

    #[test]
    fn repair_refuses_while_another_writer_holds_the_session_lock() {
        let env = TestEnv::new();
        let tail: &[u8] = b"{torn trailing line\n";
        let (session_id, path, _valid_prefix) = write_truncated_session_log(&env, tail);
        let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &session_id);
        let _held = SessionLock::acquire_writer(&dir).unwrap();
        let damaged = fs::read(&path).unwrap();
        let mut harness = env.harness(true);
        harness.step();
        harness.step();
        assert_eq!(harness.state().view.active_session_id, Some(session_id));
        assert!(
            harness
                .state()
                .view
                .session_load_error
                .as_ref()
                .is_some_and(|error| error.repairable)
        );
        click_button(&mut harness, "Repair truncated log");
        harness.step();
        assert_eq!(fs::read(&path).unwrap(), damaged);
        assert!(
            harness
                .state()
                .view
                .session_load_error
                .as_ref()
                .is_some_and(|error| error.repairable)
        );
        assert!(harness.state().view.notices.iter().any(|notice| {
            notice.level == NoticeLevel::Error
                && notice.message.contains("Could not lock the session")
        }));
        harness.state_mut().shutdown();
    }

    #[test]
    fn mid_log_corruption_is_not_repairable_and_offers_no_repair_button() {
        let env = TestEnv::new();
        let session_id = SessionId::from_u128(uuid::Uuid::now_v7().as_u128());
        let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &session_id);
        dir.ensure_layout().unwrap();
        let log = JsonlLog::for_session(&dir);
        log.create(&SessionHeader::new(
            session_id,
            jiff::Timestamp::now(),
            env.workspace.clone(),
            "0.0.0",
        ))
        .unwrap();
        let turn_id = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1, 0));
        log.append_batch(&[
            EventEnvelope::new(
                Seq(0),
                jiff::Timestamp::now(),
                SessionEvent::TurnStart { turn_id },
            ),
            EventEnvelope::new(
                Seq(1),
                jiff::Timestamp::now(),
                SessionEvent::TurnEnd {
                    turn_id,
                    reason: TurnEndReason::Complete,
                },
            ),
        ])
        .unwrap();
        let valid = String::from_utf8(fs::read(log.path()).unwrap()).unwrap();
        let lines: Vec<&str> = valid.lines().collect();
        assert_eq!(lines.len(), 3);
        let corrupted = format!("{}\n{}\n{{not json}}\n{}\n", lines[0], lines[1], lines[2]);
        fs::write(log.path(), corrupted.as_bytes()).unwrap();
        let damaged = fs::read(log.path()).unwrap();
        let mut harness = env.harness(true);
        harness.step();
        harness.step();
        assert_eq!(harness.state().view.active_session_id, Some(session_id));
        let load_error = harness.state().view.session_load_error.as_ref().unwrap();
        assert!(!load_error.repairable);
        assert!(harness.query_by_label("Repair truncated log").is_none());
        assert!(harness.query_by_label("Open logs").is_some());
        assert_eq!(fs::read(log.path()).unwrap(), damaged);
        harness.state_mut().shutdown();
    }

    #[test]
    fn approval_card_keyboard_enter_allows_and_escape_denies() {
        let env = TestEnv::new();
        env.server.push(
            "/v1/responses",
            MockResponse::sse(&tool_call_sse(
                "resp_a1",
                "call_a1",
                "fc_a1",
                "proc = await tools.shell.exec(command=\"echo allowed\")\nreturn proc[\"stdout\"]",
                100,
            )),
        );
        env.server.push(
            "/v1/responses",
            MockResponse::sse(&final_text_sse("resp_a2", "Allowed done.", 110)),
        );
        env.server.push(
            "/v1/responses",
            MockResponse::sse(&tool_call_sse(
                "resp_b1",
                "call_b1",
                "fc_b1",
                "proc = await tools.shell.exec(command=\"echo denied\")\nreturn proc[\"stdout\"]",
                120,
            )),
        );
        env.server.push(
            "/v1/responses",
            MockResponse::sse(&final_text_sse("resp_b2", "Denied done.", 130)),
        );
        let mut harness = env.harness(true);
        harness.step();
        harness.step();
        let session_id = harness.state().view.active_session_id.unwrap();

        let composer = harness.state_mut().composers.get_mut(&session_id).unwrap();
        composer.set_draft("Run the allowed shell command");
        harness.step();
        click_button(&mut harness, "Send");
        pump_until(&mut harness, Duration::from_secs(10), |app| {
            app.active_approval_data().is_some()
        });
        harness.step();
        assert!(harness.state().approval_state.has_focus(&harness.ctx));
        harness.key_press(egui::Key::Enter);
        harness.step();
        pump_until(&mut harness, Duration::from_secs(10), |app| {
            let Some(view) = app.view.active_session() else {
                return false;
            };
            view.status == SessionUiStatus::Idle && timeline_has_text(view, "Allowed done.")
        });
        let events = env.log_events(session_id);
        assert!(events.iter().any(|envelope| matches!(
            &envelope.event,
            SessionEvent::ApprovalDecided {
                decision: ApprovalDecision::Once,
                ..
            }
        )));

        let composer = harness.state_mut().composers.get_mut(&session_id).unwrap();
        composer.set_draft("Run the denied shell command");
        harness.step();
        click_button(&mut harness, "Send");
        pump_until(&mut harness, Duration::from_secs(10), |app| {
            app.active_approval_data().is_some()
        });
        harness.step();
        assert!(harness.state().approval_state.has_focus(&harness.ctx));
        harness.key_press(egui::Key::Escape);
        harness.step();
        pump_until(&mut harness, Duration::from_secs(10), |app| {
            let Some(view) = app.view.active_session() else {
                return false;
            };
            view.status == SessionUiStatus::Idle && timeline_has_text(view, "Denied done.")
        });
        let events = env.log_events(session_id);
        assert!(events.iter().any(|envelope| matches!(
            &envelope.event,
            SessionEvent::ApprovalDecided {
                decision: ApprovalDecision::Deny,
                ..
            }
        )));
        harness.state_mut().shutdown();
    }

    #[test]
    fn idle_full_compaction_reports_typed_noop_once() {
        let env = TestEnv::new();
        let workspace = env.workspace.clone();
        let mut harness = env.harness(false);
        harness.step();
        harness.state_mut().open_workspace(workspace);
        harness.step();
        let session_id = harness.state().view.active_session_id.unwrap();
        let context = harness.state().ctx.clone();
        harness.state_mut().request_full_compaction(&context);
        pump_until(&mut harness, Duration::from_secs(10), |app| {
            app.full_compaction.get(&session_id).is_some_and(|track| {
                matches!(
                    track.state,
                    FullCompactionState::Finished(FullCompactionOutcome::Noop { .. })
                )
            })
        });
        let notices = &harness.state().view.active_session().unwrap().notices;
        assert_eq!(
            notices
                .iter()
                .filter(|notice| notice.message.contains("compaction has no effect"))
                .count(),
            1,
            "no-op is reported once without a duplicate generic error"
        );
    }

    #[test]
    fn sessions_run_concurrently_and_stop_only_settles_the_active_session() {
        let env = TestEnv::new();
        let mut slow_first = MockResponse::sse(&slow_stream_sse("resp_first", 400));
        slow_first.chunk_delay = Duration::from_millis(700);
        env.server.push("/v1/responses", slow_first);
        let mut slow_second = MockResponse::sse(&slow_stream_sse("resp_second", 400));
        slow_second.chunk_delay = Duration::from_millis(700);
        env.server.push("/v1/responses", slow_second);
        let mut harness = env.harness(true);
        harness.step();
        let first = harness.state().view.active_session_id.unwrap();
        let composer = harness.state_mut().composers.get_mut(&first).unwrap();
        composer.set_draft("start background work");
        harness.step();
        click_button(&mut harness, "Send");
        pump_until(&mut harness, Duration::from_secs(5), |app| {
            app.view.session(first).is_some_and(|view| view.is_active())
        });

        harness.state_mut().new_session();
        harness.step();
        harness.step();
        let second = harness.state().view.active_session_id.unwrap();
        assert_ne!(first, second);
        assert_eq!(
            harness.state().composer_environment(second).work,
            WorkState::Idle,
            "an idle session keeps its Send composer while another session runs"
        );
        assert!(
            harness.query_by_label("Stop").is_none(),
            "the idle session shows Send, not Stop, while another session runs"
        );
        assert!(
            harness.query_by_label("Send").is_some(),
            "the idle session offers Send while another session runs"
        );

        // The second session runs concurrently with the first one.
        let composer = harness.state_mut().composers.get_mut(&second).unwrap();
        composer.set_draft("second session work");
        harness.step();
        click_button(&mut harness, "Send");
        pump_until(&mut harness, Duration::from_secs(5), |app| {
            app.view
                .session(second)
                .is_some_and(|view| view.is_active())
        });
        assert!(
            harness
                .state()
                .view
                .session(first)
                .is_some_and(|view| view.is_active()),
            "both sessions run at the same time"
        );

        // Stop in the second session settles only that session.
        let context = harness.state().ctx.clone();
        harness.state_mut().request_stop(&context);
        pump_until(&mut harness, Duration::from_secs(5), |app| {
            app.view
                .session(second)
                .is_some_and(|view| view.status == SessionUiStatus::Idle)
        });
        assert!(
            harness
                .state()
                .view
                .session(first)
                .is_some_and(|view| view.is_active()),
            "stopping the second session leaves the first session running"
        );

        // Switching back and stopping the first session settles it too.
        harness.state_mut().select_session(first);
        harness.step();
        harness.state_mut().request_stop(&context);
        pump_until(&mut harness, Duration::from_secs(5), |app| {
            app.view
                .session(first)
                .is_some_and(|view| view.status == SessionUiStatus::Idle)
        });
    }

    #[test]
    fn blueprint_layout_geometry_keeps_composer_inside_central_pane_and_docks_inspector() {
        let env = TestEnv::new();
        let mut harness = env.harness(true);
        harness.set_size(egui::Vec2::new(1440.0, 900.0));
        harness.step();
        harness.step();

        let brand_rect = harness.get_by_label("Harutal").rect();
        let settings_rect = harness.get_by_label("Settings").rect();
        let attach_rect = harness.get_by_label("Attach images").rect();
        let send_rect = harness.get_by_label("Send").rect();
        let inspector_log_rect = harness.get_by_label("Log").rect();

        assert!(
            brand_rect.top() < 42.0 && settings_rect.bottom() > 820.0,
            "sidebar spans full window height: brand={brand_rect:?}, settings={settings_rect:?}"
        );
        assert!(
            attach_rect.left() > settings_rect.right(),
            "composer must stay inside CentralPanel to the right of sidebar: attach={attach_rect:?}, sidebar_settings={settings_rect:?}"
        );
        assert!(
            send_rect.right() < inspector_log_rect.left(),
            "composer must stay to the left of docked Inspector: send={send_rect:?}, inspector_log={inspector_log_rect:?}"
        );

        // Inspector Context tab owns AGENTS.md instructions readout (not the top bar).
        click_button(&mut harness, "Context");
        harness.step();
        assert!(
            harness.query_by_label("Instructions").is_some(),
            "Inspector Context tab shows Instructions row"
        );
        harness.state_mut().shutdown();
    }

    #[test]
    fn blueprint_responsive_breakpoints_work_down_to_480px_portrait_floor() {
        let env = TestEnv::new();
        let mut harness = env.harness(true);

        // 1280x800: sidebar docked, Inspector auto-collapsed (< 1320px).
        harness.set_size(egui::Vec2::new(1280.0, 800.0));
        harness.step();
        harness.step();
        assert!(
            harness.query_by_label("Harutal").is_some(),
            "sidebar stays docked at 1280px"
        );
        assert!(
            harness.query_by_label("Log").is_none(),
            "Inspector auto-collapses below 1320px"
        );
        click_button(&mut harness, "Inspector");
        harness.step();
        assert!(
            harness.query_by_label("Log").is_some(),
            "clicking Inspector opens overlay drawer at 1280px"
        );
        harness.key_press(egui::Key::Escape);
        harness.step();
        assert!(
            harness.query_by_label("Log").is_none(),
            "Escape closes overlay Inspector drawer"
        );

        // 768x900 and 480x800 (portrait side-monitor minimum floor): sidebar collapses behind ☰.
        for width in [768.0_f32, 480.0_f32] {
            harness.set_size(egui::Vec2::new(width, 800.0));
            harness.step();
            harness.step();
            assert!(
                harness.query_by_label("Harutal").is_none(),
                "sidebar collapses behind drawer toggle at {width}px"
            );
            assert!(
                harness.query_by_label("Send").is_some(),
                "composer remains usable at {width}px"
            );
            click_button(&mut harness, "☰");
            harness.step();
            assert!(
                harness.query_by_label("Harutal").is_some(),
                "drawer toggle reveals sidebar at {width}px"
            );
            harness.key_press(egui::Key::Escape);
            harness.step();
        }
        harness.state_mut().shutdown();
    }

    #[test]
    fn blueprint_inspector_hides_on_no_workspace_and_settings_views() {
        let env = TestEnv::new();
        let mut harness = env.harness(false);
        harness.set_size(egui::Vec2::new(1440.0, 900.0));
        harness.step();
        harness.step();

        assert!(
            harness.query_by_label("Open a workspace").is_some(),
            "no-workspace view renders clean centered heading"
        );
        assert!(
            harness.query_by_label("Log").is_none(),
            "Inspector must be hidden on no-workspace view"
        );

        // Open Settings: Inspector stays hidden and Desktop appearance section is visible.
        harness.key_press_modifiers(Modifiers::COMMAND, egui::Key::Comma);
        harness.step();
        assert!(
            harness.query_by_label("Log").is_none(),
            "Inspector must be hidden on Settings view"
        );
        click_button(&mut harness, "Data & About");
        harness.step();
        assert!(
            harness
                .query_by_label("Desktop appearance (OS / Qt)")
                .is_some(),
            "Data & About exposes native OS/Qt theme section"
        );
        assert!(
            harness.query_by_label("Reload OS theme").is_some(),
            "Data & About exposes Reload OS theme action"
        );
        harness.state_mut().shutdown();
    }

    fn write_turn_session(env: &TestEnv, seconds: i64) -> SessionId {
        let session_id = SessionId::from_u128(uuid::Uuid::now_v7().as_u128());
        let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &session_id);
        dir.ensure_layout().unwrap();
        let log = JsonlLog::for_session(&dir);
        let ts = jiff::Timestamp::from_second(1_800_000_000 + seconds).unwrap();
        log.create(&SessionHeader::new(
            session_id,
            ts,
            env.workspace.clone(),
            "0.0.0",
        ))
        .unwrap();
        let turn_id = TurnId::new_v7(uuid::Timestamp::from_unix(
            uuid::NoContext,
            (seconds + 1).max(1) as u64,
            0,
        ));
        log.append_batch(&[EventEnvelope::new(
            Seq(0),
            ts,
            SessionEvent::TurnStart { turn_id },
        )])
        .unwrap();
        session_id
    }

    #[test]
    fn deleting_sessions_removes_directories_and_moves_selection() {
        let env = TestEnv::new();
        let older = write_turn_session(&env, 10);
        let newer = write_turn_session(&env, 20);
        let mut harness = env.harness(true);
        harness.run();
        harness.state_mut().refresh_session_list();
        harness.state_mut().select_session(newer);
        harness.step();
        assert_eq!(harness.state().view.sessions.len(), 2);

        let newer_dir = SessionDir::for_session(&env.xdg.sessions_dir(), &newer);
        assert!(newer_dir.root().is_dir());
        harness
            .state_mut()
            .handle_sidebar_action(&SidebarAction::DeleteSession(newer));
        assert!(!newer_dir.root().exists());
        assert!(
            harness
                .state()
                .view
                .sessions
                .iter()
                .all(|item| item.session_id != newer)
        );
        assert_eq!(harness.state().view.active_session_id, Some(older));

        let older_dir = SessionDir::for_session(&env.xdg.sessions_dir(), &older);
        harness
            .state_mut()
            .handle_sidebar_action(&SidebarAction::DeleteSession(older));
        assert!(!older_dir.root().exists());
        assert!(
            harness
                .state()
                .view
                .sessions
                .iter()
                .all(|item| item.session_id != older)
        );
        assert_eq!(
            harness.state().view.sessions.len(),
            1,
            "deleting the last session leaves a fresh empty session"
        );
        assert!(harness.state().view.active_session_id.is_some());
        harness.state_mut().shutdown();
    }

    #[test]
    fn deleting_a_locked_session_keeps_it_and_reports_an_error() {
        let env = TestEnv::new();
        let id = write_turn_session(&env, 5);
        let mut harness = env.harness(true);
        harness.run();
        harness.state_mut().refresh_session_list();
        harness.state_mut().select_session(id);
        harness.step();
        let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &id);
        let _held = SessionLock::acquire_writer(&dir).unwrap();
        harness
            .state_mut()
            .handle_sidebar_action(&SidebarAction::DeleteSession(id));
        assert!(dir.root().is_dir());
        assert!(
            harness
                .state()
                .view
                .sessions
                .iter()
                .any(|item| item.session_id == id)
        );
        let session = harness
            .state()
            .view
            .session(id)
            .expect("session stays loaded");
        assert!(
            session
                .notices
                .iter()
                .any(|notice| notice.message.contains("Could not delete the session")),
            "{:?}",
            session.notices
        );
        harness.state_mut().shutdown();
    }

    #[test]
    fn renaming_a_session_appends_event_updates_title_and_survives_refresh() {
        let env = TestEnv::new();
        let id = write_turn_session(&env, 7);
        let mut harness = env.harness(true);
        harness.run();
        harness.state_mut().refresh_session_list();
        harness.state_mut().select_session(id);
        harness.step();
        harness
            .state_mut()
            .handle_sidebar_action(&SidebarAction::RenameSession(
                id,
                "Release checklist".to_owned(),
            ));
        let item = harness
            .state()
            .view
            .sessions
            .iter()
            .find(|item| item.session_id == id)
            .expect("renamed session stays listed");
        assert_eq!(item.title.as_deref(), Some("Release checklist"));
        assert!(
            env.log_events(id).iter().any(|envelope| matches!(
                &envelope.event,
                SessionEvent::SessionRenamed { title } if title == "Release checklist"
            )),
            "rename is appended to the session log"
        );
        let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &id);
        let summary = read_session_summary(&JsonlLog::for_session(&dir)).unwrap();
        assert_eq!(summary.title.as_deref(), Some("Release checklist"));

        harness
            .state_mut()
            .handle_sidebar_action(&SidebarAction::RenameSession(id, String::new()));
        let item = harness
            .state()
            .view
            .sessions
            .iter()
            .find(|item| item.session_id == id)
            .expect("session stays listed after clearing title");
        assert_eq!(item.title, None);
        let summary = read_session_summary(&JsonlLog::for_session(&dir)).unwrap();
        assert_eq!(summary.title, None);
        harness.state_mut().shutdown();
    }

    #[test]
    fn renaming_an_in_memory_session_persists_header_and_rename_event() {
        let env = TestEnv::new();
        let mut harness = env.harness(true);
        harness.run();
        let id = harness
            .state()
            .view
            .active_session_id
            .expect("fresh workspace opens an in-memory session");
        let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &id);
        assert!(!dir.root().exists());
        harness
            .state_mut()
            .handle_sidebar_action(&SidebarAction::RenameSession(id, "Fresh name".to_owned()));
        assert!(dir.events_path().is_file());
        assert!(env.log_events(id).iter().any(|envelope| matches!(
            &envelope.event,
            SessionEvent::SessionRenamed { title } if title == "Fresh name"
        )));
        let summary = read_session_summary(&JsonlLog::for_session(&dir)).unwrap();
        assert_eq!(summary.title.as_deref(), Some("Fresh name"));
        let item = harness
            .state()
            .view
            .sessions
            .iter()
            .find(|item| item.session_id == id)
            .expect("renamed in-memory session becomes a listed session");
        assert_eq!(item.title.as_deref(), Some("Fresh name"));
        harness.state_mut().shutdown();
    }

    #[test]
    fn renaming_an_open_bridge_session_appends_through_the_actor() {
        let env = TestEnv::new();
        let id = write_turn_session(&env, 8);
        let mut harness = env.harness(true);
        harness.run();
        harness.state_mut().refresh_session_list();
        harness.state_mut().select_session(id);
        harness.state_mut().ensure_bridge(id).unwrap();
        harness
            .state_mut()
            .handle_sidebar_action(&SidebarAction::RenameSession(id, "Actor title".to_owned()));
        pump_until(&mut harness, Duration::from_secs(5), |app| {
            app.view
                .sessions
                .iter()
                .find(|item| item.session_id == id)
                .and_then(|item| item.title.as_deref())
                == Some("Actor title")
        });
        assert!(env.log_events(id).iter().any(|envelope| matches!(
            &envelope.event,
            SessionEvent::SessionRenamed { title } if title == "Actor title"
        )));
        let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &id);
        assert_eq!(dir.read_title().unwrap().as_deref(), Some("Actor title"));
        harness.state_mut().shutdown();
    }

    mod visual_parity {
        include!("visual_parity_tests.rs");
    }
}
