//! Adversarial credential-hardening regression tests for the ADR 0021/0027 fallback store.
//!
//! Exercises only the public `harutal_config::credentials` API with deterministic in-memory
//! keychain/environment backends and isolated temp XDG roots; no test touches the host keychain.

#![expect(
    clippy::unwrap_used,
    reason = "integration test helpers treat panics as assertion failures"
)]

use std::collections::BTreeMap;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use harutal_config::credentials::{
    CredentialError, CredentialName, CredentialRef, CredentialSource, CredentialStore,
    CredentialWarning, EnvSource, EnvVarName, FallbackCleanup, InsecureFileReason, KeychainBackend,
    KeychainError, SaveDestination,
};
use harutal_core::SecretString;
use secrecy::ExposeSecret as _;
use tempfile::TempDir;

const CANARY: &str = "hrtl-file-canary-7f3a9c2e1b4d";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FakeMode {
    Available,
    Unavailable,
    PlatformFailure,
}

#[derive(Clone)]
struct FakeKeychain {
    mode: Arc<Mutex<FakeMode>>,
    entries: Arc<Mutex<BTreeMap<String, SecretString>>>,
}

impl FakeKeychain {
    fn new(mode: FakeMode) -> Self {
        Self {
            mode: Arc::new(Mutex::new(mode)),
            entries: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    fn set_mode(&self, mode: FakeMode) {
        *self.mode.lock().unwrap() = mode;
    }

    fn insert_raw(&self, name: &str, secret: &str) {
        self.entries
            .lock()
            .unwrap()
            .insert(name.to_owned(), SecretString::from(secret.to_owned()));
    }

    fn get_raw(&self, name: &str) -> Option<String> {
        self.entries
            .lock()
            .unwrap()
            .get(name)
            .map(|secret| secret.expose_secret().to_owned())
    }
}

impl KeychainBackend for FakeKeychain {
    fn get(&self, name: &CredentialName) -> Result<SecretString, KeychainError> {
        let mode = *self.mode.lock().unwrap();
        let entries = self.entries.lock().unwrap();
        match mode {
            FakeMode::Available => entries
                .get(name.as_str())
                .cloned()
                .ok_or(KeychainError::Missing),
            FakeMode::Unavailable => Err(KeychainError::Unavailable),
            FakeMode::PlatformFailure => Err(KeychainError::PlatformFailure),
        }
    }

    fn set(&self, name: &CredentialName, secret: &SecretString) -> Result<(), KeychainError> {
        let mode = *self.mode.lock().unwrap();
        match mode {
            FakeMode::Available => {
                self.entries
                    .lock()
                    .unwrap()
                    .insert(name.as_str().to_owned(), secret.clone());
                Ok(())
            }
            FakeMode::Unavailable => Err(KeychainError::Unavailable),
            FakeMode::PlatformFailure => Err(KeychainError::PlatformFailure),
        }
    }

    fn delete(&self, name: &CredentialName) -> Result<(), KeychainError> {
        let mode = *self.mode.lock().unwrap();
        match mode {
            FakeMode::Available => {
                if self.entries.lock().unwrap().remove(name.as_str()).is_some() {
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

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    keychain: FakeKeychain,
    store: CredentialStore,
}

impl Fixture {
    fn new(mode: FakeMode) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let data_home = root.join("xdg-data");
        let keychain = FakeKeychain::new(mode);
        let store = CredentialStore::with_env(
            credentials_path_for(&data_home),
            Box::new(keychain.clone()),
            Box::new(FakeEnv::new(&[])),
        );
        Self {
            _temp: temp,
            root,
            keychain,
            store,
        }
    }

    fn credentials_path(&self) -> PathBuf {
        self.store.credentials_file().to_path_buf()
    }

    fn parent(&self) -> PathBuf {
        self.credentials_path().parent().unwrap().to_path_buf()
    }
}

fn credentials_path_for(data_home: &Path) -> PathBuf {
    data_home.join("harutal").join("credentials.toml")
}

fn credential_name(raw: &str) -> CredentialName {
    CredentialName::parse(raw).unwrap()
}

fn secret(raw: &str) -> SecretString {
    SecretString::from(raw.to_owned())
}

fn file_mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn write_private(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn fallback_file_is_created_0600_at_open_with_private_parent_and_no_temp_leftovers() {
    let fixture = Fixture::new(FakeMode::Unavailable);
    let outcome = fixture
        .store
        .save(&credential_name("openai"), &secret("sk-file-first-1111"))
        .unwrap();
    assert_eq!(
        outcome.destination,
        SaveDestination::FallbackFile,
        "unavailable keychain falls back to the file"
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
        "keychain unavailable warning is surfaced"
    );
    assert!(
        outcome
            .warnings
            .contains(&CredentialWarning::FallbackFileUnencrypted {
                path: fixture.credentials_path(),
            }),
        "unencrypted fallback warning is surfaced"
    );

    let path = fixture.credentials_path();
    assert_eq!(file_mode(&path), 0o600, "fallback file is 0600");
    assert_eq!(
        file_mode(&fixture.parent()),
        0o700,
        "created fallback parent directory is user-only"
    );
    let names: Vec<String> = std::fs::read_dir(fixture.parent())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        vec!["credentials.toml".to_owned()],
        "no temp files remain"
    );

    let resolved = fixture
        .store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(credential_name(
            "openai",
        )))
        .unwrap();
    assert_eq!(resolved.source(), CredentialSource::File, "source is file");
    assert_eq!(
        resolved.secret().expose_secret(),
        "sk-file-first-1111",
        "fallback secret resolves"
    );
    assert!(
        resolved
            .warnings()
            .contains(&CredentialWarning::FallbackFileUnencrypted { path: path.clone() }),
        "resolution reports the unencrypted file warning"
    );

    // Rewriting to add a second entry keeps 0600 and never leaves temp files behind.
    fixture
        .store
        .save(&credential_name("other"), &secret("sk-file-second-2222"))
        .unwrap();
    assert_eq!(
        file_mode(&path),
        0o600,
        "rewritten fallback file stays 0600"
    );
    let names: Vec<String> = std::fs::read_dir(fixture.parent())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        vec!["credentials.toml".to_owned()],
        "no temp files remain"
    );
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(raw.contains("version = 1"), "file has mandatory version");
    assert!(raw.contains("openai"), "existing entry preserved");
    assert!(raw.contains("other"), "new entry written");

    // Platform failures fall back the same way and report the typed keychain error.
    let platform = Fixture::new(FakeMode::PlatformFailure);
    let outcome = platform
        .store
        .save(&credential_name("openai"), &secret("sk-platform-3333"))
        .unwrap();
    assert_eq!(
        outcome.destination,
        SaveDestination::FallbackFile,
        "platform failure falls back to the file"
    );
    assert_eq!(
        outcome.keychain_error,
        Some(KeychainError::PlatformFailure),
        "platform failure is surfaced"
    );
    assert_eq!(
        file_mode(&platform.credentials_path()),
        0o600,
        "platform fallback is 0600"
    );
}

#[test]
fn temp_file_creation_uses_o_excl_and_fails_safely_when_all_candidates_collide() {
    let fixture = Fixture::new(FakeMode::Unavailable);
    let parent = fixture.parent();
    std::fs::create_dir_all(&parent).unwrap();
    let pid = std::process::id();
    // The temp-file counter is process-global and shared by this test binary; pre-create a
    // wide range of candidate names so the next 16 O_EXCL attempts must all collide.
    let mut sentinels = Vec::new();
    for sequence in 0..512u64 {
        let path = parent.join(format!(".credentials.toml.tmp.{pid}.{sequence}"));
        let sentinel = format!("sentinel-{sequence}");
        std::fs::write(&path, &sentinel).unwrap();
        sentinels.push((path, sentinel));
    }

    let error = fixture
        .store
        .save(&credential_name("openai"), &secret(CANARY))
        .unwrap_err();
    match &error {
        CredentialError::SaveFailed {
            keychain, fallback, ..
        } => {
            assert_eq!(
                *keychain,
                KeychainError::Unavailable,
                "keychain failure recorded"
            );
            assert!(
                fallback.contains("unique temporary credentials file"),
                "fallback failure explains temp-file exhaustion: {fallback}"
            );
            assert!(
                !fallback.contains(CANARY),
                "save error never echoes the secret"
            );
        }
        other => panic!("expected SaveFailed, got {other:?}"),
    }
    assert!(
        !fixture.credentials_path().exists(),
        "failed O_EXCL creation never creates credentials.toml"
    );
    for (path, sentinel) in &sentinels {
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            *sentinel,
            "O_EXCL never overwrites a pre-existing candidate file"
        );
    }

    // Removing the colliding candidates lets the next save succeed with 0600.
    for (path, _) in &sentinels {
        std::fs::remove_file(path).unwrap();
    }
    fixture
        .store
        .save(&credential_name("openai"), &secret(CANARY))
        .unwrap();
    assert_eq!(
        file_mode(&fixture.credentials_path()),
        0o600,
        "successful save after collision cleanup is 0600"
    );
}

#[test]
fn symlink_fallback_file_is_refused_for_read_write_delete_and_preview() {
    let fixture = Fixture::new(FakeMode::Unavailable);
    let target = fixture.root.join("outside-target.toml");
    write_private(
        &target,
        "version = 1\n[credentials]\nopenai = \"target-secret\"\n",
    );
    std::fs::create_dir_all(fixture.parent()).unwrap();
    symlink(&target, fixture.credentials_path()).unwrap();

    let reference = CredentialRef::KeychainOrFallback(credential_name("openai"));
    match fixture.store.resolve_with_source(&reference).unwrap_err() {
        CredentialError::InsecureFallbackFile { path, reason } => {
            assert_eq!(
                path,
                fixture.credentials_path(),
                "error names the fallback file"
            );
            assert_eq!(reason, InsecureFileReason::Symlink, "reason is symlink");
        }
        other => panic!("expected insecure symlink error, got {other:?}"),
    }
    match fixture.store.preview(&reference).unwrap_err() {
        CredentialError::InsecureFallbackFile { reason, .. } => {
            assert_eq!(
                reason,
                InsecureFileReason::Symlink,
                "preview refuses symlink"
            );
        }
        other => panic!("expected insecure symlink preview error, got {other:?}"),
    }
    let save_error = fixture
        .store
        .save(&credential_name("openai"), &secret(CANARY))
        .unwrap_err();
    let rendered = save_error.to_string();
    assert!(
        rendered.contains("symlink"),
        "save failure explains symlink refusal: {rendered}"
    );
    assert!(
        !rendered.contains(CANARY),
        "save failure never echoes the secret"
    );
    assert!(
        std::fs::symlink_metadata(fixture.credentials_path())
            .unwrap()
            .file_type()
            .is_symlink(),
        "the symlink path is left untouched"
    );
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "version = 1\n[credentials]\nopenai = \"target-secret\"\n",
        "symlink target is never overwritten"
    );
    let delete_error = fixture
        .store
        .delete(&credential_name("openai"))
        .unwrap_err();
    assert!(
        matches!(
            delete_error,
            CredentialError::InsecureFallbackFile {
                reason: InsecureFileReason::Symlink,
                ..
            }
        ),
        "delete refuses the symlink"
    );
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "version = 1\n[credentials]\nopenai = \"target-secret\"\n",
        "delete never touches the symlink target"
    );
}

