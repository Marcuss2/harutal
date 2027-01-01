//! Internal filesystem helpers for atomic 0600 writes, safe copies, and `UUIDv7` generation.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::bundle::read_file_no_follow;
use crate::error::SkillError;

/// Per-file copy cap (8 MiB), matching the total bundle limit.
const MAX_COPY_FILE_BYTES: u64 = 8 * 1024 * 1024;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Creates a directory tree with 0700 permissions on newly created directories.
pub(crate) fn ensure_dir(path: &Path) -> Result<(), SkillError> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|source| SkillError::Io {
            path: path.to_path_buf(),
            source,
        })
}

/// Writes bytes atomically with a 0600 temporary file, fsync, rename, and parent fsync.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), SkillError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    ensure_dir(parent)?;
    let file_name = path.file_name().and_then(OsStr::to_str).unwrap_or("file");
    let pid = std::process::id();
    let mut created = None;
    for _ in 0..64 {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{file_name}.tmp.{pid}.{sequence}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&candidate)
        {
            Ok(file) => {
                created = Some((candidate, file));
                break;
            }
            Err(source) if source.kind() == ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(SkillError::Io {
                    path: path.to_path_buf(),
                    source,
                });
            }
        }
    }
    let Some((temp_path, mut file)) = created else {
        return Err(SkillError::Io {
            path: path.to_path_buf(),
            source: std::io::Error::new(
                ErrorKind::AlreadyExists,
                "could not allocate a unique temporary file",
            ),
        });
    };
    let write_result = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(source) = write_result {
        drop(fs::remove_file(&temp_path));
        return Err(SkillError::Io {
            path: path.to_path_buf(),
            source,
        });
    }
    if let Err(source) = fs::rename(&temp_path, path) {
        drop(fs::remove_file(&temp_path));
        return Err(SkillError::Io {
            path: path.to_path_buf(),
            source,
        });
    }
    let directory = File::open(parent).map_err(|source| SkillError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    directory.sync_all().map_err(|source| SkillError::Io {
        path: parent.to_path_buf(),
        source,
    })
}

/// Writes a UTF-8 string atomically with 0600 permissions.
pub(crate) fn write_atomic_str(path: &Path, contents: &str) -> Result<(), SkillError> {
    write_atomic(path, contents.as_bytes())
}

/// Removes a directory tree without following symbolic links.
pub(crate) fn remove_dir_safe(root: &Path) -> Result<(), SkillError> {
    let metadata = fs::symlink_metadata(root).map_err(|source| SkillError::Io {
        path: root.to_path_buf(),
        source,
    })?;
    if metadata.file_type().is_symlink() {
        return Err(SkillError::SymlinkRejected {
            path: root.to_path_buf(),
        });
    }
    if !metadata.is_dir() {
        return Err(SkillError::InvalidInput {
            reason: format!("not a directory: {}", root.display()),
        });
    }
    fs::remove_dir_all(root).map_err(|source| SkillError::Io {
        path: root.to_path_buf(),
        source,
    })
}

/// Copies a directory tree safely, rejecting symbolic links and non-regular files.
pub(crate) fn copy_dir_safe(source: &Path, destination: &Path) -> Result<(), SkillError> {
    let mut budget = CopyBudget { files: 0, bytes: 0 };
    copy_dir_recursive(source, destination, 0, &mut budget)
}

const MAX_COPY_FILES: usize = 512;
const MAX_COPY_TOTAL_BYTES: u64 = 8 * 1024 * 1024;
const MAX_COPY_DEPTH: usize = 8;

struct CopyBudget {
    files: usize,
    bytes: u64,
}

fn copy_dir_recursive(
    source: &Path,
    destination: &Path,
    depth: usize,
    budget: &mut CopyBudget,
) -> Result<(), SkillError> {
    if depth > MAX_COPY_DEPTH {
        return Err(SkillError::InvalidBundle {
            reason: format!("directory nesting exceeds {MAX_COPY_DEPTH} levels"),
        });
    }
    let metadata = fs::symlink_metadata(source).map_err(|source_err| SkillError::Io {
        path: source.to_path_buf(),
        source: source_err,
    })?;
    if metadata.file_type().is_symlink() {
        return Err(SkillError::SymlinkRejected {
            path: source.to_path_buf(),
        });
    }
    if !metadata.is_dir() {
        return Err(SkillError::InvalidBundle {
            reason: format!("not a directory: {}", source.display()),
        });
    }
    ensure_dir(destination)?;
    let mut entries = Vec::new();
    let read_dir = fs::read_dir(source).map_err(|source_err| SkillError::Io {
        path: source.to_path_buf(),
        source: source_err,
    })?;
    for entry in read_dir {
        let entry = entry.map_err(|source_err| SkillError::Io {
            path: source.to_path_buf(),
            source: source_err,
        })?;
        entries.push(entry);
    }
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let target = destination.join(entry.file_name());
        let metadata = fs::symlink_metadata(&path).map_err(|source_err| SkillError::Io {
            path: path.clone(),
            source: source_err,
        })?;
        if metadata.file_type().is_symlink() {
            return Err(SkillError::SymlinkRejected { path });
        }
        if metadata.is_dir() {
            copy_dir_recursive(&path, &target, depth + 1, budget)?;
        } else if metadata.is_file() {
            budget.files = budget.files.saturating_add(1);
            if budget.files > MAX_COPY_FILES {
                return Err(SkillError::SizeLimit {
                    path,
                    limit: MAX_COPY_FILES as u64,
                    actual: budget.files as u64,
                });
            }
            let bytes = read_file_no_follow(&path, MAX_COPY_FILE_BYTES)?;
            budget.bytes = budget.bytes.saturating_add(bytes.len() as u64);
            if budget.bytes > MAX_COPY_TOTAL_BYTES {
                return Err(SkillError::SizeLimit {
                    path,
                    limit: MAX_COPY_TOTAL_BYTES,
                    actual: budget.bytes,
                });
            }
            let mode = if metadata.permissions().mode() & 0o100 != 0 {
                0o700
            } else {
                0o600
            };
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(&target)
                .map_err(|source_err| SkillError::Io {
                    path: target.clone(),
                    source: source_err,
                })?;
            file.write_all(&bytes)
                .and_then(|()| file.sync_all())
                .map_err(|source_err| SkillError::Io {
                    path: target.clone(),
                    source: source_err,
                })?;
        } else {
            return Err(SkillError::InvalidBundle {
                reason: format!("unsupported non-regular file: {}", path.display()),
            });
        }
    }
    Ok(())
}

/// Returns a deterministic sorted temporary sibling path for a destination directory.
pub(crate) fn temp_sibling(destination: &Path, prefix: &str) -> PathBuf {
    let parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = destination
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("entry");
    let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(
        ".{prefix}-{name}.{}.{sequence}",
        std::process::id()
    ))
}
