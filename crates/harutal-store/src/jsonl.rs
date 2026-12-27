//! Append-only JSONL framing, validation, and atomic batch appends.
//!
//! `events.jsonl` starts with a header record and continues with one event envelope per
//! newline-terminated line (see `docs/design/sessions.md`). Sequence numbers are 0-based and
//! gap-free. A malformed or incomplete record at the very end of the file is a repairable crash
//! artifact but is reported as a typed [`StoreError::TruncatedLog`] error until
//! [`JsonlLog::repair_truncated_tail`] is called explicitly; a malformed record followed by any
//! later data is fatal [`StoreError::CorruptLog`] and is never repaired. Explicit repair never
//! deletes damaged tail bytes: it first preserves them byte-for-byte in the deterministic
//! sibling `<events>.truncated` crash artifact (no-clobber), then truncates the active log.

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Component, Path, PathBuf};

use harutal_core::events::{
    CompactionStatus, EventEnvelope, LogRecord, SegmentInfo, SegmentReference, SessionEvent,
    SessionHeader,
};
use harutal_core::ids::{Seq, Sha256Digest};
use jiff::Timestamp;

use crate::fs::{SessionDir, StoreError, io_error};
use crate::projection::live_events_for_checkpoint;

/// Number of active-segment events at which the next committed compaction seals the segment.
pub const SPLIT_EVENT_THRESHOLD: u64 = 20_000;

/// The result of scanning an `events.jsonl` file from the beginning.
///
/// `events` always holds the longest intact, gap-free prefix. When `trailing` is `Some`, the
/// log is not intact: it ends with a repairable truncated or malformed record. Only an intact
/// prefix (`trailing.is_none()`) opens normally.
#[derive(Debug, Clone, PartialEq)]
pub struct LogPrefix {
    /// The validated session header from line 1.
    pub header: SessionHeader,
    /// The longest intact, gap-free prefix of event envelopes. For a complete segmented session
    /// this is the global sequence from 0; for an active-only read it starts at
    /// `header.segment.first_seq`.
    pub events: Vec<EventEnvelope>,
    /// Byte length of the intact valid prefix (the end of the last complete valid line).
    pub valid_bytes: u64,
    /// Total byte length of the file at scan time.
    pub total_bytes: u64,
    /// Repairable trailing corruption after the valid prefix, if any.
    pub trailing: Option<TrailingCorruption>,
}

impl LogPrefix {
    /// Returns `true` when the file is exactly an intact, gap-free valid prefix.
    #[must_use]
    pub fn is_intact(&self) -> bool {
        self.trailing.is_none() && self.valid_bytes == self.total_bytes
    }

    /// Returns the next gap-free sequence number to append (`events.len()`).
    #[must_use]
    pub fn next_seq(&self) -> Seq {
        if let Some(last) = self.events.last() {
            Seq(last.seq.0.saturating_add(1))
        } else {
            self.header
                .segment()
                .map_or(Seq(0), |segment| segment.first_seq)
        }
    }

    /// Returns the sequence number of the last valid event, if any.
    #[must_use]
    pub fn last_seq(&self) -> Option<Seq> {
        self.events.last().map(|envelope| envelope.seq)
    }
}

/// The longest valid prefix usable to continue a session, with sealed-history status.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextPrefix {
    /// The validated prefix. When sealed history is unavailable this is the active segment only
    /// and starts with a `context/checkpoint` carrying the live context.
    pub prefix: LogPrefix,
    /// A description of the sealed-history failure when only the active segment could be read.
    pub sealed_history_error: Option<String>,
}

/// A validated read position at the end of a session log prefix.
///
/// A cursor records where a previous read stopped (`valid_bytes`, the end of the last complete
/// valid line) and which sequence number comes next, so [`JsonlLog::read_suffix`] can read only
/// the events appended since then instead of re-reading and re-parsing the whole log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogCursor {
    valid_bytes: u64,
    next_seq: Seq,
    require_checksum: bool,
}

impl LogCursor {
    /// Creates a cursor positioned at the end of a validated prefix.
    #[must_use]
    pub fn after_prefix(prefix: &LogPrefix) -> Self {
        Self {
            valid_bytes: prefix.valid_bytes,
            next_seq: prefix.next_seq(),
            require_checksum: prefix.header.checksum().is_some(),
        }
    }

    /// Returns the byte length of the validated prefix this cursor sits at.
    #[must_use]
    pub const fn valid_bytes(&self) -> u64 {
        self.valid_bytes
    }

    /// Returns the next gap-free sequence number expected after this cursor.
    #[must_use]
    pub const fn next_seq(&self) -> Seq {
        self.next_seq
    }

    /// Moves the cursor to the end of the events returned by `suffix`.
    pub fn advance(&mut self, suffix: &LogSuffix) {
        self.valid_bytes = suffix.valid_bytes;
        self.next_seq = Seq(self.next_seq.0.saturating_add(suffix.events.len() as u64));
    }
}

/// The events appended to a session log after a [`LogCursor`].
#[derive(Debug, Clone, PartialEq)]
pub struct LogSuffix {
    /// The gap-free event envelopes appended after the cursor.
    pub events: Vec<EventEnvelope>,
    /// Byte length of the validated prefix including `events` (the new cursor position).
    pub valid_bytes: u64,
    /// Total byte length of the file at read time.
    pub total_bytes: u64,
    /// Repairable trailing corruption after `events`, if any.
    pub trailing: Option<TrailingCorruption>,
}

impl LogSuffix {
    /// Returns `true` when the file is exactly the validated prefix plus `events`.
    #[must_use]
    pub fn is_intact(&self) -> bool {
        self.trailing.is_none() && self.valid_bytes == self.total_bytes
    }

    /// Returns `true` when nothing was appended since the cursor.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events.is_empty() && self.trailing.is_none()
    }
}

/// A repairable crash artifact at the end of a session log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrailingCorruption {
    /// Bytes after the last newline do not form a complete newline-terminated line.
    UnterminatedFragment {
        /// The number of trailing bytes after the valid prefix.
        bytes: u64,
    },
    /// The final newline-terminated line is not a valid event record.
    MalformedLine {
        /// The 1-based line number of the malformed trailing line.
        line: usize,
        /// The byte length of the malformed trailing line, including its newline.
        bytes: u64,
        /// Why the line was rejected.
        reason: String,
    },
}

impl TrailingCorruption {
    /// Returns a human-readable description of the trailing corruption.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::UnterminatedFragment { bytes } => {
                format!("unterminated trailing fragment of {bytes} bytes")
            }
            Self::MalformedLine {
                line,
                bytes,
                reason,
            } => format!("malformed trailing line {line} ({bytes} bytes): {reason}"),
        }
    }
}

/// What [`JsonlLog::repair_truncated_tail`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairReport {
    /// `true` when trailing bytes were preserved and truncated away; `false` when the log was
    /// already intact.
    pub repaired: bool,
    /// The number of bytes removed from the end of `events.jsonl`.
    pub removed_bytes: u64,
    /// The byte length of the remaining intact valid prefix.
    pub valid_bytes: u64,
    /// The number of valid events remaining in the log.
    pub valid_events: usize,
    /// The sibling crash-artifact path holding the exact damaged tail bytes, when repaired.
    pub preserved_artifact: Option<PathBuf>,
    /// The number of exact damaged tail bytes preserved in the crash artifact.
    pub preserved_bytes: u64,
}

/// What [`JsonlLog::split_after_compaction`] sealed and started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitReport {
    /// Path of the immutable compressed segment relative to the session directory.
    pub segment_path: String,
    /// First sequence number contained in the sealed segment.
    pub first_seq: Seq,
    /// Last sequence number contained in the sealed segment.
    pub last_seq: Seq,
    /// Number of top-level events in the sealed segment.
    pub event_count: u64,
    /// Sequence number of the checkpoint event that starts the new active segment.
    pub checkpoint_seq: Seq,
}

/// Bytes accounted for by a streaming event-line parse.
struct ParsedEventLines {
    /// Bytes of complete valid records.
    consumed: u64,
    /// All bytes read, including a repairable trailing artifact.
    total_read: u64,
    /// Trailing corruption, if any.
    trailing: Option<TrailingCorruption>,
}

/// Reads one newline-terminated record from `reader` and returns its byte length.
fn read_line_bytes<R: BufRead>(
    reader: &mut R,
    line: &mut Vec<u8>,
    path: &Path,
) -> Result<u64, StoreError> {
    let read = reader
        .read_until(b'\n', line)
        .map_err(|source| io_error(path, source))?;
    u64::try_from(read).map_err(|error| StoreError::CorruptLog {
        path: path.to_path_buf(),
        line: 0,
        reason: format!("record length does not fit in u64: {error}"),
    })
}

/// An append-only `events.jsonl` log.
///
/// The handle is stateless and path-based: every read and append re-validates the on-disk
/// prefix, so a stale handle can never append past a gap or a truncated tail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonlLog {
    path: PathBuf,
}

impl JsonlLog {
    /// Creates a handle for the log at `path`.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Creates a handle for the `events.jsonl` inside `dir`.
    #[must_use]
    pub fn for_session(dir: &SessionDir) -> Self {
        Self::new(dir.events_path())
    }

    /// Returns the log file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the deterministic sibling crash-artifact path used to preserve a damaged tail.
    ///
    /// For `events.jsonl` this is `events.jsonl.truncated` in the same directory. The artifact is
    /// created only by [`JsonlLog::repair_truncated_tail`] and is never clobbered.
    #[must_use]
    pub fn truncated_artifact_path(&self) -> PathBuf {
        let mut name = self
            .path
            .file_name()
            .map(std::ffi::OsStr::to_os_string)
            .unwrap_or_default();
        name.push(".truncated");
        self.path.with_file_name(name)
    }

    /// Atomically creates a new log containing only the header line.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::AlreadyExists`] when the log already exists,
    /// [`StoreError::Serialize`] when the header cannot be serialized, or [`StoreError::Io`]
    /// when the file cannot be created or synced.
    pub fn create(&self, header: &SessionHeader) -> Result<(), StoreError> {
        let dir = self.parent_dir();
        crate::fs::create_dir_all(dir)?;
        let line = serialize_record(&LogRecord::Header(header.clone()))?;
        crate::fs::write_atomic_new(dir, &self.path, &line)
    }

    /// Reads and validates only line 1, regardless of its format version.
    ///
    /// Callers compare `header.format` with [`SessionHeader::SEGMENTED_FORMAT`] to open a session
    /// with a newer format read-only.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::EmptyLog`], [`StoreError::InvalidHeader`], or [`StoreError::Io`].
    pub fn read_header(&self) -> Result<SessionHeader, StoreError> {
        let file = fs::File::open(&self.path).map_err(|source| io_error(&self.path, source))?;
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        let read = reader
            .read_until(b'\n', &mut line)
            .map_err(|source| io_error(&self.path, source))?;
        if read == 0 {
            return Err(StoreError::EmptyLog {
                path: self.path.clone(),
            });
        }
        if !line.ends_with(b"\n") {
            return Err(StoreError::InvalidHeader {
                path: self.path.clone(),
                reason: "header line is not newline-terminated".to_owned(),
            });
        }
        line.pop();
        parse_header_line(&line, &self.path)
    }

