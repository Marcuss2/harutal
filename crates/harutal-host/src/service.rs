//! Core [`HostService`] owning session actors, config writes, blobs, credentials, and fan-out.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use harutal_agent::protocol::{
    ChildSessionObserver, SessionCommand, SessionCommandHandler as _, SessionStatus,
    SourceReattachment, UiEvent, UserImageAttachment,
};
use harutal_agent::{
    ContextBudget, ContextTools, EventSink, MontyRuntime, MontyRuntimeConfig, ProgramClockPause,
    SessionActor, SessionActorConfig, SessionEventSink, SessionResetSink,
};
use harutal_config::credentials::{CredentialName, CredentialRef, CredentialStore};
use harutal_config::schema::{ConfigError, ConfigV1};
use harutal_config::store::{ConfigStore, LoadedConfig};
use harutal_config::xdg::XdgRoots;
use harutal_core::events::{EventEnvelope, SessionEvent, SessionHeader};
use harutal_core::ids::{ApprovalId, ModelId, ProviderId, Seq, SessionId, Sha256Digest};
use harutal_core::llm::{ModelCapabilities, ModelDiscoveryRequest, ProviderErrorSummary};
use harutal_core::policy::ApprovalDecision;
use harutal_core::tools::ContextSourceArgs;
use harutal_core::traits::{CancelToken, CodeRuntime, LlmClient};
use harutal_host_proto::types::MAX_BLOB_CHUNK_RAW_BYTES;
use harutal_host_proto::{
    AboutInfo, BlobChunk, BlobGetChunkRequest, BlobPutAck, BlobPutChunkRequest, CompactionState,
    ConfigCommitOutcome, ConfigEditOp, ConfigEditRequest, ConfigRevision, CredentialStatus,
    DEFAULT_MAX_FRAME_BYTES, ExportSessionRequest, ExportSessionResponse, FieldError,
    HARD_MAX_FRAME_BYTES, HandshakeRequest, HostCapabilities, HostError, HostEvent,
    LoadedConfigView, PROTOCOL_VERSION, RepairReportDto, RetryViewDto, SendAck, SendMessageRequest,
    SessionActivity, SessionListItem, SessionOverrides, SessionStatusKind, SnapshotChunk,
    SourcePageOutput, SourcePageRequest, StagedBlobRef, StreamChannel, SubscribeAck,
    SubscribeRequest, TurnPhase, UploadId, build_version,
};
use harutal_llm::{
    ConcurrencyLimitedLlmClient, HttpLlmClient, ModelConcurrencyGate, ProviderResolver,
    cached_resolved_response_states,
};
use harutal_store::blobs::{self, BlobLimits, BlobStore};
use harutal_store::export::export_session as build_store_export;
use harutal_store::fs::SessionDir;
use harutal_store::jsonl::JsonlLog;
use harutal_store::lock::SessionLock;
use jiff::Timestamp;
use secrecy::SecretString;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use toml_edit::{DocumentMut, Item, Table, TableLike};

use crate::resolver::{HostProviderResolver, resolve_worker_binary};

const DEFAULT_SUBSCRIBER_CAPACITY: usize = 4096;
const SNAPSHOT_CHUNK_BUDGET_BYTES: usize = 3 * 1024 * 1024;
const LICENSE_NAME: &str = "GPL-3.0-only";

/// Startup configuration for [`HostService`].
#[derive(Debug, Clone)]
pub struct HostServiceConfig {
    /// Explicit XDG roots.
    pub xdg: XdgRoots,
    /// Optional explicit Monty worker binary path (overrides `HARUTAL_MONTY_WORKER_BIN`).
    pub worker_binary: Option<PathBuf>,
    /// Non-mutating in-memory overrides applied to created/opened session actors.
    pub overrides: SessionOverrides,
    /// Per-subscriber bounded event channel capacity.
    pub subscriber_capacity: usize,
    /// `true` when running inside the opt-in `harutald` daemon.
    pub daemon_mode: bool,
}

impl HostServiceConfig {
    /// Creates a default single-process host configuration using `xdg`.
    #[must_use]
    pub const fn new(xdg: XdgRoots) -> Self {
        Self {
            xdg,
            worker_binary: None,
            overrides: SessionOverrides {
                provider: None,
                model: None,
                reasoning: None,
                permission_mode: None,
                subagents_enabled: None,
                ast_tools_enabled: None,
                max_steps_per_turn: None,
            },
            subscriber_capacity: DEFAULT_SUBSCRIBER_CAPACITY,
            daemon_mode: false,
        }
    }
}

struct SubscriberEntry {
    id: u64,
    subscribe_tree: bool,
    tx: mpsc::Sender<HostEvent>,
    needs_resync: AtomicBool,
}

#[derive(Default)]
struct SubscriberRegistry {
    next_id: u64,
    /// Subscribers keyed by target session id (either root or child).
    by_session: BTreeMap<SessionId, Vec<Arc<SubscriberEntry>>>,
    /// Known child -> root session mapping so `subscribe_tree` roots observe child events.
    child_to_root: BTreeMap<SessionId, SessionId>,
}

impl SubscriberRegistry {
    fn register(
        &mut self,
        session_id: SessionId,
        subscribe_tree: bool,
        capacity: usize,
    ) -> (Arc<SubscriberEntry>, mpsc::Receiver<HostEvent>) {
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        let (tx, rx) = mpsc::channel(capacity.max(1).saturating_add(1));
        let entry = Arc::new(SubscriberEntry {
            id,
            subscribe_tree,
            tx,
            needs_resync: AtomicBool::new(false),
        });
        self.by_session
            .entry(session_id)
            .or_default()
            .push(Arc::clone(&entry));
        (entry, rx)
    }

    fn clear_session(&mut self, session_id: SessionId) {
        self.by_session.remove(&session_id);
    }

    fn has_subscribers(&mut self, session_id: SessionId) -> bool {
        let Some(entries) = self.by_session.get_mut(&session_id) else {
            return false;
        };
        entries.retain(|entry| !entry.tx.is_closed());
        if entries.is_empty() {
            self.by_session.remove(&session_id);
            return false;
        }
        true
    }

    fn remove_entry(&mut self, session_id: SessionId, entry_id: u64) {
        if let Some(list) = self.by_session.get_mut(&session_id) {
            list.retain(|entry| entry.id != entry_id);
            if list.is_empty() {
                self.by_session.remove(&session_id);
            }
        }
    }

    fn record_child_root(&mut self, child_id: SessionId, root_id: SessionId) {
        self.child_to_root.insert(child_id, root_id);
    }

    fn emit(
        &mut self,
        session_id: SessionId,
        event: &HostEvent,
        durable: bool,
        last_seq: Option<Seq>,
    ) {
        let root_id = self.child_to_root.get(&session_id).copied();
        let mut dead: Vec<(SessionId, u64)> = Vec::new();
        let mut deliver = |target_id: SessionId, tree_only: bool| {
            let Some(entries) = self.by_session.get(&target_id) else {
                return;
            };
            for entry in entries {
                if tree_only && !entry.subscribe_tree {
                    continue;
                }
                if entry.tx.is_closed() {
                    dead.push((target_id, entry.id));
                    continue;
                }
                if entry.needs_resync.load(Ordering::Acquire) {
                    continue;
                }
                if entry.tx.capacity() <= 1 {
                    if durable {
                        entry.needs_resync.store(true, Ordering::Release);
                        let _ignored = entry.tx.try_send(HostEvent::ResyncRequired {
                            session_id,
                            last_seq,
                        });
                    }
                    continue;
                }
                if let Err(mpsc::error::TrySendError::Closed(_)) = entry.tx.try_send(event.clone())
                {
                    dead.push((target_id, entry.id));
                }
            }
        };
        deliver(session_id, false);
        if let Some(root) = root_id
            && root != session_id
        {
            deliver(root, true);
        }
        for (target_id, entry_id) in dead {
            self.remove_entry(target_id, entry_id);
        }
    }

    fn broadcast_global(&mut self, event: &HostEvent) {
        let mut dead: Vec<(SessionId, u64)> = Vec::new();
        for (&session_id, entries) in &self.by_session {
            for entry in entries {
                if entry.tx.is_closed() {
                    dead.push((session_id, entry.id));
                    continue;
                }
                if entry.needs_resync.load(Ordering::Acquire) {
                    continue;
                }
                if entry.tx.capacity() <= 1 {
                    entry.needs_resync.store(true, Ordering::Release);
                    let _ignored = entry.tx.try_send(HostEvent::ResyncRequired {
                        session_id,
                        last_seq: None,
                    });
                    continue;
                }
                if let Err(mpsc::error::TrySendError::Closed(_)) = entry.tx.try_send(event.clone())
                {
                    dead.push((session_id, entry.id));
                }
            }
        }
        for (session_id, entry_id) in dead {
            self.remove_entry(session_id, entry_id);
        }
    }
}

enum ActorWork {
    Command {
        command: SessionCommand,
        cancel: Option<CancelToken>,
        reply: oneshot::Sender<Result<(), HostError>>,
    },
    Close {
        reply: oneshot::Sender<()>,
    },
}

#[derive(Default)]
struct SessionLiveState {
    last_seq: Option<Seq>,
    reserved_seq: Option<Seq>,
    running: bool,
    pending_approvals: BTreeSet<ApprovalId>,
    status: SessionStatusKind,
}

impl SessionLiveState {
    /// Whether the session has active work, pending approvals, or running compaction.
    fn is_active(&self) -> bool {
        self.running
            || !self.pending_approvals.is_empty()
            || matches!(
                self.status,
                SessionStatusKind::Running
                    | SessionStatusKind::AwaitingApproval
                    | SessionStatusKind::Compacting
                    | SessionStatusKind::WaitingForChildren
            )
    }
}

/// Aggregate live daemon status shown by the `harutald` system tray (ADR 0051).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DaemonStatus {
    /// Number of sessions with active work, pending approvals, or compaction.
    pub active_sessions: u32,
    /// Total pending approvals across active sessions.
    pub pending_approvals: u32,
}

struct ManagedSession {
    work_tx: mpsc::UnboundedSender<ActorWork>,
    cancel: Arc<Mutex<CancelToken>>,
    live: Arc<Mutex<SessionLiveState>>,
    last_activity: Arc<Mutex<Instant>>,
    _runtime: Arc<MontyRuntime>,
}

struct PendingBlobUpload {
    session_id: SessionId,
    total_bytes: u64,
    sha256: Sha256Digest,
    name: Option<String>,
    bytes: Vec<u8>,
}

