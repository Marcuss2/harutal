//! Wire-safe protocol DTOs shared across `InProcessHost`, `harutald`, GUI, and CLI clients.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::time::Duration;

use harutal_core::events::{CompactionStatus, EventEnvelope, TurnEndReason};
use harutal_core::ids::{
    ApprovalId, ModelId, ProviderId, ReasoningLevel, RequestId, Seq, SessionId, Sha256Digest,
    StepId, TurnId, UserMessageRef,
};
use harutal_core::llm::{DiscoveredModel, Provenance, ProviderErrorSummary};
use harutal_core::policy::{ApprovalDecision, ApprovalPrompt, PermissionMode};
use harutal_core::skills::PendingSkillSuggestion;
use harutal_core::source::SourceState;
use harutal_core::subagent::SubagentLineage;
use harutal_core::tools::ContextSourceOutput;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{FieldError, HostError};
use crate::ids::{ConfigRevision, ConfirmationId, UploadId};

pub use harutal_core::export::{
    ExportFormat, ExportSessionRequest, ExportSessionResponse, ExportToolCallPayload,
    ExportTurnSummary, ExportedSession, SESSION_EXPORT_SCHEMA_VERSION, SessionExportDocument,
    SessionExportTotals, TranscriptEntry, TranscriptItem,
};

/// Current `harutal-host-proto` wire protocol version.
pub const PROTOCOL_VERSION: u32 = 1;
/// Default negotiated maximum NDJSON frame size (4 MiB).
pub const DEFAULT_MAX_FRAME_BYTES: u64 = 4 * 1024 * 1024;
/// Hard ceiling for negotiated NDJSON frame size (16 MiB).
pub const HARD_MAX_FRAME_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum raw bytes allowed in one `blob.put_chunk` or `blob.get_chunk` transfer (2 MiB).
pub const MAX_BLOB_CHUNK_RAW_BYTES: usize = 2 * 1024 * 1024;

/// Handshake request sent by a client before issuing session or config RPCs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandshakeRequest {
    /// Wire protocol version spoken by the client.
    pub protocol_version: u32,
    /// Harutal client binary version string.
    pub harutal_version: String,
    /// Client's resolved `$XDG_DATA_HOME/harutal` directory.
    pub xdg_data_dir: PathBuf,
    /// Client's resolved `$XDG_CONFIG_HOME/harutal` directory.
    pub xdg_config_dir: PathBuf,
    /// Maximum NDJSON frame size the client is willing to read.
    pub max_frame_bytes: u64,
}

/// Capabilities and identity returned by `host.handshake`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCapabilities {
    /// Negotiated wire protocol version.
    pub protocol_version: u32,
    /// Harutal host version string.
    pub harutal_version: String,
    /// Operating system process ID serving the host.
    pub pid: u32,
    /// Host's resolved `$XDG_DATA_HOME/harutal` directory.
    pub xdg_data_dir: PathBuf,
    /// Host's resolved `$XDG_CONFIG_HOME/harutal` directory.
    pub xdg_config_dir: PathBuf,
    /// Effective negotiated maximum NDJSON frame size.
    pub max_frame_bytes: u64,
    /// `true` when served by an out-of-process `harutald` daemon.
    pub daemon_mode: bool,
}

/// Summary status shown for one session in workspace listings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatusKind {
    /// No active turn or compaction.
    #[default]
    Idle,
    /// A turn or request is running.
    Running,
    /// At least one host approval is pending.
    AwaitingApproval,
    /// Compaction is running.
    Compacting,
    /// The root session finished its turn and is waiting for actively running descendant
    /// subagents (ADR 0049).
    WaitingForChildren,
    /// Session actor is closed.
    Closed,
}