    /// Scans the whole session (sealed segments followed by the active segment) and returns the
    /// longest valid prefix plus any repairable trailing artifact in the active file.
    ///
    /// A truncated or malformed trailing record is reported in [`LogPrefix::trailing`] rather
    /// than as an error so recovery can inspect it; the log still does not open normally until
    /// it is explicitly repaired. Mid-log corruption, sequence gaps, an invalid header, a corrupt
    /// sealed segment, and an unsupported format are always errors.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::EmptyLog`], [`StoreError::InvalidHeader`],
    /// [`StoreError::UnsupportedFormat`], [`StoreError::CorruptLog`],
    /// [`StoreError::CorruptSegment`], [`StoreError::SequenceGap`], or [`StoreError::Io`].
    pub fn scan(&self) -> Result<LogPrefix, StoreError> {
        let active = self.scan_active()?;
        self.load_full_prefix(active)
    }

    /// Scans only the active `events.jsonl` segment, without loading or decompressing sealed
    /// segments. The returned events are the active segment's top-level events; a segmented active
    /// segment starts with a `context/checkpoint` carrying the live events needed to reconstruct
    /// context.
    ///
    /// # Errors
    ///
    /// Returns the active-segment scan errors (header, format, corruption, sequence gap, I/O).
    pub fn read_active_prefix(&self) -> Result<LogPrefix, StoreError> {
        let prefix = self.scan_active()?;
        if let Some(trailing) = &prefix.trailing {
            return Err(StoreError::TruncatedLog {
                path: self.path.clone(),
                valid_events: prefix.events.len(),
                valid_bytes: prefix.valid_bytes,
                total_bytes: prefix.total_bytes,
                reason: trailing.describe(),
            });
        }
        Ok(prefix)
    }

    /// Reads the longest valid prefix usable to continue the session.
    ///
    /// Tries the full segmented chain first. If a sealed segment is missing or corrupt, falls back
    /// to the active segment only, which reconstructs live context from its `context/checkpoint`.
    /// Other errors, including a repairable truncated active tail, are returned unchanged.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`JsonlLog::read_valid_prefix`] except that a
    /// [`StoreError::CorruptSegment`] becomes a successful active-only read with
    /// [`ContextPrefix::sealed_history_error`] set, unless the active segment itself fails.
    pub fn read_context_prefix(&self) -> Result<ContextPrefix, StoreError> {
        match self.read_valid_prefix() {
            Ok(prefix) => Ok(ContextPrefix {
                prefix,
                sealed_history_error: None,
            }),
            Err(error @ StoreError::CorruptSegment { .. }) => {
                let prefix = self.read_active_prefix()?;
                Ok(ContextPrefix {
                    prefix,
                    sealed_history_error: Some(error.to_string()),
                })
            }
            Err(error) => Err(error),
        }
    }

    fn scan_active(&self) -> Result<LogPrefix, StoreError> {
        let file = fs::File::open(&self.path).map_err(|source| io_error(&self.path, source))?;
        let mut reader = BufReader::new(file);
        self.scan_reader(&mut reader)
    }

    fn scan_bytes(&self, bytes: &[u8]) -> Result<LogPrefix, StoreError> {
        let mut reader = bytes;
        self.scan_reader(&mut reader)
    }

    fn scan_reader<R: BufRead>(&self, reader: &mut R) -> Result<LogPrefix, StoreError> {
        let mut line = Vec::new();
        let header_bytes = read_line_bytes(reader, &mut line, &self.path)?;
        if header_bytes == 0 {
            return Err(StoreError::EmptyLog {
                path: self.path.clone(),
            });
        }
        if !line.ends_with(b"\n") {
            return Err(StoreError::InvalidHeader {
                path: self.path.clone(),
                reason: "header line is not newline-terminated".to_owned(),
            });
        }
        line.pop();
        let header = parse_header_line(&line, &self.path)?;
        if header.format > SessionHeader::SEGMENTED_FORMAT {
            return Err(StoreError::UnsupportedFormat {
                path: self.path.clone(),
                found: header.format,
                supported: SessionHeader::SEGMENTED_FORMAT,
            });
        }
        let segmented = header.format == SessionHeader::SEGMENTED_FORMAT;
        if segmented != header.segment().is_some() {
            return Err(StoreError::InvalidHeader {
                path: self.path.clone(),
                reason: if segmented {
                    "segmented log header is missing segment metadata".to_owned()
                } else {
                    "format 1 log header must not contain segment metadata".to_owned()
                },
            });
        }
        let first_seq = header.segment().map_or(Seq(0), |segment| segment.first_seq);
        let require_checksum = header.checksum().is_some();
        let mut events = Vec::new();
        let parsed = self.parse_event_lines(reader, first_seq, 2, require_checksum, &mut events)?;
        let valid_bytes = header_bytes.saturating_add(parsed.consumed);
        let total_bytes = header_bytes.saturating_add(parsed.total_read);
        Ok(LogPrefix {
            header,
            events,
            valid_bytes,
            total_bytes,
            trailing: parsed.trailing,
        })
    }

    /// Loads the complete logical event prefix by walking the sealed segment chain referenced by
    /// the active header. Single-file format-1 logs return unchanged. Every sealed segment is
    /// verified against its reference (compressed and uncompressed SHA-256, event count, sequence
    /// range) before its events are combined with the active segment.
    fn load_full_prefix(&self, active: LogPrefix) -> Result<LogPrefix, StoreError> {
        let Some(active_segment) = active.header.segment() else {
            return Ok(active);
        };
        let active_index = active_segment.index;
        let active_first_seq = active_segment.first_seq;
        let mut next_previous = active_segment.previous.clone();
        let mut sealed = Vec::new();
        let mut visited = BTreeSet::new();
        let mut previous_index = active_index;
        while let Some(reference) = next_previous {
            if !visited.insert(reference.path.clone()) {
                return Err(StoreError::CorruptSegment {
                    path: self.parent_dir().join(&reference.path),
                    reason: "segment chain contains a cycle".to_owned(),
                });
            }
            let prefix = self.read_sealed_segment(&reference)?;
            let first = prefix.events.first().map(|event| event.seq);
            let last = prefix.events.last().map(|event| event.seq);
            if prefix.events.len() as u64 != reference.event_count
                || first != Some(reference.first_seq)
                || last != Some(reference.last_seq)
            {
                return Err(StoreError::CorruptSegment {
                    path: self.parent_dir().join(&reference.path),
                    reason: "sealed segment contents do not match its reference".to_owned(),
                });
            }
            if let Some(segment) = prefix.header.segment() {
                if segment.first_seq != reference.first_seq || segment.index >= previous_index {
                    return Err(StoreError::CorruptSegment {
                        path: self.parent_dir().join(&reference.path),
                        reason: "sealed segment header metadata does not match its reference"
                            .to_owned(),
                    });
                }
                previous_index = segment.index;
            } else if reference.first_seq != Seq(0) {
                return Err(StoreError::CorruptSegment {
                    path: self.parent_dir().join(&reference.path),
                    reason: "format 1 sealed segment must start at sequence 0".to_owned(),
                });
            }
            next_previous = prefix
                .header
                .segment()
                .and_then(|segment| segment.previous.clone());
            sealed.push(prefix);
        }
        sealed.reverse();

        let mut events = Vec::new();
        let mut expected = Seq(0);
        for prefix in sealed {
            if prefix.trailing.is_some() {
                return Err(StoreError::CorruptSegment {
                    path: self.path.clone(),
                    reason: "sealed segment has trailing corruption".to_owned(),
                });
            }
            for event in prefix.events {
                if event.seq != expected {
                    return Err(StoreError::SequenceGap {
                        path: self.path.clone(),
                        expected,
                        found: event.seq,
                        line: 1,
                    });
                }
                expected = Seq(expected.0.saturating_add(1));
                events.push(event);
            }
        }
        if active_first_seq != expected {
            return Err(StoreError::SequenceGap {
                path: self.path.clone(),
                expected,
                found: active_first_seq,
                line: 1,
            });
        }
        for event in active.events {
            if event.seq != expected {
                return Err(StoreError::SequenceGap {
                    path: self.path.clone(),
                    expected,
                    found: event.seq,
                    line: 1,
                });
            }
            expected = Seq(expected.0.saturating_add(1));
            events.push(event);
        }
        Ok(LogPrefix {
            header: active.header,
            events,
            valid_bytes: active.valid_bytes,
            total_bytes: active.total_bytes,
            trailing: active.trailing,
        })
    }

    fn read_sealed_segment(&self, reference: &SegmentReference) -> Result<LogPrefix, StoreError> {
        let relative = Path::new(&reference.path);
        if relative.as_os_str().is_empty()
            || relative.is_absolute()
            || !relative
                .components()
                .all(|component| matches!(component, Component::Normal(_)))
        {
            return Err(StoreError::CorruptSegment {
                path: relative.to_path_buf(),
                reason: "sealed segment path must be a safe relative path".to_owned(),
            });
        }
        let path = self.parent_dir().join(relative);
        let compressed = fs::read(&path).map_err(|source| StoreError::CorruptSegment {
            path: path.clone(),
            reason: format!("cannot read sealed segment: {source}"),
        })?;
        if Sha256Digest::from_bytes(&compressed) != reference.sha256 {
            return Err(StoreError::CorruptSegment {
                path,
                reason: "compressed segment SHA-256 does not match its reference".to_owned(),
            });
        }
        let uncompressed = zstd::stream::decode_all(&compressed[..]).map_err(|error| {
            StoreError::CorruptSegment {
                path: path.clone(),
                reason: format!("cannot decompress sealed segment: {error}"),
            }
        })?;
        if Sha256Digest::from_bytes(&uncompressed) != reference.uncompressed_sha256 {
            return Err(StoreError::CorruptSegment {
                path,
                reason: "uncompressed segment SHA-256 does not match its reference".to_owned(),
            });
        }
        let log = Self::new(path.clone());
        let prefix = log.scan_bytes(&uncompressed)?;
        if prefix.trailing.is_some() {
            return Err(StoreError::CorruptSegment {
                path,
                reason: "sealed segment is not an intact log".to_owned(),
            });
        }
        Ok(prefix)
    }