/// Shared host backend managing sessions, config edits, credentials, blobs, and discovery.
pub struct HostService {
    xdg: XdgRoots,
    worker_binary: Option<PathBuf>,
    overrides: SessionOverrides,
    subscriber_capacity: usize,
    daemon_mode: bool,
    config_store: ConfigStore,
    credentials: CredentialStore,
    resolver: Arc<HostProviderResolver>,
    llm: Arc<dyn LlmClient>,
    concurrency_gate: Arc<ModelConcurrencyGate>,
    config_lock: Mutex<(ConfigRevision, LoadedConfig)>,
    sessions: tokio::sync::Mutex<BTreeMap<SessionId, ManagedSession>>,
    actor_init_lock: tokio::sync::Mutex<()>,
    send_cas_lock: tokio::sync::Mutex<()>,
    subscribers: Arc<Mutex<SubscriberRegistry>>,
    uploads: Mutex<BTreeMap<UploadId, PendingBlobUpload>>,
    model_refreshes: Arc<Mutex<BTreeMap<(ProviderId, u64), CancelToken>>>,
    next_generation: AtomicU64,
    suggestions_lock: Mutex<()>,
    handoffs: Arc<Mutex<BTreeMap<SessionId, crate::skills::HandoffPlan>>>,
}

struct HostChildObserver {
    root_session_id: SessionId,
    subscribers: Arc<Mutex<SubscriberRegistry>>,
    xdg: XdgRoots,
}

impl ChildSessionObserver for HostChildObserver {
    fn on_child_event(&self, child_session_id: SessionId, event: UiEvent) {
        if matches!(event, UiEvent::Warning(_)) {
            return;
        }
        let (host_event, durable, last_seq) = translate_ui_event(child_session_id, event);
        let suggestion = skill_suggestion_id(&host_event).and_then(|id| {
            harutal_skills::PendingSuggestionsStore::new(self.xdg.pending_skills_dir())
                .get(id)
                .ok()
        });
        let mut registry = lock_unpoison(&self.subscribers);
        registry.record_child_root(child_session_id, self.root_session_id);
        registry.emit(child_session_id, &host_event, durable, last_seq);
        if let Some(suggestion) = suggestion {
            registry.emit(
                child_session_id,
                &HostEvent::SkillSuggested {
                    session_id: child_session_id,
                    suggestion,
                },
                true,
                None,
            );
        }
    }
}

impl HostService {
    /// Opens a [`HostService`] backed by the real [`HttpLlmClient`].
    ///
    /// # Errors
    ///
    /// Returns [`HostError`] when `config.toml` cannot be parsed or fails validation.
    pub fn new(config: HostServiceConfig) -> Result<Arc<Self>, HostError> {
        let config_store = ConfigStore::from_roots(&config.xdg);
        let loaded = config_store
            .load()
            .map_err(|error| HostError::Internal(format!("config load failed: {error}")))?;
        let credentials = CredentialStore::with_os_keychain(config.xdg.credentials_file());
        let resolver = Arc::new(HostProviderResolver::new(
            loaded.config().clone(),
            CredentialStore::with_os_keychain(config.xdg.credentials_file()),
            config.xdg.cache_dir(),
        ));
        let resolver_trait: Arc<dyn ProviderResolver> =
            Arc::<HostProviderResolver>::clone(&resolver);
        let concurrency_gate = Arc::new(ModelConcurrencyGate::new());
        concurrency_gate.apply_limits(&concurrency_limits(loaded.config()));
        let base_llm: Arc<dyn LlmClient> =
            Arc::new(HttpLlmClient::new(resolver_trait, config.xdg.cache_dir()));
        let llm: Arc<dyn LlmClient> = Arc::new(ConcurrencyLimitedLlmClient::new(
            base_llm,
            Arc::clone(&concurrency_gate),
        ));
        Ok(Arc::new(Self {
            xdg: config.xdg,
            worker_binary: config.worker_binary,
            overrides: config.overrides,
            subscriber_capacity: config.subscriber_capacity.max(1),
            daemon_mode: config.daemon_mode,
            config_store,
            credentials,
            resolver,
            llm,
            concurrency_gate,
            config_lock: Mutex::new((ConfigRevision(1), loaded)),
            sessions: tokio::sync::Mutex::new(BTreeMap::new()),
            actor_init_lock: tokio::sync::Mutex::new(()),
            send_cas_lock: tokio::sync::Mutex::new(()),
            subscribers: Arc::new(Mutex::new(SubscriberRegistry::default())),
            uploads: Mutex::new(BTreeMap::new()),
            model_refreshes: Arc::new(Mutex::new(BTreeMap::new())),
            next_generation: AtomicU64::new(1),
            suggestions_lock: Mutex::new(()),
            handoffs: Arc::new(Mutex::new(BTreeMap::new())),
        }))
    }

    /// Opens a [`HostService`] with an injected [`LlmClient`] and [`CredentialStore`] (used by
    /// conformance and CLI integration tests).
    ///
    /// # Errors
    ///
    /// Returns [`HostError`] when `config.toml` cannot be parsed or fails validation.
    pub fn with_llm(
        config: HostServiceConfig,
        llm: Arc<dyn LlmClient>,
        credentials: CredentialStore,
        resolver_credentials: CredentialStore,
    ) -> Result<Arc<Self>, HostError> {
        let config_store = ConfigStore::from_roots(&config.xdg);
        let loaded = config_store
            .load()
            .map_err(|error| HostError::Internal(format!("config load failed: {error}")))?;
        let resolver = Arc::new(HostProviderResolver::new(
            loaded.config().clone(),
            resolver_credentials,
            config.xdg.cache_dir(),
        ));
        let concurrency_gate = Arc::new(ModelConcurrencyGate::new());
        concurrency_gate.apply_limits(&concurrency_limits(loaded.config()));
        let llm: Arc<dyn LlmClient> = Arc::new(ConcurrencyLimitedLlmClient::new(
            llm,
            Arc::clone(&concurrency_gate),
        ));
        Ok(Arc::new(Self {
            xdg: config.xdg,
            worker_binary: config.worker_binary,
            overrides: config.overrides,
            subscriber_capacity: config.subscriber_capacity.max(1),
            daemon_mode: config.daemon_mode,
            config_store,
            credentials,
            resolver,
            llm,
            concurrency_gate,
            config_lock: Mutex::new((ConfigRevision(1), loaded)),
            sessions: tokio::sync::Mutex::new(BTreeMap::new()),
            actor_init_lock: tokio::sync::Mutex::new(()),
            send_cas_lock: tokio::sync::Mutex::new(()),
            subscribers: Arc::new(Mutex::new(SubscriberRegistry::default())),
            uploads: Mutex::new(BTreeMap::new()),
            model_refreshes: Arc::new(Mutex::new(BTreeMap::new())),
            next_generation: AtomicU64::new(1),
            suggestions_lock: Mutex::new(()),
            handoffs: Arc::new(Mutex::new(BTreeMap::new())),
        }))
    }

    /// Returns the resolved XDG roots owned by this service.
    #[must_use]
    pub const fn xdg(&self) -> &XdgRoots {
        &self.xdg
    }

    /// Returns the next unique monotonic generation number.
    #[must_use]
    pub fn next_generation(&self) -> u64 {
        self.next_generation.fetch_add(1, Ordering::Relaxed)
    }

    /// Records a child-to-root relationship so `subscribe_tree` roots observe child events.
    pub fn register_child_session(&self, child_id: SessionId, root_id: SessionId) {
        lock_unpoison(&self.subscribers).record_child_root(child_id, root_id);
    }

    /// Injects a test event onto the subscriber registry for `session_id` (used to verify
    /// slow-subscriber overflow and `ResyncRequired` behavior).
    pub fn publish_event_for_session(
        &self,
        session_id: SessionId,
        event: &HostEvent,
        durable: bool,
        last_seq: Option<Seq>,
    ) {
        lock_unpoison(&self.subscribers).emit(session_id, event, durable, last_seq);
    }

    /// Validates protocol version, Harutal build version, and XDG roots, then negotiates frame size.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::ProtocolMismatch`], [`HostError::VersionMismatch`], or
    /// [`HostError::XdgMismatch`] on incompatibility.
    pub fn handshake(&self, req: &HandshakeRequest) -> Result<HostCapabilities, HostError> {
        if req.protocol_version != PROTOCOL_VERSION {
            return Err(HostError::ProtocolMismatch {
                client: req.protocol_version,
                server: PROTOCOL_VERSION,
            });
        }
        let server_version = build_version();
        if req.harutal_version != server_version {
            return Err(HostError::VersionMismatch {
                client: req.harutal_version.clone(),
                server: server_version.to_owned(),
            });
        }
        let data_dir = self.xdg.data_dir();
        let config_dir = self.xdg.config_dir();
        if req.xdg_data_dir != data_dir {
            return Err(HostError::XdgMismatch {
                field: "xdg_data_dir".to_owned(),
            });
        }
        if req.xdg_config_dir != config_dir {
            return Err(HostError::XdgMismatch {
                field: "xdg_config_dir".to_owned(),
            });
        }
        let negotiated = req
            .max_frame_bytes
            .min(DEFAULT_MAX_FRAME_BYTES)
            .clamp(1, HARD_MAX_FRAME_BYTES);
        Ok(HostCapabilities {
            protocol_version: PROTOCOL_VERSION,
            harutal_version: server_version.to_owned(),
            pid: std::process::id(),
            xdg_data_dir: data_dir,
            xdg_config_dir: config_dir,
            max_frame_bytes: negotiated,
            daemon_mode: self.daemon_mode,
        })
    }

    /// Lists sessions belonging to `path` without modifying or closing any running actors.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Internal`] if scanning the sessions directory fails.
    pub async fn open_workspace(&self, path: PathBuf) -> Result<Vec<SessionListItem>, HostError> {
        let sessions_dir = self.xdg.sessions_dir();
        let target = canonicalize_or(path);
        let live_snapshot: BTreeMap<SessionId, (SessionStatusKind, u32, Option<Seq>)> = {
            let sessions = self.sessions.lock().await;
            sessions
                .iter()
                .map(|(&id, managed)| {
                    let live = lock_unpoison(&managed.live);
                    let pending = u32::try_from(live.pending_approvals.len()).unwrap_or(u32::MAX);
                    (id, (live.status, pending, live.last_seq))
                })
                .collect()
        };
        tokio::task::spawn_blocking(move || {
            scan_workspace_sessions(&sessions_dir, &target, &live_snapshot)
        })
        .await
        .map_err(|error| HostError::Internal(format!("workspace scan join failed: {error}")))
    }

