//! Settings input validation and atomic `toml_edit` document edits.

use super::*;

pub(super) fn segment_refs(segments: &[String]) -> Vec<&str> {
    segments.iter().map(String::as_str).collect()
}

pub(super) fn spec_for_segments(segments: &[&str]) -> Option<&'static SettingSpec> {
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

pub(super) fn apply_input(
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
        SettingSection::SessionMemory => apply_session_memory_input(config, spec, input, edits),
        SettingSection::Daemon => apply_daemon_input(config, spec, segments, input, edits),
        SettingSection::Skills => apply_skills_input(config, spec, segments, input, edits),
        SettingSection::Provider => {
            apply_provider_input(config, spec, segments, input, edits, refresh)
        }
        SettingSection::Model | SettingSection::ModelReasoning => {
            apply_model_input(config, spec, segments, input, edits, discovered)
        }
    }
}

pub(super) fn apply_daemon_input(
    config: &mut ConfigV1,
    spec: &SettingSpec,
    segments: &[String],
    input: SettingInput,
    edits: &mut Vec<DocEdit>,
) -> Result<(), String> {
    match spec.key {
        "tray_icon" => {
            let enabled = input_bool(input)?;
            config.daemon.tray_icon = enabled;
            edits.push(DocEdit::SetValue {
                segments: segments.to_vec(),
                value: Value::from(enabled),
            });
            Ok(())
        }
        _ => Err(format!("unsupported daemon setting `{}`", spec.path)),
    }
}

pub(super) fn apply_skills_input(
    config: &mut ConfigV1,
    spec: &SettingSpec,
    segments: &[String],
    input: SettingInput,
    edits: &mut Vec<DocEdit>,
) -> Result<(), String> {
    match spec.key {
        "agent_authoring" => {
            let raw = input_text(input)?;
            let mode = match raw.trim() {
                "suggest" => harutal_core::skills::SkillAuthoringMode::Suggest,
                "off" => harutal_core::skills::SkillAuthoringMode::Off,
                other => {
                    return Err(format!(
                        "agent_authoring must be `suggest` or `off`, got `{other}`"
                    ));
                }
            };
            config.skills.agent_authoring = mode;
            edits.push(DocEdit::SetValue {
                segments: segments.to_vec(),
                value: Value::from(mode.as_str()),
            });
            Ok(())
        }
        "extra_paths" => {
            let values = input_list(input)?;
            let paths: Vec<PathBuf> = values.iter().map(PathBuf::from).collect();
            config.skills.extra_paths = paths;
            edits.push(DocEdit::SetValue {
                segments: segments.to_vec(),
                value: Value::Array(values.into_iter().map(Value::from).collect()),
            });
            Ok(())
        }
        "disabled" => {
            let values = input_list(input)?;
            config.skills.disabled = values.clone();
            edits.push(DocEdit::SetValue {
                segments: segments.to_vec(),
                value: Value::Array(values.into_iter().map(Value::from).collect()),
            });
            Ok(())
        }
        "locked" => {
            let values = input_list(input)?;
            config.skills.locked = values.clone();
            edits.push(DocEdit::SetValue {
                segments: segments.to_vec(),
                value: Value::Array(values.into_iter().map(Value::from).collect()),
            });
            Ok(())
        }
        "repos" => Err("git skill repositories are managed in the Skills browser".to_owned()),
        _ => Err(format!("unsupported skills setting `{}`", spec.path)),
    }
}

