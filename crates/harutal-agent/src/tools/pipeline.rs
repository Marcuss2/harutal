//! Policy-checked built-in host tool pipeline.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::str::FromStr as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use harutal_config::schema::ShellPriority;
use harutal_core::compaction::ContextStats;
use harutal_core::error::{CompactionError, ToolError};
use harutal_core::events::{
    ApprovalActor, EventEnvelope, SessionEvent, ToolCallPayload, ToolOutcome, ToolResultPayload,
};
use harutal_core::ids::{ApprovalId, CallId, Seq, SessionId, Sha256Digest, StepId, TurnId};
use harutal_core::policy::{
    ApprovalDecision, ApprovalPrompt, PermissionMode, PolicyDecision, SessionGrantKey, ToolContext,
};
use harutal_core::subagent::{DEFAULT_MAX_DATA_BYTES, DataPayloadRef, INLINE_DATA_LIMIT_BYTES};
use harutal_core::tools::{
    ContextCompactArgs, ContextCompactRange, ContextRecallOutput, ContextSourceOutput, FsEditArgs,
    FsEditHunk, FsEditOutput, FsGlobArgs, FsGlobOutput, FsGrepArgs, FsGrepMatch, FsGrepOutput,
    FsListArgs, FsListEntry, FsListOutput, FsReadArgs, FsReadOutput, FsWriteArgs, FsWriteOutput,
    HostToolCall, HostToolOutput, ShellExecArgs, ShellExecOutput, ToolDescriptor,
};
use harutal_core::traits::{BindingHost, CancelToken, ToolExecutor};
use harutal_runtime::protocol::{CallArguments, decode_tool_call};
use harutal_runtime::worker::{MontyRuntime, PauseGuard};
use harutal_store::blobs::BlobStore;
use serde_json::Value;

use crate::policy::{PolicyEngine, SessionGrantStore};
use crate::redact::{redact_data_payload_ref, redact_subagent_role, redact_worktree_diff_summary};
use crate::redactor::SecretRedactor;
use crate::swarm::SharedEndpoint;
use crate::tools::agents::{self, AgentToolsHandler};
use crate::tools::ast::{self, AstExecutor};
use crate::tools::context_read::{self, ContextBudget, ContextTools};
use crate::tools::fs::FsExecutor;
use crate::tools::git::{self, GitExecutor};
use crate::tools::shell::{self, ShellExecutor};
use crate::tools::skills::{self, SkillsTools};

/// Current step context required to log nested host tool events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepContext {
    /// Turn that owns the running program.
    pub turn_id: TurnId,
    /// Step that owns the running program.
    pub step_id: StepId,
    /// Outer `run_code` call that owns the nested host calls.
    pub parent_call_id: CallId,
}

/// Host-owned sink that durably appends atomic batches of session events.
pub trait EventSink: Send + Sync {
    /// Appends one atomic batch, assigning gap-free sequence numbers and timestamps.
    ///
    /// A session actor may suppress diagnostic warning events when the warning-storm watchdog
    /// trips, so returned sequence numbers are not guaranteed to correspond one-to-one with
    /// the input slice when it contains warnings.
    ///
    /// # Errors
    ///
    /// Returns a typed error when the batch cannot be appended.
    fn append_batch(&self, events: &[SessionEvent]) -> Result<Vec<Seq>, ToolError>;

    /// Appends one atomic batch and returns the exact envelopes written (assigned `Seq` and
    /// `Timestamp`).
    ///
    /// Implementations that construct [`EventEnvelope`]s internally (such as `SessionEventSink`)
    /// should override this to return the exact written timestamps without re-sampling the clock.
    ///
    /// # Errors
    ///
    /// Returns a typed error when the batch cannot be appended.
    fn append_batch_envelopes(
        &self,
        events: &[SessionEvent],
    ) -> Result<Vec<EventEnvelope>, ToolError> {
        let seqs = self.append_batch(events)?;
        let ts = jiff::Timestamp::now();
        Ok(seqs
            .into_iter()
            .zip(events.iter().cloned())
            .map(|(seq, event)| EventEnvelope::new(seq, ts, event))
            .collect())
    }
}

/// Outcome of waiting for a human approval decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalOutcome {
    /// The user decided to allow once, allow for the session, or deny.
    Decided(ApprovalDecision),
    /// Stop cancelled the pending approval before a decision was made.
    Cancelled,
}

/// Host-rendered approval channel used when policy returns `Ask`.
pub trait ApprovalChannel: Send + Sync {
    /// Presents `prompt` and waits for the user's decision or Stop.
    fn request<'a>(
        &'a self,
        prompt: ApprovalPrompt,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = ApprovalOutcome> + Send + 'a>>;
}

/// Hook that pauses the active program clock while an approval is pending.
pub trait ProgramClockPause: Send + Sync {
    /// Pauses the session's active program clock until the returned guard is dropped.
    fn pause_program_clock(&self, session_id: SessionId) -> Option<PauseGuard>;
}

impl ProgramClockPause for MontyRuntime {
    fn pause_program_clock(&self, session_id: SessionId) -> Option<PauseGuard> {
        Self::pause_program_clock(self, session_id)
    }
}

/// Typed filesystem tool handler seam (implemented by [`FsExecutor`]).
pub trait FsToolHandler: Send + Sync {
    /// Returns the filesystem tool descriptors.
    fn descriptors(&self) -> &[ToolDescriptor];
    /// Executes one filesystem tool call after policy approval.
    ///
    /// # Errors
    ///
    /// Returns typed tool errors for validation, path, or I/O failures.
    fn execute(
        &self,
        ctx: &ToolContext,
        call: HostToolCall,
        cancel: &CancelToken,
    ) -> Result<HostToolOutput, ToolError>;
}

impl FsToolHandler for FsExecutor {
    fn descriptors(&self) -> &[ToolDescriptor] {
        Self::descriptors(self)
    }

    fn execute(
        &self,
        ctx: &ToolContext,
        call: HostToolCall,
        cancel: &CancelToken,
    ) -> Result<HostToolOutput, ToolError> {
        Self::execute(self, ctx, call, cancel)
    }
}

/// Optional `context.compact` handler injected by M4.
pub trait CompactionHandler: Send + Sync {
    /// Applies one validated `context.compact` request and returns updated statistics.
    ///
    /// # Errors
    ///
    /// Returns typed compaction or validation errors.
    fn compact(
        &self,
        ctx: &ToolContext,
        args: ContextCompactArgs,
    ) -> Result<ContextStats, ToolError>;
}

/// Construction inputs for [`ToolPipeline`].
pub struct ToolPipelineConfig {
    /// Session that owns this pipeline.
    pub session_id: SessionId,
    /// Deny-first policy engine with canonical workspace containment.
    pub policy: PolicyEngine,
    /// Shared single-pass secret redactor.
    pub redactor: SecretRedactor,
    /// Directory holding per-session directories (`sessions_root/<session-id>`).
    pub sessions_root: PathBuf,
    /// Context budget exposed by `context.stats`.
    pub budget: ContextBudget,
    /// Filesystem tool handler.
    pub fs: Arc<dyn FsToolHandler>,
    /// Durable session event sink.
    pub sink: Arc<dyn EventSink>,
    /// Approval channel for `Ask` decisions.
    pub approvals: Arc<dyn ApprovalChannel>,
    /// Initial permission mode.
    pub permission_mode: PermissionMode,
    /// Scheduling priority for `shell.exec` child process groups (ADR 0048).
    pub shell_priority: ShellPriority,
}

struct SessionState {
    mode: PermissionMode,
    grants: SessionGrantStore,
}

