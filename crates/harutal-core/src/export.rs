//! Typed, deterministic session transcript export contracts (`harutal-cli export` and `session.export`).
//!
//! These types form the JSON export schema and the `HostClient` export request/response wire
//! contract. Every field uses a narrow domain type; maps (where present) use `BTreeMap` and no
//! field is a loose `serde_json::Value`.

use std::num::NonZeroU32;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::content::{AssistantPart, UserContentPart};
use crate::error::SessionDiagnostic;
use crate::events::{
    ApprovalActor, CompactionStatus, CompactionTrigger, OutputStream, ProgramOutcome, ResetReason,
    ToolOutcome, TurnEndReason,
};
use crate::ids::{
    ApprovalId, BlockRange, CallId, CompactionId, MillisTimestamp, ModelId, ProviderId,
    ReasoningLevel, RequestId, Seq, SessionId, SkillSuggestionId, StepId, TurnId,
};
use crate::llm::UsageStats;
use crate::policy::{ApprovalDecision, PermissionMode};
use crate::skills::{SkillDescription, SkillName};
use crate::subagent::{
    SubagentLineage, SubagentName, SubagentSeed, SubagentStatus, WorktreeDiffSummary,
};
use crate::tools::{HostToolCall, RunCodeArgs};

/// Current version of the structured JSON session export document schema.
pub const SESSION_EXPORT_SCHEMA_VERSION: NonZeroU32 = NonZeroU32::MIN;

/// Transcript export rendering format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportFormat {
    /// Human-readable Markdown transcript.
    Markdown,
    /// Structured JSON [`SessionExportDocument`] schema.
    Json,
}

impl ExportFormat {
    /// Returns the canonical lowercase format name (`markdown` or `json`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Markdown => "markdown",
            Self::Json => "json",
        }
    }
}

impl std::fmt::Display for ExportFormat {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Error returned when parsing an [`ExportFormat`] from text fails.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("invalid export format `{input}`: expected `markdown` or `json`")]
pub struct ParseExportFormatError {
    /// The unrecognized format input.
    pub input: String,
}

impl FromStr for ExportFormat {
    type Err = ParseExportFormatError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        match input {
            "markdown" => Ok(Self::Markdown),
            "json" => Ok(Self::Json),
            other => Err(ParseExportFormatError {
                input: other.to_owned(),
            }),
        }
    }
}

/// Request to export one session (and optionally its descendant subagent tree).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportSessionRequest {
    /// Session identifier to export.
    pub session_id: SessionId,
    /// Requested output format.
    pub format: ExportFormat,
    /// Whether descendant RLM child sessions in the same root tree are included.
    #[serde(default)]
    pub include_children: bool,
}

/// Response returned by `HostClient::export_session` and the `session.export` RPC.
///
/// `content` holds the rendered Markdown text for [`ExportFormat::Markdown`] or the pretty-printed
/// JSON [`SessionExportDocument`] for [`ExportFormat::Json`]. In both formats a degraded sealed
/// history warning is embedded visibly inside `content` as well as mirrored in `notice`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportSessionResponse {
    /// Format of `content`.
    pub format: ExportFormat,
    /// Rendered transcript text or JSON document.
    pub content: String,
    /// Notice explaining unavailable sealed history or other partial-export degradation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

/// Structured JSON document produced by a session export.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionExportDocument {
    /// Export schema version ([`SESSION_EXPORT_SCHEMA_VERSION`]).
    pub version: NonZeroU32,
    /// Requested root session identifier (always `sessions[0].session_id`).
    pub session_id: SessionId,
    /// Whether descendant child sessions were requested.
    pub include_children: bool,
    /// Combined human-readable notice when any included session was exported partially.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
    /// Exported sessions: the requested session first, then descendants ordered by lineage
    /// depth, subagent name, header creation timestamp, and `SessionId`.
    pub sessions: Vec<ExportedSession>,
}

/// One exported session log inside a [`SessionExportDocument`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportedSession {
    /// Session identifier.
    pub session_id: SessionId,
    /// Immediate parent session identifier from `lineage` (`None` for a root session).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<SessionId>,
    /// Subagent lineage metadata when this is a child session (ADR 0049).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage: Option<SubagentLineage>,
    /// Cached or user-assigned session title, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Session creation timestamp from the log header.
    pub created_at: MillisTimestamp,
    /// Workspace root recorded in the session header.
    pub workspace: PathBuf,
    /// Application version that wrote the session header.
    pub app_version: String,
    /// Session-specific warning when sealed history was unavailable or partial.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
    /// Lowest sequence number present in the exported source view, when non-empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_seq: Option<Seq>,
    /// Highest sequence number present in the exported source view, when non-empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seq: Option<Seq>,
    /// Deterministic event, item, and token usage totals for this session.
    pub totals: SessionExportTotals,
    /// Per-turn boundaries, terminal reasons, and token usage attributed to each turn.
    pub turns: Vec<ExportTurnSummary>,
    /// Transcript items in strictly ascending, deduplicated `seq` order.
    pub items: Vec<TranscriptEntry>,
}

