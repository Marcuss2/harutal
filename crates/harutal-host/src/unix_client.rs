//! [`UnixSocketHostClient`] implementing [`HostClient`] over a local Unix domain socket using
//! bounded NDJSON JSON-RPC 2.0 framing.
//!
//! A dedicated reader task correlates JSON-RPC responses by `id` and routes `host.event`
//! notifications into per-subscription bounded `mpsc::Receiver<HostEvent>` channels, preserving
//! [`HostEvent::ResyncRequired`] on overflow. `stop_session` and `cancel_model_refresh` use a
//! high-priority outbound channel so cancellation frames are written ahead of queued requests.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use harutal_core::ids::{
    ApprovalId, BlockId, ProviderId, Seq, SessionId, SkillSuggestionId, SkillTrashId,
};
use harutal_core::policy::ApprovalDecision;
use harutal_core::skills::{
    AppWarning, GitSkillRepoView, PendingSkillSuggestion, RecalledBlockExcerpt, SkillName,
    SkillPreviewDocument, SkillPreviewTarget, SkillScope, SkillStatus, SkillSummary,
    SkillTrashEntry, SkillsCatalogView, TrustStatus,
};
use harutal_host_proto::{
    AboutInfo, BlobChunk, BlobGetChunkRequest, BlobPutAck, BlobPutChunkRequest, BoundedNdjsonCodec,
    BoxFuture, ConfigCommitOutcome, ConfigEditRequest, CredentialStatus, ExportSessionRequest,
    ExportSessionResponse, HandshakeRequest, HostCapabilities, HostClient, HostError, HostEvent,
    JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, LoadedConfigView,
    RepairReportDto, SendAck, SendMessageRequest, SessionListItem, SourcePageOutput,
    SourcePageRequest, SubscribeAck, SubscribeRequest, build_version,
};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{mpsc, oneshot};

/// Default per-subscription client event channel capacity.
const DEFAULT_SUBSCRIPTION_CAPACITY: usize = 256;

type PendingMap = BTreeMap<u64, oneshot::Sender<Result<Value, HostError>>>;

/// Local Unix domain socket [`HostClient`] implementation for the opt-in `harutald` daemon.
#[derive(Clone)]
pub struct UnixSocketHostClient {
    inner: Arc<ClientInner>,
}

struct ClientInner {
    priority_tx: mpsc::UnboundedSender<JsonRpcRequest>,
    normal_tx: mpsc::UnboundedSender<JsonRpcRequest>,
    pending: Arc<Mutex<PendingMap>>,
    subscriptions: Arc<Mutex<BTreeMap<u64, SubscriptionState>>>,
    codec: Arc<BoundedNdjsonCodec>,
    next_id: AtomicU64,
    next_subscription_id: AtomicU64,
    subscription_capacity: usize,
    reader_task: tokio::task::AbortHandle,
    writer_task: tokio::task::AbortHandle,
}

impl Drop for ClientInner {
    fn drop(&mut self) {
        self.reader_task.abort();
        self.writer_task.abort();
    }
}

struct SubscriptionState {
    session_id: SessionId,
    tx: mpsc::Sender<HostEvent>,
    needs_resync: bool,
    last_seq: Option<Seq>,
}

impl UnixSocketHostClient {
    /// Connects to `harutald` at `socket_path` using the default subscription channel capacity.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Internal`] when the Unix socket cannot be connected.
    pub async fn connect(socket_path: impl Into<PathBuf>) -> Result<Self, HostError> {
        Self::connect_with_subscription_capacity(socket_path, DEFAULT_SUBSCRIPTION_CAPACITY).await
    }