/// Lightweight metadata describing one session inside a workspace listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionListItem {
    /// Session identifier.
    pub session_id: SessionId,
    /// Canonical workspace root recorded in the session header.
    pub workspace: PathBuf,
    /// Optional user-assigned or derived title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Optional RLM child lineage metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage: Option<SubagentLineage>,
    /// Timestamp of the latest known event or header creation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<Timestamp>,
    /// Last durable sequence number observed, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seq: Option<Seq>,
    /// High-level live session status.
    pub status: SessionStatusKind,
    /// Number of currently pending approvals bound to this session.
    pub pending_approvals: u32,
}

/// Non-mutating runtime overrides applied in memory by the host without rewriting `config.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOverrides {
    /// Optional provider override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderId>,
    /// Optional model override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelId>,
    /// Optional reasoning-level override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningLevel>,
    /// Optional permission-mode override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<PermissionMode>,
    /// Optional RLM subagents toggle override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagents_enabled: Option<bool>,
    /// Optional structural AST tools toggle override (`--ast` / `--no-ast`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ast_tools_enabled: Option<bool>,
    /// Optional maximum steps per turn override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_steps_per_turn: Option<NonZeroU32>,
}

/// Fine-grained phase while a session turn is actively running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnPhase {
    /// Preparing the next provider request.
    Preparing,
    /// Receiving provisional stream deltas.
    Streaming,
    /// Running Python code or host tools.
    ExecutingTool,
    /// Waiting to retry a transient provider error.
    Retrying,
}

/// Primary lifecycle state of one session actor (orthogonal to compaction and approvals).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionActivity {
    /// No active turn.
    Idle {
        /// Reason the most recent turn ended, if known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_turn_end: Option<TurnEndReason>,
        /// Whether the most recent turn was interrupted.
        interrupted: bool,
    },
    /// A turn is active.
    Running {
        /// Current execution phase.
        phase: TurnPhase,
    },
    /// The root session finished its turn and is waiting at zero token cost for `running`
    /// actively executing descendant subagents (ADR 0049).
    WaitingForChildren {
        /// Number of actively running descendant subagents.
        running: u32,
    },
    /// Actor is closed.
    Closed,
}

/// Compaction state tracked orthogonally to [`SessionActivity`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CompactionState {
    /// Compaction is currently executing.
    Running,
    /// Compaction finished with a terminal status.
    Finished {
        /// Final compaction status.
        status: CompactionStatus,
    },
}

/// Live provisional streaming text channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamChannel {
    /// Assistant-visible text.
    Text,
    /// Provider reasoning text.
    Reasoning,
}

/// Transient retry status emitted without writing to the event log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryViewDto {
    /// Identifier of the failing request.
    pub request_id: RequestId,
    /// Attempt number that failed (1-based).
    pub attempt: NonZeroU32,
    /// Maximum configured attempts.
    pub max_attempts: NonZeroU32,
    /// Backoff delay before the next attempt (serialized as integer milliseconds).
    #[serde(with = "harutal_core::ids::duration_millis")]
    pub delay: Duration,
    /// Sanitized provider error summary.
    pub error: ProviderErrorSummary,
}

/// Reference to an image blob already staged in a session via `blob.put_chunk`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedBlobRef {
    /// Content-addressed SHA-256 digest of the blob bytes.
    pub sha256: Sha256Digest,
    /// Optional untrusted display filename.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Total byte length of the stored image blob.
    pub bytes: u64,
}

/// Request uploading one base64-encoded chunk of a session image blob.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobPutChunkRequest {
    /// Target session identifier.
    pub session_id: SessionId,
    /// Client-chosen upload identifier correlating chunks.
    pub upload_id: UploadId,
    /// Zero-based raw byte offset of this chunk.
    pub offset: u64,
    /// Expected total raw byte size of the completed blob.
    pub total_bytes: u64,
    /// Expected SHA-256 digest of the completed blob.
    pub sha256: Sha256Digest,
    /// Optional untrusted display filename.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Base64-encoded chunk bytes (decoded length ≤ [`MAX_BLOB_CHUNK_RAW_BYTES`]).
    pub data_b64: String,
}

