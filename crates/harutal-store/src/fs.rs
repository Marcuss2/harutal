//! XDG session-directory layout and durable filesystem helpers.
//!
//! A session directory is `$XDG_DATA_HOME/harutal/sessions/<session-id>/` and holds
//! `events.jsonl`, `session.lock`, and `blobs/<sha256>` (see `docs/design/sessions.md`).
//! The XDG root itself is resolved by `harutal-config`; this module only owns the
//! per-session layout and the shared typed [`StoreError`].

use std::fs::{self, File};
use std::io::{self, Write as _};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use harutal_core::error::ImageError;
use harutal_core::ids::{Seq, SessionId, Sha256Digest};
use thiserror::Error;

/// Errors produced by the durable session store.
#[derive(Debug, Error)]
pub enum StoreError {
    /// A filesystem operation failed.
    #[error("I/O error at {path}: {source}")]
    Io {
        /// The path involved in the failed operation.
        path: PathBuf,
        /// The underlying I/O error.
        #[source]
        source: io::Error,
    },
    /// A log record could not be serialized to JSON.
    #[error("failed to serialize a log record: {reason}")]
    Serialize {
        /// Why serialization failed.
        reason: String,
    },
    /// The session log file is empty (it has no header line).
    #[error("session log {path} is empty")]
    EmptyLog {
        /// The log file path.
        path: PathBuf,
    },
    /// The first line of the session log is not a valid session header.
    #[error("invalid session header in {path}: {reason}")]
    InvalidHeader {
        /// The log file path.
        path: PathBuf,
        /// Why the header was rejected.
        reason: String,
    },
    /// The session log uses an event format newer than this app supports.
    #[error(
        "session log {path} has unsupported format {found} (this app supports format {supported})"
    )]
    UnsupportedFormat {
        /// The log file path.
        path: PathBuf,
        /// The format version found in the header.
        found: NonZeroU32,
        /// The format version this app writes and reads.
        supported: NonZeroU32,
    },
    /// The session log ends with an incomplete or malformed trailing record.
    ///
    /// This is a repairable crash artifact: the intact valid prefix is reported, but the log
    /// does not open normally until [`crate::jsonl::JsonlLog::repair_truncated_tail`] is called
    /// explicitly.
    #[error(
        "session log {path} is truncated after {valid_events} valid events ({valid_bytes} of {total_bytes} bytes): {reason}"
    )]
    TruncatedLog {
        /// The log file path.
        path: PathBuf,
        /// The number of complete valid events before the trailing corruption.
        valid_events: usize,
        /// The byte length of the intact valid prefix.
        valid_bytes: u64,
        /// The total byte length of the file.
        total_bytes: u64,
        /// What kind of trailing corruption was found.
        reason: String,
    },
    /// The session log is corrupt before a later record; this is never repaired.
    #[error("session log {path} is corrupt at line {line}: {reason}")]
    CorruptLog {
        /// The log file path.
        path: PathBuf,
        /// The 1-based line number of the corrupt record.
        line: usize,
        /// Why the record was rejected.
        reason: String,
    },
    /// A sealed segment is missing, compressed incorrectly, or does not match its reference.
    #[error("session segment {path} is corrupt: {reason}")]
    CorruptSegment {
        /// The segment file path.
        path: PathBuf,
        /// Why the segment was rejected.
        reason: String,
    },
    /// An incremental read cursor no longer describes the session log.
    ///
    /// This is not log corruption: the caller should fall back to a full
    /// [`crate::jsonl::JsonlLog::scan`] and take a fresh
    /// [`crate::jsonl::LogCursor`].
    #[error("session log {path} cannot be read from the cursor: {reason}")]
    InvalidCursor {
        /// The log file path.
        path: PathBuf,
        /// Why the cursor was rejected.
        reason: String,
    },
    /// The session log has a gap or repeat in its 0-based sequence numbers.
    #[error(
        "session log {path} has a sequence gap at line {line}: expected {expected}, found {found}"
    )]
    SequenceGap {
        /// The log file path.
        path: PathBuf,
        /// The next 0-based sequence number that was expected.
        expected: Seq,
        /// The sequence number found in the record.
        found: Seq,
        /// The 1-based line number of the offending record.
        line: usize,
    },
    /// A batch being appended does not continue the log's sequence numbers gap-free.
    #[error("batch event {index} has seq {found}, expected {expected}")]
    BatchSequenceMismatch {
        /// The sequence number that was expected at this position.
        expected: Seq,
        /// The sequence number carried by the batch envelope.
        found: Seq,
        /// The 0-based index of the offending envelope within the batch.
        index: usize,
    },
    /// Another process or handle holds the session writer lock.
    #[error("session lock {path} is held by pid {pid:?} on host {host:?}")]
    Locked {
        /// The lock file path.
        path: PathBuf,
        /// The recorded holder process id, when readable.
        pid: Option<u32>,
        /// The recorded holder host name, when readable.
        host: Option<String>,
    },
    /// A file already exists where creation was requested.
    #[error("path {path} already exists")]
    AlreadyExists {
        /// The existing path.
        path: PathBuf,
    },
    /// An image failed format, dimension, or size validation.
    #[error(transparent)]
    Image(#[from] ImageError),
    /// A referenced blob file is missing.
    #[error("blob {digest} is missing")]
    MissingBlob {
        /// The missing blob digest.
        digest: Sha256Digest,
    },
    /// A stored blob failed SHA-256 verification.
    #[error("blob {digest} is corrupt: {reason}")]
    CorruptBlob {
        /// The blob digest whose content did not match.
        digest: Sha256Digest,
        /// Why verification failed.
        reason: String,
    },
}

