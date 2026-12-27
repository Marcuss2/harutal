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
mod tests {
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
}
