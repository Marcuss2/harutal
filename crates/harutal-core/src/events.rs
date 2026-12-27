//! Versioned append-only session log and event schema.
//!
//! `events.jsonl` holds one [`LogRecord::Header`] line followed by one [`LogRecord::Event`] line per
//! [`SessionEvent`]. Each event is a tagged envelope (`type` plus `data`) with a 0-based gap-free
//! [`Seq`] and a UTC [`Timestamp`]. Unknown event types deserialize into [`SessionEvent::Unknown`],
//! and unknown extra fields are retained on [`EventEnvelope`] and [`SessionHeader`] so a round-trip
//! never drops data written by a newer app.
//!
//! Timestamps ([`SessionHeader::created_at`] and [`EventEnvelope::ts`]) are normalized to exact
//! millisecond precision on construction and deserialization, and always serialize as UTC RFC 3339
//! with exactly three fractional digits and `Z`.
//!
//! # Wire shapes
//!
//! - Header: `{"kind":"header","format":1,"session_id":...,"created_at":...,"workspace":...,` and
//!   `"app_version":...}`; current writers append an optional `"checksum"` SHA-256 field.
//! - Event: `{"kind":"event","seq":0,"ts":...,"type":"turn/start","data":{...}}`; current
//!   writers append the optional storage checksum.
//! - `compaction/end` flattens [`CompactionStatus`] into `data`, so the status reads as
//!   `"status":"ok"`, `"status":"cancelled"`, or `"status":"failed"` with a sibling `"error"`.
//! - Tool payload enums use external `snake_case` tagging; `ProgramOutcome` and `PruneAction` use
//!   an internal `kind` tag.
//!
//! Durations serialize as integer milliseconds via [`crate::ids::duration_millis`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::time::Duration;

use jiff::Timestamp;
use serde::de::{self, IgnoredAny, MapAccess, Visitor};
use serde::ser::SerializeMap as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::compaction::{CompactableAggregate, ImageAggregate, SummaryAggregate};
use crate::content::{AssistantPart, OriginIdentity, ProgramValue, ProviderItem, UserContentPart};
use crate::error::{SessionDiagnostic, ToolError};
use crate::ids::{
    ApiProtocol, ApprovalId, BlockId, BlockRange, CallId, ChainId, CompactionId, MillisTimestamp,
    ModelId, PromptCacheKey, ProviderId, ReasoningLevel, RequestId, ResponseId, Seq, SessionId,
    Sha256Digest, StepId, ToolName, TurnId,
};
use crate::llm::{FinishReason, ProviderErrorSummary, RequestProtocol};
use crate::policy::{ApprovalDecision, SessionGrantKey};
use crate::tools::{HostToolCall, HostToolOutput, RunCodeArgs};

macro_rules! payload_map {
    ($($key:literal => $value:expr),* $(,)?) => {{
        let mut map = serde_json::Map::new();
        $(
            map.insert($key.to_owned(), serde_json::to_value($value)?);
        )*
        Value::Object(map)
    }};
}

/// Serializes a duration as integer milliseconds through the shared helper.
struct DurationMillis<'a>(&'a Duration);

impl Serialize for DurationMillis<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        crate::ids::duration_millis::serialize(self.0, serializer)
    }
}

/// One line of `events.jsonl`: either the session header or a sequenced session event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LogRecord {
    /// Line 1: the session header.
    Header(SessionHeader),
    /// Lines 2..N: a sequenced session event.
    Event(EventEnvelope),
}

/// Reference from a segmented active log to its immutable previous segment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentReference {
    /// Path relative to the session directory, e.g. `segments/<first>-<last>-<sha256>.jsonl.zst`.
    pub path: String,
    /// First event sequence number contained in the sealed segment.
    pub first_seq: Seq,
    /// Last event sequence number contained in the sealed segment.
    pub last_seq: Seq,
    /// Number of top-level event records in the sealed segment.
    pub event_count: u64,
    /// SHA-256 of the compressed segment file bytes.
    pub sha256: Sha256Digest,
    /// SHA-256 of the uncompressed segment bytes.
    pub uncompressed_sha256: Sha256Digest,
}

/// Segment metadata stored in a segmented active log header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentInfo {
    /// Zero-based segment index; the first active segment after a split is 1.
    pub index: u32,
    /// First global event sequence number expected in this segment.
    pub first_seq: Seq,
    /// Reference to the immediately previous sealed segment, when one exists.
    pub previous: Option<SegmentReference>,
}

/// The first line of `events.jsonl`, identifying the session and its log format version.
#[derive(Debug, Clone)]
pub struct SessionHeader {
    /// The event vocabulary format version; version 1 is written by this app.
    pub format: NonZeroU32,
    /// The host-generated `UUIDv7` session identifier.
    pub session_id: SessionId,
    /// The UTC RFC 3339 millisecond timestamp at which the session was created.
    pub created_at: Timestamp,
    /// The session workspace root.
    pub workspace: PathBuf,
    /// The app version that created the session.
    pub app_version: String,
    extra: BTreeMap<String, Value>,
    /// Optional SHA-256 checksum of the canonical header record without this field.
    checksum: Option<Sha256Digest>,
    /// Segment-chain metadata for a segmented active log.
    segment: Option<SegmentInfo>,
}

impl SessionHeader {
    /// The format version written for new v1 sessions.
    pub const CURRENT_FORMAT: NonZeroU32 = NonZeroU32::MIN;
    /// Log format version written for a segmented active log with a checkpoint.
    pub const SEGMENTED_FORMAT: NonZeroU32 = NonZeroU32::new(2).unwrap();

    /// Creates a version-1 session header.
    #[must_use]
    pub fn new(
        session_id: SessionId,
        created_at: Timestamp,
        workspace: PathBuf,
        app_version: impl Into<String>,
    ) -> Self {
        Self::with_format(
            Self::CURRENT_FORMAT,
            session_id,
            created_at,
            workspace,
            app_version,
        )
    }

    /// Creates a session header with an explicit format version.
    #[must_use]
    pub fn with_format(
        format: NonZeroU32,
        session_id: SessionId,
        created_at: Timestamp,
        workspace: PathBuf,
        app_version: impl Into<String>,
    ) -> Self {
        Self {
            format,
            session_id,
            created_at: MillisTimestamp::new(created_at).into_timestamp(),
            workspace,
            app_version: app_version.into(),
            extra: BTreeMap::new(),
            checksum: None,
            segment: None,
        }
    }

    /// Returns unknown header fields preserved from deserialization.
    #[must_use]
    pub fn unknown_fields(&self) -> &BTreeMap<String, Value> {
        &self.extra
    }

    /// Returns the optional storage checksum of this header record.
    #[must_use]
    pub const fn checksum(&self) -> Option<Sha256Digest> {
        self.checksum
    }

    /// Sets or clears the storage checksum without changing session metadata.
    #[must_use]
    pub fn with_checksum(mut self, checksum: Option<Sha256Digest>) -> Self {
        self.checksum = checksum;
        self
    }

    /// Returns the segment-chain metadata, when this is a segmented active log.
    #[must_use]
    pub const fn segment(&self) -> Option<&SegmentInfo> {
        self.segment.as_ref()
    }

    /// Sets or clears segment-chain metadata.
    #[must_use]
    pub fn with_segment(mut self, segment: Option<SegmentInfo>) -> Self {
        self.segment = segment;
        self
    }
}

impl PartialEq for SessionHeader {
    fn eq(&self, other: &Self) -> bool {
        self.format == other.format
            && self.session_id == other.session_id
            && self.created_at == other.created_at
            && self.workspace == other.workspace
            && self.app_version == other.app_version
            && self.extra == other.extra
            && self.segment == other.segment
    }
}

impl Eq for SessionHeader {}

impl Serialize for SessionHeader {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut out = serializer.serialize_map(None)?;
        out.serialize_entry("format", &self.format)?;
        out.serialize_entry("session_id", &self.session_id)?;
        out.serialize_entry("created_at", &MillisTimestamp::new(self.created_at))?;
        out.serialize_entry("workspace", &self.workspace)?;
        out.serialize_entry("app_version", &self.app_version)?;
        if let Some(segment) = &self.segment {
            out.serialize_entry("segment", segment)?;
        }
        for (key, value) in &self.extra {
            out.serialize_entry(key, value)?;
        }
        if let Some(checksum) = &self.checksum {
            out.serialize_entry("checksum", checksum)?;
        }
        out.end()
    }
}

impl<'de> Deserialize<'de> for SessionHeader {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct HeaderVisitor;

        impl<'de> Visitor<'de> for HeaderVisitor {
            type Value = SessionHeader;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a session header object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut format = None;
                let mut session_id = None;
                let mut created_at = None;
                let mut workspace = None;
                let mut app_version = None;
                let mut extra = BTreeMap::new();
                let mut checksum = None;
                let mut segment = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "format" => {
                            if format.is_some() {
                                return Err(de::Error::duplicate_field("format"));
                            }
                            format = Some(map.next_value::<NonZeroU32>()?);
                        }
                        "session_id" => {
                            if session_id.is_some() {
                                return Err(de::Error::duplicate_field("session_id"));
                            }
                            session_id = Some(map.next_value::<SessionId>()?);
                        }
                        "created_at" => {
                            if created_at.is_some() {
                                return Err(de::Error::duplicate_field("created_at"));
                            }
                            created_at =
                                Some(map.next_value::<MillisTimestamp>()?.into_timestamp());
                        }
                        "workspace" => {
                            if workspace.is_some() {
                                return Err(de::Error::duplicate_field("workspace"));
                            }
                            workspace = Some(map.next_value::<PathBuf>()?);
                        }
                        "app_version" => {
                            if app_version.is_some() {
                                return Err(de::Error::duplicate_field("app_version"));
                            }
                            app_version = Some(map.next_value::<String>()?);
                        }
                        "kind" => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                        "checksum" => {
                            if checksum.is_some() {
                                return Err(de::Error::duplicate_field("checksum"));
                            }
                            checksum = Some(map.next_value::<Sha256Digest>()?);
                        }
                        "segment" => {
                            if segment.is_some() {
                                return Err(de::Error::duplicate_field("segment"));
                            }
                            segment = Some(map.next_value::<SegmentInfo>()?);
                        }
                        _ => {
                            extra.insert(key, map.next_value::<Value>()?);
                        }
                    }
                }
                let format = format.ok_or_else(|| de::Error::missing_field("format"))?;
                let session_id =
                    session_id.ok_or_else(|| de::Error::missing_field("session_id"))?;
                let created_at =
                    created_at.ok_or_else(|| de::Error::missing_field("created_at"))?;
                let workspace = workspace.ok_or_else(|| de::Error::missing_field("workspace"))?;
                let app_version =
                    app_version.ok_or_else(|| de::Error::missing_field("app_version"))?;
                Ok(SessionHeader {
                    format,
                    session_id,
                    created_at,
                    workspace,
                    app_version,
                    extra,
                    checksum,
                    segment,
                })
            }
        }

        deserializer.deserialize_map(HeaderVisitor)
    }
}

/// One sequenced session event with its UTC timestamp and preserved unknown fields.
#[derive(Debug, Clone)]
pub struct EventEnvelope {
    /// The 0-based gap-free session sequence number.
    pub seq: Seq,
    /// The UTC RFC 3339 millisecond timestamp at which the event was appended.
    pub ts: Timestamp,
    /// The typed event payload.
    pub event: SessionEvent,
    extra: BTreeMap<String, Value>,
    data_extra: BTreeMap<String, Value>,
    /// Optional SHA-256 checksum of the canonical event record without this field.
    checksum: Option<Sha256Digest>,
}

impl EventEnvelope {
    /// Creates an envelope without unknown fields.
    #[must_use]
    pub fn new(seq: Seq, ts: Timestamp, event: SessionEvent) -> Self {
        Self {
            seq,
            ts: MillisTimestamp::new(ts).into_timestamp(),
            event,
            extra: BTreeMap::new(),
            data_extra: BTreeMap::new(),
            checksum: None,
        }
    }

    /// Returns unknown envelope-level fields preserved from deserialization.
    #[must_use]
    pub fn unknown_fields(&self) -> &BTreeMap<String, Value> {
        &self.extra
    }

    /// Returns unknown payload fields preserved from deserialization for a known event type.
    #[must_use]
    pub fn unknown_data_fields(&self) -> &BTreeMap<String, Value> {
        &self.data_extra
    }

    /// Returns the optional storage checksum of this event record.
    #[must_use]
    pub const fn checksum(&self) -> Option<Sha256Digest> {
        self.checksum
    }

    /// Sets or clears the storage checksum without changing event data.
    #[must_use]
    pub fn with_checksum(mut self, checksum: Option<Sha256Digest>) -> Self {
        self.checksum = checksum;
        self
    }
}

impl PartialEq for EventEnvelope {
    fn eq(&self, other: &Self) -> bool {
        self.seq == other.seq
            && self.ts == other.ts
            && self.event == other.event
            && self.extra == other.extra
            && self.data_extra == other.data_extra
    }
}

impl Serialize for EventEnvelope {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let event_value = serde_json::to_value(&self.event).map_err(serde::ser::Error::custom)?;
        let Value::Object(mut event_map) = event_value else {
            return Err(serde::ser::Error::custom(
                "session event did not serialize to an object",
            ));
        };
        let mut data = event_map.remove("data").unwrap_or(Value::Null);
        let Some(Value::String(event_type)) = event_map.remove("type") else {
            return Err(serde::ser::Error::custom(
                "session event serialized without a type",
            ));
        };
        if let Value::Object(map) = &mut data {
            for (key, value) in &self.data_extra {
                map.entry(key.clone()).or_insert_with(|| value.clone());
            }
        }
        let mut out = serializer.serialize_map(None)?;
        out.serialize_entry("seq", &self.seq)?;
        out.serialize_entry("ts", &MillisTimestamp::new(self.ts))?;
        out.serialize_entry("type", &event_type)?;
        out.serialize_entry("data", &data)?;
        for (key, value) in &self.extra {
            out.serialize_entry(key, value)?;
        }
        if let Some(checksum) = &self.checksum {
            out.serialize_entry("checksum", checksum)?;
        }
        out.end()
    }
}

impl<'de> Deserialize<'de> for EventEnvelope {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct EnvelopeVisitor;

        impl<'de> Visitor<'de> for EnvelopeVisitor {
            type Value = EventEnvelope;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an event envelope object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut seq = None;
                let mut ts = None;
                let mut event_type = None;
                let mut data = None;
                let mut extra = BTreeMap::new();
                let mut checksum = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "seq" => {
                            if seq.is_some() {
                                return Err(de::Error::duplicate_field("seq"));
                            }
                            seq = Some(map.next_value::<Seq>()?);
                        }
                        "ts" => {
                            if ts.is_some() {
                                return Err(de::Error::duplicate_field("ts"));
                            }
                            ts = Some(map.next_value::<MillisTimestamp>()?.into_timestamp());
                        }
                        "type" => {
                            if event_type.is_some() {
                                return Err(de::Error::duplicate_field("type"));
                            }
                            event_type = Some(map.next_value::<String>()?);
                        }
                        "data" => {
                            if data.is_some() {
                                return Err(de::Error::duplicate_field("data"));
                            }
                            data = Some(map.next_value::<Value>()?);
                        }
                        "kind" => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                        "checksum" => {
                            if checksum.is_some() {
                                return Err(de::Error::duplicate_field("checksum"));
                            }
                            checksum = Some(map.next_value::<Sha256Digest>()?);
                        }
                        _ => {
                            extra.insert(key, map.next_value::<Value>()?);
                        }
                    }
                }
                let seq = seq.ok_or_else(|| de::Error::missing_field("seq"))?;
                let ts = ts.ok_or_else(|| de::Error::missing_field("ts"))?;
                let event_type = event_type.ok_or_else(|| de::Error::missing_field("type"))?;
                let data = data.ok_or_else(|| de::Error::missing_field("data"))?;
                let (event, data_extra) =
                    SessionEvent::from_wire(&event_type, data).map_err(de::Error::custom)?;
                Ok(EventEnvelope {
                    seq,
                    ts,
                    event,
                    extra,
                    data_extra,
                    checksum,
                })
            }
        }

        deserializer.deserialize_map(EnvelopeVisitor)
    }
}

