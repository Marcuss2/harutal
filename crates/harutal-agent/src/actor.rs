//! Session actor construction, command handling, and the shared lazy durable event sink.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use harutal_config::schema::{ConfigError, ConfigV1};
use harutal_config::xdg::XdgRoots;
use harutal_core::compaction::CompactionWarning;
use harutal_core::content::UserContentPart;
use harutal_core::error::{DiagnosticWarning, ImageError, SessionDiagnostic, ToolError};
use harutal_core::events::{
    CompactionStatus, CompactionTrigger, EventEnvelope, ResetReason, SessionEvent, SessionHeader,
};
use harutal_core::ids::{ApprovalId, Seq, SessionId, Sha256Digest};
use harutal_core::policy::{ApprovalDecision, ApprovalPrompt};
use harutal_core::subagent::{SubagentLineage, SubagentName};
use harutal_core::traits::{BlobReader, CancelToken, CodeRuntime, LlmClient};
use harutal_llm::{ProviderResolver, ResponseStateCache};
use harutal_runtime::ResetSink;
use harutal_store::StoreError;
use harutal_store::blobs::{BlobLimits, BlobStore};
use harutal_store::fs::SessionDir;
use harutal_store::jsonl::{JsonlLog, JsonlWriter, SPLIT_EVENT_THRESHOLD};
use harutal_store::lock::SessionLock;
use harutal_store::projection::{ProjectionEngine, expand_context_checkpoints};
use harutal_store::recovery::recover_writer;
use jiff::Timestamp;
use secrecy::ExposeSecret as _;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::compaction::complete::{CompleteCompactionConfig, CompleteCompactionDriver};
use crate::compaction::reminders::ReminderState;
use crate::policy::PolicyEngine;
use crate::prompt::PromptManager;
use crate::protocol::{
    AgentError, ChildSessionObserver, SessionCommand, SessionCommandHandler, SessionStatus,
    SourceReattachment, UiEvent, UserImageAttachment,
};
use crate::redact::{
    SharedRedactor, redact_event, redact_events, redact_ui_event, replace_redactor, shared_redactor,
};
use crate::redactor::SecretRedactor;
use crate::swarm::{InboundItem, SharedEndpoint, format_inbound_batch};
use crate::tools::agents::{
    AgentToolsHandler, SubagentOrchestrator, SubagentOrchestratorConfig, SubagentResultSlot,
    SubagentTreeState,
};
use crate::tools::context_compact::ContextCompactHandler;
use crate::tools::context_read::ContextBudget;
use crate::tools::fs::FsExecutor;
use crate::tools::pipeline::{
    ApprovalChannel, ApprovalOutcome, EventSink, FsToolHandler, ProgramClockPause, ToolPipeline,
    ToolPipelineConfig,
};
use crate::tools::skills::SkillsTools;
use crate::turn_loop::{
    SessionRuntime, TurnContext, UiEmitter, WarningWatchdog, consume_provider_item_drops,
    diagnostic_warning_text, lock, next_turn_id, push_ui,
};

/// Construction inputs for the Wave 1 session actor.
#[derive(Clone)]
pub struct SessionActorConfig {
    /// Session `UUIDv7`.
    pub session_id: SessionId,
    /// Canonical workspace root.
    pub workspace: PathBuf,
    /// Explicit XDG roots; tests never use ambient home state.
    pub xdg: XdgRoots,
    /// Typed v1 settings.
    pub config: ConfigV1,
    /// Harutal-owned Monty worker executable.
    pub worker_binary: PathBuf,
    /// Provider capability/credential resolver.
    pub resolver: Arc<dyn ProviderResolver>,
    /// Canonical provider client.
    pub llm: Arc<dyn LlmClient>,
    /// Persistent Monty runtime.
    pub runtime: Arc<dyn CodeRuntime>,
    /// Approval clock pause seam for the active runtime.
    pub clock: Arc<dyn ProgramClockPause>,
    /// Durable event sink, optionally wrapped by a test crash barrier.
    pub sink: Arc<dyn EventSink>,
    /// Shared current-turn cancellation token, replaced for each new turn.
    pub cancel: Arc<Mutex<CancelToken>>,
    /// Runtime reset notification sink shared with the Monty worker pool.
    pub reset_sink: Arc<SessionResetSink>,
    /// Optional observer receiving live [`UiEvent`]s emitted by spawned child subagents.
    pub child_observer: Option<Arc<dyn ChildSessionObserver>>,
}

/// Reset notification sink that records `runtime/reset` events through the injected sink.
pub struct SessionResetSink {
    session_id: SessionId,
    sink: Arc<dyn EventSink>,
    error: Mutex<Option<ToolError>>,
    ui: Mutex<Option<Arc<Mutex<Vec<UiEvent>>>>>,
    redactor: Mutex<SharedRedactor>,
}

impl SessionResetSink {
    /// Creates a reset sink bound to one session and durable event sink.
    #[must_use]
    pub fn new(session_id: SessionId, sink: Arc<dyn EventSink>) -> Self {
        Self {
            session_id,
            sink,
            error: Mutex::new(None),
            ui: Mutex::new(None),
            redactor: Mutex::new(shared_redactor(SecretRedactor::empty())),
        }
    }

    /// Forwards recorded `runtime/reset` events to the active turn UI buffer.
    pub(crate) fn set_ui(&self, buffer: Option<Arc<Mutex<Vec<UiEvent>>>>) {
        *lock(&self.ui) = buffer;
    }

    /// Shares the actor's redactor so reset events use the same host pass.
    pub(crate) fn set_redactor(&self, redactor: SharedRedactor) {
        *lock(&self.redactor) = redactor;
    }

    /// Takes the first sink failure observed while recording a runtime reset.
    #[must_use]
    pub fn take_error(&self) -> Option<ToolError> {
        lock(&self.error).take()
    }
}

impl ResetSink for SessionResetSink {
    fn worker_reset(&self, session_id: SessionId, reason: ResetReason) {
        if session_id != self.session_id {
            return;
        }
        let event = SessionEvent::RuntimeReset { reason };
        let event = {
            let shared = lock(&self.redactor).clone();
            redact_event(&shared, &event)
        };
        match self
            .sink
            .append_batch_envelopes(std::slice::from_ref(&event))
        {
            Ok(envelopes) => {
                if let Some(buffer) = lock(&self.ui).clone() {
                    for envelope in envelopes {
                        push_ui(&buffer, UiEvent::EventAppended(envelope));
                    }
                }
            }
            Err(error) => {
                let mut slot = lock(&self.error);
                if slot.is_none() {
                    *slot = Some(error);
                }
            }
        }
    }
}

/// Forwarding handle from a child subagent to its root session's approval queue.
pub(crate) struct ForwardedApprovals {
    pub(crate) parent: Arc<ActorApprovals>,
    pub(crate) child_session_id: SessionId,
    pub(crate) child_name: SubagentName,
}

/// Explicit actor role distinguishing a root session from a spawned child subagent.
pub(crate) enum SessionRole {
    /// Top-level user session owning a fresh root [`SubagentTreeState`].
    Root,
    /// Recursive child subagent sharing its root tree and forwarding approvals.
    Child(Box<ChildSessionOptions>),
}

/// Optional child-session wiring passed by [`SubagentOrchestrator`].
pub(crate) struct ChildSessionOptions {
    pub(crate) lineage: SubagentLineage,
    pub(crate) tree: Arc<SubagentTreeState>,
    pub(crate) forwarded_approvals: ForwardedApprovals,
    pub(crate) subagent_context: Option<Value>,
    pub(crate) result_slot: SubagentResultSlot,
    pub(crate) cargo_target_dir: Option<PathBuf>,
    pub(crate) rustc_wrapper: Option<PathBuf>,
}

struct RuntimeDeps {
    session_id: SessionId,
    workspace: PathBuf,
    xdg: XdgRoots,
    worker_binary: PathBuf,
    policy: PolicyEngine,
    fs: Arc<dyn FsToolHandler>,
    sink: Arc<ActorSink>,
    log: JsonlLog,
    approvals: Arc<ActorApprovals>,
    root_approvals: Arc<ActorApprovals>,
    clock: Arc<dyn ProgramClockPause>,
    resolver: Arc<dyn ProviderResolver>,
    llm: Arc<dyn LlmClient>,
    runtime: Arc<dyn CodeRuntime>,
    redactor: SharedRedactor,
    lineage: Option<SubagentLineage>,
    tree: Arc<SubagentTreeState>,
    result_slot: SubagentResultSlot,
    cargo_target_dir: Option<PathBuf>,
    rustc_wrapper: Option<PathBuf>,
    child_observer: Option<Arc<dyn ChildSessionObserver>>,
    endpoint: SharedEndpoint,
}