    /// Seals the active segment after a committed compaction once it reaches `threshold`
    /// top-level events. The old active file is compressed into an immutable zstd segment, and
    /// the new active file starts with a format-2 header referencing it and a
    /// `context/checkpoint` event carrying the live events needed to reconstruct context.
    ///
    /// Returns `Ok(None)` when the threshold has not been reached or the active segment does not
    /// end with a committed `compaction/end { status: ok }`.
    ///
    /// # Errors
    ///
    /// Returns store errors from scanning, compression, hashing, or atomic file replacement.
    pub fn split_after_compaction(
        &self,
        threshold: u64,
        timestamp: Timestamp,
    ) -> Result<Option<SplitReport>, StoreError> {
        let active = self.read_active_prefix()?;
        if u64::try_from(active.events.len()).unwrap_or(u64::MAX) < threshold {
            return Ok(None);
        }
        if !matches!(
            active.events.last().map(|event| &event.event),
            Some(SessionEvent::CompactionEnd {
                status: CompactionStatus::Ok,
                ..
            })
        ) {
            return Ok(None);
        }
        let full = self.read_valid_prefix()?;
        let old_bytes = fs::read(&self.path).map_err(|source| io_error(&self.path, source))?;
        if u64::try_from(old_bytes.len()).unwrap_or(u64::MAX) != active.valid_bytes {
            return Err(StoreError::Io {
                path: self.path.clone(),
                source: std::io::Error::other("active log changed while splitting"),
            });
        }
        let first_seq = active.events.first().map_or(Seq(0), |event| event.seq);
        let last_seq = active.events.last().map_or(Seq(0), |event| event.seq);
        let event_count = u64::try_from(active.events.len()).unwrap_or(u64::MAX);
        let uncompressed_sha = Sha256Digest::from_bytes(&old_bytes);
        let compressed =
            zstd::stream::encode_all(&old_bytes[..], 3).map_err(|error| StoreError::Io {
                path: self.path.clone(),
                source: std::io::Error::other(format!("cannot compress segment: {error}")),
            })?;
        let compressed_sha = Sha256Digest::from_bytes(&compressed);
        let relative_path = format!(
            "segments/{}-{}-{}.jsonl.zst",
            first_seq.0,
            last_seq.0,
            compressed_sha.to_hex()
        );
        let segments_dir = self.parent_dir().join("segments");
        crate::fs::create_dir_all(&segments_dir)?;
        let segment_path = segments_dir.join(format!(
            "{}-{}-{}.jsonl.zst",
            first_seq.0,
            last_seq.0,
            compressed_sha.to_hex()
        ));
        crate::fs::write_atomic(&segments_dir, &segment_path, &compressed)?;

        let source_seq = full.last_seq().unwrap_or(last_seq);
        let checkpoint_seq = Seq(source_seq.0.saturating_add(1));
        let live_events = live_events_for_checkpoint(&full.events);
        let old_index = active.header.segment().map_or(0, |segment| segment.index);
        let new_header = {
            let mut header = active.header.clone();
            header.format = SessionHeader::SEGMENTED_FORMAT;
            header
                .with_segment(Some(SegmentInfo {
                    index: old_index.saturating_add(1),
                    first_seq: checkpoint_seq,
                    previous: Some(SegmentReference {
                        path: relative_path.clone(),
                        first_seq,
                        last_seq,
                        event_count,
                        sha256: compressed_sha,
                        uncompressed_sha256: uncompressed_sha,
                    }),
                }))
                .with_checksum(None)
        };
        let header_line = serialize_record(&LogRecord::Header(new_header))?;
        let checkpoint = EventEnvelope::new(
            checkpoint_seq,
            timestamp,
            SessionEvent::ContextCheckpoint {
                source_seq,
                events: live_events,
            },
        );
        let checkpoint_line = serialize_record(&LogRecord::Event(checkpoint))?;
        let mut new_active = Vec::with_capacity(header_line.len() + checkpoint_line.len());
        new_active.extend_from_slice(&header_line);
        new_active.extend_from_slice(&checkpoint_line);
        crate::fs::write_atomic(self.parent_dir(), &self.path, &new_active)?;
        Ok(Some(SplitReport {
            segment_path: relative_path,
            first_seq,
            last_seq,
            event_count,
            checkpoint_seq,
        }))
    }

    /// Parses newline-terminated event records from `reader` without buffering the whole log.
    ///
    /// Returns the bytes consumed by valid records, all bytes read (including a repairable
    /// trailing artifact), and the trailing corruption. A malformed or unterminated record at
    /// the end of the file is reported as [`TrailingCorruption`]; anything earlier is a fatal
    /// [`StoreError::CorruptLog`], and a sequence number that does not continue `first_seq` is a
    /// fatal [`StoreError::SequenceGap`].
    fn parse_event_lines<R: BufRead>(
        &self,
        reader: &mut R,
        first_seq: Seq,
        first_line: usize,
        require_checksum: bool,
        events: &mut Vec<EventEnvelope>,
    ) -> Result<ParsedEventLines, StoreError> {
        let mut line = Vec::new();
        let mut consumed = 0u64;
        let mut total_read = 0u64;
        let mut line_number = first_line;
        let mut trailing = None;
        loop {
            line.clear();
            let read = reader
                .read_until(b'\n', &mut line)
                .map_err(|source| io_error(&self.path, source))?;
            if read == 0 {
                break;
            }
            let read_bytes = u64::try_from(read).map_err(|error| StoreError::CorruptLog {
                path: self.path.clone(),
                line: line_number,
                reason: format!("record length does not fit in u64: {error}"),
            })?;
            total_read = total_read.saturating_add(read_bytes);
            let terminated = line.ends_with(b"\n");
            let record = if terminated {
                &line[..line.len() - 1]
            } else {
                &line[..]
            };
            if !terminated {
                trailing = Some(TrailingCorruption::UnterminatedFragment { bytes: read_bytes });
                break;
            }
            match parse_event_line(record, require_checksum) {
                Ok(envelope) => {
                    let expected = Seq(first_seq.0.saturating_add(events.len() as u64));
                    if envelope.seq != expected {
                        return Err(StoreError::SequenceGap {
                            path: self.path.clone(),
                            expected,
                            found: envelope.seq,
                            line: line_number,
                        });
                    }
                    events.push(envelope);
                    consumed = consumed.saturating_add(read_bytes);
                    line_number += 1;
                }
                Err(reason) => {
                    let has_more = !reader
                        .fill_buf()
                        .map_err(|source| io_error(&self.path, source))?
                        .is_empty();
                    if has_more {
                        return Err(StoreError::CorruptLog {
                            path: self.path.clone(),
                            line: line_number,
                            reason,
                        });
                    }
                    trailing = Some(TrailingCorruption::MalformedLine {
                        line: line_number,
                        bytes: read_bytes,
                        reason,
                    });
                    break;
                }
            }
        }
        Ok(ParsedEventLines {
            consumed,
            total_read,
            trailing,
        })
    }

    /// Reads only the events appended after `cursor` instead of the whole log.
    ///
    /// The caller must have validated the prefix the cursor sits at (its header and every event
    /// before it), for example by taking [`LogCursor::after_prefix`] of a [`JsonlLog::scan`].
    /// The cursor is rejected when the file shrank or when the byte before it is not a line
    /// boundary; a sequence number that does not continue [`LogCursor::next_seq`] is a fatal
    /// [`StoreError::SequenceGap`]. A malformed or unterminated record at the very end of the
    /// file is reported in [`LogSuffix::trailing`] and the returned `valid_bytes` stops at the
    /// last complete valid line.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidCursor`] when the cursor no longer describes the file,
    /// [`StoreError::SequenceGap`] or [`StoreError::CorruptLog`] for a corrupt or gapped
    /// continuation, or [`StoreError::Io`] when the file cannot be read.
    pub fn read_suffix(&self, cursor: LogCursor) -> Result<LogSuffix, StoreError> {
        let mut file = fs::File::open(&self.path).map_err(|source| io_error(&self.path, source))?;
        let total_bytes = file
            .metadata()
            .map_err(|source| io_error(&self.path, source))?
            .len();
        if total_bytes == cursor.valid_bytes {
            return Ok(LogSuffix {
                events: Vec::new(),
                valid_bytes: cursor.valid_bytes,
                total_bytes,
                trailing: None,
            });
        }
        if cursor.valid_bytes == 0 {
            return Err(StoreError::InvalidCursor {
                path: self.path.clone(),
                reason: "the cursor does not follow a validated header line".to_owned(),
            });
        }
        if total_bytes < cursor.valid_bytes {
            return Err(StoreError::InvalidCursor {
                path: self.path.clone(),
                reason: format!(
                    "the log is {total_bytes} bytes, shorter than the cursor at {}",
                    cursor.valid_bytes
                ),
            });
        }
        file.seek(SeekFrom::Start(cursor.valid_bytes - 1))
            .map_err(|source| io_error(&self.path, source))?;
        let mut boundary = [0u8; 1];
        file.read_exact(&mut boundary)
            .map_err(|source| io_error(&self.path, source))?;
        if boundary[0] != b'\n' {
            return Err(StoreError::InvalidCursor {
                path: self.path.clone(),
                reason: format!(
                    "byte {} is not a line boundary",
                    cursor.valid_bytes.saturating_sub(1)
                ),
            });
        }
        let mut reader = BufReader::new(file);
        let mut events = Vec::new();
        let first_line = usize::try_from(cursor.next_seq.0)
            .unwrap_or(usize::MAX)
            .saturating_add(2);
        let parsed = self.parse_event_lines(
            &mut reader,
            cursor.next_seq,
            first_line,
            cursor.require_checksum,
            &mut events,
        )?;
        Ok(LogSuffix {
            events,
            valid_bytes: cursor.valid_bytes.saturating_add(parsed.consumed),
            total_bytes: cursor.valid_bytes.saturating_add(parsed.total_read),
            trailing: parsed.trailing,
        })
    }

    /// Reads the log strictly: only an intact, gap-free valid prefix opens normally.
    ///
    /// A truncated or malformed trailing record returns [`StoreError::TruncatedLog`] until
    /// [`JsonlLog::repair_truncated_tail`] is called explicitly. Mid-log corruption and
    /// sequence gaps are always fatal.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`JsonlLog::scan`], plus [`StoreError::TruncatedLog`] when a
    /// repairable trailing artifact is present.
    pub fn read_valid_prefix(&self) -> Result<LogPrefix, StoreError> {
        let prefix = self.scan()?;
        if let Some(trailing) = &prefix.trailing {
            return Err(StoreError::TruncatedLog {
                path: self.path.clone(),
                valid_events: prefix.events.len(),
                valid_bytes: prefix.valid_bytes,
                total_bytes: prefix.total_bytes,
                reason: trailing.describe(),
            });
        }
        Ok(prefix)
    }

    /// Explicitly repairs a truncated or malformed trailing record while preserving its bytes.
    ///
    /// The exact damaged tail bytes after the intact valid prefix are preserved byte-for-byte in
    /// the deterministic sibling crash artifact [`JsonlLog::truncated_artifact_path`]
    /// (`<events>.truncated`). If the artifact is missing it is created durably with the
    /// no-clobber atomic write helper; if it already exists and contains exactly the same damaged
    /// tail bytes (for example after an earlier repair was interrupted between preserving the
    /// artifact and truncating the log) it is treated as the already-preserved artifact and repair
    /// resumes. Only after that artifact is safely on disk is `events.jsonl` truncated to
    /// `valid_bytes` and fsynced together with its directory. The intact valid prefix bytes are
    /// never altered, and no damaged tail bytes are deleted before they are preserved.
    ///
    /// Repair is idempotent: an already-intact log returns `repaired: false` without touching the
    /// log or any existing artifact. If the artifact exists with different bytes, repair returns
    /// [`StoreError::AlreadyExists`] and neither the log nor the existing artifact is modified, so
    /// preserved bytes are never clobbered. Mid-log corruption, sequence gaps, invalid headers,
    /// and unsupported formats are returned as errors without modifying any file or creating an
    /// artifact.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`JsonlLog::scan`], [`StoreError::AlreadyExists`] when the
    /// crash artifact already exists with different bytes, or [`StoreError::Io`] when writing the
    /// artifact, truncating, or syncing fails.
    pub fn repair_truncated_tail(&self) -> Result<RepairReport, StoreError> {
        let prefix = self.scan_active()?;
        let valid_events = prefix.events.len();
        if prefix.trailing.is_none() {
            return Ok(RepairReport {
                repaired: false,
                removed_bytes: 0,
                valid_bytes: prefix.valid_bytes,
                valid_events,
                preserved_artifact: None,
                preserved_bytes: 0,
            });
        }
        let preserved_bytes = prefix.total_bytes.saturating_sub(prefix.valid_bytes);
        let tail_len =
            usize::try_from(preserved_bytes).map_err(|error| StoreError::CorruptLog {
                path: self.path.clone(),
                line: 0,
                reason: format!("damaged tail length does not fit in usize: {error}"),
            })?;
        let mut tail = vec![0u8; tail_len];
        let mut file = fs::File::open(&self.path).map_err(|source| io_error(&self.path, source))?;
        file.seek(SeekFrom::Start(prefix.valid_bytes))
            .map_err(|source| io_error(&self.path, source))?;
        if let Err(source) = file.read_exact(&mut tail) {
            return Err(if source.kind() == std::io::ErrorKind::UnexpectedEof {
                StoreError::InvalidCursor {
                    path: self.path.clone(),
                    reason: "the log shrank while it was being repaired".to_owned(),
                }
            } else {
                io_error(&self.path, source)
            });
        }
        let artifact_path = self.truncated_artifact_path();
        self.ensure_preserved_artifact(&artifact_path, &tail)?;
        let file = OpenOptions::new()
            .write(true)
            .open(&self.path)
            .map_err(|source| io_error(&self.path, source))?;
        file.set_len(prefix.valid_bytes)
            .map_err(|source| io_error(&self.path, source))?;
        file.sync_all()
            .map_err(|source| io_error(&self.path, source))?;
        crate::fs::fsync_dir(self.parent_dir())?;
        Ok(RepairReport {
            repaired: true,
            removed_bytes: preserved_bytes,
            valid_bytes: prefix.valid_bytes,
            valid_events,
            preserved_artifact: Some(artifact_path),
            preserved_bytes,
        })
    }

