//! Comment-preserving atomic TOML configuration storage.
//!
//! Reads validate the typed v1 schema, surface unknown keys as diagnostics, and preserve them
//! across writes. Writes use `toml_edit` so comments and key order survive, and are committed
//! atomically (temporary file in the same directory, `fsync`, rename, directory `fsync`). A file
//! with a newer `version` opens read-only with a typed error and is never overwritten.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use harutal_core::llm::Provenance;
use toml_edit::{DocumentMut, Item, Table, TableLike, Value};

use crate::schema::{CONFIG_VERSION, ConfigDiagnostic, ConfigError, ConfigIssue, ConfigV1};
use crate::xdg::XdgRoots;

const ROOT_KEYS: &[&str] = &[
    "version",
    "agent",
    "permissions",
    "compaction",
    "limits",
    "daemon",
    "skills",
    "providers",
];
const SKILLS_KEYS: &[&str] = &[
    "agent_authoring",
    "extra_paths",
    "disabled",
    "locked",
    "repos",
];
const SKILL_REPO_KEYS: &[&str] = &["id", "url", "label", "pinned_sha"];
const AGENT_KEYS: &[&str] = &[
    "provider",
    "model",
    "reasoning",
    "system_prompt",
    "output_limit_tokens",
    "max_steps_per_turn",
    "subagents_enabled",
    "ast_tools_enabled",
    "subagent_provider",
    "subagent_model",
    "subagent_reasoning",
];
const PERMISSIONS_KEYS: &[&str] = &["mode"];
const COMPACTION_KEYS: &[&str] = &[
    "auto",
    "reminder_ratio",
    "hard_push_ratio",
    "enforce_ratio",
    "complete_ratio",
    "retain_ratio",
    "safety_margin_tokens",
    "max_summary_chars",
];
const LIMITS_KEYS: &[&str] = &[
    "program_timeout_ms",
    "max_timeout_ms",
    "max_output_bytes",
    "max_memory_mb",
    "max_tool_calls",
    "shell_timeout_ms",
    "max_shell_output_bytes",
    "shell_priority",
    "max_image_bytes",
    "max_images_per_message",
    "max_message_image_bytes",
    "subagent_max_depth",
    "subagent_max_active",
    "swarm_max_autonomous_hops",
    "subagent_max_data_bytes",
    "subagent_tree_max_tokens",
    "subagent_default_max_steps",
    "worktree_cargo_target",
];
const DAEMON_KEYS: &[&str] = &["tray_icon"];
const PROVIDER_KEYS: &[&str] = &[
    "display_name",
    "base_url",
    "api",
    "response_state",
    "credential",
    "timeout_ms",
    "max_retries",
    "models",
];
const MODEL_KEYS: &[&str] = &[
    "display_name",
    "context_window",
    "max_output_tokens",
    "tool_calling",
    "rlm_enabled",
    "max_concurrent_requests",
    "image_input",
    "reasoning_replay",
    "reasoning",
];
const REASONING_KEYS: &[&str] = &["supported", "levels", "default"];

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A validated configuration loaded from disk together with its source document and diagnostics.
#[derive(Debug, Clone)]
pub struct LoadedConfig {
    config: ConfigV1,
    diagnostics: Vec<ConfigDiagnostic>,
    document: DocumentMut,
    path: PathBuf,
    exists: bool,
}

impl LoadedConfig {
    /// Returns the typed validated configuration.
    #[must_use]
    pub fn config(&self) -> &ConfigV1 {
        &self.config
    }

    /// Consumes the loaded configuration and returns the typed model.
    #[must_use]
    pub fn into_config(self) -> ConfigV1 {
        self.config
    }

    /// Returns non-fatal diagnostics (unknown keys and warnings).
    #[must_use]
    pub fn diagnostics(&self) -> &[ConfigDiagnostic] {
        &self.diagnostics
    }

    /// Returns the comment-preserving TOML document exactly as loaded.
    #[must_use]
    pub fn document(&self) -> &DocumentMut {
        &self.document
    }

    /// Returns the configuration file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns whether the configuration file existed on disk.
    #[must_use]
    pub fn exists(&self) -> bool {
        self.exists
    }

    /// Returns whether the user document explicitly sets the dotted path.
    #[must_use]
    pub fn has_user_key(&self, segments: &[&str]) -> bool {
        self.exists && lookup_item(&self.document, segments).is_some()
    }

    /// Returns the provenance of a setting: `user` when the key is present in the user document,
    /// otherwise `default`. Model capability resolution additionally considers discovered
    /// metadata through [`crate::schema::resolve_model_capabilities`].
    #[must_use]
    pub fn provenance(&self, segments: &[&str]) -> Provenance {
        if self.has_user_key(segments) {
            Provenance::User
        } else {
            Provenance::Default
        }
    }

    /// Resolves model capabilities using user overrides in this document and optional discovered
    /// metadata (`default < discovered < user`).
    ///
    /// # Errors
    ///
    /// Returns a validation error when the provider is missing, the resolved tool capability is
    /// false, or the selected reasoning level is unsupported.
    pub fn resolve_agent_capabilities(
        &self,
        discovered: Option<&harutal_core::llm::DiscoveredModel>,
    ) -> Result<harutal_core::llm::ModelCapabilities, ConfigError> {
        self.config.resolve_agent_capabilities(discovered)
    }
}

/// Path-based configuration store.
#[derive(Debug, Clone)]
pub struct ConfigStore {
    path: PathBuf,
}

