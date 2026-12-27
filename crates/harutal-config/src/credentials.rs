//! OS keychain credentials, explicit environment references, and secure fallback files.
//!
//! Implements [ADR 0021](../../../docs/adr/0021-credential-fallback.md) and its
//! [ADR 0027](../../../docs/adr/0027-compaction-stateful-shell-credentials-corrections.md)
//! corrections: the OS keychain (service `harutal`, account `<name>`) is the preferred store,
//! and a present entry in the user-only fallback file `$XDG_DATA_HOME/harutal/credentials.toml`
//! is the latest explicit save and takes precedence over a stale keychain entry until a later
//! successful keychain save removes it.
//!
//! Secrets are handled as [`SecretString`] values end to end. Fallback files are read and
//! written without following symlinks, reject group/other permission bits, and are rewritten
//! atomically through a temp file created with mode `0600` at open time.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use harutal_core::SecretString;
use harutal_core::traits::CredentialResolver;
use rustix::fs::{FileType, Mode, OFlags, fstat, fsync, open};
use rustix::io::Errno;
use secrecy::ExposeSecret as _;
use secrecy::zeroize::Zeroize as _;
use serde::de::Deserializer;
use serde::{Deserialize, Serialize, Serializer};

/// Keychain service name shared by all Harutal credentials.
const KEYCHAIN_SERVICE: &str = "harutal";
/// Maximum accepted credential name length in bytes.
const MAX_CREDENTIAL_NAME_LEN: usize = 64;
/// Maximum fallback credentials file size read into memory (1 MiB).
const MAX_FALLBACK_FILE_BYTES: u64 = 1024 * 1024;
/// Maximum accepted environment variable name length in bytes.
const MAX_ENV_VAR_NAME_LEN: usize = 128;
/// Fallback file schema version written and accepted by this module.
const FALLBACK_FILE_VERSION: i64 = 1;

/// Validated credential name used as the keychain account and fallback-file key.
///
/// Names are 1 to 64 bytes of lowercase ASCII letters, digits, `_` and `-`, starting and
/// ending with a letter or digit. Invalid input is never echoed in errors because a mistyped
/// name may contain a pasted secret.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CredentialName(String);

impl CredentialName {
    /// Parses and validates a credential name.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError::InvalidCredentialName`] when the input violates the strict
    /// grammar.
    pub fn parse(raw: &str) -> Result<Self, CredentialError> {
        let bytes = raw.as_bytes();
        let valid = !bytes.is_empty()
            && bytes.len() <= MAX_CREDENTIAL_NAME_LEN
            && bytes.iter().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_' || *byte == b'-'
            })
            && is_ascii_lower_alnum(bytes[0])
            && is_ascii_lower_alnum(bytes[bytes.len() - 1]);
        if valid {
            Ok(Self(raw.to_owned()))
        } else {
            Err(CredentialError::InvalidCredentialName)
        }
    }

    /// Returns the validated name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CredentialName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for CredentialName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for CredentialName {
    type Err = CredentialError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

impl Serialize for CredentialName {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for CredentialName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Validated environment variable name for an explicit `env:<VAR>` credential reference.
///
/// Names are 1 to 128 bytes of uppercase ASCII letters, digits and `_`, starting with a
/// letter or `_`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EnvVarName(String);

impl EnvVarName {
    /// Parses and validates an environment variable name.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError::InvalidEnvVarName`] when the input violates the strict
    /// grammar.
    pub fn parse(raw: &str) -> Result<Self, CredentialError> {
        let bytes = raw.as_bytes();
        let valid = !bytes.is_empty()
            && bytes.len() <= MAX_ENV_VAR_NAME_LEN
            && (bytes[0].is_ascii_uppercase() || bytes[0] == b'_')
            && bytes
                .iter()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || *byte == b'_');
        if valid {
            Ok(Self(raw.to_owned()))
        } else {
            Err(CredentialError::InvalidEnvVarName)
        }
    }

    /// Returns the validated variable name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Derives the canonical environment variable name for a provider id (ADR 0021).
///
/// Uppercases ASCII letters, replaces non-alphanumeric separators (such as `-`, `.`, `/`) with
/// `_`, collapses consecutive underscores, prepends `_` if the name starts with a digit, and
/// appends `_API_KEY` (for example, `fireworks-nexus` -> `FIREWORKS_NEXUS_API_KEY`).
#[must_use]
#[expect(
    clippy::expect_used,
    clippy::missing_panics_doc,
    reason = "derived env var name is constructed strictly to satisfy EnvVarName grammar"
)]
pub fn derive_provider_env_var(provider_id: &str) -> EnvVarName {
    const SUFFIX: &str = "_API_KEY";
    let max_prefix = MAX_ENV_VAR_NAME_LEN - SUFFIX.len();
    let mut prefix = String::with_capacity(provider_id.len().min(max_prefix));
    let mut last_was_underscore = false;
    for byte in provider_id.bytes() {
        if byte.is_ascii_alphanumeric() {
            prefix.push((byte as char).to_ascii_uppercase());
            last_was_underscore = false;
        } else if !prefix.is_empty() && !last_was_underscore {
            prefix.push('_');
            last_was_underscore = true;
        }
    }
    while prefix.ends_with('_') {
        prefix.pop();
    }
    if prefix.is_empty() {
        prefix.push_str("PROVIDER");
    }
    if prefix.as_bytes()[0].is_ascii_digit() {
        prefix.insert(0, '_');
    }
    if prefix.len() > max_prefix {
        prefix.truncate(max_prefix);
        while prefix.ends_with('_') {
            prefix.pop();
        }
        if prefix.is_empty() {
            prefix.push_str("PROVIDER");
        }
    }
    let name = format!("{prefix}{SUFFIX}");
    EnvVarName::parse(&name).expect("derived provider env var is always valid")
}

