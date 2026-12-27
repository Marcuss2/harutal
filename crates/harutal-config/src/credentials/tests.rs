//! Unit tests for `credentials`.

use std::os::unix::fs::PermissionsExt as _;
use std::sync::{Arc, Mutex};

use super::*;
use crate::test_support::TestXdgHome;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FakeMode {
    Available,
    Unavailable,
    PlatformFailure,
}

#[derive(Debug)]
struct FakeState {
    mode: FakeMode,
    entries: BTreeMap<String, SecretString>,
    fail_delete: bool,
}

struct FakeKeychain {
    state: Mutex<FakeState>,
}

impl FakeKeychain {
    fn new(mode: FakeMode) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(FakeState {
                mode,
                entries: BTreeMap::new(),
                fail_delete: false,
            }),
        })
    }

    fn set_mode(&self, mode: FakeMode) {
        self.state.lock().unwrap().mode = mode;
    }

    fn insert_raw(&self, name: &str, secret: &str) {
        self.state
            .lock()
            .unwrap()
            .entries
            .insert(name.to_owned(), SecretString::from(secret.to_owned()));
    }

    fn set_fail_delete(&self, fail_delete: bool) {
        self.state.lock().unwrap().fail_delete = fail_delete;
    }

    fn contains(&self, name: &str) -> bool {
        self.state.lock().unwrap().entries.contains_key(name)
    }

    fn get_raw(&self, name: &str) -> Option<String> {
        self.state
            .lock()
            .unwrap()
            .entries
            .get(name)
            .map(|secret| secret.expose_secret().to_owned())
    }
}

impl KeychainBackend for Arc<FakeKeychain> {
    fn get(&self, name: &CredentialName) -> Result<SecretString, KeychainError> {
        let state = self.state.lock().unwrap();
        match state.mode {
            FakeMode::Available => state
                .entries
                .get(name.as_str())
                .cloned()
                .ok_or(KeychainError::Missing),
            FakeMode::Unavailable => Err(KeychainError::Unavailable),
            FakeMode::PlatformFailure => Err(KeychainError::PlatformFailure),
        }
    }

    fn set(&self, name: &CredentialName, secret: &SecretString) -> Result<(), KeychainError> {
        let mut state = self.state.lock().unwrap();
        match state.mode {
            FakeMode::Available => {
                state
                    .entries
                    .insert(name.as_str().to_owned(), secret.clone());
                Ok(())
            }
            FakeMode::Unavailable => Err(KeychainError::Unavailable),
            FakeMode::PlatformFailure => Err(KeychainError::PlatformFailure),
        }
    }

    fn delete(&self, name: &CredentialName) -> Result<(), KeychainError> {
        let mut state = self.state.lock().unwrap();
        if state.fail_delete {
            return Err(KeychainError::Other("injected delete failure".to_owned()));
        }
        match state.mode {
            FakeMode::Available => {
                if state.entries.remove(name.as_str()).is_some() {
                    Ok(())
                } else {
                    Err(KeychainError::Missing)
                }
            }
            FakeMode::Unavailable => Err(KeychainError::Unavailable),
            FakeMode::PlatformFailure => Err(KeychainError::PlatformFailure),
        }
    }
}

struct FakeEnv {
    vars: BTreeMap<String, String>,
}

impl FakeEnv {
    fn new(pairs: &[(&str, &str)]) -> Self {
        let mut vars = BTreeMap::new();
        for (key, value) in pairs {
            vars.insert((*key).to_owned(), (*value).to_owned());
        }
        Self { vars }
    }
}

impl EnvSource for FakeEnv {
    fn get(&self, variable: &EnvVarName) -> Option<SecretString> {
        self.vars
            .get(variable.as_str())
            .map(|value| SecretString::from(value.clone()))
    }
}

fn credential_name(raw: &str) -> CredentialName {
    CredentialName::parse(raw).unwrap()
}

fn credentials_path(home: &TestXdgHome) -> PathBuf {
    home.data.join("harutal").join("credentials.toml")
}

fn make_store(
    home: &TestXdgHome,
    keychain: &Arc<FakeKeychain>,
    env_pairs: &[(&str, &str)],
) -> CredentialStore {
    CredentialStore::with_env(
        credentials_path(home),
        Box::new(Arc::clone(keychain)),
        Box::new(FakeEnv::new(env_pairs)),
    )
}

fn save_fallback_entry(store: &CredentialStore, name: &str, secret: &str) {
    let outcome = store
        .save(
            &credential_name(name),
            &SecretString::from(secret.to_owned()),
        )
        .unwrap();
    assert_eq!(
        outcome.destination,
        SaveDestination::FallbackFile,
        "expected fallback save"
    );
}