    /// Connects to `harutald` at `socket_path` with an explicit per-subscription channel capacity.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Internal`] when the Unix socket cannot be connected.
    pub async fn connect_with_subscription_capacity(
        socket_path: impl Into<PathBuf>,
        subscription_capacity: usize,
    ) -> Result<Self, HostError> {
        let socket_path = socket_path.into();
        let stream = UnixStream::connect(&socket_path).await.map_err(|error| {
            HostError::Internal(format!(
                "failed to connect to harutald at {}: {error}",
                socket_path.display()
            ))
        })?;
        let codec = Arc::new(BoundedNdjsonCodec::default());
        let (read_half, write_half) = stream.into_split();
        let (priority_tx, priority_rx) = mpsc::unbounded_channel();
        let (normal_tx, normal_rx) = mpsc::unbounded_channel();
        let pending: Arc<Mutex<PendingMap>> = Arc::new(Mutex::new(BTreeMap::new()));
        let subscriptions: Arc<Mutex<BTreeMap<u64, SubscriptionState>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let writer_handle = tokio::spawn(writer_task(
            write_half,
            priority_rx,
            normal_rx,
            Arc::clone(&codec),
        ));
        let reader_handle = tokio::spawn(reader_task(
            read_half,
            Arc::clone(&codec),
            Arc::clone(&pending),
            Arc::clone(&subscriptions),
        ));
        Ok(Self {
            inner: Arc::new(ClientInner {
                priority_tx,
                normal_tx,
                pending,
                subscriptions,
                codec,
                next_id: AtomicU64::new(1),
                next_subscription_id: AtomicU64::new(1),
                subscription_capacity: subscription_capacity.max(1),
                reader_task: reader_handle.abort_handle(),
                writer_task: writer_handle.abort_handle(),
            }),
        })
    }

    async fn call_value(
        &self,
        method: &str,
        params: Option<Value>,
        priority: bool,
    ) -> Result<Value, HostError> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        lock_unpoison(&self.inner.pending).insert(id, tx);
        let request = JsonRpcRequest {
            jsonrpc: "2.0".to_owned(),
            id,
            method: method.to_owned(),
            params,
        };
        let sent = if priority {
            self.inner.priority_tx.send(request)
        } else {
            self.inner.normal_tx.send(request)
        };
        if sent.is_err() {
            let _ignored = lock_unpoison(&self.inner.pending).remove(&id);
            return Err(HostError::Internal("daemon connection closed".to_owned()));
        }
        match rx.await {
            Ok(result) => result,
            Err(_recv_error) => Err(HostError::Internal("daemon connection closed".to_owned())),
        }
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Option<Value>,
        priority: bool,
    ) -> Result<T, HostError> {
        let value = self.call_value(method, params, priority).await?;
        serde_json::from_value(value).map_err(|error| {
            HostError::InvalidRequest(format!("invalid RPC response for `{method}`: {error}"))
        })
    }
}