    /// Creates a new session directory and header inside `workspace`.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Internal`] if session directory or header creation fails.
    pub fn create_session(&self, workspace: PathBuf) -> Result<SessionListItem, HostError> {
        let workspace = canonicalize_or(workspace);
        let session_id = SessionId::new_v7(uuid::Timestamp::now(uuid::NoContext));
        let dir = SessionDir::for_session(&self.xdg.sessions_dir(), &session_id);
        dir.ensure_layout()
            .map_err(|error| HostError::Internal(format!("session layout failed: {error}")))?;
        let log = JsonlLog::for_session(&dir);
        let header = SessionHeader::new(
            session_id,
            Timestamp::now(),
            workspace.clone(),
            build_version().to_owned(),
        );
        log.create(&header)
            .map_err(|error| HostError::Internal(format!("session create failed: {error}")))?;
        let item = SessionListItem {
            session_id,
            workspace,
            title: None,
            lineage: None,
            updated_at: Some(header.created_at),
            last_seq: None,
            status: SessionStatusKind::Idle,
            pending_approvals: 0,
        };
        lock_unpoison(&self.subscribers).broadcast_global(&HostEvent::SessionListUpdated {
            session_id,
            summary: item.clone(),
        });
        Ok(item)
    }

    /// Deletes a session directory after closing any active actor owned by this host.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::SessionNotFound`] when missing or [`HostError::SessionOwnedElsewhere`]
    /// when another process holds the lock.
    pub async fn delete_session(&self, session_id: SessionId) -> Result<(), HostError> {
        self.close_actor(session_id).await;
        let dir = SessionDir::for_session(&self.xdg.sessions_dir(), &session_id);
        if !dir.root().exists() {
            return Err(HostError::SessionNotFound(session_id));
        }
        let _lock = SessionLock::acquire_writer(&dir)
            .map_err(|_err| HostError::SessionOwnedElsewhere { session_id })?;
        dir.remove_all()
            .map_err(|error| HostError::Internal(format!("delete failed: {error}")))?;
        lock_unpoison(&self.subscribers).clear_session(session_id);
        Ok(())
    }

    /// Renames `session_id` by appending `session/renamed` and updating the sidebar title file.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::SessionNotFound`] or [`HostError::Internal`].
    pub async fn rename_session(
        &self,
        session_id: SessionId,
        title: String,
    ) -> Result<(), HostError> {
        let dir = SessionDir::for_session(&self.xdg.sessions_dir(), &session_id);
        if !dir.events_path().is_file() {
            return Err(HostError::SessionNotFound(session_id));
        }
        let work_tx = {
            let sessions = self.sessions.lock().await;
            sessions.get(&session_id).map(|m| m.work_tx.clone())
        };
        if let Some(tx) = work_tx {
            let (reply_tx, reply_rx) = oneshot::channel();
            let _ignored = tx.send(ActorWork::Command {
                command: SessionCommand::RenameSession { title },
                cancel: None,
                reply: reply_tx,
            });
            reply_rx
                .await
                .map_err(|_err| HostError::Internal("session actor exited".to_owned()))?
        } else {
            let log = JsonlLog::for_session(&dir);
            let sink = SessionEventSink::new(log);
            let envelopes = sink
                .append_batch_envelopes(&[SessionEvent::SessionRenamed {
                    title: title.clone(),
                }])
                .map_err(|error| HostError::Internal(format!("rename append failed: {error}")))?;
            dir.write_title(&title)
                .map_err(|error| HostError::Internal(format!("title write failed: {error}")))?;
            for envelope in envelopes {
                let last_seq = Some(envelope.seq);
                lock_unpoison(&self.subscribers).emit(
                    session_id,
                    &HostEvent::EventAppended {
                        session_id,
                        envelope,
                    },
                    true,
                    last_seq,
                );
            }
            Ok(())
        }
    }

    /// Repairs a truncated trailing record in `events.jsonl` without deleting damaged bytes.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::SessionNotFound`] or [`HostError::Internal`].
    pub async fn repair_session(
        &self,
        session_id: SessionId,
    ) -> Result<RepairReportDto, HostError> {
        self.close_actor(session_id).await;
        let dir = SessionDir::for_session(&self.xdg.sessions_dir(), &session_id);
        if !dir.events_path().is_file() {
            return Err(HostError::SessionNotFound(session_id));
        }
        let log = JsonlLog::for_session(&dir);
        let report = tokio::task::spawn_blocking(move || log.repair_truncated_tail())
            .await
            .map_err(|error| HostError::Internal(format!("repair join failed: {error}")))?
            .map_err(|error| HostError::Internal(format!("repair failed: {error}")))?;
        Ok(RepairReportDto {
            preserved_path: report.preserved_artifact,
            truncated_bytes: report.removed_bytes,
        })
    }

    /// Subscribes to `session_id` *before* capturing the paginated snapshot so no event is missed.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::SessionNotFound`] or [`HostError::Internal`].
    pub async fn subscribe_session(
        &self,
        req: SubscribeRequest,
    ) -> Result<(SubscribeAck, mpsc::Receiver<HostEvent>), HostError> {
        let (ack, rx, _subscriber_id) = self.subscribe_session_managed(req).await?;
        Ok((ack, rx))
    }

    /// Like [`Self::subscribe_session`], also returning the internal subscriber id so the
    /// daemon can deregister exactly one connection's subscription on unsubscribe/disconnect.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::SessionNotFound`] or [`HostError::Internal`].
    pub async fn subscribe_session_managed(
        &self,
        req: SubscribeRequest,
    ) -> Result<(SubscribeAck, mpsc::Receiver<HostEvent>, u64), HostError> {
        let dir = SessionDir::for_session(&self.xdg.sessions_dir(), &req.session_id);
        if !dir.events_path().is_file() {
            return Err(HostError::SessionNotFound(req.session_id));
        }
        // 1. Register subscriber BEFORE reading snapshot.
        let (entry, rx) = lock_unpoison(&self.subscribers).register(
            req.session_id,
            req.subscribe_tree,
            self.subscriber_capacity,
        );
        let subscriber_id = entry.id;
        // 2. Capture snapshot from the active prefix.
        let log = JsonlLog::for_session(&dir);
        let prefix = tokio::task::spawn_blocking(move || log.read_active_prefix())
            .await
            .map_err(|error| HostError::Internal(format!("snapshot join failed: {error}")))?
            .map_err(|error| HostError::Internal(format!("snapshot read failed: {error}")))?;
        let snapshot_last_seq = prefix.last_seq();
        if let Some(managed) = self.sessions.lock().await.get(&req.session_id) {
            *lock_unpoison(&managed.last_activity) = Instant::now();
            let mut live = lock_unpoison(&managed.live);
            if live.last_seq < snapshot_last_seq {
                live.last_seq = snapshot_last_seq;
            }
        }
        let filtered: Vec<EventEnvelope> = match req.since_seq {
            Some(since) => prefix
                .events
                .into_iter()
                .filter(|env| env.seq > since)
                .collect(),
            None => prefix.events,
        };
        let chunks = paginate_envelopes(filtered, SNAPSHOT_CHUNK_BUDGET_BYTES);
        let chunk_count = u32::try_from(chunks.len()).unwrap_or(u32::MAX);
        for (idx, envelopes) in chunks.into_iter().enumerate() {
            let index = u32::try_from(idx).unwrap_or(u32::MAX);
            let done = index.saturating_add(1) == chunk_count;
            let frame = HostEvent::SnapshotChunk(SnapshotChunk {
                session_id: req.session_id,
                generation: req.generation,
                index,
                total: chunk_count,
                envelopes,
                done,
            });
            if entry.tx.try_send(frame).is_err() {
                entry.needs_resync.store(true, Ordering::Release);
                break;
            }
        }
        Ok((
            SubscribeAck {
                snapshot_last_seq,
                chunk_count,
                generation: req.generation,
            },
            rx,
            subscriber_id,
        ))
    }

    /// Removes subscribers registered for `session_id` without stopping any active turn.
    pub fn unsubscribe_session(&self, session_id: SessionId) {
        lock_unpoison(&self.subscribers).clear_session(session_id);
    }

    /// Removes one specific subscriber registration (used by `harutald` on unsubscribe/disconnect).
    pub fn unsubscribe_subscription(&self, session_id: SessionId, subscriber_id: u64) {
        lock_unpoison(&self.subscribers).remove_entry(session_id, subscriber_id);
    }

    /// Validates `expected_last_seq` CAS and dispatches `SendMessage` onto the session worker.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::StaleSession`], [`HostError::SessionNotFound`],
    /// [`HostError::SessionOwnedElsewhere`], or [`HostError::BlobIntegrity`].
    pub async fn send_message(&self, req: SendMessageRequest) -> Result<SendAck, HostError> {
        let dir = SessionDir::for_session(&self.xdg.sessions_dir(), &req.session_id);
        if !dir.events_path().is_file() {
            return Err(HostError::SessionNotFound(req.session_id));
        }
        let log = JsonlLog::for_session(&dir);
        // Load staged blobs back from session store before acquiring the CAS lock.
        let blob_store = BlobStore::new(dir.clone());
        let mut images = Vec::with_capacity(req.attachments.len());
        for staged in &req.attachments {
            let bytes = blob_store
                .read_blob(&staged.sha256)
                .map_err(|error| HostError::BlobIntegrity(error.to_string()))?;
            images.push(UserImageAttachment {
                name: staged.name.clone(),
                bytes,
            });
        }
        let reattachments: Vec<SourceReattachment> = req
            .reattachments
            .into_iter()
            .map(|r| SourceReattachment {
                source: r.source,
                state: r.state,
                quote: r.quote,
                truncated: r.truncated,
                redacted: r.redacted,
            })
            .collect();
        let command = if reattachments.is_empty() {
            SessionCommand::SendMessage {
                text: req.text,
                images,
            }
        } else {
            SessionCommand::SendMessageWithSources {
                text: req.text,
                images,
                reattachments,
            }
        };
        let _cas_guard = self.send_cas_lock.lock().await;
        let actual_last_seq = log
            .read_active_prefix()
            .map_err(|error| HostError::Internal(format!("log read failed: {error}")))?
            .last_seq();
        let (work_tx, cancel_slot, live) = self.ensure_actor(req.session_id).await?;
        let actual_after_actor_init = log
            .read_active_prefix()
            .map_err(|error| HostError::Internal(format!("log read failed: {error}")))?
            .last_seq();
        let reserved = {
            let state = lock_unpoison(&live);
            state
                .reserved_seq
                .filter(|reserved| actual_after_actor_init.is_none_or(|actual| *reserved > actual))
        };
        if let Some(reserved) = reserved {
            return Err(HostError::StaleSession {
                expected: req.expected_last_seq,
                actual: Some(reserved),
            });
        }
        if actual_last_seq != req.expected_last_seq {
            return Err(HostError::StaleSession {
                expected: req.expected_last_seq,
                actual: actual_last_seq,
            });
        }
        let next_seq = actual_after_actor_init.map_or(Seq(0), |seq| Seq(seq.0.saturating_add(1)));
        let cancel = CancelToken::new();
        *lock_unpoison(&cancel_slot) = cancel.clone();
        {
            let mut state = lock_unpoison(&live);
            state.last_seq = actual_after_actor_init;
            state.reserved_seq = Some(next_seq);
            state.running = true;
            state.status = SessionStatusKind::Running;
        }
        let (reply_tx, _reply_rx) = oneshot::channel();
        if work_tx
            .send(ActorWork::Command {
                command,
                cancel: Some(cancel),
                reply: reply_tx,
            })
            .is_err()
        {
            lock_unpoison(&live).reserved_seq = None;
            return Err(HostError::Internal(
                "session actor channel closed".to_owned(),
            ));
        }
        Ok(SendAck {
            accepted_after_seq: actual_last_seq,
        })
    }