#[test]
fn dangling_and_chained_symlinks_are_refused_without_creating_targets() {
    let fixture = Fixture::new(FakeMode::Unavailable);
    std::fs::create_dir_all(fixture.parent()).unwrap();
    let missing = fixture.root.join("missing-target.toml");
    symlink(&missing, fixture.credentials_path()).unwrap();
    let reference = CredentialRef::KeychainOrFallback(credential_name("openai"));
    match fixture.store.resolve_with_source(&reference).unwrap_err() {
        CredentialError::InsecureFallbackFile { reason, .. } => {
            assert_eq!(
                reason,
                InsecureFileReason::Symlink,
                "dangling symlink refused"
            );
        }
        other => panic!("expected dangling symlink refusal, got {other:?}"),
    }
    let save_error = fixture
        .store
        .save(&credential_name("openai"), &secret(CANARY))
        .unwrap_err();
    assert!(
        save_error.to_string().contains("symlink"),
        "fallback save refuses a dangling symlink"
    );
    assert!(
        !missing.exists(),
        "dangling symlink target is never created"
    );

    // A symlink chain that ends at the credentials path is refused as well.
    let chained = Fixture::new(FakeMode::Unavailable);
    std::fs::create_dir_all(chained.parent()).unwrap();
    let real = chained.root.join("real-credentials.toml");
    write_private(&real, "version = 1\n[credentials]\n");
    let link_one = chained.parent().join("link-one.toml");
    symlink(&real, &link_one).unwrap();
    symlink(&link_one, chained.credentials_path()).unwrap();
    match chained.store.resolve_with_source(&reference).unwrap_err() {
        CredentialError::InsecureFallbackFile { reason, .. } => {
            assert_eq!(reason, InsecureFileReason::Symlink, "symlink chain refused");
        }
        other => panic!("expected chained symlink refusal, got {other:?}"),
    }
}