impl StoreError {
    /// Returns `true` when the error describes a repairable trailing crash artifact.
    ///
    /// Only [`StoreError::TruncatedLog`] is repairable. Mid-log corruption, sequence gaps, and
    /// invalid headers are always fatal.
    #[must_use]
    pub const fn is_repairable(&self) -> bool {
        matches!(self, Self::TruncatedLog { .. })
    }
}

/// The on-disk directory layout of one session.
///
/// ```text
/// <root>/
/// ├── events.jsonl     # header record + one event per line, append-only
/// ├── session.lock     # advisory single-writer lock (pid + host)
/// └── blobs/
///     └── <sha256>     # immutable image bytes, one file per content hash
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDir {
    root: PathBuf,
}

impl SessionDir {
    /// Creates a session directory handle rooted at `root`.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Creates the handle for `sessions_root/<session-id>`.
    #[must_use]
    pub fn for_session(sessions_root: &Path, session_id: &SessionId) -> Self {
        Self::new(sessions_root.join(session_id.to_string()))
    }

    /// Returns the session directory root.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the append-only `events.jsonl` path.
    #[must_use]
    pub fn events_path(&self) -> PathBuf {
        self.root.join("events.jsonl")
    }

    /// Returns the `session.lock` path.
    #[must_use]
    pub fn lock_path(&self) -> PathBuf {
        self.root.join("session.lock")
    }

    /// Returns the `blobs/` directory path.
    #[must_use]
    pub fn blobs_dir(&self) -> PathBuf {
        self.root.join("blobs")
    }

    /// Returns the cached session-title file path.
    #[must_use]
    pub fn title_path(&self) -> PathBuf {
        self.root.join("title")
    }

    /// Returns the content-addressed `blobs/<64-hex>` path for `digest`.
    #[must_use]
    pub fn blob_path(&self, digest: &Sha256Digest) -> PathBuf {
        self.blobs_dir().join(digest.to_hex())
    }

    /// Creates the session directory and its `blobs/` subdirectory if needed.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] when the directories cannot be created.
    pub fn ensure_layout(&self) -> Result<(), StoreError> {
        create_dir_all(&self.root)?;
        create_dir_all(&self.blobs_dir())?;
        Ok(())
    }