#[test]
fn credential_ref_parses_strict_grammar_and_round_trips() {
    let credential = CredentialRef::parse("credential:openai").unwrap();
    assert_eq!(
        credential,
        CredentialRef::KeychainOrFallback(credential_name("openai")),
        "credential reference parses to keychain name"
    );
    assert_eq!(
        credential.to_string(),
        "credential:openai",
        "display is canonical"
    );

    let env = CredentialRef::parse("env:OPENAI_API_KEY").unwrap();
    assert_eq!(
        env,
        CredentialRef::EnvVar(EnvVarName::parse("OPENAI_API_KEY").unwrap()),
        "env reference parses to variable name"
    );
    assert_eq!(
        env.to_string(),
        "env:OPENAI_API_KEY",
        "env display is canonical"
    );

    for invalid in [
        "",
        "openai",
        "sk-live-secret-canary",
        "credential:",
        "credential:OpenAI",
        "credential:open ai",
        "credential:../escape",
        "credential:-bad",
        "credential:bad-",
        "credential:has.dot",
        "env:",
        "env:lowercase",
        "env:1DIGIT",
        "env:HAS-DASH",
        " env:OPENAI_API_KEY",
        "env:OPENAI_API_KEY ",
        "CREDENTIAL:openai",
        "credential:openai:extra",
    ] {
        let error = CredentialRef::parse(invalid).unwrap_err();
        let rendered = error.to_string();
        assert!(
            !rendered.contains("sk-live-secret-canary"),
            "invalid reference error must not echo input"
        );
    }

    let round_trip: CredentialRef = toml::Value::String("credential:deepseek".to_owned())
        .try_into()
        .unwrap();
    assert_eq!(
        round_trip,
        CredentialRef::KeychainOrFallback(credential_name("deepseek")),
        "toml value deserializes credential reference"
    );
    assert_eq!(
        toml::Value::try_from(&round_trip).unwrap(),
        toml::Value::String("credential:deepseek".to_owned()),
        "toml value serializes credential reference"
    );
    assert!(
        toml::Value::String("raw-key-value".to_owned())
            .try_into::<CredentialRef>()
            .is_err(),
        "raw key-looking value is rejected by serde"
    );
    assert!(
        toml::Value::String("credential:UPPER".to_owned())
            .try_into::<CredentialRef>()
            .is_err(),
        "uppercase credential name is rejected by serde"
    );
}

#[test]
fn credential_name_and_env_var_validation_is_strict() {
    assert!(CredentialName::parse("a").is_ok(), "single letter is valid");
    assert!(
        CredentialName::parse("openai-key_2").is_ok(),
        "letters digits underscore dash are valid"
    );
    assert!(
        CredentialName::parse(&"a".repeat(MAX_CREDENTIAL_NAME_LEN)).is_ok(),
        "max length is valid"
    );
    assert!(
        CredentialName::parse(&"a".repeat(MAX_CREDENTIAL_NAME_LEN + 1)).is_err(),
        "over-long name is rejected"
    );
    for invalid in ["", "-a", "_a", "a-", "a_", "A", "a b", "a/b", "a.b", "a:b"] {
        assert!(
            CredentialName::parse(invalid).is_err(),
            "invalid credential name is rejected"
        );
    }
    assert!(
        EnvVarName::parse("_PRIVATE").is_ok(),
        "leading underscore is valid"
    );
    assert!(
        EnvVarName::parse("A_1").is_ok(),
        "digits and underscore are valid"
    );
    assert!(
        EnvVarName::parse(&"A".repeat(MAX_ENV_VAR_NAME_LEN)).is_ok(),
        "max env length is valid"
    );
    for invalid in ["", "1A", "a", "A-B", "A B", "A:B"] {
        assert!(
            EnvVarName::parse(invalid).is_err(),
            "invalid env var name is rejected"
        );
    }
}

#[test]
fn keychain_is_preferred_and_resolves_with_keychain_source() {
    let home = TestXdgHome::new();
    let keychain = FakeKeychain::new(FakeMode::Available);
    let store = make_store(&home, &keychain, &[]);
    let name = credential_name("deepseek");
    let secret = SecretString::from("sk-keychain-canary-1234".to_owned());

    let outcome = store.save(&name, &secret).unwrap();
    assert_eq!(
        outcome.destination,
        SaveDestination::Keychain,
        "keychain is the preferred destination"
    );
    assert_eq!(
        outcome.fallback_cleanup,
        Some(FallbackCleanup::NothingToRemove),
        "no fallback entry existed to clean"
    );
    assert_eq!(
        keychain.get_raw("deepseek").as_deref(),
        Some("sk-keychain-canary-1234"),
        "secret is stored in keychain"
    );
    assert!(
        !credentials_path(&home).exists(),
        "fallback file is not created when keychain succeeds"
    );

    let resolved = store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(name.clone()))
        .unwrap();
    assert_eq!(
        resolved.source(),
        CredentialSource::Keychain,
        "source is keychain"
    );
    assert_eq!(
        resolved.secret().expose_secret(),
        "sk-keychain-canary-1234",
        "resolved secret matches"
    );
    assert!(resolved.warnings().is_empty(), "keychain has no warnings");
    assert!(
        resolved.fallback_path().is_none(),
        "no fallback path for keychain"
    );
}