/// Acknowledgement returned after `blob.put_chunk`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobPutAck {
    /// Next raw byte offset expected by the host.
    pub next_offset: u64,
    /// Populated once the final chunk has been verified and stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged_ref: Option<StagedBlobRef>,
}

/// Request reading one base64-encoded chunk of a session image blob.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobGetChunkRequest {
    /// Target session identifier.
    pub session_id: SessionId,
    /// Content-addressed SHA-256 digest of the blob to read.
    pub sha256: Sha256Digest,
    /// Zero-based raw byte offset to read from.
    pub offset: u64,
    /// Maximum raw bytes to return (clamped to [`MAX_BLOB_CHUNK_RAW_BYTES`]).
    pub limit: u32,
}

/// One chunk returned by `blob.get_chunk`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobChunk {
    /// Base64-encoded raw bytes.
    pub data_b64: String,
    /// Total byte length of the blob on disk.
    pub total_bytes: u64,
    /// `true` when this chunk reaches the end of the blob.
    pub eof: bool,
}

/// Provenance record for one explicit user source reattachment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceReattachmentDto {
    /// Reference to the original `user/message` event.
    pub source: UserMessageRef,
    /// Source visibility/storage state at attach time.
    pub state: SourceState,
    /// Exact bounded quote text attached to the outgoing user message.
    pub quote: String,
    /// Whether the quote was truncated to a bounded page.
    pub truncated: bool,
    /// Whether secret redaction modified the quote text.
    pub redacted: bool,
}

/// Request reading one bounded page of an original user message source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourcePageRequest {
    /// Session identifier owning the source message.
    pub session_id: SessionId,
    /// Sequence number of the `user/message` event.
    pub seq: Seq,
    /// Character offset into the source text.
    pub offset: u64,
    /// Maximum characters to return.
    pub limit: u64,
}

/// Result returned by `source.fetch_page`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourcePageOutput {
    /// Bounded source page content and metadata.
    pub page: ContextSourceOutput,
}

/// Result returned by `session.repair`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairReportDto {
    /// Path where preserved trailing bytes were written, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserved_path: Option<PathBuf>,
    /// Number of corrupted trailing bytes removed.
    pub truncated_bytes: u64,
}

/// Request subscribing to a session's event stream and paginated snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscribeRequest {
    /// Target session identifier.
    pub session_id: SessionId,
    /// Optional sequence floor; snapshot chunks include only events after this sequence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_seq: Option<Seq>,
    /// Monotonic client generation echoed on snapshot chunks.
    pub generation: u64,
    /// When `true`, also forward live events from spawned child subagent sessions.
    #[serde(default)]
    pub subscribe_tree: bool,
}

/// Acknowledgement returned immediately by `session.subscribe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscribeAck {
    /// Highest durable sequence captured in the snapshot; clients dedup `seq <= snapshot_last_seq`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_last_seq: Option<Seq>,
    /// Number of [`HostEvent::SnapshotChunk`] frames queued for this subscription.
    pub chunk_count: u32,
    /// Echoed client subscription generation.
    pub generation: u64,
}

/// One paginated chunk of historical durable events.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotChunk {
    /// Session identifier.
    pub session_id: SessionId,
    /// Client subscription generation.
    pub generation: u64,
    /// Zero-based chunk index.
    pub index: u32,
    /// Total number of chunks in this snapshot.
    pub total: u32,
    /// Ordered durable event envelopes in this chunk.
    pub envelopes: Vec<EventEnvelope>,
    /// `true` when this is the final chunk.
    pub done: bool,
}

/// Optimistically checked request starting one turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendMessageRequest {
    /// Target session identifier.
    pub session_id: SessionId,
    /// Expected latest sequence number in the session log for CAS validation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_last_seq: Option<Seq>,
    /// User message text.
    pub text: String,
    /// Image blobs previously staged via `blob.put_chunk`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<StagedBlobRef>,
    /// Explicit user source reattachment records, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reattachments: Vec<SourceReattachmentDto>,
}