/// Why a turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnEndReason {
    /// The turn completed normally.
    Complete,
    /// The user stopped the turn.
    Cancelled,
    /// The turn reached `max_steps_per_turn`.
    Limit,
    /// A model request failed and the turn ended with an error.
    Error,
    /// Crash recovery closed a turn that had no end event.
    Interrupted,
}

/// Why a stateful Responses chain was reset before the next request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChainResetReason {
    /// A committed compaction replaced projected history.
    Compaction,
    /// Another history edit changed projected history.
    HistoryEdit,
    /// The selected model changed.
    ModelChange,
    /// The provider or base URL changed.
    ProviderChange,
    /// The API protocol changed.
    ProtocolChange,
    /// The stateless/stateful setting changed.
    ResponseStateChange,
    /// The rendered system prompt changed.
    SystemPromptChange,
    /// The tool set or generated SDK changed.
    ToolsChange,
    /// The user requested a manual chain reset.
    ManualReset,
    /// No usable chain state survived a restart.
    StateUnavailable,
    /// The provider rejected the stored `previous_response_id` as expired or unknown.
    ExpiryRecovery,
    /// The provider explicitly rejected stateful Responses parameters as unsupported.
    StatefulUnsupported,
    /// A stateful preflight probe showed the provider ignores `previous_response_id`.
    StatefulProbeIgnored,
}

/// What started a compaction transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionTrigger {
    /// The model called `context.compact` with block ranges.
    ModelBlocks,
    /// Provider-reported usage reached the complete threshold.
    Threshold,
    /// A context-overflow error triggered compaction.
    Overflow,
    /// The user requested Full compaction from the GUI.
    ManualComplete,
}

/// The outcome of a compaction transaction; only [`Self::Ok`] commits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CompactionStatus {
    /// The transaction committed its prune and summary events.
    Ok,
    /// The transaction failed and left projected history unchanged.
    Failed {
        /// The failure message recorded for the audit log.
        error: String,
    },
    /// Stop cancelled the transaction before it committed.
    Cancelled,
}

/// Which standard stream produced a program output chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputStream {
    /// Standard output.
    Stdout,
    /// Standard error.
    Stderr,
}

/// Why persistent Python worker state was lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResetReason {
    /// Stop discarded the worker.
    Stop,
    /// The program exceeded its timeout.
    Timeout,
    /// The program exceeded its output limit.
    OutputLimit,
    /// The program exceeded its tool-call limit.
    ToolCallLimit,
    /// The worker process exited unexpectedly.
    WorkerExit,
    /// The idle worker was evicted.
    IdleEviction,
    /// The active tool set changed.
    ToolSetChange,
    /// An app restart found prior program state in the log.
    AppRestart,
}

/// The severity tier of a compaction reminder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReminderTier {
    /// The soft reminder tier.
    Soft,
    /// The hard-push reminder tier.
    Hard,
    /// The enforced compaction tier.
    Enforced,
}

/// Why an enforcement-tier step was recorded as a compaction violation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViolationReason {
    /// The step ended without committing a compaction.
    NoCompaction,
    /// The step attempted a compaction that was not valid or had no effect.
    InvalidCompaction,
}

/// Who resolved an approval request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalActor {
    /// The user decided the approval.
    User,
    /// Host policy decided the approval without asking.
    Policy,
    /// Stop cancelled the pending approval.
    Cancelled,
}

/// The terminal outcome of a Python program run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProgramOutcome {
    /// The program returned; `None` represents Python `None`.
    Ok {
        /// The returned Python value, or `None` for Python `None`.
        #[serde(default)]
        value: Option<ProgramValue>,
    },
    /// The program raised an uncaught exception or runtime error.
    Error {
        /// The bounded error message.
        message: String,
    },
    /// The program exceeded its timeout.
    Timeout,
    /// Stop aborted the program.
    Abort,
    /// The program exceeded its output limit.
    OutputLimit,
    /// The worker process exited unexpectedly.
    WorkerExit {
        /// The worker exit code when one was observed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
    },
}

/// The replacement a committed compaction applies to one targeted event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PruneAction {
    /// Replaces a block's outer tool results with a recall placeholder.
    ToolResultsDropped {
        /// The block whose outer tool results were dropped.
        block_id: BlockId,
        /// The placeholder text shown to the model.
        replacement_text: String,
    },
    /// Replaces user images with text placeholders.
    ImagesDropped {
        /// The replacement user content parts.
        replacement: Vec<UserContentPart>,
    },
}

/// The payload of a `tool/call` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallPayload {
    /// The outer model-visible `run_code` call.
    RunCode(RunCodeArgs),
    /// A nested host tool call made by a running program.
    HostTool {
        /// The outer `run_code` call that owns this nested call.
        parent_call_id: CallId,
        /// The typed host tool invocation.
        call: HostToolCall,
    },
}

/// The successful payload of a `tool/result` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolResultPayload {
    /// The text result of an outer `run_code` call.
    RunCode {
        /// The bounded result text.
        text: String,
    },
    /// The typed result of a nested host tool call.
    HostTool(HostToolOutput),
}

/// Whether a tool call succeeded or failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutcome {
    /// The call completed with a typed payload.
    Ok(ToolResultPayload),
    /// The call failed with a typed error recorded as a `ToolErrorRecord`.
    Err(ToolError),
}

/// Every v1 session event payload, tagged by its wire event type.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionEvent {
    /// The rendered system prompt changed (`system/message`).
    SystemMessage {
        /// The rendered system prompt text.
        text: String,
        /// The SHA-256 digest of `text`.
        sha256: Sha256Digest,
    },
    /// The pinned `AGENTS.md` chain changed (`instructions/snapshot`).
    InstructionsSnapshot {
        /// The SHA-256 digest of the rendered instructions text.
        sha256: Sha256Digest,
        /// The files that contributed to the snapshot, in load order.
        files: Vec<PathBuf>,
        /// The rendered instructions text.
        text: String,
    },
    /// A turn started (`turn/start`).
    TurnStart {
        /// The host-generated turn identifier.
        turn_id: TurnId,
    },
    /// A turn ended (`turn/end`).
    TurnEnd {
        /// The host-generated turn identifier.
        turn_id: TurnId,
        /// Why the turn ended.
        reason: TurnEndReason,
    },
    /// The user renamed the session (`session/renamed`).
    ///
    /// An empty title clears the custom name and restores the derived preview/workspace title.
    SessionRenamed {
        /// The user-supplied session title.
        title: String,
    },
    /// A user message was appended (`user/message`).
    UserMessage {
        /// The turn that owns this message.
        turn_id: TurnId,
        /// The user content parts, including image metadata references.
        content: Vec<UserContentPart>,
    },
    /// A completed assistant message was appended (`assistant/message`).
    AssistantMessage {
        /// The turn that owns this message.
        turn_id: TurnId,
        /// The step that produced this message.
        step_id: StepId,
        /// The completed text and reasoning parts.
        content: Vec<AssistantPart>,
        /// Opaque non-tool-call provider items anchored to this message.
        provider_items: Vec<ProviderItem>,
        /// The provider finish reason when one was reported.
        finish_reason: Option<FinishReason>,
    },
    /// A provider request header was recorded (`request/header`).
    RequestHeader {
        /// The host-generated request identifier.
        request_id: RequestId,
        /// The turn that owns this request.
        turn_id: TurnId,
        /// The step that owns this request.
        step_id: StepId,
        /// The provider origin identity for this request.
        origin: OriginIdentity,
        /// The wire protocol and stateful chain selection.
        protocol: RequestProtocol,
        /// The configured reasoning effort level when one applies.
        reasoning: Option<ReasoningLevel>,
        /// The prompt-cache routing key sent with this request, when the provider opts in
        /// (ADR 0033).
        prompt_cache_key: Option<PromptCacheKey>,
    },
    /// The provider/model used for a request differed from the previous request in this
    /// session (`model/switch`).
    ///
    /// Appended immediately before `request/header` only when a request is actually made, so
    /// editing settings or switching back and forth without sending a request records nothing,
    /// while a request that later fails still records the switch.
    ModelSwitch {
        /// The host-generated request identifier for the request using the new model.
        request_id: RequestId,
        /// The turn that owns this request.
        turn_id: TurnId,
        /// The step that owns this request.
        step_id: StepId,
        /// The provider used by the previous request in this session.
        from_provider: ProviderId,
        /// The model used by the previous request in this session.
        from_model: ModelId,
        /// The provider used by this request.
        to_provider: ProviderId,
        /// The model used by this request.
        to_model: ModelId,
    },
    /// One provider attempt was started (`request/attempt`).
    RequestAttempt {
        /// The host-generated request identifier.
        request_id: RequestId,
        /// The 1-based attempt number.
        attempt: NonZeroU32,
        /// The maximum number of attempts configured for this request.
        max_attempts: NonZeroU32,
        /// The provider identifier for this attempt.
        provider: ProviderId,
        /// The model identifier for this attempt.
        model: ModelId,
        /// The API protocol for this attempt.
        api: ApiProtocol,
        /// The configured reasoning effort level when one applies.
        reasoning: Option<ReasoningLevel>,
    },
    /// A retryable provider failure scheduled another attempt (`request/retry`).
    RequestRetry {
        /// The host-generated request identifier.
        request_id: RequestId,
        /// The 1-based attempt number that failed.
        attempt: NonZeroU32,
        /// The maximum number of attempts configured for this request.
        max_attempts: NonZeroU32,
        /// The backoff delay before the next attempt.
        delay: Duration,
        /// The sanitized provider error summary.
        error: ProviderErrorSummary,
    },
    /// A request failed after all attempts (`request/failed`).
    RequestFailed {
        /// The host-generated request identifier.
        request_id: RequestId,
        /// The turn that owns this request.
        turn_id: TurnId,
        /// The step that owns this request.
        step_id: StepId,
        /// The number of attempts made.
        attempts: NonZeroU32,
        /// The sanitized provider error summary.
        error: ProviderErrorSummary,
    },
    /// Exact provider-reported token usage (`usage`).
    Usage {
        /// The host-generated request identifier.
        request_id: RequestId,
        /// The 1-based attempt number that reported this usage.
        attempt: NonZeroU32,
        /// Exact provider-reported input token count.
        input_tokens: u64,
        /// Exact provider-reported output token count.
        output_tokens: u64,
        /// Exact provider-reported reasoning token count when reported.
        reasoning_tokens: Option<u64>,
        /// Exact provider-reported cached input token count when reported.
        cached_input_tokens: Option<u64>,
    },
    /// A stateful Responses chain advanced (`response/chain`).
    ResponseChain {
        /// The host-generated chain identifier.
        chain_id: ChainId,
        /// The provider-issued response identifier that is now the chain tip.
        response_id: ResponseId,
        /// The provider identifier bound to this chain.
        provider: ProviderId,
        /// The model identifier bound to this chain.
        model: ModelId,
        /// The API protocol bound to this chain.
        api: ApiProtocol,
        /// The host-generated request identifier that produced the response.
        request_id: RequestId,
    },
    /// A stateful Responses chain was reset (`response/chain-reset`).
    ResponseChainReset {
        /// Why the chain was reset.
        reason: ChainResetReason,
        /// The previous chain tip, when one existed.
        previous_response_id: Option<ResponseId>,
    },
    /// A tool call started (`tool/call`).
    ToolCall {
        /// The provider-issued call identifier.
        call_id: CallId,
        /// The turn that owns this call.
        turn_id: TurnId,
        /// The step that owns this call.
        step_id: StepId,
        /// The outer or nested tool call payload.
        payload: ToolCallPayload,
    },
    /// A tool call settled (`tool/result`).
    ToolResult {
        /// The provider-issued call identifier.
        call_id: CallId,
        /// The typed success or failure outcome.
        outcome: ToolOutcome,
        /// How long the call took.
        duration: Duration,
    },
    /// A Python program started (`program/start`).
    ProgramStart {
        /// The outer `run_code` call identifier.
        call_id: CallId,
        /// The Python source code.
        code: String,
        /// The effective timeout for the program.
        timeout: Duration,
    },
    /// A program output chunk was recorded (`program/output`).
    ProgramOutput {
        /// The outer `run_code` call identifier.
        call_id: CallId,
        /// The stream that produced the chunk.
        stream: OutputStream,
        /// The coalesced chunk text.
        text: String,
    },
    /// A Python program ended (`program/end`).
    ProgramEnd {
        /// The outer `run_code` call identifier.
        call_id: CallId,
        /// The typed program outcome.
        outcome: ProgramOutcome,
        /// How long the program ran.
        duration: Duration,
    },
    /// Persistent worker state was lost (`runtime/reset`).
    RuntimeReset {
        /// Why worker state was lost.
        reason: ResetReason,
    },
    /// A top-level step completed as a compactable block (`block/completed`).
    BlockCompleted {
        /// The 0-based sequential block identifier.
        block_id: BlockId,
        /// The first event sequence number in the block.
        first_seq: Seq,
        /// The last event sequence number in the block.
        last_seq: Seq,
        /// The exact projected character count at completion.
        chars: u64,
        /// The number of outer tool results in the block.
        tool_results: u32,
        /// Nested host tool invocation counts by canonical tool name.
        tools: BTreeMap<ToolName, u32>,
        /// A bounded one-line preview of the block.
        preview: String,
    },
    /// A host tool approval was requested (`approval/requested`).
    ApprovalRequested {
        /// The host-generated approval identifier.
        approval_id: ApprovalId,
        /// The nested host tool call identifier awaiting approval.
        call_id: CallId,
        /// The typed host tool invocation awaiting approval.
        call: HostToolCall,
        /// The exact session grant key this approval would create.
        grant_key: SessionGrantKey,
        /// An optional human-readable reason for the approval request.
        reason: Option<String>,
    },
    /// A host tool approval was decided (`approval/decided`).
    ApprovalDecided {
        /// The host-generated approval identifier.
        approval_id: ApprovalId,
        /// The decision reached.
        decision: ApprovalDecision,
        /// Who made the decision.
        decided_by: ApprovalActor,
    },
    /// A compaction reminder was logged (`compaction/reminder`).
    CompactionReminder {
        /// The reminder tier that was due.
        tier: ReminderTier,
        /// The reminder text delivered to the model.
        message: String,
        /// Exact provider-reported input tokens that triggered the reminder.
        input_tokens: u64,
        /// The effective input budget `E` used to evaluate thresholds.
        effective_input_tokens: u64,
        /// Projected user-message image counts and bytes.
        images: ImageAggregate,
        /// Aggregate live-block compactable span, count, characters, and tool results.
        compactable: CompactableAggregate,
        /// Aggregate live-summary count and characters.
        summaries: SummaryAggregate,
    },
    /// A compaction transaction started (`compaction/start`).
    CompactionStart {
        /// The host-generated compaction identifier.
        compaction_id: CompactionId,
        /// What started the transaction.
        trigger: CompactionTrigger,
    },
    /// A compaction replaced one targeted event (`compaction/prune`).
    CompactionPrune {
        /// The host-generated compaction identifier.
        compaction_id: CompactionId,
        /// The target event sequence number.
        target_seq: Seq,
        /// The replacement action applied to the target.
        action: PruneAction,
    },
    /// A compaction folded a block range into a summary (`compaction/summary`).
    CompactionSummary {
        /// The host-generated compaction identifier.
        compaction_id: CompactionId,
        /// The required inclusive original block range covered by the summary.
        block_range: BlockRange,
        /// The sequence number at which the summary is anchored in projection.
        anchor_seq: Seq,
        /// The closure of event sequence numbers shadowed by the summary.
        shadowed_seqs: Vec<Seq>,
        /// The summary text.
        text: String,
        /// The exact Unicode character count of `text`.
        chars: u64,
        /// The exact number of characters freed, when recorded.
        chars_freed: Option<u64>,
        /// The model that wrote the summary, when model-written.
        model: Option<ModelId>,
    },
    /// An enforcement-tier step ended without a valid compaction (`compaction/violation`).
    CompactionViolation {
        /// The step that ended without a valid compaction.
        step_id: StepId,
        /// Why the step was recorded as a violation.
        reason: ViolationReason,
    },
    /// A compaction transaction ended (`compaction/end`).
    CompactionEnd {
        /// The host-generated compaction identifier.
        compaction_id: CompactionId,
        /// The transaction outcome.
        status: CompactionStatus,
    },
    /// A segment-start checkpoint carrying the live events needed to reconstruct context
    /// (`context/checkpoint`). Embedded events are not top-level log records.
    ContextCheckpoint {
        /// The last top-level event sequence covered by the embedded live events.
        source_seq: Seq,
        /// Live events sufficient to reconstruct the current projected context.
        events: Vec<EventEnvelope>,
    },
    /// A typed diagnostic record (`diagnostic/error` or `diagnostic/warning`).
    Diagnostic(SessionDiagnostic),
    /// An event type this app does not understand, preserved verbatim.
    Unknown {
        /// The wire event type string.
        event_type: String,
        /// The raw event data payload.
        data: Value,
    },
}