#[test]
fn broad_permissions_and_non_regular_fallback_files_are_refused() {
    let fixture = Fixture::new(FakeMode::Unavailable);
    let path = fixture.credentials_path();
    write_private(
        &path,
        "version = 1\n[credentials]\nopenai = \"mode-secret\"\n",
    );
    let reference = CredentialRef::KeychainOrFallback(credential_name("openai"));
    assert_eq!(
        fixture
            .store
            .resolve_with_source(&reference)
            .unwrap()
            .source(),
        CredentialSource::File,
        "0600 file is accepted"
    );

    for mode in [0o640u32, 0o644, 0o604, 0o666, 0o620] {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        match fixture.store.resolve_with_source(&reference).unwrap_err() {
            CredentialError::InsecureFallbackFile {
                path: error_path,
                reason,
            } => {
                assert_eq!(error_path, path, "error names the fallback file");
                assert_eq!(
                    reason,
                    InsecureFileReason::BroadPermissions { mode },
                    "broad permissions are reported exactly"
                );
            }
            other => panic!("expected broad permission refusal for {mode:04o}, got {other:?}"),
        }
        let save_error = fixture
            .store
            .save(&credential_name("openai"), &secret(CANARY))
            .unwrap_err();
        assert!(
            save_error.to_string().contains("insecure"),
            "fallback save refuses a broad-permission file"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "version = 1\n[credentials]\nopenai = \"mode-secret\"\n",
            "refused broad-permission file is never rewritten"
        );
    }

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(
        fixture.store.resolve_with_source(&reference).is_ok(),
        "restoring 0600 makes the file readable again"
    );

    let directory_fixture = Fixture::new(FakeMode::Unavailable);
    std::fs::create_dir_all(directory_fixture.credentials_path()).unwrap();
    match directory_fixture
        .store
        .resolve_with_source(&reference)
        .unwrap_err()
    {
        CredentialError::InsecureFallbackFile { reason, .. } => {
            assert_eq!(
                reason,
                InsecureFileReason::NotRegularFile,
                "directory refused"
            );
        }
        other => panic!("expected NotRegularFile, got {other:?}"),
    }
}

