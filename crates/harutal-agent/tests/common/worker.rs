//! Shared resolution of the Harutal-owned Monty worker binary for integration tests.
//!
//! Integration tests in `harutal-agent` live in a different Cargo package than
//! `harutal-runtime`, which defines the `harutal-monty-worker` binary. Cargo only
//! sets `CARGO_BIN_EXE_harutal-monty-worker` for tests in the package that defines
//! the binary, so it is not available here. Tests therefore locate the worker from
//! the running test executable, which Cargo places in the same target directory
//! and profile as the worker:
//!
//! - default layout: `<repo>/target/debug/harutal-monty-worker`
//! - relocated layout: `$CARGO_TARGET_DIR/debug/harutal-monty-worker`
//! - release profile: `target/release/harutal-monty-worker`
//! - custom profiles, `--target <triple>` layouts, and Cargo's per-package build
//!   artifact layout: the profile directory above the test executable's `deps`
//!   or `build` directory
//!
//! Resolution order:
//!
//! 1. `HARUTAL_MONTY_WORKER_BIN` (or the legacy `HARUTAL_MONTY_WORKER` alias) when
//!    set. The override must name an existing file; an invalid override is an
//!    error and never silently falls back to another location.
//! 2. `harutal-monty-worker` next to the test executable or in the profile
//!    directory above its `deps` or `build` directory.
//!
//! The worker must be built with the same profile as the tests, for example
//! `cargo build -p harutal-runtime --bin harutal-monty-worker` for the default
//! `debug` layout or `cargo build -p harutal-runtime --bin harutal-monty-worker
//! --release` for `release`. Discovery never guesses `target/debug` for another
//! profile, so a stale default-layout binary cannot mask a missing worker.

use std::env;
use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};

/// Explicit override for the integration-test worker binary path.
pub const WORKER_BIN_ENV: &str = "HARUTAL_MONTY_WORKER_BIN";

/// Legacy override accepted by the M3 integration tests before this helper existed.
pub const LEGACY_WORKER_ENV: &str = "HARUTAL_MONTY_WORKER";

const WORKER_BINARY_NAME: &str = "harutal-monty-worker";

/// Error returned when the integration-test worker binary cannot be resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerBinaryError {
    message: String,
}

impl WorkerBinaryError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for WorkerBinaryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for WorkerBinaryError {}

/// Returns the worker binary file name for the current target platform.
#[must_use]
pub fn worker_file_name() -> String {
    format!("{WORKER_BINARY_NAME}{}", env::consts::EXE_SUFFIX)
}

/// Resolves the Monty worker binary for the current integration test process.
///
/// # Errors
///
/// Returns [`WorkerBinaryError`] when an explicit override is invalid or when no
/// worker binary exists in the running test executable's profile directory.
pub fn resolve_worker_binary() -> Result<PathBuf, WorkerBinaryError> {
    let override_path = env_override();
    let current_exe = env::current_exe().map_err(|error| {
        WorkerBinaryError::new(format!(
            "cannot determine the integration test executable path to locate `{WORKER_BINARY_NAME}`: {error}"
        ))
    })?;
    resolve_from(override_path.as_deref(), &current_exe)
}

fn env_override() -> Option<PathBuf> {
    [WORKER_BIN_ENV, LEGACY_WORKER_ENV]
        .into_iter()
        .find_map(|name| env::var_os(name).map(PathBuf::from))
}

/// Resolves the worker binary from an explicit override and a test executable path.
///
/// # Errors
///
/// Returns [`WorkerBinaryError`] when the override does not exist or no worker is
/// present in the test executable's profile directory.
pub fn resolve_from(
    override_path: Option<&Path>,
    current_exe: &Path,
) -> Result<PathBuf, WorkerBinaryError> {
    if let Some(path) = override_path {
        if path.is_file() {
            return Ok(path.to_path_buf());
        }
        return Err(WorkerBinaryError::new(format!(
            "invalid explicit worker binary override: {} does not exist or is not a file",
            path.display()
        )));
    }
    let binary_name = worker_file_name();
    let Some(parent) = current_exe.parent() else {
        return Err(WorkerBinaryError::new(format!(
            "test executable {} has no parent directory to locate `{binary_name}`",
            current_exe.display()
        )));
    };
    let mut profile_dir = None;
    let mut ancestor = Some(parent);
    while let Some(directory) = ancestor {
        let candidate = directory.join(&binary_name);
        if candidate.is_file() {
            return Ok(candidate);
        }
        if directory.join("deps").is_dir() || directory.join("build").is_dir() {
            profile_dir = Some(directory.to_path_buf());
            break;
        }
        ancestor = directory.parent();
    }
    let profile_dir = profile_dir.unwrap_or_else(|| parent.to_path_buf());
    let profile = profile_dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("<unknown>");
    let profile_flag = match profile {
        "debug" => String::new(),
        "release" => " --release".to_owned(),
        other => format!(" --profile {other}"),
    };
    Err(WorkerBinaryError::new(format!(
        "owned worker binary `{binary_name}` missing in the test profile directory {} (profile `{profile}`); \
         build it with the same profile: `cargo build -p harutal-runtime --bin harutal-monty-worker{profile_flag}` \
         or set {WORKER_BIN_ENV} to an explicit worker binary path",
        profile_dir.display()
    )))
}