impl RuntimeDeps {
    fn build(
        &self,
        config: &ConfigV1,
        existing_prompt: Option<&Arc<Mutex<PromptManager>>>,
    ) -> Result<SessionRuntime, AgentError> {
        let mut redactor = SecretRedactor::empty();
        for provider_id in config.providers.keys() {
            if let Ok(secret) = self.resolver.credential(provider_id) {
                let value = secret.expose_secret();
                if !value.is_empty() {
                    redactor.add_secret(value).map_err(|error| {
                        AgentError::InvalidState(format!(
                            "failed to initialize the secret redactor: {error}"
                        ))
                    })?;
                }
            }
        }
        replace_redactor(&self.redactor, redactor.clone());
        let capabilities = config.agent.model.as_ref().map_or_else(
            harutal_core::llm::ModelCapabilities::conservative_fallback,
            |model| self.resolver.capabilities(&config.agent.provider, model),
        );
        let policy = config.compaction.policy()?;
        let output_limit = capabilities.effective_output_limit(config.agent.output_limit_tokens);
        let budget = ContextBudget {
            context_window: capabilities.context_window.value,
            output_limit_tokens: output_limit,
            policy,
        };
        let warnings: Vec<DiagnosticWarning> = policy
            .warnings(capabilities.context_window.value, output_limit)
            .into_iter()
            .map(|warning| map_compaction_warning(&warning))
            .collect();
        let blob_limits = BlobLimits {
            max_image_bytes: config.limits.max_image_bytes,
            max_pixels: BlobLimits::default().max_pixels,
        };
        let dir = SessionDir::for_session(&self.xdg.sessions_dir(), &self.session_id);
        let blobs = Arc::new(BlobStore::with_limits(dir, blob_limits));
        let sink_ref: Arc<ActorSink> = Arc::clone(&self.sink);
        let sink: Arc<dyn EventSink> = sink_ref;
        let approvals_ref: Arc<ActorApprovals> = Arc::clone(&self.approvals);
        let approvals: Arc<dyn ApprovalChannel> = approvals_ref;
        let agents_handler: Arc<dyn AgentToolsHandler> =
            Arc::new(SubagentOrchestrator::new(SubagentOrchestratorConfig {
                session_id: self.session_id,
                lineage: self.lineage.clone(),
                workspace: self.workspace.clone(),
                cargo_target_dir: self.cargo_target_dir.clone(),
                rustc_wrapper: self.rustc_wrapper.clone(),
                xdg: self.xdg.clone(),
                config: config.clone(),
                worker_binary: self.worker_binary.clone(),
                resolver: Arc::clone(&self.resolver),
                llm: Arc::clone(&self.llm),
                runtime: Arc::clone(&self.runtime),
                clock: Arc::clone(&self.clock),
                sink: Arc::clone(&sink),
                log: self.log.clone(),
                blobs: Arc::clone(&blobs),
                redactor: Arc::clone(&self.redactor),
                tree: Arc::clone(&self.tree),
                parent_approvals: Arc::clone(&self.root_approvals),
                result_slot: Arc::clone(&self.result_slot),
                child_observer: self.child_observer.clone(),
            }));
        let pipeline = ToolPipeline::new(ToolPipelineConfig {
            session_id: self.session_id,
            policy: self.policy.clone(),
            redactor: redactor.clone(),
            sessions_root: self.xdg.sessions_dir(),
            budget,
            fs: Arc::clone(&self.fs),
            sink: Arc::clone(&sink),
            approvals,
            permission_mode: config.permission_mode(),
            shell_priority: config.limits.shell_priority,
        })
        .with_clock(Arc::clone(&self.clock))
        .with_blobs(Arc::clone(&blobs))
        .with_max_data_bytes(config.limits.subagent_max_data_bytes)
        .with_cargo_target_dir(self.cargo_target_dir.clone())
        .with_rustc_wrapper(self.rustc_wrapper.clone())
        .with_subagents_enabled(config.agent.subagents_enabled)
        .with_ast_tools_enabled(config.agent.ast_tools_enabled)
        .with_endpoint(Arc::clone(&self.endpoint))
        .with_agents_handler(agents_handler)
        .with_skills_handler(Arc::new(SkillsTools::new(
            self.xdg.clone(),
            self.workspace.clone(),
            config.clone(),
            self.xdg.sessions_dir(),
            self.session_id,
            Arc::clone(&sink),
            redactor.clone(),
        )));
        let prompt = match existing_prompt {
            Some(existing) => {
                let rebuilt = lock(existing).rebuild_with_pinned_state(
                    &self.xdg,
                    &self.workspace,
                    config,
                    pipeline.descriptors(),
                )?;
                Arc::new(Mutex::new(rebuilt))
            }
            None => Arc::new(Mutex::new(PromptManager::new(
                &self.xdg,
                &self.workspace,
                config,
                pipeline.descriptors(),
            )?)),
        };
        let pending_compaction = pipeline.pending_compaction();
        let pipeline = Arc::new(
            pipeline.with_compactor(Arc::new(
                ContextCompactHandler::new(
                    self.session_id,
                    self.xdg.sessions_dir(),
                    sink,
                    budget,
                    Arc::clone(&prompt),
                )
                .with_pending(pending_compaction),
            )),
        );
        Ok(SessionRuntime {
            pipeline,
            prompt,
            settings: config.clone(),
            blobs,
            warnings,
            redactor: Arc::clone(&self.redactor),
            state_cache: Arc::new(ResponseStateCache::new(self.xdg.cache_dir())),
        })
    }
}

/// Extracts deduplicated `/skill-name` candidates appearing at byte 0 or after whitespace.
///
/// Tokens containing another `/` (filesystem paths and URLs) are ignored, and trailing sentence
/// punctuation is stripped so `"try /writing-for-agents."` matches `writing-for-agents`.
fn extract_slash_skill_candidates(text: &str) -> Vec<harutal_core::skills::SkillName> {
    let mut seen: BTreeSet<harutal_core::skills::SkillName> = BTreeSet::new();
    let mut candidates = Vec::new();
    let mut prev_is_boundary = true;
    for (byte_idx, ch) in text.char_indices() {
        if ch == '/' && prev_is_boundary {
            let after = &text[byte_idx + 1..];
            let token_end = after.find(char::is_whitespace).unwrap_or(after.len());
            let raw_token = &after[..token_end];
            if !raw_token.is_empty() && !raw_token.contains('/') {
                let trimmed = raw_token.trim_end_matches([
                    '.', ',', ';', ':', '!', '?', ')', ']', '}', '"', '\'', '`',
                ]);
                if let Ok(name) = harutal_core::skills::SkillName::try_new(trimmed.to_owned())
                    && seen.insert(name.clone())
                {
                    candidates.push(name);
                }
            }
        }
        prev_is_boundary = ch.is_whitespace();
    }
    candidates
}

/// Expands explicit `/skill-name` user invocations into skill-body blocks.
///
/// Leading and inline whitespace-delimited `/skill-name` tokens are resolved through the
/// trust-gated user-invocable loader (skipping filesystem paths and URLs). Unknown names stay
/// untouched; disabled or non-user-invocable skills emit a diagnostic note. A single leading
/// `/skill-name [remainder]` preserves the `User command: ...` format for backward compatibility.
fn apply_explicit_skill_invocation(
    xdg: &XdgRoots,
    workspace: &Path,
    config: &ConfigV1,
    text: String,
) -> String {
    let candidates = extract_slash_skill_candidates(&text);
    if candidates.is_empty() {
        return text;
    }
    let engine = harutal_skills::SkillsEngine::new(xdg.clone());
    let mut loaded_skills: Vec<(harutal_core::skills::SkillName, String)> = Vec::new();
    let mut notices: Vec<String> = Vec::new();
    for name in candidates {
        match engine.load_user_invocable(config, Some(workspace), &name) {
            Ok(loaded) => loaded_skills.push((name, loaded.detail.body)),
            Err(harutal_skills::SkillError::NotFound { .. }) => {}
            Err(error) => {
                notices.push(format!("[Skill `/{name}` was not invoked: {error}]"));
            }
        }
    }
    if loaded_skills.is_empty() && notices.is_empty() {
        return text;
    }
    if let Some(rest) = text.strip_prefix('/')
        && loaded_skills.len() == 1
        && notices.is_empty()
    {
        let (leading_token, remainder) = match rest.find(char::is_whitespace) {
            Some(index) => (&rest[..index], rest[index..].trim_start()),
            None => (rest, ""),
        };
        let (name, body) = &loaded_skills[0];
        if leading_token == name.as_ref() {
            return if remainder.is_empty() {
                format!("User command: {text}\n\n<skill name=\"{name}\">\n{body}\n</skill>")
            } else {
                format!(
                    "User command: {text}\n\n<skill name=\"{name}\">\n{body}\n</skill>\n\n{remainder}"
                )
            };
        }
    }
    let mut output = text;
    for (name, body) in loaded_skills {
        output.push_str(&format!("\n\n<skill name=\"{name}\">\n{body}\n</skill>"));
    }
    for notice in notices {
        output.push_str(&format!("\n\n{notice}"));
    }
    output
}

fn map_compaction_warning(warning: &CompactionWarning) -> DiagnosticWarning {
    match warning {
        CompactionWarning::ContextWindowBelowBaseline {
            context_window,
            baseline,
        } => DiagnosticWarning::ContextWindowBelowBaseline {
            context_window: context_window.get(),
            baseline: baseline.get(),
        },
        CompactionWarning::OutputLimitExceedsInputBudget {
            context_window,
            output_limit,
            safety_margin_tokens,
        } => DiagnosticWarning::OutputLimitExceedsBudget {
            output_limit_tokens: output_limit.get(),
            context_window: context_window.get(),
            safety_margin_tokens: *safety_margin_tokens,
        },
    }
}

/// Serialized single-agent session actor holding the session writer lock.
pub struct SessionActor {
    session_id: SessionId,
    workspace: PathBuf,
    log: JsonlLog,
    sink: Arc<ActorSink>,
    approvals: Arc<ActorApprovals>,
    session: Arc<Mutex<SessionRuntime>>,
    runtime: Arc<dyn CodeRuntime>,
    llm: Arc<dyn LlmClient>,
    resolver: Arc<dyn ProviderResolver>,
    lock: Option<Arc<SessionLock>>,
    cancel: Arc<Mutex<CancelToken>>,
    reset_sink: Arc<SessionResetSink>,
    reminders: Arc<Mutex<ReminderState>>,
    memory_reminders: Arc<Mutex<crate::memory::MemoryReminderState>>,
    permission_notices: Arc<Mutex<crate::notices::PermissionNoticeState>>,
    diagnosed_provider_drops: Arc<Mutex<BTreeSet<Seq>>>,
    warning_watchdog: Arc<Mutex<WarningWatchdog>>,
    live_sender: Option<mpsc::UnboundedSender<UiEvent>>,
    settings_rx: Option<Arc<Mutex<mpsc::UnboundedReceiver<ConfigV1>>>>,
    subagent_context: Option<Value>,
    endpoint: SharedEndpoint,
    wake_rx: Option<mpsc::UnboundedReceiver<()>>,
    deps: RuntimeDeps,
    active: Option<ActiveTurn>,
    closed: bool,
}