/// Derives a valid [`CredentialName`] for storing a provider's API key under `credential:<name>`.
#[must_use]
#[expect(
    clippy::expect_used,
    clippy::missing_panics_doc,
    reason = "derived credential name is constructed strictly to satisfy CredentialName grammar"
)]
pub fn derive_provider_credential_name(provider_id: &str) -> CredentialName {
    let mut name = String::with_capacity(provider_id.len().min(MAX_CREDENTIAL_NAME_LEN));
    let mut last_sep = false;
    for byte in provider_id.bytes() {
        let lower = byte.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            name.push(lower as char);
            last_sep = false;
        } else if (lower == b'-' || lower == b'_') && !name.is_empty() && !last_sep {
            name.push(lower as char);
            last_sep = true;
        } else if !name.is_empty() && !last_sep {
            name.push('-');
            last_sep = true;
        }
        if name.len() >= MAX_CREDENTIAL_NAME_LEN {
            break;
        }
    }
    while name.ends_with('-') || name.ends_with('_') {
        name.pop();
    }
    if name.is_empty() {
        name.push_str("provider");
    }
    CredentialName::parse(&name).expect("derived provider credential name is always valid")
}

impl fmt::Display for EnvVarName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for EnvVarName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for EnvVarName {
    type Err = CredentialError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

impl Serialize for EnvVarName {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for EnvVarName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Host-only credential reference stored in `config.toml`.
///
/// The only accepted forms are `credential:<name>` (OS keychain with fallback file) and
/// `env:<VAR>` (explicit environment variable). There is no ambient environment fallback.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum CredentialRef {
    /// A stored credential resolved from the keychain or fallback file.
    KeychainOrFallback(CredentialName),
    /// An explicit environment variable reference.
    EnvVar(EnvVarName),
}

impl CredentialRef {
    /// Parses a strict `credential:<name>` or `env:<VAR>` reference.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError::InvalidReference`] for any other form (including raw
    /// key-looking values) or the name validation error for the selected prefix. The rejected
    /// input is never included in the error.
    pub fn parse(raw: &str) -> Result<Self, CredentialError> {
        if let Some(name) = raw.strip_prefix("credential:") {
            return CredentialName::parse(name).map(Self::KeychainOrFallback);
        }
        if let Some(variable) = raw.strip_prefix("env:") {
            return EnvVarName::parse(variable).map(Self::EnvVar);
        }
        Err(CredentialError::InvalidReference)
    }
}

impl fmt::Display for CredentialRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::KeychainOrFallback(name) => write!(formatter, "credential:{name}"),
            Self::EnvVar(variable) => write!(formatter, "env:{variable}"),
        }
    }
}

impl FromStr for CredentialRef {
    type Err = CredentialError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

impl Serialize for CredentialRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for CredentialRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Effective source of a resolved credential or masked preview.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialSource {
    /// The OS keychain entry (service `harutal`, account `<name>`).
    Keychain,
    /// The unencrypted user-only fallback `credentials.toml`.
    File,
    /// An explicit `env:<VAR>` reference.
    Env,
}

/// User-visible warnings attached to a resolved credential or preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CredentialWarning {
    /// The fallback file is unencrypted and protected only by user-only permissions.
    FallbackFileUnencrypted {
        /// Path of the fallback credentials file.
        path: PathBuf,
    },
    /// The OS keychain was unavailable, so the fallback file was used or consulted.
    KeychainUnavailable,
}

/// Result of resolving a credential reference together with its provenance.
///
/// The secret never appears in `Debug` output; access it explicitly with [`Self::secret`]
/// or consume it with [`Self::into_secret`].
pub struct ResolvedCredential {
    secret: SecretString,
    source: CredentialSource,
    fallback_path: Option<PathBuf>,
    warnings: Vec<CredentialWarning>,
}

impl ResolvedCredential {
    /// Borrows the resolved secret for host-only use.
    #[must_use]
    pub fn secret(&self) -> &SecretString {
        &self.secret
    }

    /// Returns the effective source.
    #[must_use]
    pub fn source(&self) -> CredentialSource {
        self.source
    }

    /// Returns the fallback file path when the source is [`CredentialSource::File`].
    #[must_use]
    pub fn fallback_path(&self) -> Option<&Path> {
        self.fallback_path.as_deref()
    }