    /// Writes the derived session-title cache atomically.
    ///
    /// The authoritative history is the `session/renamed` event in `events.jsonl`; this small
    /// cache lets sidebar summaries read the current title without scanning a long log. An empty
    /// title records that the custom name was cleared.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] when the cache cannot be written or fsynced.
    pub fn write_title(&self, title: &str) -> Result<(), StoreError> {
        write_atomic(&self.root, &self.title_path(), title.as_bytes())
    }

    /// Reads the derived session-title cache, returning `None` when no cache file exists.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] when the cache file exists but cannot be read.
    pub fn read_title(&self) -> Result<Option<String>, StoreError> {
        match fs::read_to_string(self.title_path()) {
            Ok(contents) => Ok(Some(contents)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io_error(&self.title_path(), error)),
        }
    }

    /// Permanently removes this session directory, including its log, lock file, and blobs.
    ///
    /// Callers must first close any writer for the session and hold its writer lock so a
    /// concurrent writer cannot append while the directory is removed. Removing an absent
    /// session directory succeeds so a retried deletion is idempotent.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] when the directory or its parent cannot be updated.
    pub fn remove_all(&self) -> Result<(), StoreError> {
        match fs::remove_dir_all(&self.root) {
            Ok(()) => {
                if let Some(parent) = self.root.parent() {
                    fsync_dir(parent)?;
                }
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(io_error(&self.root, error)),
        }
    }
}

/// Wraps an I/O failure with the path that caused it.
pub(crate) fn io_error(path: &Path, source: io::Error) -> StoreError {
    StoreError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// Creates `path` and all parent directories, mapping I/O failures to [`StoreError::Io`].
///
/// # Errors
///
/// Returns [`StoreError::Io`] when the directory cannot be created.
pub fn create_dir_all(path: &Path) -> Result<(), StoreError> {
    fs::create_dir_all(path).map_err(|source| io_error(path, source))
}

/// Flushes a directory entry table to durable storage.
///
/// # Errors
///
/// Returns [`StoreError::Io`] when the directory cannot be opened or fsynced.
pub fn fsync_dir(dir: &Path) -> Result<(), StoreError> {
    let handle = File::open(dir).map_err(|source| io_error(dir, source))?;
    handle.sync_all().map_err(|source| io_error(dir, source))
}

/// Atomically writes `bytes` to `path` via temp file + fsync + rename + directory fsync.
///
/// The temp file is created in `dir` (the same directory as `path`) so the rename stays on one
/// filesystem. An existing file at `path` is replaced atomically.
///
/// # Errors
///
/// Returns [`StoreError::Io`] when the temp file, write, fsync, rename, or directory fsync fails.
pub fn write_atomic(dir: &Path, path: &Path, bytes: &[u8]) -> Result<(), StoreError> {
    let mut temp = tempfile::Builder::new()
        .prefix(".harutal-tmp-")
        .tempfile_in(dir)
        .map_err(|source| io_error(dir, source))?;
    temp.write_all(bytes)
        .map_err(|source| io_error(temp.path(), source))?;
    temp.as_file()
        .sync_all()
        .map_err(|source| io_error(temp.path(), source))?;
    temp.persist(path)
        .map_err(|error| io_error(path, error.error))?;
    fsync_dir(dir)
}

/// Atomically creates `path` with `bytes`, failing if `path` already exists.
///
/// Uses temp file + fsync + no-clobber rename + directory fsync so a crash never leaves a
/// partially written file and an existing file is never overwritten.
///
/// # Errors
///
/// Returns [`StoreError::AlreadyExists`] when `path` already exists, or [`StoreError::Io`] for
/// other filesystem failures.
pub fn write_atomic_new(dir: &Path, path: &Path, bytes: &[u8]) -> Result<(), StoreError> {
    let mut temp = tempfile::Builder::new()
        .prefix(".harutal-tmp-")
        .tempfile_in(dir)
        .map_err(|source| io_error(dir, source))?;
    temp.write_all(bytes)
        .map_err(|source| io_error(temp.path(), source))?;
    temp.as_file()
        .sync_all()
        .map_err(|source| io_error(temp.path(), source))?;
    match temp.persist_noclobber(path) {
        Ok(_) => fsync_dir(dir),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            Err(StoreError::AlreadyExists {
                path: path.to_path_buf(),
            })
        }
        Err(error) => Err(io_error(path, error.error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_dir_layout_paths_are_canonical() {
        let dir = SessionDir::new("/tmp/sessions/0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11");
        assert_eq!(
            dir.root(),
            Path::new("/tmp/sessions/0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11")
        );
        assert_eq!(dir.events_path(), dir.root().join("events.jsonl"));
        assert_eq!(dir.lock_path(), dir.root().join("session.lock"));
        assert_eq!(dir.blobs_dir(), dir.root().join("blobs"));
        let digest = Sha256Digest::from_bytes(b"blob");
        assert_eq!(
            dir.blob_path(&digest),
            dir.blobs_dir().join(digest.to_hex())
        );
        assert_eq!(digest.to_hex().len(), 64);
    }

    #[test]
    fn for_session_uses_uuid_directory_name() {
        let id: SessionId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11".parse().unwrap();
        let dir = SessionDir::for_session(Path::new("/data/sessions"), &id);
        assert_eq!(
            dir.root(),
            Path::new("/data/sessions/0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11")
        );
    }

    #[test]
    fn ensure_layout_creates_root_and_blobs_dir() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path().join("nested/session"));
        dir.ensure_layout().unwrap();
        assert!(dir.root().is_dir());
        assert!(dir.blobs_dir().is_dir());
    }

    #[test]
    fn remove_all_deletes_session_directory_log_and_blobs_idempotently() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path().join("session"));
        dir.ensure_layout().unwrap();
        fs::write(dir.events_path(), b"header\n").unwrap();
        let digest = Sha256Digest::from_bytes(b"blob");
        fs::write(dir.blob_path(&digest), b"blob").unwrap();
        assert!(dir.root().is_dir());

        dir.remove_all().unwrap();
        assert!(!dir.root().exists());
        assert!(temp.path().is_dir());
        // Retried deletion is a no-op rather than an error.
        dir.remove_all().unwrap();
        assert!(!dir.root().exists());
    }

