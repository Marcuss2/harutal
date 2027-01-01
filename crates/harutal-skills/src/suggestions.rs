//! Persistent pending skill-suggestion storage under the XDG data root.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use harutal_core::ids::{MillisTimestamp, SessionId, SkillSuggestionId};
use harutal_core::skills::{PendingSkillSuggestion, SkillDescription, SkillName};

use crate::bundle::read_file_no_follow;
use crate::error::SkillError;
use crate::fsutil;

/// Maximum persisted suggestion JSON size (1 MiB).
const MAX_SUGGESTION_BYTES: u64 = 1024 * 1024;

/// Directory-backed store for pending skill suggestions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSuggestionsStore {
    root: PathBuf,
}

impl PendingSuggestionsStore {
    /// Creates a store rooted at `root` (`$XDG_DATA_HOME/harutal/pending/skills`).
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Returns the store root.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Persists a pending suggestion atomically under `<root>/<id>/suggestion.json`.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::Serde`] or [`SkillError::Io`] when writing fails.
    pub fn save(&self, suggestion: &PendingSkillSuggestion) -> Result<(), SkillError> {
        let directory = self.entry_dir(suggestion.id);
        fsutil::ensure_dir(&directory)?;
        let json = serde_json::to_vec_pretty(suggestion).map_err(|error| SkillError::Serde {
            message: error.to_string(),
        })?;
        let mut bytes = json;
        bytes.push(b'\n');
        fsutil::write_atomic(&directory.join("suggestion.json"), &bytes)
    }

    /// Lists pending suggestions sorted by `created_at` then id.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::Parse`] for a corrupt suggestion record or [`SkillError::Io`] when
    /// the store directory cannot be read.
    pub fn list(
        &self,
        session_id: Option<SessionId>,
    ) -> Result<Vec<PendingSkillSuggestion>, SkillError> {
        let read_dir = match fs::read_dir(&self.root) {
            Ok(read_dir) => read_dir,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => {
                return Err(SkillError::Io {
                    path: self.root.clone(),
                    source,
                });
            }
        };
        let mut suggestions = Vec::new();
        for entry in read_dir {
            let entry = entry.map_err(|source| SkillError::Io {
                path: self.root.clone(),
                source,
            })?;
            let path = entry.path();
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(source) => {
                    return Err(SkillError::Io {
                        path: path.clone(),
                        source,
                    });
                }
            };
            if metadata.file_type().is_symlink() {
                tracing::warn!(path = %path.display(), "skipping symlink in pending suggestions store");
                continue;
            }
            if !metadata.is_dir() {
                continue;
            }
            let suggestion_path = path.join("suggestion.json");
            match fs::symlink_metadata(&suggestion_path) {
                Ok(metadata) if metadata.is_file() => {}
                Ok(_) => {
                    tracing::warn!(path = %suggestion_path.display(), "skipping non-regular suggestion record");
                    continue;
                }
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(source) => {
                    return Err(SkillError::Io {
                        path: suggestion_path,
                        source,
                    });
                }
            }
            let record = match read_suggestion(&suggestion_path) {
                Ok(record) => record,
                Err(error) => {
                    tracing::warn!(path = %suggestion_path.display(), error = %error, "skipping corrupt pending suggestion");
                    continue;
                }
            };
            let directory_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            if record.id.to_string() != directory_name {
                tracing::warn!(
                    path = %suggestion_path.display(),
                    "skipping pending suggestion whose id does not match its directory"
                );
                continue;
            }
            if session_id.is_some_and(|wanted| wanted != record.source_session_id) {
                continue;
            }
            suggestions.push(record);
        }
        suggestions.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.id.to_string().cmp(&right.id.to_string()))
        });
        Ok(suggestions)
    }

    /// Loads one pending suggestion by id.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::SuggestionNotFound`] when absent, or parse/IO errors.
    pub fn get(&self, id: SkillSuggestionId) -> Result<PendingSkillSuggestion, SkillError> {
        let directory = self.entry_dir(id);
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(SkillError::SymlinkRejected { path: directory });
            }
            Ok(metadata) if !metadata.is_dir() => {
                return Err(SkillError::InvalidInput {
                    reason: format!(
                        "suggestion entry is not a directory: {}",
                        directory.display()
                    ),
                });
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Err(SkillError::SuggestionNotFound { id: id.to_string() });
            }
            Err(source) => {
                return Err(SkillError::Io {
                    path: directory,
                    source,
                });
            }
        }
        let path = directory.join("suggestion.json");
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() => read_suggestion(&path),
            Ok(_) => Err(SkillError::InvalidInput {
                reason: format!(
                    "suggestion record is not a regular file: {}",
                    path.display()
                ),
            }),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                Err(SkillError::SuggestionNotFound { id: id.to_string() })
            }
            Err(source) => Err(SkillError::Io { path, source }),
        }
    }

    /// Updates the editable name and description of one pending suggestion.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::SuggestionNotFound`] when absent, or parse/IO errors.
    pub fn update(
        &self,
        id: SkillSuggestionId,
        name: SkillName,
        description: SkillDescription,
    ) -> Result<PendingSkillSuggestion, SkillError> {
        let mut suggestion = self.get(id)?;
        if !self.entry_dir(id).is_dir() {
            return Err(SkillError::SuggestionNotFound { id: id.to_string() });
        }
        suggestion.name = name;
        suggestion.description = description;
        suggestion.updated_at = MillisTimestamp::new(jiff::Timestamp::now());
        self.save(&suggestion)?;
        Ok(suggestion)
    }

    /// Removes one pending suggestion and returns the removed record.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::SuggestionNotFound`] when absent, or parse/IO errors.
    pub fn remove(&self, id: SkillSuggestionId) -> Result<PendingSkillSuggestion, SkillError> {
        let suggestion = self.get(id)?;
        fsutil::remove_dir_safe(&self.entry_dir(id))?;
        Ok(suggestion)
    }

    fn entry_dir(&self, id: SkillSuggestionId) -> PathBuf {
        self.root.join(id.to_string())
    }
}

fn read_suggestion(path: &Path) -> Result<PendingSkillSuggestion, SkillError> {
    let bytes = read_file_no_follow(path, MAX_SUGGESTION_BYTES)?;
    serde_json::from_slice(&bytes).map_err(|error| SkillError::Parse {
        path: path.to_path_buf(),
        message: error.to_string(),
    })
}
