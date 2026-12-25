//! Isolated XDG directories and deterministic keychain behavior for unit tests.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Mutex,
};

use harutal_core::SecretString;
use tempfile::TempDir;

pub(crate) struct TestXdgHome {
    _temp: TempDir,
    pub(crate) config: PathBuf,
    pub(crate) data: PathBuf,
    pub(crate) state: PathBuf,
    pub(crate) cache: PathBuf,
}

impl TestXdgHome {
    pub(crate) fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let home = Self {
            config: root.join("config"),
            data: root.join("data"),
            state: root.join("state"),
            cache: root.join("cache"),
            _temp: temp,
        };
        for path in [&home.config, &home.data, &home.state, &home.cache] {
            std::fs::create_dir_all(path).unwrap();
        }
        home
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MockKeychainError {
    Missing,
    Unavailable,
    PlatformFailure,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MockKeychainMode {
    Available,
    Unavailable,
    PlatformFailure,
}

pub(crate) struct MockKeychainBackend {
    mode: MockKeychainMode,
    entries: Mutex<BTreeMap<String, SecretString>>,
}

impl MockKeychainBackend {
    pub(crate) fn new(mode: MockKeychainMode) -> Self {
        Self {
            mode,
            entries: Mutex::new(BTreeMap::new()),
        }
    }

    pub(crate) fn get(&self, name: &str) -> Result<SecretString, MockKeychainError> {
        match self.mode {
            MockKeychainMode::Available => self
                .entries
                .lock()
                .unwrap()
                .get(name)
                .cloned()
                .ok_or(MockKeychainError::Missing),
            MockKeychainMode::Unavailable => Err(MockKeychainError::Unavailable),
            MockKeychainMode::PlatformFailure => Err(MockKeychainError::PlatformFailure),
        }
    }

    pub(crate) fn set(&self, name: &str, secret: SecretString) -> Result<(), MockKeychainError> {
        match self.mode {
            MockKeychainMode::Available => {
                self.entries.lock().unwrap().insert(name.to_owned(), secret);
                Ok(())
            }
            MockKeychainMode::Unavailable => Err(MockKeychainError::Unavailable),
            MockKeychainMode::PlatformFailure => Err(MockKeychainError::PlatformFailure),
        }
    }

    pub(crate) fn contains(&self, name: &str) -> bool {
        self.entries.lock().unwrap().contains_key(name)
    }
}

pub(crate) fn assert_secret_absent(secret: &str, outputs: &[&str]) {
    assert!(outputs.iter().all(|output| !output.contains(secret)));
}

pub(crate) fn path_ends_with(path: &Path, suffix: &str) -> bool {
    path.ends_with(suffix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mock_keychain_models_available_missing_and_unavailable_states() {
        let backend = MockKeychainBackend::new(MockKeychainMode::Available);
        assert_eq!(
            backend.get("deepseek").err(),
            Some(MockKeychainError::Missing)
        );
        backend
            .set("deepseek", SecretString::from("canary-secret"))
            .unwrap();
        assert!(backend.contains("deepseek"));
        let debug = format!("{:?}", backend.get("deepseek").unwrap());
        assert_secret_absent("canary-secret", &[debug.as_str()]);
        assert!(path_ends_with(TestXdgHome::new().data.as_path(), "data"));
        let unavailable = MockKeychainBackend::new(MockKeychainMode::Unavailable);
        assert_eq!(
            unavailable.get("deepseek").err(),
            Some(MockKeychainError::Unavailable)
        );
        let failed = MockKeychainBackend::new(MockKeychainMode::PlatformFailure);
        assert_eq!(
            failed.get("deepseek").err(),
            Some(MockKeychainError::PlatformFailure)
        );
    }

    #[test]
    fn keyring_spike_constructs_entry_without_contacting_storage() {
        let _entry = keyring::Entry::new("harutal", "m1-compile-spike").unwrap();
        let unavailable = keyring::Error::NoStorageAccess("offline probe".into());
        let platform = keyring::Error::PlatformFailure("offline probe".into());
        assert!(matches!(keyring::Error::NoEntry, keyring::Error::NoEntry));
        assert!(matches!(unavailable, keyring::Error::NoStorageAccess(_)));
        assert!(matches!(platform, keyring::Error::PlatformFailure(_)));
    }
}