/// Which serialized operation currently owns the actor's active task slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveKind {
    Turn,
    FullCompaction,
}

struct ActiveTurn {
    kind: ActiveKind,
    task: tokio::task::JoinHandle<()>,
    done_rx: oneshot::Receiver<Result<(), AgentError>>,
    approval_rx: mpsc::UnboundedReceiver<ApprovalNotice>,
    events: Arc<Mutex<Vec<UiEvent>>>,
    last_notified: Option<ApprovalId>,
    cancel: CancelToken,
}

enum DriveStatus {
    Finished,
    AwaitingApproval,
}

impl SessionActor {
    /// Creates the session actor, acquiring the writer lock and recovering the log.
    ///
    /// # Errors
    ///
    /// Returns a typed error when configuration validation fails, the session lock is held, or
    /// the session log cannot be opened or recovered.
    pub fn new(config: SessionActorConfig) -> Result<Self, AgentError> {
        Self::new_with_role(config, SessionRole::Root)
    }

    pub(crate) fn new_with_role(
        config: SessionActorConfig,
        role: SessionRole,
    ) -> Result<Self, AgentError> {
        let SessionActorConfig {
            session_id,
            workspace: configured_workspace,
            xdg,
            config: initial_config,
            worker_binary,
            resolver,
            llm,
            runtime,
            clock,
            sink: injected_sink,
            cancel,
            reset_sink,
            child_observer,
        } = config;
        initial_config.validate()?;
        let dir = SessionDir::for_session(&xdg.sessions_dir(), &session_id);
        dir.ensure_layout()?;
        let writer_lock = Arc::new(SessionLock::acquire_writer(&dir)?);
        let policy = PolicyEngine::with_xdg_roots(&configured_workspace, &xdg)
            .map_err(|error| ConfigError::validation("workspace", error.to_string()))?;
        let workspace = policy.workspace_root().to_path_buf();
        let (
            lineage,
            tree,
            forwarded_approvals,
            subagent_context,
            result_slot,
            cargo_target_dir,
            rustc_wrapper,
        ) = match role {
            SessionRole::Child(options) => (
                Some(options.lineage),
                options.tree,
                Some(options.forwarded_approvals),
                options.subagent_context,
                options.result_slot,
                options.cargo_target_dir,
                options.rustc_wrapper,
            ),
            SessionRole::Root => (
                None,
                Arc::new(SubagentTreeState::new(
                    session_id,
                    workspace.clone(),
                    xdg.sessions_dir(),
                )),
                None,
                None,
                Arc::new(Mutex::new(None)),
                None,
                None,
            ),
        };
        let (endpoint, wake_rx) = tree.register_endpoint(session_id);
        let log = JsonlLog::for_session(&dir);
        if log.path().exists() {
            let header = log.read_header()?;
            if header.session_id != session_id {
                return Err(AgentError::InvalidState(
                    "session header does not match the requested session id".to_owned(),
                ));
            }
        } else {
            let mut header = SessionHeader::new(
                session_id,
                Timestamp::now(),
                workspace.clone(),
                env!("CARGO_PKG_VERSION"),
            );
            if let Some(child_lineage) = &lineage {
                header = header.with_lineage(Some(child_lineage.clone()));
            }
            log.create(&header)?;
        }
        recover_writer(&log, Timestamp::now())?;
        let pending_approval = Arc::new(Mutex::new(VecDeque::new()));
        let approvals = Arc::new(ActorApprovals::new(
            Arc::clone(&pending_approval),
            forwarded_approvals,
        ));
        approvals.set_idle_wake(Arc::clone(&endpoint));
        let root_approvals = approvals.root_target();
        let redactor = shared_redactor(SecretRedactor::empty());
        let warning_watchdog = Arc::new(Mutex::new(WarningWatchdog::new()));
        let sink = Arc::new(ActorSink::new(
            Arc::clone(&injected_sink),
            pending_approval,
            Arc::clone(&redactor),
            Arc::clone(&warning_watchdog),
        ));
        if lineage.is_none() {
            let sink_trait: Arc<dyn EventSink> = Arc::clone(&sink) as Arc<dyn EventSink>;
            tree.set_root_sink(sink_trait);
            tree.set_tree_max_tokens(initial_config.limits.subagent_tree_max_tokens);
        }
        reset_sink.set_redactor(Arc::clone(&redactor));
        let fs: Arc<dyn FsToolHandler> = Arc::new(FsExecutor::new(policy.clone()));
        let deps = RuntimeDeps {
            session_id,
            workspace: workspace.clone(),
            xdg,
            worker_binary,
            policy,
            fs,
            sink: Arc::clone(&sink),
            log: log.clone(),
            approvals: Arc::clone(&approvals),
            root_approvals,
            clock,
            resolver: Arc::clone(&resolver),
            llm: Arc::clone(&llm),
            runtime: Arc::clone(&runtime),
            redactor,
            lineage,
            tree,
            result_slot,
            cargo_target_dir,
            rustc_wrapper,
            child_observer,
            endpoint: Arc::clone(&endpoint),
        };
        let session = Arc::new(Mutex::new(deps.build(&initial_config, None)?));
        let prompt = {
            let session = lock(&session);
            Arc::clone(&session.prompt)
        };
        let prefix = log.read_active_prefix()?;
        if prefix.events.is_empty() {
            let mut initial_events = lock(&prompt).initial_events();
            for warning in lock(&prompt).take_pending_warnings() {
                initial_events.push(SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                    warning,
                )));
            }
            let runtime_warnings = {
                let session = lock(&session);
                session.warnings.clone()
            };
            for warning in runtime_warnings {
                initial_events.push(SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                    warning,
                )));
            }
            if !initial_events.is_empty() {
                sink.append_batch(&initial_events)?;
            }
        }
        let diagnosed_provider_drops = {
            let origin = lock(&prompt).origin().clone();
            let projected = ProjectionEngine::derive_model_history(&prefix.events, &origin, None);
            Arc::new(Mutex::new(
                projected
                    .provider_item_drops
                    .into_iter()
                    .map(|drop| drop.seq)
                    .collect::<BTreeSet<_>>(),
            ))
        };
        Ok(Self {
            session_id,
            workspace,
            log,
            sink,
            approvals,
            session,
            runtime,
            llm,
            resolver,
            lock: Some(writer_lock),
            cancel,
            reset_sink,
            reminders: Arc::new(Mutex::new(ReminderState::new())),
            memory_reminders: Arc::new(Mutex::new(crate::memory::MemoryReminderState::default())),
            permission_notices: Arc::new(Mutex::new(
                crate::notices::PermissionNoticeState::default(),
            )),
            diagnosed_provider_drops,
            warning_watchdog,
            live_sender: None,
            settings_rx: None,
            subagent_context,
            endpoint,
            wake_rx: Some(wake_rx),
            deps,
            active: None,
            closed: false,
        })
    }

    /// Ensures `system/message` and the initial `instructions/snapshot` exist in the log.
    ///
    /// Subagent creation appends `session/route` before actor construction, which skips the
    /// empty-log `initial_events()` branch. Backfilling only missing prompt/instruction
    /// events ensures every child (fresh or fork) receives `AGENTS.md` without duplicating
    /// events on cold resume.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError`] when reading or appending the session log fails.
    pub(crate) fn ensure_prompt_and_instructions_logged(&self) -> Result<(), AgentError> {
        let prefix = self.log.read_active_prefix()?;
        let has_system = prefix
            .events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::SystemMessage { .. }));
        let has_instructions = prefix
            .events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::InstructionsSnapshot { .. }));
        if has_system && has_instructions {
            return Ok(());
        }
        let events = {
            let session = lock(&self.session);
            lock(&session.prompt).missing_initial_events(has_system, has_instructions)
        };
        if !events.is_empty() {
            self.sink.append_batch(&events)?;
        }
        Ok(())
    }

    /// Returns the shared reactive endpoint for this session.
    pub(crate) fn endpoint(&self) -> SharedEndpoint {
        Arc::clone(&self.endpoint)
    }

    #[cfg(test)]
    pub(crate) fn approvals_handle(&self) -> Arc<ActorApprovals> {
        Arc::clone(&self.approvals)
    }

    #[cfg(test)]
    pub(crate) fn deps_tree_for_test(&self) -> Arc<crate::tools::agents::SubagentTreeState> {
        Arc::clone(&self.deps.tree)
    }

    /// Returns `(used, limit)` when the subagent tree token budget is exhausted.
    pub(crate) fn subagent_tree_budget_exceeded(&self) -> Option<(u64, u64)> {
        self.deps.tree.budget_exceeded_live()
    }

    /// Takes the reactive wakeup receiver once; drivers select on it to wake idle sessions.
    #[must_use]
    pub fn take_wake_receiver(&mut self) -> Option<mpsc::UnboundedReceiver<()>> {
        self.wake_rx.take()
    }

    fn ensure_open(&self) -> Result<(), AgentError> {
        if self.closed {
            return Err(AgentError::InvalidState(
                "session actor is closed".to_owned(),
            ));
        }
        Ok(())
    }

    fn build_user_content(
        &self,
        settings: &ConfigV1,
        text: String,
        images: Vec<UserImageAttachment>,
    ) -> Result<Vec<UserContentPart>, AgentError> {
        let max_images =
            usize::try_from(settings.limits.max_images_per_message).unwrap_or(usize::MAX);
        if images.len() > max_images {
            return Err(AgentError::Image(ImageError::TooMany {
                count: images.len(),
                max_count: max_images,
            }));
        }
        let mut total_bytes: u64 = 0;
        for image in &images {
            let len = u64::try_from(image.bytes.len()).unwrap_or(u64::MAX);
            total_bytes = total_bytes.saturating_add(len);
        }
        if total_bytes > settings.limits.max_message_image_bytes {
            return Err(AgentError::Image(ImageError::MessageTooLarge {
                bytes: total_bytes,
                max_bytes: settings.limits.max_message_image_bytes,
            }));
        }
        let mut parts = Vec::with_capacity(images.len() + 1);
        parts.push(UserContentPart::Text { text });
        let blobs = Arc::clone(&lock(&self.session).blobs);
        for image in images {
            let stored = blobs
                .put_atomic(&image.bytes)
                .map_err(|error| match error {
                    StoreError::Image(image_error) => AgentError::Image(image_error),
                    other => AgentError::Store(other),
                })?;
            parts.push(UserContentPart::Image(stored.image_ref(image.name)));
        }
        Ok(parts)
    }

    async fn start_turn(
        &mut self,
        text: String,
        images: Vec<UserImageAttachment>,
        reattachments: Vec<SourceReattachment>,
        bound_cancel: Option<CancelToken>,
        inbound: Option<Vec<InboundItem>>,
    ) -> Result<Vec<UiEvent>, AgentError> {
        self.ensure_open()?;
        let runtime_handle = tokio::runtime::Handle::try_current().map_err(|error| {
            AgentError::InvalidState(format!(
                "the session actor requires an active Tokio runtime: {error}"
            ))
        })?;
        let mut prelude = Vec::new();
        if self.active.is_some() {
            let ready = self.active.as_mut().map(|active| active.done_rx.try_recv());
            match ready {
                Some(Ok(result)) => {
                    self.finish_active(&mut prelude);
                    self.take_reset_error()?;
                    result?;
                }
                Some(Err(oneshot::error::TryRecvError::Empty)) => {
                    return Err(AgentError::InvalidState(
                        "a turn is already active".to_owned(),
                    ));
                }
                Some(Err(oneshot::error::TryRecvError::Closed)) => {
                    self.finish_active(&mut prelude);
                    return Err(AgentError::InvalidState(
                        "the previous turn task ended without reporting".to_owned(),
                    ));
                }
                None => {}
            }
        }
        let cancel = bound_cancel.unwrap_or_default();
        *lock(&self.cancel) = cancel.clone();
        self.drain_pending_settings(&mut prelude)?;
        if cancel.is_cancelled() {
            push_live(
                &mut prelude,
                self.live_sender.as_ref(),
                UiEvent::StatusChanged(SessionStatus::Idle),
            );
            return Ok(prelude);
        }
        let settings_snapshot = lock(&self.session).settings.clone();
        let text = if inbound.is_some() {
            text
        } else {
            apply_explicit_skill_invocation(
                &self.deps.xdg,
                &self.workspace,
                &settings_snapshot,
                text,
            )
        };
        let content = if inbound.is_some() {
            Vec::new()
        } else {
            self.build_user_content(&settings_snapshot, text, images)?
        };
        if cancel.is_cancelled() {
            push_live(
                &mut prelude,
                self.live_sender.as_ref(),
                UiEvent::StatusChanged(SessionStatus::Idle),
            );
            return Ok(prelude);
        }
        let turn_id = next_turn_id();
        let events = Arc::new(Mutex::new(Vec::new()));
        self.sink.set_ui(Some(Arc::clone(&events)));
        self.reset_sink.set_ui(Some(Arc::clone(&events)));
        push_ui(&events, UiEvent::StatusChanged(SessionStatus::RunningTurn));
        let mut batch = vec![SessionEvent::TurnStart { turn_id }];
        if let Some(items) = inbound {
            let notice_text = format_inbound_batch(&items);
            if !notice_text.is_empty() {
                batch.push(SessionEvent::RuntimeNotice { text: notice_text });
            }
        } else {
            batch.push(SessionEvent::UserMessage { turn_id, content });
        }
        for reattachment in reattachments {
            batch.push(SessionEvent::SourceReattach {
                source: reattachment.source,
                state: reattachment.state,
                sha256: Sha256Digest::from_bytes(reattachment.quote.as_bytes()),
                chars: u64::try_from(reattachment.quote.chars().count()).unwrap_or(u64::MAX),
                truncated: reattachment.truncated,
                redacted: reattachment.redacted,
            });
        }
        self.sink.append_batch(&batch)?;
        self.endpoint.mark_busy();
        self.endpoint.heartbeat_start_turn();
        if self.deps.lineage.is_none() {
            self.deps.tree.reset_autonomous_hops();
        }
        lock(&self.warning_watchdog).reset(cancel.clone());
        let (notice_tx, notice_rx) = mpsc::unbounded_channel();
        self.approvals.set_notifier(Some(notice_tx));
        let context = TurnContext {
            session_id: self.session_id,
            workspace: self.workspace.clone(),
            turn_id,
            log: self.log.clone(),
            log_events: crate::turn_loop::EventCache::new(),
            sink: Arc::clone(&self.sink) as Arc<dyn EventSink>,
            events: Arc::clone(&events),
            session: Arc::clone(&self.session),
            redactor: Arc::clone(&self.deps.redactor),
            code_runtime: Arc::clone(&self.runtime),
            llm: Arc::clone(&self.llm),
            resolver: Arc::clone(&self.resolver),
            reminders: Arc::clone(&self.reminders),
            memory_reminders: Arc::clone(&self.memory_reminders),
            permission_notices: Arc::clone(&self.permission_notices),
            diagnosed_provider_drops: Arc::clone(&self.diagnosed_provider_drops),
            warning_watchdog: Arc::clone(&self.warning_watchdog),
            _writer_lock: self.lock.as_ref().map(Arc::clone).ok_or_else(|| {
                AgentError::InvalidState("session actor writer lock is unavailable".to_owned())
            })?,
            cancel: cancel.clone(),
            subagent_context: self.subagent_context.clone(),
            endpoint: Arc::clone(&self.endpoint),
        };
        let (done_tx, done_rx) = oneshot::channel();
        let task = runtime_handle.spawn(async move {
            let result = crate::turn_loop::run_turn(context).await;
            let _ignored = done_tx.send(result);
        });
        self.active = Some(ActiveTurn {
            kind: ActiveKind::Turn,
            task,
            done_rx,
            approval_rx: notice_rx,
            events,
            last_notified: None,
            cancel,
        });
        self.drive_into(&mut prelude).await?;
        Ok(prelude)
    }

    async fn handle_command(
        &mut self,
        command: SessionCommand,
        bound_cancel: Option<CancelToken>,
    ) -> Result<Vec<UiEvent>, AgentError> {
        match command {
            SessionCommand::SendMessage { text, images } => {
                self.start_turn(text, images, Vec::new(), bound_cancel, None)
                    .await
            }
            SessionCommand::SendMessageWithSources {
                text,
                images,
                reattachments,
            } => {
                self.start_turn(text, images, reattachments, bound_cancel, None)
                    .await
            }
            SessionCommand::DeliverInbound => {
                self.ensure_open()?;
                if self
                    .active
                    .as_ref()
                    .is_some_and(|active| !active.task.is_finished())
                {
                    // A turn is still in flight; leave queued notices for its next step.
                    return Ok(Vec::new());
                }
                if bound_cancel.as_ref().is_some_and(CancelToken::is_cancelled)
                    || !self.endpoint.has_pending()
                {
                    return Ok(Vec::new());
                }
                let pending = self.endpoint.take_pending();
                if pending.is_empty() {
                    return Ok(Vec::new());
                }
                let mut approvals = Vec::new();
                let mut items = Vec::new();
                for item in pending {
                    match item {
                        InboundItem::Approval(notice) => approvals.push(notice),
                        other => items.push(other),
                    }
                }
                if !approvals.is_empty() {
                    let mut out = Vec::new();
                    for notice in approvals {
                        if !self.approvals.has_pending(&notice.approval_id) {
                            continue;
                        }
                        push_live(
                            &mut out,
                            self.live_sender.as_ref(),
                            UiEvent::ApprovalRequired {
                                approval_id: notice.approval_id,
                                prompt: notice.prompt,
                                child_session_id: notice.child_session_id,
                            },
                        );
                    }
                    if !out.is_empty() {
                        self.endpoint.mark_busy();
                        if !items.is_empty()
                            && let Some((used, limit)) = self.subagent_tree_budget_exceeded()
                        {
                            push_live(
                                &mut out,
                                self.live_sender.as_ref(),
                                UiEvent::Warning(format!(
                                    "subagent tree token budget exhausted (used {used} of {limit} tokens; limits.subagent_tree_max_tokens); autonomous inbound wake rejected"
                                )),
                            );
                        } else {
                            self.endpoint.requeue_silent(items);
                        }
                        push_live(
                            &mut out,
                            self.live_sender.as_ref(),
                            UiEvent::StatusChanged(SessionStatus::AwaitingApproval),
                        );
                        return Ok(out);
                    }
                }
                if items.is_empty() {
                    return Ok(Vec::new());
                }
                if let Some((used, limit)) = self.subagent_tree_budget_exceeded() {
                    self.endpoint.mark_idle();
                    let mut out = Vec::new();
                    push_live(
                        &mut out,
                        self.live_sender.as_ref(),
                        UiEvent::Warning(format!(
                            "subagent tree token budget exhausted (used {used} of {limit} tokens; limits.subagent_tree_max_tokens); autonomous inbound wake rejected"
                        )),
                    );
                    push_live(
                        &mut out,
                        self.live_sender.as_ref(),
                        UiEvent::StatusChanged(self.idle_status()),
                    );
                    return Ok(out);
                }
                let pending = items;
                match self
                    .start_turn(
                        String::new(),
                        Vec::new(),
                        Vec::new(),
                        bound_cancel,
                        Some(pending.clone()),
                    )
                    .await
                {
                    Ok(events) => {
                        let started = events.iter().any(|event| {
                            matches!(event, UiEvent::StatusChanged(SessionStatus::RunningTurn))
                        });
                        if !started {
                            self.endpoint.requeue(pending);
                        }
                        Ok(events)
                    }
                    Err(error) => {
                        self.endpoint.requeue(pending);
                        Err(error)
                    }
                }
            }
            SessionCommand::DecideApproval {
                approval_id,
                decision,
            } => {
                self.ensure_open()?;
                let Some(was_forwarded) = self.approvals.decide(&approval_id, decision) else {
                    return Err(AgentError::InvalidState(
                        "no pending approval matches this id".to_owned(),
                    ));
                };
                let mut out = Vec::new();
                if let Some(active) = self.active.as_ref() {
                    let _was_forwarded = was_forwarded;
                    push_ui(
                        &active.events,
                        UiEvent::ApprovalDecided {
                            approval_id,
                            decision,
                        },
                    );
                    push_ui(
                        &active.events,
                        UiEvent::StatusChanged(SessionStatus::RunningTurn),
                    );
                    self.drive_into(&mut out).await?;
                    return Ok(out);
                }
                let _ = was_forwarded;
                push_live(
                    &mut out,
                    self.live_sender.as_ref(),
                    UiEvent::ApprovalDecided {
                        approval_id,
                        decision,
                    },
                );
                push_live(
                    &mut out,
                    self.live_sender.as_ref(),
                    UiEvent::StatusChanged(self.idle_status()),
                );
                self.endpoint.mark_idle();
                Ok(out)
            }
            SessionCommand::Stop => {
                self.ensure_open()?;
                if let Some(active) = self.active.as_ref() {
                    active.cancel.cancel();
                }
                let mut out = Vec::new();
                let had_children = if self.deps.lineage.is_none() {
                    self.deps.tree.cancel_all_children()
                } else {
                    false
                };
                if self.active.is_none() {
                    let cancelled_approvals = self.approvals.cancel_pending();
                    if had_children || !cancelled_approvals.is_empty() {
                        self.endpoint.mark_idle();
                        for approval_id in cancelled_approvals {
                            push_live(
                                &mut out,
                                self.live_sender.as_ref(),
                                UiEvent::ApprovalDecided {
                                    approval_id,
                                    decision: ApprovalDecision::Deny,
                                },
                            );
                        }
                        push_live(
                            &mut out,
                            self.live_sender.as_ref(),
                            UiEvent::StatusChanged(SessionStatus::Idle),
                        );
                    }
                    return Ok(out);
                }
                self.cancel_active(&mut out).await?;
                Ok(out)
            }
            SessionCommand::FullCompaction => {
                self.ensure_open()?;
                let mut out = Vec::new();
                if self.active.is_some() {
                    let ready = self.active.as_mut().map(|active| active.done_rx.try_recv());
                    match ready {
                        Some(Ok(result)) => {
                            let kind = self.active.as_ref().map(|active| active.kind);
                            self.finish_active(&mut out);
                            self.take_reset_error()?;
                            result?;
                            if kind == Some(ActiveKind::FullCompaction) {
                                return Ok(out);
                            }
                        }
                        Some(Err(oneshot::error::TryRecvError::Empty)) => {
                            let kind = self.active.as_ref().map(|active| active.kind);
                            if kind == Some(ActiveKind::FullCompaction) {
                                self.drive_into(&mut out).await?;
                                return Ok(out);
                            }
                            return Err(AgentError::InvalidState(
                                "full compaction is unavailable while a turn is active".to_owned(),
                            ));
                        }
                        Some(Err(oneshot::error::TryRecvError::Closed)) => {
                            self.finish_active(&mut out);
                            return Err(AgentError::InvalidState(
                                "the previous turn task ended without reporting".to_owned(),
                            ));
                        }
                        None => {}
                    }
                }
                self.drain_pending_settings(&mut out)?;
                let cancel = bound_cancel.unwrap_or_default();
                *lock(&self.cancel) = cancel.clone();
                if cancel.is_cancelled() {
                    push_live(
                        &mut out,
                        self.live_sender.as_ref(),
                        UiEvent::CompactionProgress {
                            status: CompactionStatus::Cancelled,
                        },
                    );
                    push_live(
                        &mut out,
                        self.live_sender.as_ref(),
                        UiEvent::StatusChanged(SessionStatus::Idle),
                    );
                    return Ok(out);
                }
                let (active, started) = self.start_full_compaction(cancel)?;
                self.active = Some(active);
                out.extend(started);
                self.drive_into(&mut out).await?;
                Ok(out)
            }
            SessionCommand::RenameSession { title } => {
                self.ensure_open()?;
                let event =
                    redact_event(&self.deps.redactor, &SessionEvent::SessionRenamed { title });
                let redacted_title = match &event {
                    SessionEvent::SessionRenamed { title } => title.clone(),
                    _ => String::new(),
                };
                let envelopes = self
                    .sink
                    .append_batch_envelopes(std::slice::from_ref(&event))?;
                let dir = SessionDir::new(
                    self.log
                        .path()
                        .parent()
                        .unwrap_or_else(|| std::path::Path::new(".")),
                );
                dir.write_title(&redacted_title)?;
                Ok(envelopes.into_iter().map(UiEvent::EventAppended).collect())
            }
            SessionCommand::UpdateSettings(config) => self.apply_settings(&config),
            SessionCommand::Close => self.close_command().await,
        }
    }

    async fn drive_into(&mut self, out: &mut Vec<UiEvent>) -> Result<(), AgentError> {
        let outcome = if let Some(mut active) = self.active.take() {
            let result = self.drive_active(&mut active, out).await;
            self.active = Some(active);
            result
        } else {
            Ok(DriveStatus::Finished)
        };
        match outcome {
            Ok(DriveStatus::AwaitingApproval) => {
                if let Some(active) = self.active.as_ref() {
                    push_live(
                        out,
                        self.live_sender.as_ref(),
                        UiEvent::StatusChanged(SessionStatus::AwaitingApproval),
                    );
                    drain_live(&active.events, out, self.live_sender.as_ref());
                }
                self.take_reset_error()?;
                Ok(())
            }
            Ok(DriveStatus::Finished) => {
                self.finish_active(out);
                self.take_reset_error()?;
                Ok(())
            }
            Err(error) => {
                self.finish_active(out);
                let _ignored = self.take_reset_error();
                Err(error)
            }
        }
    }

    async fn cancel_active(&mut self, out: &mut Vec<UiEvent>) -> Result<(), AgentError> {
        if let Some(active) = self.active.as_ref() {
            active.cancel.cancel();
        }
        loop {
            if self.active.is_none() {
                return Ok(());
            }
            let outcome = if let Some(mut active) = self.active.take() {
                let result = self.drive_active(&mut active, out).await;
                self.active = Some(active);
                result
            } else {
                Ok(DriveStatus::Finished)
            };
            match outcome {
                Ok(DriveStatus::AwaitingApproval) => {
                    let _ = self.approvals.cancel_pending();
                }
                Ok(DriveStatus::Finished) => {
                    self.finish_active(out);
                    self.take_reset_error()?;
                    return Ok(());
                }
                Err(error) => {
                    self.finish_active(out);
                    let _ignored = self.take_reset_error();
                    return Err(error);
                }
            }
        }
    }

    fn start_full_compaction(
        &self,
        cancel: CancelToken,
    ) -> Result<(ActiveTurn, Vec<UiEvent>), AgentError> {
        let (prompt, settings, blobs) = {
            let session = lock(&self.session);
            (
                Arc::clone(&session.prompt),
                session.settings.clone(),
                Arc::clone(&session.blobs),
            )
        };
        let origin = lock(&prompt).origin().clone();
        let Some(provider) = settings.providers.get(&settings.agent.provider) else {
            return Err(AgentError::Config(ConfigError::validation(
                format!("providers.{}", settings.agent.provider.as_ref()),
                format!(
                    "provider `{}` is not configured",
                    settings.agent.provider.as_ref()
                ),
            )));
        };
        let Some(model_id) = settings.agent.model.as_ref() else {
            return Err(AgentError::Config(ConfigError::validation(
                "agent.model",
                "no model is selected; choose a model in Settings",
            )));
        };
        let capabilities = self
            .resolver
            .capabilities(&settings.agent.provider, model_id);
        let output_limit = capabilities.effective_output_limit(settings.agent.output_limit_tokens);
        let policy = settings.compaction.policy()?;
        let protocol = provider.request_protocol();
        let prompt_cache_key =
            crate::turn_loop::provider_prompt_cache_key(provider, self.session_id);
        let session_id = Some(self.session_id);
        lock(&self.warning_watchdog).reset(cancel.clone());
        *lock(&self.cancel) = cancel.clone();
        let runtime_handle = tokio::runtime::Handle::try_current().map_err(|error| {
            AgentError::InvalidState(format!(
                "the session actor requires an active Tokio runtime: {error}"
            ))
        })?;
        let events = Arc::new(Mutex::new(Vec::new()));
        self.sink.set_ui(Some(Arc::clone(&events)));
        push_ui(&events, UiEvent::StatusChanged(SessionStatus::Compacting));
        let log_events = expand_context_checkpoints(&self.log.read_active_prefix()?.events);
        let projected = ProjectionEngine::derive_model_history(&log_events, &origin, None);
        let active_turn = projected.open_turn;
        let drops = projected.provider_item_drops.clone();
        let sink_ref: Arc<ActorSink> = Arc::clone(&self.sink);
        let sink: Arc<dyn EventSink> = sink_ref;
        let llm = Arc::clone(&self.llm);
        let log = self.log.clone();
        let reminders = Arc::clone(&self.reminders);
        let permission_notices = Arc::clone(&self.permission_notices);
        let diagnosed = Arc::clone(&self.diagnosed_provider_drops);
        let warning_watchdog = Arc::clone(&self.warning_watchdog);
        let max_output_tokens = capabilities.max_output_tokens.value;
        let blobs_ref: Arc<BlobStore> = Arc::clone(&blobs);
        let redactor = Arc::clone(&self.deps.redactor);
        let writer_lock = self.lock.as_ref().map(Arc::clone).ok_or_else(|| {
            AgentError::InvalidState(
                "cannot start full compaction without the session writer lock".to_owned(),
            )
        })?;
        let active_cancel = cancel.clone();
        let (done_tx, done_rx) = oneshot::channel();
        let task_events = Arc::clone(&events);
        let task = runtime_handle.spawn(async move {
            let _writer_lock = writer_lock;
            let emitter = UiEmitter::new(
                Arc::clone(&sink),
                Arc::clone(&task_events),
                Arc::clone(&redactor),
            );
            let result: Result<(), AgentError> = async {
                consume_provider_item_drops(&emitter, &diagnosed, &warning_watchdog, &drops)?;
                let blobs: Arc<dyn BlobReader> = blobs_ref;
                let driver = CompleteCompactionDriver::new(CompleteCompactionConfig {
                    log,
                    origin,
                    protocol,
                    llm,
                    blobs,
                    policy,
                    output_limit,
                    max_output_tokens,
                    sink,
                    prompt,
                    cancel,
                    prompt_cache_key,
                    session_id,
                });
                match driver
                    .run(CompactionTrigger::ManualComplete, active_turn)
                    .await
                {
                    Ok(_plan) => {
                        if lock(&warning_watchdog).is_tripped() {
                            push_ui(
                                &task_events,
                                UiEvent::CompactionProgress {
                                    status: CompactionStatus::Cancelled,
                                },
                            );
                        } else {
                            lock(&reminders).reset();
                            lock(&permission_notices).reset();
                            push_ui(
                                &task_events,
                                UiEvent::CompactionProgress {
                                    status: CompactionStatus::Ok,
                                },
                            );
                        }
                        Ok(())
                    }
                    Err(AgentError::Tool(ToolError::Cancelled)) => {
                        push_ui(
                            &task_events,
                            UiEvent::CompactionProgress {
                                status: CompactionStatus::Cancelled,
                            },
                        );
                        Ok(())
                    }
                    Err(error) => Err(error),
                }
            }
            .await;
            let _ignored = done_tx.send(result);
        });
        let (_approval_tx, approval_rx) = mpsc::unbounded_channel();
        let active = ActiveTurn {
            kind: ActiveKind::FullCompaction,
            task,
            done_rx,
            approval_rx,
            events: Arc::clone(&events),
            last_notified: None,
            cancel: active_cancel,
        };
        let mut started = Vec::new();
        drain_live(&events, &mut started, self.live_sender.as_ref());
        Ok((active, started))
    }

    fn take_reset_error(&self) -> Result<(), AgentError> {
        match self.reset_sink.take_error() {
            Some(error) => Err(AgentError::Tool(error)),
            None => Ok(()),
        }
    }

    fn drain_pending_settings(&self, out: &mut Vec<UiEvent>) -> Result<(), AgentError> {
        let Some(receiver) = self.settings_rx.as_ref() else {
            return Ok(());
        };
        let mut latest = None;
        {
            let mut receiver = lock(receiver);
            while let Ok(config) = receiver.try_recv() {
                latest = Some(config);
            }
        }
        let Some(config) = latest else {
            return Ok(());
        };
        for warning in self.apply_settings(&config)? {
            push_live(out, self.live_sender.as_ref(), warning);
        }
        Ok(())
    }

    fn apply_settings(&self, new_config: &ConfigV1) -> Result<Vec<UiEvent>, AgentError> {
        self.ensure_open()?;
        new_config.validate()?;
        let existing_prompt = {
            let session = lock(&self.session);
            Arc::clone(&session.prompt)
        };
        let new_runtime = self.deps.build(new_config, Some(&existing_prompt))?;
        let last_usage_seq = self.log.read_active_prefix().ok().and_then(|prefix| {
            prefix.events.iter().rev().find_map(|envelope| {
                if matches!(envelope.event, SessionEvent::Usage { .. }) {
                    Some(envelope.seq)
                } else {
                    None
                }
            })
        });
        lock(&self.memory_reminders).settings_changed(last_usage_seq);
        let prompt = Arc::clone(&new_runtime.prompt);
        let new_runtime_redactor = Arc::clone(&new_runtime.redactor);
        let mut diagnostics = new_runtime.warnings.clone();
        diagnostics.extend(lock(&prompt).take_pending_warnings());
        diagnostics.push(DiagnosticWarning::RuntimeNotice {
            message: "Settings updated; changes apply to the next request.".to_owned(),
        });
        *lock(&self.session) = new_runtime;
        if self.subagent_context.is_none() {
            self.deps
                .tree
                .set_tree_max_tokens(new_config.limits.subagent_tree_max_tokens);
        }
        let events: Vec<SessionEvent> = diagnostics
            .iter()
            .cloned()
            .map(|warning| SessionEvent::Diagnostic(SessionDiagnostic::Warning(warning)))
            .collect();
        let was_tripped = lock(&self.warning_watchdog).is_tripped();
        self.sink.append_batch(&events)?;
        {
            let watchdog = lock(&self.warning_watchdog);
            if watchdog.is_tripped() {
                if was_tripped {
                    return Ok(Vec::new());
                }
                let summary = watchdog.summary_message().map(str::to_owned);
                drop(watchdog);
                return Ok(summary
                    .map(|message| {
                        vec![redact_ui_event(
                            &new_runtime_redactor,
                            UiEvent::Warning(message),
                        )]
                    })
                    .unwrap_or_default());
            }
        }
        Ok(diagnostics
            .iter()
            .map(|warning| {
                redact_ui_event(
                    &new_runtime_redactor,
                    UiEvent::Warning(diagnostic_warning_text(warning)),
                )
            })
            .collect())
    }

    async fn drive_active(
        &self,
        active: &mut ActiveTurn,
        out: &mut Vec<UiEvent>,
    ) -> Result<DriveStatus, AgentError> {
        let ActiveTurn {
            done_rx,
            approval_rx,
            events,
            last_notified,
            ..
        } = active;
        loop {
            tokio::select! {
                biased;
                result = &mut *done_rx => {
                    drain_live(events, out, self.live_sender.as_ref());
                    let outcome = result.map_err(|error| {
                        AgentError::InvalidState(format!(
                            "the turn task ended without reporting a result: {error}"
                        ))
                    })?;
                    outcome?;
                    return Ok(DriveStatus::Finished);
                }
                Some(notice) = approval_rx.recv() => {
                    drain_live(events, out, self.live_sender.as_ref());
                    if last_notified.as_ref() != Some(&notice.approval_id) {
                        *last_notified = Some(notice.approval_id);
                        push_live(
                            out,
                            self.live_sender.as_ref(),
                            UiEvent::ApprovalRequired {
                                approval_id: notice.approval_id,
                                prompt: notice.prompt,
                                child_session_id: notice.child_session_id,
                            },
                        );
                        return Ok(DriveStatus::AwaitingApproval);
                    }
                }
                () = tokio::time::sleep(std::time::Duration::from_millis(16)) => {
                    if let Some(config) = self.settings_rx.as_ref().and_then(|receiver| lock(receiver).try_recv().ok()) {
                        let warnings = self.apply_settings(&config)?;
                        for warning in warnings {
                            push_live(out, self.live_sender.as_ref(), warning);
                        }
                    }
                    drain_live(events, out, self.live_sender.as_ref());
                }
            }
        }
    }

    fn finish_active(&mut self, out: &mut Vec<UiEvent>) {
        if let Some(active) = self.active.take() {
            active.task.abort();
            drain_live(&active.events, out, self.live_sender.as_ref());
            let mut approval_rx = active.approval_rx;
            while let Ok(notice) = approval_rx.try_recv() {
                self.endpoint.enqueue(InboundItem::Approval(notice));
            }
        }
        lock(&self.warning_watchdog).reset(CancelToken::new());
        self.approvals.set_notifier(None);
        self.sink.set_ui(None);
        self.reset_sink.set_ui(None);
        lock(&self.session).pipeline.clear_step_context();
        self.endpoint.heartbeat_finish_turn();
        self.endpoint.mark_idle();
        let status = self.idle_status();
        push_live(
            out,
            self.live_sender.as_ref(),
            UiEvent::StatusChanged(status),
        );
    }

    fn idle_status(&self) -> SessionStatus {
        if self.deps.lineage.is_none() {
            let running = self.deps.tree.running_child_count();
            if running > 0 {
                SessionStatus::WaitingForChildren { running }
            } else {
                SessionStatus::Idle
            }
        } else {
            SessionStatus::Idle
        }
    }

    fn release(&mut self) {
        if self.deps.lineage.is_none() {
            let _ = self.deps.tree.cancel_all_children();
        }
        self.approvals.set_notifier(None);
        self.sink.set_ui(None);
        self.reset_sink.set_ui(None);
        lock(&self.session).pipeline.end_session();
        self.lock = None;
    }

    async fn close_command(&mut self) -> Result<Vec<UiEvent>, AgentError> {
        if self.closed {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let settle = self.cancel_active(&mut out).await;
        self.release();
        self.closed = true;
        out.push(UiEvent::StatusChanged(SessionStatus::Closed));
        settle?;
        Ok(out)
    }
}