    /// Out-of-band priority cancellation: cancels the shared [`CancelToken`] immediately outside
    /// the actor queue and requests settlement (idempotent when idle).
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Internal`] if the session actor cannot be reached.
    pub async fn stop_session(&self, session_id: SessionId) -> Result<(), HostError> {
        let entry = {
            let sessions = self.sessions.lock().await;
            sessions
                .get(&session_id)
                .map(|m| (Arc::clone(&m.cancel), m.work_tx.clone()))
        };
        let Some((cancel_slot, work_tx)) = entry else {
            return Ok(());
        };
        lock_unpoison(&cancel_slot).cancel();
        let (reply_tx, _reply_rx) = oneshot::channel();
        let _ignored = work_tx.send(ActorWork::Command {
            command: SessionCommand::Stop,
            cancel: None,
            reply: reply_tx,
        });
        Ok(())
    }

    /// Returns aggregate active-session and pending-approval counts for the daemon tray.
    pub async fn daemon_status(&self) -> DaemonStatus {
        let sessions = self.sessions.lock().await;
        let mut active_sessions: u32 = 0;
        let mut pending_approvals: u32 = 0;
        for managed in sessions.values() {
            let live = lock_unpoison(&managed.live);
            let pending = u32::try_from(live.pending_approvals.len()).unwrap_or(u32::MAX);
            pending_approvals = pending_approvals.saturating_add(pending);
            if live.is_active() {
                active_sessions = active_sessions.saturating_add(1);
            }
        }
        DaemonStatus {
            active_sessions,
            pending_approvals,
        }
    }

    /// Returns whether `config.toml` enables the `harutald` system tray icon (ADR 0051).
    #[must_use]
    pub fn daemon_tray_icon_enabled(&self) -> bool {
        self.effective_config().daemon.tray_icon
    }

    /// Requests cascading Stop on every active session and returns how many were signalled.
    pub async fn stop_all_sessions(&self) -> usize {
        let ids: Vec<SessionId> = {
            let sessions = self.sessions.lock().await;
            sessions
                .iter()
                .filter_map(|(&id, managed)| lock_unpoison(&managed.live).is_active().then_some(id))
                .collect()
        };
        let mut stopped = 0_usize;
        for id in ids {
            if self.stop_session(id).await.is_ok() {
                stopped = stopped.saturating_add(1);
            }
        }
        stopped
    }

    /// Settles a pending approval with first-wins CAS keyed by `approval_id`.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::ApprovalAlreadyResolved`] if another caller already resolved it or the
    /// approval is not pending.
    pub async fn decide_approval(
        &self,
        session_id: SessionId,
        approval_id: ApprovalId,
        decision: ApprovalDecision,
    ) -> Result<(), HostError> {
        let sessions = self.sessions.lock().await;
        let Some(managed) = sessions.get(&session_id) else {
            return Err(HostError::ApprovalAlreadyResolved { approval_id });
        };
        let removed = lock_unpoison(&managed.live)
            .pending_approvals
            .remove(&approval_id);
        if !removed {
            return Err(HostError::ApprovalAlreadyResolved { approval_id });
        }
        *lock_unpoison(&managed.last_activity) = Instant::now();
        let (reply_tx, _reply_rx) = oneshot::channel();
        let _ignored = managed.work_tx.send(ActorWork::Command {
            command: SessionCommand::DecideApproval {
                approval_id,
                decision,
            },
            cancel: None,
            reply: reply_tx,
        });
        drop(sessions);
        lock_unpoison(&self.subscribers).emit(
            session_id,
            &HostEvent::ApprovalDecided {
                session_id,
                approval_id,
                decision,
            },
            true,
            None,
        );
        Ok(())
    }

    /// Runs self-driving complete compaction for `session_id`.
    ///
    /// # Errors
    ///
    /// Returns [`HostError`] when compaction fails or is unavailable.
    pub async fn full_compaction(&self, session_id: SessionId) -> Result<(), HostError> {
        let (work_tx, cancel_slot, _live) = self.ensure_actor(session_id).await?;
        let cancel = CancelToken::new();
        *lock_unpoison(&cancel_slot) = cancel.clone();
        let (reply_tx, reply_rx) = oneshot::channel();
        work_tx
            .send(ActorWork::Command {
                command: SessionCommand::FullCompaction,
                cancel: Some(cancel),
                reply: reply_tx,
            })
            .map_err(|_err| HostError::Internal("session actor channel closed".to_owned()))?;
        reply_rx
            .await
            .map_err(|_err| HostError::Internal("session actor exited".to_owned()))?
    }

    /// Receives one base64-encoded chunk (≤ 2 MiB raw) and commits the verified blob on completion.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::BlobIntegrity`] or [`HostError::InvalidRequest`].
    pub fn put_blob_chunk(&self, req: &BlobPutChunkRequest) -> Result<BlobPutAck, HostError> {
        let chunk = BASE64
            .decode(req.data_b64.as_bytes())
            .map_err(|error| HostError::InvalidRequest(format!("invalid base64: {error}")))?;
        if chunk.len() > MAX_BLOB_CHUNK_RAW_BYTES {
            return Err(HostError::BlobIntegrity(format!(
                "chunk exceeds {MAX_BLOB_CHUNK_RAW_BYTES} bytes"
            )));
        }
        let max_image_bytes = self.effective_config().limits.max_image_bytes;
        if req.total_bytes > max_image_bytes {
            return Err(HostError::BlobIntegrity(format!(
                "blob size {} exceeds configured limit {max_image_bytes}",
                req.total_bytes
            )));
        }
        let completed = {
            let mut uploads = lock_unpoison(&self.uploads);
            let entry = uploads
                .entry(req.upload_id)
                .or_insert_with(|| PendingBlobUpload {
                    session_id: req.session_id,
                    total_bytes: req.total_bytes,
                    sha256: req.sha256,
                    name: req.name.clone(),
                    bytes: Vec::with_capacity(usize::try_from(req.total_bytes).unwrap_or(0)),
                });
            if entry.session_id != req.session_id
                || entry.total_bytes != req.total_bytes
                || entry.sha256 != req.sha256
            {
                return Err(HostError::InvalidRequest(
                    "upload metadata mismatch across chunks".to_owned(),
                ));
            }
            let current = u64::try_from(entry.bytes.len()).unwrap_or(u64::MAX);
            if current != req.offset {
                return Err(HostError::InvalidRequest(format!(
                    "expected chunk offset {current}, got {}",
                    req.offset
                )));
            }
            let new_len = current.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
            if new_len > entry.total_bytes {
                return Err(HostError::BlobIntegrity(
                    "uploaded bytes exceed declared total_bytes".to_owned(),
                ));
            }
            entry.bytes.extend_from_slice(&chunk);
            if new_len == entry.total_bytes {
                uploads.remove(&req.upload_id)
            } else {
                return Ok(BlobPutAck {
                    next_offset: new_len,
                    staged_ref: None,
                });
            }
        };
        let Some(upload) = completed else {
            return Err(HostError::Internal("upload state lost".to_owned()));
        };
        let actual = Sha256Digest::from_bytes(&upload.bytes);
        if actual != upload.sha256 {
            return Err(HostError::BlobIntegrity(
                "uploaded blob SHA-256 does not match declared digest".to_owned(),
            ));
        }
        let dir = SessionDir::for_session(&self.xdg.sessions_dir(), &upload.session_id);
        let limits = BlobLimits {
            max_image_bytes,
            max_pixels: BlobLimits::default().max_pixels,
        };
        blobs::validate_image(&upload.bytes, &limits)
            .map_err(|error| HostError::BlobIntegrity(error.to_string()))?;
        let store = BlobStore::with_limits(dir, limits);
        let stored = store
            .put_atomic(&upload.bytes)
            .map_err(|error| HostError::BlobIntegrity(error.to_string()))?;
        Ok(BlobPutAck {
            next_offset: upload.total_bytes,
            staged_ref: Some(StagedBlobRef {
                sha256: stored.digest,
                name: upload.name,
                bytes: upload.total_bytes,
            }),
        })
    }

    /// Reads one verified base64-encoded chunk from a session image blob.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::BlobIntegrity`] if missing, symlinked, oversized, or digest-mismatched.
    pub async fn get_blob_chunk(&self, req: BlobGetChunkRequest) -> Result<BlobChunk, HostError> {
        let dir = SessionDir::for_session(&self.xdg.sessions_dir(), &req.session_id);
        let path = dir.blob_path(&req.sha256);
        let max_bytes = self.effective_config().limits.max_image_bytes;
        tokio::task::spawn_blocking(move || {
            let meta = fs::symlink_metadata(&path).map_err(|error| {
                HostError::BlobIntegrity(format!("blob inspect failed: {error}"))
            })?;
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(HostError::BlobIntegrity(
                    "blob path is not a regular file".to_owned(),
                ));
            }
            let total_bytes = meta.len();
            if total_bytes > max_bytes {
                return Err(HostError::BlobIntegrity(
                    "blob exceeds configured max_image_bytes".to_owned(),
                ));
            }
            let mut full = Vec::with_capacity(usize::try_from(total_bytes).unwrap_or(0));
            File::open(&path)
                .and_then(|file| file.take(max_bytes + 1).read_to_end(&mut full))
                .map_err(|error| HostError::BlobIntegrity(format!("blob read failed: {error}")))?;
            if Sha256Digest::from_bytes(&full) != req.sha256 {
                return Err(HostError::BlobIntegrity(
                    "blob content does not match requested SHA-256".to_owned(),
                ));
            }
            let limit = usize::try_from(req.limit)
                .unwrap_or(MAX_BLOB_CHUNK_RAW_BYTES)
                .min(MAX_BLOB_CHUNK_RAW_BYTES);
            let start = usize::try_from(req.offset)
                .unwrap_or(full.len())
                .min(full.len());
            let end = start.saturating_add(limit).min(full.len());
            let eof = end >= full.len();
            Ok(BlobChunk {
                data_b64: BASE64.encode(&full[start..end]),
                total_bytes,
                eof,
            })
        })
        .await
        .map_err(|error| HostError::Internal(format!("blob read join failed: {error}")))?
    }

    /// Reads one bounded verbatim page of an original user message source.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::SessionNotFound`] or [`HostError::Internal`].
    pub fn fetch_source_page(
        &self,
        req: &SourcePageRequest,
    ) -> Result<SourcePageOutput, HostError> {
        let dir = SessionDir::for_session(&self.xdg.sessions_dir(), &req.session_id);
        if !dir.events_path().is_file() {
            return Err(HostError::SessionNotFound(req.session_id));
        }
        let redactor = self.resolver.resolved_redactor()?;
        let config = self.effective_config();
        let policy = config
            .compaction
            .policy()
            .map_err(|error| HostError::Internal(format!("invalid compaction policy: {error}")))?;
        let budget = ContextBudget {
            context_window: ModelCapabilities::conservative_fallback()
                .context_window
                .value,
            output_limit_tokens: config.agent.output_limit_tokens,
            policy,
        };
        let tools = ContextTools::new(self.xdg.sessions_dir(), redactor, budget);
        let page = tools
            .source_for_session(
                req.session_id,
                &ContextSourceArgs {
                    seq: req.seq,
                    offset: Some(req.offset),
                    limit: Some(req.limit),
                },
            )
            .map_err(|error| HostError::Internal(error.to_string()))?;
        Ok(SourcePageOutput { page })
    }

    /// Exports a deterministic session transcript without creating or owning a session actor.
    ///
    /// Runs store reads, checkpoint deduplication, lineage discovery, formatting, and resolved
    /// secret redaction inside the host (`spawn_blocking`).
    ///
    /// # Errors
    ///
    /// Returns [`HostError::SessionNotFound`] when `req.session_id` has no session log on disk,
    /// or [`HostError::Internal`] for active-log corruption, redactor, or worker task failures.
    pub async fn export_session(
        &self,
        req: &ExportSessionRequest,
    ) -> Result<ExportSessionResponse, HostError> {
        let sessions_root = self.xdg.sessions_dir();
        let redactor = self.resolver.resolved_redactor()?;
        let req = *req;
        tokio::task::spawn_blocking(move || {
            build_store_export(&sessions_root, &req, &redactor).map_err(|error| {
                let is_not_found = matches!(
                    &error,
                    harutal_store::StoreError::Io { source, .. }
                        if source.kind() == std::io::ErrorKind::NotFound
                );
                if is_not_found {
                    HostError::SessionNotFound(req.session_id)
                } else {
                    HostError::Internal(format!("session export failed: {error}"))
                }
            })
        })
        .await
        .map_err(|error| HostError::Internal(format!("session export join failed: {error}")))?
    }

    /// Returns the host's current loaded configuration view, revision, and provenance.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Internal`] if serialization fails.
    pub fn get_config(&self) -> Result<LoadedConfigView, HostError> {
        let guard = lock_unpoison(&self.config_lock);
        build_loaded_config_view(guard.0, &guard.1, &self.xdg.cache_dir())
    }

    /// Applies comment-preserving TOML edits with optimistic `ConfigRevision` CAS.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Internal`] on unexpected I/O or serialization errors.
    pub fn apply_config_edit(
        &self,
        req: &ConfigEditRequest,
    ) -> Result<ConfigCommitOutcome, HostError> {
        let mut guard = lock_unpoison(&self.config_lock);
        let (current_rev, _) = &*guard;
        if req.base_revision != *current_rev {
            return Ok(ConfigCommitOutcome::StaleRevision {
                expected: req.base_revision,
                actual: *current_rev,
            });
        }
        let result = self.config_store.edit(|doc| apply_edit_ops(doc, &req.ops));
        match result {
            Ok(loaded) => {
                let next_rev = guard.0.next();
                self.resolver.set_config(loaded.config().clone());
                self.concurrency_gate
                    .apply_limits(&concurrency_limits(loaded.config()));
                let view = build_loaded_config_view(next_rev, &loaded, &self.xdg.cache_dir())?;
                *guard = (next_rev, loaded);
                drop(guard);
                lock_unpoison(&self.subscribers).broadcast_global(&HostEvent::ConfigUpdated {
                    view: Box::new(view.clone()),
                });
                Ok(ConfigCommitOutcome::Applied(Box::new(view)))
            }
            Err(error) => Ok(ConfigCommitOutcome::Rejected(vec![FieldError {
                path: config_error_path(&error),
                message: error.to_string(),
            }])),
        }
    }

    /// Stores a write-only provider credential through `CredentialStore`.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::InvalidRequest`] or [`HostError::Internal`].
    pub fn save_credential(
        &self,
        provider_id: &ProviderId,
        secret: &SecretString,
    ) -> Result<CredentialStatus, HostError> {
        let name = credential_name_for_provider(&self.effective_config(), provider_id)?;
        let outcome = self
            .credentials
            .save(&name, secret)
            .map_err(|error| HostError::Internal(format!("credential save failed: {error}")))?;
        let source = format!("{:?}", outcome.destination).to_lowercase();
        Ok(CredentialStatus {
            configured: true,
            source,
        })
    }

    /// Deletes a provider credential from keychain and fallback storage.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::InvalidRequest`] or [`HostError::Internal`].
    pub fn delete_credential(
        &self,
        provider_id: &ProviderId,
    ) -> Result<CredentialStatus, HostError> {
        let name = credential_name_for_provider(&self.effective_config(), provider_id)?;
        self.credentials
            .delete(&name)
            .map_err(|error| HostError::Internal(format!("credential delete failed: {error}")))?;
        Ok(CredentialStatus {
            configured: false,
            source: "none".to_owned(),
        })
    }

    /// Starts asynchronous model discovery tagged with `generation`.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::InvalidRequest`] if `provider_id` is not configured.
    pub fn refresh_models(
        &self,
        provider_id: ProviderId,
        generation: u64,
    ) -> Result<(), HostError> {
        let config = self.resolver.config_snapshot();
        let Some(provider) = config.providers.get(&provider_id) else {
            return Err(HostError::InvalidRequest(format!(
                "provider `{}` is not configured",
                provider_id.as_ref()
            )));
        };
        let cancel = CancelToken::new();
        lock_unpoison(&self.model_refreshes)
            .insert((provider_id.clone(), generation), cancel.clone());
        let resolver = Arc::clone(&self.resolver);
        let subscribers = Arc::clone(&self.subscribers);
        let request = ModelDiscoveryRequest {
            provider: provider_id.clone(),
            base_url: provider.base_url.clone(),
            api: provider.api,
        };
        let refreshes = Arc::clone(&self.model_refreshes);
        tokio::spawn(async move {
            let result = match resolver.credential(&provider_id) {
                Ok(secret) => resolver
                    .discovery()
                    .fetch(&request, &secret, cancel)
                    .await
                    .map_err(|error| ProviderErrorSummary::from(&error)),
                Err(error) => Err(ProviderErrorSummary::from(&error)),
            };
            lock_unpoison(&refreshes).remove(&(provider_id.clone(), generation));
            lock_unpoison(&subscribers).broadcast_global(&HostEvent::ModelRefreshFinished {
                provider_id,
                generation,
                result,
            });
        });
        Ok(())
    }

    /// Cancels an in-flight model refresh out-of-band.
    pub fn cancel_model_refresh(&self, provider_id: ProviderId, generation: u64) {
        if let Some(token) = lock_unpoison(&self.model_refreshes).remove(&(provider_id, generation))
        {
            token.cancel();
        }
    }

    /// Collects resolved XDG directories and asynchronous session counts.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Internal`] if the blocking count task fails.
    pub async fn about_info(&self, workspace: Option<PathBuf>) -> Result<AboutInfo, HostError> {
        let sessions_dir = self.xdg.sessions_dir();
        let config_dir = self.xdg.config_dir();
        let data_dir = self.xdg.data_dir();
        let state_dir = self.xdg.state_dir();
        let cache_dir = self.xdg.cache_dir();
        let daemon_mode = self.daemon_mode;
        let ws = workspace.map(canonicalize_or);
        let (total_sessions, workspace_sessions) =
            tokio::task::spawn_blocking(move || count_sessions_pair(&sessions_dir, ws.as_deref()))
                .await
                .map_err(|error| HostError::Internal(format!("about_info join failed: {error}")))?;
        Ok(AboutInfo {
            app_version: build_version().to_owned(),
            license: LICENSE_NAME.to_owned(),
            config_dir,
            data_dir,
            state_dir,
            cache_dir,
            total_sessions,
            workspace_sessions,
            daemon_mode,
        })
    }

    /// Evicts idle, unsubscribed session actors older than `idle_ttl`, closing their Monty
    /// workers while leaving the append-only session log intact for clean reload on re-subscribe.
    ///
    /// Running sessions, sessions awaiting approval, and recently subscribed sessions are never
    /// evicted. Returns the number of evicted actors.
    pub async fn evict_idle_actors(&self, idle_ttl: Duration) -> usize {
        let now = Instant::now();
        let candidates: Vec<SessionId> = {
            let sessions = self.sessions.lock().await;
            let mut ids = Vec::new();
            for (&session_id, managed) in sessions.iter() {
                let live = lock_unpoison(&managed.live);
                if live.running
                    || !live.pending_approvals.is_empty()
                    || matches!(
                        live.status,
                        SessionStatusKind::Running
                            | SessionStatusKind::AwaitingApproval
                            | SessionStatusKind::Compacting
                            | SessionStatusKind::WaitingForChildren
                    )
                {
                    continue;
                }
                drop(live);
                if lock_unpoison(&self.subscribers).has_subscribers(session_id) {
                    continue;
                }
                let last_activity = *lock_unpoison(&managed.last_activity);
                if now.saturating_duration_since(last_activity) < idle_ttl {
                    continue;
                }
                ids.push(session_id);
            }
            ids
        };
        for session_id in &candidates {
            self.close_actor(*session_id).await;
        }
        candidates.len()
    }

    fn effective_config(&self) -> ConfigV1 {
        let mut cfg = self.resolver.config_snapshot();
        apply_overrides(&mut cfg, &self.overrides);
        cfg
    }

    /// Returns the effective configuration snapshot without in-memory session overrides.
    pub(crate) fn skills_config_snapshot(&self) -> ConfigV1 {
        self.resolver.config_snapshot()
    }

    /// Reloads `config.toml` from disk after an out-of-band skills/repository edit and advances
    /// the host revision/resolver snapshot.
    ///
    /// # Errors
    ///
    /// Applies a targeted comment-preserving config edit under the host config lock, updates the
    /// resolver/gate/revision, and broadcasts `ConfigUpdated`.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Internal`] when validation or the atomic write fails.
    pub(crate) fn apply_skills_config_edit<F>(&self, edit: F) -> Result<(), HostError>
    where
        F: FnOnce(&mut toml_edit::DocumentMut) -> Result<(), harutal_config::ConfigError>,
    {
        let mut guard = lock_unpoison(&self.config_lock);
        let loaded = self
            .config_store
            .edit(edit)
            .map_err(|error| HostError::Internal(format!("config edit failed: {error}")))?;
        let next_rev = guard.0.next();
        self.resolver.set_config(loaded.config().clone());
        self.concurrency_gate
            .apply_limits(&concurrency_limits(loaded.config()));
        let view = build_loaded_config_view(next_rev, &loaded, &self.xdg.cache_dir())?;
        *guard = (next_rev, loaded);
        drop(guard);
        lock_unpoison(&self.subscribers).broadcast_global(&HostEvent::ConfigUpdated {
            view: Box::new(view),
        });
        Ok(())
    }

    /// Acquires the config lock for an out-of-band config mutation and reloads the new state.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Internal`] when the config cannot be loaded.
    pub(crate) fn lock_config(&self) -> std::sync::MutexGuard<'_, (ConfigRevision, LoadedConfig)> {
        lock_unpoison(&self.config_lock)
    }

    /// Updates the in-memory config snapshot from an already-loaded config while holding the lock.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Internal`] when the config view cannot be serialized.
    pub(crate) fn replace_loaded_config_locked(
        &self,
        guard: &mut std::sync::MutexGuard<'_, (ConfigRevision, LoadedConfig)>,
        loaded: LoadedConfig,
    ) -> Result<(), HostError> {
        let next_rev = guard.0.next();
        self.resolver.set_config(loaded.config().clone());
        self.concurrency_gate
            .apply_limits(&concurrency_limits(loaded.config()));
        let view = build_loaded_config_view(next_rev, &loaded, &self.xdg.cache_dir())?;
        **guard = (next_rev, loaded);
        lock_unpoison(&self.subscribers).broadcast_global(&HostEvent::ConfigUpdated {
            view: Box::new(view),
        });
        Ok(())
    }

    /// Locks suggestion state transitions for the duration of a host RPC.
    pub(crate) fn lock_suggestions(&self) -> std::sync::MutexGuard<'_, ()> {
        lock_unpoison(&self.suggestions_lock)
    }

    /// Returns the active handoff plan registry.
    pub(crate) fn handoffs(&self) -> &Arc<Mutex<BTreeMap<SessionId, crate::skills::HandoffPlan>>> {
        &self.handoffs
    }

    /// Persists a complete validated configuration through the comment-preserving store.
    ///
    /// # Errors
    ///
    /// Returns a clone of the host's configuration store handle.
    pub(crate) fn config_store_handle(&self) -> ConfigStore {
        self.config_store.clone()
    }

    /// Returns non-fatal diagnostics (unknown keys and warnings) from the loaded config.
    pub(crate) fn config_diagnostics(&self) -> Vec<harutal_config::schema::ConfigDiagnostic> {
        lock_unpoison(&self.config_lock).1.diagnostics().to_vec()
    }

    /// Builds the current host secret redactor from resolved provider credentials.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Internal`] when credential resolution fails.
    pub(crate) fn resolved_redactor(
        &self,
    ) -> Result<harutal_core::redactor::SecretRedactor, HostError> {
        self.resolver.resolved_redactor()
    }

    /// Broadcasts a host event to every active subscriber.
    pub(crate) fn broadcast_host_event(&self, event: &HostEvent) {
        lock_unpoison(&self.subscribers).broadcast_global(event);
    }

    async fn ensure_actor(
        &self,
        session_id: SessionId,
    ) -> Result<
        (
            mpsc::UnboundedSender<ActorWork>,
            Arc<Mutex<CancelToken>>,
            Arc<Mutex<SessionLiveState>>,
        ),
        HostError,
    > {
        {
            let sessions = self.sessions.lock().await;
            if let Some(existing) = sessions.get(&session_id) {
                *lock_unpoison(&existing.last_activity) = Instant::now();
                return Ok((
                    existing.work_tx.clone(),
                    Arc::clone(&existing.cancel),
                    Arc::clone(&existing.live),
                ));
            }
        }
        let _init_guard = self.actor_init_lock.lock().await;
        {
            let sessions = self.sessions.lock().await;
            if let Some(existing) = sessions.get(&session_id) {
                *lock_unpoison(&existing.last_activity) = Instant::now();
                return Ok((
                    existing.work_tx.clone(),
                    Arc::clone(&existing.cancel),
                    Arc::clone(&existing.live),
                ));
            }
        }
        let dir = SessionDir::for_session(&self.xdg.sessions_dir(), &session_id);
        let log = JsonlLog::for_session(&dir);
        let header = log
            .read_header()
            .map_err(|_err| HostError::SessionNotFound(session_id))?;
        let workspace = header.workspace.clone();
        let config = self.effective_config();
        let worker_binary = match &self.worker_binary {
            Some(path) => path.clone(),
            None => resolve_worker_binary()?,
        };
        let sink = Arc::new(SessionEventSink::new(log));
        let sink_trait: Arc<dyn EventSink> = Arc::clone(&sink) as Arc<dyn EventSink>;
        let reset_sink = Arc::new(SessionResetSink::new(session_id, Arc::clone(&sink_trait)));
        let tools = harutal_agent::tools::active_descriptors(
            &workspace,
            config.agent.subagents_enabled,
            config.agent.ast_tools_enabled,
        );
        let reset_sink_trait: Arc<dyn harutal_runtime::ResetSink> =
            Arc::<SessionResetSink>::clone(&reset_sink) as Arc<dyn harutal_runtime::ResetSink>;
        let runtime = Arc::new(
            MontyRuntime::new(
                MontyRuntimeConfig::new(worker_binary.clone())
                    .with_tools(tools)
                    .with_reset_sink(reset_sink_trait),
            )
            .await
            .map_err(|error| HostError::Internal(format!("Monty runtime init failed: {error}")))?,
        );
        let cancel = Arc::new(Mutex::new(CancelToken::new()));
        let child_observer: Arc<dyn ChildSessionObserver> = Arc::new(HostChildObserver {
            root_session_id: session_id,
            subscribers: Arc::clone(&self.subscribers),
            xdg: self.xdg.clone(),
        });
        let actor_config = SessionActorConfig {
            session_id,
            workspace,
            xdg: self.xdg.clone(),
            config,
            worker_binary,
            resolver: Arc::<HostProviderResolver>::clone(&self.resolver),
            llm: Arc::clone(&self.llm),
            runtime: Arc::<MontyRuntime>::clone(&runtime) as Arc<dyn CodeRuntime>,
            clock: Arc::<MontyRuntime>::clone(&runtime) as Arc<dyn ProgramClockPause>,
            sink: sink_trait,
            cancel: Arc::clone(&cancel),
            reset_sink,
            child_observer: Some(child_observer),
        };
        let mut actor = SessionActor::new(actor_config).map_err(|error| match error {
            harutal_agent::protocol::AgentError::Store(harutal_store::StoreError::Locked {
                ..
            }) => HostError::SessionOwnedElsewhere { session_id },
            other => HostError::Internal(format!("actor init failed: {other}")),
        })?;
        let live = Arc::new(Mutex::new(SessionLiveState::default()));
        let last_activity = Arc::new(Mutex::new(Instant::now()));
        let (work_tx, mut work_rx) = mpsc::unbounded_channel::<ActorWork>();
        let mut wake_rx = actor.take_wake_receiver();
        let subscribers = Arc::clone(&self.subscribers);
        let live_for_task = Arc::clone(&live);
        let runtime_for_task = Arc::clone(&runtime);
        let xdg_for_task = self.xdg.clone();
        let config_store_for_task = self.config_store.clone();
        let handoffs_for_task = Arc::clone(&self.handoffs);
        tokio::spawn(async move {
            loop {
                enum TaskEvent {
                    Work(ActorWork),
                    Wake,
                    Closed,
                }
                let event = tokio::select! {
                    biased;
                    work = work_rx.recv() => match work {
                        Some(work) => Some(TaskEvent::Work(work)),
                        None => Some(TaskEvent::Closed),
                    },
                    woke = wait_wake(&mut wake_rx) => woke.then_some(TaskEvent::Wake),
                };
                let Some(event) = event else {
                    continue;
                };
                match event {
                    TaskEvent::Closed => break,
                    TaskEvent::Wake => {
                        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<UiEvent>();
                        let subs = Arc::clone(&subscribers);
                        let live_state = Arc::clone(&live_for_task);
                        let xdg_for_forward = xdg_for_task.clone();
                        let forward = tokio::spawn(async move {
                            while let Some(ui_event) = ev_rx.recv().await {
                                update_live_state(&live_state, &ui_event);
                                if matches!(ui_event, UiEvent::Warning(_)) {
                                    continue;
                                }
                                let (host_event, durable, last_seq) =
                                    translate_ui_event(session_id, ui_event);
                                let suggestion = skill_suggestion_id(&host_event).and_then(|id| {
                                    harutal_skills::PendingSuggestionsStore::new(
                                        xdg_for_forward.pending_skills_dir(),
                                    )
                                    .get(id)
                                    .ok()
                                });
                                {
                                    let mut registry = lock_unpoison(&subs);
                                    registry.emit(session_id, &host_event, durable, last_seq);
                                    if let Some(suggestion) = suggestion {
                                        registry.emit(
                                            session_id,
                                            &HostEvent::SkillSuggested {
                                                session_id,
                                                suggestion,
                                            },
                                            true,
                                            None,
                                        );
                                    }
                                }
                            }
                        });
                        let res = actor
                            .handle_with_cancel(SessionCommand::DeliverInbound, None, ev_tx, None)
                            .await
                            .map_err(|error| HostError::Internal(error.to_string()));
                        let _join = forward.await;
                        maybe_promote_handoff(
                            session_id,
                            &xdg_for_task,
                            &config_store_for_task,
                            &subscribers,
                            &handoffs_for_task,
                        );
                        if let Err(err) = &res {
                            lock_unpoison(&subscribers).emit(
                                session_id,
                                &HostEvent::HostError {
                                    session_id: Some(session_id),
                                    error: err.clone(),
                                },
                                false,
                                None,
                            );
                        }
                    }
                    TaskEvent::Work(work) => match work {
                        ActorWork::Command {
                            command,
                            cancel: bound_cancel,
                            reply,
                        } => {
                            let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<UiEvent>();
                            let subs = Arc::clone(&subscribers);
                            let live_state = Arc::clone(&live_for_task);
                            let xdg_for_forward = xdg_for_task.clone();
                            let forward = tokio::spawn(async move {
                                while let Some(ui_event) = ev_rx.recv().await {
                                    update_live_state(&live_state, &ui_event);
                                    if matches!(ui_event, UiEvent::Warning(_)) {
                                        continue;
                                    }
                                    let (host_event, durable, last_seq) =
                                        translate_ui_event(session_id, ui_event);
                                    let suggestion =
                                        skill_suggestion_id(&host_event).and_then(|id| {
                                            harutal_skills::PendingSuggestionsStore::new(
                                                xdg_for_forward.pending_skills_dir(),
                                            )
                                            .get(id)
                                            .ok()
                                        });
                                    {
                                        let mut registry = lock_unpoison(&subs);
                                        registry.emit(session_id, &host_event, durable, last_seq);
                                        if let Some(suggestion) = suggestion {
                                            registry.emit(
                                                session_id,
                                                &HostEvent::SkillSuggested {
                                                    session_id,
                                                    suggestion,
                                                },
                                                true,
                                                None,
                                            );
                                        }
                                    }
                                }
                            });
                            let res = actor
                                .handle_with_cancel(command, bound_cancel, ev_tx, None)
                                .await
                                .map_err(|error| HostError::Internal(error.to_string()));
                            let _join = forward.await;
                            maybe_promote_handoff(
                                session_id,
                                &xdg_for_task,
                                &config_store_for_task,
                                &subscribers,
                                &handoffs_for_task,
                            );
                            if let Err(err) = &res {
                                lock_unpoison(&subscribers).emit(
                                    session_id,
                                    &HostEvent::HostError {
                                        session_id: Some(session_id),
                                        error: err.clone(),
                                    },
                                    false,
                                    None,
                                );
                            }
                            let _ignored = reply.send(res);
                        }
                        ActorWork::Close { reply } => {
                            let _ignored = actor.close().await;
                            runtime_for_task.close().await;
                            lock_unpoison(&live_for_task).status = SessionStatusKind::Closed;
                            let _ignored = reply.send(());
                            break;
                        }
                    },
                }
            }
        });
        let mut sessions = self.sessions.lock().await;
        sessions.insert(
            session_id,
            ManagedSession {
                work_tx: work_tx.clone(),
                cancel: Arc::clone(&cancel),
                live: Arc::clone(&live),
                last_activity,
                _runtime: runtime,
            },
        );
        drop(sessions);
        drop(_init_guard);
        Ok((work_tx, cancel, live))
    }

    async fn close_actor(&self, session_id: SessionId) {
        let managed = self.sessions.lock().await.remove(&session_id);
        if let Some(m) = managed {
            lock_unpoison(&m.cancel).cancel();
            let (reply_tx, reply_rx) = oneshot::channel();
            if m.work_tx.send(ActorWork::Close { reply: reply_tx }).is_ok() {
                let _ignored = reply_rx.await;
            }
        }
    }
}

