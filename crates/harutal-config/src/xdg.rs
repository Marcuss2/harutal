//! Absolute XDG root resolution with Linux home-directory fallbacks.
//!
//! Linux roots follow the XDG base directory specification: only absolute values are used;
//! unset, empty, or relative values fall back to the home-based defaults. There is no
//! `--home` flag and no `HARUTAL_HOME` override in v1 (ADR 0017, design/skills-and-config.md).

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::schema::ConfigError;

/// Directory name under each XDG root owned by Harutal.
pub const HARUTAL_DIR_NAME: &str = "harutal";

/// Resolved Linux XDG base directories and Harutal layout paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XdgRoots {
    home: PathBuf,
    config_home: PathBuf,
    data_home: PathBuf,
    state_home: PathBuf,
    cache_home: PathBuf,
}

impl XdgRoots {
    /// Resolves roots from the current process environment.
    ///
    /// `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME`, and `XDG_CACHE_HOME` are honored
    /// only when they are absolute; otherwise the home-based defaults apply. `HOME` is used when
    /// it is absolute, otherwise the operating system's home directory is consulted.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::HomeUnavailable`] when no absolute home directory can be
    /// determined.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|name| std::env::var_os(name), std::env::home_dir)
    }

    /// Resolves roots from an explicit environment-variable lookup.
    ///
    /// This is the deterministic entry point used by tests: `lookup` receives variable names
    /// such as `HOME` and `XDG_CONFIG_HOME`, and returns their raw values. No process
    /// environment is read. `HARUTAL_HOME` is deliberately ignored.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::HomeUnavailable`] when `HOME` is missing, empty, or relative.
    pub fn from_environment_variables(
        lookup: impl Fn(&str) -> Option<OsString>,
    ) -> Result<Self, ConfigError> {
        Self::from_lookup(lookup, || None)
    }

    /// Resolves roots from raw path values, applying the XDG absolute-path rule.
    ///
    /// Each XDG value that is absent, empty, or relative falls back to its home-based default:
    /// `~/.config`, `~/.local/share`, `~/.local/state`, and `~/.cache`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::HomeUnavailable`] when `home` is absent or not absolute.
    pub fn from_paths(
        home: Option<&Path>,
        config_home: Option<&Path>,
        data_home: Option<&Path>,
        state_home: Option<&Path>,
        cache_home: Option<&Path>,
    ) -> Result<Self, ConfigError> {
        let home = match home {
            Some(path) if is_usable_absolute(path) => path.to_path_buf(),
            _ => {
                return Err(ConfigError::HomeUnavailable {
                    reason: "home directory is missing, empty, or not absolute".to_owned(),
                });
            }
        };
        Ok(Self {
            config_home: xdg_or_default(config_home, &home, ".config"),
            data_home: xdg_or_default(data_home, &home, ".local/share"),
            state_home: xdg_or_default(state_home, &home, ".local/state"),
            cache_home: xdg_or_default(cache_home, &home, ".cache"),
            home,
        })
    }

    /// Resolves roots for an explicit absolute home directory using all XDG defaults.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::HomeUnavailable`] when `home` is not absolute.
    pub fn for_home(home: impl AsRef<Path>) -> Result<Self, ConfigError> {
        Self::from_paths(Some(home.as_ref()), None, None, None, None)
    }

    fn from_lookup(
        lookup: impl Fn(&str) -> Option<OsString>,
        process_home_fallback: impl FnOnce() -> Option<PathBuf>,
    ) -> Result<Self, ConfigError> {
        let home = env_path(&lookup, "HOME")
            .filter(|path| is_usable_absolute(path))
            .or_else(|| process_home_fallback().filter(|path| is_usable_absolute(path)))
            .ok_or_else(|| ConfigError::HomeUnavailable {
                reason:
                    "HOME is missing, empty, or not absolute and no home directory is available"
                        .to_owned(),
            })?;
        let config_home = env_path(&lookup, "XDG_CONFIG_HOME");
        let data_home = env_path(&lookup, "XDG_DATA_HOME");
        let state_home = env_path(&lookup, "XDG_STATE_HOME");
        let cache_home = env_path(&lookup, "XDG_CACHE_HOME");
        Self::from_paths(
            Some(&home),
            config_home.as_deref(),
            data_home.as_deref(),
            state_home.as_deref(),
            cache_home.as_deref(),
        )
    }

    /// Returns the absolute home directory.
    #[must_use]
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// Returns the XDG config base directory (without the `harutal` component).
    #[must_use]
    pub fn config_home(&self) -> &Path {
        &self.config_home
    }

    /// Returns the XDG data base directory (without the `harutal` component).
    #[must_use]
    pub fn data_home(&self) -> &Path {
        &self.data_home
    }

    /// Returns the XDG state base directory (without the `harutal` component).
    #[must_use]
    pub fn state_home(&self) -> &Path {
        &self.state_home
    }

    /// Returns the XDG cache base directory (without the `harutal` component).
    #[must_use]
    pub fn cache_home(&self) -> &Path {
        &self.cache_home
    }

    /// Returns `$XDG_CONFIG_HOME/harutal`.
    #[must_use]
    pub fn config_dir(&self) -> PathBuf {
        self.config_home.join(HARUTAL_DIR_NAME)
    }

    /// Returns `$XDG_DATA_HOME/harutal`.
    #[must_use]
    pub fn data_dir(&self) -> PathBuf {
        self.data_home.join(HARUTAL_DIR_NAME)
    }

    /// Returns `$XDG_STATE_HOME/harutal`.
    #[must_use]
    pub fn state_dir(&self) -> PathBuf {
        self.state_home.join(HARUTAL_DIR_NAME)
    }

    /// Returns `$XDG_CACHE_HOME/harutal`.
    #[must_use]
    pub fn cache_dir(&self) -> PathBuf {
        self.cache_home.join(HARUTAL_DIR_NAME)
    }

    /// Returns the user configuration file `$XDG_CONFIG_HOME/harutal/config.toml`.
    #[must_use]
    pub fn config_file(&self) -> PathBuf {
        self.config_dir().join("config.toml")
    }

    /// Returns the user-global instructions file `$XDG_CONFIG_HOME/harutal/AGENTS.md`.
    #[must_use]
    pub fn user_agents_md(&self) -> PathBuf {
        self.config_dir().join("AGENTS.md")
    }

    /// Returns the fallback credential store `$XDG_DATA_HOME/harutal/credentials.toml`.
    #[must_use]
    pub fn credentials_file(&self) -> PathBuf {
        self.data_dir().join("credentials.toml")
    }

    /// Returns the sessions root `$XDG_DATA_HOME/harutal/sessions`.
    #[must_use]
    pub fn sessions_dir(&self) -> PathBuf {
        self.data_dir().join("sessions")
    }

    /// Returns the redacted log directory `$XDG_STATE_HOME/harutal/logs`.
    #[must_use]
    pub fn logs_dir(&self) -> PathBuf {
        self.state_dir().join("logs")
    }

    /// Returns the rebuildable model discovery cache `$XDG_CACHE_HOME/harutal/models.json`.
    #[must_use]
    pub fn models_cache_file(&self) -> PathBuf {
        self.cache_dir().join("models.json")
    }

    /// Returns the rebuildable Responses state cache `$XDG_CACHE_HOME/harutal/response_state.json`.
    #[must_use]
    pub fn response_state_cache_file(&self) -> PathBuf {
        self.cache_dir().join("response_state.json")
    }

    /// Returns the Harutal-native global skills directory `$XDG_DATA_HOME/harutal/skills`.
    #[must_use]
    pub fn skills_dir(&self) -> PathBuf {
        self.data_dir().join("skills")
    }

    /// Returns the pending skill-suggestions directory `$XDG_DATA_HOME/harutal/pending/skills`.
    #[must_use]
    pub fn pending_skills_dir(&self) -> PathBuf {
        self.data_dir().join("pending").join("skills")
    }

    /// Returns the recoverable skill Trash directory `$XDG_DATA_HOME/harutal/trash/skills`.
    #[must_use]
    pub fn trash_skills_dir(&self) -> PathBuf {
        self.data_dir().join("trash").join("skills")
    }

    /// Returns the workspace trust ledger `$XDG_DATA_HOME/harutal/projects/trusted-workspaces.toml`.
    #[must_use]
    pub fn trusted_workspaces_path(&self) -> PathBuf {
        self.data_dir()
            .join("projects")
            .join("trusted-workspaces.toml")
    }

    /// Returns the append-only skill approval ledger `$XDG_STATE_HOME/harutal/skill-approvals.jsonl`.
    #[must_use]
    pub fn skill_approvals_ledger_path(&self) -> PathBuf {
        self.state_dir().join("skill-approvals.jsonl")
    }

    /// Returns the append-only skill install ledger `$XDG_STATE_HOME/harutal/skill-installs.jsonl`.
    #[must_use]
    pub fn skill_installs_ledger_path(&self) -> PathBuf {
        self.state_dir().join("skill-installs.jsonl")
    }

    /// Returns the Git skill repository cache directory `$XDG_CACHE_HOME/harutal/skills-repos`.
    #[must_use]
    pub fn skills_repo_cache_dir(&self) -> PathBuf {
        self.cache_dir().join("skills-repos")
    }
}