#[test]
fn keychain_unavailable_save_falls_back_to_0600_file_and_resolves_file_source() {
    let home = TestXdgHome::new();
    let keychain = FakeKeychain::new(FakeMode::Unavailable);
    let store = make_store(&home, &keychain, &[]);
    let name = credential_name("openai");
    let secret = SecretString::from("sk-file-canary-9876".to_owned());

    let outcome = store.save(&name, &secret).unwrap();
    assert_eq!(
        outcome.destination,
        SaveDestination::FallbackFile,
        "unavailable keychain falls back to file"
    );
    assert_eq!(
        outcome.keychain_error,
        Some(KeychainError::Unavailable),
        "keychain failure is surfaced"
    );
    assert!(
        outcome
            .warnings
            .contains(&CredentialWarning::KeychainUnavailable),
        "keychain unavailable warning is present"
    );
    assert!(
        outcome
            .warnings
            .contains(&CredentialWarning::FallbackFileUnencrypted {
                path: credentials_path(&home),
            }),
        "fallback file warning is present"
    );

    let path = credentials_path(&home);
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "fallback file is created with mode 0600");
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(raw.contains("version = 1"), "file has mandatory version");
    assert!(raw.contains("[credentials]"), "file has credentials table");
    assert!(
        raw.contains("sk-file-canary-9876"),
        "file stores the secret"
    );

    let resolved = store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(name))
        .unwrap();
    assert_eq!(resolved.source(), CredentialSource::File, "source is file");
    assert_eq!(
        resolved.secret().expose_secret(),
        "sk-file-canary-9876",
        "file secret resolves"
    );
    assert_eq!(
        resolved.fallback_path(),
        Some(credentials_path(&home).as_path()),
        "fallback path is reported"
    );
    assert!(
        resolved
            .warnings()
            .contains(&CredentialWarning::FallbackFileUnencrypted {
                path: credentials_path(&home),
            }),
        "file warning is attached to resolution"
    );
}

#[test]
fn platform_failure_save_falls_back_to_file() {
    let home = TestXdgHome::new();
    let keychain = FakeKeychain::new(FakeMode::PlatformFailure);
    let store = make_store(&home, &keychain, &[]);
    let name = credential_name("openai");
    let outcome = store
        .save(&name, &SecretString::from("sk-platform-1234".to_owned()))
        .unwrap();
    assert_eq!(
        outcome.destination,
        SaveDestination::FallbackFile,
        "platform failure falls back to file"
    );
    assert_eq!(
        outcome.keychain_error,
        Some(KeychainError::PlatformFailure),
        "platform failure is surfaced"
    );
    assert_eq!(
        keychain.get_raw("openai"),
        None,
        "keychain does not contain the secret"
    );
}

#[test]
fn latest_write_wins_fallback_entry_overrides_stale_keychain_until_keychain_save() {
    let home = TestXdgHome::new();
    let keychain = FakeKeychain::new(FakeMode::Available);
    let store = make_store(&home, &keychain, &[]);
    let name = credential_name("openai");

    // First save succeeds in the keychain.
    store
        .save(&name, &SecretString::from("sk-stale-keychain".to_owned()))
        .unwrap();
    assert_eq!(
        keychain.get_raw("openai").as_deref(),
        Some("sk-stale-keychain"),
        "stale keychain value exists"
    );

    // Keychain becomes unavailable and a newer save goes to the fallback file.
    keychain.set_mode(FakeMode::Unavailable);
    let outcome = store
        .save(&name, &SecretString::from("sk-newer-file".to_owned()))
        .unwrap();
    assert_eq!(
        outcome.destination,
        SaveDestination::FallbackFile,
        "newer save lands in fallback file"
    );

    // Keychain returns with the stale value; the fallback entry must still win.
    keychain.set_mode(FakeMode::Available);
    let resolved = store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(name.clone()))
        .unwrap();
    assert_eq!(
        resolved.source(),
        CredentialSource::File,
        "newer file entry wins"
    );
    assert_eq!(
        resolved.secret().expose_secret(),
        "sk-newer-file",
        "stale keychain value is not served"
    );
    assert_eq!(
        keychain.get_raw("openai").as_deref(),
        Some("sk-stale-keychain"),
        "stale keychain value is still present"
    );

    // A later successful keychain save removes the fallback entry and wins.
    let outcome = store
        .save(&name, &SecretString::from("sk-newest-keychain".to_owned()))
        .unwrap();
    assert_eq!(
        outcome.destination,
        SaveDestination::Keychain,
        "keychain save succeeds"
    );
    assert_eq!(
        outcome.fallback_cleanup,
        Some(FallbackCleanup::Removed {
            path: credentials_path(&home),
        }),
        "fallback entry is removed"
    );
    let resolved = store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(name))
        .unwrap();
    assert_eq!(
        resolved.source(),
        CredentialSource::Keychain,
        "keychain wins again"
    );
    assert_eq!(
        resolved.secret().expose_secret(),
        "sk-newest-keychain",
        "newest keychain value is served"
    );
}