fn update_live_state(live: &Arc<Mutex<SessionLiveState>>, event: &UiEvent) {
    let mut state = lock_unpoison(live);
    match event {
        UiEvent::EventAppended(envelope) => {
            state.last_seq = Some(envelope.seq);
            if state
                .reserved_seq
                .is_some_and(|reserved| envelope.seq >= reserved)
            {
                state.reserved_seq = None;
            }
        }
        UiEvent::ApprovalRequired { approval_id, .. } => {
            state.pending_approvals.insert(*approval_id);
            state.status = SessionStatusKind::AwaitingApproval;
        }
        UiEvent::ApprovalDecided { approval_id, .. } => {
            state.pending_approvals.remove(approval_id);
            if state.pending_approvals.is_empty() && state.running {
                state.status = SessionStatusKind::Running;
            }
        }
        UiEvent::StatusChanged(status) => match status {
            SessionStatus::Idle => {
                state.running = false;
                state.reserved_seq = None;
                state.status = SessionStatusKind::Idle;
            }
            SessionStatus::RunningTurn => {
                state.running = true;
                state.status = SessionStatusKind::Running;
            }
            SessionStatus::AwaitingApproval => {
                state.running = true;
                state.status = SessionStatusKind::AwaitingApproval;
            }
            SessionStatus::Compacting => {
                state.running = true;
                state.status = SessionStatusKind::Compacting;
            }
            SessionStatus::WaitingForChildren { .. } => {
                state.running = false;
                state.status = SessionStatusKind::WaitingForChildren;
            }
            SessionStatus::Closed => {
                state.running = false;
                state.reserved_seq = None;
                state.status = SessionStatusKind::Closed;
            }
        },
        _ => {}
    }
}