impl SessionEvent {
    /// Returns the wire event type string such as `turn/start`.
    #[must_use]
    pub fn event_type(&self) -> &str {
        match self {
            Self::SystemMessage { .. } => "system/message",
            Self::InstructionsSnapshot { .. } => "instructions/snapshot",
            Self::TurnStart { .. } => "turn/start",
            Self::TurnEnd { .. } => "turn/end",
            Self::SessionRenamed { .. } => "session/renamed",
            Self::UserMessage { .. } => "user/message",
            Self::AssistantMessage { .. } => "assistant/message",
            Self::RequestHeader { .. } => "request/header",
            Self::ModelSwitch { .. } => "model/switch",
            Self::RequestAttempt { .. } => "request/attempt",
            Self::RequestRetry { .. } => "request/retry",
            Self::RequestFailed { .. } => "request/failed",
            Self::Usage { .. } => "usage",
            Self::ResponseChain { .. } => "response/chain",
            Self::ResponseChainReset { .. } => "response/chain-reset",
            Self::ToolCall { .. } => "tool/call",
            Self::ToolResult { .. } => "tool/result",
            Self::ProgramStart { .. } => "program/start",
            Self::ProgramOutput { .. } => "program/output",
            Self::ProgramEnd { .. } => "program/end",
            Self::RuntimeReset { .. } => "runtime/reset",
            Self::BlockCompleted { .. } => "block/completed",
            Self::ApprovalRequested { .. } => "approval/requested",
            Self::ApprovalDecided { .. } => "approval/decided",
            Self::CompactionReminder { .. } => "compaction/reminder",
            Self::CompactionStart { .. } => "compaction/start",
            Self::CompactionPrune { .. } => "compaction/prune",
            Self::CompactionSummary { .. } => "compaction/summary",
            Self::CompactionViolation { .. } => "compaction/violation",
            Self::CompactionEnd { .. } => "compaction/end",
            Self::ContextCheckpoint { .. } => "context/checkpoint",
            Self::Diagnostic(diagnostic) => diagnostic.event_type(),
            Self::Unknown { event_type, .. } => event_type.as_str(),
        }
    }

    fn data_value(&self) -> Result<Value, serde_json::Error> {
        let data = match self {
            Self::SystemMessage { text, sha256 } => {
                payload_map!("text" => text, "sha256" => sha256)
            }
            Self::InstructionsSnapshot {
                sha256,
                files,
                text,
            } => {
                payload_map!("sha256" => sha256, "files" => files, "text" => text)
            }
            Self::TurnStart { turn_id } => payload_map!("turn_id" => turn_id),
            Self::TurnEnd { turn_id, reason } => {
                payload_map!("turn_id" => turn_id, "reason" => reason)
            }
            Self::SessionRenamed { title } => payload_map!("title" => title),
            Self::UserMessage { turn_id, content } => {
                payload_map!("turn_id" => turn_id, "content" => content)
            }
            Self::AssistantMessage {
                turn_id,
                step_id,
                content,
                provider_items,
                finish_reason,
            } => {
                let mut data = payload_map!(
                    "turn_id" => turn_id,
                    "step_id" => step_id,
                    "content" => content,
                    "provider_items" => provider_items,
                );
                insert_opt(&mut data, "finish_reason", finish_reason)?;
                data
            }
            Self::RequestHeader {
                request_id,
                turn_id,
                step_id,
                origin,
                protocol,
                reasoning,
                prompt_cache_key,
            } => {
                let mut data = payload_map!(
                    "request_id" => request_id,
                    "turn_id" => turn_id,
                    "step_id" => step_id,
                    "origin" => origin,
                    "protocol" => protocol,
                );
                insert_opt(&mut data, "reasoning", reasoning)?;
                insert_opt(&mut data, "prompt_cache_key", prompt_cache_key)?;
                data
            }
            Self::ModelSwitch {
                request_id,
                turn_id,
                step_id,
                from_provider,
                from_model,
                to_provider,
                to_model,
            } => payload_map!(
                "request_id" => request_id,
                "turn_id" => turn_id,
                "step_id" => step_id,
                "from_provider" => from_provider,
                "from_model" => from_model,
                "to_provider" => to_provider,
                "to_model" => to_model,
            ),
            Self::RequestAttempt {
                request_id,
                attempt,
                max_attempts,
                provider,
                model,
                api,
                reasoning,
            } => {
                let mut data = payload_map!(
                    "request_id" => request_id,
                    "attempt" => attempt,
                    "max_attempts" => max_attempts,
                    "provider" => provider,
                    "model" => model,
                    "api" => api,
                );
                insert_opt(&mut data, "reasoning", reasoning)?;
                data
            }
            Self::RequestRetry {
                request_id,
                attempt,
                max_attempts,
                delay,
                error,
            } => payload_map!(
                "request_id" => request_id,
                "attempt" => attempt,
                "max_attempts" => max_attempts,
                "delay_ms" => DurationMillis(delay),
                "error" => error,
            ),
            Self::RequestFailed {
                request_id,
                turn_id,
                step_id,
                attempts,
                error,
            } => payload_map!(
                "request_id" => request_id,
                "turn_id" => turn_id,
                "step_id" => step_id,
                "attempts" => attempts,
                "error" => error,
            ),
            Self::Usage {
                request_id,
                attempt,
                input_tokens,
                output_tokens,
                reasoning_tokens,
                cached_input_tokens,
            } => {
                let mut data = payload_map!(
                    "request_id" => request_id,
                    "attempt" => attempt,
                    "input_tokens" => input_tokens,
                    "output_tokens" => output_tokens,
                );
                insert_opt(&mut data, "reasoning_tokens", reasoning_tokens)?;
                insert_opt(&mut data, "cached_input_tokens", cached_input_tokens)?;
                data
            }
            Self::ResponseChain {
                chain_id,
                response_id,
                provider,
                model,
                api,
                request_id,
            } => payload_map!(
                "chain_id" => chain_id,
                "response_id" => response_id,
                "provider" => provider,
                "model" => model,
                "api" => api,
                "request_id" => request_id,
            ),
            Self::ResponseChainReset {
                reason,
                previous_response_id,
            } => {
                let mut data = payload_map!("reason" => reason);
                insert_opt(&mut data, "previous_response_id", previous_response_id)?;
                data
            }
            Self::ToolCall {
                call_id,
                turn_id,
                step_id,
                payload,
            } => payload_map!(
                "call_id" => call_id,
                "turn_id" => turn_id,
                "step_id" => step_id,
                "payload" => payload,
            ),
            Self::ToolResult {
                call_id,
                outcome,
                duration,
            } => payload_map!(
                "call_id" => call_id,
                "outcome" => outcome,
                "duration_ms" => DurationMillis(duration),
            ),
            Self::ProgramStart {
                call_id,
                code,
                timeout,
            } => payload_map!(
                "call_id" => call_id,
                "code" => code,
                "timeout_ms" => DurationMillis(timeout),
            ),
            Self::ProgramOutput {
                call_id,
                stream,
                text,
            } => payload_map!(
                "call_id" => call_id,
                "stream" => stream,
                "text" => text,
            ),
            Self::ProgramEnd {
                call_id,
                outcome,
                duration,
            } => payload_map!(
                "call_id" => call_id,
                "outcome" => outcome,
                "duration_ms" => DurationMillis(duration),
            ),
            Self::RuntimeReset { reason } => payload_map!("reason" => reason),
            Self::BlockCompleted {
                block_id,
                first_seq,
                last_seq,
                chars,
                tool_results,
                tools,
                preview,
            } => payload_map!(
                "block_id" => block_id,
                "first_seq" => first_seq,
                "last_seq" => last_seq,
                "chars" => chars,
                "tool_results" => tool_results,
                "tools" => tools,
                "preview" => preview,
            ),
            Self::ApprovalRequested {
                approval_id,
                call_id,
                call,
                grant_key,
                reason,
            } => {
                let mut data = payload_map!(
                    "approval_id" => approval_id,
                    "call_id" => call_id,
                    "call" => call,
                    "grant_key" => grant_key,
                );
                insert_opt(&mut data, "reason", reason)?;
                data
            }
            Self::ApprovalDecided {
                approval_id,
                decision,
                decided_by,
            } => payload_map!(
                "approval_id" => approval_id,
                "decision" => decision,
                "decided_by" => decided_by,
            ),
            Self::CompactionReminder {
                tier,
                message,
                input_tokens,
                effective_input_tokens,
                images,
                compactable,
                summaries,
            } => payload_map!(
                "tier" => tier,
                "message" => message,
                "input_tokens" => input_tokens,
                "effective_input_tokens" => effective_input_tokens,
                "images" => images,
                "compactable" => compactable,
                "summaries" => summaries,
            ),
            Self::CompactionStart {
                compaction_id,
                trigger,
            } => payload_map!(
                "compaction_id" => compaction_id,
                "trigger" => trigger,
            ),
            Self::CompactionPrune {
                compaction_id,
                target_seq,
                action,
            } => payload_map!(
                "compaction_id" => compaction_id,
                "target_seq" => target_seq,
                "action" => action,
            ),
            Self::CompactionSummary {
                compaction_id,
                block_range,
                anchor_seq,
                shadowed_seqs,
                text,
                chars,
                chars_freed,
                model,
            } => {
                let mut data = payload_map!(
                    "compaction_id" => compaction_id,
                    "block_range" => block_range,
                    "anchor_seq" => anchor_seq,
                    "shadowed_seqs" => shadowed_seqs,
                    "text" => text,
                    "chars" => chars,
                );
                insert_opt(&mut data, "chars_freed", chars_freed)?;
                insert_opt(&mut data, "model", model)?;
                data
            }
            Self::CompactionViolation { step_id, reason } => payload_map!(
                "step_id" => step_id,
                "reason" => reason,
            ),
            Self::CompactionEnd {
                compaction_id,
                status,
            } => {
                let mut data = payload_map!("compaction_id" => compaction_id);
                if let Value::Object(status_map) = serde_json::to_value(status)?
                    && let Value::Object(map) = &mut data
                {
                    map.extend(status_map);
                }
                data
            }
            Self::ContextCheckpoint { source_seq, events } => {
                payload_map!("source_seq" => source_seq, "events" => events)
            }
            Self::Diagnostic(diagnostic) => match diagnostic {
                SessionDiagnostic::Error(error) => serde_json::to_value(error)?,
                SessionDiagnostic::Warning(warning) => serde_json::to_value(warning)?,
            },
            Self::Unknown { data, .. } => data.clone(),
        };
        Ok(data)
    }