impl ConfigStore {
    /// Creates a store rooted at an explicit `config.toml` path.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Creates a store at `$XDG_CONFIG_HOME/harutal/config.toml`.
    #[must_use]
    pub fn from_roots(roots: &XdgRoots) -> Self {
        Self::new(roots.config_file())
    }

    /// Returns the configuration file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Loads and validates the configuration.
    ///
    /// A missing file yields the built-in defaults with no user document. Unknown keys are
    /// reported through [`LoadedConfig::diagnostics`]. A file whose `version` is greater than 1
    /// returns [`ConfigError::UnsupportedVersion`] so the caller can open it read-only.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] for I/O failures, invalid TOML, missing/invalid/unsupported
    /// versions, or schema validation failures.
    pub fn load(&self) -> Result<LoadedConfig, ConfigError> {
        match self.read_document()? {
            Some(document) => self.finish_load(document, true),
            None => Ok(LoadedConfig {
                config: ConfigV1::default(),
                diagnostics: Vec::new(),
                document: DocumentMut::new(),
                path: self.path.clone(),
                exists: false,
            }),
        }
    }

    /// Validates and atomically writes a complete typed configuration, preserving existing
    /// comments, key order, and unknown keys.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] when validation fails, the existing file has an unsupported
    /// version, or the atomic write fails. On failure the original file is left intact.
    pub fn save(&self, config: &ConfigV1) -> Result<(), ConfigError> {
        config.validate()?;
        let existing = self.read_document()?;
        let mut document = existing.unwrap_or_default();
        let desired = serialize_document(config)?;
        merge_document(&mut document, &desired);
        let text = document.to_string();
        let parsed = parse_config_text(&text)?;
        parsed.validate()?;
        write_atomic(&self.path, &text)
    }

    /// Applies a targeted comment-preserving edit to the TOML document, validates the result, and
    /// writes it atomically.
    ///
    /// The closure receives the editable document; if it returns an error or the edited document
    /// fails validation, nothing is written and the original file is untouched.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] for I/O, parse, version, validation, or closure errors.
    pub fn edit(
        &self,
        edit: impl FnOnce(&mut DocumentMut) -> Result<(), ConfigError>,
    ) -> Result<LoadedConfig, ConfigError> {
        let existing = self.read_document()?;
        let existed = existing.is_some();
        let mut document = existing.unwrap_or_default();
        edit(&mut document)?;
        if !existed && !document.contains_key("version") {
            document.insert(
                "version",
                Item::Value(Value::from(i64::from(CONFIG_VERSION))),
            );
        }
        check_version(&document)?;
        let text = document.to_string();
        let config = parse_config_text(&text)?;
        config.validate()?;
        let diagnostics = collect_diagnostics(&document, &config);
        write_atomic(&self.path, &text)?;
        Ok(LoadedConfig {
            config,
            diagnostics,
            document,
            path: self.path.clone(),
            exists: true,
        })
    }

    /// Sets one setting at a dotted segment path, preserving comments, order, and unknown keys.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] when the path is empty, the document is read-only, or the edited
    /// document fails validation or the atomic write.
    pub fn set_key(&self, segments: &[&str], value: Value) -> Result<LoadedConfig, ConfigError> {
        if segments.is_empty() {
            return Err(ConfigError::Edit {
                path: String::new(),
                message: "setting path must not be empty".to_owned(),
            });
        }
        self.edit(|document| set_item_at(document.as_table_mut(), segments, Item::Value(value)))
    }

    /// Resets a setting to its default by removing the user key, then validates and writes
    /// atomically.
    ///
    /// Removing the mandatory `version` key is refused. Resetting a key that is not present is a
    /// no-op that leaves the file unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] when the document is read-only, the path is invalid, validation
    /// fails, or the atomic write fails.
    pub fn reset_key(&self, segments: &[&str]) -> Result<LoadedConfig, ConfigError> {
        if segments.is_empty() {
            return Err(ConfigError::Edit {
                path: String::new(),
                message: "setting path must not be empty".to_owned(),
            });
        }
        if segments == ["version"] {
            return Err(ConfigError::Edit {
                path: "version".to_owned(),
                message: "the mandatory version key cannot be reset".to_owned(),
            });
        }
        let existing = self.read_document()?;
        let Some(mut document) = existing else {
            return Ok(LoadedConfig {
                config: ConfigV1::default(),
                diagnostics: Vec::new(),
                document: DocumentMut::new(),
                path: self.path.clone(),
                exists: false,
            });
        };
        let removed = remove_item_at(document.as_table_mut(), segments);
        let text = document.to_string();
        let config = parse_config_text(&text)?;
        config.validate()?;
        let diagnostics = collect_diagnostics(&document, &config);
        if removed {
            write_atomic(&self.path, &text)?;
        }
        Ok(LoadedConfig {
            config,
            diagnostics,
            document,
            path: self.path.clone(),
            exists: true,
        })
    }

    fn finish_load(
        &self,
        document: DocumentMut,
        exists: bool,
    ) -> Result<LoadedConfig, ConfigError> {
        let text = document.to_string();
        let config = parse_config_text(&text)?;
        config.validate()?;
        let diagnostics = collect_diagnostics(&document, &config);
        Ok(LoadedConfig {
            config,
            diagnostics,
            document,
            path: self.path.clone(),
            exists,
        })
    }

    fn read_document(&self) -> Result<Option<DocumentMut>, ConfigError> {
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(source) if source.kind() == ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(ConfigError::Read {
                    path: self.path.clone(),
                    source,
                });
            }
        };
        let document = text
            .parse::<DocumentMut>()
            .map_err(|error| ConfigError::Parse {
                message: error.to_string(),
            })?;
        check_version(&document)?;
        Ok(Some(document))
    }
}