#[test]
fn keychain_save_removes_only_same_name_fallback_entry() {
    let home = TestXdgHome::new();
    let keychain = FakeKeychain::new(FakeMode::Unavailable);
    let store = make_store(&home, &keychain, &[]);
    save_fallback_entry(&store, "alpha", "sk-alpha-file-1111");
    save_fallback_entry(&store, "beta", "sk-beta-file-2222");

    keychain.set_mode(FakeMode::Available);
    let outcome = store
        .save(
            &credential_name("alpha"),
            &SecretString::from("sk-alpha-keychain-3333".to_owned()),
        )
        .unwrap();
    assert_eq!(
        outcome.fallback_cleanup,
        Some(FallbackCleanup::Removed {
            path: credentials_path(&home),
        }),
        "alpha fallback entry removed"
    );

    let alpha = store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(credential_name("alpha")))
        .unwrap();
    assert_eq!(
        alpha.source(),
        CredentialSource::Keychain,
        "alpha now uses keychain"
    );
    assert_eq!(
        alpha.secret().expose_secret(),
        "sk-alpha-keychain-3333",
        "alpha secret is the keychain value"
    );

    let beta = store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(credential_name("beta")))
        .unwrap();
    assert_eq!(
        beta.source(),
        CredentialSource::File,
        "beta remains in fallback file"
    );
    assert_eq!(
        beta.secret().expose_secret(),
        "sk-beta-file-2222",
        "beta fallback secret is preserved"
    );
}

#[test]
fn keychain_save_cleanup_failure_is_surfaced_and_retried_next_save() {
    let home = TestXdgHome::new();
    let keychain = FakeKeychain::new(FakeMode::Unavailable);
    let store = make_store(&home, &keychain, &[]);
    save_fallback_entry(&store, "openai", "sk-stale-file-4444");
    let path = credentials_path(&home);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();

    keychain.set_mode(FakeMode::Available);
    let outcome = store
        .save(
            &credential_name("openai"),
            &SecretString::from("sk-keychain-5555".to_owned()),
        )
        .unwrap();
    assert_eq!(
        outcome.destination,
        SaveDestination::Keychain,
        "keychain save still succeeds"
    );
    match outcome.fallback_cleanup {
        Some(FallbackCleanup::Failed {
            path: failed_path,
            error,
        }) => {
            assert_eq!(failed_path, path, "cleanup failure names the fallback file");
            assert!(
                error.contains("insecure") || error.contains("grant"),
                "cleanup failure explains the permission refusal"
            );
            assert!(
                !error.contains("sk-stale-file-4444"),
                "cleanup failure must not include the secret"
            );
        }
        other => panic!("expected surfaced cleanup failure, got {other:?}"),
    }

    // Fixing permissions and saving again retries cleanup successfully.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let outcome = store
        .save(
            &credential_name("openai"),
            &SecretString::from("sk-keychain-6666".to_owned()),
        )
        .unwrap();
    assert_eq!(
        outcome.fallback_cleanup,
        Some(FallbackCleanup::Removed { path: path.clone() }),
        "next save retries cleanup"
    );
    let resolved = store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(credential_name(
            "openai",
        )))
        .unwrap();
    assert_eq!(
        resolved.source(),
        CredentialSource::Keychain,
        "keychain is authoritative"
    );
    assert_eq!(
        resolved.secret().expose_secret(),
        "sk-keychain-6666",
        "stale fallback secret is gone"
    );
}

#[test]
fn missing_in_both_stores_is_typed_not_found() {
    let home = TestXdgHome::new();
    let keychain = FakeKeychain::new(FakeMode::Available);
    let store = make_store(&home, &keychain, &[]);
    let error = store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(credential_name(
            "openai",
        )))
        .unwrap_err();
    assert!(
        matches!(&error, CredentialError::NotFound { name } if name.as_str() == "openai"),
        "missing in both stores is a typed NotFound error"
    );
}

#[test]
fn keychain_unavailable_without_fallback_entry_is_typed_error() {
    let home = TestXdgHome::new();
    let keychain = FakeKeychain::new(FakeMode::Unavailable);
    let store = make_store(&home, &keychain, &[]);
    let error = store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(credential_name(
            "openai",
        )))
        .unwrap_err();
    assert!(
        matches!(
            &error,
            CredentialError::KeychainUnavailable {
                name,
                keychain: KeychainError::Unavailable,
            } if name.as_str() == "openai"
        ),
        "unavailable keychain with no fallback entry is typed"
    );
    let preview = store.preview_name(&credential_name("openai")).unwrap();
    assert!(!preview.configured, "preview reports not configured");
    assert_eq!(
        preview.warnings,
        vec![CredentialWarning::KeychainUnavailable],
        "preview carries the keychain warning"
    );
}

