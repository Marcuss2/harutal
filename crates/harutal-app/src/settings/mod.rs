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
    SettingDefault, SettingSection, SettingSpec, SettingType, ShellPriority,
    default_model_display_name,
};
use harutal_config::store::{ConfigStore, LoadedConfig};
use harutal_config::xdg::XdgRoots;
use harutal_core::SecretString;
use harutal_core::compaction::{
    CONTEXT_WINDOW_BASELINE, CompactionThreshold, CompactionTier, CompactionWarning,
    DEFAULT_OUTPUT_LIMIT_TOKENS, DEFAULT_SAFETY_MARGIN_TOKENS, Ratio,
};
use harutal_core::ids::{ApiProtocol, BaseUrl, ModelId, ProviderId, ReasoningLevel};
use harutal_core::llm::{
    DiscoveredModel, ModelCapabilities, ModelDiscoveryRequest, Provenance, ProviderError,
    ProviderErrorKind, ReasoningCapability, ReasoningReplayRequirement,
};
use harutal_core::policy::PermissionMode;
use harutal_core::traits::CancelToken;
use harutal_llm::{ModelDiscovery, cached_resolved_response_states};
use harutal_store::jsonl::JsonlLog;
use toml_edit::{Array, DocumentMut, Item, Table, TableLike, Value};

use crate::context_meter::format_count;
use crate::inspector::{ContextBarData, paint_context_bar};
use crate::os_theme::{
    BREAKPOINT_STACK_SETTINGS, CORNER_RADIUS_PX, HarutalTheme, SETTINGS_MAX_WIDTH, centered_column,
};
use crate::paradox_tooltip::TooltipLockMode;

mod types;

pub use types::*;