#[test]
fn latest_write_wins_fallback_entry_overrides_stale_keychain_until_keychain_save() {
    let fixture = Fixture::new(FakeMode::Available);
    let openai = credential_name("openai");
    fixture
        .store
        .save(&openai, &secret("sk-stale-keychain-1111"))
        .unwrap();
    assert_eq!(
        fixture.keychain.get_raw("openai").as_deref(),
        Some("sk-stale-keychain-1111"),
        "first save landed in the keychain"
    );

    fixture.keychain.set_mode(FakeMode::Unavailable);
    fixture
        .store
        .save(&openai, &secret("sk-newer-file-2222"))
        .unwrap();
    fixture
        .store
        .save(&credential_name("other"), &secret("sk-other-file-3333"))
        .unwrap();

    fixture.keychain.set_mode(FakeMode::Available);
    let resolved = fixture
        .store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(openai.clone()))
        .unwrap();
    assert_eq!(resolved.source(), CredentialSource::File, "file entry wins");
    assert_eq!(
        resolved.secret().expose_secret(),
        "sk-newer-file-2222",
        "newer fallback value is served"
    );
    assert_eq!(
        fixture.keychain.get_raw("openai").as_deref(),
        Some("sk-stale-keychain-1111"),
        "stale keychain value is still present"
    );

    let outcome = fixture
        .store
        .save(&openai, &secret("sk-newest-keychain-4444"))
        .unwrap();
    assert_eq!(
        outcome.destination,
        SaveDestination::Keychain,
        "keychain save succeeds"
    );
    assert_eq!(
        outcome.fallback_cleanup,
        Some(FallbackCleanup::Removed {
            path: fixture.credentials_path(),
        }),
        "stale same-name fallback entry is removed"
    );
    let resolved = fixture
        .store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(openai))
        .unwrap();
    assert_eq!(
        resolved.source(),
        CredentialSource::Keychain,
        "keychain wins again"
    );
    assert_eq!(
        resolved.secret().expose_secret(),
        "sk-newest-keychain-4444",
        "newest keychain value is served"
    );
    let other = fixture
        .store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(credential_name("other")))
        .unwrap();
    assert_eq!(
        other.source(),
        CredentialSource::File,
        "other fallback entry preserved"
    );
    assert_eq!(
        other.secret().expose_secret(),
        "sk-other-file-3333",
        "other fallback value preserved"
    );

    // Legacy state: both stores hold the name; the fallback entry still wins.
    let legacy = Fixture::new(FakeMode::Available);
    legacy.keychain.insert_raw("openai", "sk-legacy-keychain");
    write_private(
        &legacy.credentials_path(),
        "version = 1\n[credentials]\nopenai = \"sk-legacy-file\"\n",
    );
    let resolved = legacy
        .store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(credential_name(
            "openai",
        )))
        .unwrap();
    assert_eq!(
        resolved.source(),
        CredentialSource::File,
        "legacy file entry wins"
    );
    assert_eq!(
        resolved.secret().expose_secret(),
        "sk-legacy-file",
        "legacy fallback value is served"
    );
}