#[test]
fn explicit_env_reference_resolves_only_from_environment() {
    let home = TestXdgHome::new();
    let keychain = FakeKeychain::new(FakeMode::Available);
    let store = make_store(
        &home,
        &keychain,
        &[("OPENAI_API_KEY", "sk-env-canary-7777"), ("EMPTY_VAR", "")],
    );

    let reference = CredentialRef::parse("env:OPENAI_API_KEY").unwrap();
    let resolved = store.resolve_with_source(&reference).unwrap();
    assert_eq!(resolved.source(), CredentialSource::Env, "source is env");
    assert_eq!(
        resolved.secret().expose_secret(),
        "sk-env-canary-7777",
        "env value resolves"
    );
    assert!(resolved.warnings().is_empty(), "env has no warnings");

    let missing = store
        .resolve_with_source(&CredentialRef::parse("env:UNSET_VAR").unwrap())
        .unwrap_err();
    assert!(
        matches!(missing, CredentialError::EnvMissing { .. }),
        "unset env var is typed"
    );

    let empty = store
        .resolve_with_source(&CredentialRef::parse("env:EMPTY_VAR").unwrap())
        .unwrap_err();
    assert!(
        matches!(empty, CredentialError::EnvEmpty { .. }),
        "empty env var is typed"
    );

    let preview = store.preview(&reference).unwrap();
    assert!(preview.configured, "env preview is configured");
    assert_eq!(
        preview.source,
        Some(CredentialSource::Env),
        "preview source is env"
    );
    assert_eq!(preview.len, 18, "preview reports length");
    assert_eq!(
        preview.last_4.as_deref(),
        Some("7777"),
        "preview shows last four"
    );
}

#[test]
fn credential_reference_never_falls_back_to_environment() {
    let home = TestXdgHome::new();
    let keychain = FakeKeychain::new(FakeMode::Available);
    let store = make_store(
        &home,
        &keychain,
        &[
            ("OPENAI_API_KEY", "sk-ambient-env"),
            ("OPENAI", "sk-ambient-env-2"),
        ],
    );
    let error = store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(credential_name(
            "openai",
        )))
        .unwrap_err();
    assert!(
        matches!(error, CredentialError::NotFound { .. }),
        "credential reference does not consult environment"
    );
    assert!(
        !error.to_string().contains("sk-ambient-env"),
        "error does not expose ambient env value"
    );
}

#[test]
fn temp_file_is_created_0600_and_no_temp_files_remain() {
    let home = TestXdgHome::new();
    let keychain = FakeKeychain::new(FakeMode::Unavailable);
    let store = make_store(&home, &keychain, &[]);
    save_fallback_entry(&store, "openai", "sk-mode-canary-8888");

    let path = credentials_path(&home);
    let parent = path.parent().unwrap();
    let entries: Vec<String> = std::fs::read_dir(parent)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        entries,
        vec!["credentials.toml".to_owned()],
        "no temp files remain"
    );
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "rewritten file keeps mode 0600");

    // Overwriting an existing valid file also leaves mode 0600.
    save_fallback_entry(&store, "openai", "sk-mode-canary-9999");
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "second write keeps mode 0600");
}

#[test]
fn create_temp_file_is_exclusive_and_0600_at_open() {
    let home = TestXdgHome::new();
    let dir = home.data.join("creds");
    std::fs::create_dir_all(&dir).unwrap();
    let target = dir.join("credentials.toml");
    let (path, file) = create_temp_file(&dir, &target).unwrap();
    let mode = file.metadata().unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "temp file is created with mode 0600 at open");
    let (second_path, second_file) = create_temp_file(&dir, &target).unwrap();
    assert_ne!(path, second_path, "temp file names are unique");
    assert_eq!(
        second_file.metadata().unwrap().permissions().mode() & 0o777,
        0o600,
        "second temp file is also 0600 at open"
    );
    drop(file);
    drop(second_file);
    std::fs::remove_file(&path).unwrap();
    std::fs::remove_file(&second_path).unwrap();
}

#[test]
fn symlink_fallback_file_is_rejected() {
    let home = TestXdgHome::new();
    let keychain = FakeKeychain::new(FakeMode::Available);
    let store = make_store(&home, &keychain, &[]);
    let path = credentials_path(&home);
    let parent = path.parent().unwrap();
    std::fs::create_dir_all(parent).unwrap();
    let target = parent.join("real-credentials.toml");
    std::fs::write(
        &target,
        "version = 1\n[credentials]\nopenai = \"sk-symlink-target\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::symlink(&target, &path).unwrap();

    let error = store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(credential_name(
            "openai",
        )))
        .unwrap_err();
    assert!(
        matches!(
            error,
            CredentialError::InsecureFallbackFile {
                reason: InsecureFileReason::Symlink,
                ..
            }
        ),
        "symlink fallback file is rejected"
    );

    keychain.set_mode(FakeMode::Unavailable);
    let error = store
        .save(
            &credential_name("openai"),
            &SecretString::from("sk-new-symlink-save".to_owned()),
        )
        .unwrap_err();
    assert!(
        matches!(error, CredentialError::SaveFailed { .. }),
        "fallback save refuses symlinked file"
    );
    assert!(
        !error.to_string().contains("sk-new-symlink-save")
            && !error.to_string().contains("sk-symlink-target"),
        "symlink error does not leak secrets"
    );
}