    /// Appends one atomic batch of envelopes with a single write and a durability sync.
    ///
    /// The active segment must currently be an intact valid prefix (a truncated log is refused
    /// until it is repaired), and the batch envelopes must carry the exact next gap-free sequence
    /// numbers. Sealed segments are not read or rewritten by an append.
    /// Every line is serialized before anything is written, so a validation or serialization
    /// failure leaves the file unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::TruncatedLog`] or another scan error when the current log is not
    /// intact, [`StoreError::BatchSequenceMismatch`] when the batch is not gap-free,
    /// [`StoreError::Serialize`] when an envelope cannot be serialized, or [`StoreError::Io`]
    /// when the append or sync fails.
    pub fn append_batch(&self, envelopes: &[EventEnvelope]) -> Result<Vec<Seq>, StoreError> {
        if envelopes.is_empty() {
            return Ok(Vec::new());
        }
        let prefix = self.read_active_prefix()?;
        let mut expected = prefix.next_seq();
        let mut buffer = Vec::new();
        let mut seqs = Vec::with_capacity(envelopes.len());
        for (index, envelope) in envelopes.iter().enumerate() {
            if envelope.seq != expected {
                return Err(StoreError::BatchSequenceMismatch {
                    expected,
                    found: envelope.seq,
                    index,
                });
            }
            let line = serialize_record(&LogRecord::Event(envelope.clone()))?;
            buffer.extend_from_slice(&line);
            seqs.push(envelope.seq);
            expected = Seq(expected.0.saturating_add(1));
        }
        self.append_lines(&buffer)?;
        Ok(seqs)
    }

    fn append_lines(&self, buffer: &[u8]) -> Result<(), StoreError> {
        let mut file = OpenOptions::new()
            .append(true)
            .open(&self.path)
            .map_err(|source| io_error(&self.path, source))?;
        file.write_all(buffer)
            .map_err(|source| io_error(&self.path, source))?;
        file.sync_data()
            .map_err(|source| io_error(&self.path, source))?;
        Ok(())
    }

    /// Ensures the crash artifact holds exactly `tail`, resuming a previously interrupted repair.
    ///
    /// - Missing artifact: created durably with the no-clobber atomic write helper.
    /// - Existing artifact with exactly `tail`: accepted as already preserved.
    /// - Existing artifact with different bytes: [`StoreError::AlreadyExists`], nothing modified.
    fn ensure_preserved_artifact(
        &self,
        artifact_path: &Path,
        tail: &[u8],
    ) -> Result<(), StoreError> {
        for attempt in 0..2 {
            match fs::read(artifact_path) {
                Ok(existing) if existing == tail => return Ok(()),
                Ok(_) => {
                    return Err(StoreError::AlreadyExists {
                        path: artifact_path.to_path_buf(),
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    match crate::fs::write_atomic_new(self.parent_dir(), artifact_path, tail) {
                        Ok(()) => return Ok(()),
                        Err(StoreError::AlreadyExists { .. }) if attempt == 0 => {}
                        Err(error) => return Err(error),
                    }
                }
                Err(error) => return Err(io_error(artifact_path, error)),
            }
        }
        Err(StoreError::AlreadyExists {
            path: artifact_path.to_path_buf(),
        })
    }

    fn parent_dir(&self) -> &Path {
        self.path.parent().unwrap_or_else(|| Path::new("."))
    }
}

/// A cached-sequence append handle for an intact [`JsonlLog`].
///
/// [`JsonlLog::append_batch`] re-validates the whole on-disk prefix on every call. This handle
/// reads the strict prefix once and then validates each batch against the cached next sequence
/// number, avoiding a full-file scan per append. It still serializes the entire batch before
/// writing and syncs once, so validation or serialization failures leave the file unchanged.
///
/// If the underlying write or sync fails, the handle is poisoned because the file may now end
/// in a partial line; reopen a fresh handle with [`JsonlWriter::open`] after repairing.
#[derive(Debug)]
pub struct JsonlWriter {
    log: JsonlLog,
    next_seq: Seq,
    file_len: u64,
    poisoned: bool,
}

impl JsonlWriter {
    /// Opens a writer handle after validating that the active segment is an intact valid prefix.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`JsonlLog::read_valid_prefix`].
    pub fn open(log: JsonlLog) -> Result<Self, StoreError> {
        let prefix = log.read_active_prefix()?;
        Ok(Self {
            next_seq: prefix.next_seq(),
            file_len: prefix.valid_bytes,
            log,
            poisoned: false,
        })
    }

    /// Returns the underlying log handle.
    #[must_use]
    pub fn log(&self) -> &JsonlLog {
        &self.log
    }

    /// Returns the next gap-free sequence number that will be appended.
    #[must_use]
    pub fn next_seq(&self) -> Seq {
        self.next_seq
    }

    /// Returns the file length in bytes expected after this handle's last successful append.
    ///
    /// Callers that share a session log with external writers can compare this value with the
    /// on-disk length and reopen the handle when they differ.
    #[must_use]
    pub fn file_len(&self) -> u64 {
        self.file_len
    }

    /// Appends one atomic, gap-free batch using the cached next sequence number.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::BatchSequenceMismatch`] when the batch does not start at
    /// [`JsonlWriter::next_seq`] or has a gap, [`StoreError::Serialize`] when an envelope cannot
    /// be serialized, [`StoreError::Io`] when the append or sync fails (which also poisons this
    /// handle), or [`StoreError::Io`] again when called on a poisoned handle.
    pub fn append_batch(&mut self, envelopes: &[EventEnvelope]) -> Result<Vec<Seq>, StoreError> {
        if self.poisoned {
            return Err(StoreError::Io {
                path: self.log.path.clone(),
                source: std::io::Error::other(
                    "log writer handle is poisoned after a failed append; reopen it after repair",
                ),
            });
        }
        if envelopes.is_empty() {
            return Ok(Vec::new());
        }
        let mut expected = self.next_seq;
        let mut buffer = Vec::new();
        let mut seqs = Vec::with_capacity(envelopes.len());
        for (index, envelope) in envelopes.iter().enumerate() {
            if envelope.seq != expected {
                return Err(StoreError::BatchSequenceMismatch {
                    expected,
                    found: envelope.seq,
                    index,
                });
            }
            let line = serialize_record(&LogRecord::Event(envelope.clone()))?;
            buffer.extend_from_slice(&line);
            seqs.push(envelope.seq);
            expected = Seq(expected.0.saturating_add(1));
        }
        let written = u64::try_from(buffer.len()).map_err(|error| StoreError::Serialize {
            reason: format!("append batch does not fit in u64: {error}"),
        })?;
        if let Err(error) = self.log.append_lines(&buffer) {
            self.poisoned = true;
            return Err(error);
        }
        self.next_seq = expected;
        self.file_len = self.file_len.saturating_add(written);
        Ok(seqs)
    }
}

fn parse_header_line(line: &[u8], path: &Path) -> Result<SessionHeader, StoreError> {
    match serde_json::from_slice::<LogRecord>(line) {
        Ok(LogRecord::Header(header)) => {
            verify_header_checksum(&header, line, path)?;
            Ok(header)
        }
        Ok(LogRecord::Event(_)) => Err(StoreError::InvalidHeader {
            path: path.to_path_buf(),
            reason: "first line is an event, not a session header".to_owned(),
        }),
        Err(error) => Err(StoreError::InvalidHeader {
            path: path.to_path_buf(),
            reason: error.to_string(),
        }),
    }
}

fn verify_header_checksum(
    header: &SessionHeader,
    line: &[u8],
    path: &Path,
) -> Result<(), StoreError> {
    let Some(expected) = header.checksum() else {
        return Ok(());
    };
    let actual = if let Some(prefix) = checksummed_prefix(line) {
        Sha256Digest::from_bytes(&[prefix, b"}"].concat())
    } else {
        let unsigned = header.clone().with_checksum(None);
        let payload = serde_json::to_vec(&LogRecord::Header(unsigned)).map_err(|error| {
            StoreError::InvalidHeader {
                path: path.to_path_buf(),
                reason: format!("cannot serialize header for checksum verification: {error}"),
            }
        })?;
        Sha256Digest::from_bytes(&payload)
    };
    if actual != expected {
        return Err(StoreError::InvalidHeader {
            path: path.to_path_buf(),
            reason: format!("header checksum mismatch: expected {expected}, found {actual}"),
        });
    }
    Ok(())
}

pub(crate) fn parse_event_line(
    line: &[u8],
    require_checksum: bool,
) -> Result<EventEnvelope, String> {
    match serde_json::from_slice::<LogRecord>(line) {
        Ok(LogRecord::Event(envelope)) => {
            verify_event_checksum(&envelope, line, require_checksum)?;
            Ok(envelope.with_checksum(None))
        }
        Ok(LogRecord::Header(_)) => Err("unexpected session header record after line 1".to_owned()),
        Err(error) => Err(error.to_string()),
    }
}

fn checksummed_prefix(line: &[u8]) -> Option<&[u8]> {
    const MARKER: &[u8] = b",\"checksum\":\"";
    if !line.ends_with(b"}") {
        return None;
    }
    let body = &line[..line.len() - 1];
    if !body.ends_with(b"\"") || body.len() < MARKER.len() + 65 {
        return None;
    }
    let hex_start = body.len() - 65;
    if !body[hex_start..hex_start + 64]
        .iter()
        .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return None;
    }
    let before = &body[..hex_start];
    let prefix = before.strip_suffix(MARKER)?;
    Some(prefix)
}

fn verify_event_checksum(
    envelope: &EventEnvelope,
    line: &[u8],
    require_checksum: bool,
) -> Result<(), String> {
    let Some(expected) = envelope.checksum() else {
        return if require_checksum {
            Err("event record is missing its checksum".to_owned())
        } else {
            Ok(())
        };
    };
    let actual = if let Some(prefix) = checksummed_prefix(line) {
        Sha256Digest::from_bytes(&[prefix, b"}"].concat())
    } else {
        let unsigned = envelope.clone().with_checksum(None);
        let payload = serde_json::to_vec(&LogRecord::Event(unsigned)).map_err(|error| {
            format!("cannot serialize event for checksum verification: {error}")
        })?;
        Sha256Digest::from_bytes(&payload)
    };
    if actual != expected {
        return Err(format!(
            "event checksum mismatch: expected {expected}, found {actual}"
        ));
    }
    Ok(())
}

fn serialize_record(record: &LogRecord) -> Result<Vec<u8>, StoreError> {
    let unsigned = match record {
        LogRecord::Header(header) => LogRecord::Header(header.clone().with_checksum(None)),
        LogRecord::Event(envelope) => LogRecord::Event(envelope.clone().with_checksum(None)),
    };
    let payload = serde_json::to_vec(&unsigned).map_err(|error| StoreError::Serialize {
        reason: error.to_string(),
    })?;
    let checksum = Sha256Digest::from_bytes(&payload);
    let signed = match unsigned {
        LogRecord::Header(header) => LogRecord::Header(header.with_checksum(Some(checksum))),
        LogRecord::Event(envelope) => LogRecord::Event(envelope.with_checksum(Some(checksum))),
    };
    let mut bytes = serde_json::to_vec(&signed).map_err(|error| StoreError::Serialize {
        reason: error.to_string(),
    })?;
    bytes.push(b'\n');
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;
    use std::path::PathBuf;
    use std::time::Duration;

    use harutal_core::content::OriginIdentity;
    use harutal_core::content::ProgramValue;
    use harutal_core::events::{
        CompactionStatus, CompactionTrigger, ProgramOutcome, SessionEvent, ToolOutcome,
        ToolResultPayload, TurnEndReason,
    };
    use harutal_core::ids::{
        ApiProtocol, BaseUrl, BlockId, BlockRange, CallId, CompactionId, ModelId, ProviderId,
        SessionId, Sha256Digest, TurnId,
    };
    use harutal_core::tools::HostToolOutput;

    use super::*;
    use crate::fs::SessionDir;
    use crate::projection::ProjectionEngine;

    fn session_id() -> SessionId {
        "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11".parse().unwrap()
    }

    fn turn_id() -> TurnId {
        "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c12".parse().unwrap()
    }

    fn timestamp() -> jiff::Timestamp {
        "2026-01-02T03:04:05.006Z".parse().unwrap()
    }

    fn header() -> SessionHeader {
        SessionHeader::new(
            session_id(),
            timestamp(),
            PathBuf::from("/workspace"),
            "0.0.0",
        )
    }

    fn envelope(seq: u64, event: SessionEvent) -> EventEnvelope {
        EventEnvelope::new(Seq(seq), timestamp(), event)
    }

    fn turn_start(seq: u64) -> EventEnvelope {
        envelope(seq, SessionEvent::TurnStart { turn_id: turn_id() })
    }

    fn turn_end(seq: u64) -> EventEnvelope {
        envelope(
            seq,
            SessionEvent::TurnEnd {
                turn_id: turn_id(),
                reason: TurnEndReason::Complete,
            },
        )
    }

    fn new_log() -> (tempfile::TempDir, SessionDir, JsonlLog) {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path().join("session"));
        dir.ensure_layout().unwrap();
        let log = JsonlLog::for_session(&dir);
        log.create(&header()).unwrap();
        (temp, dir, log)
    }

