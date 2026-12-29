//! Session-scoped JSON memory dictionary: typed events, limits, reducer, and diffs (ADR 0042).
//!
//! The session memory dict is reconstructed solely from append-only session events
//! (`memory/session.commit`, `memory/session.snapshot`, and the memory field of a
//! `context/checkpoint`). Top-level key order is semantic and preserved; nested object key
//! order is canonicalized by JSON serialization (sorted keys).

use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroU64};

use derive_more::Display;
use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::compaction::Ratio;
use crate::events::{EventEnvelope, SessionEvent};
use crate::ids::{BlockId, CallId, Seq, StepId};

/// A non-empty `memory.session` top-level key.
///
/// Validates non-empty UTF-8 only. `max_key_chars` is a live setting checked at commit
/// validation, never at type construction, so lowering the setting cannot make an older log
/// undeserializable.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Display)]
pub struct MemoryKey(String);

impl MemoryKey {
    /// Creates a non-empty memory key.
    ///
    /// # Errors
    ///
    /// Returns a message when the key is empty.
    pub fn try_new(value: String) -> Result<Self, String> {
        if value.is_empty() {
            return Err("memory key must not be empty".to_owned());
        }
        Ok(Self(value))
    }

    /// Borrows the key string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for MemoryKey {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Serialize for MemoryKey {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for MemoryKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::try_new(value).map_err(de::Error::custom)
    }
}

/// One ordered change to `memory.session`; order is semantic, so `Vec`, not a map.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MemoryOp {
    /// Insert or replace a key in place.
    Set {
        /// The key to set.
        key: MemoryKey,
        /// The JSON value to store.
        value: Value,
    },
    /// Remove a key.
    Delete {
        /// The key to remove.
        key: MemoryKey,
    },
}

/// When a key was last set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryKeyStamp {
    /// The `seq` of the commit that last set the key.
    pub seq: Seq,
    /// The block whose program last set the key, when one was in progress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block: Option<BlockId>,
}

/// One ordered key/value pair inside a snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryEntry {
    /// The top-level key.
    pub key: MemoryKey,
    /// The stored JSON value.
    pub value: Value,
}

/// The payload of a `memory/session.commit` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemorySessionCommit {
    /// The outer `run_code` call whose program produced the change.
    pub call_id: CallId,
    /// The step that owns the program.
    pub step_id: StepId,
    /// Ordered ops that transform the previous state into the new state.
    pub ops: Vec<MemoryOp>,
    /// Key count after the commit.
    pub keys: u32,
    /// Exact serialized byte size after the commit.
    pub bytes: u64,
}

/// The payload of a `memory/session.snapshot` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemorySessionSnapshot {
    /// Ordered key/value pairs (a JSON object would sort its keys).
    pub entries: Vec<MemoryEntry>,
    /// Per-key last-write stamps.
    #[serde(default)]
    pub updated: BTreeMap<MemoryKey, MemoryKeyStamp>,
    /// Key count.
    pub keys: u32,
    /// Exact serialized byte size.
    pub bytes: u64,
}

/// The payload of a `memory/session.rejected` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemorySessionRejected {
    /// The outer `run_code` call whose program produced the rejected change.
    pub call_id: CallId,
    /// Why the program's memory change was discarded.
    pub reason: MemoryRejectReason,
}

/// Why a program's memory change was discarded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MemoryRejectReason {
    /// `memory.session` was not a dict, or the `memory` global was replaced.
    NotADict,
    /// A top-level key was not a valid key.
    InvalidKey {
        /// A redacted, length-bounded preview of the invalid key, or `None` when the key was
        /// not a string.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        /// The key validation error.
        error: MemoryKeyError,
    },
    /// A value was outside the JSON data model.
    InvalidValue {
        /// The top-level key whose value was rejected.
        key: MemoryKey,
        /// The value validation error.
        error: MemoryValueError,
    },
    /// A cap was exceeded.
    LimitExceeded {
        /// Which cap was exceeded.
        limit: MemoryLimit,
        /// The offending top-level key, when the cap applies to one key.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<MemoryKey>,
        /// The observed value.
        actual: u64,
        /// The configured maximum.
        max: u64,
    },
}

/// Why a top-level key was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKeyError {
    /// The top-level key was not a `str`.
    NotAString,
    /// The key was the empty string.
    Empty,
    /// The key was longer than `max_key_chars`.
    TooLong,
}