fn skill_suggestion_id(event: &HostEvent) -> Option<harutal_core::ids::SkillSuggestionId> {
    match event {
        HostEvent::EventAppended { envelope, .. } => match &envelope.event {
            SessionEvent::SkillSuggested { suggestion_id, .. } => Some(*suggestion_id),
            _ => None,
        },
        _ => None,
    }
}

fn maybe_promote_handoff(
    session_id: SessionId,
    xdg: &XdgRoots,
    config_store: &ConfigStore,
    subscribers: &Arc<Mutex<SubscriberRegistry>>,
    handoffs: &Arc<Mutex<BTreeMap<SessionId, crate::skills::HandoffPlan>>>,
) {
    let plan = {
        let mut guard = lock_unpoison(handoffs);
        guard.remove(&session_id)
    };
    let Some(plan) = plan else {
        return;
    };
    match crate::skills::promote_handoff_plan(xdg, config_store, &plan) {
        Ok(()) => {
            lock_unpoison(subscribers).broadcast_global(&HostEvent::SkillsCatalogUpdated);
        }
        Err(error) => {
            let store = harutal_skills::PendingSuggestionsStore::new(xdg.pending_skills_dir());
            let _ignored = store.save(&plan.suggestion);
            if plan.staging_path.is_dir()
                && std::fs::symlink_metadata(&plan.staging_path)
                    .is_ok_and(|metadata| !metadata.file_type().is_symlink())
            {
                let _ignored = std::fs::remove_dir_all(&plan.staging_path);
            }
            let host_error = crate::skills::map_handoff_error(&error);
            lock_unpoison(subscribers).emit(
                session_id,
                &HostEvent::HostError {
                    session_id: Some(session_id),
                    error: host_error,
                },
                false,
                None,
            );
        }
    }
}