    fn raw_log(dir: &SessionDir, bytes: &[u8]) -> JsonlLog {
        let log = JsonlLog::for_session(dir);
        fs::write(log.path(), bytes).unwrap();
        log
    }

    fn event_line(envelope: &EventEnvelope) -> String {
        let mut line = serde_json::to_string(&LogRecord::Event(envelope.clone())).unwrap();
        line.push('\n');
        line
    }

    fn header_line(header: &SessionHeader) -> String {
        let mut line = serde_json::to_string(&LogRecord::Header(header.clone())).unwrap();
        line.push('\n');
        line
    }

    #[test]
    fn create_writes_header_and_refuses_existing_log() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path().join("session"));
        dir.ensure_layout().unwrap();
        let log = JsonlLog::for_session(&dir);
        log.create(&header()).unwrap();
        let bytes = fs::read(log.path()).unwrap();
        assert!(bytes.ends_with(b"\n"));
        let first = bytes.split(|&b| b == b'\n').next().unwrap();
        let record: LogRecord = serde_json::from_slice(first).unwrap();
        assert!(matches!(record, LogRecord::Header(_)));
        assert_eq!(log.read_header().unwrap(), header());
        let error = log.create(&header()).unwrap_err();
        assert!(matches!(error, StoreError::AlreadyExists { .. }));
    }

    #[test]
    fn append_batch_is_gap_free_and_round_trips() {
        let (_temp, _dir, log) = new_log();
        assert!(log.append_batch(&[]).unwrap().is_empty());
        let seqs = log.append_batch(&[turn_start(0), turn_end(1)]).unwrap();
        assert_eq!(seqs, vec![Seq(0), Seq(1)]);
        let prefix = log.read_valid_prefix().unwrap();
        assert!(prefix.is_intact());
        assert_eq!(prefix.events.len(), 2);
        assert_eq!(prefix.next_seq(), Seq(2));
        assert_eq!(prefix.last_seq(), Some(Seq(1)));
        assert_eq!(prefix.events[0], turn_start(0));
        assert_eq!(prefix.events[1], turn_end(1));
        assert_eq!(prefix.valid_bytes, prefix.total_bytes);
        let lines = fs::read_to_string(log.path()).unwrap();
        assert_eq!(lines.lines().count(), 3);
    }

    #[test]
    fn append_batch_rejects_non_contiguous_batch_without_writing() {
        let (_temp, _dir, log) = new_log();
        let before = fs::read(log.path()).unwrap();
        let error = log.append_batch(&[turn_start(0), turn_end(2)]).unwrap_err();
        assert!(matches!(
            error,
            StoreError::BatchSequenceMismatch {
                expected: Seq(1),
                found: Seq(2),
                index: 1
            }
        ));
        assert_eq!(fs::read(log.path()).unwrap(), before);
        let error = log.append_batch(&[turn_start(1)]).unwrap_err();
        assert!(matches!(
            error,
            StoreError::BatchSequenceMismatch {
                expected: Seq(0),
                found: Seq(1),
                index: 0
            }
        ));
        assert_eq!(fs::read(log.path()).unwrap(), before);
    }

    #[test]
    fn append_batch_serialization_failure_is_atomic() {
        let (_temp, _dir, log) = new_log();
        let before = fs::read(log.path()).unwrap();
        let call_id = CallId::try_new("call_1".to_owned()).unwrap();
        let bad = envelope(
            1,
            SessionEvent::ProgramEnd {
                call_id,
                outcome: ProgramOutcome::Ok {
                    value: Some(ProgramValue::Float(f64::NAN)),
                },
                duration: Duration::ZERO,
            },
        );
        let error = log.append_batch(&[turn_start(0), bad]).unwrap_err();
        assert!(matches!(error, StoreError::Serialize { .. }));
        assert_eq!(fs::read(log.path()).unwrap(), before);
        log.read_valid_prefix().unwrap();
    }

    #[test]
    fn sequence_gap_in_log_is_fatal_and_not_repairable() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path());
        dir.ensure_layout().unwrap();
        let mut bytes = header_line(&header());
        bytes.push_str(&event_line(&turn_start(0)));
        bytes.push_str(&event_line(&turn_end(2)));
        let log = raw_log(&dir, bytes.as_bytes());
        let error = log.read_valid_prefix().unwrap_err();
        assert!(matches!(
            error,
            StoreError::SequenceGap {
                expected: Seq(1),
                found: Seq(2),
                line: 3,
                ..
            }
        ));
        let repair = log.repair_truncated_tail().unwrap_err();
        assert!(matches!(repair, StoreError::SequenceGap { .. }));
        assert_eq!(fs::read(log.path()).unwrap(), bytes.as_bytes());
    }

    #[test]
    fn malformed_trailing_line_is_truncated_until_explicitly_repaired() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path());
        dir.ensure_layout().unwrap();
        let valid_prefix = format!("{}{}", header_line(&header()), event_line(&turn_start(0)));
        let tail = "{malformed trailing line\n";
        let mut bytes = valid_prefix.clone().into_bytes();
        bytes.extend_from_slice(tail.as_bytes());
        let log = raw_log(&dir, &bytes);

        let error = log.read_valid_prefix().unwrap_err();
        assert!(error.is_repairable());
        assert!(matches!(
            error,
            StoreError::TruncatedLog {
                valid_events: 1,
                valid_bytes,
                total_bytes,
                ..
            } if valid_bytes == valid_prefix.len() as u64
                && total_bytes == bytes.len() as u64
        ));
        let scan = log.scan().unwrap();
        assert!(!scan.is_intact());
        assert_eq!(scan.events.len(), 1);
        assert_eq!(scan.valid_bytes, valid_prefix.len() as u64);
        assert!(matches!(
            scan.trailing,
            Some(TrailingCorruption::MalformedLine { line: 3, .. })
        ));
        assert_eq!(fs::read(log.path()).unwrap(), bytes);
        assert!(matches!(
            log.append_batch(&[turn_end(1)]).unwrap_err(),
            StoreError::TruncatedLog { .. }
        ));

        let artifact = log.truncated_artifact_path();
        assert_eq!(
            artifact,
            log.path().with_file_name("events.jsonl.truncated")
        );
        assert!(!artifact.exists());

        let report = log.repair_truncated_tail().unwrap();
        assert!(report.repaired);
        assert_eq!(report.removed_bytes, tail.len() as u64);
        assert_eq!(report.preserved_bytes, tail.len() as u64);
        assert_eq!(report.valid_bytes, valid_prefix.len() as u64);
        assert_eq!(report.valid_events, 1);
        assert_eq!(
            report.preserved_artifact.as_deref(),
            Some(artifact.as_path())
        );
        assert_eq!(fs::read(&artifact).unwrap(), tail.as_bytes());
        assert_eq!(fs::read(log.path()).unwrap(), valid_prefix.as_bytes());
        let prefix = log.read_valid_prefix().unwrap();
        assert!(prefix.is_intact());
        assert_eq!(prefix.events.len(), 1);
        assert_eq!(prefix.events[0], turn_start(0));

        let second = log.repair_truncated_tail().unwrap();
        assert!(!second.repaired);
        assert_eq!(second.removed_bytes, 0);
        assert_eq!(second.preserved_bytes, 0);
        assert_eq!(second.preserved_artifact, None);
        assert_eq!(fs::read(&artifact).unwrap(), tail.as_bytes());
        assert_eq!(fs::read(log.path()).unwrap(), valid_prefix.as_bytes());
        assert_eq!(log.append_batch(&[turn_end(1)]).unwrap(), vec![Seq(1)]);
    }

    #[test]
    fn unterminated_trailing_fragment_is_truncated_until_repaired() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path());
        dir.ensure_layout().unwrap();
        let valid_prefix = format!("{}{}", header_line(&header()), event_line(&turn_start(0)));
        let tail = "{\"kind\":\"event\",\"seq\":1";
        let mut bytes = valid_prefix.clone().into_bytes();
        bytes.extend_from_slice(tail.as_bytes());
        let log = raw_log(&dir, &bytes);
        let error = log.read_valid_prefix().unwrap_err();
        assert!(matches!(
            error,
            StoreError::TruncatedLog {
                valid_events: 1,
                ..
            }
        ));
        let scan = log.scan().unwrap();
        assert_eq!(
            scan.trailing,
            Some(TrailingCorruption::UnterminatedFragment {
                bytes: tail.len() as u64
            })
        );
        let report = log.repair_truncated_tail().unwrap();
        assert!(report.repaired);
        let artifact = log.truncated_artifact_path();
        assert_eq!(
            report.preserved_artifact.as_deref(),
            Some(artifact.as_path())
        );
        assert_eq!(report.preserved_bytes, tail.len() as u64);
        assert_eq!(fs::read(&artifact).unwrap(), tail.as_bytes());
        assert_eq!(fs::read(log.path()).unwrap(), valid_prefix.as_bytes());
        assert_eq!(log.read_valid_prefix().unwrap().events.len(), 1);
    }

    #[test]
    fn truncated_artifact_path_is_deterministic_sibling() {
        let log = JsonlLog::new("/data/sessions/s/events.jsonl");
        assert_eq!(
            log.truncated_artifact_path(),
            PathBuf::from("/data/sessions/s/events.jsonl.truncated")
        );
    }

    #[test]
    fn repair_preserves_exact_non_utf8_tail_bytes_byte_for_byte() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path());
        dir.ensure_layout().unwrap();
        let valid_prefix = format!("{}{}", header_line(&header()), event_line(&turn_start(0)));
        let tail: &[u8] = b"\xff\xfe{\x80\x00partial";
        let mut bytes = valid_prefix.clone().into_bytes();
        bytes.extend_from_slice(tail);
        let log = raw_log(&dir, &bytes);
        assert!(matches!(
            log.read_valid_prefix().unwrap_err(),
            StoreError::TruncatedLog { .. }
        ));
        let report = log.repair_truncated_tail().unwrap();
        assert!(report.repaired);
        let artifact = log.truncated_artifact_path();
        assert_eq!(report.preserved_bytes, tail.len() as u64);
        assert_eq!(fs::read(&artifact).unwrap(), tail);
        assert_eq!(fs::read(log.path()).unwrap(), valid_prefix.as_bytes());
        assert_eq!(log.read_valid_prefix().unwrap().events.len(), 1);
    }

    #[test]
    fn repair_refuses_to_clobber_existing_crash_artifact() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path());
        dir.ensure_layout().unwrap();
        let valid_prefix = format!("{}{}", header_line(&header()), event_line(&turn_start(0)));
        let tail = "{damaged tail\n";
        let mut bytes = valid_prefix.clone().into_bytes();
        bytes.extend_from_slice(tail.as_bytes());
        let log = raw_log(&dir, &bytes);
        let artifact = log.truncated_artifact_path();
        let existing: &[u8] = b"\xff\x00older crash artifact bytes";
        fs::write(&artifact, existing).unwrap();

        let error = log.repair_truncated_tail().unwrap_err();
        match error {
            StoreError::AlreadyExists { path } => assert_eq!(path, artifact),
            other => panic!("expected AlreadyExists, got {other:?}"),
        }
        assert_eq!(fs::read(&artifact).unwrap().as_slice(), existing);
        assert_eq!(fs::read(log.path()).unwrap(), bytes);
        assert!(matches!(
            log.read_valid_prefix().unwrap_err(),
            StoreError::TruncatedLog { .. }
        ));

        fs::remove_file(&artifact).unwrap();
        let report = log.repair_truncated_tail().unwrap();
        assert!(report.repaired);
        assert_eq!(fs::read(&artifact).unwrap(), tail.as_bytes());
        assert_eq!(fs::read(log.path()).unwrap(), valid_prefix.as_bytes());
    }

    #[test]
    fn repair_resumes_when_exact_crash_artifact_already_exists() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path());
        dir.ensure_layout().unwrap();
        let valid_prefix = format!("{}{}", header_line(&header()), event_line(&turn_start(0)));
        let tail: &[u8] = b"\xff\xfe{damaged\n";
        let mut bytes = valid_prefix.clone().into_bytes();
        bytes.extend_from_slice(tail);
        let log = raw_log(&dir, &bytes);
        let artifact = log.truncated_artifact_path();
        // Simulate an earlier repair that durably preserved the exact tail, then crashed before
        // truncating events.jsonl.
        fs::write(&artifact, tail).unwrap();

        let report = log.repair_truncated_tail().unwrap();
        assert!(report.repaired);
        assert_eq!(
            report.preserved_artifact.as_deref(),
            Some(artifact.as_path())
        );
        assert_eq!(report.preserved_bytes, tail.len() as u64);
        assert_eq!(report.removed_bytes, tail.len() as u64);
        assert_eq!(report.valid_bytes, valid_prefix.len() as u64);
        assert_eq!(report.valid_events, 1);
        assert_eq!(fs::read(&artifact).unwrap().as_slice(), tail);
        assert_eq!(fs::read(log.path()).unwrap(), valid_prefix.as_bytes());
        assert_eq!(log.read_valid_prefix().unwrap().events[0], turn_start(0));
    }

    #[test]
    fn existing_artifact_on_intact_log_is_a_noop() {
        let (_temp, _dir, log) = new_log();
        log.append_batch(&[turn_start(0)]).unwrap();
        let log_bytes = fs::read(log.path()).unwrap();
        let artifact = log.truncated_artifact_path();
        fs::write(&artifact, b"existing artifact bytes").unwrap();

        let report = log.repair_truncated_tail().unwrap();
        assert!(!report.repaired);
        assert_eq!(report.removed_bytes, 0);
        assert_eq!(report.preserved_bytes, 0);
        assert_eq!(report.preserved_artifact, None);
        assert_eq!(fs::read(log.path()).unwrap(), log_bytes);
        assert_eq!(fs::read(&artifact).unwrap(), b"existing artifact bytes");
    }

    #[test]
    fn mid_log_corruption_is_fatal_and_never_repaired() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path());
        dir.ensure_layout().unwrap();
        let mut bytes = header_line(&header());
        bytes.push_str(&event_line(&turn_start(0)));
        bytes.push_str("{not json}\n");
        bytes.push_str(&event_line(&turn_end(2)));
        let log = raw_log(&dir, bytes.as_bytes());
        let error = log.read_valid_prefix().unwrap_err();
        assert!(matches!(error, StoreError::CorruptLog { line: 3, .. }));
        assert!(!error.is_repairable());
        assert!(matches!(
            log.scan().unwrap_err(),
            StoreError::CorruptLog { line: 3, .. }
        ));
        assert!(matches!(
            log.repair_truncated_tail().unwrap_err(),
            StoreError::CorruptLog { line: 3, .. }
        ));
        assert_eq!(fs::read(log.path()).unwrap(), bytes.as_bytes());
        assert!(!log.truncated_artifact_path().exists());
    }

    #[test]
    fn malformed_line_before_a_trailing_fragment_is_fatal() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path());
        dir.ensure_layout().unwrap();
        let mut bytes = header_line(&header());
        bytes.push_str(&event_line(&turn_start(0)));
        bytes.push_str("{bad line}\n");
        bytes.push_str("{partial");
        let log = raw_log(&dir, bytes.as_bytes());
        assert!(matches!(
            log.read_valid_prefix().unwrap_err(),
            StoreError::CorruptLog { line: 3, .. }
        ));
        assert!(matches!(
            log.repair_truncated_tail().unwrap_err(),
            StoreError::CorruptLog { line: 3, .. }
        ));
        assert_eq!(fs::read(log.path()).unwrap(), bytes.as_bytes());
        assert!(!log.truncated_artifact_path().exists());
    }

    #[test]
    fn duplicate_header_after_line_one_is_not_an_event() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path());
        dir.ensure_layout().unwrap();
        let bytes = format!("{}{}", header_line(&header()), header_line(&header()));
        let log = raw_log(&dir, bytes.as_bytes());
        assert!(matches!(
            log.read_valid_prefix().unwrap_err(),
            StoreError::TruncatedLog {
                valid_events: 0,
                ..
            }
        ));
    }

    #[test]
    fn format_one_context_stats_result_without_paging_fields_opens() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path());
        dir.ensure_layout().unwrap();
        let event = r#"{"kind":"event","seq":0,"ts":"2026-01-02T03:04:05.006Z","type":"tool/result","data":{"call_id":"0","duration_ms":14,"outcome":{"ok":{"host_tool":{"tool":"context.stats","result":{"last_input_tokens":null,"context_window":1000000,"output_limit_tokens":128000,"effective_input_tokens":869952,"reminder_ratio":0.4,"hard_push_ratio":0.5,"enforce_ratio":0.6,"complete_ratio":0.8,"images":{"count":0,"bytes":0},"compactable":{"from":null,"to":null,"count":0,"chars":0,"tool_results":0},"summaries":{"count":0,"chars":0},"range":{"from":"block 0","to":"block 1","chars":123,"tool_results":2,"blocks":[{"id":"block 0","chars":100,"tool_results":1,"tools":{},"preview":"fs.read"}],"summaries":[]}}}}}}}"#;
        let bytes = format!("{}{event}\n", header_line(&header()));
        let log = raw_log(&dir, bytes.as_bytes());
        let prefix = log.read_valid_prefix().unwrap();
        assert_eq!(prefix.events.len(), 1);
        let SessionEvent::ToolResult {
            outcome:
                ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::ContextStats(stats))),
            ..
        } = &prefix.events[0].event
        else {
            panic!("expected a context.stats host tool result");
        };
        let range = stats.range.as_ref().unwrap();
        assert_eq!(range.blocks_total, 1);
        assert_eq!(range.blocks_offset, 0);
        assert!(!range.truncated);
    }

    #[test]
    fn newer_format_opens_read_only_but_prefix_read_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path());
        dir.ensure_layout().unwrap();
        let newer = SessionHeader::with_format(
            NonZeroU32::new(3).unwrap(),
            session_id(),
            timestamp(),
            PathBuf::from("/workspace"),
            "0.0.0",
        );
        let log = JsonlLog::for_session(&dir);
        log.create(&newer).unwrap();
        assert_eq!(log.read_header().unwrap().format.get(), 3);
        assert!(matches!(
            log.read_valid_prefix().unwrap_err(),
            StoreError::UnsupportedFormat { found, supported, .. }
                if found.get() == 3 && supported.get() == 2
        ));
        assert!(matches!(
            log.repair_truncated_tail().unwrap_err(),
            StoreError::UnsupportedFormat { .. }
        ));
    }

    #[test]
    fn missing_or_invalid_header_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path());
        dir.ensure_layout().unwrap();
        let log = JsonlLog::for_session(&dir);
        assert!(matches!(
            log.read_valid_prefix().unwrap_err(),
            StoreError::Io { .. }
        ));
        fs::write(log.path(), b"").unwrap();
        assert!(matches!(
            log.read_valid_prefix().unwrap_err(),
            StoreError::EmptyLog { .. }
        ));
        fs::write(log.path(), b"{not a header}").unwrap();
        assert!(matches!(
            log.read_valid_prefix().unwrap_err(),
            StoreError::InvalidHeader { .. }
        ));
        fs::write(log.path(), event_line(&turn_start(0))).unwrap();
        assert!(matches!(
            log.read_valid_prefix().unwrap_err(),
            StoreError::InvalidHeader { .. }
        ));
        fs::write(log.path(), b"{\"kind\":\"header\"}").unwrap();
        assert!(matches!(
            log.read_valid_prefix().unwrap_err(),
            StoreError::InvalidHeader { .. }
        ));
    }

    #[test]
    fn scan_of_intact_log_has_no_trailing_corruption() {
        let (_temp, _dir, log) = new_log();
        log.append_batch(&[turn_start(0)]).unwrap();
        let prefix = log.scan().unwrap();
        assert!(prefix.is_intact());
        assert!(prefix.trailing.is_none());
        assert_eq!(prefix.valid_bytes, prefix.total_bytes);
        assert_eq!(prefix.header, header());
    }

    #[test]
    fn image_metadata_is_written_without_raw_bytes_or_base64() {
        let (_temp, _dir, log) = new_log();
        let image_bytes = b"\x89PNG\r\n\x1a\nSENTINEL-RAW-IMAGE-BYTES";
        let digest = Sha256Digest::from_bytes(image_bytes);
        let image = harutal_core::content::ImageRef {
            sha256: digest,
            media_type: harutal_core::content::ImageMediaType::Png,
            bytes: std::num::NonZeroU64::new(image_bytes.len() as u64).unwrap(),
            width: std::num::NonZeroU32::new(16).unwrap(),
            height: std::num::NonZeroU32::new(16).unwrap(),
            name: Some("shot.png".to_owned()),
        };
        let message = envelope(
            0,
            SessionEvent::UserMessage {
                turn_id: turn_id(),
                content: vec![harutal_core::content::UserContentPart::Image(image)],
            },
        );
        log.append_batch(&[message]).unwrap();
        let written = fs::read(log.path()).unwrap();
        let text = String::from_utf8(written.clone()).unwrap();
        assert!(text.contains(&digest.to_hex()));
        assert!(text.contains("\"image\""));
        assert!(!text.contains("SENTINEL-RAW-IMAGE-BYTES"));
        assert!(!text.contains("iVBORw0KGgo"));
        assert!(!text.contains("data:image"));
        assert!(!text.contains("base64"));
        assert!(
            !written
                .windows(8)
                .any(|window| window == b"\x89PNG\r\n\x1a\n")
        );
    }

    #[test]
    fn writer_handle_tracks_next_seq_and_validates_batches() {
        let (_temp, _dir, log) = new_log();
        let mut writer = JsonlWriter::open(log.clone()).unwrap();
        assert_eq!(writer.next_seq(), Seq(0));
        assert_eq!(
            writer.file_len(),
            fs::metadata(log.path()).unwrap().len(),
            "open tracks the on-disk prefix length"
        );
        assert_eq!(writer.log().path(), log.path());
        assert_eq!(writer.append_batch(&[turn_start(0)]).unwrap(), vec![Seq(0)]);
        assert_eq!(writer.next_seq(), Seq(1));
        assert_eq!(writer.file_len(), fs::metadata(log.path()).unwrap().len());
        assert_eq!(writer.append_batch(&[turn_end(1)]).unwrap(), vec![Seq(1)]);
        assert_eq!(writer.next_seq(), Seq(2));
        assert_eq!(writer.file_len(), fs::metadata(log.path()).unwrap().len());
        let error = writer.append_batch(&[turn_start(3)]).unwrap_err();
        assert!(matches!(
            error,
            StoreError::BatchSequenceMismatch {
                expected: Seq(2),
                found: Seq(3),
                index: 0
            }
        ));
        assert_eq!(writer.next_seq(), Seq(2));
        assert!(writer.append_batch(&[]).unwrap().is_empty());
        assert_eq!(writer.file_len(), fs::metadata(log.path()).unwrap().len());
        let prefix = log.read_valid_prefix().unwrap();
        assert_eq!(prefix.events.len(), 2);
        assert_eq!(prefix.next_seq(), Seq(2));
    }

    #[test]
    fn suffix_read_returns_only_the_appended_events() {
        let (_temp, _dir, log) = new_log();
        log.append_batch(&[turn_start(0), turn_end(1)]).unwrap();
        let prefix = log.read_valid_prefix().unwrap();
        let mut cursor = LogCursor::after_prefix(&prefix);
        assert_eq!(cursor.next_seq(), Seq(2));
        assert_eq!(cursor.valid_bytes(), prefix.valid_bytes);

        log.append_batch(&[turn_start(2), turn_end(3), turn_start(4)])
            .unwrap();
        let suffix = log.read_suffix(cursor).unwrap();
        assert!(suffix.trailing.is_none());
        assert!(suffix.is_intact());
        assert_eq!(
            suffix.events,
            vec![turn_start(2), turn_end(3), turn_start(4)]
        );
        assert_eq!(suffix.valid_bytes, suffix.total_bytes);
        cursor.advance(&suffix);
        assert_eq!(cursor.next_seq(), Seq(5));
        assert_eq!(cursor.valid_bytes(), suffix.total_bytes);

        let unchanged = log.read_suffix(cursor).unwrap();
        assert!(unchanged.is_empty());
        assert_eq!(unchanged.valid_bytes, cursor.valid_bytes());
        assert_eq!(
            log.read_valid_prefix().unwrap().events.len(),
            5,
            "the full read still sees every event"
        );
    }

    #[test]
    fn suffix_read_reports_a_malformed_trailing_line_with_its_line_number() {
        let (_temp, _dir, log) = new_log();
        log.append_batch(&[turn_start(0)]).unwrap();
        let cursor = LogCursor::after_prefix(&log.read_valid_prefix().unwrap());
        let valid_bytes = fs::metadata(log.path()).unwrap().len();
        let mut file = OpenOptions::new().append(true).open(log.path()).unwrap();
        file.write_all(b"{not-json\n").unwrap();
        drop(file);

        let suffix = log.read_suffix(cursor).unwrap();
        assert!(suffix.events.is_empty());
        assert_eq!(suffix.valid_bytes, valid_bytes);
        assert_eq!(suffix.total_bytes, valid_bytes + 10);
        assert_eq!(
            suffix.trailing,
            Some(TrailingCorruption::MalformedLine {
                line: 3,
                bytes: 10,
                reason: suffix_trailing_reason(&suffix),
            })
        );
        assert!(!suffix.is_intact());
    }

    fn suffix_trailing_reason(suffix: &LogSuffix) -> String {
        match suffix.trailing.as_ref() {
            Some(TrailingCorruption::MalformedLine { reason, .. }) => reason.clone(),
            other => panic!("expected a malformed trailing line, got {other:?}"),
        }
    }

    #[test]
    fn suffix_read_rejects_a_cursor_that_no_longer_describes_the_file() {
        let (_temp, _dir, log) = new_log();
        log.append_batch(&[turn_start(0), turn_end(1)]).unwrap();
        let prefix = log.read_valid_prefix().unwrap();
        let cursor = LogCursor::after_prefix(&prefix);

        let mid_line = LogCursor::after_prefix(&LogPrefix {
            valid_bytes: prefix.valid_bytes - 3,
            ..prefix.clone()
        });
        assert!(matches!(
            log.read_suffix(mid_line).unwrap_err(),
            StoreError::InvalidCursor { .. }
        ));
        let before_header = LogCursor::after_prefix(&LogPrefix {
            valid_bytes: 0,
            ..prefix.clone()
        });
        assert!(matches!(
            log.read_suffix(before_header).unwrap_err(),
            StoreError::InvalidCursor { .. }
        ));
        let past_end = LogCursor::after_prefix(&LogPrefix {
            valid_bytes: prefix.total_bytes + 1,
            ..prefix
        });
        assert!(matches!(
            log.read_suffix(past_end).unwrap_err(),
            StoreError::InvalidCursor { .. }
        ));

        log.append_batch(&[turn_start(2)]).unwrap();
        assert_eq!(
            log.read_suffix(cursor).unwrap().events,
            vec![turn_start(2)],
            "the cursor still works after another append"
        );
    }

    #[test]
    fn suffix_read_rejects_a_sequence_gap() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path());
        dir.ensure_layout().unwrap();
        let mut bytes = header_line(&header());
        bytes.push_str(&event_line(&turn_start(0)));
        let log = raw_log(&dir, bytes.as_bytes());
        let cursor = LogCursor::after_prefix(&log.scan().unwrap());
        let mut file = OpenOptions::new().append(true).open(log.path()).unwrap();
        file.write_all(event_line(&turn_end(2)).as_bytes()).unwrap();
        drop(file);
        assert!(matches!(
            log.read_suffix(cursor).unwrap_err(),
            StoreError::SequenceGap {
                expected,
                found,
                line: 3,
                ..
            } if expected == Seq(1) && found == Seq(2)
        ));
    }

    #[test]
    fn header_read_takes_only_the_first_line() {
        let (_temp, _dir, log) = new_log();
        log.append_batch(&[turn_start(0)]).unwrap();
        let header = log.read_header().unwrap();
        assert_eq!(header.session_id, session_id());
        let mut bytes = fs::read(log.path()).unwrap();
        bytes.extend_from_slice(b"{not-json\n");
        fs::write(log.path(), bytes).unwrap();
        assert_eq!(
            log.read_header().unwrap().session_id,
            session_id(),
            "a damaged tail does not affect the header read"
        );
    }

    #[test]
    fn writer_open_refuses_truncated_log_and_failed_append_poisons_handle() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path());
        dir.ensure_layout().unwrap();
        let valid_prefix = format!("{}{}", header_line(&header()), event_line(&turn_start(0)));
        let mut bytes = valid_prefix.into_bytes();
        bytes.extend_from_slice(b"{partial");
        let log = raw_log(&dir, &bytes);
        assert!(matches!(
            JsonlWriter::open(log.clone()).unwrap_err(),
            StoreError::TruncatedLog { .. }
        ));
        let report = log.repair_truncated_tail().unwrap();
        assert!(report.repaired);
        let mut writer = JsonlWriter::open(log.clone()).unwrap();
        assert_eq!(writer.next_seq(), Seq(1));
        fs::remove_file(log.path()).unwrap();
        assert!(matches!(
            writer.append_batch(&[turn_end(1)]).unwrap_err(),
            StoreError::Io { .. }
        ));
        assert!(matches!(
            writer.append_batch(&[turn_end(1)]).unwrap_err(),
            StoreError::Io { .. }
        ));
        log.create(&header()).unwrap();
        assert!(matches!(
            writer.append_batch(&[turn_end(1)]).unwrap_err(),
            StoreError::Io { .. }
        ));
    }

    fn tamper_last_event_line(log: &JsonlLog, edit: impl FnOnce(&mut serde_json::Value)) {
        let text = fs::read_to_string(log.path()).unwrap();
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        let last = lines.last_mut().unwrap();
        let mut value: serde_json::Value = serde_json::from_str(last).unwrap();
        edit(&mut value);
        *last = serde_json::to_string(&value).unwrap();
        fs::write(log.path(), format!("{}\n", lines.join("\n"))).unwrap();
    }

    #[test]
    fn new_records_carry_sha256_checksums() {
        let (_temp, _dir, log) = new_log();
        log.append_batch(&[turn_start(0), turn_end(1)]).unwrap();
        let text = fs::read_to_string(log.path()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        for line in lines {
            let value: serde_json::Value = serde_json::from_str(line).unwrap();
            let checksum = value["checksum"].as_str().unwrap();
            assert_eq!(checksum.len(), 64);
            assert!(
                checksum
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
            );
        }
        let prefix = log.read_valid_prefix().unwrap();
        assert!(prefix.header.checksum().is_some());
        assert!(prefix.events.iter().all(|event| event.checksum().is_none()));
    }

    #[test]
    fn checksum_mismatch_in_last_record_is_repairable_tail_corruption() {
        let (_temp, _dir, log) = new_log();
        log.append_batch(&[turn_start(0), turn_end(1)]).unwrap();
        tamper_last_event_line(&log, |value| {
            value["data"]["reason"] = serde_json::Value::String("error".to_owned());
        });
        let error = log.read_valid_prefix().unwrap_err();
        assert!(
            matches!(error, StoreError::TruncatedLog { .. }),
            "{error:?}"
        );
        let scan = log.scan().unwrap();
        assert_eq!(scan.events.len(), 1);
        assert!(scan.trailing.is_some());
        let artifact = log.truncated_artifact_path();
        let report = log.repair_truncated_tail().unwrap();
        assert!(report.repaired);
        assert_eq!(report.valid_events, 1);
        assert!(fs::read_to_string(artifact).unwrap().contains("checksum"));
        assert_eq!(log.read_valid_prefix().unwrap().events.len(), 1);
    }

    #[test]
    fn checksum_mismatch_before_last_record_is_fatal_corruption() {
        let (_temp, _dir, log) = new_log();
        log.append_batch(&[turn_end(0), turn_start(1)]).unwrap();
        let text = fs::read_to_string(log.path()).unwrap();
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        let mut first_event: serde_json::Value = serde_json::from_str(&lines[1]).unwrap();
        first_event["data"]["reason"] = serde_json::Value::String("error".to_owned());
        lines[1] = serde_json::to_string(&first_event).unwrap();
        fs::write(log.path(), format!("{}\n", lines.join("\n"))).unwrap();
        let error = log.read_valid_prefix().unwrap_err();
        assert!(matches!(error, StoreError::CorruptLog { .. }), "{error:?}");
        assert!(!log.truncated_artifact_path().exists());
        assert!(matches!(
            log.repair_truncated_tail().unwrap_err(),
            StoreError::CorruptLog { .. }
        ));
    }

    #[test]
    fn missing_event_checksum_is_rejected_for_checksummed_sessions() {
        let (_temp, _dir, log) = new_log();
        log.append_batch(&[turn_start(0)]).unwrap();
        tamper_last_event_line(&log, |value| {
            value.as_object_mut().unwrap().remove("checksum");
        });
        let error = log.read_valid_prefix().unwrap_err();
        assert!(
            matches!(error, StoreError::TruncatedLog { .. }),
            "{error:?}"
        );
    }

    #[test]
    fn tampered_header_is_rejected() {
        let (_temp, _dir, log) = new_log();
        let text = fs::read_to_string(log.path()).unwrap();
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        let mut header: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        header["workspace"] = serde_json::Value::String("/tampered".to_owned());
        lines[0] = serde_json::to_string(&header).unwrap();
        fs::write(log.path(), format!("{}\n", lines.join("\n"))).unwrap();
        let error = log.read_header().unwrap_err();
        assert!(
            matches!(error, StoreError::InvalidHeader { .. }),
            "{error:?}"
        );
        assert!(matches!(
            log.read_valid_prefix().unwrap_err(),
            StoreError::InvalidHeader { .. }
        ));
    }

    #[test]
    fn legacy_log_without_checksums_stays_readable_and_new_appends_are_verified() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path().join("session"));
        dir.ensure_layout().unwrap();
        let raw = format!("{}{}", header_line(&header()), event_line(&turn_start(0)));
        let log = raw_log(&dir, raw.as_bytes());
        let prefix = log.read_valid_prefix().unwrap();
        assert_eq!(prefix.events.len(), 1);
        assert!(prefix.header.checksum().is_none());
        let cursor = LogCursor::after_prefix(&prefix);
        log.append_batch(&[turn_end(1)]).unwrap();
        let suffix = log.read_suffix(cursor).unwrap();
        assert_eq!(suffix.events.len(), 1);
        assert!(suffix.trailing.is_none());
        let text = fs::read_to_string(log.path()).unwrap();
        let last = text.lines().last().unwrap();
        assert!(serde_json::from_str::<serde_json::Value>(last).unwrap()["checksum"].is_string());
    }

    #[test]
    fn suffix_read_reports_a_tampered_checksummed_append() {
        let (_temp, _dir, log) = new_log();
        log.append_batch(&[turn_start(0)]).unwrap();
        let cursor = LogCursor::after_prefix(&log.read_valid_prefix().unwrap());
        log.append_batch(&[turn_end(1)]).unwrap();
        tamper_last_event_line(&log, |value| {
            value["data"]["reason"] = serde_json::Value::String("error".to_owned());
        });
        let suffix = log.read_suffix(cursor).unwrap();
        assert!(suffix.trailing.is_some());
        assert!(suffix.events.is_empty());
    }

    #[test]
    fn streaming_scan_handles_many_records() {
        let (_temp, _dir, log) = new_log();
        let events: Vec<EventEnvelope> = (0..2048).map(turn_start).collect();
        log.append_batch(&events).unwrap();
        let prefix = log.read_valid_prefix().unwrap();
        assert_eq!(prefix.events.len(), 2048);
        assert!(prefix.is_intact());
    }

    #[test]
    fn split_after_compaction_seals_segment_and_checkpoint_reconstructs_context() {
        let (_temp, _dir, log) = new_log();
        let compaction_id: CompactionId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c16".parse().unwrap();
        let system_text = "harness prompt";
        let instructions_text = "agents";
        let events = vec![
            envelope(
                0,
                SessionEvent::SystemMessage {
                    text: system_text.to_owned(),
                    sha256: Sha256Digest::from_bytes(system_text.as_bytes()),
                },
            ),
            envelope(
                1,
                SessionEvent::InstructionsSnapshot {
                    sha256: Sha256Digest::from_bytes(instructions_text.as_bytes()),
                    files: vec![PathBuf::from("/workspace/AGENTS.md")],
                    text: instructions_text.to_owned(),
                },
            ),
            turn_start(2),
            turn_end(3),
            envelope(
                4,
                SessionEvent::CompactionStart {
                    compaction_id,
                    trigger: CompactionTrigger::ManualComplete,
                },
            ),
            envelope(
                5,
                SessionEvent::CompactionSummary {
                    compaction_id,
                    block_range: BlockRange {
                        from: BlockId::new(0),
                        to: BlockId::new(0),
                    },
                    anchor_seq: Seq(2),
                    shadowed_seqs: vec![Seq(2), Seq(3)],
                    text: "summary".to_owned(),
                    chars: 7,
                    chars_freed: None,
                    model: None,
                },
            ),
            envelope(
                6,
                SessionEvent::CompactionEnd {
                    compaction_id,
                    status: CompactionStatus::Ok,
                },
            ),
        ];
        log.append_batch(&events).unwrap();
        let report = log
            .split_after_compaction(5, timestamp())
            .unwrap()
            .expect("compaction-end threshold should split");
        assert_eq!(report.first_seq, Seq(0));
        assert_eq!(report.last_seq, Seq(6));
        assert_eq!(report.event_count, 7);
        assert_eq!(report.checkpoint_seq, Seq(7));
        assert!(
            log.path()
                .parent()
                .unwrap()
                .join(&report.segment_path)
                .is_file()
        );

        let active = log.read_active_prefix().unwrap();
        assert_eq!(active.header.format, SessionHeader::SEGMENTED_FORMAT);
        assert_eq!(active.events.len(), 1);
        assert_eq!(active.events[0].seq, Seq(7));
        let checkpoint = match &active.events[0].event {
            SessionEvent::ContextCheckpoint { source_seq, events } => {
                assert_eq!(*source_seq, Seq(6));
                events
            }
            other => panic!("expected checkpoint event, got {other:?}"),
        };
        assert!(
            checkpoint
                .iter()
                .any(|event| matches!(event.event, SessionEvent::SystemMessage { .. }))
        );
        assert!(
            checkpoint
                .iter()
                .any(|event| matches!(event.event, SessionEvent::InstructionsSnapshot { .. }))
        );
        assert!(
            checkpoint
                .iter()
                .any(|event| matches!(event.event, SessionEvent::CompactionSummary { .. }))
        );

        let full = log.read_valid_prefix().unwrap();
        assert_eq!(full.events.len(), 8);
        assert_eq!(full.next_seq(), Seq(8));
        assert_eq!(full.last_seq(), Some(Seq(7)));
        let origin = OriginIdentity {
            provider: ProviderId::try_new("deepseek".to_owned()).unwrap(),
            base_url: BaseUrl::parse("https://api.deepseek.com/v1").unwrap(),
            model: ModelId::try_new("deepseek-v4".to_owned()).unwrap(),
            api: ApiProtocol::Responses,
            prompt_sha256: Sha256Digest::from_bytes(b"prompt"),
            sdk_sha256: Sha256Digest::from_bytes(b"sdk"),
        };
        let full_projection = ProjectionEngine::derive_model_history(&full.events, &origin, None);
        let active_projection =
            ProjectionEngine::derive_model_history(&active.events, &origin, None);
        assert_eq!(
            active_projection.system_prompt,
            full_projection.system_prompt
        );
        assert_eq!(
            active_projection.instructions_snapshot,
            full_projection.instructions_snapshot
        );
        assert_eq!(active_projection.items, full_projection.items);
        assert_eq!(active_projection.live_blocks, full_projection.live_blocks);
        assert_eq!(
            active_projection.live_summaries,
            full_projection.live_summaries
        );
        assert_eq!(
            active_projection.current_projected_chars,
            full_projection.current_projected_chars
        );

        log.append_batch(&[turn_start(8)]).unwrap();
        let full_after = log.read_valid_prefix().unwrap();
        assert_eq!(full_after.events.len(), 9);
        assert_eq!(full_after.last_seq(), Some(Seq(8)));
        let active_after = log.read_active_prefix().unwrap();
        assert_eq!(active_after.events.len(), 2);
        assert_eq!(active_after.events[1].seq, Seq(8));

        let second_compaction: CompactionId =
            "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c26".parse().unwrap();
        log.append_batch(&[
            turn_end(9),
            envelope(
                10,
                SessionEvent::CompactionStart {
                    compaction_id: second_compaction,
                    trigger: CompactionTrigger::ManualComplete,
                },
            ),
            envelope(
                11,
                SessionEvent::CompactionEnd {
                    compaction_id: second_compaction,
                    status: CompactionStatus::Ok,
                },
            ),
        ])
        .unwrap();
        let second = log
            .split_after_compaction(5, timestamp())
            .unwrap()
            .expect("second compaction-end threshold should split");
        assert_eq!(second.checkpoint_seq, Seq(12));
        let full_two = log.read_valid_prefix().unwrap();
        assert_eq!(full_two.events.len(), 13);
        assert_eq!(full_two.next_seq(), Seq(13));
        let active_two = log.read_active_prefix().unwrap();
        assert_eq!(active_two.events.len(), 1);
        assert_eq!(active_two.events[0].seq, Seq(12));
        let full_two_projection =
            ProjectionEngine::derive_model_history(&full_two.events, &origin, None);
        let active_two_projection =
            ProjectionEngine::derive_model_history(&active_two.events, &origin, None);
        assert_eq!(
            active_two_projection.system_prompt,
            full_two_projection.system_prompt
        );
        assert_eq!(active_two_projection.items, full_two_projection.items);

        let segment_path = log.path().parent().unwrap().join(&second.segment_path);
        let mut damaged = fs::read(&segment_path).unwrap();
        damaged.push(b'x');
        fs::write(&segment_path, damaged).unwrap();
        assert!(matches!(
            log.read_valid_prefix().unwrap_err(),
            StoreError::CorruptSegment { .. }
        ));
        let context = log.read_context_prefix().unwrap();
        assert!(context.sealed_history_error.is_some());
        assert_eq!(context.prefix.events.len(), 1);
        let context_projection =
            ProjectionEngine::derive_model_history(&context.prefix.events, &origin, None);
        assert_eq!(
            context_projection.system_prompt,
            full_two_projection.system_prompt
        );
        assert_eq!(context_projection.items, full_two_projection.items);
        let active_corrupt = log.read_active_prefix().unwrap();
        assert_eq!(active_corrupt.events.len(), 1);
        let corrupt_projection =
            ProjectionEngine::derive_model_history(&active_corrupt.events, &origin, None);
        assert_eq!(
            corrupt_projection.system_prompt,
            full_two_projection.system_prompt
        );
        assert_eq!(corrupt_projection.items, full_two_projection.items);

        log.append_batch(&[turn_end(13)]).unwrap();
        let active_after_corrupt = log.read_active_prefix().unwrap();
        assert_eq!(active_after_corrupt.events.len(), 2);
        assert_eq!(active_after_corrupt.events[1].seq, Seq(13));
    }
}