/// Disarmable settlement backstop for one accepted nested host call.
///
/// The guard is armed synchronously when the binding host accepts a call and is disarmed only
/// after the `tool/call` + `tool/result` pair (and any pending approval decision) has been
/// appended. If the driving future is dropped at any await point, `Drop` synchronously appends
/// the missing events as `CANCELLED` so no accepted call or approval request is lost and no
/// duplicate is emitted.
struct SettlementGuard {
    sink: Arc<dyn EventSink>,
    redactor: SecretRedactor,
    call_id: CallId,
    step: StepContext,
    call: HostToolCall,
    started: Instant,
    settled: bool,
    pending_approval: Option<ApprovalId>,
}

impl SettlementGuard {
    fn new(
        sink: Arc<dyn EventSink>,
        redactor: SecretRedactor,
        call_id: CallId,
        step: StepContext,
        call: HostToolCall,
    ) -> Self {
        Self {
            sink,
            redactor,
            call_id,
            step,
            call,
            started: Instant::now(),
            settled: false,
            pending_approval: None,
        }
    }

    fn set_call(&mut self, call: HostToolCall) {
        self.call = call;
    }

    fn begin_approval(&mut self, approval_id: ApprovalId) {
        self.pending_approval = Some(approval_id);
    }

    fn settle_approval(
        &mut self,
        approval_id: ApprovalId,
        decision: ApprovalDecision,
        actor: ApprovalActor,
    ) -> Result<(), ToolError> {
        if self.pending_approval != Some(approval_id) {
            return Ok(());
        }
        let event = SessionEvent::ApprovalDecided {
            approval_id,
            decision,
            decided_by: actor,
        };
        self.sink
            .append_batch(&[event])
            .map_err(|error| sink_error(&error))?;
        self.pending_approval = None;
        Ok(())
    }

    fn settle(&mut self, result: &Result<HostToolOutput, ToolError>) -> Result<(), ToolError> {
        if self.settled {
            return Ok(());
        }
        self.append_pair(result)?;
        self.settled = true;
        Ok(())
    }

    fn append_pair(&self, result: &Result<HostToolOutput, ToolError>) -> Result<(), ToolError> {
        let call_event = SessionEvent::ToolCall {
            call_id: self.call_id.clone(),
            turn_id: self.step.turn_id,
            step_id: self.step.step_id,
            payload: ToolCallPayload::HostTool {
                parent_call_id: self.step.parent_call_id.clone(),
                call: redact_call(&self.redactor, self.call.clone()),
            },
        };
        let outcome = match result {
            Ok(output) => ToolOutcome::Ok(ToolResultPayload::HostTool(output.clone())),
            Err(error) => ToolOutcome::Err(error.clone()),
        };
        let result_event = SessionEvent::ToolResult {
            call_id: self.call_id.clone(),
            outcome,
            duration: self.started.elapsed(),
        };
        self.sink
            .append_batch(&[call_event, result_event])
            .map_err(|error| sink_error(&error))?;
        Ok(())
    }
}

impl Drop for SettlementGuard {
    fn drop(&mut self) {
        if let Some(approval_id) = self.pending_approval.take() {
            let event = SessionEvent::ApprovalDecided {
                approval_id,
                decision: ApprovalDecision::Deny,
                decided_by: ApprovalActor::Cancelled,
            };
            let _ignored = self.sink.append_batch(&[event]);
        }
        if !self.settled {
            let _ignored = self.append_pair(&Err(ToolError::Cancelled));
            self.settled = true;
        }
    }
}

/// Policy-checked host tool pipeline implementing `BindingHost` and `ToolExecutor`.
///
/// Each invocation validates the typed call against the generated SDK schema, evaluates
/// [`PolicyEngine`] on the call, pauses the program clock for approval waits, executes the typed
/// handler, applies one redaction pass, and appends the `tool/call` and `tool/result` events as one
/// atomic batch. Denied calls never reach a handler.
pub struct ToolPipeline {
    session_id: SessionId,
    policy: PolicyEngine,
    redactor: SecretRedactor,
    state: Mutex<SessionState>,
    step: Mutex<Option<StepContext>>,
    shell: ShellExecutor,
    context: ContextTools,
    fs: Arc<dyn FsToolHandler>,
    git: GitExecutor,
    ast: AstExecutor,
    sink: Arc<dyn EventSink>,
    approvals: Arc<dyn ApprovalChannel>,
    clock: Option<Arc<dyn ProgramClockPause>>,
    compactor: Option<Arc<dyn CompactionHandler>>,
    agents: Option<Arc<dyn AgentToolsHandler>>,
    skills: Option<Arc<SkillsTools>>,
    endpoint: Option<SharedEndpoint>,
    blobs: Option<Arc<BlobStore>>,
    subagents_enabled: bool,
    ast_tools_enabled: bool,
    max_data_bytes: std::num::NonZeroU64,
    pending_compaction: crate::compaction::pending::PendingCompaction,
    descriptors: Vec<ToolDescriptor>,
}

impl ToolPipeline {
    /// Creates a pipeline from `config`.
    #[must_use]
    pub fn new(config: ToolPipelineConfig) -> Self {
        let mut descriptors = config.fs.descriptors().to_vec();
        descriptors.push(shell::shell_descriptor());
        if crate::tools::workspace_has_git(config.policy.workspace_root()) {
            descriptors.extend(git::descriptors());
        }
        descriptors.extend(context_read::descriptors());
        descriptors.extend(skills::descriptors());
        let shell =
            ShellExecutor::new(config.redactor.clone()).with_priority(config.shell_priority);
        let pending_compaction = crate::compaction::pending::new_pending();
        let context =
            ContextTools::new(config.sessions_root, config.redactor.clone(), config.budget)
                .with_pending(Arc::clone(&pending_compaction));
        let git = GitExecutor::new(config.policy.clone(), config.redactor.clone())
            .with_priority(config.shell_priority);
        let ast = AstExecutor::new(config.policy.clone(), config.redactor.clone())
            .with_priority(config.shell_priority);
        Self {
            session_id: config.session_id,
            policy: config.policy,
            redactor: config.redactor,
            state: Mutex::new(SessionState {
                mode: config.permission_mode,
                grants: SessionGrantStore::new(),
            }),
            step: Mutex::new(None),
            shell,
            context,
            fs: config.fs,
            git,
            ast,
            sink: config.sink,
            approvals: config.approvals,
            clock: None,
            compactor: None,
            agents: None,
            skills: None,
            endpoint: None,
            blobs: None,
            subagents_enabled: false,
            ast_tools_enabled: false,
            max_data_bytes: DEFAULT_MAX_DATA_BYTES,
            pending_compaction,
            descriptors,
        }
    }

    /// Returns the shared per-program deferred compaction queue.
    #[must_use]
    pub fn pending_compaction(&self) -> crate::compaction::pending::PendingCompaction {
        Arc::clone(&self.pending_compaction)
    }

    /// Takes all deferred compaction events queued by the current program.
    #[must_use]
    pub fn take_pending_compaction(&self) -> Vec<harutal_core::events::EventEnvelope> {
        crate::compaction::pending::take_pending(&self.pending_compaction)
    }

    /// Discards all deferred compaction events queued by the current program.
    pub fn clear_pending_compaction(&self) {
        crate::compaction::pending::clear_pending(&self.pending_compaction);
    }