fn translate_ui_event(session_id: SessionId, event: UiEvent) -> (HostEvent, bool, Option<Seq>) {
    match event {
        UiEvent::EventAppended(envelope) => {
            let seq = envelope.seq;
            (
                HostEvent::EventAppended {
                    session_id,
                    envelope,
                },
                true,
                Some(seq),
            )
        }
        UiEvent::StreamDelta {
            turn_id,
            step_id,
            channel,
            text,
        } => (
            HostEvent::StreamDelta {
                session_id,
                turn_id,
                step_id,
                channel: match channel {
                    harutal_agent::protocol::StreamChannel::Text => StreamChannel::Text,
                    harutal_agent::protocol::StreamChannel::Reasoning => StreamChannel::Reasoning,
                },
                text,
            },
            false,
            None,
        ),
        UiEvent::RetryScheduled {
            request_id,
            attempt,
            max_attempts,
            delay,
            error,
        } => (
            HostEvent::RetryScheduled {
                session_id,
                retry: RetryViewDto {
                    request_id,
                    attempt,
                    max_attempts,
                    delay,
                    error,
                },
            },
            false,
            None,
        ),
        UiEvent::ApprovalRequired {
            approval_id,
            prompt,
            child_session_id,
        } => (
            HostEvent::ApprovalRequired {
                session_id,
                approval_id,
                prompt,
                child_session_id,
            },
            true,
            None,
        ),
        UiEvent::ApprovalDecided {
            approval_id,
            decision,
        } => (
            HostEvent::ApprovalDecided {
                session_id,
                approval_id,
                decision,
            },
            true,
            None,
        ),
        UiEvent::StatusChanged(status) => {
            let (activity, compaction) = match status {
                SessionStatus::Idle => (
                    SessionActivity::Idle {
                        last_turn_end: None,
                        interrupted: false,
                    },
                    None,
                ),
                SessionStatus::RunningTurn | SessionStatus::AwaitingApproval => (
                    SessionActivity::Running {
                        phase: TurnPhase::Preparing,
                    },
                    None,
                ),
                SessionStatus::Compacting => (
                    SessionActivity::Running {
                        phase: TurnPhase::Preparing,
                    },
                    Some(CompactionState::Running),
                ),
                SessionStatus::WaitingForChildren { running } => {
                    (SessionActivity::WaitingForChildren { running }, None)
                }
                SessionStatus::Closed => (SessionActivity::Closed, None),
            };
            (
                HostEvent::StatusChanged {
                    session_id,
                    activity,
                    compaction,
                },
                false,
                None,
            )
        }
        UiEvent::CompactionProgress { status } => (
            HostEvent::StatusChanged {
                session_id,
                activity: SessionActivity::Idle {
                    last_turn_end: None,
                    interrupted: false,
                },
                compaction: Some(CompactionState::Finished { status }),
            },
            false,
            None,
        ),
        UiEvent::Error(message) | UiEvent::Warning(message) => (
            HostEvent::HostError {
                session_id: Some(session_id),
                error: HostError::Internal(message),
            },
            false,
            None,
        ),
        UiEvent::CommandError { kind, message } => {
            let error = match kind {
                harutal_agent::protocol::CommandErrorKind::Cancelled => HostError::Cancelled,
                _ => HostError::Internal(message),
            };
            (
                HostEvent::HostError {
                    session_id: Some(session_id),
                    error,
                },
                false,
                None,
            )
        }
    }
}