/// Acknowledgement returned once `session.send_message` is accepted onto the actor queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendAck {
    /// Sequence number at which the CAS check succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_after_seq: Option<Seq>,
}

/// Serializable view of loaded configuration, revision, and provenance owned by `HostService`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadedConfigView {
    /// Monotonic configuration revision for optimistic CAS edits.
    pub revision: ConfigRevision,
    /// `true` when the file schema version is newer than supported and opened read-only.
    pub read_only: bool,
    /// Active provider identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderId>,
    /// Active model identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelId>,
    /// Active reasoning level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningLevel>,
    /// Effective permission mode.
    pub permission_mode: PermissionMode,
    /// Whether RLM subagents are enabled.
    pub subagents_enabled: bool,
    /// Whether structural AST tools are enabled when `ast-grep` is on `PATH`.
    #[serde(default)]
    pub ast_tools_enabled: bool,
    /// Full typed configuration payload encoded as JSON for generic schema UI rendering.
    pub config: Value,
    /// Provenance map keyed by dotted setting path.
    pub provenance: BTreeMap<String, Provenance>,
    /// Non-fatal diagnostics (unknown keys and warnings).
    pub diagnostics: Vec<String>,
    /// Cached autodetected Responses-state outcomes keyed by `<provider>/<model>`.
    pub detected_response_states: BTreeMap<String, String>,
}

/// Targeted comment-preserving configuration edit operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConfigEditOp {
    /// Set one dotted TOML path to a JSON value converted into a `toml_edit` value.
    SetKey {
        /// Key path segments (for example `["agent", "model"]`).
        path: Vec<String>,
        /// New value.
        value: Value,
    },
    /// Remove a user override so the setting reverts to its default.
    ResetKey {
        /// Key path segments.
        path: Vec<String>,
    },
}

/// Optimistically checked configuration edit request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigEditRequest {
    /// Revision the caller based these edits on.
    pub base_revision: ConfigRevision,
    /// Ordered edit operations applied atomically.
    pub ops: Vec<ConfigEditOp>,
    /// Set `true` after the user explicitly approves a confirmation prompt.
    #[serde(default)]
    pub confirmed: bool,
}

/// Reason a configuration edit requires explicit user confirmation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmationReason {
    /// Switching provider, model, protocol, or response state invalidates caches/chains.
    OriginOrModelSwitch,
    /// Changing compaction ratios mid-session alters active context boundaries.
    CompactionPolicyChange,
    /// Enabling `danger-full-access` removes approval prompts.
    DangerFullAccess,
}

/// Outcome returned by `config.apply_edit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum ConfigCommitOutcome {
    /// Edits validated and were committed atomically via `toml_edit`.
    Applied(Box<LoadedConfigView>),
    /// Host requires explicit user confirmation before committing.
    ConfirmationRequired {
        /// Identifier bound to this confirmation request.
        id: ConfirmationId,
        /// Structured reasons requiring confirmation.
        reasons: Vec<ConfirmationReason>,
        /// Concise user-facing explanation.
        summary: String,
    },
    /// Validation rejected one or more fields; the file is unchanged.
    Rejected(Vec<FieldError>),
    /// Another edit advanced the revision first; the file is unchanged.
    StaleRevision {
        /// Expected revision supplied by caller.
        expected: ConfigRevision,
        /// Current revision on the host.
        actual: ConfigRevision,
    },
}

/// Write-only credential metadata returned after saving or deleting a credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialStatus {
    /// `true` when a credential value is currently resolvable.
    pub configured: bool,
    /// Human-readable source label (`keychain`, `fallback_file`, `env`, or `none`).
    pub source: String,
}

