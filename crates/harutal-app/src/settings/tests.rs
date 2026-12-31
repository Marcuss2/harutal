//! Unit tests for `settings`.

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
        reasoning_replay: Some(harutal_core::llm::ReasoningReplayRequirement::ReasoningContent),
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
    assert_eq!(SettingsTab::ALL.len(), 8);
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
                | (SettingType::OptionalInteger, RowControl::Text { .. })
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
    assert_eq!(agent_model.effective, "(none selected)");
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
    let invalid = "version = 1\n\n[compaction]\nreminder_ratio = 0.90\nhard_push_ratio = 0.50\n";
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
fn shell_priority_is_low_by_default_and_applies_normal_and_reset() {
    let env = TestEnv::new(BASE_CONFIG);
    let mut state = env.open();
    let row = state
        .static_rows(SettingsTab::Limits)
        .into_iter()
        .find(|row| row.schema_path == "limits.shell_priority")
        .expect("shell_priority row");
    assert!(row.editable);
    assert_eq!(row.effective, "low");
    assert_eq!(row.default_text, "low");
    assert_eq!(row.provenance, Provenance::Default);
    assert!(!row.can_reset, "the default has nothing to reset");
    assert!(matches!(
        &row.control,
        RowControl::Enum { options, selected } if options == &vec!["low".to_owned(), "normal".to_owned()] && selected == "low"
    ));
    assert!(
        row.help.contains("nice +10"),
        "the help explains the priority: {}",
        row.help
    );

    assert_eq!(
        state.set_field(
            &["limits", "shell_priority"],
            SettingInput::Text("normal".to_owned()),
        ),
        CommitOutcome::Applied
    );
    assert!(
        env.config_text().contains("shell_priority = \"normal\""),
        "the priority is written to config: {}",
        env.config_text()
    );
    let row = state
        .static_rows(SettingsTab::Limits)
        .into_iter()
        .find(|row| row.schema_path == "limits.shell_priority")
        .expect("shell_priority row");
    assert_eq!(row.effective, "normal");
    assert_eq!(row.provenance, Provenance::User);
    assert!(row.can_reset, "a user override can be reset");
    assert!(matches!(
        &row.control,
        RowControl::Enum { selected, .. } if selected == "normal"
    ));

    let before = env.config_text();
    assert!(matches!(
        state.set_field(
            &["limits", "shell_priority"],
            SettingInput::Text("idle".to_owned()),
        ),
        CommitOutcome::Rejected(message) if message.contains("low or normal")
    ));
    assert_eq!(env.config_text(), before, "a rejected value writes nothing");

    assert_eq!(
        state.reset_field(&["limits", "shell_priority"]),
        CommitOutcome::Applied
    );
    assert!(!env.config_text().contains("shell_priority"));
    let row = state
        .static_rows(SettingsTab::Limits)
        .into_iter()
        .find(|row| row.schema_path == "limits.shell_priority")
        .expect("shell_priority row");
    assert_eq!(row.effective, "low");
    assert_eq!(row.provenance, Provenance::Default);

    assert_eq!(
        state.set_field(
            &["limits", "shell_priority"],
            SettingInput::Text("low".to_owned()),
        ),
        CommitOutcome::Applied
    );
    assert!(env.config_text().contains("shell_priority = \"low\""));
}

