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
    Sha256Digest, SkillSuggestionId, StepId, SwarmPostId, ToolName, TurnId, UserMessageRef,
};
use crate::llm::{FinishReason, ProviderErrorSummary, RequestProtocol, UsageStats};
use crate::memory::{
    MemoryManifest, MemoryReminder, MemorySessionCommit, MemorySessionRejected,
    MemorySessionSnapshot,
};
use crate::policy::{ApprovalDecision, PermissionMode, SessionGrantKey};
use crate::skills::{SkillDescription, SkillName};
use crate::source::SourceState;
use crate::subagent::{
    DataPayloadRef, SubagentLineage, SubagentName, SubagentSeed, SubagentStatus, SwarmAuthor,
    SwarmMention, WorktreeDiffSummary,
};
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
    /// Subagent lineage metadata when this session is a child of a root tree (ADR 0049).
    lineage: Option<SubagentLineage>,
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
            lineage: None,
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

    /// Returns the subagent lineage metadata when this session is a child session (ADR 0049).
    #[must_use]
    pub const fn lineage(&self) -> Option<&SubagentLineage> {
        self.lineage.as_ref()
    }

    /// Sets or clears subagent lineage metadata.
    #[must_use]
    pub fn with_lineage(mut self, lineage: Option<SubagentLineage>) -> Self {
        self.lineage = lineage;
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
            && self.lineage == other.lineage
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
        if let Some(lineage) = &self.lineage {
            out.serialize_entry("lineage", lineage)?;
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
                let mut lineage = None;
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
                        "lineage" => {
                            if lineage.is_some() {
                                return Err(de::Error::duplicate_field("lineage"));
                            }
                            lineage = Some(map.next_value::<SubagentLineage>()?);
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
                    lineage,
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
#[expect(
    clippy::large_enum_variant,
    reason = "nested HostToolCall enum size grows with additive typed tool args; boxing would churn wire-facing public APIs"
)]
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

mod session_event;
mod wire;

pub use session_event::SessionEvent;

#[cfg(test)]
mod tests;