/// Why a value was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryValueError {
    /// A cyclic reference.
    Cycle,
    /// `NaN` or an infinity.
    NonFiniteNumber,
    /// A nested dict key was not a `str`.
    NonStringKey,
    /// A Python type with no JSON identity (set, bytes, tuple, ...).
    UnsupportedType,
}

/// Which cap was exceeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryLimit {
    /// A value exceeded `max_value_bytes`.
    ValueBytes,
    /// The total state exceeded `max_total_bytes`.
    TotalBytes,
    /// A value nested deeper than `max_depth`.
    Depth,
    /// The state exceeded `max_keys`.
    Keys,
}

/// A capped, value-free manifest of `memory.session` keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryManifest {
    /// Total keys.
    pub keys: u32,
    /// Exact serialized byte size.
    pub bytes: u64,
    /// Capped key rows, oldest-updated first.
    pub rows: Vec<MemoryKeyRow>,
    /// Whether `rows` omits keys.
    pub truncated: bool,
}

/// One key row; never the value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryKeyRow {
    /// The key name.
    pub key: MemoryKey,
    /// Exact serialized byte size of the value.
    pub bytes: u64,
    /// The block whose program last set the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_block: Option<BlockId>,
}

/// The payload of a `memory/reminder` event (log-only audit, never projected historically).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryReminder {
    /// The memory reminder level.
    pub level: MemoryReminderLevel,
    /// Exact serialized byte size of the dict.
    pub bytes: u64,
    /// Configured `max_total_bytes`.
    pub max_bytes: NonZeroU64,
    /// Key count.
    pub keys: u32,
    /// Configured `max_keys`.
    pub max_keys: NonZeroU32,
    /// Up to N largest keys, names only.
    pub largest: Vec<MemoryKey>,
    /// Up to N oldest keys by last update, names only.
    pub oldest: Vec<MemoryKey>,
    /// Exact provider-reported input tokens at delivery; `None` before the first usage report
    /// or after a settings change until the next response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    /// The reminder message delivered to the model.
    pub message: String,
}

/// The memory reminder level, raised like a compaction tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryReminderLevel {
    /// Soft size reminder.
    Soft,
    /// Hard size reminder.
    Hard,
}

/// Number of commits between periodic memory snapshots.
pub const MEMORY_SNAPSHOT_COMMITS: u32 = 64;

/// Cumulative committed op bytes between periodic memory snapshots (256 KiB).
pub const MEMORY_SNAPSHOT_OP_BYTES: u64 = 256 * 1024;

/// Maximum key rows included in a value-free `MemoryManifest`.
pub const MEMORY_MANIFEST_MAX_ROWS: u32 = 20;

/// Maximum key names listed in the runtime reset notice.
pub const MEMORY_RESET_NOTICE_MAX_KEYS: usize = 12;

/// Maximum key names listed in a memory reminder.
pub const MEMORY_REMINDER_MAX_KEYS: usize = 10;

/// Maximum characters in a rejected-key label preview.
pub const MEMORY_KEY_LABEL_MAX_CHARS: usize = 64;

/// Memory input passed to one worker program run: authoritative ordered entries and the
/// configured depth cap for capture validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryRunInput {
    /// Authoritative ordered key/value entries from the session log.
    pub entries: Vec<MemoryEntry>,
    /// Configured `max_depth` used to reject over-deep values at capture.
    pub max_depth: u32,
    /// Optional RLM subagent `context` payload injected as a top-level Python variable (ADR 0049).
    pub subagent_context: Option<Value>,
}

impl Default for MemoryRunInput {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            max_depth: 8,
            subagent_context: None,
        }
    }
}

/// The captured final `memory.session` state returned by the runtime after a program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryCapture {
    /// `memory.session` was not a dict, or the `memory` global was replaced.
    NotADict,
    /// Ordered top-level entries from the final dict.
    Entries(Vec<MemoryEntry>),
    /// A top-level key was invalid (not a string or empty).
    InvalidKey {
        /// A preview of the invalid key, or `None` when it was not a string.
        label: Option<String>,
        /// The key validation error.
        error: MemoryKeyError,
    },
    /// A value was outside the JSON data model.
    InvalidValue {
        /// The top-level key whose value was rejected.
        key: MemoryKey,
        /// The value validation error.
        error: MemoryValueError,
    },
    /// A cap checked during capture was exceeded.
    LimitExceeded {
        /// Which cap was exceeded.
        limit: MemoryLimit,
        /// The offending top-level key, when the cap applies to one key.
        key: Option<MemoryKey>,
        /// The observed value.
        actual: u64,
        /// The configured maximum.
        max: u64,
    },
}