impl HostClient for UnixSocketHostClient {
    fn handshake(
        &self,
        req: HandshakeRequest,
    ) -> BoxFuture<'_, Result<HostCapabilities, HostError>> {
        Box::pin(async move {
            let params = params_value(&req)?;
            let caps: HostCapabilities = self.call("host.handshake", Some(params), false).await?;
            let client_version = build_version();
            if caps.harutal_version != client_version {
                return Err(HostError::VersionMismatch {
                    client: client_version.to_owned(),
                    server: caps.harutal_version,
                });
            }
            let _effective = self.inner.codec.set_max_frame_bytes(caps.max_frame_bytes);
            Ok(caps)
        })
    }

    fn open_workspace(
        &self,
        path: PathBuf,
    ) -> BoxFuture<'_, Result<Vec<SessionListItem>, HostError>> {
        Box::pin(async move {
            let params = params_value(&PathParams { path })?;
            self.call("workspace.open", Some(params), false).await
        })
    }

    fn create_session(
        &self,
        workspace: PathBuf,
    ) -> BoxFuture<'_, Result<SessionListItem, HostError>> {
        Box::pin(async move {
            let params = params_value(&WorkspaceParams { workspace })?;
            self.call("session.create", Some(params), false).await
        })
    }

    fn delete_session(&self, session_id: SessionId) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move {
            let params = params_value(&SessionIdParams { session_id })?;
            self.call("session.delete", Some(params), false).await
        })
    }

    fn rename_session(
        &self,
        session_id: SessionId,
        title: String,
    ) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move {
            let params = params_value(&RenameParams { session_id, title })?;
            self.call("session.rename", Some(params), false).await
        })
    }

    fn repair_session(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<RepairReportDto, HostError>> {
        Box::pin(async move {
            let params = params_value(&SessionIdParams { session_id })?;
            self.call("session.repair", Some(params), false).await
        })
    }

    fn subscribe_session(
        &self,
        req: SubscribeRequest,
    ) -> BoxFuture<'_, Result<(SubscribeAck, mpsc::Receiver<HostEvent>), HostError>> {
        Box::pin(async move {
            let subscription_id = self
                .inner
                .next_subscription_id
                .fetch_add(1, Ordering::Relaxed);
            let capacity = self.inner.subscription_capacity.max(1).saturating_add(1);
            let (tx, rx) = mpsc::channel(capacity);
            let last_seq = req.since_seq;
            let session_id = req.session_id;
            lock_unpoison(&self.inner.subscriptions).insert(
                subscription_id,
                SubscriptionState {
                    session_id,
                    tx,
                    needs_resync: false,
                    last_seq,
                },
            );
            let wire = SubscribeWireRequest {
                subscription_id,
                request: req,
            };
            let params = match params_value(&wire) {
                Ok(params) => params,
                Err(error) => {
                    let _ignored =
                        lock_unpoison(&self.inner.subscriptions).remove(&subscription_id);
                    return Err(error);
                }
            };
            match self.call("session.subscribe", Some(params), false).await {
                Ok(ack) => Ok((ack, rx)),
                Err(error) => {
                    let _ignored =
                        lock_unpoison(&self.inner.subscriptions).remove(&subscription_id);
                    Err(error)
                }
            }
        })
    }

    fn unsubscribe_session(&self, session_id: SessionId) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move {
            {
                let mut map = lock_unpoison(&self.inner.subscriptions);
                let ids: Vec<u64> = map
                    .iter()
                    .filter(|(_id, state)| state.session_id == session_id)
                    .map(|(id, _state)| *id)
                    .collect();
                for id in ids {
                    map.remove(&id);
                }
            }
            let params = params_value(&SessionIdParams { session_id })?;
            self.call("session.unsubscribe", Some(params), false).await
        })
    }

    fn send_message(&self, req: SendMessageRequest) -> BoxFuture<'_, Result<SendAck, HostError>> {
        Box::pin(async move {
            let params = params_value(&req)?;
            self.call("session.send_message", Some(params), false).await
        })
    }

    fn stop_session(&self, session_id: SessionId) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move {
            let params = params_value(&SessionIdParams { session_id })?;
            self.call("session.stop", Some(params), true).await
        })
    }

    fn decide_approval(
        &self,
        session_id: SessionId,
        approval_id: ApprovalId,
        decision: ApprovalDecision,
    ) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move {
            let params = params_value(&DecideApprovalParams {
                session_id,
                approval_id,
                decision,
            })?;
            self.call("session.decide_approval", Some(params), false)
                .await
        })
    }

    fn full_compaction(&self, session_id: SessionId) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move {
            let params = params_value(&SessionIdParams { session_id })?;
            self.call("session.full_compaction", Some(params), false)
                .await
        })
    }

    fn put_blob_chunk(
        &self,
        req: BlobPutChunkRequest,
    ) -> BoxFuture<'_, Result<BlobPutAck, HostError>> {
        Box::pin(async move {
            let params = params_value(&req)?;
            self.call("blob.put_chunk", Some(params), false).await
        })
    }

    fn get_blob_chunk(
        &self,
        req: BlobGetChunkRequest,
    ) -> BoxFuture<'_, Result<BlobChunk, HostError>> {
        Box::pin(async move {
            let params = params_value(&req)?;
            self.call("blob.get_chunk", Some(params), false).await
        })
    }

    fn fetch_source_page(
        &self,
        req: SourcePageRequest,
    ) -> BoxFuture<'_, Result<SourcePageOutput, HostError>> {
        Box::pin(async move {
            let params = params_value(&req)?;
            self.call("source.fetch_page", Some(params), false).await
        })
    }

    fn get_config(&self) -> BoxFuture<'_, Result<LoadedConfigView, HostError>> {
        Box::pin(async move { self.call("config.get", None, false).await })
    }

    fn apply_config_edit(
        &self,
        req: ConfigEditRequest,
    ) -> BoxFuture<'_, Result<ConfigCommitOutcome, HostError>> {
        Box::pin(async move {
            let params = params_value(&req)?;
            self.call("config.apply_edit", Some(params), false).await
        })
    }

    fn save_credential(
        &self,
        provider_id: ProviderId,
        secret: SecretString,
    ) -> BoxFuture<'_, Result<CredentialStatus, HostError>> {
        Box::pin(async move {
            let params = params_value(&SaveCredentialWire {
                provider_id: &provider_id,
                secret: secret.expose_secret(),
            })?;
            self.call("config.save_credential", Some(params), false)
                .await
        })
    }

    fn delete_credential(
        &self,
        provider_id: ProviderId,
    ) -> BoxFuture<'_, Result<CredentialStatus, HostError>> {
        Box::pin(async move {
            let params = params_value(&ProviderIdParams { provider_id })?;
            self.call("config.delete_credential", Some(params), false)
                .await
        })
    }

    fn refresh_models(
        &self,
        provider_id: ProviderId,
        generation: u64,
    ) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move {
            let params = params_value(&ProviderGenerationParams {
                provider_id,
                generation,
            })?;
            self.call("models.refresh", Some(params), false).await
        })
    }

    fn cancel_model_refresh(
        &self,
        provider_id: ProviderId,
        generation: u64,
    ) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move {
            let params = params_value(&ProviderGenerationParams {
                provider_id,
                generation,
            })?;
            self.call("models.cancel_refresh", Some(params), true).await
        })
    }

    fn about_info(
        &self,
        workspace: Option<PathBuf>,
    ) -> BoxFuture<'_, Result<AboutInfo, HostError>> {
        Box::pin(async move {
            let params = params_value(&AboutInfoParams { workspace })?;
            self.call("host.about_info", Some(params), false).await
        })
    }

    fn export_session(
        &self,
        req: ExportSessionRequest,
    ) -> BoxFuture<'_, Result<ExportSessionResponse, HostError>> {
        Box::pin(async move {
            let params = params_value(&req)?;
            self.call("session.export", Some(params), false).await
        })
    }

    fn workspace_trust_status(
        &self,
        workspace: PathBuf,
    ) -> BoxFuture<'_, Result<TrustStatus, HostError>> {
        Box::pin(async move {
            let params = params_value(&WorkspaceParams { workspace })?;
            self.call("workspace.trust_status", Some(params), false)
                .await
        })
    }

    fn workspace_set_trust(
        &self,
        workspace: PathBuf,
        trusted: bool,
    ) -> BoxFuture<'_, Result<TrustStatus, HostError>> {
        Box::pin(async move {
            let params = params_value(&WorkspaceTrustParams { workspace, trusted })?;
            self.call("workspace.set_trust", Some(params), false).await
        })
    }

    fn skills_list(
        &self,
        workspace: Option<PathBuf>,
    ) -> BoxFuture<'_, Result<SkillsCatalogView, HostError>> {
        Box::pin(async move {
            let params = params_value(&OptionalWorkspaceParams { workspace })?;
            self.call("skills.list", Some(params), false).await
        })
    }

    fn skills_reload(
        &self,
        workspace: Option<PathBuf>,
    ) -> BoxFuture<'_, Result<SkillsCatalogView, HostError>> {
        Box::pin(async move {
            let params = params_value(&OptionalWorkspaceParams { workspace })?;
            self.call("skills.reload", Some(params), false).await
        })
    }

    fn skills_set_status(
        &self,
        name: SkillName,
        scope: SkillScope,
        status: SkillStatus,
    ) -> BoxFuture<'_, Result<SkillsCatalogView, HostError>> {
        Box::pin(async move {
            let params = params_value(&SkillStatusParams {
                name,
                scope,
                status,
            })?;
            self.call("skills.set_status", Some(params), false).await
        })
    }

    fn skills_move_to_trash(
        &self,
        name: SkillName,
        scope: SkillScope,
        workspace: Option<PathBuf>,
    ) -> BoxFuture<'_, Result<SkillTrashEntry, HostError>> {
        Box::pin(async move {
            let params = params_value(&SkillScopeWorkspaceParams {
                name,
                scope,
                workspace,
            })?;
            self.call("skills.move_to_trash", Some(params), false).await
        })
    }

    fn skills_trash_list(&self) -> BoxFuture<'_, Result<Vec<SkillTrashEntry>, HostError>> {
        Box::pin(async move { self.call("skills.trash_list", None, false).await })
    }

    fn skills_trash_restore(
        &self,
        trash_id: SkillTrashId,
        workspace: Option<PathBuf>,
    ) -> BoxFuture<'_, Result<SkillsCatalogView, HostError>> {
        Box::pin(async move {
            let params = params_value(&TrashRestoreParams {
                trash_id,
                workspace,
            })?;
            self.call("skills.trash_restore", Some(params), false).await
        })
    }

    fn skills_trash_delete(&self, trash_id: SkillTrashId) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move {
            let params = params_value(&TrashIdParams { trash_id })?;
            self.call("skills.trash_delete", Some(params), false).await
        })
    }

    fn skills_suggestions_list(
        &self,
        session_id: Option<SessionId>,
    ) -> BoxFuture<'_, Result<Vec<PendingSkillSuggestion>, HostError>> {
        Box::pin(async move {
            let params = params_value(&OptionalSessionParams { session_id })?;
            self.call("skills.suggestions_list", Some(params), false)
                .await
        })
    }

    fn skills_suggestion_update(
        &self,
        id: SkillSuggestionId,
        name: SkillName,
        description: String,
    ) -> BoxFuture<'_, Result<PendingSkillSuggestion, HostError>> {
        Box::pin(async move {
            let params = params_value(&SuggestionUpdateParams {
                id,
                name,
                description,
            })?;
            self.call("skills.suggestion_update", Some(params), false)
                .await
        })
    }

    fn skills_suggestion_reject(
        &self,
        id: SkillSuggestionId,
    ) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move {
            let params = params_value(&SuggestionIdParams { id })?;
            self.call("skills.suggestion_reject", Some(params), false)
                .await
        })
    }

    fn skills_suggestion_preview_block(
        &self,
        id: SkillSuggestionId,
        block_id: BlockId,
    ) -> BoxFuture<'_, Result<RecalledBlockExcerpt, HostError>> {
        Box::pin(async move {
            let params = params_value(&SuggestionBlockParams { id, block_id })?;
            self.call("skills.suggestion_preview_block", Some(params), false)
                .await
        })
    }

    fn skills_suggestion_launch_handoff(
        &self,
        id: SkillSuggestionId,
        scope: SkillScope,
        workspace: Option<PathBuf>,
    ) -> BoxFuture<'_, Result<SessionListItem, HostError>> {
        Box::pin(async move {
            let params = params_value(&SuggestionHandoffParams {
                id,
                scope,
                workspace,
            })?;
            self.call("skills.suggestion_launch_handoff", Some(params), false)
                .await
        })
    }

    fn skills_repos_list(&self) -> BoxFuture<'_, Result<Vec<GitSkillRepoView>, HostError>> {
        Box::pin(async move { self.call("skills.repos_list", None, false).await })
    }

    fn skills_repo_add(
        &self,
        url: String,
        label: Option<String>,
    ) -> BoxFuture<'_, Result<GitSkillRepoView, HostError>> {
        Box::pin(async move {
            let params = params_value(&RepoAddParams { url, label })?;
            self.call("skills.repo_add", Some(params), false).await
        })
    }

    fn skills_repo_remove(&self, repo_id: String) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move {
            let params = params_value(&RepoIdParams { repo_id })?;
            self.call("skills.repo_remove", Some(params), false).await
        })
    }

    fn skills_repos_check_updates(
        &self,
        repo_id: Option<String>,
    ) -> BoxFuture<'_, Result<Vec<GitSkillRepoView>, HostError>> {
        Box::pin(async move {
            let params = params_value(&OptionalRepoIdParams { repo_id })?;
            self.call("skills.repos_check_updates", Some(params), false)
                .await
        })
    }

    fn skills_repo_install(
        &self,
        repo_id: String,
        skill_name: SkillName,
        scope: SkillScope,
        workspace: Option<PathBuf>,
    ) -> BoxFuture<'_, Result<SkillSummary, HostError>> {
        Box::pin(async move {
            let params = params_value(&RepoInstallParams {
                repo_id,
                skill_name,
                scope,
                workspace,
            })?;
            self.call("skills.repo_install", Some(params), false).await
        })
    }

    fn skills_preview(
        &self,
        target: SkillPreviewTarget,
    ) -> BoxFuture<'_, Result<SkillPreviewDocument, HostError>> {
        Box::pin(async move {
            let params = params_value(&SkillsPreviewParams { target })?;
            self.call("skills.preview", Some(params), false).await
        })
    }

    fn warnings_app_diagnostics(
        &self,
        workspace: Option<PathBuf>,
    ) -> BoxFuture<'_, Result<Vec<AppWarning>, HostError>> {
        Box::pin(async move {
            let params = params_value(&OptionalWorkspaceParams { workspace })?;
            self.call("warnings.app_diagnostics", Some(params), false)
                .await
        })
    }
}