impl Drop for SessionActor {
    fn drop(&mut self) {
        self.closed = true;
        lock(&self.cancel).cancel();
        if let Some(active) = self.active.take() {
            active.cancel.cancel();
            let _ = self.approvals.cancel_pending();
            active.task.abort();
        }
        self.approvals.set_notifier(None);
        self.sink.set_ui(None);
        self.reset_sink.set_ui(None);
        lock(&self.session).pipeline.end_session();
        self.lock = None;
    }
}

impl SessionCommandHandler for SessionActor {
    fn handle<'a>(
        &'a mut self,
        command: SessionCommand,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<UiEvent>, AgentError>> + Send + 'a>> {
        Box::pin(async move { self.handle_command(command, None).await })
    }

    fn take_wake_receiver(&mut self) -> Option<mpsc::UnboundedReceiver<()>> {
        self.wake_rx.take()
    }

    fn close<'a>(
        &'a mut self,
    ) -> Pin<Box<dyn Future<Output = Result<(), AgentError>> + Send + 'a>> {
        Box::pin(async move { self.close_command().await.map(|_events| ()) })
    }

    fn handle_with_events<'a>(
        &'a mut self,
        command: SessionCommand,
        events: mpsc::UnboundedSender<UiEvent>,
        settings: Option<Arc<Mutex<mpsc::UnboundedReceiver<ConfigV1>>>>,
    ) -> Pin<Box<dyn Future<Output = Result<(), AgentError>> + Send + 'a>> {
        self.handle_with_cancel(command, None, events, settings)
    }

    fn handle_with_cancel<'a>(
        &'a mut self,
        command: SessionCommand,
        cancel: Option<CancelToken>,
        events: mpsc::UnboundedSender<UiEvent>,
        settings: Option<Arc<Mutex<mpsc::UnboundedReceiver<ConfigV1>>>>,
    ) -> Pin<Box<dyn Future<Output = Result<(), AgentError>> + Send + 'a>> {
        Box::pin(async move {
            let stream = matches!(
                command,
                SessionCommand::SendMessage { .. }
                    | SessionCommand::SendMessageWithSources { .. }
                    | SessionCommand::DeliverInbound
                    | SessionCommand::Stop
                    | SessionCommand::DecideApproval { .. }
                    | SessionCommand::FullCompaction
                    | SessionCommand::Close
            );
            let is_close = matches!(command, SessionCommand::Close);
            self.live_sender = Some(events.clone());
            self.settings_rx = settings;
            let result = self.handle_command(command, cancel).await;
            self.live_sender = None;
            self.settings_rx = None;
            if !stream && let Ok(new_events) = &result {
                for event in new_events {
                    if events.send(event.clone()).is_err() {
                        return Err(AgentError::InvalidState(
                            "the UI event receiver is closed".to_owned(),
                        ));
                    }
                }
            }
            if is_close
                && result.is_ok()
                && events
                    .send(UiEvent::StatusChanged(SessionStatus::Closed))
                    .is_err()
            {
                return Err(AgentError::InvalidState(
                    "the UI event receiver is closed".to_owned(),
                ));
            }
            result.map(|_| ())
        })
    }
}