#[test]
fn stale_cleanup_failure_is_reported_without_secret_and_retried_on_next_save() {
    let fixture = Fixture::new(FakeMode::Unavailable);
    let openai = credential_name("openai");
    fixture
        .store
        .save(&openai, &secret("sk-stale-file-1111"))
        .unwrap();
    let path = fixture.credentials_path();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    fixture.keychain.set_mode(FakeMode::Available);

    let outcome = fixture
        .store
        .save(&openai, &secret("sk-keychain-2222"))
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
                "cleanup failure explains the refusal: {error}"
            );
            assert!(
                !error.contains("sk-stale-file-1111"),
                "cleanup failure has no secret"
            );
        }
        other => panic!("expected surfaced cleanup failure, got {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "version = 1\n\n[credentials]\nopenai = \"sk-stale-file-1111\"\n",
        "insecure fallback file is not rewritten during failed cleanup"
    );

    // Resolving while the stale file is still insecure surfaces the typed refusal.
    assert!(
        matches!(
            fixture
                .store
                .resolve_with_source(&CredentialRef::KeychainOrFallback(openai.clone()))
                .unwrap_err(),
            CredentialError::InsecureFallbackFile { .. }
        ),
        "insecure stale file is refused rather than silently ignored"
    );

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let outcome = fixture
        .store
        .save(&openai, &secret("sk-keychain-3333"))
        .unwrap();
    assert_eq!(
        outcome.fallback_cleanup,
        Some(FallbackCleanup::Removed { path: path.clone() }),
        "next save retries cleanup successfully"
    );
    let resolved = fixture
        .store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(openai.clone()))
        .unwrap();
    assert_eq!(
        resolved.source(),
        CredentialSource::Keychain,
        "keychain is authoritative"
    );
    assert_eq!(
        resolved.secret().expose_secret(),
        "sk-keychain-3333",
        "latest keychain value is served"
    );

    // A symlinked stale fallback also surfaces cleanup failure without touching its target.
    let symlink_fixture = Fixture::new(FakeMode::Unavailable);
    symlink_fixture
        .store
        .save(&openai, &secret("sk-symlink-stale-4444"))
        .unwrap();
    let symlink_path = symlink_fixture.credentials_path();
    let target = symlink_fixture.root.join("cleanup-target.toml");
    write_private(&target, "version = 1\n[credentials]\n");
    std::fs::remove_file(&symlink_path).unwrap();
    symlink(&target, &symlink_path).unwrap();
    symlink_fixture.keychain.set_mode(FakeMode::Available);
    let outcome = symlink_fixture
        .store
        .save(&openai, &secret("sk-keychain-5555"))
        .unwrap();
    match outcome.fallback_cleanup {
        Some(FallbackCleanup::Failed { error, .. }) => {
            assert!(
                error.contains("symlink"),
                "symlink cleanup failure is explained: {error}"
            );
            assert!(
                !error.contains("sk-symlink-stale-4444"),
                "no secret in cleanup error"
            );
        }
        other => panic!("expected symlink cleanup failure, got {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "version = 1\n[credentials]\n",
        "cleanup never follows or rewrites the symlink target"
    );
}

#[test]
fn secret_values_never_leak_through_errors_debug_preview_or_malformed_files() {
    let canary = CANARY;
    let fixture = Fixture::new(FakeMode::Unavailable);
    let reference = CredentialRef::KeychainOrFallback(credential_name("openai"));

    // Invalid reference input that looks like a raw secret is never echoed.
    let invalid = CredentialRef::parse(&format!("sk-live-{canary}")).unwrap_err();
    assert!(
        !invalid.to_string().contains(canary),
        "invalid reference error has no secret"
    );

    // Malformed fallback files fail typed without echoing stored values.
    let malformed_cases = [
        format!("version = 1\n[credentials]\nopenai = \"{canary}\"\nbroken"),
        format!("version = 2\n[credentials]\nopenai = \"{canary}\"\n"),
        format!("version = 1\n[credentials]\nBAD NAME = \"{canary}\"\n"),
        format!("version = 1\n[credentials]\nopenai = 42\n# {canary}\n"),
        format!("version = 1\nopenai = \"{canary}\"\n"),
    ];
    for (index, body) in malformed_cases.iter().enumerate() {
        write_private(&fixture.credentials_path(), body);
        let error = fixture.store.resolve_with_source(&reference).unwrap_err();
        let rendered = format!("{error} {error:?}");
        assert!(
            matches!(error, CredentialError::MalformedFallbackFile { .. }),
            "case {index} is a typed malformed-file error, got {error:?}"
        );
        assert!(
            !rendered.contains(canary),
            "malformed-file error leaks no secret in case {index}"
        );
    }

    // Save failure (fallback path is a directory) is typed and secret-free.
    match std::fs::remove_file(fixture.credentials_path()) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => panic!("failed to remove the credentials file: {error}"),
    }
    std::fs::create_dir_all(fixture.credentials_path()).unwrap();
    let save_error = fixture
        .store
        .save(&credential_name("openai"), &secret(canary))
        .unwrap_err();
    let rendered = format!("{save_error} {save_error:?}");
    assert!(
        matches!(save_error, CredentialError::SaveFailed { .. }),
        "save failure typed"
    );
    assert!(!rendered.contains(canary), "save failure has no secret");

    // Debug and preview output never expose the full secret.
    let preview_fixture = Fixture::new(FakeMode::Unavailable);
    let long_secret = format!("sk-long-{canary}");
    preview_fixture
        .store
        .save(&credential_name("openai"), &secret(&long_secret))
        .unwrap();
    let resolved = preview_fixture
        .store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(credential_name(
            "openai",
        )))
        .unwrap();
    let resolved_debug = format!("{resolved:?}");
    assert!(
        !resolved_debug.contains(&long_secret),
        "ResolvedCredential Debug redacts secret"
    );
    assert!(
        resolved_debug.contains("[REDACTED]"),
        "ResolvedCredential Debug shows redaction"
    );
    let store_debug = format!("{:?}", preview_fixture.store);
    assert!(
        !store_debug.contains(&long_secret),
        "CredentialStore Debug has no secret"
    );
    let preview = preview_fixture.store.preview(&reference).unwrap();
    let preview_debug = format!("{preview:?}");
    assert!(
        !preview_debug.contains(&long_secret),
        "preview Debug has no full secret"
    );
    assert_eq!(
        preview.source,
        Some(CredentialSource::File),
        "preview source is file"
    );
    assert_eq!(
        preview.last_4.as_deref(),
        long_secret.get(long_secret.len() - 4..),
        "preview shows only the last four characters"
    );
    assert_eq!(
        preview.len,
        long_secret.chars().count(),
        "preview reports length"
    );

    // Explicit env references resolve only from the injected environment.
    let env_store = CredentialStore::with_env(
        preview_fixture
            .root
            .join("empty-data")
            .join("harutal")
            .join("credentials.toml"),
        Box::new(FakeKeychain::new(FakeMode::Available)),
        Box::new(FakeEnv::new(&[
            ("OPENAI_API_KEY", "sk-env-value-9876"),
            ("EMPTY_KEY", ""),
        ])),
    );
    let env_ref = CredentialRef::parse("env:OPENAI_API_KEY").unwrap();
    let env_resolved = env_store.resolve_with_source(&env_ref).unwrap();
    assert_eq!(
        env_resolved.source(),
        CredentialSource::Env,
        "env source reported"
    );
    assert_eq!(
        env_resolved.secret().expose_secret(),
        "sk-env-value-9876",
        "env value resolved"
    );
    assert!(
        matches!(
            env_store
                .resolve_with_source(&CredentialRef::parse("env:EMPTY_KEY").unwrap())
                .unwrap_err(),
            CredentialError::EnvEmpty { .. }
        ),
        "empty env value is typed"
    );
    assert!(
        matches!(
            env_store
                .resolve_with_source(&CredentialRef::parse("env:MISSING_KEY").unwrap())
                .unwrap_err(),
            CredentialError::EnvMissing { .. }
        ),
        "missing env value is typed"
    );
    // A credential: reference never falls back to the ambient environment.
    assert!(
        matches!(
            env_store
                .resolve_with_source(&CredentialRef::KeychainOrFallback(credential_name(
                    "openai"
                )))
                .unwrap_err(),
            CredentialError::NotFound { .. }
        ),
        "credential reference does not use env fallback"
    );
}