/// Waits for one wake signal, disabling the wake arm once its sender channel closes.
async fn wait_wake(wake_rx: &mut Option<mpsc::UnboundedReceiver<()>>) -> bool {
    let Some(receiver) = wake_rx.as_mut() else {
        std::future::pending::<()>().await;
        return false;
    };
    let woke = receiver.recv().await.is_some();
    if !woke {
        *wake_rx = None;
    }
    woke
}

fn concurrency_limits(
    config: &ConfigV1,
) -> Vec<((ProviderId, ModelId), Option<std::num::NonZeroU32>)> {
    let mut entries = Vec::new();
    for (provider_id, provider) in &config.providers {
        for (model_id, model) in &provider.models {
            entries.push((
                (provider_id.clone(), model_id.clone()),
                model.max_concurrent_requests,
            ));
        }
    }
    entries
}

fn apply_overrides(cfg: &mut ConfigV1, overrides: &SessionOverrides) {
    if let Some(provider) = &overrides.provider {
        cfg.agent.provider = provider.clone();
    }
    if let Some(model) = &overrides.model {
        cfg.agent.model = Some(model.clone());
    }
    if let Some(reasoning) = &overrides.reasoning {
        cfg.agent.reasoning = Some(reasoning.clone());
    }
    if let Some(mode) = overrides.permission_mode {
        cfg.permissions.mode = mode;
    }
    if let Some(enabled) = overrides.subagents_enabled {
        cfg.agent.subagents_enabled = enabled;
    }
    if let Some(enabled) = overrides.ast_tools_enabled {
        cfg.agent.ast_tools_enabled = enabled;
    }
    if let Some(steps) = overrides.max_steps_per_turn {
        cfg.agent.max_steps_per_turn = steps;
    }
}

fn paginate_envelopes(
    envelopes: Vec<EventEnvelope>,
    budget_bytes: usize,
) -> Vec<Vec<EventEnvelope>> {
    if envelopes.is_empty() {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut current = Vec::new();
    let mut current_bytes = 0usize;
    for env in envelopes {
        let approx = serde_json::to_string(&env)
            .map(|s| s.len() + 1)
            .unwrap_or(256);
        if !current.is_empty() && current_bytes.saturating_add(approx) > budget_bytes {
            chunks.push(std::mem::take(&mut current));
            current_bytes = 0;
        }
        current_bytes = current_bytes.saturating_add(approx);
        current.push(env);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn build_loaded_config_view(
    revision: ConfigRevision,
    loaded: &LoadedConfig,
    cache_dir: &Path,
) -> Result<LoadedConfigView, HostError> {
    let cfg = loaded.config();
    let config_json = serde_json::to_value(cfg)
        .map_err(|error| HostError::Internal(format!("config json failed: {error}")))?;
    let mut provenance = BTreeMap::new();
    let key_paths: &[&[&str]] = &[
        &["agent", "provider"],
        &["agent", "model"],
        &["agent", "reasoning"],
        &["agent", "output_limit_tokens"],
        &["agent", "max_steps_per_turn"],
        &["agent", "subagents_enabled"],
        &["agent", "ast_tools_enabled"],
        &["permissions", "mode"],
    ];
    for segments in key_paths {
        let prov = loaded.provenance(segments);
        provenance.insert(segments.join("."), prov);
    }
    let diagnostics = loaded
        .diagnostics()
        .iter()
        .map(|d| format!("{}: {}", d.path, d.message))
        .collect();
    let queries: Vec<_> = cfg
        .providers
        .iter()
        .flat_map(|(pid, p)| {
            p.models
                .keys()
                .map(move |mid| (pid.clone(), mid.clone(), p.base_url.clone(), p.api))
        })
        .collect();
    let detected_response_states = cached_resolved_response_states(cache_dir, &queries)
        .into_iter()
        .map(|((provider, model), state)| (format!("{provider}/{model}"), format!("{state:?}")))
        .collect();
    Ok(LoadedConfigView {
        revision,
        read_only: false,
        provider: Some(cfg.agent.provider.clone()),
        model: cfg.agent.model.clone(),
        reasoning: cfg.agent.reasoning.clone(),
        permission_mode: cfg.permissions.mode,
        subagents_enabled: cfg.agent.subagents_enabled,
        ast_tools_enabled: cfg.agent.ast_tools_enabled,
        config: config_json,
        provenance,
        diagnostics,
        detected_response_states,
    })
}

fn apply_edit_ops(doc: &mut DocumentMut, ops: &[ConfigEditOp]) -> Result<(), ConfigError> {
    for op in ops {
        match op {
            ConfigEditOp::SetKey { path, value } => {
                if path.is_empty() {
                    return Err(ConfigError::Edit {
                        path: String::new(),
                        message: "setting path must not be empty".to_owned(),
                    });
                }
                let item = json_to_toml_item(value).map_err(|message| ConfigError::Edit {
                    path: path.join("."),
                    message,
                })?;
                set_toml_path(doc.as_table_mut(), path, item)?;
            }
            ConfigEditOp::ResetKey { path } => {
                if path.is_empty() {
                    return Err(ConfigError::Edit {
                        path: String::new(),
                        message: "setting path must not be empty".to_owned(),
                    });
                }
                if path.len() == 1 && path[0] == "version" {
                    return Err(ConfigError::Edit {
                        path: "version".to_owned(),
                        message: "version cannot be reset".to_owned(),
                    });
                }
                remove_toml_path(doc.as_table_mut(), path);
            }
        }
    }
    Ok(())
}

fn json_to_toml_item(value: &Value) -> Result<Item, String> {
    let val = match value {
        Value::Bool(b) => toml_edit::Value::from(*b),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                toml_edit::Value::from(i)
            } else if let Some(f) = n.as_f64() {
                toml_edit::Value::from(f)
            } else {
                return Err("number out of range for TOML".to_owned());
            }
        }
        Value::String(s) => toml_edit::Value::from(s.as_str()),
        Value::Array(items) => {
            let mut arr = toml_edit::Array::new();
            for item in items {
                let converted = json_to_toml_item(item)?
                    .into_value()
                    .map_err(|_item| "nested tables in arrays are unsupported".to_owned())?;
                arr.push(converted);
            }
            toml_edit::Value::Array(arr)
        }
        Value::Object(map) => {
            let mut tbl = Table::new();
            for (k, v) in map {
                tbl.insert(k, json_to_toml_item(v)?);
            }
            return Ok(Item::Table(tbl));
        }
        Value::Null => return Err("TOML does not support null values".to_owned()),
    };
    Ok(Item::Value(val))
}

fn set_toml_path(
    table: &mut dyn TableLike,
    path: &[String],
    item: Item,
) -> Result<(), ConfigError> {
    let (head, tail) = path.split_first().ok_or_else(|| ConfigError::Edit {
        path: String::new(),
        message: "empty path".to_owned(),
    })?;
    if tail.is_empty() {
        table.insert(head, item);
        return Ok(());
    }
    if !table.contains_key(head) {
        table.insert(head, Item::Table(Table::new()));
    }
    let next = table
        .get_mut(head)
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| ConfigError::Edit {
            path: path.join("."),
            message: format!("`{head}` is not a table"),
        })?;
    set_toml_path(next, tail, item)
}

fn remove_toml_path(table: &mut dyn TableLike, path: &[String]) -> bool {
    let Some((head, tail)) = path.split_first() else {
        return false;
    };
    if tail.is_empty() {
        return table.remove(head).is_some();
    }
    let Some(next) = table.get_mut(head).and_then(Item::as_table_like_mut) else {
        return false;
    };
    remove_toml_path(next, tail)
}

fn config_error_path(error: &ConfigError) -> String {
    match error {
        ConfigError::Edit { path, .. } => path.clone(),
        ConfigError::Validation { issues } => issues
            .first()
            .map(|issue| issue.path.clone())
            .unwrap_or_default(),
        _ => String::new(),
    }
}

fn credential_name_for_provider(
    config: &ConfigV1,
    provider_id: &ProviderId,
) -> Result<CredentialName, HostError> {
    let Some(provider) = config.providers.get(provider_id) else {
        return Err(HostError::InvalidRequest(format!(
            "provider `{}` is not configured",
            provider_id.as_ref()
        )));
    };
    match &provider.credential {
        CredentialRef::KeychainOrFallback(name) => Ok(name.clone()),
        CredentialRef::EnvVar(var) => Err(HostError::InvalidRequest(format!(
            "provider `{}` uses env:{var}; cannot store secret in keychain",
            provider_id.as_ref()
        ))),
    }
}

fn scan_workspace_sessions(
    sessions_dir: &Path,
    workspace: &Path,
    live_snapshot: &BTreeMap<SessionId, (SessionStatusKind, u32, Option<Seq>)>,
) -> Vec<SessionListItem> {
    let Ok(entries) = fs::read_dir(sessions_dir) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let dir = SessionDir::new(entry.path());
        if !dir.events_path().is_file() {
            continue;
        }
        let log = JsonlLog::for_session(&dir);
        let Ok(header) = log.read_header() else {
            continue;
        };
        if canonicalize_or(header.workspace.clone()) != workspace {
            continue;
        }
        let title = dir.read_title().ok().flatten();
        let (status, pending_approvals, last_seq) = live_snapshot
            .get(&header.session_id)
            .copied()
            .unwrap_or((SessionStatusKind::Idle, 0, None));
        let lineage = header.lineage().cloned();
        items.push(SessionListItem {
            session_id: header.session_id,
            workspace: header.workspace,
            title,
            lineage,
            updated_at: Some(header.created_at),
            last_seq,
            status,
            pending_approvals,
        });
    }
    items.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
    items
}

fn count_sessions_pair(sessions_dir: &Path, workspace: Option<&Path>) -> (u64, u64) {
    let Ok(entries) = fs::read_dir(sessions_dir) else {
        return (0, 0);
    };
    let mut total = 0u64;
    let mut matched = 0u64;
    for entry in entries.filter_map(Result::ok) {
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let dir = SessionDir::new(entry.path());
        if !dir.events_path().is_file() {
            continue;
        }
        total = total.saturating_add(1);
        if let Some(ws) = workspace
            && let Ok(header) = JsonlLog::for_session(&dir).read_header()
            && canonicalize_or(header.workspace.clone()) == ws
        {
            matched = matched.saturating_add(1);
        }
    }
    (total, matched)
}

fn canonicalize_or(path: PathBuf) -> PathBuf {
    fs::canonicalize(&path).unwrap_or(path)
}

fn lock_unpoison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