/// Deterministic summary counts and exact provider token usage for one exported session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionExportTotals {
    /// Distinct non-checkpoint source events considered (after checkpoint expansion/dedup).
    pub source_events: u64,
    /// Number of rendered transcript items in `items`.
    pub entries: u32,
    /// Number of distinct turns observed (`turn/start` or orphaned `turn/end`).
    pub turns: u32,
    /// Number of exported `user/message` items.
    pub user_messages: u32,
    /// Number of exported `assistant/message` items.
    pub assistant_messages: u32,
    /// Number of exported `tool/call` items (`run_code` and nested host tools).
    pub tool_calls: u32,
    /// Number of exported `tool/result` items.
    pub tool_results: u32,
    /// Number of exported `compaction/summary` items.
    pub compaction_summaries: u32,
    /// Number of exported `runtime/reset` items.
    pub runtime_resets: u32,
    /// Saturating sum of exact `usage` events in this session log (excludes child-session sums
    /// repeated on `subagent/settled` and audit-only `compaction/summarizer` usage).
    pub usage: UsageStats,
}

/// Per-turn summary derived from `turn/start`, `turn/end`, and `usage` events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportTurnSummary {
    /// Turn identifier.
    pub turn_id: TurnId,
    /// Sequence number of the `turn/start` (or first observed event for an orphaned turn).
    pub start_seq: Seq,
    /// Sequence number of the matching `turn/end`, when observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_seq: Option<Seq>,
    /// Terminal reason recorded on `turn/end`, when observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<TurnEndReason>,
    /// Token usage from `usage` events recorded while this turn was active.
    pub usage: UsageStats,
}

/// One sequenced transcript item (`seq` is unique within one exported session's `items`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptEntry {
    /// Event sequence number of the source event.
    pub seq: Seq,
    /// UTC millisecond timestamp of the source event.
    pub timestamp: MillisTimestamp,
    /// Typed transcript payload.
    pub item: TranscriptItem,
}