#[test]
fn clear_removes_entries_from_both_stores_and_surfaces_keychain_failure() {
    let fixture = Fixture::new(FakeMode::Unavailable);
    let openai = credential_name("openai");
    fixture
        .store
        .save(&openai, &secret("sk-clear-file-1111"))
        .unwrap();
    fixture.keychain.set_mode(FakeMode::Available);
    fixture
        .keychain
        .insert_raw("openai", "sk-clear-keychain-2222");
    fixture.store.delete(&openai).unwrap();
    assert_eq!(
        fixture.keychain.get_raw("openai"),
        None,
        "delete removes the keychain entry"
    );
    assert!(
        matches!(
            fixture
                .store
                .resolve_with_source(&CredentialRef::KeychainOrFallback(openai.clone()))
                .unwrap_err(),
            CredentialError::NotFound { .. }
        ),
        "delete removes the fallback entry"
    );
    assert!(
        !std::fs::read_to_string(fixture.credentials_path())
            .unwrap_or_default()
            .contains("sk-clear-file-1111"),
        "deleted fallback secret is gone from disk"
    );
}

#[test]
fn oversized_fallback_credentials_file_is_rejected_before_allocation() {
    let fixture = Fixture::new(FakeMode::Unavailable);
    let path = fixture.credentials_path();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)
        .unwrap();
    file.set_len(1024 * 1024 + 1).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    drop(file);
    let error = fixture
        .store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(credential_name(
            "openai",
        )))
        .unwrap_err();
    assert!(
        matches!(&error, CredentialError::MalformedFallbackFile { reason, .. } if reason.contains("1 MiB limit")),
        "oversized fallback file must be rejected without reading it: {error:?}"
    );
}