/// Validated session memory limits derived from `[session_memory]` settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryLimits {
    /// Maximum exact bytes for one value.
    pub max_value_bytes: NonZeroU64,
    /// Maximum exact bytes for the whole dict.
    pub max_total_bytes: NonZeroU64,
    /// Maximum container nesting depth of one value.
    pub max_depth: NonZeroU32,
    /// Maximum top-level keys.
    pub max_keys: NonZeroU32,
    /// Maximum Unicode characters in a top-level key.
    pub max_key_chars: NonZeroU32,
    /// Soft reminder ratio of the caps.
    pub reminder_soft_ratio: Ratio,
    /// Hard reminder ratio of the caps.
    pub reminder_hard_ratio: Ratio,
}

/// Returns the exact canonical compact JSON byte length of one JSON value.
///
/// Object keys are sorted by UTF-8 byte order at every nesting level because `serde_json`'s
/// default object map is ordered, strings use the compact JSON escaper, and numbers use the
/// shortest round-trip form.
#[must_use]
pub fn value_bytes(value: &Value) -> u64 {
    serde_json::to_vec(value).map_or(u64::MAX, |bytes| {
        u64::try_from(bytes.len()).unwrap_or(u64::MAX)
    })
}

/// Returns the exact byte length of one key.
#[must_use]
pub fn key_bytes(key: &MemoryKey) -> u64 {
    u64::try_from(key.as_ref().len()).unwrap_or(u64::MAX)
}

/// Computes `total_bytes = sum(key_bytes(k) + value_bytes(v_k))` over ordered entries.
#[must_use]
pub fn total_bytes(entries: &[MemoryEntry]) -> u64 {
    entries.iter().fold(0u64, |total, entry| {
        total
            .saturating_add(key_bytes(&entry.key))
            .saturating_add(value_bytes(&entry.value))
    })
}

/// Returns the container nesting depth of a JSON value (scalars are depth 0).
#[must_use]
pub fn value_depth(value: &Value) -> u64 {
    match value {
        Value::Array(items) => 1 + items.iter().map(value_depth).max().unwrap_or(0),
        Value::Object(map) => 1 + map.values().map(value_depth).max().unwrap_or(0),
        _ => 0,
    }
}

/// Returns the exact committed-op byte accounting used for snapshot cadence.
///
/// A `Set` counts `key_bytes + value_bytes`; a `Delete` counts `key_bytes`.
#[must_use]
pub fn memory_op_bytes(ops: &[MemoryOp]) -> u64 {
    ops.iter().fold(0u64, |total, op| match op {
        MemoryOp::Set { key, value } => total
            .saturating_add(key_bytes(key))
            .saturating_add(value_bytes(value)),
        MemoryOp::Delete { key } => total.saturating_add(key_bytes(key)),
    })
}

/// The reduced authoritative `memory.session` state derived solely from session events.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MemoryState {
    entries: Vec<MemoryEntry>,
    updated: BTreeMap<MemoryKey, MemoryKeyStamp>,
    bytes: u64,
    commits_since_snapshot: u32,
    op_bytes_since_snapshot: u64,
}

impl MemoryState {
    /// Reduces `memory.session` from events in sequence order.
    ///
    /// `ContextCheckpoint` events carrying a memory snapshot restore that snapshot; checkpoint
    /// expansion may also synthesize an equivalent `memory/session.snapshot` event.
    #[must_use]
    pub fn from_events(events: &[EventEnvelope]) -> Self {
        let mut ordered: Vec<&EventEnvelope> = events.iter().collect();
        ordered.sort_by_key(|event| event.seq);
        let mut state = Self::default();
        let mut completed_blocks: u32 = 0;
        for env in ordered {
            match &env.event {
                SessionEvent::BlockCompleted { .. } => {
                    completed_blocks = completed_blocks.saturating_add(1);
                }
                SessionEvent::MemorySessionSnapshot(snapshot)
                | SessionEvent::ContextCheckpoint {
                    memory: Some(snapshot),
                    ..
                } => {
                    state.apply_snapshot_parts(&snapshot.entries, &snapshot.updated);
                }
                SessionEvent::MemorySessionCommit(commit) => {
                    state.apply_commit(
                        env.seq,
                        Some(BlockId::new(u64::from(completed_blocks))),
                        &commit.ops,
                    );
                }
                _ => {}
            }
        }
        state
    }