    /// Returns warnings such as the unencrypted fallback file notice.
    #[must_use]
    pub fn warnings(&self) -> &[CredentialWarning] {
        &self.warnings
    }

    /// Consumes the result and returns the secret value.
    #[must_use]
    pub fn into_secret(self) -> SecretString {
        self.secret
    }
}

impl fmt::Debug for ResolvedCredential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResolvedCredential")
            .field("secret", &"[REDACTED]")
            .field("source", &self.source)
            .field("fallback_path", &self.fallback_path)
            .field("warnings", &self.warnings)
            .finish()
    }
}

/// Host-generated masked write-only preview for the GUI.
///
/// It reports whether a credential is configured, its source, its last four characters when
/// the secret is longer than four characters, and its length in Unicode scalar values. It never
/// contains the full secret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialPreview {
    /// Whether a value exists in the selected source.
    pub configured: bool,
    /// Effective source, or `None` when not configured.
    pub source: Option<CredentialSource>,
    /// Last four characters when the secret is longer than four characters.
    pub last_4: Option<String>,
    /// Secret length in Unicode scalar values (zero when not configured).
    pub len: usize,
    /// Fallback file path when the effective source is the file.
    pub fallback_path: Option<PathBuf>,
    /// Warnings that apply to the effective source.
    pub warnings: Vec<CredentialWarning>,
}

impl CredentialPreview {
    /// Returns the preview for a credential that is not configured.
    #[must_use]
    pub fn not_configured() -> Self {
        Self {
            configured: false,
            source: None,
            last_4: None,
            len: 0,
            fallback_path: None,
            warnings: Vec::new(),
        }
    }
}

/// Typed keychain backend failure.
///
/// Failures never carry secret values; messages are limited to static text or non-secret
/// platform details.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum KeychainError {
    /// No entry exists for the account.
    #[error("no matching keychain entry")]
    Missing,
    /// The OS keychain storage is unavailable or unsupported.
    #[error("OS keychain is unavailable")]
    Unavailable,
    /// The OS keychain reported a platform failure.
    #[error("OS keychain platform failure")]
    PlatformFailure,
    /// Another keychain error with a non-secret description.
    #[error("OS keychain error: {0}")]
    Other(String),
}

/// Injectable keychain storage backend.
///
/// Production uses [`OsKeychain`]; tests inject a deterministic in-memory backend so no default
/// test touches the host keychain.
pub trait KeychainBackend: Send + Sync {
    /// Reads the secret stored under `name`.
    ///
    /// # Errors
    ///
    /// Returns [`KeychainError::Missing`] when no entry exists, or an availability/platform
    /// failure when the backend cannot be read.
    fn get(&self, name: &CredentialName) -> Result<SecretString, KeychainError>;

    /// Stores `secret` under `name`.
    ///
    /// # Errors
    ///
    /// Returns a typed backend failure when the entry cannot be written.
    fn set(&self, name: &CredentialName, secret: &SecretString) -> Result<(), KeychainError>;

    /// Deletes the entry stored under `name`.
    ///
    /// # Errors
    ///
    /// Returns [`KeychainError::Missing`] when no entry exists, or a typed backend failure
    /// when the entry cannot be deleted.
    fn delete(&self, name: &CredentialName) -> Result<(), KeychainError>;
}

/// OS keyring adapter using service `harutal` and account `<name>`.
#[derive(Clone, Copy, Debug, Default)]
pub struct OsKeychain;

impl OsKeychain {
    /// Creates the OS keyring adapter.
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    fn entry(name: &CredentialName) -> Result<keyring::Entry, KeychainError> {
        keyring::Entry::new(KEYCHAIN_SERVICE, name.as_str()).map_err(map_keyring_error)
    }
}

impl KeychainBackend for OsKeychain {
    fn get(&self, name: &CredentialName) -> Result<SecretString, KeychainError> {
        let entry = Self::entry(name)?;
        let password = entry.get_password().map_err(map_keyring_error)?;
        Ok(SecretString::from(password))
    }

    fn set(&self, name: &CredentialName, secret: &SecretString) -> Result<(), KeychainError> {
        let entry = Self::entry(name)?;
        entry
            .set_password(secret.expose_secret())
            .map_err(map_keyring_error)
    }

    fn delete(&self, name: &CredentialName) -> Result<(), KeychainError> {
        let entry = Self::entry(name)?;
        entry.delete_credential().map_err(map_keyring_error)
    }
}

fn map_keyring_error(error: keyring::Error) -> KeychainError {
    match error {
        keyring::Error::NoEntry => KeychainError::Missing,
        keyring::Error::NoStorageAccess(_error) => KeychainError::Unavailable,
        keyring::Error::PlatformFailure(_error) => KeychainError::PlatformFailure,
        keyring::Error::BadEncoding(mut bytes) => {
            bytes.zeroize();
            KeychainError::Other("keychain entry is not valid UTF-8".to_owned())
        }
        keyring::Error::TooLong(attribute, limit) => KeychainError::Other(format!(
            "keychain attribute `{attribute}` exceeds limit {limit}"
        )),
        keyring::Error::Invalid(attribute, reason) => KeychainError::Other(format!(
            "invalid keychain attribute `{attribute}`: {reason}"
        )),
        keyring::Error::Ambiguous(items) => KeychainError::Other(format!(
            "ambiguous keychain entry ({} matches)",
            items.len()
        )),
        _error => KeychainError::Other("unrecognized keychain error".to_owned()),
    }
}