#[test]
fn credential_lifecycle_traces_missing_unavailable_recovery_replace_and_delete() {
    let temp = tempfile::tempdir().unwrap();
    let xdg = harutal_config::XdgRoots::for_home(temp.path()).unwrap();
    let keychain = FakeKeychain::new(FakeMode::Available);
    let store = CredentialStore::with_env(
        xdg.credentials_file(),
        Box::new(keychain.clone()),
        Box::new(FakeEnv::new(&[])),
    );
    let name = credential_name("openai");
    let reference = CredentialRef::KeychainOrFallback(name.clone());
    let path = xdg.credentials_file();
    assert_eq!(
        path,
        temp.path().join(".local/share/harutal/credentials.toml"),
        "fallback file uses the isolated XDG data root default"
    );
    let first = "hrtl-lifecycle-sentinel-first-1111";
    let second = "hrtl-lifecycle-sentinel-second-2222";
    let third = "hrtl-lifecycle-sentinel-third-3333";
    let fourth = "hrtl-lifecycle-sentinel-fourth-4444";

    // Missing entry in both stores: typed error, not-configured preview, no file created.
    let missing = store.resolve_with_source(&reference).unwrap_err();
    assert!(
        matches!(&missing, CredentialError::NotFound { name } if name.as_str() == "openai"),
        "missing in both stores is a typed NotFound error"
    );
    assert!(!missing.to_string().contains(first));
    let preview = store.preview(&reference).unwrap();
    assert!(!preview.configured, "missing preview is not configured");
    assert!(preview.source.is_none(), "missing preview has no source");
    assert!(
        preview.warnings.is_empty(),
        "missing preview has no warnings"
    );
    assert!(
        !path.exists(),
        "resolving does not create the fallback file"
    );
    store.delete(&name).unwrap();

    // Unavailable keychain with no fallback entry: typed error and warning preview.
    keychain.set_mode(FakeMode::Unavailable);
    let unavailable = store.resolve_with_source(&reference).unwrap_err();
    assert!(
        matches!(
            &unavailable,
            CredentialError::KeychainUnavailable {
                name,
                keychain: KeychainError::Unavailable,
            } if name.as_str() == "openai"
        ),
        "unavailable keychain without a fallback entry is typed"
    );
    assert!(!unavailable.to_string().contains(first));
    let preview = store.preview(&reference).unwrap();
    assert!(!preview.configured, "unavailable preview is not configured");
    assert_eq!(
        preview.warnings,
        vec![CredentialWarning::KeychainUnavailable],
        "unavailable preview carries the keychain warning"
    );

    // Save falls back to the isolated XDG data file with both warnings.
    let outcome = store.save(&name, &secret(first)).unwrap();
    assert_eq!(
        outcome.destination,
        SaveDestination::FallbackFile,
        "unavailable keychain save lands in the fallback file"
    );
    assert_eq!(outcome.fallback_path.as_deref(), Some(path.as_path()));
    assert_eq!(outcome.keychain_error, Some(KeychainError::Unavailable));
    assert_eq!(outcome.fallback_cleanup, None);
    assert!(
        outcome
            .warnings
            .contains(&CredentialWarning::KeychainUnavailable)
    );
    assert!(
        outcome
            .warnings
            .contains(&CredentialWarning::FallbackFileUnencrypted { path: path.clone() })
    );
    assert_eq!(file_mode(&path), 0o600, "fallback file is 0600");
    assert_eq!(
        file_mode(path.parent().unwrap()),
        0o700,
        "fallback parent directory is user-only"
    );
    let resolved = store.resolve_with_source(&reference).unwrap();
    assert_eq!(resolved.source(), CredentialSource::File);
    assert_eq!(resolved.fallback_path(), Some(path.as_path()));
    assert_eq!(resolved.secret().expose_secret(), first);
    assert_eq!(
        resolved.warnings(),
        &[CredentialWarning::FallbackFileUnencrypted { path: path.clone() }],
        "file resolution reports the unencrypted warning"
    );
    let preview = store.preview(&reference).unwrap();
    assert!(preview.configured, "saved fallback preview is configured");
    assert_eq!(preview.source, Some(CredentialSource::File));
    assert_eq!(preview.fallback_path.as_deref(), Some(path.as_path()));
    assert_eq!(preview.last_4.as_deref(), Some("1111"));
    assert_eq!(preview.len, first.chars().count());
    let preview_debug = format!("{preview:?}");
    assert!(
        !preview_debug.contains(first),
        "preview debug never contains the sentinel"
    );

    // Replace while still unavailable rewrites the same fallback entry.
    let outcome = store.save(&name, &secret(second)).unwrap();
    assert_eq!(outcome.destination, SaveDestination::FallbackFile);
    let resolved = store.resolve_with_source(&reference).unwrap();
    assert_eq!(resolved.source(), CredentialSource::File);
    assert_eq!(resolved.secret().expose_secret(), second);
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(raw.contains(second), "new fallback value is stored");
    assert!(
        !raw.contains(first),
        "replacement removes the previous fallback value"
    );

    // Keychain recovery: the fallback entry remains authoritative until a keychain save.
    keychain.set_mode(FakeMode::Available);
    let resolved = store.resolve_with_source(&reference).unwrap();
    assert_eq!(
        resolved.source(),
        CredentialSource::File,
        "latest fallback save wins after keychain recovery"
    );
    assert_eq!(resolved.secret().expose_secret(), second);

    let outcome = store.save(&name, &secret(third)).unwrap();
    assert_eq!(outcome.destination, SaveDestination::Keychain);
    assert_eq!(
        outcome.fallback_cleanup,
        Some(FallbackCleanup::Removed { path: path.clone() }),
        "keychain save removes the stale fallback entry"
    );
    assert!(outcome.warnings.is_empty());
    assert_eq!(keychain.get_raw("openai").as_deref(), Some(third));
    let resolved = store.resolve_with_source(&reference).unwrap();
    assert_eq!(resolved.source(), CredentialSource::Keychain);
    assert_eq!(resolved.secret().expose_secret(), third);
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(!raw.contains(second), "stale fallback value is gone");
    assert!(
        !raw.contains(third),
        "keychain value is not written to the file"
    );

    // Delete removes Harutal-owned entries from both stores.
    keychain.set_mode(FakeMode::Unavailable);
    store.save(&name, &secret(fourth)).unwrap();
    keychain.set_mode(FakeMode::Available);
    let resolved = store.resolve_with_source(&reference).unwrap();
    assert_eq!(resolved.source(), CredentialSource::File);
    assert_eq!(resolved.secret().expose_secret(), fourth);
    store.delete(&name).unwrap();
    assert_eq!(
        keychain.get_raw("openai"),
        None,
        "delete removes the keychain entry"
    );
    let missing = store.resolve_with_source(&reference).unwrap_err();
    assert!(
        matches!(missing, CredentialError::NotFound { .. }),
        "delete removes the fallback entry too"
    );
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(!raw.contains(fourth));
    assert!(!raw.contains(third));
    store.delete(&name).unwrap();
}