    fn from_wire(
        event_type: &str,
        data: Value,
    ) -> Result<(Self, BTreeMap<String, Value>), serde_json::Error> {
        let event = match event_type {
            "system/message" => {
                let payload: payload::SystemMessage = decode_payload(&data)?;
                Self::SystemMessage {
                    text: payload.text,
                    sha256: payload.sha256,
                }
            }
            "instructions/snapshot" => {
                let payload: payload::InstructionsSnapshot = decode_payload(&data)?;
                Self::InstructionsSnapshot {
                    sha256: payload.sha256,
                    files: payload.files,
                    text: payload.text,
                }
            }
            "turn/start" => {
                let payload: payload::TurnStart = decode_payload(&data)?;
                Self::TurnStart {
                    turn_id: payload.turn_id,
                }
            }
            "turn/end" => {
                let payload: payload::TurnEnd = decode_payload(&data)?;
                Self::TurnEnd {
                    turn_id: payload.turn_id,
                    reason: payload.reason,
                }
            }
            "session/renamed" => {
                let payload: payload::SessionRenamed = decode_payload(&data)?;
                Self::SessionRenamed {
                    title: payload.title,
                }
            }
            "user/message" => {
                let payload: payload::UserMessage = decode_payload(&data)?;
                Self::UserMessage {
                    turn_id: payload.turn_id,
                    content: payload.content,
                }
            }
            "assistant/message" => {
                let payload: payload::AssistantMessage = decode_payload(&data)?;
                Self::AssistantMessage {
                    turn_id: payload.turn_id,
                    step_id: payload.step_id,
                    content: payload.content,
                    provider_items: payload.provider_items,
                    finish_reason: payload.finish_reason,
                }
            }
            "request/header" => {
                let payload: payload::RequestHeader = decode_payload(&data)?;
                Self::RequestHeader {
                    request_id: payload.request_id,
                    turn_id: payload.turn_id,
                    step_id: payload.step_id,
                    origin: payload.origin,
                    protocol: payload.protocol,
                    reasoning: payload.reasoning,
                    prompt_cache_key: payload.prompt_cache_key,
                }
            }
            "model/switch" => {
                let payload: payload::ModelSwitch = decode_payload(&data)?;
                Self::ModelSwitch {
                    request_id: payload.request_id,
                    turn_id: payload.turn_id,
                    step_id: payload.step_id,
                    from_provider: payload.from_provider,
                    from_model: payload.from_model,
                    to_provider: payload.to_provider,
                    to_model: payload.to_model,
                }
            }
            "request/attempt" => {
                let payload: payload::RequestAttempt = decode_payload(&data)?;
                Self::RequestAttempt {
                    request_id: payload.request_id,
                    attempt: payload.attempt,
                    max_attempts: payload.max_attempts,
                    provider: payload.provider,
                    model: payload.model,
                    api: payload.api,
                    reasoning: payload.reasoning,
                }
            }
            "request/retry" => {
                let payload: payload::RequestRetry = decode_payload(&data)?;
                Self::RequestRetry {
                    request_id: payload.request_id,
                    attempt: payload.attempt,
                    max_attempts: payload.max_attempts,
                    delay: payload.delay,
                    error: payload.error,
                }
            }
            "request/failed" => {
                let payload: payload::RequestFailed = decode_payload(&data)?;
                Self::RequestFailed {
                    request_id: payload.request_id,
                    turn_id: payload.turn_id,
                    step_id: payload.step_id,
                    attempts: payload.attempts,
                    error: payload.error,
                }
            }
            "usage" => {
                let payload: payload::Usage = decode_payload(&data)?;
                Self::Usage {
                    request_id: payload.request_id,
                    attempt: payload.attempt,
                    input_tokens: payload.input_tokens,
                    output_tokens: payload.output_tokens,
                    reasoning_tokens: payload.reasoning_tokens,
                    cached_input_tokens: payload.cached_input_tokens,
                }
            }
            "response/chain" => {
                let payload: payload::ResponseChain = decode_payload(&data)?;
                Self::ResponseChain {
                    chain_id: payload.chain_id,
                    response_id: payload.response_id,
                    provider: payload.provider,
                    model: payload.model,
                    api: payload.api,
                    request_id: payload.request_id,
                }
            }
            "response/chain-reset" => {
                let payload: payload::ResponseChainReset = decode_payload(&data)?;
                Self::ResponseChainReset {
                    reason: payload.reason,
                    previous_response_id: payload.previous_response_id,
                }
            }
            "tool/call" => {
                let payload: payload::ToolCall = decode_payload(&data)?;
                Self::ToolCall {
                    call_id: payload.call_id,
                    turn_id: payload.turn_id,
                    step_id: payload.step_id,
                    payload: payload.payload,
                }
            }
            "tool/result" => {
                let payload: payload::ToolResult = decode_payload(&data)?;
                Self::ToolResult {
                    call_id: payload.call_id,
                    outcome: payload.outcome,
                    duration: payload.duration,
                }
            }
            "program/start" => {
                let payload: payload::ProgramStart = decode_payload(&data)?;
                Self::ProgramStart {
                    call_id: payload.call_id,
                    code: payload.code,
                    timeout: payload.timeout,
                }
            }
            "program/output" => {
                let payload: payload::ProgramOutput = decode_payload(&data)?;
                Self::ProgramOutput {
                    call_id: payload.call_id,
                    stream: payload.stream,
                    text: payload.text,
                }
            }
            "program/end" => {
                let payload: payload::ProgramEnd = decode_payload(&data)?;
                Self::ProgramEnd {
                    call_id: payload.call_id,
                    outcome: payload.outcome,
                    duration: payload.duration,
                }
            }
            "runtime/reset" => {
                let payload: payload::RuntimeReset = decode_payload(&data)?;
                Self::RuntimeReset {
                    reason: payload.reason,
                }
            }
            "block/completed" => {
                let payload: payload::BlockCompleted = decode_payload(&data)?;
                Self::BlockCompleted {
                    block_id: payload.block_id,
                    first_seq: payload.first_seq,
                    last_seq: payload.last_seq,
                    chars: payload.chars,
                    tool_results: payload.tool_results,
                    tools: payload.tools,
                    preview: payload.preview,
                }
            }
            "approval/requested" => {
                let payload: payload::ApprovalRequested = decode_payload(&data)?;
                Self::ApprovalRequested {
                    approval_id: payload.approval_id,
                    call_id: payload.call_id,
                    call: payload.call,
                    grant_key: payload.grant_key,
                    reason: payload.reason,
                }
            }
            "approval/decided" => {
                let payload: payload::ApprovalDecided = decode_payload(&data)?;
                Self::ApprovalDecided {
                    approval_id: payload.approval_id,
                    decision: payload.decision,
                    decided_by: payload.decided_by,
                }
            }
            "compaction/reminder" => {
                let payload: payload::CompactionReminder = decode_payload(&data)?;
                Self::CompactionReminder {
                    tier: payload.tier,
                    message: payload.message,
                    input_tokens: payload.input_tokens,
                    effective_input_tokens: payload.effective_input_tokens,
                    images: payload.images,
                    compactable: payload.compactable,
                    summaries: payload.summaries,
                }
            }
            "compaction/start" => {
                let payload: payload::CompactionStart = decode_payload(&data)?;
                Self::CompactionStart {
                    compaction_id: payload.compaction_id,
                    trigger: payload.trigger,
                }
            }
            "compaction/prune" => {
                let payload: payload::CompactionPrune = decode_payload(&data)?;
                Self::CompactionPrune {
                    compaction_id: payload.compaction_id,
                    target_seq: payload.target_seq,
                    action: payload.action,
                }
            }
            "compaction/summary" => {
                let payload: payload::CompactionSummary = decode_payload(&data)?;
                Self::CompactionSummary {
                    compaction_id: payload.compaction_id,
                    block_range: payload.block_range,
                    anchor_seq: payload.anchor_seq,
                    shadowed_seqs: payload.shadowed_seqs,
                    text: payload.text,
                    chars: payload.chars,
                    chars_freed: payload.chars_freed,
                    model: payload.model,
                }
            }
            "compaction/violation" => {
                let payload: payload::CompactionViolation = decode_payload(&data)?;
                Self::CompactionViolation {
                    step_id: payload.step_id,
                    reason: payload.reason,
                }
            }
            "compaction/end" => {
                let object = data
                    .as_object()
                    .ok_or_else(|| invalid_data("compaction/end data must be an object"))?;
                let compaction_id_value = object
                    .get("compaction_id")
                    .ok_or_else(|| de::Error::missing_field("compaction_id"))?;
                let compaction_id: CompactionId = decode_payload(compaction_id_value)?;
                let status = match object.get("status").and_then(Value::as_str) {
                    Some("ok") => CompactionStatus::Ok,
                    Some("cancelled") => CompactionStatus::Cancelled,
                    Some("failed") => {
                        let error_value = object
                            .get("error")
                            .ok_or_else(|| de::Error::missing_field("error"))?;
                        let error: String = decode_payload(error_value)?;
                        CompactionStatus::Failed { error }
                    }
                    Some(other) => {
                        return Err(invalid_data(format!("unknown compaction status `{other}`")));
                    }
                    None => return Err(de::Error::missing_field("status")),
                };
                Self::CompactionEnd {
                    compaction_id,
                    status,
                }
            }
            "context/checkpoint" => {
                let payload: payload::ContextCheckpoint = decode_payload(&data)?;
                Self::ContextCheckpoint {
                    source_seq: payload.source_seq,
                    events: payload.events,
                }
            }
            "diagnostic/error" => {
                let diagnostic = decode_payload(&data)?;
                Self::Diagnostic(SessionDiagnostic::Error(diagnostic))
            }
            "diagnostic/warning" => {
                let diagnostic = decode_payload(&data)?;
                Self::Diagnostic(SessionDiagnostic::Warning(diagnostic))
            }
            _ => {
                return Ok((
                    Self::Unknown {
                        event_type: event_type.to_owned(),
                        data,
                    },
                    BTreeMap::new(),
                ));
            }
        };
        let known = serde_json::to_value(&event)?;
        let known_keys: BTreeSet<&str> = known
            .get("data")
            .and_then(Value::as_object)
            .map(|map| map.keys().map(String::as_str).collect())
            .unwrap_or_default();
        let extras = match &data {
            Value::Object(map) => map
                .iter()
                .filter(|(key, _)| !known_keys.contains(key.as_str()))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            _ => BTreeMap::new(),
        };
        Ok((event, extras))
    }
}

impl Serialize for SessionEvent {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut out = serializer.serialize_map(Some(2))?;
        out.serialize_entry("type", self.event_type())?;
        let data = self.data_value().map_err(serde::ser::Error::custom)?;
        out.serialize_entry("data", &data)?;
        out.end()
    }
}

fn decode_payload<'de, T>(data: &'de Value) -> Result<T, serde_json::Error>
where
    T: Deserialize<'de>,
{
    T::deserialize(data)
}

fn invalid_data(message: impl Into<String>) -> serde_json::Error {
    de::Error::custom(message.into())
}

fn insert_opt<T>(value: &mut Value, key: &str, field: &Option<T>) -> Result<(), serde_json::Error>
where
    T: Serialize,
{
    if let Some(inner) = field
        && let Value::Object(map) = value
    {
        map.insert(key.to_owned(), serde_json::to_value(inner)?);
    }
    Ok(())
}

mod payload {
    use super::*;

    #[derive(Deserialize)]
    pub(super) struct SystemMessage {
        pub(super) text: String,
        pub(super) sha256: Sha256Digest,
    }

    #[derive(Deserialize)]
    pub(super) struct InstructionsSnapshot {
        pub(super) sha256: Sha256Digest,
        pub(super) files: Vec<PathBuf>,
        pub(super) text: String,
    }

    #[derive(Deserialize)]
    pub(super) struct TurnStart {
        pub(super) turn_id: TurnId,
    }

    #[derive(Deserialize)]
    pub(super) struct TurnEnd {
        pub(super) turn_id: TurnId,
        pub(super) reason: TurnEndReason,
    }

    #[derive(Deserialize)]
    pub(super) struct SessionRenamed {
        pub(super) title: String,
    }

    #[derive(Deserialize)]
    pub(super) struct UserMessage {
        pub(super) turn_id: TurnId,
        pub(super) content: Vec<UserContentPart>,
    }

    #[derive(Deserialize)]
    pub(super) struct AssistantMessage {
        pub(super) turn_id: TurnId,
        pub(super) step_id: StepId,
        pub(super) content: Vec<AssistantPart>,
        pub(super) provider_items: Vec<ProviderItem>,
        #[serde(default)]
        pub(super) finish_reason: Option<FinishReason>,
    }

    #[derive(Deserialize)]
    pub(super) struct RequestHeader {
        pub(super) request_id: RequestId,
        pub(super) turn_id: TurnId,
        pub(super) step_id: StepId,
        pub(super) origin: OriginIdentity,
        pub(super) protocol: RequestProtocol,
        #[serde(default)]
        pub(super) reasoning: Option<ReasoningLevel>,
        #[serde(default)]
        pub(super) prompt_cache_key: Option<PromptCacheKey>,
    }

    #[derive(Deserialize)]
    pub(super) struct ModelSwitch {
        pub(super) request_id: RequestId,
        pub(super) turn_id: TurnId,
        pub(super) step_id: StepId,
        pub(super) from_provider: ProviderId,
        pub(super) from_model: ModelId,
        pub(super) to_provider: ProviderId,
        pub(super) to_model: ModelId,
    }

    #[derive(Deserialize)]
    pub(super) struct RequestAttempt {
        pub(super) request_id: RequestId,
        pub(super) attempt: NonZeroU32,
        pub(super) max_attempts: NonZeroU32,
        pub(super) provider: ProviderId,
        pub(super) model: ModelId,
        pub(super) api: ApiProtocol,
        #[serde(default)]
        pub(super) reasoning: Option<ReasoningLevel>,
    }

    #[derive(Deserialize)]
    pub(super) struct RequestRetry {
        pub(super) request_id: RequestId,
        pub(super) attempt: NonZeroU32,
        pub(super) max_attempts: NonZeroU32,
        #[serde(rename = "delay_ms", with = "crate::ids::duration_millis")]
        pub(super) delay: Duration,
        pub(super) error: ProviderErrorSummary,
    }

    #[derive(Deserialize)]
    pub(super) struct RequestFailed {
        pub(super) request_id: RequestId,
        pub(super) turn_id: TurnId,
        pub(super) step_id: StepId,
        pub(super) attempts: NonZeroU32,
        pub(super) error: ProviderErrorSummary,
    }

    #[derive(Deserialize)]
    pub(super) struct Usage {
        pub(super) request_id: RequestId,
        pub(super) attempt: NonZeroU32,
        pub(super) input_tokens: u64,
        pub(super) output_tokens: u64,
        #[serde(default)]
        pub(super) reasoning_tokens: Option<u64>,
        #[serde(default)]
        pub(super) cached_input_tokens: Option<u64>,
    }

    #[derive(Deserialize)]
    pub(super) struct ResponseChain {
        pub(super) chain_id: ChainId,
        pub(super) response_id: ResponseId,
        pub(super) provider: ProviderId,
        pub(super) model: ModelId,
        pub(super) api: ApiProtocol,
        pub(super) request_id: RequestId,
    }

    #[derive(Deserialize)]
    pub(super) struct ResponseChainReset {
        pub(super) reason: ChainResetReason,
        #[serde(default)]
        pub(super) previous_response_id: Option<ResponseId>,
    }

    #[derive(Deserialize)]
    pub(super) struct ToolCall {
        pub(super) call_id: CallId,
        pub(super) turn_id: TurnId,
        pub(super) step_id: StepId,
        pub(super) payload: ToolCallPayload,
    }

    #[derive(Deserialize)]
    pub(super) struct ToolResult {
        pub(super) call_id: CallId,
        pub(super) outcome: ToolOutcome,
        #[serde(rename = "duration_ms", with = "crate::ids::duration_millis")]
        pub(super) duration: Duration,
    }

    #[derive(Deserialize)]
    pub(super) struct ProgramStart {
        pub(super) call_id: CallId,
        pub(super) code: String,
        #[serde(rename = "timeout_ms", with = "crate::ids::duration_millis")]
        pub(super) timeout: Duration,
    }

    #[derive(Deserialize)]
    pub(super) struct ProgramOutput {
        pub(super) call_id: CallId,
        pub(super) stream: OutputStream,
        pub(super) text: String,
    }

    #[derive(Deserialize)]
    pub(super) struct ProgramEnd {
        pub(super) call_id: CallId,
        pub(super) outcome: ProgramOutcome,
        #[serde(rename = "duration_ms", with = "crate::ids::duration_millis")]
        pub(super) duration: Duration,
    }

    #[derive(Deserialize)]
    pub(super) struct RuntimeReset {
        pub(super) reason: ResetReason,
    }

    #[derive(Deserialize)]
    pub(super) struct BlockCompleted {
        pub(super) block_id: BlockId,
        pub(super) first_seq: Seq,
        pub(super) last_seq: Seq,
        pub(super) chars: u64,
        pub(super) tool_results: u32,
        pub(super) tools: BTreeMap<ToolName, u32>,
        pub(super) preview: String,
    }

    #[derive(Deserialize)]
    pub(super) struct ApprovalRequested {
        pub(super) approval_id: ApprovalId,
        pub(super) call_id: CallId,
        pub(super) call: HostToolCall,
        pub(super) grant_key: SessionGrantKey,
        #[serde(default)]
        pub(super) reason: Option<String>,
    }

    #[derive(Deserialize)]
    pub(super) struct ApprovalDecided {
        pub(super) approval_id: ApprovalId,
        pub(super) decision: ApprovalDecision,
        pub(super) decided_by: ApprovalActor,
    }

    #[derive(Deserialize)]
    pub(super) struct CompactionReminder {
        pub(super) tier: ReminderTier,
        pub(super) message: String,
        pub(super) input_tokens: u64,
        pub(super) effective_input_tokens: u64,
        pub(super) images: ImageAggregate,
        pub(super) compactable: CompactableAggregate,
        pub(super) summaries: SummaryAggregate,
    }