fn parse_config_text(text: &str) -> Result<ConfigV1, ConfigError> {
    toml::from_str::<ConfigV1>(text).map_err(|error| ConfigError::Validation {
        issues: vec![ConfigIssue::new("", error.to_string())],
    })
}

fn check_version(document: &DocumentMut) -> Result<(), ConfigError> {
    let Some(item) = document.get("version") else {
        return Err(ConfigError::MissingVersion);
    };
    let Some(value) = item.as_value() else {
        return Err(ConfigError::InvalidVersion {
            found: item.to_string(),
        });
    };
    let Some(version) = value.as_integer() else {
        return Err(ConfigError::InvalidVersion {
            found: value.to_string(),
        });
    };
    if version < 0 {
        return Err(ConfigError::InvalidVersion {
            found: version.to_string(),
        });
    }
    let version = u64::try_from(version).unwrap_or(0);
    let supported = u64::from(CONFIG_VERSION);
    if version == supported {
        Ok(())
    } else if version > supported {
        Err(ConfigError::UnsupportedVersion {
            found: version,
            supported,
        })
    } else {
        Err(ConfigError::InvalidVersion {
            found: version.to_string(),
        })
    }
}

fn serialize_document(config: &ConfigV1) -> Result<DocumentMut, ConfigError> {
    let text = toml::to_string(config).map_err(|error| ConfigError::Validation {
        issues: vec![ConfigIssue::new("", error.to_string())],
    })?;
    text.parse::<DocumentMut>()
        .map_err(|error| ConfigError::Parse {
            message: error.to_string(),
        })
}

fn item_as_table_like(item: &Item) -> Option<&dyn TableLike> {
    match item {
        Item::Table(table) => Some(table),
        Item::Value(Value::InlineTable(table)) => Some(table),
        _ => None,
    }
}

fn item_as_table_like_mut(item: &mut Item) -> Option<&mut dyn TableLike> {
    match item {
        Item::Table(table) => Some(table),
        Item::Value(Value::InlineTable(table)) => Some(table),
        _ => None,
    }
}

fn lookup_item<'a>(document: &'a DocumentMut, segments: &[&str]) -> Option<&'a Item> {
    let (first, rest) = segments.split_first()?;
    let mut item = document.as_table().get(first)?;
    for segment in rest {
        let table = item_as_table_like(item)?;
        item = table.get(segment)?;
    }
    Some(item)
}

fn set_item_at(
    table: &mut dyn TableLike,
    segments: &[&str],
    mut item: Item,
) -> Result<(), ConfigError> {
    let Some((first, rest)) = segments.split_first() else {
        return Err(ConfigError::Edit {
            path: String::new(),
            message: "setting path must not be empty".to_owned(),
        });
    };
    if rest.is_empty() {
        if let Some(existing) = table.get_mut(first) {
            if let (Item::Value(new_value), Some(old_value)) = (&mut item, existing.as_value()) {
                *new_value.decor_mut() = old_value.decor().clone();
            }
            *existing = item;
        } else {
            table.insert(first, item);
        }
        return Ok(());
    }
    let has_table =
        matches!(table.get(first), Some(existing) if item_as_table_like(existing).is_some());
    if !has_table {
        table.insert(first, Item::Table(Table::new()));
    }
    let Some(child) = table.get_mut(first).and_then(item_as_table_like_mut) else {
        return Err(ConfigError::Edit {
            path: segments.join("."),
            message: "parent setting is not a table".to_owned(),
        });
    };
    set_item_at(child, rest, item)
}

fn remove_item_at(table: &mut dyn TableLike, segments: &[&str]) -> bool {
    let Some((first, rest)) = segments.split_first() else {
        return false;
    };
    if rest.is_empty() {
        return table.remove(first).is_some();
    }
    let Some(child) = table.get_mut(first).and_then(item_as_table_like_mut) else {
        return false;
    };
    remove_item_at(child, rest)
}

fn collect_unknown_keys(document: &DocumentMut) -> Vec<ConfigDiagnostic> {
    let mut diagnostics = Vec::new();
    let mut path = Vec::new();
    walk_unknown(document.as_table(), &mut path, &mut diagnostics);
    diagnostics
}

fn collect_diagnostics(document: &DocumentMut, config: &ConfigV1) -> Vec<ConfigDiagnostic> {
    let mut diagnostics = collect_unknown_keys(document);
    diagnostics.extend(config.warnings());
    diagnostics
}

fn walk_unknown(
    table: &dyn TableLike,
    path: &mut Vec<String>,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    let Some(children) = allowed_children(path) else {
        return;
    };
    for (key, item) in table.iter() {
        path.push(key.to_owned());
        if children.is_empty() || children.contains(&key) {
            if let Some(child) = item_as_table_like(item) {
                walk_unknown(child, path, diagnostics);
            } else if let Item::ArrayOfTables(array) = item {
                for (index, child) in array.iter().enumerate() {
                    path.push(index.to_string());
                    walk_unknown(child, path, diagnostics);
                    path.pop();
                }
            }
        } else {
            diagnostics.push(ConfigDiagnostic::unknown_key(path.join(".")));
        }
        path.pop();
    }
}