/// Injectable environment source used only for explicit `env:<VAR>` references.
pub trait EnvSource: Send + Sync {
    /// Reads the environment variable, returning `None` when it is not set.
    fn get(&self, variable: &EnvVarName) -> Option<SecretString>;
}

/// Process environment source that reads `std::env` at use time.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessEnv;

impl EnvSource for ProcessEnv {
    fn get(&self, variable: &EnvVarName) -> Option<SecretString> {
        std::env::var(variable.as_str())
            .ok()
            .map(SecretString::from)
    }
}

/// Destination of a successful credential save.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveDestination {
    /// The OS keychain accepted the save.
    Keychain,
    /// The OS keychain failed and the fallback file was written.
    FallbackFile,
}

/// Outcome of removing a same-name fallback entry after a successful keychain save.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FallbackCleanup {
    /// No same-name fallback entry existed.
    NothingToRemove,
    /// The stale fallback entry was removed and the file rewritten atomically.
    Removed {
        /// Path of the fallback credentials file.
        path: PathBuf,
    },
    /// Cleanup failed; the failure is surfaced and retried on the next save.
    Failed {
        /// Path of the fallback credentials file.
        path: PathBuf,
        /// Non-secret error description.
        error: String,
    },
}

/// Result of saving a credential.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveOutcome {
    /// Where the secret was stored.
    pub destination: SaveDestination,
    /// Fallback file path relevant to this save.
    pub fallback_path: Option<PathBuf>,
    /// Cleanup status for the same-name fallback entry when saved to the keychain.
    pub fallback_cleanup: Option<FallbackCleanup>,
    /// Keychain failure that caused the fallback-file save.
    pub keychain_error: Option<KeychainError>,
    /// Warnings the GUI should surface.
    pub warnings: Vec<CredentialWarning>,
}

/// Why a fallback credentials file was refused.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InsecureFileReason {
    /// The path is a symlink.
    #[error("path is a symlink")]
    Symlink,
    /// The path is not a regular file.
    #[error("path is not a regular file")]
    NotRegularFile,
    /// The file grants group or other permissions.
    #[error("file mode {mode:04o} grants group or other access")]
    BroadPermissions {
        /// Observed permission bits (low nine bits).
        mode: u32,
    },
}

/// Typed credential error with no secret values in any variant.
#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    /// The reference is neither `credential:<name>` nor `env:<VAR>`.
    #[error("credential reference must be `credential:<name>` or `env:<VAR>`")]
    InvalidReference,
    /// The credential name violates the strict grammar.
    #[error(
        "credential name must be 1-64 lowercase ASCII letters, digits, `_` or `-`, starting and ending with a letter or digit"
    )]
    InvalidCredentialName,
    /// The environment variable name violates the strict grammar.
    #[error(
        "environment variable name must be 1-128 uppercase ASCII letters, digits or `_`, starting with a letter or `_`"
    )]
    InvalidEnvVarName,
    /// Neither the fallback file nor the keychain holds the credential.
    #[error(
        "credential `{name}` is not stored in the OS keychain or the fallback credentials file"
    )]
    NotFound {
        /// Credential name.
        name: CredentialName,
    },
    /// The keychain was unavailable and the fallback file has no entry.
    #[error(
        "credential `{name}` is unavailable: OS keychain failed ({keychain}) and no fallback entry exists"
    )]
    KeychainUnavailable {
        /// Credential name.
        name: CredentialName,
        /// Keychain failure.
        keychain: KeychainError,
    },
    /// An explicit environment variable is not set.
    #[error("environment variable `{var}` is not set")]
    EnvMissing {
        /// Variable name.
        var: EnvVarName,
    },
    /// An explicit environment variable is set but empty.
    #[error("environment variable `{var}` is empty")]
    EnvEmpty {
        /// Variable name.
        var: EnvVarName,
    },
    /// Saving an empty secret is rejected.
    #[error("credential `{name}` cannot be empty")]
    EmptySecret {
        /// Credential name.
        name: CredentialName,
    },
    /// The fallback file failed a symlink, file-type, or permission check.
    #[error("fallback credentials file {path} is insecure: {reason}")]
    InsecureFallbackFile {
        /// Fallback file path.
        path: PathBuf,
        /// Rejection reason.
        reason: InsecureFileReason,
    },
    /// The fallback file could not be read.
    #[error("failed to read fallback credentials file {path}: {source}")]
    FallbackRead {
        /// Fallback file path.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// The fallback file is malformed or has an unsupported schema.
    #[error("malformed fallback credentials file {path}: {reason}")]
    MalformedFallbackFile {
        /// Fallback file path.
        path: PathBuf,
        /// Non-secret description.
        reason: String,
    },
    /// The fallback file could not be written atomically.
    #[error("failed to write fallback credentials file {path}: {source}")]
    FallbackWrite {
        /// Fallback file path.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Both the keychain and the fallback file rejected the save.
    #[error(
        "could not save credential `{name}`: OS keychain failed ({keychain}) and fallback file {path} could not be written: {fallback}"
    )]
    SaveFailed {
        /// Credential name.
        name: CredentialName,
        /// Keychain failure.
        keychain: KeychainError,
        /// Fallback file path.
        path: PathBuf,
        /// Non-secret fallback error description.
        fallback: String,
    },
    /// Clearing the keychain entry failed.
    #[error("failed to clear credential `{name}` from the OS keychain: {keychain}")]
    KeychainDeleteFailed {
        /// Credential name.
        name: CredentialName,
        /// Keychain failure.
        keychain: KeychainError,
    },
}