    #[derive(Deserialize)]
    pub(super) struct CompactionStart {
        pub(super) compaction_id: CompactionId,
        pub(super) trigger: CompactionTrigger,
    }

    #[derive(Deserialize)]
    pub(super) struct CompactionPrune {
        pub(super) compaction_id: CompactionId,
        pub(super) target_seq: Seq,
        pub(super) action: PruneAction,
    }

    #[derive(Deserialize)]
    pub(super) struct CompactionSummary {
        pub(super) compaction_id: CompactionId,
        pub(super) block_range: BlockRange,
        pub(super) anchor_seq: Seq,
        pub(super) shadowed_seqs: Vec<Seq>,
        pub(super) text: String,
        pub(super) chars: u64,
        #[serde(default)]
        pub(super) chars_freed: Option<u64>,
        #[serde(default)]
        pub(super) model: Option<ModelId>,
    }

    #[derive(Deserialize)]
    pub(super) struct CompactionViolation {
        pub(super) step_id: StepId,
        pub(super) reason: ViolationReason,
    }

    #[derive(Deserialize)]
    pub(super) struct ContextCheckpoint {
        pub(super) source_seq: Seq,
        pub(super) events: Vec<EventEnvelope>,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::num::{NonZeroU32, NonZeroU64};
    use std::path::PathBuf;
    use std::time::Duration;

    use serde_json::{Value, json};

    use super::*;
    use crate::content::{ImageMediaType, ImageRef, OpaqueProviderPayload};
    use crate::error::{DiagnosticError, DiagnosticWarning};
    use crate::ids::BaseUrl;
    use crate::llm::{ProviderErrorKind, ResponsesRequestState};
    use crate::test_support::fixed_timestamp;
    use crate::tools::{FsReadArgs, FsReadOutput};

    const TS: &str = "2026-01-02T03:04:05.006Z";
    const SESSION_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11";
    const TURN_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c12";
    const STEP_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c13";
    const REQUEST_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c14";
    const APPROVAL_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c15";
    const COMPACTION_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c16";
    const CHAIN_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c17";

    fn session_id() -> SessionId {
        SESSION_ID.parse().unwrap()
    }

    fn turn_id() -> TurnId {
        TURN_ID.parse().unwrap()
    }

    fn step_id() -> StepId {
        STEP_ID.parse().unwrap()
    }

    fn request_id() -> RequestId {
        REQUEST_ID.parse().unwrap()
    }

    fn approval_id() -> ApprovalId {
        APPROVAL_ID.parse().unwrap()
    }

    fn compaction_id() -> CompactionId {
        COMPACTION_ID.parse().unwrap()
    }

    fn chain_id() -> ChainId {
        CHAIN_ID.parse().unwrap()
    }

    fn call_id(value: &str) -> CallId {
        CallId::try_new(value.to_owned()).unwrap()
    }

    fn response_id() -> ResponseId {
        ResponseId::try_new("resp_1".to_owned()).unwrap()
    }

    fn provider_id() -> ProviderId {
        ProviderId::try_new("deepseek".to_owned()).unwrap()
    }

    fn model_id() -> ModelId {
        ModelId::try_new("deepseek-v4".to_owned()).unwrap()
    }

    fn tool_name() -> ToolName {
        ToolName::try_new("fs.read".to_owned()).unwrap()
    }

    fn reasoning_level() -> ReasoningLevel {
        ReasoningLevel::try_new("high".to_owned()).unwrap()
    }

    fn prompt_cache_key() -> PromptCacheKey {
        PromptCacheKey::try_new("0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11".to_owned()).unwrap()
    }

    fn digest() -> Sha256Digest {
        Sha256Digest::from_array([0xab; 32])
    }

    fn digest_hex() -> String {
        "ab".repeat(32)
    }

    fn sdk_digest() -> Sha256Digest {
        Sha256Digest::from_array([0xcd; 32])
    }

    fn sdk_digest_hex() -> String {
        "cd".repeat(32)
    }

    fn block_range(from: u64, to: u64) -> BlockRange {
        BlockRange::new(BlockId::new(from), BlockId::new(to)).unwrap()
    }

    fn origin() -> OriginIdentity {
        OriginIdentity {
            provider: provider_id(),
            base_url: BaseUrl::parse("https://api.deepseek.com/v1").unwrap(),
            model: model_id(),
            api: ApiProtocol::Responses,
            prompt_sha256: digest(),
            sdk_sha256: sdk_digest(),
        }
    }

    fn origin_json() -> Value {
        json!({
            "provider": "deepseek",
            "base_url": "https://api.deepseek.com/v1",
            "model": "deepseek-v4",
            "api": "responses",
            "prompt_sha256": digest_hex(),
            "sdk_sha256": sdk_digest_hex(),
        })
    }

    fn provider_item() -> ProviderItem {
        ProviderItem {
            origin: origin(),
            payload: OpaqueProviderPayload(json!({
                "type": "reasoning",
                "encrypted_content": "opaque",
            })),
        }
    }

    fn provider_item_json() -> Value {
        json!({
            "origin": origin_json(),
            "payload": {"type": "reasoning", "encrypted_content": "opaque"},
        })
    }

    fn host_tool_call() -> HostToolCall {
        HostToolCall::FsRead(FsReadArgs {
            path: "src/lib.rs".to_owned(),
            offset: None,
            limit: Some(200),
        })
    }

    fn host_tool_call_json() -> Value {
        json!({"tool": "fs.read", "args": {"path": "src/lib.rs", "limit": 200}})
    }

    fn host_tool_output() -> HostToolOutput {
        HostToolOutput::FsRead(FsReadOutput {
            content: "fn main() {}".to_owned(),
            start_line: 1,
            end_line: 1,
            total_lines: 1,
            truncated: false,
            sha256: digest(),
        })
    }

    fn host_tool_output_json() -> Value {
        json!({
            "tool": "fs.read",
            "result": {
                "content": "fn main() {}",
                "start_line": 1,
                "end_line": 1,
                "total_lines": 1,
                "truncated": false,
                "sha256": digest_hex(),
            },
        })
    }

    fn error_summary() -> ProviderErrorSummary {
        ProviderErrorSummary {
            kind: ProviderErrorKind::RateLimit {
                retry_after: Some(Duration::from_millis(2000)),
            },
            message: "rate limited".to_owned(),
            status_code: Some(429),
            provider_request_id: Some("req_abc".to_owned()),
        }
    }

    fn error_summary_json() -> Value {
        json!({
            "kind": {"kind": "rate_limit", "retry_after_ms": 2000},
            "message": "rate limited",
            "status_code": 429,
            "provider_request_id": "req_abc",
        })
    }

    fn user_content() -> Vec<UserContentPart> {
        vec![
            UserContentPart::Text {
                text: "describe this".to_owned(),
            },
            UserContentPart::Image(ImageRef {
                sha256: digest(),
                media_type: ImageMediaType::Png,
                bytes: NonZeroU64::new(1234).unwrap(),
                width: NonZeroU32::new(640).unwrap(),
                height: NonZeroU32::new(480).unwrap(),
                name: Some("shot.png".to_owned()),
            }),
        ]
    }

    fn user_content_json() -> Value {
        json!([
            {"type": "text", "text": "describe this"},
            {
                "type": "image",
                "sha256": digest_hex(),
                "media_type": "png",
                "bytes": 1234,
                "width": 640,
                "height": 480,
                "name": "shot.png",
            },
        ])
    }

    fn assistant_content() -> Vec<AssistantPart> {
        vec![
            AssistantPart::Text {
                text: "Looking.".to_owned(),
            },
            AssistantPart::Reasoning {
                text: "thinking".to_owned(),
            },
        ]
    }

    fn assistant_content_json() -> Value {
        json!([
            {"type": "text", "text": "Looking."},
            {"type": "reasoning", "text": "thinking"},
        ])
    }

    fn event_record(seq: u64, event: SessionEvent) -> LogRecord {
        LogRecord::Event(EventEnvelope::new(Seq(seq), fixed_timestamp(), event))
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "test helper takes the payload by value for ergonomic json! call sites"
    )]
    fn event_json(seq: u64, event_type: &str, data: Value) -> Value {
        json!({
            "kind": "event",
            "seq": seq,
            "ts": TS,
            "type": event_type,
            "data": data,
        })
    }

    fn header_record() -> LogRecord {
        LogRecord::Header(SessionHeader::new(
            session_id(),
            fixed_timestamp(),
            PathBuf::from("/home/user/project"),
            "0.0.0",
        ))
    }

    fn assert_roundtrip(name: &str, record: &LogRecord, expected: &Value) {
        let serialized = serde_json::to_value(record).unwrap();
        assert_eq!(&serialized, expected, "serialization mismatch for {name}");
        let parsed: LogRecord = serde_json::from_value(expected.clone()).unwrap();
        assert_eq!(&parsed, record, "deserialization mismatch for {name}");
    }

    #[test]
    fn header_and_envelope_golden_json_roundtrip() {
        let header = header_record();
        let expected_header = json!({
            "kind": "header",
            "format": 1,
            "session_id": SESSION_ID,
            "created_at": TS,
            "workspace": "/home/user/project",
            "app_version": "0.0.0",
        });
        assert_roundtrip("header", &header, &expected_header);
        let LogRecord::Header(value) = &header else {
            panic!("header record must use the header variant");
        };
        assert_eq!(value.format.get(), 1, "header format is version 1");

        let record = event_record(0, SessionEvent::TurnStart { turn_id: turn_id() });
        let expected = event_json(0, "turn/start", json!({"turn_id": TURN_ID}));
        assert_roundtrip("turn/start envelope", &record, &expected);
        let LogRecord::Event(envelope) = &record else {
            panic!("event record must use the event variant");
        };
        assert_eq!(
            envelope.seq,
            Seq(0),
            "envelope seq is the typed 0-based sequence"
        );
        assert_eq!(
            envelope.ts,
            fixed_timestamp(),
            "envelope timestamp is typed"
        );
    }

    #[test]
    fn session_and_turn_events_golden_json() {
        let cases = [
            (
                "system/message",
                event_record(
                    1,
                    SessionEvent::SystemMessage {
                        text: "You are Harutal.".to_owned(),
                        sha256: digest(),
                    },
                ),
                event_json(
                    1,
                    "system/message",
                    json!({"text": "You are Harutal.", "sha256": digest_hex()}),
                ),
            ),
            (
                "instructions/snapshot",
                event_record(
                    2,
                    SessionEvent::InstructionsSnapshot {
                        sha256: digest(),
                        files: vec![PathBuf::from("/home/user/project/AGENTS.md")],
                        text: "# Rules".to_owned(),
                    },
                ),
                event_json(
                    2,
                    "instructions/snapshot",
                    json!({
                        "sha256": digest_hex(),
                        "files": ["/home/user/project/AGENTS.md"],
                        "text": "# Rules",
                    }),
                ),
            ),
            (
                "instructions/snapshot empty",
                event_record(
                    3,
                    SessionEvent::InstructionsSnapshot {
                        sha256: digest(),
                        files: Vec::new(),
                        text: String::new(),
                    },
                ),
                event_json(
                    3,
                    "instructions/snapshot",
                    json!({"sha256": digest_hex(), "files": [], "text": ""}),
                ),
            ),
            (
                "turn/start",
                event_record(4, SessionEvent::TurnStart { turn_id: turn_id() }),
                event_json(4, "turn/start", json!({"turn_id": TURN_ID})),
            ),
            (
                "turn/end",
                event_record(
                    5,
                    SessionEvent::TurnEnd {
                        turn_id: turn_id(),
                        reason: TurnEndReason::Cancelled,
                    },
                ),
                event_json(
                    5,
                    "turn/end",
                    json!({"turn_id": TURN_ID, "reason": "cancelled"}),
                ),
            ),
            (
                "user/message",
                event_record(
                    6,
                    SessionEvent::UserMessage {
                        turn_id: turn_id(),
                        content: user_content(),
                    },
                ),
                event_json(
                    6,
                    "user/message",
                    json!({"turn_id": TURN_ID, "content": user_content_json()}),
                ),
            ),
            (
                "assistant/message",
                event_record(
                    7,
                    SessionEvent::AssistantMessage {
                        turn_id: turn_id(),
                        step_id: step_id(),
                        content: assistant_content(),
                        provider_items: vec![provider_item()],
                        finish_reason: Some(FinishReason::ToolCalls),
                    },
                ),
                event_json(
                    7,
                    "assistant/message",
                    json!({
                        "turn_id": TURN_ID,
                        "step_id": STEP_ID,
                        "content": assistant_content_json(),
                        "provider_items": [provider_item_json()],
                        "finish_reason": "tool_calls",
                    }),
                ),
            ),
            (
                "assistant/message without finish_reason",
                event_record(
                    8,
                    SessionEvent::AssistantMessage {
                        turn_id: turn_id(),
                        step_id: step_id(),
                        content: Vec::new(),
                        provider_items: Vec::new(),
                        finish_reason: None,
                    },
                ),
                event_json(
                    8,
                    "assistant/message",
                    json!({
                        "turn_id": TURN_ID,
                        "step_id": STEP_ID,
                        "content": [],
                        "provider_items": [],
                    }),
                ),
            ),
        ];
        for (name, record, expected) in cases {
            assert_roundtrip(name, &record, &expected);
        }
    }