async fn writer_task(
    mut write_half: OwnedWriteHalf,
    mut priority_rx: mpsc::UnboundedReceiver<JsonRpcRequest>,
    mut normal_rx: mpsc::UnboundedReceiver<JsonRpcRequest>,
    codec: Arc<BoundedNdjsonCodec>,
) {
    loop {
        let request = tokio::select! {
            biased;
            Some(request) = priority_rx.recv() => request,
            Some(request) = normal_rx.recv() => request,
            else => break,
        };
        if codec.write_frame(&mut write_half, &request).await.is_err() {
            break;
        }
    }
    let _ignored = write_half.shutdown().await;
}

async fn reader_task(
    read_half: OwnedReadHalf,
    codec: Arc<BoundedNdjsonCodec>,
    pending: Arc<Mutex<PendingMap>>,
    subscriptions: Arc<Mutex<BTreeMap<u64, SubscriptionState>>>,
) {
    let mut reader = BufReader::new(read_half);
    loop {
        match codec.read_frame::<_, JsonRpcMessage>(&mut reader).await {
            Ok(Some(JsonRpcMessage::Response(response))) => resolve_response(&pending, response),
            Ok(Some(JsonRpcMessage::Notification(notification))) => {
                route_notification(&subscriptions, notification);
            }
            Ok(Some(JsonRpcMessage::Request(_request))) => {}
            Ok(None) => break,
            Err(_error) => break,
        }
    }
    let leftovers = {
        let mut map = lock_unpoison(&pending);
        std::mem::take(&mut *map)
    };
    for (_id, tx) in leftovers {
        let _ignored = tx.send(Err(HostError::Internal(
            "daemon connection closed".to_owned(),
        )));
    }
    lock_unpoison(&subscriptions).clear();
}