/// Credential resolver over an injectable keychain, fallback file, and environment source.
pub struct CredentialStore {
    credentials_file: PathBuf,
    keychain: Box<dyn KeychainBackend>,
    env: Box<dyn EnvSource>,
}

impl fmt::Debug for CredentialStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CredentialStore")
            .field("credentials_file", &self.credentials_file)
            .finish_non_exhaustive()
    }
}

impl CredentialStore {
    /// Creates a store over the given fallback file path and keychain backend, using the
    /// process environment only for explicit `env:<VAR>` references.
    #[must_use]
    pub fn new(credentials_file: impl Into<PathBuf>, keychain: Box<dyn KeychainBackend>) -> Self {
        Self::with_env(credentials_file, keychain, Box::new(ProcessEnv))
    }

    /// Creates a store with an injected environment source.
    #[must_use]
    pub fn with_env(
        credentials_file: impl Into<PathBuf>,
        keychain: Box<dyn KeychainBackend>,
        env: Box<dyn EnvSource>,
    ) -> Self {
        Self {
            credentials_file: credentials_file.into(),
            keychain,
            env,
        }
    }

    /// Creates a store using the OS keyring adapter and the process environment.
    #[must_use]
    pub fn with_os_keychain(credentials_file: impl Into<PathBuf>) -> Self {
        Self::new(credentials_file, Box::new(OsKeychain::new()))
    }

    /// Creates a store for `<data_dir>/credentials.toml`, where `data_dir` is
    /// `$XDG_DATA_HOME/harutal`.
    #[must_use]
    pub fn from_data_dir(data_dir: impl AsRef<Path>) -> Self {
        Self::with_os_keychain(data_dir.as_ref().join("credentials.toml"))
    }

    /// Returns the fallback credentials file path.
    #[must_use]
    pub fn credentials_file(&self) -> &Path {
        &self.credentials_file
    }

    /// Resolves a reference and reports its effective source and warnings.
    ///
    /// # Errors
    ///
    /// Returns a typed error when the credential is missing, the keychain is unavailable with
    /// no fallback entry, an explicit environment variable is unset or empty, or the fallback
    /// file is insecure or malformed.
    pub fn resolve_with_source(
        &self,
        reference: &CredentialRef,
    ) -> Result<ResolvedCredential, CredentialError> {
        match reference {
            CredentialRef::KeychainOrFallback(name) => self.resolve_name(name),
            CredentialRef::EnvVar(variable) => {
                let secret = self
                    .env
                    .get(variable)
                    .ok_or_else(|| CredentialError::EnvMissing {
                        var: variable.clone(),
                    })?;
                if secret.expose_secret().is_empty() {
                    return Err(CredentialError::EnvEmpty {
                        var: variable.clone(),
                    });
                }
                Ok(ResolvedCredential {
                    secret,
                    source: CredentialSource::Env,
                    fallback_path: None,
                    warnings: Vec::new(),
                })
            }
        }
    }

    /// Produces a masked write-only preview for a credential reference.
    ///
    /// Missing credentials produce a not-configured preview instead of an error; insecure or
    /// malformed fallback files still return their typed error.
    ///
    /// # Errors
    ///
    /// Returns a typed error when the fallback file is insecure or malformed, or when the
    /// reference is invalid.
    pub fn preview(&self, reference: &CredentialRef) -> Result<CredentialPreview, CredentialError> {
        match self.resolve_with_source(reference) {
            Ok(resolved) => {
                let secret = resolved.secret().expose_secret();
                let len = secret.chars().count();
                let last_4 = if len > 4 {
                    Some(secret.chars().skip(len - 4).collect())
                } else {
                    None
                };
                Ok(CredentialPreview {
                    configured: true,
                    source: Some(resolved.source()),
                    last_4,
                    len,
                    fallback_path: resolved.fallback_path().map(Path::to_path_buf),
                    warnings: resolved.warnings().to_vec(),
                })
            }
            Err(
                CredentialError::NotFound { .. }
                | CredentialError::EnvMissing { .. }
                | CredentialError::EnvEmpty { .. },
            ) => Ok(CredentialPreview::not_configured()),
            Err(CredentialError::KeychainUnavailable { .. }) => Ok(CredentialPreview {
                warnings: vec![CredentialWarning::KeychainUnavailable],
                ..CredentialPreview::not_configured()
            }),
            Err(error) => Err(error),
        }
    }