pub(super) fn apply_agent_input(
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
            if raw.is_empty() {
                config.agent.model = None;
                edits.push(DocEdit::Remove {
                    segments: segments.to_vec(),
                });
            } else {
                let model =
                    ModelId::try_new(raw).map_err(|_error| "model must not be empty".to_owned())?;
                let value = Value::from(model.to_string());
                config.agent.model = Some(model);
                edits.push(DocEdit::SetValue {
                    segments: segments.to_vec(),
                    value,
                });
            }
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
        "subagents_enabled" => {
            let enabled = input_bool(input)?;
            config.agent.subagents_enabled = enabled;
            edits.push(DocEdit::SetValue {
                segments: segments.to_vec(),
                value: Value::from(enabled),
            });
        }
        "subagent_provider" => {
            let raw = input_text(input)?.trim().to_owned();
            if raw.is_empty() {
                config.agent.subagent_provider = None;
                config.agent.subagent_model = None;
                config.agent.subagent_reasoning = None;
                for key in ["subagent_provider", "subagent_model", "subagent_reasoning"] {
                    edits.push(DocEdit::Remove {
                        segments: vec!["agent".to_owned(), key.to_owned()],
                    });
                }
            } else {
                let provider_id = ProviderId::try_new(raw)
                    .map_err(|_error| "provider must not be empty".to_owned())?;
                let first_model = config
                    .providers
                    .get(&provider_id)
                    .and_then(|provider| {
                        provider
                            .models
                            .iter()
                            .find(|(_, m)| m.rlm_enabled && m.tool_calling != Some(false))
                            .map(|(id, _)| id.clone())
                    })
                    .ok_or_else(|| {
                        format!(
                            "provider `{provider_id}` has no RLM-enabled models; add or enable a model first"
                        )
                    })?;
                config.agent.subagent_provider = Some(provider_id.clone());
                config.agent.subagent_model = Some(first_model.clone());
                config.agent.subagent_reasoning = None;
                edits.push(DocEdit::SetValue {
                    segments: vec!["agent".to_owned(), "subagent_provider".to_owned()],
                    value: Value::from(provider_id.to_string()),
                });
                edits.push(DocEdit::SetValue {
                    segments: vec!["agent".to_owned(), "subagent_model".to_owned()],
                    value: Value::from(first_model.to_string()),
                });
                edits.push(DocEdit::Remove {
                    segments: vec!["agent".to_owned(), "subagent_reasoning".to_owned()],
                });
            }
        }
        "subagent_model" => {
            let raw = input_text(input)?.trim().to_owned();
            if raw.is_empty() {
                config.agent.subagent_provider = None;
                config.agent.subagent_model = None;
                config.agent.subagent_reasoning = None;
                for key in ["subagent_provider", "subagent_model", "subagent_reasoning"] {
                    edits.push(DocEdit::Remove {
                        segments: vec!["agent".to_owned(), key.to_owned()],
                    });
                }
            } else {
                let model =
                    ModelId::try_new(raw).map_err(|_error| "model must not be empty".to_owned())?;
                let provider_id = config
                    .agent
                    .subagent_provider
                    .clone()
                    .unwrap_or_else(|| config.agent.provider.clone());
                config.agent.subagent_provider = Some(provider_id.clone());
                config.agent.subagent_model = Some(model.clone());
                config.agent.subagent_reasoning = None;
                edits.push(DocEdit::SetValue {
                    segments: vec!["agent".to_owned(), "subagent_provider".to_owned()],
                    value: Value::from(provider_id.to_string()),
                });
                edits.push(DocEdit::SetValue {
                    segments: vec!["agent".to_owned(), "subagent_model".to_owned()],
                    value: Value::from(model.to_string()),
                });
                edits.push(DocEdit::Remove {
                    segments: vec!["agent".to_owned(), "subagent_reasoning".to_owned()],
                });
            }
        }
        "subagent_reasoning" => {
            let raw = input_text(input)?;
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                config.agent.subagent_reasoning = None;
                edits.push(DocEdit::Remove {
                    segments: segments.to_vec(),
                });
            } else {
                let level = ReasoningLevel::try_new(trimmed.to_owned())
                    .map_err(|_error| "reasoning level must not be empty".to_owned())?;
                let value = Value::from(level.to_string());
                config.agent.subagent_reasoning = Some(level);
                edits.push(DocEdit::SetValue {
                    segments: segments.to_vec(),
                    value,
                });
            }
        }
        _ => return Err(format!("unsupported agent setting `{}`", spec.path)),
    }
    Ok(())
}

