//! Schema-driven Settings row construction.

use super::helpers::*;
use super::*;

impl SettingsState {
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
                        let detected = self.effective_model_for(&provider_id).and_then(|model| {
                            self.detected_response_states
                                .get(&(provider_id.clone(), model))
                                .copied()
                        });
                        let warning = match provider_config.response_state {
                            ResponseState::Stateful => Some(
                                "Stateful Responses sends a minimal synthetic preflight probe before the first stateful request and stores provider-side state; provider retention and privacy policies apply. Recommended for media-heavy sessions; use stateless for ZDR-sensitive work."
                                    .to_owned(),
                            ),
                            ResponseState::Autodetect => Some(match detected {
                                Some(DetectedResponseState::Stateful) => "Autodetected: this provider model validated stateful chain continuation, so requests use stateful Responses. The detection is cached per provider and model, and a positive result is re-checked periodically; choose an explicit mode to override it."
                                    .to_owned(),
                                Some(DetectedResponseState::Stateless) => "Autodetected: this provider model did not validate stateful chain continuation (it rejected or ignored the preflight probe), so requests use stateless Responses (`store: false`, full history). The detection is cached per provider and model; choose an explicit mode to override it."
                                    .to_owned(),
                                None => "Autodetect starts stateful with a minimal synthetic preflight probe before the first request and falls back to stateless when the provider rejects or ignores chain continuation; provider retention and privacy policies apply while the chain is stateful. Each model behind the endpoint is detected on its own."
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
                "display_name" => {
                    let alias = config
                        .providers
                        .get(&provider_id)
                        .and_then(|provider| provider.models.get(&model_id))
                        .map(|model| model.display_name.clone())
                        .unwrap_or_default();
                    let effective = if alias.is_empty() {
                        default_model_display_name(&model_id).to_owned()
                    } else {
                        alias.clone()
                    };
                    (
                        self.provenance(&segments),
                        RowControl::Text {
                            value: alias,
                            multiline: false,
                        },
                        effective,
                        true,
                        None,
                        None,
                    )
                }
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
                "rlm_enabled" => {
                    let model_cfg = config
                        .providers
                        .get(&provider_id)
                        .and_then(|provider| provider.models.get(&model_id));
                    let raw_enabled = model_cfg.is_none_or(|entry| entry.rlm_enabled);
                    let tool_capable = capabilities.tool_calling.value;
                    let value = raw_enabled && tool_capable;
                    let provenance = if model_cfg.is_some_and(|entry| !entry.rlm_enabled) {
                        Provenance::User
                    } else {
                        Provenance::Default
                    };
                    let disabled_reason =
                        (!tool_capable).then(|| "Subagents require tool calling.".to_owned());
                    (
                        provenance,
                        RowControl::Bool { value },
                        value.to_string(),
                        tool_capable,
                        disabled_reason,
                        None,
                    )
                }
                "max_concurrent_requests" => {
                    let limit = config
                        .providers
                        .get(&provider_id)
                        .and_then(|provider| provider.models.get(&model_id))
                        .and_then(|model| model.max_concurrent_requests);
                    let text = limit
                        .map(|value| value.get().to_string())
                        .unwrap_or_default();
                    let effective = if limit.is_some() {
                        text.clone()
                    } else {
                        "unlimited".to_owned()
                    };
                    (
                        if limit.is_some() {
                            Provenance::User
                        } else {
                            Provenance::Default
                        },
                        RowControl::Text {
                            value: text,
                            multiline: false,
                        },
                        effective,
                        true,
                        None,
                        None,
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
                        RowControl::Enum {
                            options: vec![
                                "none".to_owned(),
                                "reasoning_content".to_owned(),
                                "tool_call_signature".to_owned(),
                            ],
                            selected: value.to_string(),
                        },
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
            SettingsTab::Daemon,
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
            SettingSection::SessionMemory => Self::session_memory_control(spec, config),
            SettingSection::Daemon => Self::daemon_control(spec, config),
            SettingSection::Skills => Self::skills_control(spec, config),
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

    fn daemon_control(
        spec: &SettingSpec,
        config: &ConfigV1,
    ) -> (RowControl, String, bool, Option<String>, Option<String>) {
        match spec.key {
            "tray_icon" => (
                RowControl::Bool {
                    value: config.daemon.tray_icon,
                },
                if config.daemon.tray_icon {
                    "enabled".to_owned()
                } else {
                    "disabled".to_owned()
                },
                true,
                None,
                None,
            ),
            _ => (
                RowControl::ReadOnly,
                String::new(),
                false,
                Some("unsupported daemon setting".to_owned()),
                None,
            ),
        }
    }

    fn skills_control(
        spec: &SettingSpec,
        config: &ConfigV1,
    ) -> (RowControl, String, bool, Option<String>, Option<String>) {
        match spec.key {
            "agent_authoring" => {
                let selected = config.skills.agent_authoring.as_str().to_owned();
                (
                    RowControl::Enum {
                        options: vec!["suggest".to_owned(), "off".to_owned()],
                        selected: selected.clone(),
                    },
                    selected,
                    true,
                    None,
                    None,
                )
            }
            "extra_paths" => {
                let values: Vec<String> = config
                    .skills
                    .extra_paths
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect();
                let effective = if values.is_empty() {
                    "(none)".to_owned()
                } else {
                    values.join(", ")
                };
                (
                    RowControl::StringList { values },
                    effective,
                    true,
                    None,
                    None,
                )
            }
            "disabled" => {
                let values = config.skills.disabled.clone();
                let effective = if values.is_empty() {
                    "(none)".to_owned()
                } else {
                    values.join(", ")
                };
                (
                    RowControl::StringList { values },
                    effective,
                    true,
                    None,
                    None,
                )
            }
            "locked" => {
                let values = config.skills.locked.clone();
                let effective = if values.is_empty() {
                    "(none)".to_owned()
                } else {
                    values.join(", ")
                };
                (
                    RowControl::StringList { values },
                    effective,
                    true,
                    None,
                    None,
                )
            }
            _ => (
                RowControl::Group,
                format!("{} subscribed", config.skills.repos.len()),
                false,
                Some("managed in the Skills browser".to_owned()),
                None,
            ),
        }
    }

    fn agent_control(
        &self,
        spec: &SettingSpec,
        config: &ConfigV1,
    ) -> (RowControl, String, bool, Option<String>, Option<String>) {
        match spec.key {
            "provider" => {
                let selected = config.agent.provider.to_string();
                let mut options: Vec<String> = Vec::new();
                let mut labels: Vec<String> = Vec::new();
                for (id, provider) in &config.providers {
                    options.push(id.to_string());
                    labels.push(provider.effective_display_name(id).to_owned());
                }
                if !options.contains(&selected) {
                    options.push(selected.clone());
                    labels.push(selected.clone());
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
                        labels,
                        selected: selected.clone(),
                    },
                    selected,
                    true,
                    None,
                    warning,
                )
            }
            "model" => {
                let selected = config
                    .agent
                    .model
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default();
                let ids = self.model_ids(&config.agent.provider);
                let provider = config.providers.get(&config.agent.provider);
                let mut options: Vec<String> = ids.iter().map(ToString::to_string).collect();
                let mut labels: Vec<String> = ids
                    .iter()
                    .map(|id| {
                        provider
                            .and_then(|provider| provider.models.get(id))
                            .map_or_else(
                                || default_model_display_name(id).to_owned(),
                                |model| model.effective_display_name(id).to_owned(),
                            )
                    })
                    .collect();
                if !selected.is_empty() && !options.contains(&selected) {
                    options.push(selected.clone());
                    labels.push(selected.clone());
                }
                let effective = if selected.is_empty() {
                    "(none selected)".to_owned()
                } else {
                    selected.clone()
                };
                let warning = if config.agent.model.is_none() {
                    Some(
                        "No model selected; add and select a model in Settings before sending messages."
                            .to_owned(),
                    )
                } else {
                    None
                };
                (
                    RowControl::Choice {
                        options,
                        labels,
                        selected: if selected.is_empty() {
                            "(none selected)".to_owned()
                        } else {
                            selected
                        },
                    },
                    effective,
                    true,
                    None,
                    warning,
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
            "subagents_enabled" => (
                RowControl::Bool {
                    value: config.agent.subagents_enabled,
                },
                config.agent.subagents_enabled.to_string(),
                true,
                None,
                None,
            ),
            "subagent_provider" => {
                let selected = config
                    .agent
                    .subagent_provider
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default();
                let mut options = vec![String::new()];
                let mut labels = vec!["Same as main agent".to_owned()];
                for (id, provider) in &config.providers {
                    options.push(id.to_string());
                    labels.push(provider.effective_display_name(id).to_owned());
                }
                if !selected.is_empty() && !options.contains(&selected) {
                    options.push(selected.clone());
                    labels.push(selected.clone());
                }
                let effective = if selected.is_empty() {
                    "(same as main agent)".to_owned()
                } else {
                    selected.clone()
                };
                (
                    RowControl::Choice {
                        options,
                        labels,
                        selected,
                    },
                    effective,
                    config.agent.subagents_enabled,
                    (!config.agent.subagents_enabled)
                        .then(|| "Enable RLM subagents first.".to_owned()),
                    None,
                )
            }
            "subagent_model" => {
                let active_provider = config
                    .agent
                    .subagent_provider
                    .as_ref()
                    .unwrap_or(&config.agent.provider);
                let selected = config
                    .agent
                    .subagent_model
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default();
                let mut options = vec![String::new()];
                let mut labels = vec!["Same as main agent".to_owned()];
                if let Some(provider) = config.providers.get(active_provider) {
                    for (id, model) in &provider.models {
                        if !model.rlm_enabled || model.tool_calling == Some(false) {
                            continue;
                        }
                        options.push(id.to_string());
                        labels.push(model.effective_display_name(id).to_owned());
                    }
                }
                if !selected.is_empty() && !options.contains(&selected) {
                    options.push(selected.clone());
                    labels.push(selected.clone());
                }
                let effective = if selected.is_empty() {
                    "(same as main agent)".to_owned()
                } else if let Some(model_id) = config.agent.subagent_model.as_ref() {
                    config.model_display_name(active_provider, model_id)
                } else {
                    selected.clone()
                };
                (
                    RowControl::Choice {
                        options,
                        labels,
                        selected,
                    },
                    effective,
                    config.agent.subagents_enabled,
                    (!config.agent.subagents_enabled)
                        .then(|| "Enable RLM subagents first.".to_owned()),
                    None,
                )
            }
            "subagent_reasoning" => {
                let levels = self.subagent_reasoning_levels(config);
                let selected = config
                    .agent
                    .subagent_reasoning
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default();
                let effective = if selected.is_empty() {
                    "(model default)".to_owned()
                } else {
                    selected.clone()
                };
                let has_model = config.agent.subagent_model.is_some();
                let enabled = config.agent.subagents_enabled && has_model && !levels.is_empty();
                let disabled_reason = if !config.agent.subagents_enabled {
                    Some("Enable RLM subagents first.".to_owned())
                } else if !has_model {
                    Some("Set a default RLM model to override its reasoning level.".to_owned())
                } else if levels.is_empty() {
                    Some(
                        "Selected default RLM model has no configured reasoning levels.".to_owned(),
                    )
                } else {
                    None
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
            _ => (
                RowControl::ReadOnly,
                String::new(),
                false,
                Some("unsupported agent setting".to_owned()),
                None,
            ),
        }
    }

    fn subagent_reasoning_levels(&self, config: &ConfigV1) -> Vec<String> {
        let (Some(provider_id), Some(model_id)) = (
            config.agent.subagent_provider.as_ref(),
            config.agent.subagent_model.as_ref(),
        ) else {
            return Vec::new();
        };
        let Some(provider) = config.providers.get(provider_id) else {
            return Vec::new();
        };
        let discovered = self.discovered_for(provider_id, model_id);
        match harutal_config::schema::resolve_model_capabilities(
            provider_id,
            provider,
            model_id,
            discovered,
        ) {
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

    fn agent_reasoning_levels(&self, config: &ConfigV1) -> Vec<String> {
        let discovered = config
            .agent
            .model
            .as_ref()
            .and_then(|model| self.discovered_for(&config.agent.provider, model));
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
        let discovered = config
            .agent
            .model
            .as_ref()
            .and_then(|model| self.discovered_for(&config.agent.provider, model));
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
        if spec.key == "shell_priority" {
            let selected = config.limits.shell_priority.as_str().to_owned();
            return (
                RowControl::Enum {
                    options: vec!["low".to_owned(), "normal".to_owned()],
                    selected: selected.clone(),
                },
                selected,
                true,
                None,
                None,
            );
        }
        if spec.key == "worktree_cargo_target" {
            let selected = config.limits.worktree_cargo_target.as_str().to_owned();
            return (
                RowControl::Enum {
                    options: vec!["isolated".to_owned(), "shared".to_owned()],
                    selected: selected.clone(),
                },
                selected,
                true,
                None,
                None,
            );
        }
        if spec.key == "subagent_tree_max_tokens" {
            let text = config
                .limits
                .subagent_tree_max_tokens
                .map(|value| value.get().to_string())
                .unwrap_or_default();
            let effective = if text.is_empty() {
                "unlimited".to_owned()
            } else {
                text.clone()
            };
            return (
                RowControl::Text {
                    value: text,
                    multiline: false,
                },
                effective,
                true,
                None,
                None,
            );
        }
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
            "subagent_max_depth" => Some(NonZeroU64::from(config.limits.subagent_max_depth).get()),
            "subagent_max_active" => {
                Some(NonZeroU64::from(config.limits.subagent_max_active).get())
            }
            "swarm_max_autonomous_hops" => {
                Some(NonZeroU64::from(config.limits.swarm_max_autonomous_hops).get())
            }
            "subagent_max_data_bytes" => Some(config.limits.subagent_max_data_bytes.get()),
            "subagent_default_max_steps" => {
                Some(NonZeroU64::from(config.limits.subagent_default_max_steps).get())
            }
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

    fn session_memory_control(
        spec: &SettingSpec,
        config: &ConfigV1,
    ) -> (RowControl, String, bool, Option<String>, Option<String>) {
        let memory = &config.session_memory;
        match spec.key {
            "max_value_bytes" => integer_row(memory.max_value_bytes.get(), Some(1)),
            "max_total_bytes" => integer_row(memory.max_total_bytes.get(), Some(1)),
            "max_depth" => integer_row(NonZeroU64::from(memory.max_depth).get(), Some(1)),
            "max_keys" => integer_row(NonZeroU64::from(memory.max_keys).get(), Some(1)),
            "max_key_chars" => integer_row(NonZeroU64::from(memory.max_key_chars).get(), Some(1)),
            "reminder_soft_ratio" => float_row(memory.reminder_soft_ratio.get()),
            "reminder_hard_ratio" => float_row(memory.reminder_hard_ratio.get()),
            _ => (
                RowControl::ReadOnly,
                String::new(),
                false,
                Some("unsupported session memory setting".to_owned()),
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
}

pub(super) struct RowParts {
    segments: Vec<String>,
    path: String,
    provenance: Provenance,
    control: RowControl,
    effective: String,
    enabled: bool,
    disabled_reason: Option<String>,
    warning: Option<String>,
}