#[test]
fn broad_fallback_file_permissions_0640_and_0644_are_rejected() {
    let home = TestXdgHome::new();
    let keychain = FakeKeychain::new(FakeMode::Unavailable);
    let store = make_store(&home, &keychain, &[]);
    save_fallback_entry(&store, "openai", "sk-perm-canary-1010");
    let path = credentials_path(&home);

    for mode_bits in [0o640, 0o644] {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode_bits)).unwrap();
        let error = store
            .resolve_with_source(&CredentialRef::KeychainOrFallback(credential_name(
                "openai",
            )))
            .unwrap_err();
        match error {
            CredentialError::InsecureFallbackFile {
                reason: InsecureFileReason::BroadPermissions { mode },
                ..
            } => assert_eq!(mode, mode_bits, "reported mode matches file mode"),
            other => panic!("expected broad-permission rejection, got {other:?}"),
        }
        assert!(
            !error.to_string().contains("sk-perm-canary-1010"),
            "permission error does not leak secret"
        );
        let save_error = store
            .save(
                &credential_name("openai"),
                &SecretString::from("sk-perm-save-2020".to_owned()),
            )
            .unwrap_err();
        assert!(
            matches!(save_error, CredentialError::SaveFailed { .. }),
            "fallback save refuses a broad-permission file"
        );
        assert!(
            !save_error.to_string().contains("sk-perm-canary-1010")
                && !save_error.to_string().contains("sk-perm-save-2020"),
            "broad-permission save error does not leak secrets"
        );
    }
}

#[test]
fn malformed_fallback_file_errors_never_echo_secret() {
    let home = TestXdgHome::new();
    let keychain = FakeKeychain::new(FakeMode::Available);
    let store = make_store(&home, &keychain, &[]);
    let path = credentials_path(&home);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        "version = 1\n[credentials]\nopenai = \"sk-malformed-canary\"\nbroken = [\n",
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

    let error = store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(credential_name(
            "openai",
        )))
        .unwrap_err();
    assert!(
        matches!(error, CredentialError::MalformedFallbackFile { .. }),
        "malformed TOML is a typed error"
    );
    assert!(
        !error.to_string().contains("sk-malformed-canary"),
        "malformed TOML error does not echo file contents"
    );
}

#[test]
fn fallback_file_requires_version_one_and_credentials_table() {
    let home = TestXdgHome::new();
    let keychain = FakeKeychain::new(FakeMode::Available);
    let store = make_store(&home, &keychain, &[]);
    let path = credentials_path(&home);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();

    for (body, needle) in [
        ("[credentials]\nopenai = \"sk-version-secret\"\n", "missing"),
        (
            "version = 2\n[credentials]\nopenai = \"sk-version-secret\"\n",
            "version 2",
        ),
        ("version = \"1\"\n[credentials]\n", "integer 1"),
        ("version = 1\nopenai = \"sk-version-secret\"\n", "missing"),
        ("version = 1\n[credentials]\nopenai = 5\n", "strings"),
        (
            "version = 1\n[credentials]\nBad = \"sk-version-secret\"\n",
            "invalid credential name",
        ),
        (
            "version = 1\nextra = \"sk-version-secret\"\n[credentials]\nopenai = \"sk-version-secret\"\n",
            "unexpected",
        ),
    ] {
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let error = store
            .resolve_with_source(&CredentialRef::KeychainOrFallback(credential_name(
                "openai",
            )))
            .unwrap_err();
        assert!(
            matches!(error, CredentialError::MalformedFallbackFile { .. }),
            "malformed schema is a typed error for {needle}"
        );
        let rendered = error.to_string();
        assert!(
            rendered.contains(needle),
            "error describes the schema problem: {rendered}"
        );
        assert!(
            !rendered.contains("sk-version-secret"),
            "schema error does not leak secret"
        );
    }
}

#[test]
fn fallback_file_round_trips_multiple_entries_and_preserves_existing() {
    let home = TestXdgHome::new();
    let keychain = FakeKeychain::new(FakeMode::Unavailable);
    let store = make_store(&home, &keychain, &[]);
    save_fallback_entry(&store, "alpha", "sk-alpha-1212");
    save_fallback_entry(&store, "beta", "sk-beta-3434");

    for (name, expected) in [("alpha", "sk-alpha-1212"), ("beta", "sk-beta-3434")] {
        let resolved = store
            .resolve_with_source(&CredentialRef::KeychainOrFallback(credential_name(name)))
            .unwrap();
        assert_eq!(
            resolved.source(),
            CredentialSource::File,
            "entry is in file"
        );
        assert_eq!(
            resolved.secret().expose_secret(),
            expected,
            "entry value round-trips"
        );
    }
}

#[test]
fn clear_removes_entries_from_both_stores() {
    let home = TestXdgHome::new();
    let keychain = FakeKeychain::new(FakeMode::Unavailable);
    let store = make_store(&home, &keychain, &[]);
    let name = credential_name("openai");
    save_fallback_entry(&store, "openai", "sk-clear-file-5656");
    keychain.insert_raw("openai", "sk-clear-keychain-7878");
    keychain.set_mode(FakeMode::Available);

    store.delete(&name).unwrap();
    assert!(!keychain.contains("openai"), "keychain entry is deleted");
    let error = store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(name))
        .unwrap_err();
    assert!(
        matches!(error, CredentialError::NotFound { .. }),
        "credential is gone from both stores"
    );
    // Deleting an already-absent credential is idempotent.
    store.delete(&credential_name("openai")).unwrap();
}