    #[test]
    fn write_atomic_replaces_existing_and_leaves_no_temp_files() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("target");
        write_atomic(temp.path(), &path, b"first").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"first");
        write_atomic(temp.path(), &path, b"second").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        let entries: Vec<_> = fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("target")]);
    }

    #[test]
    fn write_atomic_new_refuses_to_overwrite() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("created");
        write_atomic_new(temp.path(), &path, b"original").unwrap();
        let error = write_atomic_new(temp.path(), &path, b"replacement").unwrap_err();
        assert!(matches!(error, StoreError::AlreadyExists { .. }));
        assert_eq!(fs::read(&path).unwrap(), b"original");
    }

    #[test]
    fn store_error_classifies_only_truncated_logs_as_repairable() {
        let truncated = StoreError::TruncatedLog {
            path: PathBuf::from("events.jsonl"),
            valid_events: 2,
            valid_bytes: 100,
            total_bytes: 110,
            reason: "unterminated trailing fragment".to_owned(),
        };
        assert!(truncated.is_repairable());
        let corrupt = StoreError::CorruptLog {
            path: PathBuf::from("events.jsonl"),
            line: 3,
            reason: "bad json".to_owned(),
        };
        assert!(!corrupt.is_repairable());
        let gap = StoreError::SequenceGap {
            path: PathBuf::from("events.jsonl"),
            expected: Seq(1),
            found: Seq(2),
            line: 3,
        };
        assert!(!gap.is_repairable());
    }
}