#[test]
fn readable_stale_fallback_cleanup_write_failure_keeps_file_authoritative_until_retry() {
    let fixture = Fixture::new(FakeMode::Unavailable);
    let openai = credential_name("openai");
    let stale = "hrtl-stale-file-sentinel-5555";
    let newer = "hrtl-keychain-newer-sentinel-6666";
    let newest = "hrtl-keychain-newest-sentinel-7777";
    fixture.store.save(&openai, &secret(stale)).unwrap();
    let path = fixture.credentials_path();
    let parent = fixture.parent();
    let pid = std::process::id();
    // Force the cleanup rewrite to fail after a successful keychain save by occupying every
    // O_EXCL temp-file candidate while leaving the existing 0600 fallback file readable.
    let mut blockers = Vec::new();
    for sequence in 0..2048u64 {
        let candidate = parent.join(format!(".credentials.toml.tmp.{pid}.{sequence}"));
        std::fs::write(&candidate, "blocker").unwrap();
        blockers.push(candidate);
    }

    fixture.keychain.set_mode(FakeMode::Available);
    let outcome = fixture.store.save(&openai, &secret(newer)).unwrap();
    assert_eq!(
        outcome.destination,
        SaveDestination::Keychain,
        "keychain save itself succeeds"
    );
    match outcome.fallback_cleanup {
        Some(FallbackCleanup::Failed {
            path: failed_path,
            error,
        }) => {
            assert_eq!(failed_path, path, "cleanup failure names the fallback file");
            assert!(
                error.contains("unique temporary credentials file"),
                "cleanup failure explains the write refusal: {error}"
            );
            assert!(!error.contains(stale), "cleanup failure has no sentinel");
            assert!(!error.contains(newer), "cleanup failure has no sentinel");
        }
        other => panic!("expected surfaced cleanup failure, got {other:?}"),
    }
    assert_eq!(
        fixture.keychain.get_raw("openai").as_deref(),
        Some(newer),
        "newer keychain value was stored"
    );
    // The readable stale fallback entry still wins resolution until cleanup succeeds.
    let resolved = fixture
        .store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(openai.clone()))
        .unwrap();
    assert_eq!(
        resolved.source(),
        CredentialSource::File,
        "stale fallback copy remains authoritative after failed cleanup"
    );
    assert_eq!(resolved.secret().expose_secret(), stale);
    assert!(
        resolved
            .warnings()
            .contains(&CredentialWarning::FallbackFileUnencrypted { path: path.clone() }),
        "stale file still warns while it is used"
    );

    for blocker in &blockers {
        std::fs::remove_file(blocker).unwrap();
    }
    let outcome = fixture.store.save(&openai, &secret(newest)).unwrap();
    assert_eq!(outcome.destination, SaveDestination::Keychain);
    assert_eq!(
        outcome.fallback_cleanup,
        Some(FallbackCleanup::Removed { path: path.clone() }),
        "next keychain save retries cleanup successfully"
    );
    let resolved = fixture
        .store
        .resolve_with_source(&CredentialRef::KeychainOrFallback(openai))
        .unwrap();
    assert_eq!(resolved.source(), CredentialSource::Keychain);
    assert_eq!(resolved.secret().expose_secret(), newest);
}