fn resolve_response(pending: &Arc<Mutex<PendingMap>>, response: JsonRpcResponse) {
    let sender = lock_unpoison(pending).remove(&response.id);
    let Some(sender) = sender else {
        return;
    };
    let outcome = if let Some(error) = response.error {
        let message = error.message;
        let data = error.data;
        Err(data.unwrap_or(HostError::Internal(message)))
    } else {
        Ok(response.result.unwrap_or(Value::Null))
    };
    let _ignored = sender.send(outcome);
}

fn route_notification(
    subscriptions: &Arc<Mutex<BTreeMap<u64, SubscriptionState>>>,
    notification: JsonRpcNotification,
) {
    if notification.method != "host.event" {
        return;
    }
    let Some(params) = notification.params else {
        return;
    };
    let Ok(payload) = serde_json::from_value::<HostEventNotification>(params) else {
        return;
    };
    let mut map = lock_unpoison(subscriptions);
    if let Some(subscription_id) = payload.subscription_id {
        if let Some(state) = map.get_mut(&subscription_id) {
            deliver_event(state, payload.event);
        }
        if map
            .get(&subscription_id)
            .is_some_and(|state| state.tx.is_closed())
        {
            map.remove(&subscription_id);
        }
    } else {
        let mut dead = Vec::new();
        for (id, state) in &mut *map {
            if state.tx.is_closed() {
                dead.push(*id);
                continue;
            }
            deliver_event(state, payload.event.clone());
        }
        for id in dead {
            map.remove(&id);
        }
    }
}