    /// Reduces the state at and before `seq` (inclusive).
    #[must_use]
    pub fn at_seq(events: &[EventEnvelope], seq: Seq) -> Self {
        let prefix: Vec<EventEnvelope> = events
            .iter()
            .filter(|event| event.seq.0 <= seq.0)
            .cloned()
            .collect();
        Self::from_events(&prefix)
    }

    /// Returns the ordered key/value entries.
    #[must_use]
    pub fn entries(&self) -> &[MemoryEntry] {
        &self.entries
    }

    /// Returns the exact serialized byte size of the state.
    #[must_use]
    pub const fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Returns the key count.
    #[must_use]
    pub fn key_count(&self) -> u32 {
        u32::try_from(self.entries.len()).unwrap_or(u32::MAX)
    }

    /// Returns whether the dict is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns the last-write stamp for one key.
    #[must_use]
    pub fn stamp(&self, key: &MemoryKey) -> Option<MemoryKeyStamp> {
        self.updated.get(key).copied()
    }

    /// Returns whether the state changed since the last snapshot (64 commits or 256 KiB ops).
    #[must_use]
    pub const fn snapshot_due(&self) -> bool {
        self.commits_since_snapshot >= MEMORY_SNAPSHOT_COMMITS
            || self.op_bytes_since_snapshot >= MEMORY_SNAPSHOT_OP_BYTES
    }

    /// Returns the commits accumulated since the last snapshot.
    #[must_use]
    pub const fn commits_since_snapshot(&self) -> u32 {
        self.commits_since_snapshot
    }

    /// Returns the committed op bytes accumulated since the last snapshot.
    #[must_use]
    pub const fn op_bytes_since_snapshot(&self) -> u64 {
        self.op_bytes_since_snapshot
    }

    /// Builds the value-free manifest, or `None` when the dict is empty.
    #[must_use]
    pub fn manifest(&self) -> Option<MemoryManifest> {
        self.manifest_capped(MEMORY_MANIFEST_MAX_ROWS)
    }

    /// Builds a value-free manifest capped at `max_rows`, or `None` when empty.
    #[must_use]
    pub fn manifest_capped(&self, max_rows: u32) -> Option<MemoryManifest> {
        if self.entries.is_empty() {
            return None;
        }
        let mut rows: Vec<(Seq, &MemoryKey, u64, Option<BlockId>)> = self
            .entries
            .iter()
            .map(|entry| {
                let stamp = self.updated.get(&entry.key).copied();
                (
                    stamp.map_or(Seq(0), |stamp| stamp.seq),
                    &entry.key,
                    value_bytes(&entry.value),
                    stamp.and_then(|stamp| stamp.block),
                )
            })
            .collect();
        rows.sort_by(|left, right| {
            left.0
                .0
                .cmp(&right.0.0)
                .then_with(|| left.1.as_ref().cmp(right.1.as_ref()))
        });
        let total = rows.len();
        let max_rows = usize::try_from(max_rows).unwrap_or(usize::MAX);
        rows.truncate(max_rows);
        let truncated = rows.len() < total;
        Some(MemoryManifest {
            keys: self.key_count(),
            bytes: self.bytes,
            rows: rows
                .into_iter()
                .map(|(_, key, bytes, updated_block)| MemoryKeyRow {
                    key: key.clone(),
                    bytes,
                    updated_block,
                })
                .collect(),
            truncated,
        })
    }

    /// Builds the full snapshot payload of the current state.
    #[must_use]
    pub fn snapshot(&self) -> MemorySessionSnapshot {
        MemorySessionSnapshot {
            entries: self.entries.clone(),
            updated: self.updated.clone(),
            keys: self.key_count(),
            bytes: self.bytes,
        }
    }

