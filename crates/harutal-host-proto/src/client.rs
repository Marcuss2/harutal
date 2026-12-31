//! Dyn-compatible [`HostClient`] trait shared by `InProcessHost` and future `UnixSocketHostClient`.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

use harutal_core::ids::{ApprovalId, ProviderId, SessionId};
use harutal_core::policy::ApprovalDecision;
use secrecy::SecretString;
use tokio::sync::mpsc;

use crate::error::HostError;
use crate::types::{
    AboutInfo, BlobChunk, BlobGetChunkRequest, BlobPutAck, BlobPutChunkRequest,
    ConfigCommitOutcome, ConfigEditRequest, CredentialStatus, ExportSessionRequest,
    ExportSessionResponse, HandshakeRequest, HostCapabilities, HostEvent, LoadedConfigView,
    RepairReportDto, SendAck, SendMessageRequest, SessionListItem, SourcePageOutput,
    SourcePageRequest, SubscribeAck, SubscribeRequest,
};

/// Boxed `Send` future alias keeping [`HostClient`] dyn-compatible (`Arc<dyn HostClient>`).
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Async host interface implemented by `InProcessHost` (default) and `UnixSocketHostClient`.
pub trait HostClient: Send + Sync {
    /// Negotiates protocol version, frame limits, and XDG root compatibility.
    fn handshake(
        &self,
        req: HandshakeRequest,
    ) -> BoxFuture<'_, Result<HostCapabilities, HostError>>;

    /// Opens a workspace view filter and lists its sessions without stopping other sessions.
    fn open_workspace(
        &self,
        path: PathBuf,
    ) -> BoxFuture<'_, Result<Vec<SessionListItem>, HostError>>;

    /// Creates a new empty session directory and header inside `workspace`.
    fn create_session(
        &self,
        workspace: PathBuf,
    ) -> BoxFuture<'_, Result<SessionListItem, HostError>>;

    /// Deletes a session directory after ensuring no active writer owns it.
    fn delete_session(&self, session_id: SessionId) -> BoxFuture<'_, Result<(), HostError>>;

    /// Renames a session by appending a `session/renamed` event.
    fn rename_session(
        &self,
        session_id: SessionId,
        title: String,
    ) -> BoxFuture<'_, Result<(), HostError>>;

    /// Repairs a truncated trailing record in `events.jsonl` while preserving removed bytes.
    fn repair_session(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<RepairReportDto, HostError>>;

    /// Registers a per-subscriber bounded event channel before capturing the paginated snapshot.
    fn subscribe_session(
        &self,
        req: SubscribeRequest,
    ) -> BoxFuture<'_, Result<(SubscribeAck, mpsc::Receiver<HostEvent>), HostError>>;

    /// Removes active subscriptions for `session_id` without stopping a running actor.
    fn unsubscribe_session(&self, session_id: SessionId) -> BoxFuture<'_, Result<(), HostError>>;

    /// Submits a user message with optimistic `expected_last_seq` CAS validation.
    fn send_message(&self, req: SendMessageRequest) -> BoxFuture<'_, Result<SendAck, HostError>>;

    /// Cancels active work out-of-band outside the actor command queue (idempotent when idle).
    fn stop_session(&self, session_id: SessionId) -> BoxFuture<'_, Result<(), HostError>>;

    /// Settles one pending approval with first-wins semantics keyed by `approval_id`.
    fn decide_approval(
        &self,
        session_id: SessionId,
        approval_id: ApprovalId,
        decision: ApprovalDecision,
    ) -> BoxFuture<'_, Result<(), HostError>>;

    /// Runs self-driving complete compaction for `session_id`.
    fn full_compaction(&self, session_id: SessionId) -> BoxFuture<'_, Result<(), HostError>>;

    /// Uploads one base64-encoded chunk of a session image blob.
    fn put_blob_chunk(
        &self,
        req: BlobPutChunkRequest,
    ) -> BoxFuture<'_, Result<BlobPutAck, HostError>>;

    /// Downloads one base64-encoded chunk of a session image blob.
    fn get_blob_chunk(
        &self,
        req: BlobGetChunkRequest,
    ) -> BoxFuture<'_, Result<BlobChunk, HostError>>;

    /// Reads one bounded verbatim page of an original user message source.
    fn fetch_source_page(
        &self,
        req: SourcePageRequest,
    ) -> BoxFuture<'_, Result<SourcePageOutput, HostError>>;

    /// Returns the host's current configuration view, revision, and provenance.
    fn get_config(&self) -> BoxFuture<'_, Result<LoadedConfigView, HostError>>;

    /// Applies comment-preserving configuration edits using optimistic `ConfigRevision` CAS.
    fn apply_config_edit(
        &self,
        req: ConfigEditRequest,
    ) -> BoxFuture<'_, Result<ConfigCommitOutcome, HostError>>;

    /// Stores a write-only provider credential (zero `get_credential` RPC exists).
    fn save_credential(
        &self,
        provider_id: ProviderId,
        secret: SecretString,
    ) -> BoxFuture<'_, Result<CredentialStatus, HostError>>;

    /// Removes a provider credential from the keychain and fallback file.
    fn delete_credential(
        &self,
        provider_id: ProviderId,
    ) -> BoxFuture<'_, Result<CredentialStatus, HostError>>;

    /// Starts asynchronous model discovery tagged with a monotonic client `generation`.
    fn refresh_models(
        &self,
        provider_id: ProviderId,
        generation: u64,
    ) -> BoxFuture<'_, Result<(), HostError>>;

    /// Cancels an in-flight model discovery out-of-band.
    fn cancel_model_refresh(
        &self,
        provider_id: ProviderId,
        generation: u64,
    ) -> BoxFuture<'_, Result<(), HostError>>;

    /// Returns resolved XDG directories and asynchronous session counts.
    fn about_info(&self, workspace: Option<PathBuf>)
    -> BoxFuture<'_, Result<AboutInfo, HostError>>;

    /// Exports a deterministic Markdown or typed JSON transcript of a session (and optionally its
    /// descendant RLM subagent tree) entirely behind `HostClient`.
    fn export_session(
        &self,
        req: ExportSessionRequest,
    ) -> BoxFuture<'_, Result<ExportSessionResponse, HostError>>;
}