    /// Produces a masked preview for a stored credential name.
    ///
    /// # Errors
    ///
    /// Returns the same typed errors as [`Self::preview`].
    pub fn preview_name(
        &self,
        name: &CredentialName,
    ) -> Result<CredentialPreview, CredentialError> {
        self.preview(&CredentialRef::KeychainOrFallback(name.clone()))
    }

    /// Saves a secret, preferring the OS keychain.
    ///
    /// A successful keychain save removes any same-name fallback entry and reports cleanup
    /// failures in [`SaveOutcome::fallback_cleanup`]. A keychain failure falls back to the
    /// `0600` fallback file only when that file write succeeds.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError::EmptySecret`] for an empty secret, or
    /// [`CredentialError::SaveFailed`] when both stores reject the save.
    pub fn save(
        &self,
        name: &CredentialName,
        secret: &SecretString,
    ) -> Result<SaveOutcome, CredentialError> {
        if secret.expose_secret().is_empty() {
            return Err(CredentialError::EmptySecret { name: name.clone() });
        }
        match self.keychain.set(name, secret) {
            Ok(()) => {
                let cleanup = self.remove_fallback_entry(name);
                Ok(SaveOutcome {
                    destination: SaveDestination::Keychain,
                    fallback_path: Some(self.credentials_file.clone()),
                    fallback_cleanup: Some(cleanup),
                    keychain_error: None,
                    warnings: Vec::new(),
                })
            }
            Err(keychain_error) => match self.fallback_save(name, secret) {
                Ok(()) => Ok(SaveOutcome {
                    destination: SaveDestination::FallbackFile,
                    fallback_path: Some(self.credentials_file.clone()),
                    fallback_cleanup: None,
                    keychain_error: Some(keychain_error.clone()),
                    warnings: vec![
                        CredentialWarning::KeychainUnavailable,
                        CredentialWarning::FallbackFileUnencrypted {
                            path: self.credentials_file.clone(),
                        },
                    ],
                }),
                Err(fallback_error) => Err(CredentialError::SaveFailed {
                    name: name.clone(),
                    keychain: keychain_error,
                    path: self.credentials_file.clone(),
                    fallback: fallback_error.to_string(),
                }),
            },
        }
    }

    /// Deletes Harutal-owned entries for a credential name from both stores.
    ///
    /// # Errors
    ///
    /// Returns a typed error when the fallback file is insecure or cannot be rewritten, or
    /// when the keychain entry cannot be deleted.
    pub fn delete(&self, name: &CredentialName) -> Result<(), CredentialError> {
        let fallback_result = self.delete_fallback_entry(name);
        let keychain_result = match self.keychain.delete(name) {
            Ok(()) | Err(KeychainError::Missing) => Ok(()),
            Err(error) => Err(error),
        };
        match (fallback_result, keychain_result) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(error), _) => Err(error),
            (Ok(()), Err(keychain)) => Err(CredentialError::KeychainDeleteFailed {
                name: name.clone(),
                keychain,
            }),
        }
    }

    fn resolve_name(&self, name: &CredentialName) -> Result<ResolvedCredential, CredentialError> {
        if let Some(secret) = self.fallback_get(name)? {
            return Ok(ResolvedCredential {
                secret,
                source: CredentialSource::File,
                fallback_path: Some(self.credentials_file.clone()),
                warnings: vec![CredentialWarning::FallbackFileUnencrypted {
                    path: self.credentials_file.clone(),
                }],
            });
        }
        match self.keychain.get(name) {
            Ok(secret) => Ok(ResolvedCredential {
                secret,
                source: CredentialSource::Keychain,
                fallback_path: None,
                warnings: Vec::new(),
            }),
            Err(KeychainError::Missing) => Err(CredentialError::NotFound { name: name.clone() }),
            Err(keychain) => Err(CredentialError::KeychainUnavailable {
                name: name.clone(),
                keychain,
            }),
        }
    }

    fn fallback_get(&self, name: &CredentialName) -> Result<Option<SecretString>, CredentialError> {
        let Some(mut entries) = read_fallback_entries(&self.credentials_file)? else {
            return Ok(None);
        };
        Ok(entries.remove(name))
    }

    fn fallback_save(
        &self,
        name: &CredentialName,
        secret: &SecretString,
    ) -> Result<(), CredentialError> {
        let mut entries =
            read_fallback_entries(&self.credentials_file)?.unwrap_or_else(BTreeMap::new);
        entries.insert(name.clone(), secret.clone());
        write_fallback_file(&self.credentials_file, &entries)
    }

    fn remove_fallback_entry(&self, name: &CredentialName) -> FallbackCleanup {
        let path = self.credentials_file.clone();
        let entries = match read_fallback_entries(&path) {
            Ok(Some(entries)) => entries,
            Ok(None) => return FallbackCleanup::NothingToRemove,
            Err(error) => {
                return FallbackCleanup::Failed {
                    path,
                    error: error.to_string(),
                };
            }
        };
        let mut entries = entries;
        if entries.remove(name).is_none() {
            return FallbackCleanup::NothingToRemove;
        }
        match write_fallback_file(&path, &entries) {
            Ok(()) => FallbackCleanup::Removed { path },
            Err(error) => FallbackCleanup::Failed {
                path,
                error: error.to_string(),
            },
        }
    }

    fn delete_fallback_entry(&self, name: &CredentialName) -> Result<(), CredentialError> {
        let Some(mut entries) = read_fallback_entries(&self.credentials_file)? else {
            return Ok(());
        };
        if entries.remove(name).is_none() {
            return Ok(());
        }
        write_fallback_file(&self.credentials_file, &entries)
    }
}