#[test]
fn keychain_delete_failure_is_surfaced() {
    let home = TestXdgHome::new();
    let keychain = FakeKeychain::new(FakeMode::Available);
    let store = make_store(&home, &keychain, &[]);
    let name = credential_name("openai");
    keychain.insert_raw("openai", "sk-delete-fail-1111");
    keychain.set_fail_delete(true);
    let error = store.delete(&name).unwrap_err();
    assert!(
        matches!(error, CredentialError::KeychainDeleteFailed { .. }),
        "keychain delete failure is surfaced as a typed error"
    );
    assert!(
        !error.to_string().contains("sk-delete-fail-1111"),
        "delete failure does not leak secret"
    );
    keychain.set_fail_delete(false);
    store.delete(&name).unwrap();
    assert!(
        !keychain.contains("openai"),
        "retry deletes the keychain entry"
    );
}

#[test]
fn delete_surfaces_keychain_failure_after_removing_fallback() {
    let home = TestXdgHome::new();
    let keychain = FakeKeychain::new(FakeMode::Unavailable);
    let store = make_store(&home, &keychain, &[]);
    save_fallback_entry(&store, "openai", "sk-delete-fallback-9090");
    let error = store.delete(&credential_name("openai")).unwrap_err();
    assert!(
        matches!(error, CredentialError::KeychainDeleteFailed { .. }),
        "unavailable keychain delete failure is surfaced"
    );
    assert!(
        !error.to_string().contains("sk-delete-fallback-9090"),
        "delete error does not leak secret"
    );
    keychain.set_mode(FakeMode::Available);
    assert!(
        !keychain.contains("openai"),
        "keychain never held the entry"
    );
    let preview = store.preview_name(&credential_name("openai")).unwrap();
    assert!(!preview.configured, "fallback entry was still removed");
}

#[test]
fn save_fails_typed_when_keychain_and_fallback_both_fail() {
    let home = TestXdgHome::new();
    let keychain = FakeKeychain::new(FakeMode::Unavailable);
    let store = make_store(&home, &keychain, &[]);
    // Make the parent path a regular file so directory creation fails.
    std::fs::create_dir_all(&home.data).unwrap();
    let blocker = home.data.join("harutal");
    std::fs::write(&blocker, "not a directory").unwrap();

    let error = store
        .save(
            &credential_name("openai"),
            &SecretString::from("sk-both-fail-canary".to_owned()),
        )
        .unwrap_err();
    assert!(
        matches!(error, CredentialError::SaveFailed { .. }),
        "both-store failure is typed"
    );
    let rendered = error.to_string();
    assert!(
        !rendered.contains("sk-both-fail-canary"),
        "save failure does not leak secret"
    );
}

#[test]
fn empty_secret_is_rejected() {
    let home = TestXdgHome::new();
    let keychain = FakeKeychain::new(FakeMode::Available);
    let store = make_store(&home, &keychain, &[]);
    let error = store
        .save(
            &credential_name("openai"),
            &SecretString::from(String::new()),
        )
        .unwrap_err();
    assert!(
        matches!(error, CredentialError::EmptySecret { .. }),
        "empty secret is rejected"
    );
    assert!(!keychain.contains("openai"), "keychain is untouched");
}

#[test]
fn preview_masks_short_and_long_secrets() {
    let home = TestXdgHome::new();
    let keychain = FakeKeychain::new(FakeMode::Available);
    let store = make_store(&home, &keychain, &[]);
    let long_name = credential_name("long");
    let short_name = credential_name("short");
    store
        .save(
            &long_name,
            &SecretString::from("sk-preview-canary-abcd".to_owned()),
        )
        .unwrap();
    store
        .save(&short_name, &SecretString::from("tiny".to_owned()))
        .unwrap();

    let long_preview = store.preview_name(&long_name).unwrap();
    assert!(long_preview.configured, "long credential configured");
    assert_eq!(
        long_preview.source,
        Some(CredentialSource::Keychain),
        "source shown"
    );
    assert_eq!(long_preview.len, 22, "length shown");
    assert_eq!(
        long_preview.last_4.as_deref(),
        Some("abcd"),
        "last four shown"
    );
    let debug = format!("{long_preview:?}");
    assert!(
        !debug.contains("sk-preview-canary-abcd"),
        "preview debug does not contain full secret"
    );

    let short_preview = store.preview_name(&short_name).unwrap();
    assert!(short_preview.configured, "short credential configured");
    assert_eq!(short_preview.len, 4, "short length shown");
    assert_eq!(
        short_preview.last_4, None,
        "secrets of four chars or fewer are fully masked"
    );
    let debug = format!("{short_preview:?}");
    assert!(
        !debug.contains("tiny"),
        "short secret is not exposed by preview"
    );
}