/// Returns whether a path is usable as an XDG root: non-empty and absolute.
fn is_usable_absolute(path: &Path) -> bool {
    !path.as_os_str().is_empty() && path.is_absolute()
}

/// Chooses an absolute XDG override or falls back to `home/<default>`.
fn xdg_or_default(value: Option<&Path>, home: &Path, default: &str) -> PathBuf {
    match value {
        Some(path) if is_usable_absolute(path) => path.to_path_buf(),
        _ => home.join(default),
    }
}

/// Reads one environment variable as a path, treating empty values as unset.
fn env_path(lookup: &impl Fn(&str) -> Option<OsString>, name: &str) -> Option<PathBuf> {
    let value = lookup(name)?;
    if value.is_empty() {
        None
    } else {
        Some(PathBuf::from(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup(values: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let map: Vec<(String, OsString)> = values
            .iter()
            .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
            .collect();
        move |name| {
            map.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        }
    }

    #[test]
    fn absolute_xdg_overrides_are_used_verbatim() {
        let roots = XdgRoots::from_environment_variables(lookup(&[
            ("HOME", "/home/alice"),
            ("XDG_CONFIG_HOME", "/cfg"),
            ("XDG_DATA_HOME", "/data"),
            ("XDG_STATE_HOME", "/state"),
            ("XDG_CACHE_HOME", "/cache"),
        ]))
        .unwrap();
        assert_eq!(roots.config_dir(), PathBuf::from("/cfg/harutal"));
        assert_eq!(roots.data_dir(), PathBuf::from("/data/harutal"));
        assert_eq!(roots.state_dir(), PathBuf::from("/state/harutal"));
        assert_eq!(roots.cache_dir(), PathBuf::from("/cache/harutal"));
        assert_eq!(
            roots.config_file(),
            PathBuf::from("/cfg/harutal/config.toml")
        );
        assert_eq!(
            roots.user_agents_md(),
            PathBuf::from("/cfg/harutal/AGENTS.md")
        );
        assert_eq!(
            roots.credentials_file(),
            PathBuf::from("/data/harutal/credentials.toml")
        );
        assert_eq!(
            roots.sessions_dir(),
            PathBuf::from("/data/harutal/sessions")
        );
        assert_eq!(roots.logs_dir(), PathBuf::from("/state/harutal/logs"));
        assert_eq!(
            roots.models_cache_file(),
            PathBuf::from("/cache/harutal/models.json")
        );
        assert_eq!(
            roots.response_state_cache_file(),
            PathBuf::from("/cache/harutal/response_state.json")
        );
    }

    #[test]
    fn unset_empty_and_relative_xdg_values_fall_back_to_home_defaults() {
        let unset =
            XdgRoots::from_environment_variables(lookup(&[("HOME", "/home/alice")])).unwrap();
        assert_eq!(
            unset.config_dir(),
            PathBuf::from("/home/alice/.config/harutal")
        );
        assert_eq!(
            unset.data_dir(),
            PathBuf::from("/home/alice/.local/share/harutal")
        );
        assert_eq!(
            unset.state_dir(),
            PathBuf::from("/home/alice/.local/state/harutal")
        );
        assert_eq!(
            unset.cache_dir(),
            PathBuf::from("/home/alice/.cache/harutal")
        );

        let empty = XdgRoots::from_environment_variables(lookup(&[
            ("HOME", "/home/alice"),
            ("XDG_CONFIG_HOME", ""),
            ("XDG_DATA_HOME", ""),
            ("XDG_STATE_HOME", ""),
            ("XDG_CACHE_HOME", ""),
        ]))
        .unwrap();
        assert_eq!(empty, unset);

        let relative = XdgRoots::from_environment_variables(lookup(&[
            ("HOME", "/home/alice"),
            ("XDG_CONFIG_HOME", "relative/config"),
            ("XDG_DATA_HOME", "./data"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_CACHE_HOME", "../cache"),
        ]))
        .unwrap();
        assert_eq!(relative, unset);
    }

    #[test]
    fn harutal_home_override_is_ignored() {
        let roots = XdgRoots::from_environment_variables(lookup(&[
            ("HOME", "/home/alice"),
            ("HARUTAL_HOME", "/opt/harutal"),
        ]))
        .unwrap();
        assert_eq!(
            roots.config_dir(),
            PathBuf::from("/home/alice/.config/harutal")
        );
        assert_eq!(
            roots.data_dir(),
            PathBuf::from("/home/alice/.local/share/harutal")
        );
    }

    #[test]
    fn missing_empty_or_relative_home_is_a_typed_error() {
        for values in [vec![], vec![("HOME", "")], vec![("HOME", "relative/home")]] {
            let error = XdgRoots::from_environment_variables(lookup(&values)).unwrap_err();
            assert!(matches!(error, ConfigError::HomeUnavailable { .. }));
        }
    }

    #[test]
    fn from_paths_rejects_non_absolute_home() {
        let error =
            XdgRoots::from_paths(Some(Path::new("relative")), None, None, None, None).unwrap_err();
        assert!(matches!(error, ConfigError::HomeUnavailable { .. }));
        let roots =
            XdgRoots::from_paths(Some(Path::new("/home/alice")), None, None, None, None).unwrap();
        assert_eq!(roots.home(), Path::new("/home/alice"));
    }
}