    /// Sets the program-clock pause hook used during approval waits.
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn ProgramClockPause>) -> Self {
        self.clock = Some(clock);
        self
    }

    /// Sets the M4 `context.compact` handler.
    #[must_use]
    pub fn with_compactor(mut self, compactor: Arc<dyn CompactionHandler>) -> Self {
        self.compactor = Some(compactor);
        self
    }

    /// Enables or disables RLM subagent and Swarm Board tools (`agents.*`, `swarm.*`) (ADR 0049).
    #[must_use]
    pub fn with_subagents_enabled(mut self, enabled: bool) -> Self {
        self.subagents_enabled = enabled;
        self.descriptors.retain(|descriptor| {
            !descriptor.name.as_ref().starts_with("agents.")
                && !descriptor.name.as_ref().starts_with("swarm.")
        });
        if enabled {
            self.descriptors.extend(agents::descriptors());
        }
        self
    }

    /// Enables or disables structural AST tools (`ast.search`, `ast.replace`) when `ast-grep` is
    /// available on `PATH` (ADR 0058).
    #[must_use]
    pub fn with_ast_tools_enabled(mut self, enabled: bool) -> Self {
        self.ast_tools_enabled = enabled;
        self.descriptors
            .retain(|descriptor| !descriptor.name.as_ref().starts_with("ast."));
        if enabled && ast::ast_grep_available() {
            let insert_at = self
                .descriptors
                .iter()
                .rposition(|d| {
                    d.name.as_ref() == "shell.exec" || d.name.as_ref().starts_with("git.")
                })
                .map_or(self.descriptors.len(), |idx| idx + 1);
            let ast_descs = ast::descriptors();
            self.descriptors.splice(insert_at..insert_at, ast_descs);
        }
        self
    }

    /// Sets the live heartbeat endpoint used to record the most recent host tool call.
    #[must_use]
    pub(crate) fn with_endpoint(mut self, endpoint: SharedEndpoint) -> Self {
        self.endpoint = Some(endpoint);
        self
    }

    /// Sets the RLM subagent and Swarm tool handler.
    #[must_use]
    pub fn with_agents_handler(mut self, handler: Arc<dyn AgentToolsHandler>) -> Self {
        self.agents = Some(handler);
        self
    }

    /// Sets the skills tool handler used by `skills.load` and `skills.suggest`.
    #[must_use]
    pub fn with_skills_handler(mut self, handler: Arc<SkillsTools>) -> Self {
        self.skills = Some(handler);
        self
    }

    /// Attaches the session's `BlobStore` for offloading and resolving `DataPayloadRef` blobs.
    #[must_use]
    pub fn with_blobs(mut self, blobs: Arc<BlobStore>) -> Self {
        self.blobs = Some(blobs);
        self
    }

    /// Sets the maximum serialized byte cap for structured RLM `context`/`data` payloads.
    #[must_use]
    pub fn with_max_data_bytes(mut self, max_data_bytes: std::num::NonZeroU64) -> Self {
        self.max_data_bytes = max_data_bytes;
        self
    }

    /// Sets an optional `CARGO_TARGET_DIR` exported by `shell.exec` (ADR 0049).
    #[must_use]
    pub fn with_cargo_target_dir(mut self, cargo_target_dir: Option<PathBuf>) -> Self {
        self.shell = self.shell.with_cargo_target_dir(cargo_target_dir);
        self
    }

    /// Sets an optional `RUSTC_WRAPPER` (`sccache`) exported by `shell.exec` (ADR 0049).
    #[must_use]
    pub fn with_rustc_wrapper(mut self, rustc_wrapper: Option<PathBuf>) -> Self {
        self.shell = self.shell.with_rustc_wrapper(rustc_wrapper);
        self
    }

    /// Returns the canonical tool descriptors for this pipeline.
    #[must_use]
    pub fn descriptors(&self) -> &[ToolDescriptor] {
        &self.descriptors
    }

    /// Returns the session id that owns this pipeline.
    #[must_use]
    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// Returns the current permission mode.
    #[must_use]
    pub fn permission_mode(&self) -> PermissionMode {
        self.lock_state().mode
    }

    /// Returns the scheduling priority applied to `shell.exec` child process groups (ADR 0048).
    #[must_use]
    pub fn shell_priority(&self) -> ShellPriority {
        self.shell.priority()
    }

    /// Changes the permission mode, clearing exact session grants when the mode changes.
    pub fn set_permission_mode(&self, mode: PermissionMode) {
        let mut state = self.lock_state();
        let previous = state.mode;
        state.mode = mode;
        state.grants.clear_on_mode_change(previous, mode);
    }

    /// Clears all exact session grants.
    pub fn clear_grants(&self) {
        self.lock_state().grants.clear();
    }

    /// Ends the session: clears grants and any active step context.
    pub fn end_session(&self) {
        self.clear_grants();
        self.clear_step_context();
    }

    /// Records the step context used for subsequent `BindingHost::invoke` calls.
    pub fn set_step_context(&self, context: StepContext) {
        *self.lock_step() = Some(context);
    }

    /// Clears the active step context.
    pub fn clear_step_context(&self) {
        *self.lock_step() = None;
    }

    /// Returns the number of stored exact session grants.
    #[must_use]
    pub fn grant_count(&self) -> usize {
        self.lock_state().grants.len()
    }

    /// Validates raw keyword arguments against the SDK schema and decodes a typed call.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Validation`] for unknown tools, positional or single-dict arguments,
    /// unknown or missing keyword arguments, or mistyped values.
    pub fn decode_call(
        &self,
        tool: &str,
        positional: &[Value],
        kwargs: &BTreeMap<String, Value>,
    ) -> Result<HostToolCall, ToolError> {
        let Some(descriptor) = self
            .descriptors
            .iter()
            .find(|descriptor| descriptor.name.to_string() == tool)
        else {
            return Err(ToolError::Validation {
                message: format!("unknown tool `{tool}`"),
            });
        };
        let arguments = CallArguments {
            positional: positional.to_vec(),
            kwargs: kwargs.clone(),
        };
        decode_tool_call(descriptor, &arguments)
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, SessionState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_step(&self) -> std::sync::MutexGuard<'_, Option<StepContext>> {
        self.step
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn tool_context(&self) -> ToolContext {
        ToolContext {
            session_id: self.session_id,
            workspace_root: self.policy.workspace_root().to_path_buf(),
            permission_mode: self.permission_mode(),
        }
    }

    fn validate_typed_call(&self, call: &HostToolCall) -> Result<HostToolCall, ToolError> {
        let tool = call.tool_name();
        if matches!(
            call,
            HostToolCall::AgentsSpawnRlm(_)
                | HostToolCall::AgentsGetResult(_)
                | HostToolCall::AgentsCancel(_)
                | HostToolCall::AgentsSetResult(_)
                | HostToolCall::AgentsListModels(_)
                | HostToolCall::AgentsListAgents(_)
                | HostToolCall::SwarmPost(_)
                | HostToolCall::SwarmRead(_)
        ) {
            if !self.subagents_enabled {
                return Err(ToolError::PermissionDenied {
                    tool,
                    reason: "RLM subagents are disabled (agent.subagents_enabled = false)"
                        .to_owned(),
                });
            }
            return self.validate_and_offload_agent_call(call.clone());
        }
        if matches!(
            call,
            HostToolCall::AstSearch(_) | HostToolCall::AstReplace(_)
        ) {
            if !self.ast_tools_enabled || !ast::ast_grep_available() {
                return Err(ToolError::PermissionDenied {
                    tool,
                    reason:
                        "AST tools are disabled (agent.ast_tools_enabled = false or ast-grep unavailable)"
                            .to_owned(),
                });
            }
            ast::validate_ast_call(call)?;
        }
        let Some(descriptor) = self
            .descriptors
            .iter()
            .find(|descriptor| descriptor.name == tool)
        else {
            return Err(ToolError::Validation {
                message: format!("unknown tool `{tool}`"),
            });
        };
        let mut object = match serde_json::to_value(call) {
            Ok(Value::Object(object)) => object,
            Ok(_) => {
                return Err(ToolError::Validation {
                    message: format!("tool `{tool}` call did not encode as an object"),
                });
            }
            Err(error) => {
                return Err(ToolError::Validation {
                    message: format!("tool `{tool}` call could not be encoded: {error}"),
                });
            }
        };
        let Some(Value::Object(args)) = object.remove("args") else {
            return Err(ToolError::Validation {
                message: format!("tool `{tool}` arguments must be an object"),
            });
        };
        let arguments = CallArguments {
            positional: Vec::new(),
            kwargs: args.into_iter().collect(),
        };
        let decoded = decode_tool_call(descriptor, &arguments)?;
        match &decoded {
            HostToolCall::ShellExec(args) => {
                shell::resolve_timeout(args.timeout_ms)?;
            }
            HostToolCall::ContextRecall(args) => {
                context_read::resolve_recall_window(args)?;
            }
            HostToolCall::ContextSource(args) => {
                context_read::resolve_source_window(args)?;
            }
            _ => {}
        }
        crate::tools::fs::validate_fs_tool_args(&decoded)?;
        git::validate_call_args(&self.policy, &decoded)?;
        Ok(decoded)
    }

    fn validate_and_offload_agent_call(
        &self,
        call: HostToolCall,
    ) -> Result<HostToolCall, ToolError> {
        match call {
            HostToolCall::AgentsSpawnRlm(mut args) => {
                if args.prompt.trim().is_empty() {
                    return Err(ToolError::Validation {
                        message: "agents.spawn_rlm `prompt` must not be empty".to_owned(),
                    });
                }
                if let Some(role) = &mut args.role {
                    redact_subagent_role(&self.redactor, role);
                }
                if let Some(context) = args.context.take() {
                    args.context = Some(self.prepare_data_payload(context)?);
                }
                Ok(HostToolCall::AgentsSpawnRlm(args))
            }
            HostToolCall::AgentsSetResult(mut args) => {
                args.value = self.prepare_data_payload(args.value)?;
                Ok(HostToolCall::AgentsSetResult(args))
            }
            HostToolCall::SwarmPost(args) => {
                if args.body.trim().is_empty() {
                    return Err(ToolError::Validation {
                        message: "swarm.post `body` must not be empty".to_owned(),
                    });
                }
                Ok(HostToolCall::SwarmPost(args))
            }
            other => Ok(other),
        }
    }

    fn prepare_data_payload(
        &self,
        mut payload: DataPayloadRef,
    ) -> Result<DataPayloadRef, ToolError> {
        // Redact BEFORE checking size or persisting any >64 KiB blob so raw secrets never reach disk.
        redact_data_payload_ref(&self.redactor, &mut payload);
        if payload.bytes() > self.max_data_bytes.get() {
            return Err(ToolError::Validation {
                message: format!(
                    "structured data payload is {} bytes, exceeding the {}-byte limit",
                    payload.bytes(),
                    self.max_data_bytes
                ),
            });
        }
        if let DataPayloadRef::Inline(inline) = payload {
            if inline.bytes() > INLINE_DATA_LIMIT_BYTES
                && let Some(blobs) = &self.blobs
            {
                return blobs
                    .store_data_payload(inline.into_value(), self.max_data_bytes)
                    .map_err(|error| ToolError::Io {
                        message: format!("failed to store structured data blob: {error}"),
                    });
            }
            return Ok(DataPayloadRef::Inline(inline));
        }
        Ok(payload)
    }

    fn run_call<'a>(
        &'a self,
        call_id: Option<CallId>,
        guard: Option<SettlementGuard>,
        ctx: ToolContext,
        call: HostToolCall,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<HostToolOutput, ToolError>> + Send + 'a>> {
        Box::pin(async move {
            let mut guard = guard;
            if call_id.is_some() && guard.is_none() {
                return Err(ToolError::Io {
                    message: "tool pipeline has no active step context".to_owned(),
                });
            }
            let validated = match self.validate_typed_call(&call) {
                Ok(validated) => {
                    if let Some(endpoint) = &self.endpoint {
                        endpoint.heartbeat_note_tool(validated.tool_name());
                    }
                    if let Some(guard) = guard.as_mut() {
                        guard.set_call(validated.clone());
                    }
                    validated
                }
                Err(error) => {
                    let error = redact_tool_error(&self.redactor, error);
                    if let Some(guard) = guard.as_mut() {
                        guard.settle(&Err(error.clone()))?;
                    }
                    return Err(error);
                }
            };
            if cancel.is_cancelled() {
                let error = ToolError::Cancelled;
                if let Some(guard) = guard.as_mut() {
                    guard.settle(&Err(error.clone()))?;
                }
                return Err(error);
            }
            let decision = {
                let state = self.lock_state();
                self.policy.evaluate(&validated, state.mode, &state.grants)
            };
            let decision = match decision {
                Ok(decision) => decision,
                Err(error) => {
                    let error = redact_tool_error(&self.redactor, error);
                    if let Some(guard) = guard.as_mut() {
                        guard.settle(&Err(error.clone()))?;
                    }
                    return Err(error);
                }
            };
            match decision {
                PolicyDecision::Allow => {}
                PolicyDecision::Deny { reason } => {
                    let error = redact_tool_error(
                        &self.redactor,
                        ToolError::PermissionDenied {
                            tool: validated.tool_name(),
                            reason,
                        },
                    );
                    if let Some(guard) = guard.as_mut() {
                        guard.settle(&Err(error.clone()))?;
                    }
                    return Err(error);
                }
                PolicyDecision::Ask { prompt, grant_key } => {
                    let outcome = self
                        .await_approval(guard.as_mut(), prompt, &grant_key, &cancel)
                        .await?;
                    match outcome {
                        ApprovalOutcome::Cancelled => {
                            let error = ToolError::Cancelled;
                            if let Some(guard) = guard.as_mut() {
                                guard.settle(&Err(error.clone()))?;
                            }
                            return Err(error);
                        }
                        ApprovalOutcome::Decided(ApprovalDecision::Deny) => {
                            let error = ToolError::ApprovalDenied {
                                tool: validated.tool_name(),
                            };
                            if let Some(guard) = guard.as_mut() {
                                guard.settle(&Err(error.clone()))?;
                            }
                            return Err(error);
                        }
                        ApprovalOutcome::Decided(ApprovalDecision::Once) => {}
                        ApprovalOutcome::Decided(ApprovalDecision::Session) => {
                            self.lock_state().grants.insert(grant_key);
                        }
                    }
                }
            }
            let result = if cancel.is_cancelled() {
                Err(ToolError::Cancelled)
            } else {
                self.dispatch(&ctx, validated.clone(), &cancel).await
            };
            let result = match result {
                Ok(output) => Ok(redact_output(&self.redactor, output)),
                Err(error) => Err(redact_tool_error(&self.redactor, error)),
            };
            if let Some(guard) = guard.as_mut() {
                guard.settle(&result)?;
            }
            result
        })
    }

    async fn await_approval(
        &self,
        mut guard: Option<&mut SettlementGuard>,
        prompt: ApprovalPrompt,
        grant_key: &SessionGrantKey,
        cancel: &CancelToken,
    ) -> Result<ApprovalOutcome, ToolError> {
        let approval_id = next_approval_id();
        let prompt = redact_approval_prompt(&self.redactor, prompt);
        let reason = prompt.reason.clone();
        if let Some(guard) = guard.as_mut() {
            let event = SessionEvent::ApprovalRequested {
                approval_id,
                call_id: guard.call_id.clone(),
                call: redact_call(&guard.redactor, guard.call.clone()),
                grant_key: redact_grant_key(&guard.redactor, grant_key.clone()),
                reason: Some(guard.redactor.redact(&reason)),
            };
            guard
                .sink
                .append_batch(&[event])
                .map_err(|error| sink_error(&error))?;
            guard.begin_approval(approval_id);
        }
        let pause = self
            .clock
            .as_ref()
            .and_then(|clock| clock.pause_program_clock(self.session_id));
        let outcome = {
            let cancelled = cancel.cancelled();
            tokio::pin!(cancelled);
            tokio::select! {
                biased;
                () = &mut cancelled => ApprovalOutcome::Cancelled,
                outcome = self.approvals.request(prompt, cancel.clone()) => outcome,
            }
        };
        drop(pause);
        let (decision, actor) = match outcome {
            ApprovalOutcome::Cancelled => (ApprovalDecision::Deny, ApprovalActor::Cancelled),
            ApprovalOutcome::Decided(decision) => (decision, ApprovalActor::User),
        };
        if let Some(guard) = guard.as_mut() {
            guard.settle_approval(approval_id, decision, actor)?;
        }
        Ok(outcome)
    }

    async fn dispatch(
        &self,
        ctx: &ToolContext,
        call: HostToolCall,
        cancel: &CancelToken,
    ) -> Result<HostToolOutput, ToolError> {
        match call {
            HostToolCall::ShellExec(args) => self
                .shell
                .execute(ctx, args, cancel)
                .await
                .map(HostToolOutput::ShellExec),
            HostToolCall::ContextStats(args) => self
                .context
                .stats(ctx, &args)
                .map(|stats| HostToolOutput::ContextStats(Box::new(stats))),
            HostToolCall::ContextRecall(args) => self
                .context
                .recall(ctx, &args)
                .map(HostToolOutput::ContextRecall),
            HostToolCall::ContextSource(args) => self
                .context
                .source(ctx, &args)
                .map(HostToolOutput::ContextSource),
            HostToolCall::ContextCompact(args) => match &self.compactor {
                Some(compactor) => compactor
                    .compact(ctx, args)
                    .map(|stats| HostToolOutput::ContextCompact(Box::new(stats))),
                None => Err(ToolError::Validation {
                    message: "context.compact is not available until M4".to_owned(),
                }),
            },
            call @ (HostToolCall::FsRead(_)
            | HostToolCall::FsList(_)
            | HostToolCall::FsGlob(_)
            | HostToolCall::FsGrep(_)) => {
                if cancel.is_cancelled() {
                    return Err(ToolError::Cancelled);
                }
                self.dispatch_read_only_fs(ctx.clone(), call, cancel).await
            }
            call @ (HostToolCall::GitStatus(_)
            | HostToolCall::GitDiff(_)
            | HostToolCall::GitLog(_)
            | HostToolCall::GitShow(_)) => self.git.execute(call, cancel).await,
            call @ (HostToolCall::AstSearch(_) | HostToolCall::AstReplace(_)) => {
                self.ast.execute(call, cancel).await
            }
            call @ (HostToolCall::FsWrite(_) | HostToolCall::FsEdit(_)) => {
                if cancel.is_cancelled() {
                    return Err(ToolError::Cancelled);
                }
                // Mutating file operations stay on the calling task: a detached blocking job
                // could finish a write after the caller already settled the call as cancelled.
                self.fs.execute(ctx, call, cancel)
            }
            HostToolCall::AgentsSpawnRlm(args) => match &self.agents {
                Some(handler) => handler
                    .spawn_rlm(ctx, args, cancel.clone())
                    .await
                    .map(|out| HostToolOutput::AgentsSpawnRlm(Box::new(out))),
                None => Err(ToolError::Validation {
                    message: "agents.spawn_rlm handler is not configured".to_owned(),
                }),
            },
            HostToolCall::AgentsGetResult(args) => match &self.agents {
                Some(handler) => handler
                    .get_result(ctx, args)
                    .map(|out| HostToolOutput::AgentsGetResult(Box::new(out))),
                None => Err(ToolError::Validation {
                    message: "agents.get_result handler is not configured".to_owned(),
                }),
            },
            HostToolCall::AgentsCancel(args) => match &self.agents {
                Some(handler) => handler.cancel(ctx, args).map(HostToolOutput::AgentsCancel),
                None => Err(ToolError::Validation {
                    message: "agents.cancel handler is not configured".to_owned(),
                }),
            },
            HostToolCall::AgentsSetResult(args) => match &self.agents {
                Some(handler) => handler
                    .set_result(ctx, args)
                    .map(HostToolOutput::AgentsSetResult),
                None => Err(ToolError::Validation {
                    message: "agents.set_result handler is not configured".to_owned(),
                }),
            },
            HostToolCall::AgentsListModels(args) => match &self.agents {
                Some(handler) => handler
                    .list_models(ctx, args)
                    .map(HostToolOutput::AgentsListModels),
                None => Err(ToolError::Validation {
                    message: "agents.list_models handler is not configured".to_owned(),
                }),
            },
            HostToolCall::AgentsListAgents(args) => match &self.agents {
                Some(handler) => handler
                    .list_agents(ctx, args)
                    .map(HostToolOutput::AgentsListAgents),
                None => Err(ToolError::Validation {
                    message: "agents.list_agents handler is not configured".to_owned(),
                }),
            },
            HostToolCall::SwarmPost(args) => match &self.agents {
                Some(handler) => handler
                    .swarm_post(ctx, args, cancel.clone())
                    .await
                    .map(HostToolOutput::SwarmPost),
                None => Err(ToolError::Validation {
                    message: "swarm.post handler is not configured".to_owned(),
                }),
            },
            HostToolCall::SwarmRead(args) => match &self.agents {
                Some(handler) => handler.swarm_read(ctx, args).map(HostToolOutput::SwarmRead),
                None => Err(ToolError::Validation {
                    message: "swarm.read handler is not configured".to_owned(),
                }),
            },
            HostToolCall::SkillsLoad(args) => match &self.skills {
                Some(handler) => handler
                    .execute_load(&args)
                    .map(|out| HostToolOutput::SkillsLoad(Box::new(out))),
                None => Err(ToolError::Validation {
                    message: "skills.load handler is not configured".to_owned(),
                }),
            },
            HostToolCall::SkillsSuggest(args) => match &self.skills {
                Some(handler) => handler
                    .execute_suggest(&args)
                    .map(|out| HostToolOutput::SkillsSuggest(Box::new(out))),
                None => Err(ToolError::Validation {
                    message: "skills.suggest handler is not configured".to_owned(),
                }),
            },
        }
    }

    /// Runs a read-only filesystem call on the blocking pool so the program driver can observe
    /// Stop, timeouts, output limits, and memory signals while a scan is in progress.
    ///
    /// The scan receives a child of the call token, so parent cancellation reaches its
    /// per-chunk checks without polling this future. Dropping the future cancels that child as
    /// well; the blocking closure stops at its next bounded cancellation check instead of being
    /// detached to traverse the rest of the fixture.
    async fn dispatch_read_only_fs(
        &self,
        ctx: ToolContext,
        call: HostToolCall,
        cancel: &CancelToken,
    ) -> Result<HostToolOutput, ToolError> {
        let fs = Arc::clone(&self.fs);
        let task_cancel = cancel.child();
        let worker_cancel = task_cancel.clone();
        let mut handle =
            tokio::task::spawn_blocking(move || fs.execute(&ctx, call, &worker_cancel));
        let _cancel_on_drop = CancelBlockingOnDrop { token: task_cancel };
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(ToolError::Cancelled),
            joined = &mut handle => match joined {
                Ok(result) => result,
                Err(error) => Err(ToolError::Io {
                    message: format!("filesystem tool task failed: {error}"),
                }),
            },
        }
    }
}