fn deliver_event(state: &mut SubscriptionState, event: HostEvent) {
    if matches!(&event, HostEvent::ResyncRequired { .. }) {
        state.needs_resync = true;
        // Normal events never consume the reserved final slot (`capacity() <= 1` check below),
        // so a ResyncRequired control frame always has room unless one is already queued.
        if state.tx.capacity() > 0 {
            let _ignored = state.tx.try_send(event);
        }
        return;
    }
    if state.needs_resync {
        return;
    }
    let event_seq = match &event {
        HostEvent::EventAppended { envelope, .. } => Some(envelope.seq),
        _ => None,
    };
    let durable = matches!(
        &event,
        HostEvent::EventAppended { .. }
            | HostEvent::ApprovalRequired { .. }
            | HostEvent::ApprovalDecided { .. }
            | HostEvent::ConfigUpdated { .. }
            | HostEvent::SnapshotChunk(_)
            | HostEvent::SkillSuggested { .. }
            | HostEvent::SkillsCatalogUpdated
    );
    if state.tx.capacity() <= 1 {
        if durable {
            state.needs_resync = true;
            let last_seq = event_seq.or(state.last_seq);
            let _ignored = state.tx.try_send(HostEvent::ResyncRequired {
                session_id: state.session_id,
                last_seq,
            });
        }
        return;
    }
    match state.tx.try_send(event) {
        Ok(()) => {
            if let Some(seq) = event_seq {
                state.last_seq = Some(seq);
            }
        }
        Err(mpsc::error::TrySendError::Full(_dropped)) => {
            if durable {
                state.needs_resync = true;
                let last_seq = event_seq.or(state.last_seq);
                let _ignored = state.tx.try_send(HostEvent::ResyncRequired {
                    session_id: state.session_id,
                    last_seq,
                });
            }
        }
        Err(mpsc::error::TrySendError::Closed(_closed)) => {
            state.needs_resync = true;
        }
    }
}