    /// Returns up to `limit` largest keys by value bytes, names only, deterministic tie order.
    #[must_use]
    pub fn largest_keys(&self, limit: usize) -> Vec<MemoryKey> {
        let mut rows: Vec<(u64, &MemoryKey)> = self
            .entries
            .iter()
            .map(|entry| (value_bytes(&entry.value), &entry.key))
            .collect();
        rows.sort_by(|left, right| {
            right
                .0
                .cmp(&left.0)
                .then_with(|| left.1.as_ref().cmp(right.1.as_ref()))
        });
        rows.into_iter()
            .take(limit)
            .map(|(_, key)| key.clone())
            .collect()
    }

    /// Returns up to `limit` oldest keys by last update, names only, deterministic tie order.
    #[must_use]
    pub fn oldest_keys(&self, limit: usize) -> Vec<MemoryKey> {
        let mut rows: Vec<(Seq, &MemoryKey)> = self
            .entries
            .iter()
            .map(|entry| {
                let seq = self
                    .updated
                    .get(&entry.key)
                    .map_or(Seq(0), |stamp| stamp.seq);
                (seq, &entry.key)
            })
            .collect();
        rows.sort_by(|left, right| {
            left.0
                .0
                .cmp(&right.0.0)
                .then_with(|| left.1.as_ref().cmp(right.1.as_ref()))
        });
        rows.into_iter()
            .take(limit)
            .map(|(_, key)| key.clone())
            .collect()
    }

    /// Applies one commit's ordered ops to the state and advances snapshot counters.
    pub fn apply_commit(&mut self, seq: Seq, block: Option<BlockId>, ops: &[MemoryOp]) {
        let stamp = MemoryKeyStamp { seq, block };
        for op in ops {
            match op {
                MemoryOp::Set { key, value } => {
                    if let Some(entry) = self.entries.iter_mut().find(|entry| &entry.key == key) {
                        entry.value = value.clone();
                    } else {
                        self.entries.push(MemoryEntry {
                            key: key.clone(),
                            value: value.clone(),
                        });
                    }
                    self.updated.insert(key.clone(), stamp);
                }
                MemoryOp::Delete { key } => {
                    self.entries.retain(|entry| &entry.key != key);
                    self.updated.remove(key);
                }
            }
        }
        self.bytes = total_bytes(&self.entries);
        self.commits_since_snapshot = self.commits_since_snapshot.saturating_add(1);
        self.op_bytes_since_snapshot = self
            .op_bytes_since_snapshot
            .saturating_add(memory_op_bytes(ops));
    }

    fn apply_snapshot_parts(
        &mut self,
        entries: &[MemoryEntry],
        updated: &BTreeMap<MemoryKey, MemoryKeyStamp>,
    ) {
        self.entries = entries.to_vec();
        self.updated = updated.clone();
        self.bytes = total_bytes(&self.entries);
        self.commits_since_snapshot = 0;
        self.op_bytes_since_snapshot = 0;
    }

    /// Computes the ordered minimal ops that transform this state into `new_entries`.
    ///
    /// Keys whose relative order can be kept stay in place; other keys are deleted first and
    /// re-set in new iteration order so top-level insertion order is reproduced exactly.
    #[must_use]
    pub fn diff_ops(&self, new_entries: &[MemoryEntry]) -> Vec<MemoryOp> {
        let old_order: Vec<&MemoryKey> = self.entries.iter().map(|entry| &entry.key).collect();
        let old_values: BTreeMap<&MemoryKey, &Value> = self
            .entries
            .iter()
            .map(|entry| (&entry.key, &entry.value))
            .collect();
        let mut kept: Vec<&MemoryKey> = Vec::new();
        let mut cursor = 0usize;
        for entry in new_entries {
            let found = old_order[cursor..]
                .iter()
                .position(|key| *key == &entry.key);
            match found {
                Some(offset) => {
                    kept.push(&entry.key);
                    cursor = cursor.saturating_add(offset).saturating_add(1);
                }
                None => break,
            }
        }
        let mut ops: Vec<MemoryOp> = Vec::new();
        for key in &old_order {
            if !kept.contains(key) {
                ops.push(MemoryOp::Delete {
                    key: (*key).clone(),
                });
            }
        }
        for entry in new_entries {
            let is_kept = kept.contains(&&entry.key);
            if is_kept {
                let unchanged = old_values
                    .get(&entry.key)
                    .is_some_and(|value| *value == &entry.value);
                if !unchanged {
                    ops.push(MemoryOp::Set {
                        key: entry.key.clone(),
                        value: entry.value.clone(),
                    });
                }
            } else {
                ops.push(MemoryOp::Set {
                    key: entry.key.clone(),
                    value: entry.value.clone(),
                });
            }
        }
        ops
    }
}