/// Typed transcript item exported from a session event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TranscriptItem {
    /// A turn began (`turn/start`).
    TurnStart {
        /// Turn identifier.
        turn_id: TurnId,
    },
    /// A turn ended (`turn/end`).
    TurnEnd {
        /// Turn identifier.
        turn_id: TurnId,
        /// Why the turn ended.
        reason: TurnEndReason,
    },
    /// The session title changed (`session/renamed`).
    SessionRenamed {
        /// New session title (empty restores the derived title).
        title: String,
    },
    /// A user message (`user/message`).
    UserMessage {
        /// Owning turn identifier.
        turn_id: TurnId,
        /// Text and image-reference content parts.
        content: Vec<UserContentPart>,
    },
    /// Completed assistant text and reasoning (`assistant/message`).
    AssistantMessage {
        /// Owning turn identifier.
        turn_id: TurnId,
        /// Owning step identifier.
        step_id: StepId,
        /// Text and reasoning parts (opaque provider items are omitted).
        content: Vec<AssistantPart>,
    },
    /// An outer `run_code` or nested host tool call (`tool/call`).
    ToolCall {
        /// Tool call identifier.
        call_id: CallId,
        /// Owning turn identifier.
        turn_id: TurnId,
        /// Owning step identifier.
        step_id: StepId,
        /// Typed call payload.
        payload: ExportToolCallPayload,
    },
    /// Outcome of a `run_code` or nested host tool call (`tool/result`).
    ToolResult {
        /// Matching tool call identifier.
        call_id: CallId,
        /// Typed success or failure outcome.
        outcome: Box<ToolOutcome>,
        /// Wall-clock call duration (serialized as integer `duration_ms`).
        #[serde(rename = "duration_ms", with = "crate::ids::duration_millis")]
        duration: Duration,
    },
    /// Standard output or error chunk from a Python program (`program/output`).
    ProgramOutput {
        /// Outer `run_code` call identifier.
        call_id: CallId,
        /// Producing stream.
        stream: OutputStream,
        /// Output chunk text.
        text: String,
    },
    /// Terminal outcome of a Python program (`program/end`).
    ProgramEnd {
        /// Outer `run_code` call identifier.
        call_id: CallId,
        /// Typed program outcome.
        outcome: ProgramOutcome,
        /// Wall-clock program duration (serialized as integer `duration_ms`).
        #[serde(rename = "duration_ms", with = "crate::ids::duration_millis")]
        duration: Duration,
    },
    /// Persistent Python worker state was lost (`runtime/reset`).
    RuntimeReset {
        /// Why worker state was lost.
        reason: ResetReason,
    },
    /// Reactive runtime notice delivered to the model (`runtime/notice`).
    RuntimeNotice {
        /// Notice text.
        text: String,
    },
    /// A compaction transaction began (`compaction/start`).
    CompactionStart {
        /// Compaction transaction identifier.
        compaction_id: CompactionId,
        /// What triggered the transaction.
        trigger: CompactionTrigger,
    },
    /// A compaction folded a block range into a summary (`compaction/summary`).
    CompactionSummary {
        /// Compaction transaction identifier.
        compaction_id: CompactionId,
        /// Inclusive original block range covered by the summary.
        block_range: BlockRange,
        /// Sequence number at which the summary is anchored.
        anchor_seq: Seq,
        /// Event sequences shadowed by the committed summary.
        shadowed_seqs: Vec<Seq>,
        /// Summary text.
        text: String,
        /// Exact Unicode character count of `text`.
        chars: u64,
        /// Exact characters freed, when recorded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        chars_freed: Option<u64>,
        /// Model that produced the summary, when recorded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<ModelId>,
    },
    /// A compaction transaction ended (`compaction/end`).
    CompactionEnd {
        /// Compaction transaction identifier.
        compaction_id: CompactionId,
        /// Transaction outcome status.
        status: CompactionStatus,
    },
    /// A host tool approval was requested (`approval/requested`).
    ApprovalRequested {
        /// Approval identifier.
        approval_id: ApprovalId,
        /// Nested host tool call identifier.
        call_id: CallId,
        /// Requested host tool invocation.
        call: Box<HostToolCall>,
        /// Optional human-readable reason for the request.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// A host tool approval was decided (`approval/decided`).
    ApprovalDecided {
        /// Approval identifier.
        approval_id: ApprovalId,
        /// Decision reached.
        decision: ApprovalDecision,
        /// Who made the decision.
        decided_by: ApprovalActor,
    },
    /// A child RLM subagent was spawned or resumed (`subagent/spawned`).
    SubagentSpawned {
        /// Child session identifier.
        child_session_id: SessionId,
        /// Child lineage metadata.
        lineage: SubagentLineage,
        /// Provider serving the child.
        provider: ProviderId,
        /// Model serving the child.
        model: ModelId,
        /// Optional reasoning effort level.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<ReasoningLevel>,
        /// How child history was initialized.
        seed: SubagentSeed,
        /// Optional permission ceiling applied to the child.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        permission_mode: Option<PermissionMode>,
    },
    /// A child RLM subagent invocation settled (`subagent/settled`).
    SubagentSettled {
        /// Child session identifier.
        child_session_id: SessionId,
        /// Child roster name.
        name: SubagentName,
        /// Invocation outcome status.
        status: SubagentStatus,
        /// Aggregated exact usage for that invocation.
        usage: UsageStats,
        /// Wall-clock invocation duration (serialized as integer `duration_ms`).
        #[serde(rename = "duration_ms", with = "crate::ids::duration_millis")]
        duration: Duration,
        /// Optional worktree diff summary.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diff_summary: Option<WorktreeDiffSummary>,
    },
    /// Exact provider token usage for one model request (`usage`).
    Usage {
        /// Provider request identifier.
        request_id: RequestId,
        /// 1-based attempt number that reported this usage.
        attempt: NonZeroU32,
        /// Exact token usage statistics.
        usage: UsageStats,
    },
    /// Active provider, model, and permission route (`session/route`).
    SessionRoute {
        /// Provider identifier.
        provider: ProviderId,
        /// Wire model identifier.
        model: ModelId,
        /// Optional reasoning effort level.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<ReasoningLevel>,
        /// Permission mode enforced for the session.
        permission_mode: PermissionMode,
    },
    /// A pending skill suggestion was recorded (`skill/suggested`, ADR 0013).
    SkillSuggested {
        /// Host-generated pending suggestion identifier.
        suggestion_id: SkillSuggestionId,
        /// Session that authored the suggestion.
        source_session_id: SessionId,
        /// Last source-session sequence observed when recorded.
        snapshot_seq: Seq,
        /// Proposed skill name.
        name: SkillName,
        /// Brief routing description.
        description: SkillDescription,
        /// Cited inclusive block ranges.
        blocks: Vec<BlockRange>,
        /// Optional advisory collision note.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        collision_note: Option<String>,
    },
    /// Typed error or warning diagnostic (`diagnostic/error` or `diagnostic/warning`).
    Diagnostic {
        /// Typed diagnostic payload.
        diagnostic: SessionDiagnostic,
    },
}

/// Outer `run_code` or nested host tool payload inside [`TranscriptItem::ToolCall`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExportToolCallPayload {
    /// Model-visible `run_code` invocation.
    RunCode(RunCodeArgs),
    /// Nested host tool invocation made from Python.
    HostTool {
        /// Outer `run_code` call that owns this nested call.
        parent_call_id: CallId,
        /// Typed host tool call.
        call: Box<HostToolCall>,
    },
}