fn drain_live(
    buffer: &Arc<Mutex<Vec<UiEvent>>>,
    out: &mut Vec<UiEvent>,
    sender: Option<&mpsc::UnboundedSender<UiEvent>>,
) {
    let drained = std::mem::take(&mut *lock(buffer));
    for event in &drained {
        if let Some(sender) = sender {
            let _ignored = sender.send(event.clone());
        }
    }
    out.extend(drained);
}

fn push_live(
    out: &mut Vec<UiEvent>,
    sender: Option<&mpsc::UnboundedSender<UiEvent>>,
    event: UiEvent,
) {
    if let Some(sender) = sender {
        let _ignored = sender.send(event.clone());
    }
    out.push(event);
}

#[derive(Debug, Clone)]
pub(crate) struct RecordedApprovalRequest {
    approval_id: ApprovalId,
}

struct PendingApproval {
    decision: oneshot::Sender<ApprovalOutcome>,
    forwarded: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct ApprovalNotice {
    pub(crate) approval_id: ApprovalId,
    pub(crate) prompt: ApprovalPrompt,
    pub(crate) child_session_id: Option<SessionId>,
}

pub(crate) struct ActorApprovals {
    pending: Mutex<BTreeMap<ApprovalId, PendingApproval>>,
    pending_requests: Arc<Mutex<VecDeque<RecordedApprovalRequest>>>,
    notifier: Mutex<Option<mpsc::UnboundedSender<ApprovalNotice>>>,
    idle_wake: Mutex<Option<SharedEndpoint>>,
    forwarded: Option<ForwardedApprovals>,
}

impl ActorApprovals {
    pub(crate) fn new(
        pending_requests: Arc<Mutex<VecDeque<RecordedApprovalRequest>>>,
        forwarded: Option<ForwardedApprovals>,
    ) -> Self {
        Self {
            pending: Mutex::new(BTreeMap::new()),
            pending_requests,
            notifier: Mutex::new(None),
            idle_wake: Mutex::new(None),
            forwarded,
        }
    }