fn params_value<T: Serialize>(value: &T) -> Result<Value, HostError> {
    serde_json::to_value(value).map_err(|error| {
        HostError::InvalidRequest(format!("RPC param serialization failed: {error}"))
    })
}

fn lock_unpoison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Debug, Serialize)]
struct PathParams {
    path: PathBuf,
}

#[derive(Debug, Serialize)]
struct WorkspaceParams {
    workspace: PathBuf,
}

#[derive(Debug, Serialize)]
struct SessionIdParams {
    session_id: SessionId,
}

#[derive(Debug, Serialize)]
struct RenameParams {
    session_id: SessionId,
    title: String,
}

#[derive(Debug, Serialize)]
struct DecideApprovalParams {
    session_id: SessionId,
    approval_id: ApprovalId,
    decision: ApprovalDecision,
}

#[derive(Debug, Serialize)]
struct ProviderIdParams {
    provider_id: ProviderId,
}

#[derive(Debug, Serialize)]
struct ProviderGenerationParams {
    provider_id: ProviderId,
    generation: u64,
}

#[derive(Debug, Serialize)]
struct AboutInfoParams {
    workspace: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
struct SaveCredentialWire<'a> {
    provider_id: &'a ProviderId,
    secret: &'a str,
}

#[derive(Debug, Serialize)]
struct SubscribeWireRequest {
    subscription_id: u64,
    #[serde(flatten)]
    request: SubscribeRequest,
}

#[derive(Debug, Serialize)]
struct WorkspaceTrustParams {
    workspace: PathBuf,
    trusted: bool,
}

#[derive(Debug, Serialize)]
struct OptionalWorkspaceParams {
    workspace: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
struct SkillStatusParams {
    name: SkillName,
    scope: SkillScope,
    status: SkillStatus,
}

#[derive(Debug, Serialize)]
struct SkillScopeWorkspaceParams {
    name: SkillName,
    scope: SkillScope,
    workspace: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
struct TrashRestoreParams {
    trash_id: SkillTrashId,
    workspace: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
struct TrashIdParams {
    trash_id: SkillTrashId,
}

#[derive(Debug, Serialize)]
struct OptionalSessionParams {
    session_id: Option<SessionId>,
}

#[derive(Debug, Serialize)]
struct SuggestionUpdateParams {
    id: SkillSuggestionId,
    name: SkillName,
    description: String,
}

#[derive(Debug, Serialize)]
struct SuggestionIdParams {
    id: SkillSuggestionId,
}

#[derive(Debug, Serialize)]
struct SuggestionBlockParams {
    id: SkillSuggestionId,
    block_id: BlockId,
}

#[derive(Debug, Serialize)]
struct SuggestionHandoffParams {
    id: SkillSuggestionId,
    scope: SkillScope,
    workspace: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
struct RepoAddParams {
    url: String,
    label: Option<String>,
}

#[derive(Debug, Serialize)]
struct RepoIdParams {
    repo_id: String,
}

#[derive(Debug, Serialize)]
struct OptionalRepoIdParams {
    repo_id: Option<String>,
}

#[derive(Debug, Serialize)]
struct RepoInstallParams {
    repo_id: String,
    skill_name: SkillName,
    scope: SkillScope,
    workspace: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
struct SkillsPreviewParams {
    target: SkillPreviewTarget,
}

#[derive(Debug, serde::Deserialize)]
struct HostEventNotification {
    #[serde(default)]
    subscription_id: Option<u64>,
    event: HostEvent,
}