    #[test]
    fn request_events_golden_json() {
        let cases = [
            (
                "request/header",
                event_record(
                    9,
                    SessionEvent::RequestHeader {
                        request_id: request_id(),
                        turn_id: turn_id(),
                        step_id: step_id(),
                        origin: origin(),
                        protocol: RequestProtocol::Responses {
                            state: ResponsesRequestState::Stateful {
                                previous_response_id: Some(response_id()),
                            },
                        },
                        reasoning: Some(reasoning_level()),
                        prompt_cache_key: Some(prompt_cache_key()),
                    },
                ),
                event_json(
                    9,
                    "request/header",
                    json!({
                        "request_id": REQUEST_ID,
                        "turn_id": TURN_ID,
                        "step_id": STEP_ID,
                        "origin": origin_json(),
                        "protocol": {
                            "api": "responses",
                            "state": {
                                "kind": "stateful",
                                "previous_response_id": "resp_1",
                            },
                        },
                        "reasoning": "high",
                        "prompt_cache_key": "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11",
                    }),
                ),
            ),
            (
                "request/header chat without reasoning",
                event_record(
                    10,
                    SessionEvent::RequestHeader {
                        request_id: request_id(),
                        turn_id: turn_id(),
                        step_id: step_id(),
                        origin: OriginIdentity {
                            api: ApiProtocol::ChatCompletions,
                            ..origin()
                        },
                        protocol: RequestProtocol::ChatCompletions,
                        reasoning: None,
                        prompt_cache_key: None,
                    },
                ),
                event_json(
                    10,
                    "request/header",
                    json!({
                        "request_id": REQUEST_ID,
                        "turn_id": TURN_ID,
                        "step_id": STEP_ID,
                        "origin": {
                            "provider": "deepseek",
                            "base_url": "https://api.deepseek.com/v1",
                            "model": "deepseek-v4",
                            "api": "chat_completions",
                            "prompt_sha256": digest_hex(),
                            "sdk_sha256": sdk_digest_hex(),
                        },
                        "protocol": {"api": "chat_completions"},
                    }),
                ),
            ),
            (
                "model/switch",
                event_record(
                    11,
                    SessionEvent::ModelSwitch {
                        request_id: request_id(),
                        turn_id: turn_id(),
                        step_id: step_id(),
                        from_provider: provider_id(),
                        from_model: model_id(),
                        to_provider: provider_id(),
                        to_model: ModelId::try_new("deepseek-v4-mini".to_owned()).unwrap(),
                    },
                ),
                event_json(
                    11,
                    "model/switch",
                    json!({
                        "request_id": REQUEST_ID,
                        "turn_id": TURN_ID,
                        "step_id": STEP_ID,
                        "from_provider": "deepseek",
                        "from_model": "deepseek-v4",
                        "to_provider": "deepseek",
                        "to_model": "deepseek-v4-mini",
                    }),
                ),
            ),
            (
                "request/attempt",
                event_record(
                    11,
                    SessionEvent::RequestAttempt {
                        request_id: request_id(),
                        attempt: NonZeroU32::new(1).unwrap(),
                        max_attempts: NonZeroU32::new(4).unwrap(),
                        provider: provider_id(),
                        model: model_id(),
                        api: ApiProtocol::Responses,
                        reasoning: Some(reasoning_level()),
                    },
                ),
                event_json(
                    11,
                    "request/attempt",
                    json!({
                        "request_id": REQUEST_ID,
                        "attempt": 1,
                        "max_attempts": 4,
                        "provider": "deepseek",
                        "model": "deepseek-v4",
                        "api": "responses",
                        "reasoning": "high",
                    }),
                ),
            ),
            (
                "request/retry",
                event_record(
                    12,
                    SessionEvent::RequestRetry {
                        request_id: request_id(),
                        attempt: NonZeroU32::new(2).unwrap(),
                        max_attempts: NonZeroU32::new(4).unwrap(),
                        delay: Duration::from_millis(2000),
                        error: error_summary(),
                    },
                ),
                event_json(
                    12,
                    "request/retry",
                    json!({
                        "request_id": REQUEST_ID,
                        "attempt": 2,
                        "max_attempts": 4,
                        "delay_ms": 2000,
                        "error": error_summary_json(),
                    }),
                ),
            ),
            (
                "request/failed",
                event_record(
                    13,
                    SessionEvent::RequestFailed {
                        request_id: request_id(),
                        turn_id: turn_id(),
                        step_id: step_id(),
                        attempts: NonZeroU32::new(4).unwrap(),
                        error: error_summary(),
                    },
                ),
                event_json(
                    13,
                    "request/failed",
                    json!({
                        "request_id": REQUEST_ID,
                        "turn_id": TURN_ID,
                        "step_id": STEP_ID,
                        "attempts": 4,
                        "error": error_summary_json(),
                    }),
                ),
            ),
            (
                "usage",
                event_record(
                    14,
                    SessionEvent::Usage {
                        request_id: request_id(),
                        attempt: NonZeroU32::new(1).unwrap(),
                        input_tokens: 1000,
                        output_tokens: 200,
                        reasoning_tokens: Some(50),
                        cached_input_tokens: Some(100),
                    },
                ),
                event_json(
                    14,
                    "usage",
                    json!({
                        "request_id": REQUEST_ID,
                        "attempt": 1,
                        "input_tokens": 1000,
                        "output_tokens": 200,
                        "reasoning_tokens": 50,
                        "cached_input_tokens": 100,
                    }),
                ),
            ),
            (
                "usage without optional token counts",
                event_record(
                    15,
                    SessionEvent::Usage {
                        request_id: request_id(),
                        attempt: NonZeroU32::new(1).unwrap(),
                        input_tokens: 0,
                        output_tokens: 0,
                        reasoning_tokens: None,
                        cached_input_tokens: None,
                    },
                ),
                event_json(
                    15,
                    "usage",
                    json!({
                        "request_id": REQUEST_ID,
                        "attempt": 1,
                        "input_tokens": 0,
                        "output_tokens": 0,
                    }),
                ),
            ),
            (
                "response/chain",
                event_record(
                    16,
                    SessionEvent::ResponseChain {
                        chain_id: chain_id(),
                        response_id: response_id(),
                        provider: provider_id(),
                        model: model_id(),
                        api: ApiProtocol::Responses,
                        request_id: request_id(),
                    },
                ),
                event_json(
                    16,
                    "response/chain",
                    json!({
                        "chain_id": CHAIN_ID,
                        "response_id": "resp_1",
                        "provider": "deepseek",
                        "model": "deepseek-v4",
                        "api": "responses",
                        "request_id": REQUEST_ID,
                    }),
                ),
            ),
            (
                "response/chain-reset",
                event_record(
                    17,
                    SessionEvent::ResponseChainReset {
                        reason: ChainResetReason::Compaction,
                        previous_response_id: Some(response_id()),
                    },
                ),
                event_json(
                    17,
                    "response/chain-reset",
                    json!({
                        "reason": "compaction",
                        "previous_response_id": "resp_1",
                    }),
                ),
            ),
            (
                "response/chain-reset without previous id",
                event_record(
                    18,
                    SessionEvent::ResponseChainReset {
                        reason: ChainResetReason::ExpiryRecovery,
                        previous_response_id: None,
                    },
                ),
                event_json(
                    18,
                    "response/chain-reset",
                    json!({"reason": "expiry_recovery"}),
                ),
            ),
        ];
        for (name, record, expected) in cases {
            assert_roundtrip(name, &record, &expected);
        }
    }