/// Cancels a blocking filesystem call when the awaiting future is dropped or returns.
struct CancelBlockingOnDrop {
    token: CancelToken,
}

impl Drop for CancelBlockingOnDrop {
    fn drop(&mut self) {
        self.token.cancel();
    }
}

impl ToolExecutor for ToolPipeline {
    fn descriptors(&self) -> &[ToolDescriptor] {
        &self.descriptors
    }

    fn execute(
        &self,
        ctx: &ToolContext,
        call: HostToolCall,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<HostToolOutput, ToolError>> + Send + '_>> {
        self.run_call(None, None, ctx.clone(), call, cancel)
    }
}

impl BindingHost for ToolPipeline {
    fn invoke(
        &self,
        call_id: CallId,
        call: HostToolCall,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<HostToolOutput, ToolError>> + Send + '_>> {
        let ctx = self.tool_context();
        let guard = self.lock_step().clone().map(|step| {
            SettlementGuard::new(
                Arc::clone(&self.sink),
                self.redactor.clone(),
                call_id.clone(),
                step,
                call.clone(),
            )
        });
        self.run_call(Some(call_id), guard, ctx, call, cancel)
    }

    fn resolve_data_blob(&self, digest: &Sha256Digest) -> Result<Value, ToolError> {
        let Some(blobs) = &self.blobs else {
            return Err(ToolError::Io {
                message: format!("no blob store configured to resolve data blob {digest}"),
            });
        };
        blobs
            .read_data_value(digest)
            .map_err(|error| ToolError::Io {
                message: format!("failed to load data blob {digest}: {error}"),
            })
    }
}

