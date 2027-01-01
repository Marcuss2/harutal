//! Revocable workspace trust ledger stored under the XDG data root.

use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use harutal_core::skills::TrustStatus;
use toml_edit::{DocumentMut, Item, Value};

use crate::error::SkillError;
use crate::fsutil;

/// Ledger version written to `trusted-workspaces.toml`.
pub const TRUST_LEDGER_VERSION: i64 = 1;

/// Path-based workspace trust ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceTrustLedger {
    path: PathBuf,
}

impl WorkspaceTrustLedger {
    /// Creates a ledger backed by `path`.
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Returns the ledger file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the trust status for `workspace`.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::Io`] when the ledger cannot be read or [`SkillError::Parse`] when it
    /// is malformed.
    pub fn status(&self, workspace: &Path) -> Result<TrustStatus, SkillError> {
        let canonical = canonical_workspace_path(workspace);
        let entries = self.read_entries()?;
        let trusted = entries.iter().any(|entry| entry == &canonical);
        Ok(TrustStatus {
            workspace: canonical,
            trusted,
        })
    }

    /// Returns whether `workspace` is currently trusted.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::Io`] or [`SkillError::Parse`] when the ledger cannot be read.
    pub fn is_trusted(&self, workspace: &Path) -> Result<bool, SkillError> {
        Ok(self.status(workspace)?.trusted)
    }

    /// Grants or revokes trust for `workspace` atomically.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::Io`], [`SkillError::Parse`], or [`SkillError::InvalidInput`] when the
    /// ledger cannot be updated.
    pub fn set_trust(&self, workspace: &Path, trusted: bool) -> Result<TrustStatus, SkillError> {
        let canonical = fs::canonicalize(workspace).map_err(|error| SkillError::InvalidInput {
            reason: format!(
                "workspace must be an existing directory to change trust: {}: {error}",
                workspace.display()
            ),
        })?;
        if !canonical.is_dir() {
            return Err(SkillError::InvalidInput {
                reason: format!("workspace is not a directory: {}", workspace.display()),
            });
        }
        let mut entries = self.read_entries()?;
        let changed = if trusted {
            if entries.iter().any(|entry| entry == &canonical) {
                false
            } else {
                entries.push(canonical.clone());
                true
            }
        } else {
            let before = entries.len();
            entries.retain(|entry| entry != &canonical);
            before != entries.len()
        };
        if changed {
            entries.sort();
            entries.dedup();
            self.write_entries(&entries)?;
        }
        Ok(TrustStatus {
            workspace: canonical,
            trusted,
        })
    }

    fn read_entries(&self) -> Result<Vec<PathBuf>, SkillError> {
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => {
                return Err(SkillError::Io {
                    path: self.path.clone(),
                    source,
                });
            }
        };
        parse_ledger(&self.path, &text)
    }

    fn write_entries(&self, entries: &[PathBuf]) -> Result<(), SkillError> {
        let mut document = DocumentMut::new();
        document.insert("version", Item::Value(Value::from(TRUST_LEDGER_VERSION)));
        let mut array = toml_edit::Array::new();
        for entry in entries {
            let text = entry.to_str().ok_or_else(|| SkillError::InvalidInput {
                reason: format!("workspace path is not valid UTF-8: {}", entry.display()),
            })?;
            array.push(text);
        }
        document.insert("workspaces", Item::Value(Value::Array(array)));
        fsutil::write_atomic_str(&self.path, &document.to_string())
    }
}

fn parse_ledger(path: &Path, text: &str) -> Result<Vec<PathBuf>, SkillError> {
    let document = text
        .parse::<DocumentMut>()
        .map_err(|error| SkillError::Parse {
            path: path.to_path_buf(),
            message: format!("invalid TOML: {error}"),
        })?;
    let version = document
        .get("version")
        .and_then(Item::as_value)
        .and_then(Value::as_integer);
    if version != Some(TRUST_LEDGER_VERSION) {
        return Err(SkillError::Parse {
            path: path.to_path_buf(),
            message: format!("`version` must be {TRUST_LEDGER_VERSION}"),
        });
    }
    let workspaces = document
        .get("workspaces")
        .and_then(Item::as_value)
        .and_then(Value::as_array)
        .ok_or_else(|| SkillError::Parse {
            path: path.to_path_buf(),
            message: "`workspaces` must be an array of paths".to_owned(),
        })?;
    let mut entries = Vec::new();
    for value in workspaces {
        let Some(raw) = value.as_str() else {
            return Err(SkillError::Parse {
                path: path.to_path_buf(),
                message: "`workspaces` entries must be strings".to_owned(),
            });
        };
        let candidate = PathBuf::from(raw);
        if !candidate.is_absolute() {
            continue;
        }
        // Stored paths are literal grants: never re-canonicalize on read, because replacing a
        // trusted directory with a symlink would otherwise transfer trust to the symlink target.
        entries.push(normalize_lexical(&candidate));
    }
    entries.sort();
    entries.dedup();
    Ok(entries)
}

/// Canonicalizes a workspace path, falling back to a lexical absolute path when it is missing.
#[must_use]
pub fn canonical_workspace_path(path: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        return canonical;
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    normalize_lexical(&absolute)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut output = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => output.push(prefix.as_os_str()),
            Component::RootDir => output.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                output.pop();
            }
            Component::Normal(part) => output.push(part),
        }
    }
    output
}