impl CredentialResolver for CredentialStore {
    type Reference = CredentialRef;
    type Name = CredentialName;
    type Outcome = SaveOutcome;
    type Error = CredentialError;

    fn resolve(&self, reference: &Self::Reference) -> Result<SecretString, Self::Error> {
        Ok(self.resolve_with_source(reference)?.into_secret())
    }

    fn save(&self, name: &Self::Name, secret: &SecretString) -> Result<Self::Outcome, Self::Error> {
        Self::save(self, name, secret)
    }

    fn delete(&self, name: &Self::Name) -> Result<(), Self::Error> {
        Self::delete(self, name)
    }
}

fn is_ascii_lower_alnum(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit()
}

fn malformed(path: &Path, reason: &str) -> CredentialError {
    CredentialError::MalformedFallbackFile {
        path: path.to_path_buf(),
        reason: reason.to_owned(),
    }
}

fn read_fallback_entries(
    path: &Path,
) -> Result<Option<BTreeMap<CredentialName, SecretString>>, CredentialError> {
    let Some((file, size)) = open_fallback_checked(path)? else {
        return Ok(None);
    };
    parse_fallback_file(path, file, size).map(Some)
}

fn open_fallback_checked(path: &Path) -> Result<Option<(File, usize)>, CredentialError> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = match open(path, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(error) if error == Errno::NOENT => return Ok(None),
        Err(error) if error == Errno::LOOP => {
            return Err(CredentialError::InsecureFallbackFile {
                path: path.to_path_buf(),
                reason: InsecureFileReason::Symlink,
            });
        }
        Err(error) => {
            return Err(CredentialError::FallbackRead {
                path: path.to_path_buf(),
                source: error.into(),
            });
        }
    };
    let stat = fstat(&fd).map_err(|error| CredentialError::FallbackRead {
        path: path.to_path_buf(),
        source: error.into(),
    })?;
    if !FileType::from_raw_mode(stat.st_mode).is_file() {
        return Err(CredentialError::InsecureFallbackFile {
            path: path.to_path_buf(),
            reason: InsecureFileReason::NotRegularFile,
        });
    }
    if stat.st_mode & 0o077 != 0 {
        return Err(CredentialError::InsecureFallbackFile {
            path: path.to_path_buf(),
            reason: InsecureFileReason::BroadPermissions {
                mode: stat.st_mode & 0o777,
            },
        });
    }
    if stat.st_size < 0
        || u64::try_from(stat.st_size).is_ok_and(|size| size > MAX_FALLBACK_FILE_BYTES)
    {
        return Err(malformed(path, "credentials file exceeds the 1 MiB limit"));
    }
    let size = usize::try_from(stat.st_size).unwrap_or(0);
    Ok(Some((File::from(fd), size)))
}

#[expect(
    clippy::verbose_file_reads,
    reason = "must read from the already-open, symlink-checked descriptor"
)]
fn parse_fallback_file(
    path: &Path,
    file: File,
    size: usize,
) -> Result<BTreeMap<CredentialName, SecretString>, CredentialError> {
    let mut file = file;
    let mut bytes = Vec::with_capacity(size);
    if let Err(source) = file.read_to_end(&mut bytes) {
        bytes.zeroize();
        return Err(CredentialError::FallbackRead {
            path: path.to_path_buf(),
            source,
        });
    }
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => {
            let mut bytes = error.into_bytes();
            bytes.zeroize();
            return Err(malformed(path, "credentials file is not valid UTF-8"));
        }
    };
    let secret_text = SecretString::from(text);
    let mut table: toml::Table = toml::from_str(secret_text.expose_secret())
        .map_err(|_error| malformed(path, "invalid TOML syntax"))?;
    match table.remove("version") {
        Some(toml::Value::Integer(FALLBACK_FILE_VERSION)) => {}
        Some(toml::Value::Integer(other)) => {
            scrub_table(&mut table);
            return Err(malformed(
                path,
                &format!("unsupported credentials file version {other} (expected 1)"),
            ));
        }
        Some(_) => {
            scrub_table(&mut table);
            return Err(malformed(path, "`version` must be the integer 1"));
        }
        None => {
            scrub_table(&mut table);
            return Err(malformed(path, "missing `version = 1`"));
        }
    }
    let credentials = table.remove("credentials");
    if credentials.is_none() {
        scrub_table(&mut table);
        return Err(malformed(path, "missing `[credentials]` table"));
    }
    if !table.is_empty() {
        scrub_table(&mut table);
        return Err(malformed(path, "unexpected top-level keys"));
    }
    let mut credentials = match credentials {
        Some(toml::Value::Table(table)) => table,
        Some(mut value) => {
            scrub_value(&mut value);
            return Err(malformed(path, "`credentials` must be a table"));
        }
        None => return Err(malformed(path, "missing `[credentials]` table")),
    };
    for (key, value) in &credentials {
        if CredentialName::parse(key).is_err() {
            scrub_table(&mut credentials);
            return Err(malformed(
                path,
                "invalid credential name in `[credentials]`",
            ));
        }
        if !matches!(value, toml::Value::String(_)) {
            scrub_table(&mut credentials);
            return Err(malformed(path, "credential values must be strings"));
        }
    }
    let mut entries = BTreeMap::new();
    for (key, value) in credentials {
        if let (Ok(name), toml::Value::String(secret)) = (CredentialName::parse(&key), value) {
            entries.insert(name, SecretString::from(secret));
        }
    }
    Ok(entries)
}

