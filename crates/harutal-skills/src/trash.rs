//! Recoverable skill Trash storage under the XDG data root.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use harutal_core::ids::{MillisTimestamp, SkillTrashId};
use harutal_core::skills::{SkillName, SkillOrigin, SkillScope, SkillTrashEntry};

use crate::bundle::read_file_no_follow;
use crate::error::SkillError;
use crate::fsutil;

/// Maximum metadata file size accepted when reading Trash entries.
const MAX_METADATA_BYTES: u64 = 1024 * 1024;

/// Directory-backed recoverable Trash store for skill bundles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashStore {
    root: PathBuf,
}

impl TrashStore {
    /// Creates a Trash store rooted at `root` (`$XDG_DATA_HOME/harutal/trash/skills`).
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Returns the Trash root.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the directory for one Trash entry id.
    #[must_use]
    pub fn entry_dir(&self, id: SkillTrashId) -> PathBuf {
        self.root.join(id.to_string())
    }

    /// Lists Trash entries sorted by deletion timestamp then id.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::Parse`] for corrupt metadata or [`SkillError::Io`] for read failures.
    pub fn list(&self) -> Result<Vec<SkillTrashEntry>, SkillError> {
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
        let mut entries = Vec::new();
        for entry in read_dir {
            let entry = entry.map_err(|source| SkillError::Io {
                path: self.root.clone(),
                source,
            })?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path).map_err(|source| SkillError::Io {
                path: path.clone(),
                source,
            })?;
            if metadata.file_type().is_symlink() {
                tracing::warn!(path = %path.display(), "skipping symlink in Trash store");
                continue;
            }
            if !metadata.is_dir() {
                continue;
            }
            let metadata_path = path.join("metadata.json");
            match fs::symlink_metadata(&metadata_path) {
                Ok(metadata) if metadata.is_file() => {}
                Ok(_) => {
                    tracing::warn!(path = %metadata_path.display(), "skipping non-regular Trash metadata");
                    continue;
                }
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(source) => {
                    return Err(SkillError::Io {
                        path: metadata_path,
                        source,
                    });
                }
            }
            match read_entry_file(&metadata_path) {
                Ok(entry) => entries.push(entry),
                Err(error) => {
                    tracing::warn!(path = %metadata_path.display(), error = %error, "skipping corrupt Trash metadata");
                }
            }
        }
        entries.sort_by(|left, right| {
            left.deleted_at
                .cmp(&right.deleted_at)
                .then_with(|| left.id.to_string().cmp(&right.id.to_string()))
        });
        Ok(entries)
    }

    /// Loads one Trash entry metadata record by id.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::TrashNotFound`] when absent, or parse/IO errors.
    pub fn get(&self, id: SkillTrashId) -> Result<SkillTrashEntry, SkillError> {
        let directory = self.entry_dir(id);
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(SkillError::SymlinkRejected { path: directory });
            }
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(SkillError::InvalidInput {
                    reason: format!("Trash entry is not a directory: {}", directory.display()),
                });
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Err(SkillError::TrashNotFound { id: id.to_string() });
            }
            Err(source) => {
                return Err(SkillError::Io {
                    path: directory,
                    source,
                });
            }
        }
        let metadata_path = directory.join("metadata.json");
        match read_entry_file(&metadata_path) {
            Ok(entry) => Ok(entry),
            Err(SkillError::Io { source, .. }) if source.kind() == ErrorKind::NotFound => {
                Err(SkillError::TrashNotFound { id: id.to_string() })
            }
            Err(error) => Err(error),
        }
    }

    /// Backs up a skill directory into Trash and returns its metadata entry.
    ///
    /// # Errors
    ///
    /// Returns a typed error when the source contains symlinks or cannot be copied or recorded.
    pub fn backup(
        &self,
        source_dir: &Path,
        name: SkillName,
        scope: SkillScope,
        origin: SkillOrigin,
        workspace: Option<&Path>,
        note: Option<String>,
    ) -> Result<SkillTrashEntry, SkillError> {
        let id = SkillTrashId::new_v7(uuid::Timestamp::now(uuid::NoContext));
        let directory = self.entry_dir(id);
        let bundle_destination = directory.join("bundle").join(name.as_ref());
        if let Err(error) = fsutil::copy_dir_safe(source_dir, &bundle_destination) {
            cleanup_if_present(&directory);
            return Err(error);
        }
        let entry = SkillTrashEntry {
            id,
            name,
            scope,
            origin,
            original_path: source_dir.to_path_buf(),
            workspace: workspace.map(Path::to_path_buf),
            deleted_at: MillisTimestamp::new(jiff::Timestamp::now()),
            note,
        };
        if let Err(error) = write_entry_metadata(&directory, &entry) {
            cleanup_if_present(&directory);
            return Err(error);
        }
        Ok(entry)
    }

    /// Restores one Trash entry to a destination that must not already exist.
    ///
    /// The Trash entry is removed after a successful copy.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::TrashNotFound`] when the entry is absent, or copy/IO errors.
    pub fn restore(&self, id: SkillTrashId, destination: &Path) -> Result<(), SkillError> {
        let directory = self.entry_dir(id);
        let entry = self.get(id)?;
        match fs::symlink_metadata(destination) {
            Ok(_) => {
                return Err(SkillError::InvalidInput {
                    reason: format!(
                        "restore destination already exists: {}",
                        destination.display()
                    ),
                });
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(source) => {
                return Err(SkillError::Io {
                    path: destination.to_path_buf(),
                    source,
                });
            }
        }
        let source = directory.join("bundle").join(entry.name.as_ref());
        let parent = destination
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fsutil::ensure_dir(parent)?;
        let temporary = fsutil::temp_sibling(destination, "restore");
        if let Err(error) = fsutil::copy_dir_safe(&source, &temporary) {
            if temporary.exists() {
                drop(fsutil::remove_dir_safe(&temporary));
            }
            return Err(error);
        }
        if let Err(source) = fs::rename(&temporary, destination) {
            if temporary.exists() {
                drop(fsutil::remove_dir_safe(&temporary));
            }
            return Err(SkillError::Io {
                path: destination.to_path_buf(),
                source,
            });
        }
        fsutil::remove_dir_safe(&directory)?;
        Ok(())
    }

    /// Permanently deletes one Trash entry.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::TrashNotFound`] when the entry is absent, or I/O errors.
    pub fn delete(&self, id: SkillTrashId) -> Result<(), SkillError> {
        let directory = self.entry_dir(id);
        match fs::symlink_metadata(&directory) {
            Ok(_) => fsutil::remove_dir_safe(&directory),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                Err(SkillError::TrashNotFound { id: id.to_string() })
            }
            Err(source) => Err(SkillError::Io {
                path: directory,
                source,
            }),
        }
    }
}

fn cleanup_if_present(directory: &Path) {
    if directory.exists() {
        drop(fsutil::remove_dir_safe(directory));
    }
}

fn write_entry_metadata(directory: &Path, entry: &SkillTrashEntry) -> Result<(), SkillError> {
    let json = serde_json::to_vec_pretty(entry).map_err(|error| SkillError::Serde {
        message: error.to_string(),
    })?;
    let mut bytes = json;
    bytes.push(b'\n');
    fsutil::write_atomic(&directory.join("metadata.json"), &bytes)
}

fn read_entry_file(path: &Path) -> Result<SkillTrashEntry, SkillError> {
    let bytes = read_file_no_follow(path, MAX_METADATA_BYTES)?;
    serde_json::from_slice(&bytes).map_err(|error| SkillError::Parse {
        path: path.to_path_buf(),
        message: error.to_string(),
    })
}