/// Validates redacted entries against depth, value-byte, total-byte, and key-count caps.
///
/// # Errors
///
/// Returns the first [`MemoryRejectReason::LimitExceeded`] cap violation in deterministic order.
pub fn validate_memory_caps(
    entries: &[MemoryEntry],
    limits: &MemoryLimits,
) -> Result<(), MemoryRejectReason> {
    for entry in entries {
        let depth = value_depth(&entry.value);
        let max_depth = NonZeroU64::from(limits.max_depth).get();
        if depth > max_depth {
            return Err(MemoryRejectReason::LimitExceeded {
                limit: MemoryLimit::Depth,
                key: Some(entry.key.clone()),
                actual: depth,
                max: max_depth,
            });
        }
        let bytes = value_bytes(&entry.value);
        let max_value = limits.max_value_bytes.get();
        if bytes > max_value {
            return Err(MemoryRejectReason::LimitExceeded {
                limit: MemoryLimit::ValueBytes,
                key: Some(entry.key.clone()),
                actual: bytes,
                max: max_value,
            });
        }
    }
    let total = total_bytes(entries);
    let max_total = limits.max_total_bytes.get();
    if total > max_total {
        return Err(MemoryRejectReason::LimitExceeded {
            limit: MemoryLimit::TotalBytes,
            key: None,
            actual: total,
            max: max_total,
        });
    }
    let keys = u64::try_from(entries.len()).unwrap_or(u64::MAX);
    let max_keys = NonZeroU64::from(limits.max_keys).get();
    if keys > max_keys {
        return Err(MemoryRejectReason::LimitExceeded {
            limit: MemoryLimit::Keys,
            key: None,
            actual: keys,
            max: max_keys,
        });
    }
    Ok(())
}

/// Validates top-level key character caps before redaction.
///
/// # Errors
///
/// Returns [`MemoryRejectReason::InvalidKey`] with `TooLong` and a bounded label preview.
pub fn validate_memory_keys(
    entries: &[MemoryEntry],
    limits: &MemoryLimits,
) -> Result<(), MemoryRejectReason> {
    let max_chars = usize::try_from(limits.max_key_chars.get()).unwrap_or(usize::MAX);
    for entry in entries {
        let chars = entry.key.as_ref().chars().count();
        if chars > max_chars {
            return Err(MemoryRejectReason::InvalidKey {
                label: Some(key_label_preview(entry.key.as_ref())),
                error: MemoryKeyError::TooLong,
            });
        }
    }
    Ok(())
}

/// Returns a bounded, single-line preview of a rejected key for the audit event.
#[must_use]
pub fn key_label_preview(label: &str) -> String {
    let mut preview: String = label
        .chars()
        .take(MEMORY_KEY_LABEL_MAX_CHARS)
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    if label.chars().count() > MEMORY_KEY_LABEL_MAX_CHARS {
        preview.push('…');
    }
    preview
}

/// Returns the memory reminder level for the current state and limits, if due.
#[must_use]
pub fn memory_reminder_level(
    bytes: u64,
    keys: u32,
    limits: &MemoryLimits,
) -> Option<MemoryReminderLevel> {
    let bytes_ratio = bytes as f64 / limits.max_total_bytes.get() as f64;
    let keys_ratio = f64::from(keys) / f64::from(limits.max_keys.get());
    let ratio = bytes_ratio.max(keys_ratio);
    if ratio >= limits.reminder_hard_ratio.get() {
        Some(MemoryReminderLevel::Hard)
    } else if ratio >= limits.reminder_soft_ratio.get() {
        Some(MemoryReminderLevel::Soft)
    } else {
        None
    }
}

/// Formats the bounded key list used in the runtime reset notice.
#[must_use]
pub fn format_reset_key_list(keys: &[MemoryKey]) -> String {
    if keys.is_empty() {
        return String::new();
    }
    let shown: Vec<&str> = keys
        .iter()
        .take(MEMORY_RESET_NOTICE_MAX_KEYS)
        .map(AsRef::as_ref)
        .collect();
    let remaining = keys.len().saturating_sub(shown.len());
    if remaining > 0 {
        format!("{} (+{remaining} more)", shown.join(", "))
    } else {
        shown.join(", ")
    }
}

#[cfg(test)]
mod tests;