/// Returns the allowed child keys for a known table path, or `None` when the path is unknown.
fn allowed_children(path: &[String]) -> Option<&'static [&'static str]> {
    match path {
        [] => Some(ROOT_KEYS),
        [root] if root == "agent" => Some(AGENT_KEYS),
        [root] if root == "permissions" => Some(PERMISSIONS_KEYS),
        [root] if root == "compaction" => Some(COMPACTION_KEYS),
        [root] if root == "limits" => Some(LIMITS_KEYS),
        [root] if root == "daemon" => Some(DAEMON_KEYS),
        [root] if root == "skills" => Some(SKILLS_KEYS),
        [root, repos] if root == "skills" && repos == "repos" => Some(&[]),
        [root, repos, _index] if root == "skills" && repos == "repos" => Some(SKILL_REPO_KEYS),
        [root] if root == "providers" => Some(&[]),
        [root, _provider] if root == "providers" => Some(PROVIDER_KEYS),
        [root, _provider, models] if root == "providers" && models == "models" => Some(&[]),
        [root, _provider, models, _model] if root == "providers" && models == "models" => {
            Some(MODEL_KEYS)
        }
        [root, _provider, models, _model, reasoning]
            if root == "providers" && models == "models" && reasoning == "reasoning" =>
        {
            Some(REASONING_KEYS)
        }
        _ => None,
    }
}

fn merge_document(target: &mut DocumentMut, desired: &DocumentMut) {
    sync_table_like(target.as_table_mut(), desired.as_table(), SyncContext::Root);
}

#[derive(Clone, Copy)]
enum SyncContext {
    Root,
    Agent,
    Permissions,
    Compaction,
    Limits,
    Providers,
    Provider,
    Models,
    Model,
    Reasoning,
    Skills,
    SkillRepos,
    Daemon,
}

fn sync_keys(context: SyncContext) -> &'static [&'static str] {
    match context {
        SyncContext::Root => ROOT_KEYS,
        SyncContext::Agent => AGENT_KEYS,
        SyncContext::Permissions => PERMISSIONS_KEYS,
        SyncContext::Compaction => COMPACTION_KEYS,
        SyncContext::Limits => LIMITS_KEYS,
        SyncContext::Providers | SyncContext::Models => &[],
        SyncContext::Provider => PROVIDER_KEYS,
        SyncContext::Model => MODEL_KEYS,
        SyncContext::Reasoning => REASONING_KEYS,
        SyncContext::Skills => SKILLS_KEYS,
        SyncContext::SkillRepos => SKILL_REPO_KEYS,
        SyncContext::Daemon => DAEMON_KEYS,
    }
}

fn is_dynamic(context: SyncContext) -> bool {
    matches!(context, SyncContext::Providers | SyncContext::Models)
}

fn child_context(context: SyncContext, key: &str) -> Option<SyncContext> {
    match (context, key) {
        (SyncContext::Root, "agent") => Some(SyncContext::Agent),
        (SyncContext::Root, "permissions") => Some(SyncContext::Permissions),
        (SyncContext::Root, "compaction") => Some(SyncContext::Compaction),
        (SyncContext::Root, "limits") => Some(SyncContext::Limits),
        (SyncContext::Root, "skills") => Some(SyncContext::Skills),
        (SyncContext::Root, "daemon") => Some(SyncContext::Daemon),
        (SyncContext::Skills, "repos") => Some(SyncContext::SkillRepos),
        (SyncContext::Root, "providers") => Some(SyncContext::Providers),
        (SyncContext::Providers, _) => Some(SyncContext::Provider),
        (SyncContext::Provider, "models") => Some(SyncContext::Models),
        (SyncContext::Models, _) => Some(SyncContext::Model),
        (SyncContext::Model, "reasoning") => Some(SyncContext::Reasoning),
        _ => None,
    }
}

fn sync_table_like(target: &mut dyn TableLike, desired: &dyn TableLike, context: SyncContext) {
    let known_keys = sync_keys(context);
    let dynamic_keys = is_dynamic(context);
    let desired_keys: Vec<String> = desired.iter().map(|(key, _)| key.to_owned()).collect();
    let existing_keys: Vec<String> = target.iter().map(|(key, _)| key.to_owned()).collect();
    for key in &existing_keys {
        let removable = if dynamic_keys {
            true
        } else {
            known_keys.contains(&key.as_str())
        };
        if removable && !desired_keys.iter().any(|desired_key| desired_key == key) {
            target.remove(key);
        }
    }
    for (key, desired_item) in desired.iter() {
        if !dynamic_keys && !known_keys.contains(&key) {
            continue;
        }
        if let Some(desired_table) = item_as_table_like(desired_item) {
            let has_table =
                matches!(target.get(key), Some(existing) if item_as_table_like(existing).is_some());
            if !has_table {
                target.insert(key, Item::Table(Table::new()));
            }
            if let Some(existing) = target.get_mut(key)
                && let Some(existing_table) = item_as_table_like_mut(existing)
            {
                let child = child_context(context, key).unwrap_or(SyncContext::Provider);
                sync_table_like(existing_table, desired_table, child);
            }
        } else if let Some(desired_value) = desired_item.as_value() {
            if matches!(context, SyncContext::Skills)
                && key == "repos"
                && desired_value
                    .as_array()
                    .is_some_and(|array| array.is_empty())
            {
                target.remove(key);
                continue;
            }
            set_value_preserving_decor(target, key, desired_value.clone());
        } else if let Item::ArrayOfTables(array) = desired_item {
            if matches!(context, SyncContext::Skills) && key == "repos" {
                let needs_new = !matches!(target.get(key), Some(Item::ArrayOfTables(_)));
                if needs_new {
                    target.insert(key, Item::ArrayOfTables(array.clone()));
                } else if let Some(Item::ArrayOfTables(existing)) = target.get_mut(key) {
                    while existing.len() > array.len() {
                        let last = existing.len() - 1;
                        existing.remove(last);
                    }
                    for (index, desired_table) in array.iter().enumerate() {
                        if let Some(existing_table) = existing.get_mut(index) {
                            sync_table_like(existing_table, desired_table, SyncContext::SkillRepos);
                        } else {
                            existing.push(desired_table.clone());
                        }
                    }
                }
            } else {
                target.insert(key, Item::ArrayOfTables(array.clone()));
            }
        }
    }
}