    fn set_idle_wake(&self, endpoint: SharedEndpoint) {
        *lock(&self.idle_wake) = Some(endpoint);
    }

    fn has_pending(&self, approval_id: &ApprovalId) -> bool {
        lock(&self.pending).contains_key(approval_id)
    }

    fn root_target(self: &Arc<Self>) -> Arc<Self> {
        match &self.forwarded {
            Some(forwarded) => Arc::clone(&forwarded.parent),
            None => Arc::clone(self),
        }
    }

    fn set_notifier(&self, notifier: Option<mpsc::UnboundedSender<ApprovalNotice>>) {
        *lock(&self.notifier) = notifier;
    }

    fn decide(&self, approval_id: &ApprovalId, decision: ApprovalDecision) -> Option<bool> {
        let mut pending = lock(&self.pending);
        if let Some(entry) = pending.remove(approval_id) {
            let forwarded = entry.forwarded;
            let _ignored = entry.decision.send(ApprovalOutcome::Decided(decision));
            return Some(forwarded);
        }
        None
    }

    fn cancel_pending(&self) -> Vec<ApprovalId> {
        let entries = std::mem::take(&mut *lock(&self.pending));
        let mut ids = Vec::with_capacity(entries.len());
        for (approval_id, entry) in entries {
            ids.push(approval_id);
            let _ignored = entry.decision.send(ApprovalOutcome::Cancelled);
        }
        ids
    }