fn serialize_fallback_entries(
    path: &Path,
    entries: &BTreeMap<CredentialName, SecretString>,
) -> Result<SecretString, CredentialError> {
    let mut credentials = toml::Table::new();
    for (name, secret) in entries {
        credentials.insert(
            name.as_str().to_owned(),
            toml::Value::String(secret.expose_secret().to_owned()),
        );
    }
    let mut document = toml::Table::new();
    document.insert(
        "version".to_owned(),
        toml::Value::Integer(FALLBACK_FILE_VERSION),
    );
    document.insert("credentials".to_owned(), toml::Value::Table(credentials));
    let rendered = match toml::to_string(&document) {
        Ok(rendered) => rendered,
        Err(_error) => {
            scrub_table(&mut document);
            return Err(CredentialError::FallbackWrite {
                path: path.to_path_buf(),
                source: std::io::Error::other("failed to serialize fallback credentials"),
            });
        }
    };
    scrub_table(&mut document);
    Ok(SecretString::from(rendered))
}

fn scrub_table(table: &mut toml::Table) {
    for value in table.iter_mut().map(|(_key, value)| value) {
        scrub_value(value);
    }
}

fn scrub_value(value: &mut toml::Value) {
    match value {
        toml::Value::String(secret) => {
            let mut taken = std::mem::take(secret);
            taken.zeroize();
        }
        toml::Value::Table(table) => scrub_table(table),
        toml::Value::Array(items) => {
            for item in items {
                scrub_value(item);
            }
        }
        _ => {}
    }
}

fn write_fallback_file(
    path: &Path,
    entries: &BTreeMap<CredentialName, SecretString>,
) -> Result<(), CredentialError> {
    let rendered = serialize_fallback_entries(path, entries)?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .map_err(|source| CredentialError::FallbackWrite {
            path: path.to_path_buf(),
            source,
        })?;
    let (temp_path, mut file) = create_temp_file(parent, path)?;
    let mut guard = TempFileGuard {
        path: temp_path.clone(),
        armed: true,
    };
    file.write_all(rendered.expose_secret().as_bytes())
        .map_err(|source| CredentialError::FallbackWrite {
            path: path.to_path_buf(),
            source,
        })?;
    fsync(&file).map_err(|error| CredentialError::FallbackWrite {
        path: path.to_path_buf(),
        source: error.into(),
    })?;
    drop(file);
    std::fs::rename(&temp_path, path).map_err(|source| CredentialError::FallbackWrite {
        path: path.to_path_buf(),
        source,
    })?;
    guard.armed = false;
    let directory = open(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| CredentialError::FallbackWrite {
        path: path.to_path_buf(),
        source: error.into(),
    })?;
    fsync(&directory).map_err(|error| CredentialError::FallbackWrite {
        path: path.to_path_buf(),
        source: error.into(),
    })?;
    drop(directory);
    Ok(())
}

fn create_temp_file(parent: &Path, target: &Path) -> Result<(PathBuf, File), CredentialError> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let file_name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("credentials.toml");
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    for _attempt in 0..16 {
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".{file_name}.tmp.{}.{sequence}",
            std::process::id()
        ));
        match open(&candidate, flags, Mode::RUSR | Mode::WUSR) {
            Ok(fd) => return Ok((candidate, File::from(fd))),
            Err(error) if error == Errno::EXIST => {}
            Err(error) => {
                return Err(CredentialError::FallbackWrite {
                    path: target.to_path_buf(),
                    source: error.into(),
                });
            }
        }
    }
    Err(CredentialError::FallbackWrite {
        path: target.to_path_buf(),
        source: std::io::Error::other("could not create a unique temporary credentials file"),
    })
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            drop(std::fs::remove_file(&self.path));
        }
    }
}

#[cfg(test)]
mod tests;