fn sink_error(error: &ToolError) -> ToolError {
    ToolError::Io {
        message: format!("failed to append tool events: {error}"),
    }
}

fn redact_approval_prompt(redactor: &SecretRedactor, mut prompt: ApprovalPrompt) -> ApprovalPrompt {
    prompt.call = redact_call(redactor, prompt.call);
    prompt.reason = redactor.redact(&prompt.reason);
    prompt
}

fn redact_call(redactor: &SecretRedactor, call: HostToolCall) -> HostToolCall {
    let redact = |text: &str| redactor.redact(text);
    let redact_opt = |text: Option<String>| text.map(|value| redactor.redact(&value));
    match call {
        HostToolCall::FsRead(args) => HostToolCall::FsRead(FsReadArgs {
            path: redact(&args.path),
            offset: args.offset,
            limit: args.limit,
            end_line: args.end_line,
            force: args.force,
        }),
        HostToolCall::FsList(args) => HostToolCall::FsList(FsListArgs {
            path: redact_opt(args.path),
        }),
        HostToolCall::FsGlob(args) => HostToolCall::FsGlob(FsGlobArgs {
            pattern: redact(&args.pattern),
            path: redact_opt(args.path),
            include_ignored: args.include_ignored,
        }),
        HostToolCall::FsGrep(args) => HostToolCall::FsGrep(FsGrepArgs {
            pattern: redact(&args.pattern),
            path: redact_opt(args.path),
            paths: args
                .paths
                .map(|paths| paths.into_iter().map(|path| redact(&path)).collect()),
            glob: redact_opt(args.glob),
            limit: args.limit,
            include_ignored: args.include_ignored,
            before_context: args.before_context,
            after_context: args.after_context,
        }),
        HostToolCall::FsWrite(args) => HostToolCall::FsWrite(FsWriteArgs {
            path: redact(&args.path),
            content: redact(&args.content),
            expected_sha256: args.expected_sha256,
        }),
        HostToolCall::FsEdit(args) => HostToolCall::FsEdit(FsEditArgs {
            path: redact(&args.path),
            old_string: redact_opt(args.old_string),
            new_string: redact_opt(args.new_string),
            replace_all: args.replace_all,
            edits: args.edits.map(|edits| {
                edits
                    .into_iter()
                    .map(|hunk| FsEditHunk {
                        old_string: redact(&hunk.old_string),
                        new_string: redact(&hunk.new_string),
                        replace_all: hunk.replace_all,
                    })
                    .collect()
            }),
            expected_sha256: args.expected_sha256,
        }),
        HostToolCall::ShellExec(args) => HostToolCall::ShellExec(ShellExecArgs {
            command: redact(&args.command),
            cwd: redact_opt(args.cwd),
            timeout_ms: args.timeout_ms,
        }),
        HostToolCall::GitStatus(args) => HostToolCall::GitStatus(args),
        HostToolCall::GitDiff(mut args) => {
            args.base = redact_opt(args.base);
            args.target = redact_opt(args.target);
            args.paths = args
                .paths
                .map(|paths| paths.into_iter().map(|path| redact(&path)).collect());
            HostToolCall::GitDiff(args)
        }
        HostToolCall::GitLog(mut args) => {
            args.rev = redact_opt(args.rev);
            args.path = redact_opt(args.path);
            HostToolCall::GitLog(args)
        }
        HostToolCall::GitShow(mut args) => {
            args.rev = redact_opt(args.rev);
            args.path = redact_opt(args.path);
            HostToolCall::GitShow(args)
        }
        HostToolCall::AstSearch(mut args) => {
            args.pattern = redact(&args.pattern);
            args.path = redact_opt(args.path);
            args.paths = args
                .paths
                .map(|paths| paths.into_iter().map(|path| redact(&path)).collect());
            HostToolCall::AstSearch(args)
        }
        HostToolCall::AstReplace(mut args) => {
            args.pattern = redact(&args.pattern);
            args.rewrite = redact(&args.rewrite);
            args.path = redact_opt(args.path);
            args.paths = args
                .paths
                .map(|paths| paths.into_iter().map(|path| redact(&path)).collect());
            HostToolCall::AstReplace(args)
        }
        HostToolCall::ContextStats(args) => HostToolCall::ContextStats(args),
        HostToolCall::ContextCompact(args) => HostToolCall::ContextCompact(ContextCompactArgs {
            ranges: args.ranges.map(|ranges| {
                ranges
                    .into_iter()
                    .map(|range| ContextCompactRange {
                        from: range.from,
                        to: range.to,
                        drop_tool_results: range.drop_tool_results,
                        remove_block: range.remove_block,
                        summary: redact_opt(range.summary),
                    })
                    .collect()
            }),
            drop_images_before: args.drop_images_before,
        }),
        HostToolCall::ContextRecall(args) => HostToolCall::ContextRecall(args),
        HostToolCall::ContextSource(args) => HostToolCall::ContextSource(args),
        HostToolCall::AgentsSpawnRlm(mut args) => {
            args.prompt = redact(&args.prompt);
            if let Some(role) = &mut args.role {
                redact_subagent_role(redactor, role);
            }
            if let Some(context) = &mut args.context {
                redact_data_payload_ref(redactor, context);
            }
            HostToolCall::AgentsSpawnRlm(args)
        }
        HostToolCall::AgentsGetResult(args) => HostToolCall::AgentsGetResult(args),
        HostToolCall::AgentsCancel(args) => HostToolCall::AgentsCancel(args),
        HostToolCall::AgentsSetResult(mut args) => {
            redact_data_payload_ref(redactor, &mut args.value);
            HostToolCall::AgentsSetResult(args)
        }
        HostToolCall::AgentsListModels(args) => HostToolCall::AgentsListModels(args),
        HostToolCall::AgentsListAgents(args) => HostToolCall::AgentsListAgents(args),
        HostToolCall::SwarmPost(mut args) => {
            args.body = redact(&args.body);
            HostToolCall::SwarmPost(args)
        }
        HostToolCall::SwarmRead(args) => HostToolCall::SwarmRead(args),
        HostToolCall::SkillsLoad(args) => HostToolCall::SkillsLoad(args),
        HostToolCall::SkillsSuggest(mut args) => {
            let mut text = args.description.to_string();
            text = redact(&text);
            if let Ok(redacted) = harutal_core::skills::SkillDescription::try_new(text) {
                args.description = redacted;
            }
            HostToolCall::SkillsSuggest(args)
        }
    }
}