    pub(crate) async fn await_on_channel(
        &self,
        approval_id: ApprovalId,
        prompt: ApprovalPrompt,
        child_session_id: Option<SessionId>,
        cancel: CancelToken,
    ) -> ApprovalOutcome {
        let is_forwarded = child_session_id.is_some();
        let (decision_tx, decision_rx) = oneshot::channel();
        lock(&self.pending).insert(
            approval_id,
            PendingApproval {
                decision: decision_tx,
                forwarded: is_forwarded,
            },
        );
        let _clear = ClearPendingOnDrop {
            approvals: self,
            approval_id,
        };
        let notice = ApprovalNotice {
            approval_id,
            prompt,
            child_session_id,
        };
        if let Some(notifier) = lock(&self.notifier).clone() {
            if notifier.send(notice).is_err() {
                return ApprovalOutcome::Cancelled;
            }
        } else {
            let Some(endpoint) = lock(&self.idle_wake).clone() else {
                return ApprovalOutcome::Cancelled;
            };
            endpoint.enqueue(crate::swarm::InboundItem::Approval(notice));
        }
        let cancelled = cancel.cancelled();
        tokio::pin!(cancelled);
        tokio::select! {
            biased;
            () = &mut cancelled => ApprovalOutcome::Cancelled,
            outcome = decision_rx => outcome.unwrap_or(ApprovalOutcome::Cancelled),
        }
    }
}

struct ClearPendingOnDrop<'a> {
    approvals: &'a ActorApprovals,
    approval_id: ApprovalId,
}

impl Drop for ClearPendingOnDrop<'_> {
    fn drop(&mut self) {
        lock(&self.approvals.pending).remove(&self.approval_id);
    }
}

impl ApprovalChannel for ActorApprovals {
    fn request<'a>(
        &'a self,
        mut prompt: ApprovalPrompt,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = ApprovalOutcome> + Send + 'a>> {
        Box::pin(async move {
            let Some(recorded) = lock(&self.pending_requests).pop_front() else {
                return ApprovalOutcome::Cancelled;
            };
            if let Some(forwarded) = &self.forwarded {
                let tagged_reason =
                    format!("[subagent:{}] {}", forwarded.child_name, prompt.reason);
                prompt.reason = tagged_reason;
                return forwarded
                    .parent
                    .await_on_channel(
                        recorded.approval_id,
                        prompt,
                        Some(forwarded.child_session_id),
                        cancel,
                    )
                    .await;
            }
            self.await_on_channel(recorded.approval_id, prompt, None, cancel)
                .await
        })
    }
}

struct ActorSink {
    inner: Arc<dyn EventSink>,
    pending_requests: Arc<Mutex<VecDeque<RecordedApprovalRequest>>>,
    ui: Mutex<Option<Arc<Mutex<Vec<UiEvent>>>>>,
    redactor: SharedRedactor,
    watchdog: Arc<Mutex<WarningWatchdog>>,
}

impl ActorSink {
    fn new(
        inner: Arc<dyn EventSink>,
        pending_requests: Arc<Mutex<VecDeque<RecordedApprovalRequest>>>,
        redactor: SharedRedactor,
        watchdog: Arc<Mutex<WarningWatchdog>>,
    ) -> Self {
        Self {
            inner,
            pending_requests,
            ui: Mutex::new(None),
            redactor,
            watchdog,
        }
    }

    fn set_ui(&self, buffer: Option<Arc<Mutex<Vec<UiEvent>>>>) {
        *lock(&self.ui) = buffer;
    }
}

impl EventSink for ActorSink {
    fn append_batch(&self, events: &[SessionEvent]) -> Result<Vec<Seq>, ToolError> {
        Ok(self
            .append_batch_envelopes(events)?
            .into_iter()
            .map(|envelope| envelope.seq)
            .collect())
    }

    fn append_batch_envelopes(
        &self,
        events: &[SessionEvent],
    ) -> Result<Vec<EventEnvelope>, ToolError> {
        let events = redact_events(&self.redactor, events);
        let events = lock(&self.watchdog).filter_batch(events);
        if events.is_empty() {
            return Ok(Vec::new());
        }
        let envelopes = self.inner.append_batch_envelopes(&events)?;
        {
            let mut pending = lock(&self.pending_requests);
            for envelope in &envelopes {
                match &envelope.event {
                    SessionEvent::ApprovalRequested { approval_id, .. } => {
                        pending.push_back(RecordedApprovalRequest {
                            approval_id: *approval_id,
                        });
                    }
                    SessionEvent::ApprovalDecided { approval_id, .. } => {
                        pending.retain(|entry| entry.approval_id != *approval_id);
                    }
                    _ => {}
                }
            }
        }
        let buffer = lock(&self.ui).clone();
        if let Some(buffer) = buffer {
            let mut guard = lock(&buffer);
            for envelope in &envelopes {
                guard.push(UiEvent::EventAppended(envelope.clone()));
            }
        }
        Ok(envelopes)
    }
}

