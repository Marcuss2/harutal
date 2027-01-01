//! Protocol DTOs, dyn-compatible [`HostClient`] trait, and bounded NDJSON JSON-RPC 2.0 codec.
//!
//! This crate is strictly free of `egui`, `eframe`, `harutal-config`, `harutal-agent`,
//! `harutal-llm`, `harutal-runtime`, `harutal-store`, `toml_edit`, and `keyring` so GUI and CLI
//! clients share a narrow wire-ready seam (ADRs 0050, 0051, 0052).

pub mod client;
pub mod codec;
pub mod error;
pub mod ids;
pub mod types;

pub use client::{BoxFuture, HostClient};
pub use codec::{
    BoundedNdjsonCodec, JsonRpcErrorObject, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest,
    JsonRpcResponse,
};
pub use error::{FieldError, HostError};
pub use harutal_core::export::{
    ExportFormat, ExportSessionRequest, ExportSessionResponse, ExportToolCallPayload,
    ExportTurnSummary, ExportedSession, SESSION_EXPORT_SCHEMA_VERSION, SessionExportDocument,
    SessionExportTotals, TranscriptEntry, TranscriptItem,
};
pub use harutal_core::skills::{
    AppWarning, AppWarningAction, AppWarningKind, DiscoverSkillStatus, DiscoverableSkill,
    GitSkillRepoConfig, GitSkillRepoId, GitSkillRepoUrl, GitSkillRepoView, PendingSkillSuggestion,
    RecalledBlockExcerpt, SkillCollision, SkillCollisionEntry, SkillDescription, SkillDetail,
    SkillLintFinding, SkillLintSeverity, SkillName, SkillOrigin, SkillScanFinding, SkillScope,
    SkillStatus, SkillSummary, SkillTrashEntry, SkillsCatalogView, TrustStatus,
};
pub use ids::{ConfigRevision, ConfirmationId, ConfirmationIdKind, UploadId, UploadIdKind};
pub use types::{
    AboutInfo, BlobChunk, BlobGetChunkRequest, BlobPutAck, BlobPutChunkRequest, CompactionState,
    ConfigCommitOutcome, ConfigEditOp, ConfigEditRequest, ConfirmationReason, CredentialStatus,
    DEFAULT_MAX_FRAME_BYTES, HARD_MAX_FRAME_BYTES, HandshakeRequest, HostCapabilities, HostEvent,
    LoadedConfigView, PROTOCOL_VERSION, RepairReportDto, RetryViewDto, SendAck, SendMessageRequest,
    SessionActivity, SessionListItem, SessionOverrides, SessionStatusKind, SnapshotChunk,
    SourcePageOutput, SourcePageRequest, SourceReattachmentDto, StagedBlobRef, StreamChannel,
    SubscribeAck, SubscribeRequest, TurnPhase,
};

/// Returns the build version string compiled into this binary.
///
/// Computed by `build.rs` from the crate version, build profile, git state, and
/// `HARUTAL_RELEASE` (ADR 0051).
#[must_use]
pub fn build_version() -> &'static str {
    env!("HARUTAL_BUILD_VERSION")
}
