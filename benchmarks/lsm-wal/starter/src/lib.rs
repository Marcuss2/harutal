#![forbid(unsafe_code)]
//! Crash-safe, leveled, MVCC LSM-tree key-value store (benchmark starter crate).
//!
//! Pure Rust `std` only — do not add external dependencies.

use std::fmt;
use std::ops::Bound;
use std::path::Path;

/// Errors returned by [`Db`] and snapshot operations.
#[derive(Debug)]
pub enum Error {
    /// Underlying filesystem I/O failure.
    Io(std::io::Error),
    /// On-disk checksum, framing, manifest, or format corruption.
    Corrupt {
        /// Human-readable description of the detected corruption.
        context: String,
    },
    /// Invalid caller-supplied argument or configuration option.
    InvalidArgument(String),
    /// Operation attempted on a closed [`Db`] handle or on a snapshot after [`Db::close`].
    Closed,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Corrupt { context } => write!(f, "corrupt database state: {context}"),
            Self::InvalidArgument(msg) => write!(f, "invalid argument: {msg}"),
            Self::Closed => f.write_str("database is closed"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Corrupt { .. } | Self::InvalidArgument(_) | Self::Closed => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

/// Configuration options for opening a [`Db`].
///
/// Any zero-valued numeric option is rejected by [`Db::open`] with [`Error::InvalidArgument`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// Approximate byte threshold before the active memtable flushes to L0 (default: 64 KiB).
    pub memtable_max_bytes: usize,
    /// Target SSTable data block size in bytes (default: 4096).
    pub block_size_bytes: usize,
    /// Number of L0 SSTables that triggers compaction into L1 (default: 4).
    pub l0_compaction_trigger: usize,
    /// Size multiplier between adjacent non-L0 levels (default: 4).
    pub level_size_multiplier: usize,
    /// Target maximum total bytes for level 1 (default: 256 KiB).
    pub l1_max_bytes: usize,
    /// Whether WAL writes and manifest updates call `sync_data`/`sync_all` (default: `true`).
    pub sync_writes: bool,
    /// Whether SSTable and WAL checksums are verified on read and recovery (default: `true`).
    pub verify_checksums: bool,
    /// When `true`, torn trailing WAL bytes return [`Error::Corrupt`] instead of truncating (default: `false`).
    pub paranoid_recovery: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            memtable_max_bytes: 64 * 1024,
            block_size_bytes: 4096,
            l0_compaction_trigger: 4,
            level_size_multiplier: 4,
            l1_max_bytes: 256 * 1024,
            sync_writes: true,
            verify_checksums: true,
            paranoid_recovery: false,
        }
    }
}

/// Observable operational and recovery statistics for a [`Db`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    /// Approximate live bytes currently stored in the active memtable.
    pub memtable_bytes: usize,
    /// Current active WAL file size in bytes (0 after a clean flush resets the WAL).
    pub wal_bytes: u64,
    /// Number of live SSTable files at each level (`index == level`).
    pub level_file_counts: Vec<usize>,
    /// Total live SSTable bytes at each level (`index == level`).
    pub level_bytes: Vec<u64>,
    /// Cumulative number of compactions completed (per handle or persisted).
    pub total_compactions: u64,
    /// Number of WAL frames replayed during the most recent [`Db::open`] (1 per `put`, `delete`, or `write_batch` frame).
    pub recovered_wal_records: u64,
    /// Number of torn trailing WAL bytes truncated during the most recent [`Db::open`].
    pub truncated_wal_bytes: u64,
    /// Exact number of live MVCC snapshots currently held (introduced in Turn 4).
    pub active_snapshots: usize,
}

/// Crash-safe, leveled LSM-tree key-value store.
///
/// Dropping a [`Db`] releases the directory lock **without** flushing the memtable or
/// truncating/deleting the WAL (so dropping simulates an ungraceful crash). Call [`Db::close`]
/// for a clean shutdown.
pub struct Db {
    _private: (),
}

impl Db {
    /// Opens or creates a database inside `dir`, acquiring an exclusive `LOCK` file.
    ///
    /// Releases `LOCK` on failure, rejects zero-valued numeric [`Options`] with
    /// [`Error::InvalidArgument`], and returns [`Error::Corrupt`] on malformed metadata.
    pub fn open(dir: impl AsRef<Path>, opts: Options) -> Result<Self, Error> {
        let _ = (dir, opts);
        todo!("implement Db::open in Turn 1")
    }

    /// Inserts or overwrites `key` with `value`.
    pub fn put(&self, key: &[u8], value: &[u8]) -> Result<(), Error> {
        let _ = (key, value);
        todo!("implement Db::put in Turn 1")
    }

    /// Returns the latest live value for `key`, or `Ok(None)` if absent or deleted.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        let _ = key;
        todo!("implement Db::get in Turn 1")
    }

    /// Deletes `key` (no-op if not present).
    pub fn delete(&self, key: &[u8]) -> Result<(), Error> {
        let _ = key;
        todo!("implement Db::delete in Turn 1")
    }

    /// Returns all live `(key, value)` pairs in sorted lexicographic key order within `[start, end]`.
    #[allow(clippy::type_complexity)]
    pub fn scan(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, Error> {
        let _ = (start, end);
        todo!("implement Db::scan in Turn 1")
    }

    /// Flushes the active memtable to a new L0 SSTable if non-empty.
    pub fn flush(&self) -> Result<(), Error> {
        todo!("implement Db::flush in Turn 1")
    }

    /// Forces compaction across levels until invariants hold (introduced in Turn 3).
    pub fn compact(&self) -> Result<(), Error> {
        todo!("implement Db::compact in Turn 3")
    }

    /// Returns a snapshot of current database statistics.
    pub fn stats(&self) -> Stats {
        todo!("implement Db::stats in Turn 1")
    }

    /// Flushes pending state, syncs durable metadata, releases the directory lock, and closes the handle.
    pub fn close(self) -> Result<(), Error> {
        todo!("implement Db::close in Turn 1")
    }
}
