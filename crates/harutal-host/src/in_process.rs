//! In-process [`HostClient`] implementation (default mode, zero daemon, zero sockets).

use std::path::PathBuf;
use std::sync::Arc;

use harutal_core::ids::{
    ApprovalId, BlockId, ProviderId, SessionId, SkillSuggestionId, SkillTrashId,
};
use harutal_core::policy::ApprovalDecision;
use harutal_core::skills::{
    AppWarning, GitSkillRepoView, PendingSkillSuggestion, RecalledBlockExcerpt, SkillName,
    SkillPreviewDocument, SkillPreviewTarget, SkillScope, SkillStatus, SkillSummary,
    SkillTrashEntry, SkillsCatalogView, TrustStatus,
};
use harutal_host_proto::{
    AboutInfo, BlobChunk, BlobGetChunkRequest, BlobPutAck, BlobPutChunkRequest, BoxFuture,
    ConfigCommitOutcome, ConfigEditRequest, CredentialStatus, ExportSessionRequest,
    ExportSessionResponse, HandshakeRequest, HostCapabilities, HostClient, HostError, HostEvent,
    LoadedConfigView, RepairReportDto, SendAck, SendMessageRequest, SessionListItem,
    SourcePageOutput, SourcePageRequest, SubscribeAck, SubscribeRequest,
};
use secrecy::SecretString;
use tokio::sync::mpsc;

use crate::service::HostService;

/// Default single-process host adapter calling [`HostService`] directly without IPC.
#[derive(Clone)]
pub struct InProcessHost {
    service: Arc<HostService>,
}

impl InProcessHost {
    /// Wraps an existing shared [`HostService`].
    #[must_use]
    pub fn new(service: Arc<HostService>) -> Self {
        Self { service }
    }

    /// Returns a reference to the underlying [`HostService`].
    #[must_use]
    pub const fn service(&self) -> &Arc<HostService> {
        &self.service
    }
}