fn set_value_preserving_decor(target: &mut dyn TableLike, key: &str, mut new_value: Value) {
    if let Some(existing) = target.get_mut(key) {
        let decor = existing
            .as_value()
            .map(|old_value| old_value.decor().clone());
        if let Some(decor) = decor {
            *new_value.decor_mut() = decor;
        }
        *existing = Item::Value(new_value);
    } else {
        target.insert(key, Item::Value(new_value));
    }
}

fn write_atomic(path: &Path, contents: &str) -> Result<(), ConfigError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| ConfigError::Write {
        path: path.to_path_buf(),
        source,
    })?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("config.toml");
    let pid = std::process::id();
    let mut temp_path = None;
    let mut temp_file = None;
    for _ in 0..100 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{file_name}.tmp.{pid}.{counter}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                temp_path = Some(candidate);
                temp_file = Some(file);
                break;
            }
            Err(source) if source.kind() == ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(ConfigError::Write {
                    path: path.to_path_buf(),
                    source,
                });
            }
        }
    }
    let (Some(temp_path), Some(mut file)) = (temp_path, temp_file) else {
        return Err(ConfigError::Write {
            path: path.to_path_buf(),
            source: std::io::Error::new(
                ErrorKind::AlreadyExists,
                "could not allocate a unique temporary config file",
            ),
        });
    };
    let write_result = file
        .write_all(contents.as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(source) = write_result {
        drop(fs::remove_file(&temp_path));
        return Err(ConfigError::Write {
            path: path.to_path_buf(),
            source,
        });
    }
    if let Err(source) = fs::rename(&temp_path, path) {
        drop(fs::remove_file(&temp_path));
        return Err(ConfigError::Write {
            path: path.to_path_buf(),
            source,
        });
    }
    if let Err(source) = File::open(parent).and_then(|directory| directory.sync_all()) {
        return Err(ConfigError::Write {
            path: path.to_path_buf(),
            source,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::CredentialRef;
    use crate::schema::{
        DEFAULT_MAX_RETRIES, DEFAULT_PROVIDER_TIMEOUT_MS, ProviderConfig, ResponseState,
    };
    use crate::test_support::TestXdgHome;
    use harutal_core::ids::{ApiProtocol, BaseUrl, ProviderId};
    use std::os::unix::fs::PermissionsExt as _;

    fn store_in_temp() -> (TestXdgHome, ConfigStore) {
        let home = TestXdgHome::new();
        let roots = XdgRoots::from_paths(
            Some(home.config.parent().unwrap()),
            Some(&home.config),
            Some(&home.data),
            Some(&home.state),
            Some(&home.cache),
        )
        .unwrap();
        fs::create_dir_all(roots.config_dir()).unwrap();
        let store = ConfigStore::from_roots(&roots);
        (home, store)
    }

    fn sample_config() -> ConfigV1 {
        let mut config = ConfigV1::default();
        config.providers.insert(
            ProviderId::try_new("openai".to_owned()).unwrap(),
            ProviderConfig {
                display_name: "OpenAI".to_owned(),
                base_url: BaseUrl::parse("https://api.openai.com/v1").unwrap(),
                api: ApiProtocol::Responses,
                response_state: ResponseState::Stateless,
                credential: CredentialRef::parse("credential:openai").unwrap(),
                timeout_ms: DEFAULT_PROVIDER_TIMEOUT_MS,
                max_retries: DEFAULT_MAX_RETRIES,
                prompt_cache_key: false,
                models: std::collections::BTreeMap::new(),
            },
        );
        config
    }

    #[test]
    fn limits_tree_max_tokens_is_a_known_key_and_persists() {
        let (_home, store) = store_in_temp();
        fs::write(
            store.path(),
            "version = 1\n[limits]\nsubagent_tree_max_tokens = 250000\n",
        )
        .unwrap();
        let loaded = store.load().unwrap();
        assert!(
            loaded.diagnostics().is_empty(),
            "subagent_tree_max_tokens must not be reported as unknown: {:?}",
            loaded.diagnostics()
        );
        assert_eq!(
            loaded.config().limits.subagent_tree_max_tokens,
            std::num::NonZeroU64::new(250_000)
        );
        assert_eq!(
            loaded.provenance(&["limits", "subagent_tree_max_tokens"]),
            Provenance::User
        );

        let mut cleared = loaded.config().clone();
        cleared.limits.subagent_tree_max_tokens = None;
        store.save(&cleared).unwrap();
        let reloaded = store.load().unwrap();
        assert!(reloaded.diagnostics().is_empty());
        assert_eq!(reloaded.config().limits.subagent_tree_max_tokens, None);
        assert_eq!(
            reloaded.provenance(&["limits", "subagent_tree_max_tokens"]),
            Provenance::Default
        );
        assert!(
            !fs::read_to_string(store.path())
                .unwrap()
                .contains("subagent_tree_max_tokens")
        );
    }

    #[test]
    fn missing_file_loads_defaults_without_user_keys() {
        let (_home, store) = store_in_temp();
        let loaded = store.load().unwrap();
        assert!(!loaded.exists());
        assert_eq!(loaded.config(), &ConfigV1::default());
        assert!(loaded.diagnostics().is_empty());
        assert_eq!(loaded.provenance(&["agent", "model"]), Provenance::Default);
    }

    #[test]
    fn comments_order_and_unknown_keys_survive_round_trip() {
        let (_home, store) = store_in_temp();
        let original = [
            "# top-level comment",
            "version = 1",
            "future_flag = true  # unknown but preserved",
            "",
            "[agent]",
            "# keep this comment",
            "provider = \"openai\"",
            "model = \"gpt-5.2\"",
            "unknown_agent_key = 7",
            "",
            "[permissions]",
            "mode = \"read-only\"",
            "",
            "[providers.openai]",
            "base_url = \"https://api.openai.com/v1\"",
            "credential = \"credential:openai\"",
            "future_provider_key = \"kept\"",
            "",
            "[providers.openai.models.\"gpt-5.2\"]",
            "image_input = true",
            "future_model_key = 1",
            "",
        ]
        .join("\n");
        fs::write(store.path(), &original).unwrap();
        let loaded = store.load().unwrap();
        let unknown: Vec<&str> = loaded
            .diagnostics()
            .iter()
            .map(|diagnostic| diagnostic.path.as_str())
            .collect();
        assert!(unknown.contains(&"future_flag"));
        assert!(unknown.contains(&"agent.unknown_agent_key"));
        assert!(unknown.contains(&"providers.openai.future_provider_key"));
        assert!(unknown.contains(&"providers.openai.models.gpt-5.2.future_model_key"));
        assert_eq!(
            loaded.config().permissions.mode,
            harutal_core::policy::PermissionMode::ReadOnly
        );

        let mut updated = loaded.config().clone();
        updated.permissions.mode = harutal_core::policy::PermissionMode::WorkspaceWrite;
        store.save(&updated).unwrap();
        let saved = fs::read_to_string(store.path()).unwrap();
        assert!(saved.contains("# top-level comment"));
        assert!(saved.contains("# keep this comment"));
        assert!(saved.contains("future_flag = true"));
        assert!(saved.contains("unknown_agent_key = 7"));
        assert!(saved.contains("future_provider_key = \"kept\""));
        assert!(saved.contains("future_model_key = 1"));
        // Key order inside [agent] is preserved: provider stays before model.
        let provider_pos = saved.find("provider = \"openai\"").unwrap();
        let model_pos = saved.find("model = \"gpt-5.2\"").unwrap();
        assert!(provider_pos < model_pos);
        let reloaded = store.load().unwrap();
        assert_eq!(
            reloaded.config().permissions.mode,
            harutal_core::policy::PermissionMode::WorkspaceWrite
        );
    }

    #[test]
    fn version_above_one_opens_read_only_with_typed_error() {
        let (_home, store) = store_in_temp();
        fs::write(store.path(), "version = 2\n[agent]\nfuture = 1\n").unwrap();
        let before = fs::read_to_string(store.path()).unwrap();
        let error = store.load().unwrap_err();
        assert!(matches!(
            error,
            ConfigError::UnsupportedVersion {
                found: 2,
                supported: 1
            }
        ));
        assert!(error.is_read_only());
        let save_error = store.save(&ConfigV1::default()).unwrap_err();
        assert!(matches!(save_error, ConfigError::UnsupportedVersion { .. }));
        let edit_error = store
            .edit(|document| {
                document.insert("version", Item::Value(Value::from(1)));
                Ok(())
            })
            .unwrap_err();
        assert!(matches!(edit_error, ConfigError::UnsupportedVersion { .. }));
        assert_eq!(fs::read_to_string(store.path()).unwrap(), before);
    }

    #[test]
    fn missing_or_invalid_version_is_a_typed_error() {
        let (_home, store) = store_in_temp();
        fs::write(store.path(), "[agent]\nprovider = \"openai\"\n").unwrap();
        assert!(matches!(
            store.load().unwrap_err(),
            ConfigError::MissingVersion
        ));
        fs::write(store.path(), "version = 0\n").unwrap();
        assert!(matches!(
            store.load().unwrap_err(),
            ConfigError::InvalidVersion { .. }
        ));
        fs::write(store.path(), "version = \"1\"\n").unwrap();
        assert!(matches!(
            store.load().unwrap_err(),
            ConfigError::InvalidVersion { .. }
        ));
        fs::write(store.path(), "version = ").unwrap();
        assert!(matches!(
            store.load().unwrap_err(),
            ConfigError::Parse { .. }
        ));
    }

    #[test]
    fn invalid_ratio_and_stateful_chat_and_tool_calling_false_are_rejected_on_load() {
        let (_home, store) = store_in_temp();
        let bad_ratio = [
            "version = 1",
            "[compaction]",
            "reminder_ratio = 0.90",
            "hard_push_ratio = 0.50",
            "enforce_ratio = 0.60",
            "complete_ratio = 0.80",
            "",
        ]
        .join("\n");
        fs::write(store.path(), &bad_ratio).unwrap();
        assert!(matches!(
            store.load().unwrap_err(),
            ConfigError::Validation { .. }
        ));

        let stateful_chat = [
            "version = 1",
            "[providers.openai]",
            "base_url = \"https://api.openai.com/v1\"",
            "api = \"chat_completions\"",
            "response_state = \"stateful\"",
            "credential = \"credential:openai\"",
            "",
        ]
        .join("\n");
        fs::write(store.path(), &stateful_chat).unwrap();
        assert!(matches!(
            store.load().unwrap_err(),
            ConfigError::Validation { .. }
        ));

        let no_tools = [
            "version = 1",
            "[providers.openai]",
            "base_url = \"https://api.openai.com/v1\"",
            "credential = \"credential:openai\"",
            "[providers.openai.models.\"gpt-5.2\"]",
            "tool_calling = false",
            "",
        ]
        .join("\n");
        fs::write(store.path(), &no_tools).unwrap();
        assert!(matches!(
            store.load().unwrap_err(),
            ConfigError::Validation { .. }
        ));
    }

    #[test]
    fn provenance_is_user_only_when_the_key_is_present_and_reset_removes_it() {
        let (_home, store) = store_in_temp();
        let original = [
            "version = 1",
            "[agent]",
            "model = \"gpt-5.2\"  # explicit user choice",
            "",
            "[providers.openai]",
            "base_url = \"https://api.openai.com/v1\"",
            "credential = \"credential:openai\"",
            "",
            "[providers.openai.models.\"gpt-5.2\"]",
            "context_window = 2000000",
            "",
        ]
        .join("\n");
        fs::write(store.path(), &original).unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded.provenance(&["agent", "model"]), Provenance::User);
        assert_eq!(
            loaded.provenance(&["agent", "system_prompt"]),
            Provenance::Default
        );
        assert_eq!(
            loaded.provenance(&["providers", "openai", "models", "gpt-5.2", "context_window"]),
            Provenance::User
        );
        assert_eq!(
            loaded.provenance(&["providers", "openai", "models", "gpt-5.2", "image_input"]),
            Provenance::Default
        );

        let after = store
            .reset_key(&["providers", "openai", "models", "gpt-5.2", "context_window"])
            .unwrap();
        assert_eq!(
            after.provenance(&["providers", "openai", "models", "gpt-5.2", "context_window"]),
            Provenance::Default
        );
        assert_eq!(
            after.config().providers
                [&harutal_core::ids::ProviderId::try_new("openai".to_owned()).unwrap()]
                .models[&harutal_core::ids::ModelId::try_new("gpt-5.2".to_owned()).unwrap()]
                .context_window,
            None
        );
        let text = fs::read_to_string(store.path()).unwrap();
        assert!(!text.contains("context_window"));
        assert!(text.contains("# explicit user choice"));

        // Resetting a key that is not present is a no-op and does not rewrite.
        let before = fs::read_to_string(store.path()).unwrap();
        store
            .reset_key(&["providers", "openai", "models", "gpt-5.2", "context_window"])
            .unwrap();
        assert_eq!(fs::read_to_string(store.path()).unwrap(), before);
    }

    #[test]
    fn set_key_preserves_comments_and_unknown_keys_and_validates() {
        let (_home, store) = store_in_temp();
        fs::write(
            store.path(),
            "# header\nversion = 1\nunknown = 1\n\n[agent]\n# model comment\nmodel = \"gpt-5.2\"\n",
        )
        .unwrap();
        let loaded = store
            .set_key(&["agent", "output_limit_tokens"], Value::from(64_000_i64))
            .unwrap();
        assert_eq!(loaded.config().agent.output_limit_tokens.get(), 64_000);
        let text = fs::read_to_string(store.path()).unwrap();
        assert!(text.contains("# header"));
        assert!(text.contains("# model comment"));
        assert!(text.contains("unknown = 1"));
        assert!(text.contains("output_limit_tokens = 64000"));
        // Updating an existing key preserves the comment above it and its position.
        let updated = store
            .set_key(&["agent", "model"], Value::from("gpt-5.2-mini"))
            .unwrap();
        assert_eq!(
            updated.config().agent.model.as_ref().map(AsRef::as_ref),
            Some("gpt-5.2-mini")
        );
        let text = fs::read_to_string(store.path()).unwrap();
        assert!(text.contains("# model comment\nmodel = \"gpt-5.2-mini\""));
        // Invalid edits are rejected and leave the file intact.
        let before = fs::read_to_string(store.path()).unwrap();
        let error = store
            .set_key(&["permissions", "mode"], Value::from("bogus"))
            .unwrap_err();
        assert!(matches!(error, ConfigError::Validation { .. }));
        assert_eq!(fs::read_to_string(store.path()).unwrap(), before);
    }

    #[test]
    fn atomic_write_failure_leaves_original_intact() {
        let (_home, store) = store_in_temp();
        store.save(&sample_config()).unwrap();
        let original = fs::read_to_string(store.path()).unwrap();
        let parent = store.path().parent().unwrap();
        let original_mode = fs::metadata(parent).unwrap().permissions().mode();
        fs::set_permissions(parent, fs::Permissions::from_mode(0o555)).unwrap();
        let result = store.save(&ConfigV1::default());
        fs::set_permissions(parent, fs::Permissions::from_mode(original_mode)).unwrap();
        // Running as root ignores directory permissions; only assert the failure path when the
        // filesystem actually denies the temporary-file creation.
        if let Err(error) = result {
            assert!(matches!(error, ConfigError::Write { .. }));
            assert_eq!(fs::read_to_string(store.path()).unwrap(), original);
        } else {
            // Even when permissions do not deny (root), a failed validation still preserves data.
            let mut invalid = ConfigV1::default();
            invalid.compaction.reminder_ratio =
                harutal_core::compaction::CompactionThreshold::ratio(0.99).unwrap();
            let before = fs::read_to_string(store.path()).unwrap();
            assert!(store.save(&invalid).is_err());
            assert_eq!(fs::read_to_string(store.path()).unwrap(), before);
        }
        // No temporary files are left behind.
        let leftovers: Vec<_> = fs::read_dir(parent)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn invalid_save_preserves_original() {
        let (_home, store) = store_in_temp();
        store.save(&sample_config()).unwrap();
        let original = fs::read_to_string(store.path()).unwrap();
        let mut invalid = sample_config();
        invalid.limits.max_tool_calls = 0;
        let error = store.save(&invalid).unwrap_err();
        assert!(matches!(error, ConfigError::Validation { .. }));
        assert_eq!(fs::read_to_string(store.path()).unwrap(), original);
    }

    #[test]
    fn set_key_creates_a_valid_versioned_file_when_missing() {
        let (_home, store) = store_in_temp();
        let loaded = store
            .set_key(&["agent", "output_limit_tokens"], Value::from(32_000_i64))
            .unwrap();
        assert_eq!(loaded.config().agent.output_limit_tokens.get(), 32_000);
        let text = fs::read_to_string(store.path()).unwrap();
        assert!(text.starts_with("version = 1\n"), "text: {text}");
        let reloaded = store.load().unwrap();
        assert_eq!(reloaded.config().agent.output_limit_tokens.get(), 32_000);
        assert_eq!(reloaded.config().agent.model, None);
    }

    #[test]
    fn save_removes_stale_dynamic_models_and_providers_while_preserving_unknown_keys() {
        let (_home, store) = store_in_temp();
        let original = [
            "# keep this header",
            "version = 1",
            "future_root = \"kept\"",
            "",
            "[agent]",
            "model = \"gpt-5.2\"",
            "",
            "[providers.openai]",
            "# keep provider order and comment",
            "base_url = \"https://api.openai.com/v1\"",
            "credential = \"credential:openai\"",
            "future_provider_key = \"kept\"",
            "",
            "[providers.openai.models.\"gpt-5.2\"]",
            "context_window = 1000000",
            "future_model_key = \"kept\"",
            "",
            "[providers.openai.models.\"gpt-old\"]",
            "image_input = true",
            "",
            "[providers.other]",
            "base_url = \"https://api.example.com/v1\"",
            "credential = \"credential:other\"",
            "future_other_provider_key = \"dropped\"",
            "",
            "[providers.other.models.\"other-model\"]",
            "image_input = false",
            "",
        ]
        .join("\n");
        fs::write(store.path(), &original).unwrap();
        let loaded = store.load().unwrap();
        let openai_id = ProviderId::try_new("openai".to_owned()).unwrap();
        let other_id = ProviderId::try_new("other".to_owned()).unwrap();
        let kept_model = harutal_core::ids::ModelId::try_new("gpt-5.2".to_owned()).unwrap();
        let stale_model = harutal_core::ids::ModelId::try_new("gpt-old".to_owned()).unwrap();
        assert_eq!(loaded.config().providers.len(), 2);
        assert_eq!(loaded.config().providers[&openai_id].models.len(), 2);

        let mut updated = loaded.config().clone();
        updated
            .providers
            .get_mut(&openai_id)
            .unwrap()
            .models
            .remove(&stale_model);
        updated.providers.remove(&other_id);
        store.save(&updated).unwrap();

        let saved = fs::read_to_string(store.path()).unwrap();
        assert!(!saved.contains("gpt-old"), "stale model survived: {saved}");
        assert!(
            !saved.contains("other-model"),
            "stale provider survived: {saved}"
        );
        assert!(
            !saved.contains("[providers.other]"),
            "stale provider survived: {saved}"
        );
        assert!(!saved.contains("future_other_provider_key"));
        // Unknown keys and comments inside retained known typed tables survive.
        assert!(saved.contains("# keep this header"));
        assert!(saved.contains("# keep provider order and comment"));
        assert!(saved.contains("future_root = \"kept\""));
        assert!(saved.contains("future_provider_key = \"kept\""));
        assert!(saved.contains("future_model_key = \"kept\""));
        assert!(saved.contains("\"gpt-5.2\""));
        let base_pos = saved
            .find("base_url = \"https://api.openai.com/v1\"")
            .unwrap();
        let credential_pos = saved.find("credential = \"credential:openai\"").unwrap();
        assert!(base_pos < credential_pos, "key order changed: {saved}");

        let reloaded = store.load().unwrap();
        assert_eq!(reloaded.config().providers.len(), 1);
        let openai = &reloaded.config().providers[&openai_id];
        assert!(openai.models.contains_key(&kept_model));
        assert!(!openai.models.contains_key(&stale_model));
        assert!(
            reloaded
                .diagnostics()
                .iter()
                .any(|diagnostic| diagnostic.path == "providers.openai.future_provider_key")
        );
        assert!(reloaded.diagnostics().iter().any(
            |diagnostic| diagnostic.path == "providers.openai.models.gpt-5.2.future_model_key"
        ));
    }

    #[test]
    fn save_writes_typed_config_that_reloads_equal() {
        let (_home, store) = store_in_temp();
        let config = sample_config();
        store.save(&config).unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded.config(), &config);
        assert!(
            loaded.diagnostics().is_empty(),
            "diagnostics: {:?}",
            loaded.diagnostics()
        );
    }
}
