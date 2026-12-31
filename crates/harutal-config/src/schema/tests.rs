//! Unit tests for `schema`.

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

fn model_id(value: &str) -> ModelId {
    ModelId::try_new(value.to_owned()).unwrap()
}

#[test]
fn defaults_match_v1_spec() {
    let config = ConfigV1::default();
    assert_eq!(config.version, 1);
    assert_eq!(config.agent.provider.as_ref(), "openai");
    assert_eq!(config.agent.model, None);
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
    assert_eq!(config.limits.shell_priority, ShellPriority::Low);
    assert_eq!(config.limits.max_image_bytes, 10_485_760);
    assert_eq!(config.limits.max_images_per_message, 8);
    assert_eq!(config.limits.max_message_image_bytes, 20_971_520);
    assert_eq!(config.limits.subagent_default_max_steps.get(), 80);
    assert_eq!(config.limits.subagent_tree_max_tokens, None);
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
fn subagent_tree_max_tokens_defaults_round_trips_and_rejects_zero() {
    let defaults = LimitsConfig::default();
    assert_eq!(defaults.subagent_default_max_steps.get(), 80);
    assert_eq!(defaults.subagent_tree_max_tokens, None);
    let default_toml = toml::to_string(&defaults).unwrap();
    assert!(!default_toml.contains("subagent_tree_max_tokens"));

    let steps_spec = setting_spec("limits.subagent_default_max_steps").unwrap();
    assert_eq!(steps_spec.default, SettingDefault::Integer(80));
    let tree_spec = setting_spec("limits.subagent_tree_max_tokens").unwrap();
    assert_eq!(tree_spec.value_type, SettingType::OptionalInteger);
    assert_eq!(tree_spec.default, SettingDefault::Optional);
    assert_eq!(tree_spec.validation.min, Some(1));
    assert_eq!(tree_spec.validation.max, None);

    let text = "version = 1\n[limits]\nsubagent_tree_max_tokens = 250000\n";
    let config: ConfigV1 = toml::from_str(text).unwrap();
    assert_eq!(
        config.limits.subagent_tree_max_tokens,
        NonZeroU64::new(250_000)
    );
    assert_eq!(config.limits.subagent_default_max_steps.get(), 80);
    config.validate().unwrap();
    let serialized = toml::to_string(&config).unwrap();
    assert!(serialized.contains("subagent_tree_max_tokens = 250000"));
    let reparsed: ConfigV1 = toml::from_str(&serialized).unwrap();
    assert_eq!(reparsed, config);

    assert!(
        toml::from_str::<ConfigV1>("version = 1\n[limits]\nsubagent_tree_max_tokens = 0\n")
            .is_err()
    );
}

#[test]
fn shell_priority_defaults_to_low_and_round_trips() {
    // Existing `config.toml` files without the key deserialize to the default `low`.
    let config: ConfigV1 =
        toml::from_str("version = 1\n[limits]\nshell_timeout_ms = 1000\n").unwrap();
    assert_eq!(config.limits.shell_priority, ShellPriority::Low);
    assert_eq!(config.limits.shell_priority.as_str(), "low");
    assert_eq!(config.limits.shell_priority.to_string(), "low");
    assert!(config.limits.shell_priority.is_low());

    let mut normal = ConfigV1::default();
    normal.limits.shell_priority = ShellPriority::Normal;
    let text = toml::to_string(&normal).unwrap();
    assert!(text.contains("shell_priority = \"normal\""));
    let parsed: ConfigV1 = toml::from_str(&text).unwrap();
    assert_eq!(parsed.limits.shell_priority, ShellPriority::Normal);
    assert!(!parsed.limits.shell_priority.is_low());
    assert_eq!(parsed.limits.shell_priority.as_str(), "normal");

    // Unknown values never deserialize into the typed enum.
    assert!(
        toml::from_str::<ConfigV1>("version = 1\n[limits]\nshell_priority = \"idle\"\n").is_err()
    );

    let spec = setting_spec("limits.shell_priority").unwrap();
    assert_eq!(spec.value_type, SettingType::Enum(SHELL_PRIORITY_VALUES));
    assert_eq!(spec.default, SettingDefault::Enum("low"));
    assert_eq!(SHELL_PRIORITY_VALUES, &["low", "normal"]);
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
    config.agent.model = Some(model_id("gpt-5.2"));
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
        reasoning_replay: Some(harutal_core::llm::ReasoningReplayRequirement::ReasoningContent),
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
    assert_eq!(
        caps.reasoning_replay.value,
        harutal_core::llm::ReasoningReplayRequirement::ReasoningContent
    );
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
    assert_eq!(
        caps.reasoning_replay.value,
        harutal_core::llm::ReasoningReplayRequirement::None
    );
    assert_eq!(caps.reasoning_replay.provenance, Provenance::Default);
}

#[test]
fn resolved_budget_table_covers_unknown_discovered_and_user_output_limits() {
    let policy = CompactionPolicy::default();

    // Row 1: unknown model, fallback 128,000 output maximum, default reserve.
    let mut config = ConfigV1::default();
    config.agent.provider = provider_id("openai");
    config.agent.model = Some(model_id("unknown"));
    config.providers.insert(
        provider_id("openai"),
        provider(ApiProtocol::Responses, ResponseState::Stateless),
    );
    let caps = config.resolve_agent_capabilities(None).unwrap();
    assert_eq!(caps.context_window.value.get(), 1_000_000);
    assert_eq!(caps.max_output_tokens.value.get(), 128_000);
    let output = config.effective_output_limit(&caps);
    assert_eq!(output.get(), 128_000);
    assert_eq!(
        policy.effective_input_budget(caps.context_window.value, output),
        869_952
    );
    assert!(config.compaction_warnings(&caps).unwrap().is_empty());

    // Row 2/3: discovered 131,072 and 32,768 windows keep the 128,000 fallback output maximum.
    let mut openai = provider(ApiProtocol::Responses, ResponseState::Stateless);
    openai
        .models
        .insert(model_id("gpt-5.2"), ModelConfig::default());
    let discovered_tight = DiscoveredModel {
        id: model_id("gpt-5.2"),
        context_window: Some(nonzero(131_072)),
        max_output_tokens: None,
        tool_calling: Some(true),
        image_input: None,
        reasoning: None,
        reasoning_replay: None,
    };
    let caps = resolve_model_capabilities(
        &provider_id("openai"),
        &openai,
        &model_id("gpt-5.2"),
        Some(&discovered_tight),
    )
    .unwrap();
    assert_eq!(caps.context_window.provenance, Provenance::Discovered);
    assert_eq!(caps.max_output_tokens.provenance, Provenance::Default);
    assert_eq!(caps.max_output_tokens.value.get(), 128_000);
    let output = caps.effective_output_limit(nonzero(128_000));
    assert_eq!(output.get(), 128_000);
    assert_eq!(
        policy.effective_input_budget(caps.context_window.value, output),
        1_024
    );

    let discovered_zero = DiscoveredModel {
        id: model_id("gpt-5.2"),
        context_window: Some(nonzero(32_768)),
        max_output_tokens: None,
        tool_calling: Some(true),
        image_input: None,
        reasoning: None,
        reasoning_replay: None,
    };
    let caps = resolve_model_capabilities(
        &provider_id("openai"),
        &openai,
        &model_id("gpt-5.2"),
        Some(&discovered_zero),
    )
    .unwrap();
    let output = caps.effective_output_limit(nonzero(128_000));
    assert_eq!(
        policy.effective_input_budget(caps.context_window.value, output),
        0
    );
    let warnings = policy.warnings(caps.context_window.value, output);
    assert!(warnings.iter().any(|warning| matches!(
        warning,
        CompactionWarning::OutputLimitExceedsInputBudget { .. }
    )));

    // Row 4: lower discovered output maximum (8,192) clamps the reserve.
    let discovered_output = DiscoveredModel {
        id: model_id("gpt-5.2"),
        context_window: Some(nonzero(131_072)),
        max_output_tokens: Some(nonzero(8_192)),
        tool_calling: Some(true),
        image_input: None,
        reasoning: None,
        reasoning_replay: None,
    };
    let caps = resolve_model_capabilities(
        &provider_id("openai"),
        &openai,
        &model_id("gpt-5.2"),
        Some(&discovered_output),
    )
    .unwrap();
    assert_eq!(caps.max_output_tokens.value.get(), 8_192);
    assert_eq!(caps.max_output_tokens.provenance, Provenance::Discovered);
    let output = caps.effective_output_limit(nonzero(128_000));
    assert_eq!(output.get(), 8_192);
    assert_eq!(
        policy.effective_input_budget(caps.context_window.value, output),
        120_832
    );

    // Explicit user model override wins over discovery.
    let mut user_model = provider(ApiProtocol::Responses, ResponseState::Stateless);
    user_model.models.insert(
        model_id("gpt-5.2"),
        ModelConfig {
            max_output_tokens: Some(nonzero(8_192)),
            ..ModelConfig::default()
        },
    );
    let caps = resolve_model_capabilities(
        &provider_id("openai"),
        &user_model,
        &model_id("gpt-5.2"),
        Some(&discovered_output),
    )
    .unwrap();
    assert_eq!(caps.max_output_tokens.value.get(), 8_192);
    assert_eq!(caps.max_output_tokens.provenance, Provenance::User);

    // Explicit user agent reserve also yields row 4 without changing the model maximum.
    let mut config = ConfigV1::default();
    config.agent.provider = provider_id("openai");
    config.agent.model = Some(model_id("gpt-5.2"));
    config.agent.output_limit_tokens = nonzero(8_192);
    config.providers.insert(
        provider_id("openai"),
        provider(ApiProtocol::Responses, ResponseState::Stateless),
    );
    let discovered_128k = DiscoveredModel {
        id: model_id("gpt-5.2"),
        context_window: Some(nonzero(131_072)),
        max_output_tokens: Some(nonzero(128_000)),
        tool_calling: Some(true),
        image_input: None,
        reasoning: None,
        reasoning_replay: None,
    };
    let caps = config
        .resolve_agent_capabilities(Some(&discovered_128k))
        .unwrap();
    let output = config.effective_output_limit(&caps);
    assert_eq!(output.get(), 8_192);
    assert_eq!(
        policy.effective_input_budget(caps.context_window.value, output),
        120_832
    );
    let warnings = config.compaction_warnings(&caps).unwrap();
    assert!(
        !warnings.iter().any(|warning| matches!(
            warning,
            CompactionWarning::OutputLimitExceedsInputBudget { .. }
        )),
        "row 4 must have positive input budget: {warnings:?}"
    );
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
    assert_eq!(
        spec.value_type,
        SettingType::Enum(REASONING_REPLAY_REQUIREMENT_VALUES)
    );
    assert_eq!(spec.default, SettingDefault::Enum("none"));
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
            reasoning_replay: Some(harutal_core::llm::ReasoningReplayRequirement::None),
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
        reasoning_replay: Some(harutal_core::llm::ReasoningReplayRequirement::ReasoningContent),
    };
    let caps = resolve_model_capabilities(
        &provider_id("openai"),
        &openai,
        &model_id("gpt-5.2"),
        Some(&discovered),
    )
    .unwrap();
    assert_eq!(
        caps.reasoning_replay.value,
        harutal_core::llm::ReasoningReplayRequirement::None,
        "user override must win over discovery"
    );
    assert_eq!(caps.reasoning_replay.provenance, Provenance::User);

    let mut config = ConfigV1::default();
    let mut configured = provider(ApiProtocol::ChatCompletions, ResponseState::Stateless);
    configured.models.insert(
        model_id("gpt-5.2"),
        ModelConfig {
            reasoning_replay: Some(harutal_core::llm::ReasoningReplayRequirement::ReasoningContent),
            ..ModelConfig::default()
        },
    );
    config.providers.insert(provider_id("openai"), configured);
    config.validate().unwrap();
    let caps = config
        .resolve_model_capabilities(&provider_id("openai"), &model_id("gpt-5.2"), None)
        .unwrap();
    assert_eq!(
        caps.reasoning_replay.value,
        harutal_core::llm::ReasoningReplayRequirement::ReasoningContent
    );
    assert_eq!(caps.reasoning_replay.provenance, Provenance::User);

    let parsed: ConfigV1 = toml::from_str(
            "version = 1\n[providers.p]\nbase_url = \"https://example.com/v1\"\ncredential = \"credential:p\"\n[providers.p.models.m]\nreasoning_replay = true\n",
        )
        .unwrap();
    assert_eq!(
        parsed.providers[&provider_id("p")].models[&model_id("m")].reasoning_replay,
        Some(harutal_core::llm::ReasoningReplayRequirement::ReasoningContent)
    );
}