fn redact_output(redactor: &SecretRedactor, output: HostToolOutput) -> HostToolOutput {
    match output {
        HostToolOutput::FsRead(out) => HostToolOutput::FsRead(FsReadOutput {
            content: redactor.redact(&out.content),
            start_line: out.start_line,
            end_line: out.end_line,
            total_lines: out.total_lines,
            truncated: out.truncated,
            sha256: out.sha256,
        }),
        HostToolOutput::FsList(out) => HostToolOutput::FsList(FsListOutput {
            entries: out
                .entries
                .into_iter()
                .map(|entry| FsListEntry {
                    name: redactor.redact(&entry.name),
                    kind: entry.kind,
                    size: entry.size,
                })
                .collect(),
        }),
        HostToolOutput::FsGlob(out) => HostToolOutput::FsGlob(FsGlobOutput {
            paths: out.paths.iter().map(|path| redactor.redact(path)).collect(),
            truncated: out.truncated,
        }),
        HostToolOutput::FsGrep(out) => HostToolOutput::FsGrep(FsGrepOutput {
            matches: out
                .matches
                .into_iter()
                .map(|matched| FsGrepMatch {
                    path: redactor.redact(&matched.path),
                    line: matched.line,
                    text: redactor.redact(&matched.text),
                    before: matched
                        .before
                        .map(|lines| lines.iter().map(|line| redactor.redact(line)).collect()),
                    after: matched
                        .after
                        .map(|lines| lines.iter().map(|line| redactor.redact(line)).collect()),
                })
                .collect(),
            truncated: out.truncated,
        }),
        HostToolOutput::FsWrite(out) => HostToolOutput::FsWrite(FsWriteOutput {
            bytes: out.bytes,
            lines: out.lines,
            created: out.created,
            diff: out.diff.map(|diff| redactor.redact(&diff)),
            sha256: out.sha256,
        }),
        HostToolOutput::FsEdit(out) => HostToolOutput::FsEdit(FsEditOutput {
            replacements: out.replacements,
            diff: redactor.redact(&out.diff),
            first_changed_line: out.first_changed_line,
            sha256: out.sha256,
        }),
        HostToolOutput::ShellExec(out) => HostToolOutput::ShellExec(ShellExecOutput {
            exit_code: out.exit_code,
            stdout: redactor.redact(&out.stdout),
            stderr: redactor.redact(&out.stderr),
            timed_out: out.timed_out,
        }),
        HostToolOutput::GitStatus(mut out) => {
            out.branch = out.branch.map(|branch| redactor.redact(&branch));
            for entry in &mut out.staged {
                entry.path = redactor.redact(&entry.path);
            }
            for entry in &mut out.unstaged {
                entry.path = redactor.redact(&entry.path);
            }
            out.untracked = out
                .untracked
                .iter()
                .map(|path| redactor.redact(path))
                .collect();
            HostToolOutput::GitStatus(out)
        }
        HostToolOutput::GitDiff(mut out) => {
            for file in &mut out.files {
                file.path = redactor.redact(&file.path);
            }
            out.patch = out.patch.map(|patch| redactor.redact(&patch));
            HostToolOutput::GitDiff(out)
        }
        HostToolOutput::GitLog(mut out) => {
            for commit in &mut out.commits {
                commit.author = redactor.redact(&commit.author);
                commit.subject = redactor.redact(&commit.subject);
            }
            HostToolOutput::GitLog(out)
        }
        HostToolOutput::AstSearch(mut out) => {
            for m in &mut out.matches {
                m.path = redactor.redact(&m.path);
                m.text = redactor.redact(&m.text);
                for val in m.metavars.values_mut() {
                    *val = redactor.redact(val);
                }
            }
            HostToolOutput::AstSearch(out)
        }
        HostToolOutput::AstReplace(mut out) => {
            for change in &mut out.changes {
                change.path = redactor.redact(&change.path);
                change.before = redactor.redact(&change.before);
                change.after = redactor.redact(&change.after);
            }
            HostToolOutput::AstReplace(out)
        }
        HostToolOutput::GitShow(mut out) => {
            out.author = redactor.redact(&out.author);
            out.subject = redactor.redact(&out.subject);
            out.body = redactor.redact(&out.body);
            for file in &mut out.files {
                file.path = redactor.redact(&file.path);
            }
            out.patch = out.patch.map(|patch| redactor.redact(&patch));
            HostToolOutput::GitShow(out)
        }
        HostToolOutput::ContextStats(stats) => {
            HostToolOutput::ContextStats(Box::new(redact_context_stats(redactor, *stats)))
        }
        HostToolOutput::ContextCompact(stats) => {
            HostToolOutput::ContextCompact(Box::new(redact_context_stats(redactor, *stats)))
        }
        HostToolOutput::ContextRecall(out) => HostToolOutput::ContextRecall(ContextRecallOutput {
            block_id: out.block_id,
            text: redactor.redact(&out.text),
            offset: out.offset,
            total_chars: out.total_chars,
            truncated: out.truncated,
        }),
        HostToolOutput::ContextSource(out) => HostToolOutput::ContextSource(ContextSourceOutput {
            source: out.source,
            state: out.state,
            tag: out.tag,
            text: redactor.redact(&out.text),
            offset: out.offset,
            total_chars: out.total_chars,
            truncated: out.truncated,
            redacted: out.redacted,
            warning: out.warning.map(|warning| redactor.redact(&warning)),
        }),
        HostToolOutput::AgentsSpawnRlm(mut out) => {
            out.model = redactor.redact(&out.model);
            if let Some(role) = &mut out.role {
                redact_subagent_role(redactor, role);
            }
            HostToolOutput::AgentsSpawnRlm(out)
        }
        HostToolOutput::AgentsGetResult(mut out) => {
            out.text = out.text.as_deref().map(|text| redactor.redact(text));
            if let Some(data) = &mut out.data {
                redact_data_payload_ref(redactor, data);
            }
            if let Some(summary) = &mut out.diff_summary {
                redact_worktree_diff_summary(redactor, summary);
            }
            HostToolOutput::AgentsGetResult(out)
        }
        HostToolOutput::AgentsCancel(out) => HostToolOutput::AgentsCancel(out),
        HostToolOutput::AgentsSetResult(mut out) => {
            redact_data_payload_ref(redactor, &mut out.stored);
            HostToolOutput::AgentsSetResult(out)
        }
        HostToolOutput::AgentsListModels(mut out) => {
            for model in &mut out.models {
                model.provider = redactor.redact(&model.provider);
            }
            HostToolOutput::AgentsListModels(out)
        }
        HostToolOutput::AgentsListAgents(mut out) => {
            for agent in &mut out.agents {
                agent.model = agent.model.as_deref().map(|m| redactor.redact(m));
                if let Some(role) = &mut agent.role {
                    redact_subagent_role(redactor, role);
                }
            }
            HostToolOutput::AgentsListAgents(out)
        }
        HostToolOutput::SwarmPost(mut out) => {
            for mention in &mut out.mentions {
                if let harutal_core::subagent::SwarmMention::Agent { name } = mention
                    && let Ok(redacted) = harutal_core::subagent::SubagentName::try_new(
                        redactor.redact(name.as_ref()),
                    )
                {
                    *name = redacted;
                }
            }
            HostToolOutput::SwarmPost(out)
        }
        HostToolOutput::SwarmRead(mut out) => {
            for post in &mut out.posts {
                post.body = redactor.redact(&post.body);
            }
            HostToolOutput::SwarmRead(out)
        }
        HostToolOutput::SkillsLoad(mut out) => {
            out.detail.body = redactor.redact(&out.detail.body);
            out.detail.license = out.detail.license.map(|text| redactor.redact(&text));
            out.detail.compatibility = out.detail.compatibility.map(|text| redactor.redact(&text));
            out.detail.allowed_tools = out.detail.allowed_tools.map(|text| redactor.redact(&text));
            out.detail.summary.description =
                redact_skill_description(redactor, &out.detail.summary.description);
            let metadata = std::mem::take(&mut out.detail.metadata);
            out.detail.metadata = metadata
                .into_iter()
                .map(|(key, value)| (redactor.redact(&key), redactor.redact(&value)))
                .collect();
            for finding in &mut out.detail.summary.lint_findings {
                finding.message = redactor.redact(&finding.message);
            }
            for finding in &mut out.detail.summary.scan_findings {
                finding.message = redactor.redact(&finding.message);
            }
            HostToolOutput::SkillsLoad(out)
        }
        HostToolOutput::SkillsSuggest(mut out) => {
            out.description = redact_skill_description(redactor, &out.description);
            out.collision_note = out
                .collision_note
                .as_deref()
                .map(|note| redactor.redact(note));
            HostToolOutput::SkillsSuggest(out)
        }
    }
}