/// Host environment and session-count metadata returned by `host.about_info`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AboutInfo {
    /// Harutal version string.
    pub app_version: String,
    /// License identifier (`GPL-3.0-only`).
    pub license: String,
    /// Resolved config directory.
    pub config_dir: PathBuf,
    /// Resolved data directory.
    pub data_dir: PathBuf,
    /// Resolved state directory.
    pub state_dir: PathBuf,
    /// Resolved cache directory.
    pub cache_dir: PathBuf,
    /// Total sessions present under `$XDG_DATA_HOME/harutal/sessions`.
    pub total_sessions: u64,
    /// Sessions belonging to the queried workspace.
    pub workspace_sessions: u64,
    /// `true` when served by an out-of-process `harutald` daemon.
    pub daemon_mode: bool,
}

/// Server-to-client notification streamed over a per-subscriber bounded `mpsc` channel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HostEvent {
    /// Paginated catch-up chunk produced by `session.subscribe`.
    SnapshotChunk(SnapshotChunk),
    /// One durable event appended to a session log with its exact `Seq` and `Timestamp`.
    EventAppended {
        /// Session that recorded the event.
        session_id: SessionId,
        /// Sequenced durable envelope.
        envelope: EventEnvelope,
    },
    /// Emitted when a slow subscriber's bounded channel overflowed durable events.
    ResyncRequired {
        /// Session needing snapshot catch-up.
        session_id: SessionId,
        /// Latest known sequence at overflow time.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_seq: Option<Seq>,
    },
    /// Live provisional text/reasoning delta (coalesced under backpressure).
    StreamDelta {
        /// Session owning the stream.
        session_id: SessionId,
        /// Turn owning the delta.
        turn_id: TurnId,
        /// Step owning the delta.
        step_id: StepId,
        /// Visible text or reasoning channel.
        channel: StreamChannel,
        /// Provisional text delta.
        text: String,
    },
    /// A host approval card requires a user decision.
    ApprovalRequired {
        /// Root session receiving the approval prompt.
        session_id: SessionId,
        /// Host-assigned identifier bound to this approval request.
        approval_id: ApprovalId,
        /// Host-rendered approval prompt.
        prompt: ApprovalPrompt,
        /// Child session id when forwarded from a spawned subagent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        child_session_id: Option<SessionId>,
    },
    /// A pending host approval was settled by a client decision.
    ApprovalDecided {
        /// Session owning the approval.
        session_id: SessionId,
        /// Identifier of the settled approval.
        approval_id: ApprovalId,
        /// Decision that won.
        decision: ApprovalDecision,
    },
    /// High-level orthogonal session activity / compaction state update.
    StatusChanged {
        /// Session whose state changed.
        session_id: SessionId,
        /// Primary activity state.
        activity: SessionActivity,
        /// Optional orthogonal compaction state.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        compaction: Option<CompactionState>,
    },
    /// Live transient retry countdown.
    RetryScheduled {
        /// Session owning the retrying request.
        session_id: SessionId,
        /// Retry details.
        retry: RetryViewDto,
    },
    /// Broadcast after an applied `config.apply_edit`.
    ConfigUpdated {
        /// Newly committed configuration view.
        view: Box<LoadedConfigView>,
    },
    /// Updated sidebar metadata for one session.
    SessionListUpdated {
        /// Updated session identifier.
        session_id: SessionId,
        /// Updated summary record.
        summary: SessionListItem,
    },
    /// Result of an asynchronous `models.refresh` operation.
    ModelRefreshFinished {
        /// Provider that was refreshed.
        provider_id: ProviderId,
        /// Client refresh generation for stale-response filtering.
        generation: u64,
        /// Discovered models or sanitized provider error summary.
        result: Result<Vec<DiscoveredModel>, ProviderErrorSummary>,
    },
    /// A new pending skill suggestion was recorded for a session (ADR 0013).
    SkillSuggested {
        /// Session that authored the suggestion.
        session_id: SessionId,
        /// Persisted pending suggestion record.
        suggestion: PendingSkillSuggestion,
    },
    /// The visible skills catalog changed (trust, status, reload, trash, or repo install).
    SkillsCatalogUpdated,
    /// Sanitized control/error notice.
    HostError {
        /// Optional session associated with the error.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<SessionId>,
        /// Typed error payload.
        error: HostError,
    },
}