impl HostClient for InProcessHost {
    fn handshake(
        &self,
        req: HandshakeRequest,
    ) -> BoxFuture<'_, Result<HostCapabilities, HostError>> {
        Box::pin(async move { self.service.handshake(&req) })
    }

    fn open_workspace(
        &self,
        path: PathBuf,
    ) -> BoxFuture<'_, Result<Vec<SessionListItem>, HostError>> {
        Box::pin(async move { self.service.open_workspace(path).await })
    }

    fn create_session(
        &self,
        workspace: PathBuf,
    ) -> BoxFuture<'_, Result<SessionListItem, HostError>> {
        Box::pin(async move { self.service.create_session(workspace) })
    }

    fn delete_session(&self, session_id: SessionId) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move { self.service.delete_session(session_id).await })
    }

    fn rename_session(
        &self,
        session_id: SessionId,
        title: String,
    ) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move { self.service.rename_session(session_id, title).await })
    }

    fn repair_session(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<RepairReportDto, HostError>> {
        Box::pin(async move { self.service.repair_session(session_id).await })
    }

    fn subscribe_session(
        &self,
        req: SubscribeRequest,
    ) -> BoxFuture<'_, Result<(SubscribeAck, mpsc::Receiver<HostEvent>), HostError>> {
        Box::pin(async move { self.service.subscribe_session(req).await })
    }

    fn unsubscribe_session(&self, session_id: SessionId) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move {
            self.service.unsubscribe_session(session_id);
            Ok(())
        })
    }

    fn send_message(&self, req: SendMessageRequest) -> BoxFuture<'_, Result<SendAck, HostError>> {
        Box::pin(async move { self.service.send_message(req).await })
    }

    fn stop_session(&self, session_id: SessionId) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move { self.service.stop_session(session_id).await })
    }

    fn decide_approval(
        &self,
        session_id: SessionId,
        approval_id: ApprovalId,
        decision: ApprovalDecision,
    ) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move {
            self.service
                .decide_approval(session_id, approval_id, decision)
                .await
        })
    }

    fn full_compaction(&self, session_id: SessionId) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move { self.service.full_compaction(session_id).await })
    }

    fn put_blob_chunk(
        &self,
        req: BlobPutChunkRequest,
    ) -> BoxFuture<'_, Result<BlobPutAck, HostError>> {
        Box::pin(async move { self.service.put_blob_chunk(&req) })
    }

    fn get_blob_chunk(
        &self,
        req: BlobGetChunkRequest,
    ) -> BoxFuture<'_, Result<BlobChunk, HostError>> {
        Box::pin(async move { self.service.get_blob_chunk(req).await })
    }

    fn fetch_source_page(
        &self,
        req: SourcePageRequest,
    ) -> BoxFuture<'_, Result<SourcePageOutput, HostError>> {
        Box::pin(async move { self.service.fetch_source_page(&req) })
    }

    fn get_config(&self) -> BoxFuture<'_, Result<LoadedConfigView, HostError>> {
        Box::pin(async move { self.service.get_config() })
    }

    fn apply_config_edit(
        &self,
        req: ConfigEditRequest,
    ) -> BoxFuture<'_, Result<ConfigCommitOutcome, HostError>> {
        Box::pin(async move { self.service.apply_config_edit(&req) })
    }

    fn save_credential(
        &self,
        provider_id: ProviderId,
        secret: SecretString,
    ) -> BoxFuture<'_, Result<CredentialStatus, HostError>> {
        Box::pin(async move { self.service.save_credential(&provider_id, &secret) })
    }

    fn delete_credential(
        &self,
        provider_id: ProviderId,
    ) -> BoxFuture<'_, Result<CredentialStatus, HostError>> {
        Box::pin(async move { self.service.delete_credential(&provider_id) })
    }

    fn refresh_models(
        &self,
        provider_id: ProviderId,
        generation: u64,
    ) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move { self.service.refresh_models(provider_id, generation) })
    }

    fn cancel_model_refresh(
        &self,
        provider_id: ProviderId,
        generation: u64,
    ) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move {
            self.service.cancel_model_refresh(provider_id, generation);
            Ok(())
        })
    }

    fn about_info(
        &self,
        workspace: Option<PathBuf>,
    ) -> BoxFuture<'_, Result<AboutInfo, HostError>> {
        Box::pin(async move { self.service.about_info(workspace).await })
    }

    fn export_session(
        &self,
        req: ExportSessionRequest,
    ) -> BoxFuture<'_, Result<ExportSessionResponse, HostError>> {
        Box::pin(async move { self.service.export_session(&req).await })
    }

    fn workspace_trust_status(
        &self,
        workspace: PathBuf,
    ) -> BoxFuture<'_, Result<TrustStatus, HostError>> {
        Box::pin(async move { self.service.workspace_trust_status(workspace) })
    }

    fn workspace_set_trust(
        &self,
        workspace: PathBuf,
        trusted: bool,
    ) -> BoxFuture<'_, Result<TrustStatus, HostError>> {
        Box::pin(async move { self.service.workspace_set_trust(workspace, trusted) })
    }

    fn skills_list(
        &self,
        workspace: Option<PathBuf>,
    ) -> BoxFuture<'_, Result<SkillsCatalogView, HostError>> {
        let service = Arc::clone(&self.service);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || service.skills_list(workspace))
                .await
                .map_err(|error| HostError::Internal(format!("skills task failed: {error}")))?
        })
    }

    fn skills_reload(
        &self,
        workspace: Option<PathBuf>,
    ) -> BoxFuture<'_, Result<SkillsCatalogView, HostError>> {
        let service = Arc::clone(&self.service);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || service.skills_reload(workspace))
                .await
                .map_err(|error| HostError::Internal(format!("skills task failed: {error}")))?
        })
    }

    fn skills_set_status(
        &self,
        name: SkillName,
        scope: SkillScope,
        status: SkillStatus,
    ) -> BoxFuture<'_, Result<SkillsCatalogView, HostError>> {
        Box::pin(async move { self.service.skills_set_status(name, scope, status) })
    }

    fn skills_move_to_trash(
        &self,
        name: SkillName,
        scope: SkillScope,
        workspace: Option<PathBuf>,
    ) -> BoxFuture<'_, Result<SkillTrashEntry, HostError>> {
        Box::pin(async move { self.service.skills_move_to_trash(name, scope, workspace) })
    }

    fn skills_trash_list(&self) -> BoxFuture<'_, Result<Vec<SkillTrashEntry>, HostError>> {
        Box::pin(async move { self.service.skills_trash_list() })
    }

    fn skills_trash_restore(
        &self,
        trash_id: SkillTrashId,
        workspace: Option<PathBuf>,
    ) -> BoxFuture<'_, Result<SkillsCatalogView, HostError>> {
        Box::pin(async move { self.service.skills_trash_restore(trash_id, workspace) })
    }

    fn skills_trash_delete(&self, trash_id: SkillTrashId) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move { self.service.skills_trash_delete(trash_id) })
    }

    fn skills_suggestions_list(
        &self,
        session_id: Option<SessionId>,
    ) -> BoxFuture<'_, Result<Vec<PendingSkillSuggestion>, HostError>> {
        Box::pin(async move { self.service.skills_suggestions_list(session_id) })
    }

    fn skills_suggestion_update(
        &self,
        id: SkillSuggestionId,
        name: SkillName,
        description: String,
    ) -> BoxFuture<'_, Result<PendingSkillSuggestion, HostError>> {
        Box::pin(async move { self.service.skills_suggestion_update(id, name, description) })
    }

    fn skills_suggestion_reject(
        &self,
        id: SkillSuggestionId,
    ) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move { self.service.skills_suggestion_reject(id) })
    }

    fn skills_suggestion_preview_block(
        &self,
        id: SkillSuggestionId,
        block_id: BlockId,
    ) -> BoxFuture<'_, Result<RecalledBlockExcerpt, HostError>> {
        Box::pin(async move { self.service.skills_suggestion_preview_block(id, block_id) })
    }

    fn skills_suggestion_launch_handoff(
        &self,
        id: SkillSuggestionId,
        scope: SkillScope,
        workspace: Option<PathBuf>,
    ) -> BoxFuture<'_, Result<SessionListItem, HostError>> {
        Box::pin(async move {
            self.service
                .skills_suggestion_launch_handoff(id, scope, workspace)
                .await
        })
    }

    fn skills_repos_list(&self) -> BoxFuture<'_, Result<Vec<GitSkillRepoView>, HostError>> {
        Box::pin(async move { self.service.skills_repos_list() })
    }

    fn skills_repo_add(
        &self,
        url: String,
        label: Option<String>,
    ) -> BoxFuture<'_, Result<GitSkillRepoView, HostError>> {
        let service = Arc::clone(&self.service);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || service.skills_repo_add(url, label))
                .await
                .map_err(|error| HostError::Internal(format!("skills task failed: {error}")))?
        })
    }

    fn skills_repo_remove(&self, repo_id: String) -> BoxFuture<'_, Result<(), HostError>> {
        let service = Arc::clone(&self.service);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || service.skills_repo_remove(repo_id))
                .await
                .map_err(|error| HostError::Internal(format!("skills task failed: {error}")))?
        })
    }

    fn skills_repos_check_updates(
        &self,
        repo_id: Option<String>,
    ) -> BoxFuture<'_, Result<Vec<GitSkillRepoView>, HostError>> {
        let service = Arc::clone(&self.service);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || service.skills_repos_check_updates(repo_id))
                .await
                .map_err(|error| HostError::Internal(format!("skills task failed: {error}")))?
        })
    }

    fn skills_repo_install(
        &self,
        repo_id: String,
        skill_name: SkillName,
        scope: SkillScope,
        workspace: Option<PathBuf>,
    ) -> BoxFuture<'_, Result<SkillSummary, HostError>> {
        let service = Arc::clone(&self.service);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                service.skills_repo_install(repo_id, skill_name, scope, workspace)
            })
            .await
            .map_err(|error| HostError::Internal(format!("skills task failed: {error}")))?
        })
    }

    fn skills_preview(
        &self,
        target: SkillPreviewTarget,
    ) -> BoxFuture<'_, Result<SkillPreviewDocument, HostError>> {
        let service = Arc::clone(&self.service);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || service.skills_preview(target))
                .await
                .map_err(|error| HostError::Internal(format!("skills task failed: {error}")))?
        })
    }

    fn warnings_app_diagnostics(
        &self,
        workspace: Option<PathBuf>,
    ) -> BoxFuture<'_, Result<Vec<AppWarning>, HostError>> {
        let service = Arc::clone(&self.service);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || service.warnings_app_diagnostics(workspace))
                .await
                .map_err(|error| HostError::Internal(format!("diagnostics task failed: {error}")))?
        })
    }
}