pub(super) fn apply_permissions_input(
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

pub(super) fn apply_compaction_input(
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

pub(super) fn apply_limits_input(
    config: &mut ConfigV1,
    spec: &SettingSpec,
    input: SettingInput,
    edits: &mut Vec<DocEdit>,
) -> Result<(), String> {
    if spec.key == "shell_priority" {
        let raw = input_text(input)?;
        let priority =
            parse_shell_priority(raw.trim()).ok_or_else(|| "must be low or normal".to_owned())?;
        config.limits.shell_priority = priority;
        edits.push(DocEdit::SetValue {
            segments: vec!["limits".to_owned(), "shell_priority".to_owned()],
            value: Value::from(priority.as_str().to_owned()),
        });
        return Ok(());
    }
    if spec.key == "worktree_cargo_target" {
        let raw = input_text(input)?;
        let target = parse_worktree_cargo_target(raw.trim())
            .ok_or_else(|| "must be shared or isolated".to_owned())?;
        config.limits.worktree_cargo_target = target;
        edits.push(DocEdit::SetValue {
            segments: vec!["limits".to_owned(), "worktree_cargo_target".to_owned()],
            value: Value::from(target.as_str().to_owned()),
        });
        return Ok(());
    }
    if spec.key == "subagent_tree_max_tokens" {
        let raw = input_text(input)?;
        let trimmed = raw.trim();
        let segments = vec!["limits".to_owned(), "subagent_tree_max_tokens".to_owned()];
        if trimmed.is_empty() {
            config.limits.subagent_tree_max_tokens = None;
            edits.push(DocEdit::Remove { segments });
        } else {
            let value: u64 = trimmed
                .parse()
                .map_err(|_error| "must be a positive integer or empty (unlimited)".to_owned())?;
            let nonzero = NonZeroU64::new(value)
                .ok_or_else(|| "must be a positive integer or empty (unlimited)".to_owned())?;
            config.limits.subagent_tree_max_tokens = Some(nonzero);
            edits.push(DocEdit::SetValue {
                segments,
                value: integer_value(value)?,
            });
        }
        return Ok(());
    }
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
        "subagent_max_depth" => {
            let v = u32::try_from(value).map_err(|_error| "value is too large".to_owned())?;
            config.limits.subagent_max_depth =
                NonZeroU32::new(v).ok_or_else(|| "must be greater than 0".to_owned())?;
        }
        "subagent_max_active" => {
            let v = u32::try_from(value).map_err(|_error| "value is too large".to_owned())?;
            config.limits.subagent_max_active =
                NonZeroU32::new(v).ok_or_else(|| "must be greater than 0".to_owned())?;
        }
        "swarm_max_autonomous_hops" => {
            let v = u32::try_from(value).map_err(|_error| "value is too large".to_owned())?;
            config.limits.swarm_max_autonomous_hops =
                NonZeroU32::new(v).ok_or_else(|| "must be greater than 0".to_owned())?;
        }
        "subagent_max_data_bytes" => {
            config.limits.subagent_max_data_bytes =
                NonZeroU64::new(value).ok_or_else(|| "must be greater than 0".to_owned())?;
        }
        "subagent_default_max_steps" => {
            let v = u32::try_from(value).map_err(|_error| "value is too large".to_owned())?;
            config.limits.subagent_default_max_steps =
                NonZeroU32::new(v).ok_or_else(|| "must be greater than 0".to_owned())?;
        }
        _ => return Err(format!("unsupported limit setting `{}`", spec.path)),
    }
    edits.push(DocEdit::SetValue {
        segments,
        value: integer_value(value)?,
    });
    Ok(())
}

pub(super) fn apply_session_memory_input(
    config: &mut ConfigV1,
    spec: &SettingSpec,
    input: SettingInput,
    edits: &mut Vec<DocEdit>,
) -> Result<(), String> {
    let segments = vec!["session_memory".to_owned(), spec.key.to_owned()];
    match spec.key {
        "max_value_bytes" | "max_total_bytes" => {
            let value = input_u64(input)?;
            let nonzero =
                NonZeroU64::new(value).ok_or_else(|| "must be greater than 0".to_owned())?;
            if spec.key == "max_value_bytes" {
                config.session_memory.max_value_bytes = nonzero;
            } else {
                config.session_memory.max_total_bytes = nonzero;
            }
            edits.push(DocEdit::SetValue {
                segments,
                value: integer_value(value)?,
            });
        }
        "max_depth" | "max_keys" | "max_key_chars" => {
            let value = input_u64(input)?;
            let raw = u32::try_from(value).map_err(|_error| "value is too large".to_owned())?;
            let nonzero =
                NonZeroU32::new(raw).ok_or_else(|| "must be greater than 0".to_owned())?;
            match spec.key {
                "max_depth" => config.session_memory.max_depth = nonzero,
                "max_keys" => config.session_memory.max_keys = nonzero,
                _ => config.session_memory.max_key_chars = nonzero,
            }
            edits.push(DocEdit::SetValue {
                segments,
                value: integer_value(value)?,
            });
        }
        "reminder_soft_ratio" | "reminder_hard_ratio" => {
            let value = ratio_value(input)?;
            if spec.key == "reminder_soft_ratio" {
                config.session_memory.reminder_soft_ratio = value;
            } else {
                config.session_memory.reminder_hard_ratio = value;
            }
            edits.push(DocEdit::SetValue {
                segments,
                value: Value::from(value.get()),
            });
        }
        _ => {
            return Err(format!(
                "unsupported session memory setting `{}`",
                spec.path
            ));
        }
    }
    Ok(())
}

pub(super) fn apply_provider_input(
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

pub(super) fn apply_model_input(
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
        "display_name" => {
            let raw = input_text(input)?;
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                model.display_name.clear();
                edits.push(DocEdit::Remove {
                    segments: segments.to_vec(),
                });
            } else {
                model.display_name = trimmed.to_owned();
                edits.push(DocEdit::SetValue {
                    segments: segments.to_vec(),
                    value: Value::from(trimmed.to_owned()),
                });
            }
        }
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
        "rlm_enabled" => {
            let value = input_bool(input)?;
            model.rlm_enabled = value;
            if value {
                edits.push(DocEdit::Remove {
                    segments: segments.to_vec(),
                });
            } else {
                edits.push(DocEdit::SetValue {
                    segments: segments.to_vec(),
                    value: Value::from(false),
                });
            }
        }
        "max_concurrent_requests" => {
            let raw = input_text(input)?;
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                model.max_concurrent_requests = None;
                edits.push(DocEdit::Remove {
                    segments: segments.to_vec(),
                });
            } else {
                let parsed: u32 = trimmed
                    .parse()
                    .map_err(|_error| "must be a positive integer or empty".to_owned())?;
                let nonzero = NonZeroU32::new(parsed)
                    .ok_or_else(|| "must be a positive integer or empty".to_owned())?;
                model.max_concurrent_requests = Some(nonzero);
                edits.push(DocEdit::SetValue {
                    segments: segments.to_vec(),
                    value: integer_value(u64::from(parsed))?,
                });
            }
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
            let raw = input_text(input)?;
            let value = parse_reasoning_replay_requirement(raw.trim()).ok_or_else(|| {
                "must be none, reasoning_content, or tool_call_signature".to_owned()
            })?;
            model.reasoning_replay = Some(value);
            edits.push(DocEdit::SetValue {
                segments: segments.to_vec(),
                value: Value::from(value.as_str()),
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

pub(super) fn apply_reasoning_input(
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

pub(super) fn apply_reset(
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
                    config.agent.model = None;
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
                "subagents_enabled" => {
                    config.agent.subagents_enabled = true;
                }
                "subagent_provider" | "subagent_model" => {
                    config.agent.subagent_provider = None;
                    config.agent.subagent_model = None;
                    config.agent.subagent_reasoning = None;
                    for key in ["subagent_provider", "subagent_model", "subagent_reasoning"] {
                        edits.push(DocEdit::Remove {
                            segments: vec!["agent".to_owned(), key.to_owned()],
                        });
                    }
                    return Ok(());
                }
                "subagent_reasoning" => {
                    config.agent.subagent_reasoning = None;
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
                "shell_priority" => {
                    config.limits.shell_priority = defaults.shell_priority;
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
                "subagent_max_depth" => {
                    config.limits.subagent_max_depth = defaults.subagent_max_depth;
                }
                "subagent_max_active" => {
                    config.limits.subagent_max_active = defaults.subagent_max_active;
                }
                "swarm_max_autonomous_hops" => {
                    config.limits.swarm_max_autonomous_hops = defaults.swarm_max_autonomous_hops;
                }
                "subagent_max_data_bytes" => {
                    config.limits.subagent_max_data_bytes = defaults.subagent_max_data_bytes;
                }
                "subagent_tree_max_tokens" => {
                    config.limits.subagent_tree_max_tokens = defaults.subagent_tree_max_tokens;
                }
                "subagent_default_max_steps" => {
                    config.limits.subagent_default_max_steps = defaults.subagent_default_max_steps;
                }
                "worktree_cargo_target" => {
                    config.limits.worktree_cargo_target = defaults.worktree_cargo_target;
                }
                _ => return Err(format!("unsupported limit setting `{}`", spec.path)),
            }
            edits.push(DocEdit::Remove {
                segments: segments.to_vec(),
            });
            Ok(())
        }
        SettingSection::SessionMemory => {
            let defaults = harutal_config::schema::SessionMemoryConfig::default();
            match spec.key {
                "max_value_bytes" => {
                    config.session_memory.max_value_bytes = defaults.max_value_bytes;
                }
                "max_total_bytes" => {
                    config.session_memory.max_total_bytes = defaults.max_total_bytes;
                }
                "max_depth" => config.session_memory.max_depth = defaults.max_depth,
                "max_keys" => config.session_memory.max_keys = defaults.max_keys,
                "max_key_chars" => {
                    config.session_memory.max_key_chars = defaults.max_key_chars;
                }
                "reminder_soft_ratio" => {
                    config.session_memory.reminder_soft_ratio = defaults.reminder_soft_ratio;
                }
                "reminder_hard_ratio" => {
                    config.session_memory.reminder_hard_ratio = defaults.reminder_hard_ratio;
                }
                _ => {
                    return Err(format!(
                        "unsupported session memory setting `{}`",
                        spec.path
                    ));
                }
            }
            edits.push(DocEdit::Remove {
                segments: segments.to_vec(),
            });
            Ok(())
        }
        SettingSection::Daemon => {
            let defaults = harutal_config::schema::DaemonConfig::default();
            match spec.key {
                "tray_icon" => config.daemon.tray_icon = defaults.tray_icon,
                _ => return Err(format!("unsupported daemon setting `{}`", spec.path)),
            }
            edits.push(DocEdit::Remove {
                segments: segments.to_vec(),
            });
            Ok(())
        }
        SettingSection::Skills => {
            let defaults = harutal_config::schema::SkillsConfig::default();
            match spec.key {
                "agent_authoring" => {
                    config.skills.agent_authoring = defaults.agent_authoring;
                }
                "extra_paths" => config.skills.extra_paths = defaults.extra_paths,
                "disabled" => config.skills.disabled = defaults.disabled,
                "locked" => config.skills.locked = defaults.locked,
                "repos" => {
                    return Err(
                        "git skill repositories are managed in the Skills browser".to_owned()
                    );
                }
                _ => return Err(format!("unsupported skills setting `{}`", spec.path)),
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
                "display_name" => model.display_name.clear(),
                "context_window" => model.context_window = None,
                "max_output_tokens" => model.max_output_tokens = None,
                "tool_calling" => model.tool_calling = None,
                "rlm_enabled" => model.rlm_enabled = true,
                "max_concurrent_requests" => model.max_concurrent_requests = None,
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

pub(super) fn provider_id_from_segment(segments: &[String]) -> Result<ProviderId, String> {
    let raw = segments
        .get(1)
        .ok_or_else(|| "missing provider id".to_owned())?;
    ProviderId::try_new(raw.clone()).map_err(|_error| "provider id must not be empty".to_owned())
}

pub(super) fn model_id_from_segment(segments: &[String]) -> Result<ModelId, String> {
    let raw = segments
        .get(3)
        .ok_or_else(|| "missing model id".to_owned())?;
    ModelId::try_new(raw.clone()).map_err(|_error| "model id must not be empty".to_owned())
}

pub(super) fn input_text(input: SettingInput) -> Result<String, String> {
    match input {
        SettingInput::Text(value) => Ok(value),
        _ => Err("expected a text value".to_owned()),
    }
}

pub(super) fn input_bool(input: SettingInput) -> Result<bool, String> {
    match input {
        SettingInput::Bool(value) => Ok(value),
        other => {
            drop(other);
            Err("expected a boolean value".to_owned())
        }
    }
}

pub(super) fn input_u64(input: SettingInput) -> Result<u64, String> {
    match input {
        SettingInput::Integer(value) => Ok(value),
        other => {
            drop(other);
            Err("expected an integer value".to_owned())
        }
    }
}

pub(super) fn input_list(input: SettingInput) -> Result<Vec<String>, String> {
    match input {
        SettingInput::List(values) => Ok(values),
        _ => Err("expected a list value".to_owned()),
    }
}

pub(super) fn ratio_value(input: SettingInput) -> Result<Ratio, String> {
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

pub(super) fn threshold_value(input: SettingInput) -> Result<CompactionThreshold, String> {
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

pub(super) fn threshold_toml_value(value: CompactionThreshold) -> Result<Value, String> {
    match value {
        CompactionThreshold::Ratio(ratio) => Ok(Value::from(ratio.get())),
        CompactionThreshold::Tokens(tokens) => integer_value(tokens.get()),
    }
}

pub(super) fn integer_value(value: u64) -> Result<Value, String> {
    i64::try_from(value)
        .map(Value::from)
        .map_err(|_error| "value is too large".to_owned())
}

pub(super) fn parse_bool(raw: &str) -> Option<bool> {
    match raw {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

pub(super) fn parse_api(raw: &str) -> Option<ApiProtocol> {
    match raw {
        "responses" => Some(ApiProtocol::Responses),
        "chat_completions" => Some(ApiProtocol::ChatCompletions),
        _ => None,
    }
}

pub(super) fn parse_response_state(raw: &str) -> Option<ResponseState> {
    match raw {
        "autodetect" => Some(ResponseState::Autodetect),
        "stateless" => Some(ResponseState::Stateless),
        "stateful" => Some(ResponseState::Stateful),
        _ => None,
    }
}

pub(super) fn parse_reasoning_replay_requirement(raw: &str) -> Option<ReasoningReplayRequirement> {
    match raw {
        "none" => Some(ReasoningReplayRequirement::None),
        "reasoning_content" => Some(ReasoningReplayRequirement::ReasoningContent),
        "tool_call_signature" => Some(ReasoningReplayRequirement::ToolCallSignature),
        _ => None,
    }
}

pub(super) fn parse_permission_mode(raw: &str) -> Option<PermissionMode> {
    match raw {
        "read-only" => Some(PermissionMode::ReadOnly),
        "workspace-write" => Some(PermissionMode::WorkspaceWrite),
        "danger-full-access" => Some(PermissionMode::DangerFullAccess),
        _ => None,
    }
}

pub(super) fn parse_shell_priority(raw: &str) -> Option<ShellPriority> {
    match raw {
        "low" => Some(ShellPriority::Low),
        "normal" => Some(ShellPriority::Normal),
        _ => None,
    }
}

pub(super) fn parse_worktree_cargo_target(
    raw: &str,
) -> Option<harutal_config::schema::WorktreeCargoTarget> {
    match raw {
        "shared" => Some(harutal_config::schema::WorktreeCargoTarget::Shared),
        "isolated" => Some(harutal_config::schema::WorktreeCargoTarget::Isolated),
        _ => None,
    }
}

pub(super) fn permission_mode_str(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::ReadOnly => "read-only",
        PermissionMode::WorkspaceWrite => "workspace-write",
        PermissionMode::DangerFullAccess => "danger-full-access",
    }
}

pub(super) fn provider_table(provider: &ProviderConfig) -> Table {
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

pub(super) fn reasoning_table(capability: &ReasoningCapability) -> Table {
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

pub(super) fn apply_doc_edits(
    store: &ConfigStore,
    edits: &[DocEdit],
) -> Result<LoadedConfig, ConfigError> {
    store.edit(|document| {
        for edit in edits {
            apply_doc_edit(document, edit)?;
        }
        Ok(())
    })
}

pub(super) fn apply_doc_edit(
    document: &mut DocumentMut,
    edit: &DocEdit,
) -> Result<(), ConfigError> {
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

pub(super) fn ensure_table_like<'a>(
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

pub(super) fn lookup_table_like_mut<'a>(
    table: &'a mut dyn TableLike,
    segments: &[String],
) -> Option<&'a mut dyn TableLike> {
    let Some((first, rest)) = segments.split_first() else {
        return Some(table);
    };
    let child = table.get_mut(first).and_then(Item::as_table_like_mut)?;
    lookup_table_like_mut(child, rest)
}

pub(super) fn set_value_preserving_decor(target: &mut dyn TableLike, key: &str, mut value: Value) {
    if let Some(existing) = target.get_mut(key) {
        if let Some(old_value) = existing.as_value() {
            *value.decor_mut() = old_value.decor().clone();
        }
        *existing = Item::Value(value);
    } else {
        target.insert(key, Item::Value(value));
    }
}

pub(super) fn schema_table_keys(segments: &[String]) -> Vec<&'static str> {
    schema::setting_specs()
        .iter()
        .filter_map(|spec| {
            let (parent, _) = spec.path.rsplit_once('.')?;
            path_matches_template(parent, segments).then_some(spec.key)
        })
        .collect()
}

pub(super) fn path_matches_template(template: &str, segments: &[String]) -> bool {
    let template_parts: Vec<&str> = template.split('.').collect();
    template_parts.len() == segments.len()
        && template_parts
            .iter()
            .zip(segments)
            .all(|(template, segment)| {
                matches!(*template, "<name>" | "<id>") || *template == segment.as_str()
            })
}

pub(super) fn merge_table_like(
    target: &mut dyn TableLike,
    new_table: &dyn TableLike,
    path: &[String],
) {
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

pub(super) fn mid_session_reasons(old: &ConfigV1, new: &ConfigV1) -> Vec<MidSessionReason> {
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

pub(super) fn requires_danger_confirmation(old: &ConfigV1, new: &ConfigV1) -> bool {
    old.permissions.mode != PermissionMode::DangerFullAccess
        && new.permissions.mode == PermissionMode::DangerFullAccess
}

pub(super) fn mid_session_message(reasons: &[MidSessionReason]) -> String {
    let labels: Vec<&str> = reasons.iter().map(|reason| reason.label()).collect();
    format!(
        "Changing {} mid-session applies to the next request; the in-flight request is not aborted and keeps its current snapshot. The prompt cache/prefix is invalidated, opaque reasoning items (ProviderItems) from the old provider/model origin are dropped, and any stateful Responses chain is invalidated and reset.",
        labels.join(", ")
    )
}

pub(super) fn danger_message() -> &'static str {
    "danger-full-access disables approval prompts for file tools and shell commands and grants unrestricted filesystem access. There is no OS sandbox in v1. Enable it only if you trust the model and workspace."
}

pub(super) fn paths_related(a: &str, b: &str) -> bool {
    a == b || a.starts_with(&format!("{b}.")) || b.starts_with(&format!("{a}."))
}