/// Minimum time between per-frame response-state cache metadata checks.
const DETECTED_CACHE_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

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
            tab: SettingsTab::Providers,
            selected_provider: None,
            selected_model: None,
            mid_session: false,
            drafts: BTreeMap::new(),
            dirty_drafts: BTreeSet::new(),
            field_errors: BTreeMap::new(),
            pending: None,
            credential_input: SecretDraft::default(),
            credential_previews: BTreeMap::new(),
            credential_save_status: BTreeMap::new(),
            discovered: BTreeMap::new(),
            detected_response_states: BTreeMap::new(),
            detected_cache_modified: Some(std::time::SystemTime::UNIX_EPOCH),
            detected_cache_checked_at: None,
            refresh: RefreshState::Idle,
            next_refresh_generation: 0,
            pending_refresh_job: None,
            applied_configs: Vec::new(),
            actions: Vec::new(),
            about,
            dialog: None,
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
        self.close_model_picker();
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
        if tab != SettingsTab::Models {
            self.close_model_picker();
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
            self.close_model_picker();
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
            self.config().agent.model.clone()
        } else {
            None
        };
        self.model_ids(&provider_id)
            .into_iter()
            .map(|id| {
                let display_name = provider_config.models.get(&id).map_or_else(
                    || default_model_display_name(&id).to_owned(),
                    |model| model.effective_display_name(&id).to_owned(),
                );
                ModelSummary {
                    has_override: provider_config.models.contains_key(&id),
                    discovered: self.discovered_for(&provider_id, &id).is_some(),
                    is_agent_model: agent_model.as_ref() == Some(&id),
                    display_name,
                    id,
                }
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
        let discovered = config
            .agent
            .model
            .as_ref()
            .and_then(|model| self.discovered_for(&config.agent.provider, model));
        let requested_provenance = self.provenance_for(&["agent", "output_limit_tokens"]);
        let safety_provenance = self.provenance_for(&["compaction", "safety_margin_tokens"]);
        CompactionPreview::from_config_with_provenance(
            config,
            discovered,
            requested_provenance,
            safety_provenance,
        )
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
        self.credential_input.set(value);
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

    /// Returns the cached `autodetect` result for one provider model, if any.
    #[must_use]
    pub fn detected_response_state(&self, provider: &ProviderId, model: &ModelId) -> Option<&str> {
        self.detected_response_states
            .get(&(provider.clone(), model.clone()))
            .copied()
            .map(DetectedResponseState::as_str)
    }

    /// Reloads detected `response_state = "autodetect"` results from the rebuildable cache.
    ///
    /// The read is skipped while the cache file is unchanged, and the cache document is parsed a
    /// single time for every configured model instead of once per route.
    pub fn refresh_detected_response_states(&mut self) {
        self.refresh_detected_response_states_inner();
    }

    /// Reloads detected response states at most once per throttle interval.
    ///
    /// The frame loop calls this every frame; the metadata check and any JSON re-parse are
    /// skipped between intervals so an idle settings screen never touches the cache file per
    /// frame.
    pub fn refresh_detected_response_states_throttled(&mut self) {
        let now = std::time::Instant::now();
        if let Some(last) = self.detected_cache_checked_at
            && now.duration_since(last) < DETECTED_CACHE_CHECK_INTERVAL
        {
            return;
        }
        self.detected_cache_checked_at = Some(now);
        self.refresh_detected_response_states_inner();
    }

    fn refresh_detected_response_states_inner(&mut self) {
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
        let routes: Vec<(ProviderId, ModelId, BaseUrl, ApiProtocol)> = self
            .config()
            .providers
            .iter()
            .flat_map(|(id, provider)| {
                self.model_ids(id)
                    .into_iter()
                    .map(move |model| (id.clone(), model, provider.base_url.clone(), provider.api))
            })
            .collect();
        self.detected_response_states = cached_resolved_response_states(&path, &routes)
            .into_iter()
            .filter_map(|(key, raw)| {
                DetectedResponseState::from_cached(&raw).map(|state| (key, state))
            })
            .collect();
    }

    /// Returns the model whose detected Responses state the provider row describes.
    ///
    /// The editor's selected model wins for the selected provider; otherwise the agent's model
    /// is used when it belongs to that provider, and any configured model otherwise.
    fn effective_model_for(&self, provider_id: &ProviderId) -> Option<ModelId> {
        if self.selected_provider.as_ref() == Some(provider_id)
            && let Some(model) = self.selected_model.clone()
        {
            return Some(model);
        }
        let config = self.config();
        if config.agent.provider == *provider_id
            && let Some(model) = config.agent.model.clone()
        {
            return Some(model);
        }
        self.model_ids(provider_id).into_iter().next()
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
            let agent_model = if provider == config.agent.provider {
                config
                    .agent
                    .model
                    .as_ref()
                    .filter(|model| models.contains(model))
                    .cloned()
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
        if config.agent.provider == *provider_id
            && let Some(model) = &config.agent.model
        {
            ids.insert(model.clone());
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

    fn provenance_for(&self, segments: &[&str]) -> Provenance {
        self.loaded
            .as_ref()
            .map_or(Provenance::Default, |loaded| loaded.provenance(segments))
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
            let discovered_agent = proposed
                .agent
                .model
                .as_ref()
                .and_then(|model| self.discovered_for(&proposed.agent.provider, model));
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
            let discovered = proposed
                .agent
                .model
                .as_ref()
                .and_then(|model| self.discovered_for(&proposed.agent.provider, model))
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

    /// Switches the active agent provider and model as one atomic configuration write.
    ///
    /// The composer model picker changes both fields at once. Writing them as two separate
    /// settings edits leaves the old model paired with the new provider whenever the first edit
    /// needs mid-session confirmation, which resolves the active model to fallback capabilities
    /// (for example `image_input = false`) and never selects the requested model.
    pub fn set_agent_model(&mut self, provider: &str, model: &str) -> CommitOutcome {
        let path = "agent.model".to_owned();
        if let Some(reason) = self.writes_blocked_reason() {
            return CommitOutcome::Rejected(reason);
        }
        let provider_segments = ["agent", "provider"];
        let model_segments = ["agent", "model"];
        let Some(provider_spec) = spec_for_segments(&provider_segments) else {
            return self.reject_at("agent.provider", "unknown setting `agent.provider`");
        };
        let Some(model_spec) = spec_for_segments(&model_segments) else {
            return self.reject_at(&path, "unknown setting `agent.model`");
        };
        self.field_errors.remove("agent.provider");
        self.field_errors.remove(&path);
        let current = self.config().clone();
        let mut proposed = current.clone();
        let mut edits = Vec::new();
        let mut refresh = ProviderRefresh::None;
        if proposed.agent.provider.as_ref() != provider {
            let segments: Vec<String> = provider_segments
                .iter()
                .map(|segment| (*segment).to_owned())
                .collect();
            if let Err(message) = apply_input(
                &mut proposed,
                provider_spec,
                &segments,
                SettingInput::Text(provider.to_owned()),
                &mut edits,
                &mut refresh,
                None,
            ) {
                return self.reject_at("agent.provider", &message);
            }
        }
        if proposed.agent.model.as_ref().map(|id| id.as_ref()) != Some(model) {
            let segments: Vec<String> = model_segments
                .iter()
                .map(|segment| (*segment).to_owned())
                .collect();
            if let Err(message) = apply_input(
                &mut proposed,
                model_spec,
                &segments,
                SettingInput::Text(model.to_owned()),
                &mut edits,
                &mut refresh,
                None,
            ) {
                return self.reject_at(&path, &message);
            }
        }
        if edits.is_empty() {
            return CommitOutcome::Unchanged;
        }
        if let Err(error) = proposed.validate() {
            let message = self.record_config_error(&path, &error);
            return CommitOutcome::Rejected(message);
        }
        let reasons = mid_session_reasons(&current, &proposed);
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
        if requires_danger_confirmation(&current, &proposed) {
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
            SettingType::OptionalInteger => SettingInput::Text(raw.trim().to_owned()),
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
            let discovered_agent = proposed
                .agent
                .model
                .as_ref()
                .and_then(|model| self.discovered_for(&proposed.agent.provider, model));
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
            Some(draft.api_key.expose().to_owned())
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
            if matches!(self.dialog, Some(SettingsDialog::AddProvider(_))) {
                self.dialog = None;
            }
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
            self.close_model_picker();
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
            if matches!(self.dialog, Some(SettingsDialog::AddModel { .. })) {
                self.dialog = None;
            }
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
            self.close_model_picker();
        }
        outcome
    }

    fn model_picker(&self) -> Option<&ModelPicker> {
        match self.dialog.as_ref() {
            Some(SettingsDialog::ModelPicker(picker)) => Some(picker),
            _ => None,
        }
    }

    fn model_picker_mut(&mut self) -> Option<&mut ModelPicker> {
        match self.dialog.as_mut() {
            Some(SettingsDialog::ModelPicker(picker)) => Some(picker),
            _ => None,
        }
    }

    /// Returns whether the searchable model-picker dialog is open.
    #[must_use]
    pub fn model_picker_open(&self) -> bool {
        self.model_picker().is_some()
    }

    /// Opens the searchable model-picker dialog for a provider (Refresh models).
    pub fn open_model_picker(&mut self, provider: &str) {
        let Ok(provider_id) = ProviderId::try_new(provider.to_owned()) else {
            return;
        };
        if !self.config().providers.contains_key(&provider_id) {
            return;
        }
        self.dialog = Some(SettingsDialog::ModelPicker(ModelPicker {
            provider: provider_id,
            query: String::new(),
            selected: BTreeSet::new(),
        }));
    }

    /// Closes the model-picker dialog without adding models.
    pub fn close_model_picker(&mut self) {
        if matches!(self.dialog, Some(SettingsDialog::ModelPicker(_))) {
            self.dialog = None;
        }
    }

    /// Returns the provider of the open model picker, if any.
    #[must_use]
    pub fn model_picker_provider(&self) -> Option<&ProviderId> {
        self.model_picker().map(|picker| &picker.provider)
    }

    /// Returns the current model-picker search query.
    #[must_use]
    pub fn model_picker_query(&self) -> &str {
        self.model_picker()
            .map_or("", |picker| picker.query.as_str())
    }

    /// Sets the model-picker search query.
    pub fn set_model_picker_query(&mut self, query: &str) {
        if let Some(picker) = self.model_picker_mut() {
            picker.query = query.to_owned();
        }
    }

    /// Returns discovered models shown in the picker, filtered by the search query.
    #[must_use]
    pub fn model_picker_entries(&self) -> Vec<ModelPickerEntry> {
        let Some(picker) = self.model_picker() else {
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
        self.model_picker()
            .map_or(0, |picker| picker.selected.len())
    }

    /// Toggles one model's selection in the open picker.
    pub fn toggle_model_picker_selection(&mut self, model: &str) -> bool {
        let Ok(model_id) = ModelId::try_new(model.to_owned()) else {
            return false;
        };
        let Some(picker) = self.model_picker_mut() else {
            return false;
        };
        if !picker.selected.remove(&model_id) {
            picker.selected.insert(model_id);
        }
        true
    }

    /// Adds the checked models as configured entries and closes the picker.
    pub fn confirm_model_picker(&mut self) -> CommitOutcome {
        let Some(picker) = self.model_picker().cloned() else {
            return CommitOutcome::Unchanged;
        };
        let models: Vec<ModelId> = picker.selected.iter().cloned().collect();
        if models.is_empty() {
            return CommitOutcome::Unchanged;
        }
        let outcome = self.add_models(picker.provider.as_ref(), &models);
        if outcome == CommitOutcome::Applied {
            self.close_model_picker();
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
        let Some(secret) = self.credential_input.take_secret() else {
            return self.reject_at(&target, "credential value must not be empty");
        };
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
}

mod apply;
mod helpers;
mod provider_model;
mod rows;
mod ui;

use apply::*;
use helpers::*;

#[cfg(test)]
mod tests;