#[test]
fn model_display_alias_defaults_to_the_wire_id_tail_and_round_trips() {
    let spec = setting_spec("providers.<name>.models.<id>.display_name").unwrap();
    assert_eq!(spec.section, SettingSection::Model);
    assert_eq!(spec.value_type, SettingType::String);
    assert!(spec.user_editable);
    assert_eq!(spec.restart, SettingRestart::Live);
    assert!(
        spec.help.contains("never sent"),
        "help must state the alias stays local: {}",
        spec.help
    );

    let default = ModelConfig::default();
    assert_eq!(
        default.effective_display_name(&model_id("hy4-flash")),
        "hy4-flash"
    );
    assert_eq!(
        default.effective_display_name(&model_id(
            "accounts/fireworks/models/deepseek-v4p1-flash-1214"
        )),
        "deepseek-v4p1-flash-1214",
        "slash-qualified wire ids display their final segment by default"
    );
    assert_eq!(
        default.effective_display_name(&model_id("trailing/")),
        "trailing/"
    );
    let aliased = ModelConfig {
        display_name: "hy4.1 flash".to_owned(),
        ..ModelConfig::default()
    };
    assert_eq!(
        aliased.effective_display_name(&model_id("hy4-flash")),
        "hy4.1 flash"
    );

    let parsed: ConfigV1 = toml::from_str(
        "version = 1\n[providers.p]\nbase_url = \"https://example.com/v1\"\ncredential = \"credential:p\"\n[providers.p.models.hy4-flash]\ndisplay_name = \"hy4.1 flash\"\n",
    )
    .unwrap();
    let model = &parsed.providers[&provider_id("p")].models[&model_id("hy4-flash")];
    assert_eq!(model.display_name, "hy4.1 flash");
    assert_eq!(
        model.effective_display_name(&model_id("hy4-flash")),
        "hy4.1 flash"
    );
    // The alias is display-only and never participates in capability resolution.
    let caps = parsed
        .resolve_model_capabilities(&provider_id("p"), &model_id("hy4-flash"), None)
        .unwrap();
    assert_eq!(caps.context_window.provenance, Provenance::Default);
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
        "limits.shell_priority",
        "limits.max_image_bytes",
        "limits.max_images_per_message",
        "limits.max_message_image_bytes",
        "limits.subagent_tree_max_tokens",
        "limits.subagent_default_max_steps",
        "session_memory.max_value_bytes",
        "session_memory.max_total_bytes",
        "session_memory.max_depth",
        "session_memory.max_keys",
        "session_memory.max_key_chars",
        "session_memory.reminder_soft_ratio",
        "session_memory.reminder_hard_ratio",
        "daemon.tray_icon",
        "providers.<name>.display_name",
        "providers.<name>.base_url",
        "providers.<name>.api",
        "providers.<name>.response_state",
        "providers.<name>.credential",
        "providers.<name>.timeout_ms",
        "providers.<name>.max_retries",
        "providers.<name>.prompt_cache_key",
        "providers.<name>.models.<id>.display_name",
        "providers.<name>.models.<id>.context_window",
        "providers.<name>.models.<id>.max_output_tokens",
        "providers.<name>.models.<id>.tool_calling",
        "providers.<name>.models.<id>.rlm_enabled",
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
        if required == "daemon.tray_icon" {
            assert_eq!(spec.restart, SettingRestart::RestartRequired);
        } else {
            assert_eq!(spec.restart, SettingRestart::Live);
        }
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
    for value in SHELL_PRIORITY_VALUES {
        let text = format!("version = 1\n[limits]\nshell_priority = \"{value}\"\n");
        let _: ConfigV1 = toml::from_str(&text).unwrap();
    }
    for value in REASONING_REPLAY_REQUIREMENT_VALUES {
        let text = format!(
            "version = 1\n[providers.p]\nbase_url = \"https://example.com/v1\"\ncredential = \"credential:p\"\n[providers.p.models.m]\nreasoning_replay = \"{value}\"\n"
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

#[test]
fn rlm_model_toggle_default_override_and_duplicate_display_name_warnings() {
    let parsed: ConfigV1 = toml::from_str(
        r#"
version = 1
[agent]
provider = "fireworks"
model = "accounts/fireworks/models/deepseek-v4"
subagent_provider = "openrouter"
subagent_model = "deepseek/deepseek-v4-fast"

[providers.fireworks]
display_name = "Fireworks"
base_url = "https://api.fireworks.ai/v1"
credential = "credential:fireworks"
[providers.fireworks.models."accounts/fireworks/models/deepseek-v4"]
display_name = "DeepSeek V4"
[providers.fireworks.models."accounts/fireworks/models/expensive"]
display_name = "Expensive"
rlm_enabled = false

[providers.openrouter]
display_name = "OpenRouter"
base_url = "https://openrouter.ai/api/v1"
credential = "credential:openrouter"
[providers.openrouter.models."deepseek/deepseek-v4-fast"]
display_name = "Fast Reviewer"
[providers.openrouter.models."deepseek/deepseek-v4"]
display_name = "DeepSeek V4"
"#,
    )
    .expect("valid RLM routing config");
    parsed.validate().expect("config validates");
    assert!(
        parsed.providers[&provider_id("fireworks")].models
            [&model_id("accounts/fireworks/models/deepseek-v4")]
            .rlm_enabled
    );
    assert!(
        !parsed.providers[&provider_id("fireworks")].models
            [&model_id("accounts/fireworks/models/expensive")]
            .rlm_enabled
    );
    let warnings = parsed.warnings();
    assert!(
        warnings.iter().any(|w| w
            .message
            .contains("duplicate RLM model display name `deepseek v4`")),
        "expected duplicate display-name warning, got {warnings:?}"
    );

    // Selecting an rlm_enabled=false model as default RLM model must NOT block saving Settings
    // (rlm_enabled is a kill-switch); it surfaces a non-fatal warning and fails at spawn time.
    let mut disabled_default = parsed.clone();
    disabled_default.agent.subagent_provider = Some(provider_id("fireworks"));
    disabled_default.agent.subagent_model = Some(model_id("accounts/fireworks/models/expensive"));
    disabled_default
        .validate()
        .expect("rlm_enabled kill-switch never locks Settings save");
    assert!(
        disabled_default.warnings().iter().any(|w| {
            w.path == "agent.subagent_model"
                && w.message.contains("rlm_enabled = false")
                && w.message.contains("Expensive")
        }),
        "expected RLM-disabled default model warning, got {:?}",
        disabled_default.warnings()
    );

    // Half-configured subagent_provider without subagent_model fails validation.
    let mut half_pair = parsed;
    half_pair.agent.subagent_model = None;
    assert_issue_path(&half_pair, "agent.subagent_model");
}