#[test]
fn no_secret_leaks_through_errors_debug_or_resolved_debug() {
    let home = TestXdgHome::new();
    let keychain = FakeKeychain::new(FakeMode::Available);
    let store = make_store(&home, &keychain, &[]);
    let canary = "sk-leak-canary-0123456789";
    let name = credential_name("openai");
    let secret = SecretString::from(canary.to_owned());

    let outcome = store.save(&name, &secret).unwrap();
    let outcome_debug = format!("{outcome:?}");
    assert!(
        !outcome_debug.contains(canary),
        "save outcome debug is secret-free"
    );
    assert!(
        !format!("{store:?}").contains(canary),
        "store debug is secret-free"
    );

    let resolved = store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(name.clone()))
        .unwrap();
    let resolved_debug = format!("{resolved:?}");
    assert!(
        resolved_debug.contains("[REDACTED]"),
        "resolved debug marks secret as redacted"
    );
    assert!(
        !resolved_debug.contains(canary),
        "resolved debug is secret-free"
    );

    let missing = store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(credential_name(
            "missing",
        )))
        .unwrap_err();
    assert!(
        !missing.to_string().contains(canary),
        "missing error is secret-free"
    );

    let invalid = CredentialRef::parse(canary).unwrap_err();
    assert!(
        !invalid.to_string().contains(canary),
        "invalid reference error does not echo raw input"
    );
    assert!(
        !format!("{invalid:?}").contains(canary),
        "invalid reference debug does not echo raw input"
    );

    let insecure_path = credentials_path(&home);
    std::fs::create_dir_all(insecure_path.parent().unwrap()).unwrap();
    std::fs::write(
        &insecure_path,
        "version = 1\n[credentials]\nopenai = \"sk-other-file-secret\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&insecure_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let insecure = store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(name))
        .unwrap_err();
    assert!(
        !insecure.to_string().contains(canary) && !format!("{insecure:?}").contains(canary),
        "insecure file error is secret-free"
    );
}

#[test]
fn derive_provider_env_var_and_credential_name_are_deterministic() {
    assert_eq!(
        derive_provider_env_var("fireworks-nexus").as_str(),
        "FIREWORKS_NEXUS_API_KEY"
    );
    assert_eq!(derive_provider_env_var("openai").as_str(), "OPENAI_API_KEY");
    assert_eq!(
        derive_provider_env_var("my.local/vllm").as_str(),
        "MY_LOCAL_VLLM_API_KEY"
    );
    assert_eq!(
        derive_provider_env_var("123-api").as_str(),
        "_123_API_API_KEY"
    );
    assert_eq!(
        derive_provider_credential_name("fireworks-nexus").as_str(),
        "fireworks-nexus"
    );
    assert_eq!(
        derive_provider_credential_name("My.Local/API").as_str(),
        "my-local-api"
    );
}

#[test]
fn os_keychain_maps_keyring_errors_without_contacting_storage() {
    assert!(
        matches!(
            map_keyring_error(keyring::Error::NoEntry),
            KeychainError::Missing
        ),
        "NoEntry maps to Missing"
    );
    assert!(
        matches!(
            map_keyring_error(keyring::Error::NoStorageAccess("offline".into())),
            KeychainError::Unavailable
        ),
        "NoStorageAccess maps to Unavailable"
    );
    assert!(
        matches!(
            map_keyring_error(keyring::Error::PlatformFailure("offline".into())),
            KeychainError::PlatformFailure
        ),
        "PlatformFailure maps to PlatformFailure"
    );
    let bad = map_keyring_error(keyring::Error::BadEncoding(vec![0x66, 0x6f]));
    assert!(
        matches!(bad, KeychainError::Other(_))
            && !bad
                .to_string()
                .contains(String::from_utf8(vec![0x66, 0x6f]).unwrap().as_str()),
        "BadEncoding maps to a sanitized Other error"
    );
    assert!(
        OsKeychain::entry(&credential_name("m1-config-spike")).is_ok(),
        "OsKeychain constructs the service/account entry without storage access"
    );
    assert_eq!(KEYCHAIN_SERVICE, "harutal", "service name matches ADR 0021");
}

#[test]
fn resolver_trait_delegates_to_store() {
    let home = TestXdgHome::new();
    let keychain = FakeKeychain::new(FakeMode::Available);
    let store = make_store(&home, &keychain, &[]);
    let resolver: &dyn CredentialResolver<
        Reference = CredentialRef,
        Name = CredentialName,
        Outcome = SaveOutcome,
        Error = CredentialError,
    > = &store;

    let name = credential_name("trait");
    let secret = SecretString::from("sk-trait-canary".to_owned());
    let outcome = resolver.save(&name, &secret).unwrap();
    assert_eq!(
        outcome.destination,
        SaveDestination::Keychain,
        "trait save uses keychain"
    );
    let resolved = resolver
        .resolve(&CredentialRef::KeychainOrFallback(name.clone()))
        .unwrap();
    assert_eq!(
        resolved.expose_secret(),
        "sk-trait-canary",
        "trait resolve returns secret"
    );
    resolver.delete(&name).unwrap();
    assert!(
        !keychain.contains("trait"),
        "trait delete removes keychain entry"
    );
}

#[test]
fn store_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<CredentialStore>();
}