#[test]
fn subagent_tree_max_tokens_row_commit_clear_reset_and_validation() {
    let env = TestEnv::new(BASE_CONFIG);
    let mut state = env.open();
    let find_row = |state: &SettingsState, path: &str| {
        state
            .static_rows(SettingsTab::Limits)
            .into_iter()
            .find(|row| row.path == path)
            .unwrap_or_else(|| panic!("missing limits row {path}"))
    };

    let steps = find_row(&state, "limits.subagent_default_max_steps");
    assert_eq!(steps.effective, "80");
    assert_eq!(steps.provenance, Provenance::Default);
    assert!(matches!(
        steps.control,
        RowControl::Integer { value: 80, .. }
    ));
    assert_eq!(state.config().limits.subagent_default_max_steps.get(), 80);

    let row = find_row(&state, "limits.subagent_tree_max_tokens");
    assert_eq!(row.value_type, SettingType::OptionalInteger);
    assert!(row.editable);
    assert!(row.enabled);
    assert_eq!(row.effective, "unlimited");
    assert_eq!(row.default_text, "not set");
    assert_eq!(row.provenance, Provenance::Default);
    assert!(!row.can_reset);
    assert!(matches!(
        &row.control,
        RowControl::Text { value, multiline: false } if value.is_empty()
    ));

    assert_eq!(
        state.set_field(
            &["limits", "subagent_tree_max_tokens"],
            SettingInput::Text("250000".to_owned()),
        ),
        CommitOutcome::Applied
    );
    assert_eq!(
        state.config().limits.subagent_tree_max_tokens,
        NonZeroU64::new(250_000)
    );
    assert!(
        env.config_text()
            .contains("subagent_tree_max_tokens = 250000"),
        "the cap is persisted to TOML: {}",
        env.config_text()
    );
    let row = find_row(&state, "limits.subagent_tree_max_tokens");
    assert_eq!(row.effective, "250000");
    assert_eq!(row.provenance, Provenance::User);
    assert!(row.can_reset);
    assert!(matches!(
        &row.control,
        RowControl::Text { value, multiline: false } if value == "250000"
    ));

    for invalid in ["0", "-1", "abc"] {
        let before_toml = env.config_text();
        let outcome = state.set_field(
            &["limits", "subagent_tree_max_tokens"],
            SettingInput::Text(invalid.to_owned()),
        );
        assert!(
            matches!(
                &outcome,
                CommitOutcome::Rejected(message)
                    if message.contains("must be a positive integer or empty (unlimited)")
            ),
            "input {invalid:?} should be rejected, got {outcome:?}"
        );
        assert_eq!(env.config_text(), before_toml);
        assert_eq!(
            state.config().limits.subagent_tree_max_tokens,
            NonZeroU64::new(250_000)
        );
    }

    assert_eq!(
        state.set_field(
            &["limits", "subagent_tree_max_tokens"],
            SettingInput::Text("   ".to_owned()),
        ),
        CommitOutcome::Applied
    );
    assert_eq!(state.config().limits.subagent_tree_max_tokens, None);
    assert!(!env.config_text().contains("subagent_tree_max_tokens"));
    let row = find_row(&state, "limits.subagent_tree_max_tokens");
    assert_eq!(row.effective, "unlimited");
    assert_eq!(row.provenance, Provenance::Default);
    assert!(matches!(
        &row.control,
        RowControl::Text { value, multiline: false } if value.is_empty()
    ));

    assert_eq!(
        state.set_text_field(&["limits", "subagent_tree_max_tokens"], "300000"),
        CommitOutcome::Applied
    );
    assert_eq!(
        state.config().limits.subagent_tree_max_tokens,
        NonZeroU64::new(300_000)
    );
    assert_eq!(
        find_row(&state, "limits.subagent_tree_max_tokens").provenance,
        Provenance::User
    );

    assert_eq!(
        state.reset_field(&["limits", "subagent_tree_max_tokens"]),
        CommitOutcome::Applied
    );
    assert_eq!(state.config().limits.subagent_tree_max_tokens, None);
    assert!(!env.config_text().contains("subagent_tree_max_tokens"));
    let row = find_row(&state, "limits.subagent_tree_max_tokens");
    assert_eq!(row.effective, "unlimited");
    assert_eq!(row.provenance, Provenance::Default);
    assert!(!row.can_reset);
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
    let warning = row.warning.as_deref().expect("autodetect warning");
    assert!(
        warning.contains("falls back to stateless") && warning.contains("preflight probe"),
        "autodetect explains the probe and fallback before any detection exists: {warning}"
    );
    assert!(
        warning.contains("retention"),
        "autodetect states the retention caveat before the first send: {warning}"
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
    assert!(note(&state).contains("preflight probe"));
    let detected = r#"{"version":2,"providers":{"openai":{"base_url":"https://api.openai.com/v1","api":"responses","models":{"gpt-5.2":{"resolved_response_state":"stateless","detected_at_unix_secs":1}}}}}"#;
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
    let detected = r#"{"version":2,"providers":{"openai":{"base_url":"https://api.openai.com/v1","api":"responses","models":{"gpt-5.2":{"resolved_response_state":"stateless","detected_at_unix_secs":1}}}}}"#;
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
    assert!(
        warning.contains("did not validate")
            && warning.contains("stateless")
            && warning.contains("store: false"),
        "after fallback the setting says requests are stateless: {warning}"
    );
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
    let detected_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let detected = format!(
        r#"{{"version":2,"providers":{{"openai":{{"base_url":"https://api.openai.com/v1","api":"responses","models":{{"gpt-5.2":{{"resolved_response_state":"stateful","detected_at_unix_secs":{detected_at}}}}}}}}}}}"#
    );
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
        display
            .warnings
            .iter()
            .any(|warning| matches!(warning, CredentialWarning::FallbackFileUnencrypted { .. }))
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
    assert_eq!(display.save_destination, Some(SaveDestination::Keychain));
    assert!(display.masked.contains("5678"));
    assert!(!display.masked.contains("sk-second-secret-5678"));
    assert!(!format!("{display:?}").contains("sk-second-secret-5678"));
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
fn set_agent_model_switches_provider_and_model_atomically() {
    let env = TestEnv::new(BASE_CONFIG);
    let mut state = env.open();
    let other = NewProviderDraft {
        id: "other".to_owned(),
        display_name: "Other".to_owned(),
        base_url: "https://other.example.com/v1".to_owned(),
        api: "responses".to_owned(),
        response_state: "stateless".to_owned(),
        ..NewProviderDraft::default()
    };
    assert_eq!(state.add_provider(&other), CommitOutcome::Applied);
    assert_eq!(
        state.add_model("other", "vision-model"),
        CommitOutcome::Applied
    );
    let _ = state.take_applied_configs();
    state.set_mid_session(true);
    let before = env.config_text();
    let outcome = state.set_agent_model("other", "vision-model");
    assert_eq!(
        outcome,
        CommitOutcome::Pending(ConfirmationKind::MidSessionSwitch)
    );
    assert!(
        state
            .confirmation_reasons()
            .contains(&MidSessionReason::ProviderChanged)
    );
    assert!(
        state
            .confirmation_reasons()
            .contains(&MidSessionReason::ModelChanged)
    );
    assert_eq!(
        env.config_text(),
        before,
        "nothing is written before confirmation"
    );
    assert_eq!(state.confirm_pending(), CommitOutcome::Applied);
    let applied = state.take_applied_configs();
    assert_eq!(applied.len(), 1, "one atomic snapshot is queued");
    assert_eq!(applied[0].agent.provider.as_ref(), "other");
    assert_eq!(
        applied[0].agent.model.as_ref().map(AsRef::as_ref),
        Some("vision-model")
    );
    let text = env.config_text();
    assert!(text.contains("provider = \"other\""));
    assert!(text.contains("model = \"vision-model\""));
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
    assert_eq!(
        applied[0].agent.model.as_ref().map(AsRef::as_ref),
        Some("gpt-5.3")
    );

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
fn budget_preview_reports_provenance_remaining_input_and_collapsed_tiers() {
    let env = TestEnv::new(BASE_CONFIG);
    let mut state = env.open();

    // Unknown model metadata: fallback window/output and default requested reserve.
    let preview = state.compaction_preview();
    assert_eq!(preview.context_window, 1_000_000);
    assert_eq!(preview.context_window_provenance, Provenance::Default);
    assert_eq!(preview.max_output_tokens, 128_000);
    assert_eq!(preview.max_output_tokens_provenance, Provenance::Default);
    assert_eq!(preview.requested_output_limit, 128_000);
    assert_eq!(
        preview.requested_output_limit_provenance,
        Provenance::Default
    );
    assert_eq!(preview.output_limit, 128_000);
    assert_eq!(preview.output_limit_provenance, Provenance::Default);
    assert!(!preview.output_limit_clamped);
    assert_eq!(preview.remaining_input_tokens(), 869_952);
    assert!(preview.capped_tiers.is_empty());
    assert!(preview.recovery_hint().is_none());

    // Discovered lower max output clamps the reserve and changes provenance.
    state.discovered.insert(
        ProviderId::try_new("openai".to_owned()).unwrap(),
        vec![DiscoveredModel {
            id: ModelId::try_new("gpt-5.2".to_owned()).unwrap(),
            context_window: Some(NonZeroU64::new(131_072).unwrap()),
            max_output_tokens: Some(NonZeroU64::new(8_192).unwrap()),
            tool_calling: Some(true),
            image_input: None,
            reasoning: None,
            reasoning_replay: None,
        }],
    );
    let preview = state.compaction_preview();
    assert_eq!(preview.context_window, 131_072);
    assert_eq!(preview.context_window_provenance, Provenance::Discovered);
    assert_eq!(preview.max_output_tokens, 8_192);
    assert_eq!(preview.max_output_tokens_provenance, Provenance::Discovered);
    assert_eq!(preview.requested_output_limit, 128_000);
    assert_eq!(preview.output_limit, 8_192);
    assert_eq!(preview.output_limit_provenance, Provenance::Discovered);
    assert!(preview.output_limit_clamped);
    assert_eq!(preview.remaining_input_tokens(), 120_832);
    assert!(preview.capped_tiers.is_empty());

    // Explicit user overrides win over discovery and keep user provenance.
    assert_eq!(
        state.set_field(
            &[
                "providers",
                "openai",
                "models",
                "gpt-5.2",
                "max_output_tokens"
            ],
            SettingInput::Integer(4_096),
        ),
        CommitOutcome::Applied
    );
    let preview = state.compaction_preview();
    assert_eq!(preview.max_output_tokens, 4_096);
    assert_eq!(preview.max_output_tokens_provenance, Provenance::User);
    assert_eq!(preview.output_limit, 4_096);
    assert_eq!(preview.output_limit_provenance, Provenance::User);
    assert_eq!(preview.remaining_input_tokens(), 131_072 - 4_096 - 2_048);

    // A zero-budget window collapses all four tiers and exposes a recovery path.
    let zero_env = TestEnv::new(
        r#"version = 1

[agent]
provider = "openai"
model = "gpt-5.2"

[providers.openai]
display_name = "OpenAI"
base_url = "https://api.openai.com/v1"
api = "responses"
response_state = "stateless"
credential = "credential:openai"

[providers.openai.models."gpt-5.2"]
context_window = 32768
"#,
    );
    let mut state = zero_env.open();
    let preview = state.compaction_preview();
    assert_eq!(preview.context_window, 32_768);
    assert_eq!(preview.context_window_provenance, Provenance::User);
    assert_eq!(preview.max_output_tokens, 128_000);
    assert_eq!(preview.max_output_tokens_provenance, Provenance::Default);
    assert_eq!(preview.output_limit, 128_000);
    assert_eq!(preview.remaining_input_tokens(), 0);
    assert!(preview.has_zero_input());
    assert_eq!(
        preview.capped_tiers,
        vec![
            CompactionTier::Soft,
            CompactionTier::Hard,
            CompactionTier::Enforced,
            CompactionTier::Complete,
        ]
    );
    assert!(preview.warnings.iter().any(|warning| matches!(
        warning,
        CompactionWarning::OutputLimitExceedsInputBudget { .. }
    )));
    let hint = preview.recovery_hint().unwrap();
    assert!(hint.contains("agent.output_limit_tokens"), "{hint}");
    assert!(hint.contains("context_window"), "{hint}");
    assert!(hint.contains("not blocked"), "{hint}");

    // Correcting the reserve in Settings updates the preview without a restart.
    assert_eq!(
        state.set_field(
            &["agent", "output_limit_tokens"],
            SettingInput::Integer(8_192),
        ),
        CommitOutcome::Applied
    );
    let preview = state.compaction_preview();
    assert_eq!(preview.requested_output_limit, 8_192);
    assert_eq!(preview.requested_output_limit_provenance, Provenance::User);
    assert_eq!(preview.output_limit, 8_192);
    assert_eq!(preview.output_limit_provenance, Provenance::User);
    assert!(!preview.output_limit_clamped);
    assert_eq!(preview.remaining_input_tokens(), 32_768 - 8_192 - 2_048);
    assert_eq!(preview.capped_tiers, vec![CompactionTier::Complete]);
    assert!(preview.recovery_hint().is_none());
}

#[test]
fn budget_preview_matches_header_and_context_statistics_after_switching_models() {
    let config = r#"version = 1

[agent]
provider = "openai"
model = "large"

[providers.openai]
display_name = "OpenAI"
base_url = "https://api.openai.com/v1"
api = "responses"
response_state = "stateless"
credential = "credential:openai"

[providers.openai.models.small]
context_window = 131072
max_output_tokens = 8192
"#;
    let env = TestEnv::new(config);
    let mut state = env.open();

    let check = |state: &SettingsState| {
        let preview = state.compaction_preview();
        let config = state.config();
        let discovered = config
            .agent
            .model
            .as_ref()
            .and_then(|model| state.discovered_for(&config.agent.provider, model));
        let capabilities = config
            .resolve_agent_capabilities(discovered)
            .unwrap_or_else(|_| ModelCapabilities::conservative_fallback());
        let summary = crate::view_model::ConfigSummary::from_config(config, &capabilities).unwrap();
        let budget = summary.context_budget();
        assert_eq!(preview.context_window, summary.context_window.get());
        assert_eq!(preview.output_limit, summary.output_limit_tokens.get());
        assert_eq!(
            preview.remaining_input_tokens(),
            budget
                .policy
                .effective_input_budget(budget.context_window, budget.output_limit_tokens)
        );
    };

    // Unknown model: fallback window/output.
    let preview = state.compaction_preview();
    assert_eq!(preview.context_window, 1_000_000);
    assert_eq!(preview.output_limit, 128_000);
    assert_eq!(preview.remaining_input_tokens(), 869_952);
    check(&state);

    // Switch to the configured smaller model; every surface recomputes from its limits.
    assert_eq!(
        state.set_field(&["agent", "model"], SettingInput::Text("small".to_owned())),
        CommitOutcome::Applied
    );
    let preview = state.compaction_preview();
    assert_eq!(preview.context_window, 131_072);
    assert_eq!(preview.max_output_tokens, 8_192);
    assert_eq!(preview.output_limit, 8_192);
    assert_eq!(preview.remaining_input_tokens(), 120_832);
    check(&state);

    // Switch back and confirm no stale budget remains.
    assert_eq!(
        state.set_field(&["agent", "model"], SettingInput::Text("large".to_owned())),
        CommitOutcome::Applied
    );
    let preview = state.compaction_preview();
    assert_eq!(preview.context_window, 1_000_000);
    assert_eq!(preview.remaining_input_tokens(), 869_952);
    check(&state);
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
    assert_eq!(rows.len(), 18);
    for row in &rows {
        let text = format!(
            "{} {} {} {:?}",
            row.schema_path, row.label, row.help, row.control
        );
        assert!(!text.contains("image_token"));
        assert!(!text.to_lowercase().contains("estimate"));
        assert!(row.editable);
        if row.schema_path == "limits.shell_priority"
            || row.schema_path == "limits.worktree_cargo_target"
        {
            assert!(
                matches!(row.control, RowControl::Enum { .. }),
                "{} is an enum control",
                row.schema_path
            );
        } else if row.schema_path == "limits.subagent_tree_max_tokens" {
            assert!(matches!(row.control, RowControl::Text { .. }));
        } else {
            assert!(matches!(row.control, RowControl::Integer { .. }));
        }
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
    assert_eq!(about.license, "GPL-3.0-only");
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
        "reasoning_content"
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
fn reasoning_replay_requirement_round_trips_through_settings() {
    let env = TestEnv::new(BASE_CONFIG);
    env.keychain.insert_raw("openai", "sk-test-1234");
    let mut state = env.open();
    assert_eq!(state.add_model("openai", "gpt-5.4"), CommitOutcome::Applied);
    assert_eq!(
        state.set_field(
            &[
                "providers",
                "openai",
                "models",
                "gpt-5.4",
                "reasoning_replay",
            ],
            SettingInput::Text("reasoning_content".to_owned()),
        ),
        CommitOutcome::Applied
    );
    assert!(
        env.config_text()
            .contains("reasoning_replay = \"reasoning_content\"")
    );
    let rows = state.model_rows("openai", "gpt-5.4");
    let row = rows
        .iter()
        .find(|row| row.schema_path == "providers.<name>.models.<id>.reasoning_replay")
        .unwrap();
    assert_eq!(row.effective, "reasoning_content");
    assert_eq!(row.provenance, Provenance::User);
    assert!(
        matches!(&row.control, RowControl::Enum { options, selected } if selected == "reasoning_content" && options.contains(&"tool_call_signature".to_owned()))
    );
    let before = env.config_text();
    assert!(matches!(
        state.set_field(
            &[
                "providers",
                "openai",
                "models",
                "gpt-5.4",
                "reasoning_replay",
            ],
            SettingInput::Text("bogus".to_owned()),
        ),
        CommitOutcome::Rejected(_)
    ));
    assert_eq!(env.config_text(), before);
    assert_eq!(
        state.reset_field(&[
            "providers",
            "openai",
            "models",
            "gpt-5.4",
            "reasoning_replay",
        ]),
        CommitOutcome::Applied
    );
}

#[test]
fn model_display_alias_round_trips_and_drives_the_model_list() {
    let env = TestEnv::new(BASE_CONFIG);
    let mut state = env.open();
    assert_eq!(
        state.add_model("openai", "hy4-flash"),
        CommitOutcome::Applied
    );
    let summary = state
        .models_for_provider("openai")
        .into_iter()
        .find(|model| model.id.as_ref() == "hy4-flash")
        .unwrap();
    assert_eq!(
        summary.display_name, "hy4-flash",
        "without an alias the model shows its wire id"
    );
    let row = |state: &SettingsState| {
        state
            .model_rows("openai", "hy4-flash")
            .into_iter()
            .find(|row| row.schema_path == "providers.<name>.models.<id>.display_name")
            .unwrap()
    };
    let alias_row = row(&state);
    assert_eq!(alias_row.provenance, Provenance::Default);
    assert_eq!(alias_row.effective, "hy4-flash");
    assert_eq!(alias_row.default_text, "last model id segment (computed)");
    assert!(alias_row.editable);
    assert!(!alias_row.can_reset);
    assert!(matches!(
        &alias_row.control,
        RowControl::Text { value, multiline: false } if value.is_empty()
    ));

    assert_eq!(
        state.set_text_field(
            &["providers", "openai", "models", "hy4-flash", "display_name",],
            "hy4.1 flash",
        ),
        CommitOutcome::Applied
    );
    assert!(env.config_text().contains("display_name = \"hy4.1 flash\""));
    let alias_row = row(&state);
    assert_eq!(alias_row.provenance, Provenance::User);
    assert_eq!(alias_row.effective, "hy4.1 flash");
    assert!(alias_row.can_reset);
    let summary = state
        .models_for_provider("openai")
        .into_iter()
        .find(|model| model.id.as_ref() == "hy4-flash")
        .unwrap();
    assert_eq!(summary.display_name, "hy4.1 flash");
    assert_eq!(
        summary.id.as_ref(),
        "hy4-flash",
        "the alias never rewrites the wire model id"
    );

    // Clearing the field removes the override and restores the derived default.
    assert_eq!(
        state.set_text_field(
            &["providers", "openai", "models", "hy4-flash", "display_name",],
            "   ",
        ),
        CommitOutcome::Applied
    );
    assert!(!env.config_text().contains("hy4.1 flash"));
    let alias_row = row(&state);
    assert_eq!(alias_row.provenance, Provenance::Default);
    assert_eq!(alias_row.effective, "hy4-flash");

    // Slash-qualified wire ids fall back to their final segment without any alias.
    let long_id = "accounts/fireworks/models/deepseek-v4p1-flash-1214";
    assert_eq!(state.add_model("openai", long_id), CommitOutcome::Applied);
    let summary = state
        .models_for_provider("openai")
        .into_iter()
        .find(|model| model.id.as_ref() == long_id)
        .unwrap();
    assert_eq!(summary.display_name, "deepseek-v4p1-flash-1214");
    assert_eq!(
        state.reset_field(&["providers", "openai", "models", long_id, "display_name",]),
        CommitOutcome::Unchanged,
        "nothing to reset while the alias is already the default"
    );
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
    state.select_tab(SettingsTab::Models);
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
fn models_tab_shows_display_aliases_and_keeps_header_status_inside_its_slot() {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;

    let env = TestEnv::new(BASE_CONFIG);
    env.keychain.insert_raw("openai", "sk-test-1234");
    let mut state = env.open();
    let long_id = "accounts/fireworks/models/deepseek-v4p1-flash-1214";
    assert_eq!(state.add_model("openai", long_id), CommitOutcome::Applied);
    assert_eq!(
        state.set_text_field(
            &["providers", "openai", "models", long_id, "display_name"],
            "DeepSeek V4.1 Flash",
        ),
        CommitOutcome::Applied
    );
    state.select_tab(SettingsTab::Models);
    state.select_model(long_id);
    let job = state.prepare_model_refresh("openai").unwrap();
    let discovered: Vec<DiscoveredModel> = (0..42)
        .map(|index| {
            let mut model = discovered_gpt52(1_000_000);
            model.id = ModelId::try_new(format!("provider-model-{index}")).unwrap();
            model
        })
        .collect();
    assert!(state.finish_model_refresh(job.generation(), Ok(discovered)));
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
    harness.step();
    assert!(
        harness
            .query_all_by_label("DeepSeek V4.1 Flash")
            .next()
            .is_some(),
        "the model card header shows the local display alias"
    );
    assert!(harness.query_by_label("Display name").is_some());
    assert!(harness.query_by_label("Wire model id").is_some());
    assert!(
        harness.query_all_by_label(long_id).next().is_some(),
        "the expanded card still shows the exact wire model id"
    );
    let status = harness
        .query_by_label("Discovered 42 model(s)")
        .expect("refresh status renders inside the Models header");
    let refresh = harness
        .query_by_label("Refresh models")
        .expect("Refresh models button renders");
    assert!(
        status.rect().right() <= refresh.rect().left() + 1.0,
        "header status must not run under the Refresh models button: status={:?}, refresh={:?}",
        status.rect(),
        refresh.rect()
    );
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
fn daemon_tray_icon_defaults_true_round_trips_with_provenance_and_reset() {
    let env = TestEnv::new(BASE_CONFIG);
    let mut state = env.open();
    let row = state
        .static_rows(SettingsTab::Daemon)
        .into_iter()
        .find(|row| row.schema_path == "daemon.tray_icon")
        .expect("daemon.tray_icon row");
    assert!(row.editable);
    assert_eq!(row.effective, "enabled");
    assert_eq!(row.provenance, Provenance::Default);
    assert!(matches!(row.control, RowControl::Bool { value: true }));

    assert_eq!(
        state.set_field(&["daemon", "tray_icon"], SettingInput::Bool(false)),
        CommitOutcome::Applied
    );
    assert!(env.config_text().contains("tray_icon = false"));
    let row = state
        .static_rows(SettingsTab::Daemon)
        .into_iter()
        .find(|row| row.schema_path == "daemon.tray_icon")
        .expect("daemon.tray_icon row");
    assert_eq!(row.effective, "disabled");
    assert_eq!(row.provenance, Provenance::User);
    assert!(row.can_reset);
    assert!(matches!(row.control, RowControl::Bool { value: false }));

    assert_eq!(
        state.reset_field(&["daemon", "tray_icon"]),
        CommitOutcome::Applied
    );
    let row = state
        .static_rows(SettingsTab::Daemon)
        .into_iter()
        .find(|row| row.schema_path == "daemon.tray_icon")
        .expect("daemon.tray_icon row");
    assert_eq!(row.effective, "enabled");
    assert_eq!(row.provenance, Provenance::Default);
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
        api_key: SecretDraft::new("sk-fireworks-test-9999"),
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

    state.select_tab(SettingsTab::Providers);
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

#[test]
fn reasoning_toggle_hides_levels_when_off_and_seeds_starter_levels_when_toggled_on() {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;

    let env = TestEnv::new(BASE_CONFIG);
    let mut state = env.open();
    state.select_tab(SettingsTab::Models);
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
        harness.query_by_label("Add level").is_none(),
        "levels editor must stay hidden when reasoning is toggled off"
    );
    assert!(
        harness
            .query_by_label_contains("reasoning levels must not be empty")
            .is_none(),
        "no empty-levels error while reasoning is off"
    );

    harness
        .get_by_label("Reasoning supported")
        .click_accesskit();
    harness.step();
    harness.step();
    assert!(
        harness.query_by_label("Add level").is_some(),
        "toggling reasoning ON seeds starter levels and opens the levels list"
    );
    let rows = harness.state().model_rows("openai", "gpt-5.2");
    let levels = rows
        .iter()
        .find(|row| row.schema_path.ends_with(".reasoning.levels"))
        .unwrap();
    assert_eq!(levels.effective, "low, medium, high");

    harness
        .get_by_label("Reasoning supported")
        .click_accesskit();
    harness.step();
    harness.step();
    assert!(
        harness.query_by_label("Add level").is_none(),
        "toggling reasoning back OFF hides the levels list cleanly"
    );
}

#[test]
fn rlm_model_toggle_and_default_rlm_model_round_trip_through_settings() {
    let env = TestEnv::new(
        r#"version = 1

[agent]
provider = "openai"
model = "gpt-5.2"

[providers.openai]
display_name = "OpenAI"
base_url = "https://api.openai.com/v1"
api = "responses"
response_state = "stateless"
credential = "credential:openai"

[providers.openai.models."gpt-5.2"]
display_name = "Main"

[providers.openai.models."gpt-5.2-mini"]
display_name = "Mini"
"#,
    );
    let mut state = env.open();

    // Select Mini as the default RLM subagent model.
    assert_eq!(
        state.set_field(
            &["agent", "subagent_model"],
            SettingInput::Text("gpt-5.2-mini".to_owned()),
        ),
        CommitOutcome::Applied
    );
    assert_eq!(
        state
            .config()
            .agent
            .subagent_model
            .as_ref()
            .map(AsRef::as_ref),
        Some("gpt-5.2-mini")
    );
    assert_eq!(
        state
            .config()
            .agent
            .subagent_provider
            .as_ref()
            .map(AsRef::as_ref),
        Some("openai")
    );

    // Toggle rlm_enabled off on gpt-5.2 (not the default RLM model).
    assert_eq!(
        state.set_field(
            &["providers", "openai", "models", "gpt-5.2", "rlm_enabled"],
            SettingInput::Bool(false),
        ),
        CommitOutcome::Applied
    );
    assert!(
        !state.config().providers[&ProviderId::try_new("openai".to_owned()).unwrap()].models
            [&ModelId::try_new("gpt-5.2".to_owned()).unwrap()]
            .rlm_enabled
    );

    // Clearing default RLM model resets back to Same as main agent.
    assert_eq!(
        state.set_field(
            &["agent", "subagent_model"],
            SettingInput::Text(String::new())
        ),
        CommitOutcome::Applied
    );
    assert!(state.config().agent.subagent_model.is_none());
    assert!(state.config().agent.subagent_provider.is_none());
}

#[test]
fn disabling_rlm_enabled_on_default_subagent_model_warns_without_blocking_save() {
    let env = TestEnv::new(
        r#"version = 1

[agent]
provider = "openai"
model = "gpt-5.2"
subagent_provider = "openai"
subagent_model = "gpt-5.2-mini"

[providers.openai]
display_name = "OpenAI"
base_url = "https://api.openai.com/v1"
api = "responses"
response_state = "stateless"
credential = "credential:openai"

[providers.openai.models."gpt-5.2"]
display_name = "Main"

[providers.openai.models."gpt-5.2-mini"]
display_name = "Mini"
"#,
    );
    let mut state = env.open();
    assert!(
        state
            .diagnostics()
            .iter()
            .all(|d| d.path != "agent.subagent_model"),
        "no RLM-disabled warning initially: {:?}",
        state.diagnostics()
    );

    assert_eq!(
        state.set_field(
            &[
                "providers",
                "openai",
                "models",
                "gpt-5.2-mini",
                "rlm_enabled"
            ],
            SettingInput::Bool(false),
        ),
        CommitOutcome::Applied
    );
    assert_eq!(
        state
            .config()
            .agent
            .subagent_model
            .as_ref()
            .map(AsRef::as_ref),
        Some("gpt-5.2-mini"),
        "subagent_model is preserved when its rlm_enabled safety toggle is turned off"
    );
    assert!(
        state.diagnostics().iter().any(|d| {
            d.path == "agent.subagent_model" && d.message.contains("rlm_enabled = false")
        }),
        "expected non-fatal diagnostic after disabling rlm_enabled: {:?}",
        state.diagnostics()
    );

    // Re-enabling rlm_enabled clears the non-fatal diagnostic.
    assert_eq!(
        state.set_field(
            &[
                "providers",
                "openai",
                "models",
                "gpt-5.2-mini",
                "rlm_enabled"
            ],
            SettingInput::Bool(true),
        ),
        CommitOutcome::Applied
    );
    assert!(
        state
            .diagnostics()
            .iter()
            .all(|d| d.path != "agent.subagent_model"),
        "RLM-disabled warning cleared after re-enabling: {:?}",
        state.diagnostics()
    );
}