fn redact_skill_description(
    redactor: &SecretRedactor,
    description: &harutal_core::skills::SkillDescription,
) -> harutal_core::skills::SkillDescription {
    let text = redactor.redact(description.as_ref());
    harutal_core::skills::SkillDescription::try_new(text.clone()).unwrap_or_else(|_| {
        #[expect(
            clippy::expect_used,
            reason = "the static redacted placeholder is a valid non-empty skill description"
        )]
        {
            harutal_core::skills::SkillDescription::try_new("[REDACTED]".to_owned())
                .expect("static redacted description is valid")
        }
    })
}

fn redact_context_stats(redactor: &SecretRedactor, mut stats: ContextStats) -> ContextStats {
    if let Some(range) = &mut stats.range {
        for block in &mut range.blocks {
            block.preview = redactor.redact(&block.preview);
        }
    }
    stats
}

fn redact_tool_error(redactor: &SecretRedactor, error: ToolError) -> ToolError {
    match error {
        ToolError::NotText { path, reason } => ToolError::NotText {
            path: redact_path(redactor, path),
            reason,
        },
        ToolError::PermissionDenied { tool, reason } => ToolError::PermissionDenied {
            tool,
            reason: redactor.redact(&reason),
        },
        ToolError::ApprovalDenied { tool } => ToolError::ApprovalDenied { tool },
        ToolError::PathEscape { path } => ToolError::PathEscape {
            path: redact_path(redactor, path),
        },
        ToolError::ToolCallLimit { limit } => ToolError::ToolCallLimit { limit },
        ToolError::BudgetExceeded { used, limit } => ToolError::BudgetExceeded { used, limit },
        ToolError::Cancelled => ToolError::Cancelled,
        ToolError::Interrupted => ToolError::Interrupted,
        ToolError::Validation { message } => ToolError::Validation {
            message: redactor.redact(&message),
        },
        ToolError::Io { message } => ToolError::Io {
            message: redactor.redact(&message),
        },
        ToolError::UnknownSource { seq } => ToolError::UnknownSource { seq },
        ToolError::SourceKindMismatch { seq } => ToolError::SourceKindMismatch { seq },
        ToolError::SourceUnavailable { reason } => ToolError::SourceUnavailable {
            reason: redactor.redact(&reason),
        },
        ToolError::Compaction(error) => ToolError::Compaction(match error {
            CompactionError::Noop { reason } => CompactionError::Noop {
                reason: redactor.redact(&reason),
            },
            CompactionError::UnknownBlock { block_id } => CompactionError::UnknownBlock {
                block_id: redactor.redact(&block_id),
            },
            CompactionError::InvalidRange { reason } => CompactionError::InvalidRange {
                reason: redactor.redact(&reason),
            },
            CompactionError::PartialSummaryOverlap { conflict } => {
                CompactionError::PartialSummaryOverlap { conflict }
            }
            CompactionError::ProtectedBoundary { protected_seq } => {
                CompactionError::ProtectedBoundary { protected_seq }
            }
            CompactionError::SummaryNotSmaller {
                summary_chars,
                span_chars,
            } => CompactionError::SummaryNotSmaller {
                summary_chars,
                span_chars,
            },
            CompactionError::SummaryTooLarge {
                summary_chars,
                limit,
            } => CompactionError::SummaryTooLarge {
                summary_chars,
                limit,
            },
        }),
    }
}