    #[test]
    fn tool_program_and_approval_events_golden_json() {
        let mut tool_counts = BTreeMap::new();
        tool_counts.insert(tool_name(), 2);
        let mut program_map = BTreeMap::new();
        program_map.insert("a".to_owned(), ProgramValue::Int(1));
        program_map.insert(
            "b".to_owned(),
            ProgramValue::List(vec![
                ProgramValue::Bool(true),
                ProgramValue::Str("x".to_owned()),
            ]),
        );
        let cases = [
            (
                "tool/call run_code",
                event_record(
                    19,
                    SessionEvent::ToolCall {
                        call_id: call_id("call_1"),
                        turn_id: turn_id(),
                        step_id: step_id(),
                        payload: ToolCallPayload::RunCode(RunCodeArgs {
                            code: "print(1)".to_owned(),
                            timeout: Some(Duration::from_millis(5000)),
                        }),
                    },
                ),
                event_json(
                    19,
                    "tool/call",
                    json!({
                        "call_id": "call_1",
                        "turn_id": TURN_ID,
                        "step_id": STEP_ID,
                        "payload": {
                            "run_code": {"code": "print(1)", "timeout_ms": 5000},
                        },
                    }),
                ),
            ),
            (
                "tool/call run_code without timeout",
                event_record(
                    20,
                    SessionEvent::ToolCall {
                        call_id: call_id("call_1"),
                        turn_id: turn_id(),
                        step_id: step_id(),
                        payload: ToolCallPayload::RunCode(RunCodeArgs {
                            code: "print(1)".to_owned(),
                            timeout: None,
                        }),
                    },
                ),
                event_json(
                    20,
                    "tool/call",
                    json!({
                        "call_id": "call_1",
                        "turn_id": TURN_ID,
                        "step_id": STEP_ID,
                        "payload": {"run_code": {"code": "print(1)"}},
                    }),
                ),
            ),
            (
                "tool/call host tool",
                event_record(
                    21,
                    SessionEvent::ToolCall {
                        call_id: call_id("call_2"),
                        turn_id: turn_id(),
                        step_id: step_id(),
                        payload: ToolCallPayload::HostTool {
                            parent_call_id: call_id("call_1"),
                            call: host_tool_call(),
                        },
                    },
                ),
                event_json(
                    21,
                    "tool/call",
                    json!({
                        "call_id": "call_2",
                        "turn_id": TURN_ID,
                        "step_id": STEP_ID,
                        "payload": {
                            "host_tool": {
                                "parent_call_id": "call_1",
                                "call": host_tool_call_json(),
                            },
                        },
                    }),
                ),
            ),
            (
                "tool/result run_code ok",
                event_record(
                    22,
                    SessionEvent::ToolResult {
                        call_id: call_id("call_1"),
                        outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                            text: "1".to_owned(),
                        }),
                        duration: Duration::from_millis(12),
                    },
                ),
                event_json(
                    22,
                    "tool/result",
                    json!({
                        "call_id": "call_1",
                        "outcome": {"ok": {"run_code": {"text": "1"}}},
                        "duration_ms": 12,
                    }),
                ),
            ),
            (
                "tool/result host tool ok",
                event_record(
                    23,
                    SessionEvent::ToolResult {
                        call_id: call_id("call_2"),
                        outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(host_tool_output())),
                        duration: Duration::from_millis(3),
                    },
                ),
                event_json(
                    23,
                    "tool/result",
                    json!({
                        "call_id": "call_2",
                        "outcome": {"ok": {"host_tool": host_tool_output_json()}},
                        "duration_ms": 3,
                    }),
                ),
            ),
            (
                "tool/result cancelled",
                event_record(
                    24,
                    SessionEvent::ToolResult {
                        call_id: call_id("call_3"),
                        outcome: ToolOutcome::Err(ToolError::Cancelled),
                        duration: Duration::from_millis(0),
                    },
                ),
                event_json(
                    24,
                    "tool/result",
                    json!({
                        "call_id": "call_3",
                        "outcome": {"err": {"code": "CANCELLED", "message": "cancelled"}},
                        "duration_ms": 0,
                    }),
                ),
            ),
            (
                "tool/result validation error",
                event_record(
                    25,
                    SessionEvent::ToolResult {
                        call_id: call_id("call_4"),
                        outcome: ToolOutcome::Err(ToolError::Validation {
                            message: "bad input".to_owned(),
                        }),
                        duration: Duration::from_millis(1),
                    },
                ),
                event_json(
                    25,
                    "tool/result",
                    json!({
                        "call_id": "call_4",
                        "outcome": {"err": {"code": "VALIDATION", "message": "bad input"}},
                        "duration_ms": 1,
                    }),
                ),
            ),
            (
                "program/start",
                event_record(
                    26,
                    SessionEvent::ProgramStart {
                        call_id: call_id("call_1"),
                        code: "print(1)".to_owned(),
                        timeout: Duration::from_millis(300_000),
                    },
                ),
                event_json(
                    26,
                    "program/start",
                    json!({
                        "call_id": "call_1",
                        "code": "print(1)",
                        "timeout_ms": 300_000,
                    }),
                ),
            ),
            (
                "program/output stdout",
                event_record(
                    27,
                    SessionEvent::ProgramOutput {
                        call_id: call_id("call_1"),
                        stream: OutputStream::Stdout,
                        text: "1\n".to_owned(),
                    },
                ),
                event_json(
                    27,
                    "program/output",
                    json!({"call_id": "call_1", "stream": "stdout", "text": "1\n"}),
                ),
            ),
            (
                "program/output stderr",
                event_record(
                    28,
                    SessionEvent::ProgramOutput {
                        call_id: call_id("call_1"),
                        stream: OutputStream::Stderr,
                        text: "warn\n".to_owned(),
                    },
                ),
                event_json(
                    28,
                    "program/output",
                    json!({"call_id": "call_1", "stream": "stderr", "text": "warn\n"}),
                ),
            ),
            (
                "program/end ok int",
                event_record(
                    29,
                    SessionEvent::ProgramEnd {
                        call_id: call_id("call_1"),
                        outcome: ProgramOutcome::Ok {
                            value: Some(ProgramValue::Int(7)),
                        },
                        duration: Duration::from_millis(15),
                    },
                ),
                event_json(
                    29,
                    "program/end",
                    json!({
                        "call_id": "call_1",
                        "outcome": {"kind": "ok", "value": 7},
                        "duration_ms": 15,
                    }),
                ),
            ),
            (
                "program/end ok none",
                event_record(
                    30,
                    SessionEvent::ProgramEnd {
                        call_id: call_id("call_1"),
                        outcome: ProgramOutcome::Ok { value: None },
                        duration: Duration::from_millis(2),
                    },
                ),
                event_json(
                    30,
                    "program/end",
                    json!({
                        "call_id": "call_1",
                        "outcome": {"kind": "ok", "value": null},
                        "duration_ms": 2,
                    }),
                ),
            ),
            (
                "program/end ok map",
                event_record(
                    31,
                    SessionEvent::ProgramEnd {
                        call_id: call_id("call_1"),
                        outcome: ProgramOutcome::Ok {
                            value: Some(ProgramValue::Map(program_map)),
                        },
                        duration: Duration::from_millis(4),
                    },
                ),
                event_json(
                    31,
                    "program/end",
                    json!({
                        "call_id": "call_1",
                        "outcome": {"kind": "ok", "value": {"a": 1, "b": [true, "x"]}},
                        "duration_ms": 4,
                    }),
                ),
            ),
            (
                "program/end error",
                event_record(
                    32,
                    SessionEvent::ProgramEnd {
                        call_id: call_id("call_1"),
                        outcome: ProgramOutcome::Error {
                            message: "boom".to_owned(),
                        },
                        duration: Duration::from_millis(5),
                    },
                ),
                event_json(
                    32,
                    "program/end",
                    json!({
                        "call_id": "call_1",
                        "outcome": {"kind": "error", "message": "boom"},
                        "duration_ms": 5,
                    }),
                ),
            ),
            (
                "program/end timeout",
                event_record(
                    33,
                    SessionEvent::ProgramEnd {
                        call_id: call_id("call_1"),
                        outcome: ProgramOutcome::Timeout,
                        duration: Duration::from_millis(300_000),
                    },
                ),
                event_json(
                    33,
                    "program/end",
                    json!({
                        "call_id": "call_1",
                        "outcome": {"kind": "timeout"},
                        "duration_ms": 300_000,
                    }),
                ),
            ),
            (
                "program/end abort",
                event_record(
                    34,
                    SessionEvent::ProgramEnd {
                        call_id: call_id("call_1"),
                        outcome: ProgramOutcome::Abort,
                        duration: Duration::from_millis(6),
                    },
                ),
                event_json(
                    34,
                    "program/end",
                    json!({
                        "call_id": "call_1",
                        "outcome": {"kind": "abort"},
                        "duration_ms": 6,
                    }),
                ),
            ),
            (
                "program/end output_limit",
                event_record(
                    35,
                    SessionEvent::ProgramEnd {
                        call_id: call_id("call_1"),
                        outcome: ProgramOutcome::OutputLimit,
                        duration: Duration::from_millis(7),
                    },
                ),
                event_json(
                    35,
                    "program/end",
                    json!({
                        "call_id": "call_1",
                        "outcome": {"kind": "output_limit"},
                        "duration_ms": 7,
                    }),
                ),
            ),
            (
                "program/end worker_exit with code",
                event_record(
                    36,
                    SessionEvent::ProgramEnd {
                        call_id: call_id("call_1"),
                        outcome: ProgramOutcome::WorkerExit { exit_code: Some(1) },
                        duration: Duration::from_millis(8),
                    },
                ),
                event_json(
                    36,
                    "program/end",
                    json!({
                        "call_id": "call_1",
                        "outcome": {"kind": "worker_exit", "exit_code": 1},
                        "duration_ms": 8,
                    }),
                ),
            ),
            (
                "program/end worker_exit without code",
                event_record(
                    37,
                    SessionEvent::ProgramEnd {
                        call_id: call_id("call_1"),
                        outcome: ProgramOutcome::WorkerExit { exit_code: None },
                        duration: Duration::from_millis(9),
                    },
                ),
                event_json(
                    37,
                    "program/end",
                    json!({
                        "call_id": "call_1",
                        "outcome": {"kind": "worker_exit"},
                        "duration_ms": 9,
                    }),
                ),
            ),
            (
                "runtime/reset",
                event_record(
                    38,
                    SessionEvent::RuntimeReset {
                        reason: ResetReason::AppRestart,
                    },
                ),
                event_json(38, "runtime/reset", json!({"reason": "app_restart"})),
            ),
            (
                "block/completed",
                event_record(
                    39,
                    SessionEvent::BlockCompleted {
                        block_id: BlockId::new(2),
                        first_seq: Seq(4),
                        last_seq: Seq(9),
                        chars: 512,
                        tool_results: 2,
                        tools: tool_counts,
                        preview: "read src/lib.rs".to_owned(),
                    },
                ),
                event_json(
                    39,
                    "block/completed",
                    json!({
                        "block_id": "block 2",
                        "first_seq": 4,
                        "last_seq": 9,
                        "chars": 512,
                        "tool_results": 2,
                        "tools": {"fs.read": 2},
                        "preview": "read src/lib.rs",
                    }),
                ),
            ),
            (
                "approval/requested",
                event_record(
                    40,
                    SessionEvent::ApprovalRequested {
                        approval_id: approval_id(),
                        call_id: call_id("call_2"),
                        call: host_tool_call(),
                        grant_key: SessionGrantKey::OutsideWorkspaceRead {
                            tool: tool_name(),
                            canonical_path: PathBuf::from("/tmp/outside.txt"),
                        },
                        reason: Some("run tests".to_owned()),
                    },
                ),
                event_json(
                    40,
                    "approval/requested",
                    json!({
                        "approval_id": APPROVAL_ID,
                        "call_id": "call_2",
                        "call": host_tool_call_json(),
                        "grant_key": {
                            "kind": "outside_workspace_read",
                            "tool": "fs.read",
                            "canonical_path": "/tmp/outside.txt",
                        },
                        "reason": "run tests",
                    }),
                ),
            ),
            (
                "approval/requested without reason",
                event_record(
                    41,
                    SessionEvent::ApprovalRequested {
                        approval_id: approval_id(),
                        call_id: call_id("call_2"),
                        call: host_tool_call(),
                        grant_key: SessionGrantKey::ShellExec {
                            command: "cargo test".to_owned(),
                            resolved_cwd: PathBuf::from("/home/user/project"),
                        },
                        reason: None,
                    },
                ),
                event_json(
                    41,
                    "approval/requested",
                    json!({
                        "approval_id": APPROVAL_ID,
                        "call_id": "call_2",
                        "call": host_tool_call_json(),
                        "grant_key": {
                            "kind": "shell_exec",
                            "command": "cargo test",
                            "resolved_cwd": "/home/user/project",
                        },
                    }),
                ),
            ),
            (
                "approval/decided",
                event_record(
                    42,
                    SessionEvent::ApprovalDecided {
                        approval_id: approval_id(),
                        decision: ApprovalDecision::Session,
                        decided_by: ApprovalActor::User,
                    },
                ),
                event_json(
                    42,
                    "approval/decided",
                    json!({
                        "approval_id": APPROVAL_ID,
                        "decision": "session",
                        "decided_by": "user",
                    }),
                ),
            ),
        ];
        for (name, record, expected) in cases {
            assert_roundtrip(name, &record, &expected);
        }
    }

    #[test]
    fn compaction_events_golden_json() {
        let cases = [
            (
                "compaction/reminder",
                event_record(
                    43,
                    SessionEvent::CompactionReminder {
                        tier: ReminderTier::Hard,
                        message: "Compact now".to_owned(),
                        input_tokens: 500_000,
                        effective_input_tokens: 869_952,
                        images: ImageAggregate {
                            count: 1,
                            bytes: 4321,
                        },
                        compactable: CompactableAggregate {
                            span: Some(block_range(0, 2)),
                            count: 3,
                            chars: 1234,
                            tool_results: 4,
                        },
                        summaries: SummaryAggregate { count: 0, chars: 0 },
                    },
                ),
                event_json(
                    43,
                    "compaction/reminder",
                    json!({
                        "tier": "hard",
                        "message": "Compact now",
                        "input_tokens": 500_000,
                        "effective_input_tokens": 869_952,
                        "images": {"count": 1, "bytes": 4321},
                        "compactable": {
                            "span": {"from": "block 0", "to": "block 2"},
                            "count": 3,
                            "chars": 1234,
                            "tool_results": 4,
                        },
                        "summaries": {"count": 0, "chars": 0},
                    }),
                ),
            ),
            (
                "compaction/start",
                event_record(
                    44,
                    SessionEvent::CompactionStart {
                        compaction_id: compaction_id(),
                        trigger: CompactionTrigger::ModelBlocks,
                    },
                ),
                event_json(
                    44,
                    "compaction/start",
                    json!({
                        "compaction_id": COMPACTION_ID,
                        "trigger": "model_blocks",
                    }),
                ),
            ),
            (
                "compaction/prune tool results dropped",
                event_record(
                    45,
                    SessionEvent::CompactionPrune {
                        compaction_id: compaction_id(),
                        target_seq: Seq(5),
                        action: PruneAction::ToolResultsDropped {
                            block_id: BlockId::new(1),
                            replacement_text: "[block 1 · tool result dropped]".to_owned(),
                        },
                    },
                ),
                event_json(
                    45,
                    "compaction/prune",
                    json!({
                        "compaction_id": COMPACTION_ID,
                        "target_seq": 5,
                        "action": {
                            "kind": "tool_results_dropped",
                            "block_id": "block 1",
                            "replacement_text": "[block 1 · tool result dropped]",
                        },
                    }),
                ),
            ),
            (
                "compaction/prune images dropped",
                event_record(
                    46,
                    SessionEvent::CompactionPrune {
                        compaction_id: compaction_id(),
                        target_seq: Seq(2),
                        action: PruneAction::ImagesDropped {
                            replacement: vec![UserContentPart::Text {
                                text: "[image omitted]".to_owned(),
                            }],
                        },
                    },
                ),
                event_json(
                    46,
                    "compaction/prune",
                    json!({
                        "compaction_id": COMPACTION_ID,
                        "target_seq": 2,
                        "action": {
                            "kind": "images_dropped",
                            "replacement": [{"type": "text", "text": "[image omitted]"}],
                        },
                    }),
                ),
            ),
            (
                "compaction/summary",
                event_record(
                    47,
                    SessionEvent::CompactionSummary {
                        compaction_id: compaction_id(),
                        block_range: block_range(0, 3),
                        anchor_seq: Seq(0),
                        shadowed_seqs: vec![Seq(0), Seq(1), Seq(2)],
                        text: "summary".to_owned(),
                        chars: 7,
                        chars_freed: Some(100),
                        model: Some(model_id()),
                    },
                ),
                event_json(
                    47,
                    "compaction/summary",
                    json!({
                        "compaction_id": COMPACTION_ID,
                        "block_range": {"from": "block 0", "to": "block 3"},
                        "anchor_seq": 0,
                        "shadowed_seqs": [0, 1, 2],
                        "text": "summary",
                        "chars": 7,
                        "chars_freed": 100,
                        "model": "deepseek-v4",
                    }),
                ),
            ),
            (
                "compaction/summary minimal",
                event_record(
                    48,
                    SessionEvent::CompactionSummary {
                        compaction_id: compaction_id(),
                        block_range: block_range(2, 2),
                        anchor_seq: Seq(8),
                        shadowed_seqs: Vec::new(),
                        text: "short".to_owned(),
                        chars: 5,
                        chars_freed: None,
                        model: None,
                    },
                ),
                event_json(
                    48,
                    "compaction/summary",
                    json!({
                        "compaction_id": COMPACTION_ID,
                        "block_range": {"from": "block 2", "to": "block 2"},
                        "anchor_seq": 8,
                        "shadowed_seqs": [],
                        "text": "short",
                        "chars": 5,
                    }),
                ),
            ),
            (
                "compaction/violation",
                event_record(
                    49,
                    SessionEvent::CompactionViolation {
                        step_id: step_id(),
                        reason: ViolationReason::NoCompaction,
                    },
                ),
                event_json(
                    49,
                    "compaction/violation",
                    json!({"step_id": STEP_ID, "reason": "no_compaction"}),
                ),
            ),
            (
                "compaction/end ok",
                event_record(
                    50,
                    SessionEvent::CompactionEnd {
                        compaction_id: compaction_id(),
                        status: CompactionStatus::Ok,
                    },
                ),
                event_json(
                    50,
                    "compaction/end",
                    json!({"compaction_id": COMPACTION_ID, "status": "ok"}),
                ),
            ),
            (
                "compaction/end failed",
                event_record(
                    51,
                    SessionEvent::CompactionEnd {
                        compaction_id: compaction_id(),
                        status: CompactionStatus::Failed {
                            error: "boom".to_owned(),
                        },
                    },
                ),
                event_json(
                    51,
                    "compaction/end",
                    json!({
                        "compaction_id": COMPACTION_ID,
                        "status": "failed",
                        "error": "boom",
                    }),
                ),
            ),
            (
                "compaction/end cancelled",
                event_record(
                    52,
                    SessionEvent::CompactionEnd {
                        compaction_id: compaction_id(),
                        status: CompactionStatus::Cancelled,
                    },
                ),
                event_json(
                    52,
                    "compaction/end",
                    json!({"compaction_id": COMPACTION_ID, "status": "cancelled"}),
                ),
            ),
        ];
        for (name, record, expected) in cases {
            assert_roundtrip(name, &record, &expected);
        }
    }

    #[test]
    fn session_renamed_event_golden_json_roundtrips() {
        let record = event_record(
            55,
            SessionEvent::SessionRenamed {
                title: "Release checklist".to_owned(),
            },
        );
        let expected = event_json(55, "session/renamed", json!({"title": "Release checklist"}));
        assert_roundtrip("session/renamed", &record, &expected);
    }

    #[test]
    fn diagnostic_and_unknown_events_golden_json() {
        let error_event = event_record(
            53,
            SessionEvent::Diagnostic(SessionDiagnostic::Error(DiagnosticError::Store {
                message: "disk full".to_owned(),
            })),
        );
        let expected_error = event_json(
            53,
            "diagnostic/error",
            json!({"kind": "store", "message": "disk full"}),
        );
        assert_roundtrip("diagnostic/error", &error_event, &expected_error);
        let LogRecord::Event(error_envelope) = &error_event else {
            panic!("diagnostic event must use the event variant");
        };
        assert_eq!(
            error_envelope.event.event_type(),
            "diagnostic/error",
            "diagnostic error event type"
        );

        let warning_event = event_record(
            54,
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::ContextWindowBelowBaseline {
                    context_window: 500_000,
                    baseline: 1_000_000,
                },
            )),
        );
        let expected_warning = event_json(
            54,
            "diagnostic/warning",
            json!({
                "kind": "context_window_below_baseline",
                "context_window": 500_000,
                "baseline": 1_000_000,
            }),
        );
        assert_roundtrip("diagnostic/warning", &warning_event, &expected_warning);
        let LogRecord::Event(warning_envelope) = &warning_event else {
            panic!("diagnostic event must use the event variant");
        };
        assert_eq!(
            warning_envelope.event.event_type(),
            "diagnostic/warning",
            "diagnostic warning event type"
        );

        let data = json!({"x": 1, "nested": {"list": [true, null]}});
        let unknown_event = event_record(
            55,
            SessionEvent::Unknown {
                event_type: "future/event".to_owned(),
                data: data.clone(),
            },
        );
        let expected_unknown = event_json(55, "future/event", data.clone());
        assert_roundtrip("unknown event type", &unknown_event, &expected_unknown);
        let LogRecord::Event(unknown_envelope) = &unknown_event else {
            panic!("unknown event must use the event variant");
        };
        assert_eq!(
            unknown_envelope.event.event_type(),
            "future/event",
            "unknown event type string is preserved"
        );
        match &unknown_envelope.event {
            SessionEvent::Unknown {
                event_type,
                data: preserved,
            } => {
                assert_eq!(event_type, "future/event", "unknown type stored on variant");
                assert_eq!(preserved, &data, "unknown data payload is preserved");
            }
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    #[test]
    fn unknown_extra_fields_are_preserved() {
        let raw_event = json!({
            "kind": "event",
            "seq": 7,
            "ts": TS,
            "type": "turn/start",
            "data": {"turn_id": TURN_ID, "future_data_field": {"nested": [1, 2, 3]}},
            "future_envelope_field": "keep me",
        });
        let record: LogRecord = serde_json::from_value(raw_event.clone()).unwrap();
        let LogRecord::Event(envelope) = &record else {
            panic!("record must deserialize to an event");
        };
        assert_eq!(
            envelope.unknown_fields().get("future_envelope_field"),
            Some(&json!("keep me")),
            "unknown envelope field is retained"
        );
        assert_eq!(
            envelope.unknown_data_fields().get("future_data_field"),
            Some(&json!({"nested": [1, 2, 3]})),
            "unknown data field is retained"
        );
        assert_eq!(
            serde_json::to_value(&record).unwrap(),
            raw_event,
            "unknown event fields round-trip"
        );

        let raw_header = json!({
            "kind": "header",
            "format": 1,
            "session_id": SESSION_ID,
            "created_at": TS,
            "workspace": "/home/user/project",
            "app_version": "0.0.0",
            "future_header_field": 42,
        });
        let record: LogRecord = serde_json::from_value(raw_header.clone()).unwrap();
        let LogRecord::Header(header) = &record else {
            panic!("record must deserialize to a header");
        };
        assert_eq!(
            header.unknown_fields().get("future_header_field"),
            Some(&json!(42)),
            "unknown header field is retained"
        );
        assert_eq!(
            serde_json::to_value(&record).unwrap(),
            raw_header,
            "unknown header field round-trips"
        );

        let raw_null = json!({
            "kind": "event",
            "seq": 8,
            "ts": TS,
            "type": "assistant/message",
            "data": {
                "turn_id": TURN_ID,
                "step_id": STEP_ID,
                "content": [],
                "provider_items": [],
                "finish_reason": null,
            },
        });
        let record: LogRecord = serde_json::from_value(raw_null.clone()).unwrap();
        assert_eq!(
            serde_json::to_value(&record).unwrap(),
            raw_null,
            "explicit null optional field round-trips"
        );
    }

    fn assert_rejected(name: &str, value: Value) {
        assert!(
            serde_json::from_value::<LogRecord>(value).is_err(),
            "{name} must be rejected"
        );
    }

    #[test]
    fn strict_deserialization_rejects_incomplete_or_invalid_records() {
        assert_rejected(
            "compaction/summary without block_range",
            event_json(
                0,
                "compaction/summary",
                json!({
                    "compaction_id": COMPACTION_ID,
                    "anchor_seq": 0,
                    "shadowed_seqs": [],
                    "text": "summary",
                    "chars": 7,
                }),
            ),
        );
        assert_rejected(
            "compaction/summary with null block_range",
            event_json(
                0,
                "compaction/summary",
                json!({
                    "compaction_id": COMPACTION_ID,
                    "block_range": null,
                    "anchor_seq": 0,
                    "shadowed_seqs": [],
                    "text": "summary",
                    "chars": 7,
                }),
            ),
        );
        assert_rejected(
            "compaction/summary with reversed block_range",
            event_json(
                0,
                "compaction/summary",
                json!({
                    "compaction_id": COMPACTION_ID,
                    "block_range": {"from": "block 3", "to": "block 0"},
                    "anchor_seq": 0,
                    "shadowed_seqs": [],
                    "text": "summary",
                    "chars": 7,
                }),
            ),
        );
        assert_rejected(
            "compaction/summary without compaction_id",
            event_json(
                0,
                "compaction/summary",
                json!({
                    "block_range": {"from": "block 0", "to": "block 1"},
                    "anchor_seq": 0,
                    "shadowed_seqs": [],
                    "text": "summary",
                    "chars": 7,
                }),
            ),
        );
        assert_rejected(
            "envelope without seq",
            json!({"kind": "event", "ts": TS, "type": "turn/start", "data": {"turn_id": TURN_ID}}),
        );
        assert_rejected(
            "envelope without ts",
            json!({"kind": "event", "seq": 0, "type": "turn/start", "data": {"turn_id": TURN_ID}}),
        );
        assert_rejected(
            "envelope without type",
            json!({"kind": "event", "seq": 0, "ts": TS, "data": {"turn_id": TURN_ID}}),
        );
        assert_rejected(
            "envelope without data",
            json!({"kind": "event", "seq": 0, "ts": TS, "type": "turn/start"}),
        );
        assert_rejected(
            "negative seq",
            json!({"kind": "event", "seq": -1, "ts": TS, "type": "turn/start", "data": {"turn_id": TURN_ID}}),
        );
        assert_rejected(
            "string seq",
            json!({"kind": "event", "seq": "0", "ts": TS, "type": "turn/start", "data": {"turn_id": TURN_ID}}),
        );
        assert_rejected(
            "fractional seq",
            json!({"kind": "event", "seq": 1.5, "ts": TS, "type": "turn/start", "data": {"turn_id": TURN_ID}}),
        );
        assert_rejected(
            "invalid timestamp",
            json!({"kind": "event", "seq": 0, "ts": "not-a-timestamp", "type": "turn/start", "data": {"turn_id": TURN_ID}}),
        );
        assert_rejected(
            "header format zero",
            json!({
                "kind": "header",
                "format": 0,
                "session_id": SESSION_ID,
                "created_at": TS,
                "workspace": "/home/user/project",
                "app_version": "0.0.0",
            }),
        );
        assert_rejected(
            "header without app_version",
            json!({
                "kind": "header",
                "format": 1,
                "session_id": SESSION_ID,
                "created_at": TS,
                "workspace": "/home/user/project",
            }),
        );
        assert_rejected(
            "unknown record kind",
            json!({"kind": "mystery", "seq": 0, "ts": TS, "type": "turn/start", "data": {}}),
        );
        assert_rejected(
            "unknown turn end reason",
            event_json(
                0,
                "turn/end",
                json!({"turn_id": TURN_ID, "reason": "bogus"}),
            ),
        );
        assert_rejected(
            "unknown reset reason",
            event_json(0, "runtime/reset", json!({"reason": "bogus"})),
        );
        assert_rejected(
            "negative usage token count",
            event_json(
                0,
                "usage",
                json!({
                    "request_id": REQUEST_ID,
                    "attempt": 1,
                    "input_tokens": -1,
                    "output_tokens": 0,
                }),
            ),
        );
        assert_rejected(
            "string usage token count",
            event_json(
                0,
                "usage",
                json!({
                    "request_id": REQUEST_ID,
                    "attempt": 1,
                    "input_tokens": "1000",
                    "output_tokens": 0,
                }),
            ),
        );
        assert_rejected(
            "failed compaction status without error",
            event_json(
                0,
                "compaction/end",
                json!({"compaction_id": COMPACTION_ID, "status": "failed"}),
            ),
        );
        assert_rejected(
            "unknown compaction status",
            event_json(
                0,
                "compaction/end",
                json!({"compaction_id": COMPACTION_ID, "status": "bogus"}),
            ),
        );
        assert_rejected(
            "wrong turn_id type",
            event_json(0, "turn/start", json!({"turn_id": 42})),
        );
        assert_rejected(
            "missing turn/start data field",
            event_json(0, "turn/start", json!({})),
        );
        assert_rejected(
            "diagnostic/error without message",
            event_json(0, "diagnostic/error", json!({"kind": "store"})),
        );
        let duplicate = r#"{"kind":"event","seq":0,"seq":1,"ts":"2026-01-02T03:04:05.006Z","type":"turn/start","data":{"turn_id":"0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c12"}}"#;
        assert!(
            serde_json::from_str::<LogRecord>(duplicate).is_err(),
            "duplicate seq must be rejected"
        );
    }

    #[test]
    fn usage_preserves_exact_u64_tokens() {
        let record = event_record(
            5,
            SessionEvent::Usage {
                request_id: request_id(),
                attempt: NonZeroU32::new(1).unwrap(),
                input_tokens: u64::MAX,
                output_tokens: 0,
                reasoning_tokens: Some(u64::MAX),
                cached_input_tokens: Some(0),
            },
        );
        let expected = event_json(
            5,
            "usage",
            json!({
                "request_id": REQUEST_ID,
                "attempt": 1,
                "input_tokens": u64::MAX,
                "output_tokens": 0,
                "reasoning_tokens": u64::MAX,
                "cached_input_tokens": 0,
            }),
        );
        assert_roundtrip("usage exact u64", &record, &expected);
        let text = serde_json::to_string(&record).unwrap();
        assert!(
            text.contains("18446744073709551615"),
            "u64 token counts must serialize as exact integers"
        );
        let LogRecord::Event(envelope) = &record else {
            panic!("usage event must use the event variant");
        };
        let SessionEvent::Usage {
            input_tokens,
            reasoning_tokens,
            ..
        } = &envelope.event
        else {
            panic!("expected usage event");
        };
        assert_eq!(*input_tokens, u64::MAX, "input token count is exact");
        assert_eq!(
            *reasoning_tokens,
            Some(u64::MAX),
            "reasoning token count is exact"
        );
    }

    #[test]
    fn seq_is_zero_based_and_typed() {
        let record = event_record(0, SessionEvent::TurnStart { turn_id: turn_id() });
        let serialized = serde_json::to_value(&record).unwrap();
        assert_eq!(serialized["seq"], json!(0), "first event seq is zero");
        let max_record = event_record(u64::MAX, SessionEvent::TurnStart { turn_id: turn_id() });
        assert_eq!(
            serde_json::to_value(&max_record).unwrap()["seq"],
            json!(u64::MAX),
            "seq preserves the full u64 range"
        );
        assert!(
            serde_json::from_value::<LogRecord>(event_json(
                0,
                "turn/start",
                json!({"turn_id": TURN_ID}),
            ))
            .is_ok(),
            "zero-based seq is accepted"
        );
    }

    #[test]
    fn event_enum_wire_names() {
        let turn_end = [
            (TurnEndReason::Complete, "complete"),
            (TurnEndReason::Cancelled, "cancelled"),
            (TurnEndReason::Limit, "limit"),
            (TurnEndReason::Error, "error"),
            (TurnEndReason::Interrupted, "interrupted"),
        ];
        for (value, expected) in turn_end {
            assert_eq!(
                serde_json::to_value(value).unwrap(),
                json!(expected),
                "turn end reason {expected}"
            );
            assert_eq!(
                serde_json::from_value::<TurnEndReason>(json!(expected)).unwrap(),
                value,
                "turn end reason {expected}"
            );
        }
        let chain_reset = [
            (ChainResetReason::Compaction, "compaction"),
            (ChainResetReason::HistoryEdit, "history_edit"),
            (ChainResetReason::ModelChange, "model_change"),
            (ChainResetReason::ProviderChange, "provider_change"),
            (ChainResetReason::ProtocolChange, "protocol_change"),
            (
                ChainResetReason::ResponseStateChange,
                "response_state_change",
            ),
            (ChainResetReason::SystemPromptChange, "system_prompt_change"),
            (ChainResetReason::ToolsChange, "tools_change"),
            (ChainResetReason::ManualReset, "manual_reset"),
            (ChainResetReason::StateUnavailable, "state_unavailable"),
            (ChainResetReason::ExpiryRecovery, "expiry_recovery"),
            (
                ChainResetReason::StatefulUnsupported,
                "stateful_unsupported",
            ),
            (
                ChainResetReason::StatefulProbeIgnored,
                "stateful_probe_ignored",
            ),
        ];
        for (value, expected) in chain_reset {
            assert_eq!(
                serde_json::to_value(value).unwrap(),
                json!(expected),
                "chain reset reason {expected}"
            );
            assert_eq!(
                serde_json::from_value::<ChainResetReason>(json!(expected)).unwrap(),
                value,
                "chain reset reason {expected}"
            );
        }
        let triggers = [
            (CompactionTrigger::ModelBlocks, "model_blocks"),
            (CompactionTrigger::Threshold, "threshold"),
            (CompactionTrigger::Overflow, "overflow"),
            (CompactionTrigger::ManualComplete, "manual_complete"),
        ];
        for (value, expected) in triggers {
            assert_eq!(
                serde_json::to_value(value).unwrap(),
                json!(expected),
                "compaction trigger {expected}"
            );
        }
        let streams = [
            (OutputStream::Stdout, "stdout"),
            (OutputStream::Stderr, "stderr"),
        ];
        for (value, expected) in streams {
            assert_eq!(
                serde_json::to_value(value).unwrap(),
                json!(expected),
                "output stream {expected}"
            );
        }
        let resets = [
            (ResetReason::Stop, "stop"),
            (ResetReason::Timeout, "timeout"),
            (ResetReason::OutputLimit, "output_limit"),
            (ResetReason::ToolCallLimit, "tool_call_limit"),
            (ResetReason::WorkerExit, "worker_exit"),
            (ResetReason::IdleEviction, "idle_eviction"),
            (ResetReason::ToolSetChange, "tool_set_change"),
            (ResetReason::AppRestart, "app_restart"),
        ];
        for (value, expected) in resets {
            assert_eq!(
                serde_json::to_value(value).unwrap(),
                json!(expected),
                "reset reason {expected}"
            );
        }
        let tiers = [
            (ReminderTier::Soft, "soft"),
            (ReminderTier::Hard, "hard"),
            (ReminderTier::Enforced, "enforced"),
        ];
        for (value, expected) in tiers {
            assert_eq!(
                serde_json::to_value(value).unwrap(),
                json!(expected),
                "reminder tier {expected}"
            );
        }
        let violations = [
            (ViolationReason::NoCompaction, "no_compaction"),
            (ViolationReason::InvalidCompaction, "invalid_compaction"),
        ];
        for (value, expected) in violations {
            assert_eq!(
                serde_json::to_value(value).unwrap(),
                json!(expected),
                "violation reason {expected}"
            );
        }
        let actors = [
            (ApprovalActor::User, "user"),
            (ApprovalActor::Policy, "policy"),
            (ApprovalActor::Cancelled, "cancelled"),
        ];
        for (value, expected) in actors {
            assert_eq!(
                serde_json::to_value(value).unwrap(),
                json!(expected),
                "approval actor {expected}"
            );
        }
        assert_eq!(
            serde_json::to_value(CompactionStatus::Ok).unwrap(),
            json!({"status": "ok"}),
            "compaction status ok"
        );
        assert_eq!(
            serde_json::to_value(CompactionStatus::Cancelled).unwrap(),
            json!({"status": "cancelled"}),
            "compaction status cancelled"
        );
        assert_eq!(
            serde_json::to_value(CompactionStatus::Failed {
                error: "boom".to_owned(),
            })
            .unwrap(),
            json!({"status": "failed", "error": "boom"}),
            "compaction status failed"
        );
    }

    #[test]
    fn submillisecond_timestamps_normalize_to_exact_milliseconds() {
        let sub_ms: Timestamp = "2026-01-02T03:04:05.006789123Z".parse().unwrap();
        let normalized: Timestamp = "2026-01-02T03:04:05.006Z".parse().unwrap();
        assert_ne!(
            sub_ms, normalized,
            "fixture carries sub-millisecond precision"
        );

        let header = SessionHeader::new(
            session_id(),
            sub_ms,
            PathBuf::from("/home/user/project"),
            "0.0.0",
        );
        assert_eq!(
            header.created_at, normalized,
            "header construction floors to exact milliseconds"
        );
        let header_record = LogRecord::Header(header);
        let expected_header = json!({
            "kind": "header",
            "format": 1,
            "session_id": SESSION_ID,
            "created_at": "2026-01-02T03:04:05.006Z",
            "workspace": "/home/user/project",
            "app_version": "0.0.0",
        });
        assert_roundtrip("normalized header", &header_record, &expected_header);

        let envelope = EventEnvelope::new(
            Seq(0),
            sub_ms,
            SessionEvent::TurnStart { turn_id: turn_id() },
        );
        assert_eq!(
            envelope.ts, normalized,
            "envelope construction floors to exact milliseconds"
        );
        let event_record = LogRecord::Event(envelope);
        let expected_event = event_json(0, "turn/start", json!({"turn_id": TURN_ID}));
        assert_roundtrip("normalized event", &event_record, &expected_event);

        let raw_header = json!({
            "kind": "header",
            "format": 1,
            "session_id": SESSION_ID,
            "created_at": "2026-01-02T04:04:05.006789123+01:00",
            "workspace": "/home/user/project",
            "app_version": "0.0.0",
        });
        let parsed: LogRecord = serde_json::from_value(raw_header).unwrap();
        assert_eq!(
            serde_json::to_value(&parsed).unwrap(),
            expected_header,
            "deserialized header normalizes offset and sub-millisecond input"
        );

        let raw_event = json!({
            "kind": "event",
            "seq": 0,
            "ts": "2026-01-02T04:04:05.006789123+01:00",
            "type": "turn/start",
            "data": {"turn_id": TURN_ID},
        });
        let parsed: LogRecord = serde_json::from_value(raw_event).unwrap();
        assert_eq!(
            serde_json::to_value(&parsed).unwrap(),
            expected_event,
            "deserialized event normalizes offset and sub-millisecond input"
        );

        let mut header = SessionHeader::new(
            session_id(),
            fixed_timestamp(),
            PathBuf::from("/home/user/project"),
            "0.0.0",
        );
        header.created_at = sub_ms;
        assert_eq!(
            serde_json::to_value(LogRecord::Header(header)).unwrap()["created_at"],
            json!("2026-01-02T03:04:05.006Z"),
            "header serialization always emits normalized milliseconds"
        );
        let mut envelope = EventEnvelope::new(
            Seq(0),
            fixed_timestamp(),
            SessionEvent::TurnStart { turn_id: turn_id() },
        );
        envelope.ts = sub_ms;
        assert_eq!(
            serde_json::to_value(LogRecord::Event(envelope)).unwrap()["ts"],
            json!("2026-01-02T03:04:05.006Z"),
            "envelope serialization always emits normalized milliseconds"
        );

        let whole_second: Timestamp = "2026-01-02T03:04:05Z".parse().unwrap();
        let envelope = EventEnvelope::new(
            Seq(0),
            whole_second,
            SessionEvent::TurnStart { turn_id: turn_id() },
        );
        assert_eq!(
            serde_json::to_value(LogRecord::Event(envelope)).unwrap()["ts"],
            json!("2026-01-02T03:04:05.000Z"),
            "whole-second event timestamps keep exactly three fractional digits"
        );
    }
}