/// Lazy JSONL event sink that serializes and validates every append.
pub struct SessionEventSink {
    log: JsonlLog,
    writer: Mutex<Option<JsonlWriter>>,
}

impl SessionEventSink {
    /// Creates a lazy sink; no file is opened or mutated until the first append.
    #[must_use]
    pub fn new(log: JsonlLog) -> Self {
        Self {
            log,
            writer: Mutex::new(None),
        }
    }

    /// Returns the underlying log handle.
    #[must_use]
    pub fn log(&self) -> &JsonlLog {
        &self.log
    }
}

impl EventSink for SessionEventSink {
    fn append_batch(&self, events: &[SessionEvent]) -> Result<Vec<Seq>, ToolError> {
        Ok(self
            .append_batch_envelopes(events)?
            .into_iter()
            .map(|envelope| envelope.seq)
            .collect())
    }

    fn append_batch_envelopes(
        &self,
        events: &[SessionEvent],
    ) -> Result<Vec<EventEnvelope>, ToolError> {
        if events.is_empty() {
            return Ok(Vec::new());
        }
        // Serialize the append across every caller sharing this sink so two concurrent appends
        // can never observe the same next sequence number.
        let mut cached = lock(&self.writer);
        let current_len = match std::fs::metadata(self.log.path()) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => {
                return Err(ToolError::Io {
                    message: error.to_string(),
                });
            }
        };
        // Reuse the cached writer only while the on-disk log still has the exact length expected
        // after this handle's last append. Any external append or repair changes the length,
        // forcing a full reopen and sequence revalidation before the next append. This sink is
        // single-writer by contract (the actor holds the session writer lock); external appends
        // must not interleave between this check and the write itself.
        let cache = match cached.as_mut() {
            Some(writer) if writer.file_len() == current_len => writer,
            _ => {
                let writer =
                    JsonlWriter::open(self.log.clone()).map_err(|error| ToolError::Io {
                        message: error.to_string(),
                    })?;
                cached.insert(writer)
            }
        };
        let next = cache.next_seq();
        let envelopes: Vec<EventEnvelope> = events
            .iter()
            .enumerate()
            .map(|(index, event)| {
                let offset = u64::try_from(index).unwrap_or(u64::MAX);
                EventEnvelope::new(
                    Seq(next.0.saturating_add(offset)),
                    Timestamp::now(),
                    event.clone(),
                )
            })
            .collect();
        let _seqs = match cache.append_batch(&envelopes) {
            Ok(seqs) => seqs,
            Err(error) => {
                *cached = None;
                return Err(ToolError::Io {
                    message: error.to_string(),
                });
            }
        };
        if events.iter().any(|event| {
            matches!(
                event,
                SessionEvent::CompactionEnd {
                    status: CompactionStatus::Ok,
                    ..
                }
            )
        }) {
            match self
                .log
                .split_after_compaction(SPLIT_EVENT_THRESHOLD, Timestamp::now())
            {
                Ok(_) => {
                    *cached = None;
                }
                Err(error) => {
                    *cached = None;
                    return Err(ToolError::Io {
                        message: error.to_string(),
                    });
                }
            }
        }
        Ok(envelopes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harutal_core::ids::{CompactionId, TurnId};

    fn header() -> SessionHeader {
        let session_id: SessionId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11".parse().unwrap();
        SessionHeader::new(
            session_id,
            Timestamp::now(),
            PathBuf::from("/workspace"),
            "0.0.0",
        )
    }

    fn turn_start() -> SessionEvent {
        let turn_id: TurnId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c12".parse().unwrap();
        SessionEvent::TurnStart { turn_id }
    }

    #[test]
    fn event_sink_reopens_cached_writer_after_external_append() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path().join("session"));
        dir.ensure_layout().unwrap();
        let log = JsonlLog::for_session(&dir);
        log.create(&header()).unwrap();

        let sink = SessionEventSink::new(log.clone());
        assert_eq!(sink.append_batch(&[turn_start()]).unwrap(), vec![Seq(0)]);

        let mut external = JsonlWriter::open(log.clone()).unwrap();
        let external_envelope = EventEnvelope::new(Seq(1), Timestamp::now(), turn_start());
        assert_eq!(
            external.append_batch(&[external_envelope]).unwrap(),
            vec![Seq(1)]
        );

        assert_eq!(sink.append_batch(&[turn_start()]).unwrap(), vec![Seq(2)]);
        assert_eq!(sink.append_batch(&[turn_start()]).unwrap(), vec![Seq(3)]);

        let prefix = log.scan().unwrap();
        let seqs: Vec<u64> = prefix.events.iter().map(|event| event.seq.0).collect();
        assert_eq!(seqs, vec![0, 1, 2, 3]);
    }

    #[test]
    fn event_sink_splits_active_segment_after_compaction_threshold() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path().join("session"));
        dir.ensure_layout().unwrap();
        let log = JsonlLog::for_session(&dir);
        log.create(&header()).unwrap();
        let sink = SessionEventSink::new(log.clone());
        let events: Vec<SessionEvent> = (0..SPLIT_EVENT_THRESHOLD).map(|_| turn_start()).collect();
        sink.append_batch(&events).unwrap();
        let compaction_id: CompactionId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c16".parse().unwrap();
        sink.append_batch(&[SessionEvent::CompactionStart {
            compaction_id,
            trigger: CompactionTrigger::ManualComplete,
        }])
        .unwrap();
        sink.append_batch(&[SessionEvent::CompactionEnd {
            compaction_id,
            status: CompactionStatus::Ok,
        }])
        .unwrap();
        let active = log.read_active_prefix().unwrap();
        assert_eq!(active.header.format, SessionHeader::SEGMENTED_FORMAT);
        assert_eq!(active.events.len(), 1);
        assert_eq!(active.events[0].seq, Seq(SPLIT_EVENT_THRESHOLD + 2));
        let full = log.read_valid_prefix().unwrap();
        assert_eq!(
            full.events.len(),
            usize::try_from(SPLIT_EVENT_THRESHOLD).unwrap() + 3
        );
    }

    #[test]
    fn explicit_slash_skill_invocation_expands_body_and_leaves_unknown_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let xdg = XdgRoots::from_paths(
            Some(root),
            Some(&root.join("config")),
            Some(&root.join("data")),
            Some(&root.join("state")),
            Some(&root.join("cache")),
        )
        .unwrap();
        let workspace = root.join("workspace");
        let skill_dir = workspace.join(".agents").join("skills").join("demo-skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo-skill\ndescription: Demo skill.\n---\n\nUse the demo workflow.\n",
        )
        .unwrap();
        harutal_skills::WorkspaceTrustLedger::new(xdg.trusted_workspaces_path())
            .set_trust(&workspace, true)
            .unwrap();
        let config = ConfigV1::default();
        let expanded = apply_explicit_skill_invocation(
            &xdg,
            &workspace,
            &config,
            "/demo-skill please run".to_owned(),
        );
        assert!(expanded.contains("<skill name=\"demo-skill\">"));
        assert!(expanded.contains("Use the demo workflow."));
        assert!(expanded.contains("please run"));
        let unknown = apply_explicit_skill_invocation(
            &xdg,
            &workspace,
            &config,
            "/unknown-skill please run".to_owned(),
        );
        assert_eq!(unknown, "/unknown-skill please run");

        // Inline mid-sentence invocation with trailing punctuation expands after the prompt.
        let inline = apply_explicit_skill_invocation(
            &xdg,
            &workspace,
            &config,
            "Please review AGENTS.md using /demo-skill.".to_owned(),
        );
        assert!(inline.starts_with("Please review AGENTS.md using /demo-skill."));
        assert!(inline.contains("<skill name=\"demo-skill\">"));
        assert!(inline.contains("Use the demo workflow."));
        assert!(!inline.starts_with("User command:"));

        // Filesystem paths and URLs must never trigger skill invocation.
        let path_msg = "check /tmp/demo-skill and https://example.com/demo-skill";
        let unchanged =
            apply_explicit_skill_invocation(&xdg, &workspace, &config, path_msg.to_owned());
        assert_eq!(unchanged, path_msg);

        // Multiple distinct inline skills expand once each in appearance order.
        let skill_b = workspace
            .join(".agents")
            .join("skills")
            .join("second-skill");
        std::fs::create_dir_all(&skill_b).unwrap();
        std::fs::write(
            skill_b.join("SKILL.md"),
            "---\nname: second-skill\ndescription: Second skill.\n---\n\nSecond body.\n",
        )
        .unwrap();
        let multi = apply_explicit_skill_invocation(
            &xdg,
            &workspace,
            &config,
            "/demo-skill and /second-skill and /demo-skill".to_owned(),
        );
        assert_eq!(multi.matches("<skill name=\"demo-skill\">").count(), 1);
        assert_eq!(multi.matches("<skill name=\"second-skill\">").count(), 1);
        assert!(
            multi.find("<skill name=\"demo-skill\">").unwrap()
                < multi.find("<skill name=\"second-skill\">").unwrap()
        );

        // Disabled skill emits a diagnostic note rather than silently expanding.
        let mut disabled_cfg = config;
        disabled_cfg.skills.disabled.push("demo-skill".to_owned());
        let disabled_msg = apply_explicit_skill_invocation(
            &xdg,
            &workspace,
            &disabled_cfg,
            "try /demo-skill".to_owned(),
        );
        assert!(
            disabled_msg.contains("[Skill `/demo-skill` was not invoked:"),
            "unexpected disabled message: {disabled_msg}"
        );
    }
}