fn redact_path(redactor: &SecretRedactor, path: PathBuf) -> PathBuf {
    if redactor.is_empty() {
        return path;
    }
    PathBuf::from(redactor.redact(&path.to_string_lossy()))
}

fn redact_grant_key(redactor: &SecretRedactor, key: SessionGrantKey) -> SessionGrantKey {
    match key {
        SessionGrantKey::ShellExec {
            command,
            resolved_cwd,
        } => SessionGrantKey::ShellExec {
            command: redactor.redact(&command),
            resolved_cwd: redact_path(redactor, resolved_cwd),
        },
        SessionGrantKey::OutsideWorkspaceRead {
            tool,
            canonical_path,
        } => SessionGrantKey::OutsideWorkspaceRead {
            tool,
            canonical_path: redact_path(redactor, canonical_path),
        },
        SessionGrantKey::OutsideWorkspaceWrite {
            tool,
            canonical_path,
        } => SessionGrantKey::OutsideWorkspaceWrite {
            tool,
            canonical_path: redact_path(redactor, canonical_path),
        },
    }
}

static APPROVAL_COUNTER: AtomicU64 = AtomicU64::new(0);

#[expect(
    clippy::expect_used,
    reason = "a formatted 16-byte UUID string always parses as an ApprovalId"
)]
fn next_approval_id() -> ApprovalId {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let millis = u64::try_from(now.as_millis()).unwrap_or(u64::MAX);
    let counter = APPROVAL_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = u64::from(now.subsec_nanos());
    let pid = u64::from(std::process::id());
    let rand_a = (counter ^ pid) & 0x0fff;
    let seed =
        millis ^ nanos.rotate_left(17) ^ (pid << 32) ^ counter.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mut state = seed;
    let mut next = || {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut value = state;
        value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        value ^ (value >> 31)
    };
    let rand_b = next() & ((1u64 << 62) - 1);
    let mut bytes = [0u8; 16];
    bytes[..6].copy_from_slice(&millis.to_be_bytes()[2..8]);
    bytes[6] = 0x70 | (((rand_a >> 8) as u8) & 0x0f);
    bytes[7] = (rand_a & 0xff) as u8;
    let rand_b_bytes = rand_b.to_be_bytes();
    bytes[8] = 0x80 | (rand_b_bytes[0] & 0x3f);
    bytes[9..].copy_from_slice(&rand_b_bytes[1..]);
    let mut hex = String::with_capacity(36);
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            hex.push('-');
        }
        hex.push_str(&format!("{byte:02x}"));
    }
    ApprovalId::from_str(&hex).expect("formatted UUID string is a valid approval id")
}

#[cfg(test)]
mod tests;
