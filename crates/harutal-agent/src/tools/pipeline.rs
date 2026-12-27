//! Policy-checked built-in host tool pipeline.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::str::FromStr as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use harutal_core::compaction::ContextStats;
use harutal_core::error::{CompactionError, ToolError};
use harutal_core::events::{
    ApprovalActor, SessionEvent, ToolCallPayload, ToolOutcome, ToolResultPayload,
};
use harutal_core::ids::{ApprovalId, CallId, Seq, SessionId, StepId, TurnId};
use harutal_core::policy::{
    ApprovalDecision, ApprovalPrompt, PermissionMode, PolicyDecision, SessionGrantKey, ToolContext,
};
use harutal_core::tools::{
    ContextCompactArgs, ContextCompactRange, ContextRecallOutput, FsEditArgs, FsEditHunk,
    FsEditOutput, FsGlobArgs, FsGlobOutput, FsGrepArgs, FsGrepMatch, FsGrepOutput, FsListArgs,
    FsListEntry, FsListOutput, FsReadArgs, FsReadOutput, FsWriteArgs, FsWriteOutput, HostToolCall,
    HostToolOutput, ShellExecArgs, ShellExecOutput, ToolDescriptor,
};
use harutal_core::traits::{BindingHost, CancelToken, ToolExecutor};
use harutal_runtime::protocol::{CallArguments, decode_tool_call};
use harutal_runtime::worker::{MontyRuntime, PauseGuard};
use serde_json::Value;

use crate::policy::{PolicyEngine, SessionGrantStore};
use crate::redactor::SecretRedactor;
use crate::tools::context_read::{self, ContextBudget, ContextTools};
use crate::tools::fs::FsExecutor;
use crate::tools::shell::{self, ShellExecutor};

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
    sink: Arc<dyn EventSink>,
    approvals: Arc<dyn ApprovalChannel>,
    clock: Option<Arc<dyn ProgramClockPause>>,
    compactor: Option<Arc<dyn CompactionHandler>>,
    descriptors: Vec<ToolDescriptor>,
}

impl ToolPipeline {
    /// Creates a pipeline from `config`.
    #[must_use]
    pub fn new(config: ToolPipelineConfig) -> Self {
        let mut descriptors = config.fs.descriptors().to_vec();
        descriptors.push(shell::shell_descriptor());
        descriptors.extend(context_read::descriptors());
        let shell = ShellExecutor::new(config.redactor.clone());
        let context =
            ContextTools::new(config.sessions_root, config.redactor.clone(), config.budget);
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
            sink: config.sink,
            approvals: config.approvals,
            clock: None,
            compactor: None,
            descriptors,
        }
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
            _ => {}
        }
        Ok(decoded)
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
            | HostToolCall::FsGrep(_)
            | HostToolCall::FsWrite(_)
            | HostToolCall::FsEdit(_)) => {
                if cancel.is_cancelled() {
                    return Err(ToolError::Cancelled);
                }
                self.fs.execute(ctx, call, cancel)
            }
        }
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
            glob: redact_opt(args.glob),
            limit: args.limit,
            include_ignored: args.include_ignored,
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
    }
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
        ToolError::Cancelled => ToolError::Cancelled,
        ToolError::Interrupted => ToolError::Interrupted,
        ToolError::Validation { message } => ToolError::Validation {
            message: redactor.redact(&message),
        },
        ToolError::Io { message } => ToolError::Io {
            message: redactor.redact(&message),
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
mod tests {
    use std::collections::VecDeque;
    use std::num::NonZeroU64;
    use std::sync::atomic::AtomicUsize;

    use harutal_core::compaction::{BlockStatsRow, RangeStats};
    use harutal_core::content::AssistantPart;
    use harutal_core::error::ToolErrorCode;
    use harutal_core::events::{EventEnvelope, SessionHeader};
    use harutal_core::ids::{BlockId, Sha256Digest, ToolName};
    use harutal_core::tools::{
        ContextRecallArgs, ContextStatsArgs, FsReadOutput, ParamSpec, ToolAnnotations, ValueType,
    };
    use harutal_store::fs::SessionDir;
    use harutal_store::jsonl::JsonlLog;
    use tempfile::TempDir;

    use super::*;

    fn session_id() -> SessionId {
        "00000000-0000-7000-8000-0000000000aa".parse().unwrap()
    }

    fn turn_id() -> TurnId {
        "00000000-0000-7000-8000-000000000010".parse().unwrap()
    }

    fn step_id() -> StepId {
        "00000000-0000-7000-8000-000000000020".parse().unwrap()
    }

    fn call_id() -> CallId {
        CallId::try_new("call_1".to_owned()).unwrap()
    }

    fn parent_call_id() -> CallId {
        CallId::try_new("call_outer".to_owned()).unwrap()
    }

    fn step_context() -> StepContext {
        StepContext {
            turn_id: turn_id(),
            step_id: step_id(),
            parent_call_id: parent_call_id(),
        }
    }

    fn tool_name(name: &str) -> ToolName {
        ToolName::try_new(name.to_owned()).unwrap()
    }

    fn fake_fs_descriptors() -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor {
                name: tool_name("fs.read"),
                display_name: "fs.read".to_owned(),
                description: "Read a file.".to_owned(),
                params: vec![ParamSpec {
                    name: "path".to_owned(),
                    ty: ValueType::Str,
                    required: true,
                    description: "Path.".to_owned(),
                }],
                returns: ValueType::Str,
                annotations: ToolAnnotations::default(),
                version: "1".to_owned(),
            },
            ToolDescriptor {
                name: tool_name("fs.write"),
                display_name: "fs.write".to_owned(),
                description: "Write a file.".to_owned(),
                params: vec![
                    ParamSpec {
                        name: "path".to_owned(),
                        ty: ValueType::Str,
                        required: true,
                        description: "Path.".to_owned(),
                    },
                    ParamSpec {
                        name: "content".to_owned(),
                        ty: ValueType::Str,
                        required: true,
                        description: "Content.".to_owned(),
                    },
                ],
                returns: ValueType::Str,
                annotations: ToolAnnotations::default(),
                version: "1".to_owned(),
            },
        ]
    }

    struct FakeFs {
        descriptors: Vec<ToolDescriptor>,
        calls: Mutex<Vec<HostToolCall>>,
        failure: Option<String>,
    }

    impl FakeFs {
        fn new() -> Self {
            Self {
                descriptors: fake_fs_descriptors(),
                calls: Mutex::new(Vec::new()),
                failure: None,
            }
        }

        fn failing(message: &str) -> Self {
            Self {
                descriptors: fake_fs_descriptors(),
                calls: Mutex::new(Vec::new()),
                failure: Some(message.to_owned()),
            }
        }

        fn call_count(&self) -> usize {
            self.calls.lock().unwrap().len()
        }
    }

    impl FsToolHandler for FakeFs {
        fn descriptors(&self) -> &[ToolDescriptor] {
            &self.descriptors
        }

        fn execute(
            &self,
            _ctx: &ToolContext,
            call: HostToolCall,
            _cancel: &CancelToken,
        ) -> Result<HostToolOutput, ToolError> {
            self.calls.lock().unwrap().push(call);
            if let Some(message) = &self.failure {
                return Err(ToolError::Io {
                    message: message.clone(),
                });
            }
            Ok(HostToolOutput::FsRead(FsReadOutput {
                content: "ok".to_owned(),
                start_line: 1,
                end_line: 1,
                total_lines: 1,
                truncated: false,
                sha256: Sha256Digest::from_bytes(b"ok"),
            }))
        }
    }

    #[derive(Default)]
    struct RecordingSink {
        batches: Mutex<Vec<Vec<SessionEvent>>>,
    }

    impl RecordingSink {
        fn batches(&self) -> Vec<Vec<SessionEvent>> {
            self.batches.lock().unwrap().clone()
        }

        fn events(&self) -> Vec<SessionEvent> {
            self.batches
                .lock()
                .unwrap()
                .iter()
                .flatten()
                .cloned()
                .collect()
        }
    }

    impl EventSink for RecordingSink {
        fn append_batch(&self, events: &[SessionEvent]) -> Result<Vec<Seq>, ToolError> {
            self.batches.lock().unwrap().push(events.to_vec());
            Ok((0..events.len()).map(|index| Seq(index as u64)).collect())
        }
    }

    struct FileSink {
        log: JsonlLog,
        next_seq: Mutex<u64>,
    }

    impl FileSink {
        fn open(log: JsonlLog) -> Self {
            let prefix = log.read_valid_prefix().unwrap();
            let next = prefix.next_seq().0;
            Self {
                log,
                next_seq: Mutex::new(next),
            }
        }
    }

    impl EventSink for FileSink {
        fn append_batch(&self, events: &[SessionEvent]) -> Result<Vec<Seq>, ToolError> {
            let mut next = self.next_seq.lock().unwrap();
            let envelopes: Vec<EventEnvelope> = events
                .iter()
                .enumerate()
                .map(|(index, event)| {
                    let seq = *next + index as u64;
                    let mut value = serde_json::to_value(event).unwrap();
                    let map = value.as_object_mut().unwrap();
                    map.insert("seq".to_owned(), serde_json::json!(seq));
                    map.insert(
                        "ts".to_owned(),
                        serde_json::json!("2026-01-02T03:04:05.006Z"),
                    );
                    serde_json::from_value(value).unwrap()
                })
                .collect();
            let seqs = self
                .log
                .append_batch(&envelopes)
                .map_err(|error| ToolError::Io {
                    message: error.to_string(),
                })?;
            *next += events.len() as u64;
            Ok(seqs)
        }
    }

    struct MockApprovals {
        decisions: Mutex<VecDeque<ApprovalOutcome>>,
        prompts: Mutex<Vec<ApprovalPrompt>>,
        block: bool,
    }

    impl MockApprovals {
        fn new(decisions: Vec<ApprovalOutcome>) -> Self {
            Self {
                decisions: Mutex::new(decisions.into()),
                prompts: Mutex::new(Vec::new()),
                block: false,
            }
        }

        fn blocking() -> Self {
            Self {
                decisions: Mutex::new(VecDeque::new()),
                prompts: Mutex::new(Vec::new()),
                block: true,
            }
        }

        fn prompts(&self) -> Vec<ApprovalPrompt> {
            self.prompts.lock().unwrap().clone()
        }
    }

    impl ApprovalChannel for MockApprovals {
        fn request<'a>(
            &'a self,
            prompt: ApprovalPrompt,
            _cancel: CancelToken,
        ) -> Pin<Box<dyn Future<Output = ApprovalOutcome> + Send + 'a>> {
            self.prompts.lock().unwrap().push(prompt);
            if self.block {
                return Box::pin(async { std::future::pending::<ApprovalOutcome>().await });
            }
            let decision = self
                .decisions
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(ApprovalOutcome::Decided(ApprovalDecision::Deny));
            Box::pin(async move { decision })
        }
    }

    #[derive(Default)]
    struct MockClock {
        pauses: AtomicUsize,
    }

    impl MockClock {
        fn pauses(&self) -> usize {
            self.pauses.load(Ordering::SeqCst)
        }
    }

    impl ProgramClockPause for MockClock {
        fn pause_program_clock(&self, _session_id: SessionId) -> Option<PauseGuard> {
            self.pauses.fetch_add(1, Ordering::SeqCst);
            None
        }
    }

    fn shared_fs(fs: &Arc<FakeFs>) -> Arc<dyn FsToolHandler> {
        Arc::clone(fs) as _
    }

    fn shared_sink(sink: &Arc<RecordingSink>) -> Arc<dyn EventSink> {
        Arc::clone(sink) as _
    }

    fn shared_approvals(approvals: &Arc<MockApprovals>) -> Arc<dyn ApprovalChannel> {
        Arc::clone(approvals) as _
    }

    fn shared_clock(clock: &Arc<MockClock>) -> Arc<dyn ProgramClockPause> {
        Arc::clone(clock) as _
    }

    struct Harness {
        workspace: TempDir,
        _root: TempDir,
        fs: Arc<FakeFs>,
        sink: Arc<RecordingSink>,
        approvals: Arc<MockApprovals>,
        clock: Arc<MockClock>,
        pipeline: ToolPipeline,
    }

    fn harness(
        mode: PermissionMode,
        decisions: Vec<ApprovalOutcome>,
        redactor: SecretRedactor,
    ) -> Harness {
        let workspace = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let fs = Arc::new(FakeFs::new());
        let sink = Arc::new(RecordingSink::default());
        let approvals = Arc::new(MockApprovals::new(decisions));
        let clock = Arc::new(MockClock::default());
        let policy =
            PolicyEngine::with_protected_paths(workspace.path(), Vec::<PathBuf>::new()).unwrap();
        let pipeline = ToolPipeline::new(ToolPipelineConfig {
            session_id: session_id(),
            policy,
            redactor,
            sessions_root: root.path().to_path_buf(),
            budget: ContextBudget::default(),
            fs: shared_fs(&fs),
            sink: shared_sink(&sink),
            approvals: shared_approvals(&approvals),
            permission_mode: mode,
        })
        .with_clock(shared_clock(&clock));
        pipeline.set_step_context(step_context());
        Harness {
            workspace,
            _root: root,
            fs,
            sink,
            approvals,
            clock,
            pipeline,
        }
    }

    fn shell_call(command: &str) -> HostToolCall {
        HostToolCall::ShellExec(ShellExecArgs {
            command: command.to_owned(),
            cwd: None,
            timeout_ms: Some(10_000),
        })
    }

    #[test]
    fn decode_call_validates_sdk_kwargs_and_descriptors_cover_all_tools() {
        let h = harness(
            PermissionMode::DangerFullAccess,
            vec![],
            SecretRedactor::empty(),
        );
        let names: Vec<String> = h
            .pipeline
            .descriptors()
            .iter()
            .map(|descriptor| descriptor.name.to_string())
            .collect();
        for expected in [
            "fs.read",
            "fs.write",
            "shell.exec",
            "context.stats",
            "context.compact",
            "context.recall",
        ] {
            assert!(
                names.iter().any(|name| name == expected),
                "descriptor {expected} is present"
            );
        }
        let read = h
            .pipeline
            .decode_call(
                "fs.read",
                &[],
                &BTreeMap::from([("path".to_owned(), serde_json::json!("a.txt"))]),
            )
            .unwrap();
        assert!(matches!(read, HostToolCall::FsRead(_)));
        let shell = h
            .pipeline
            .decode_call(
                "shell.exec",
                &[],
                &BTreeMap::from([("command".to_owned(), serde_json::json!("echo hi"))]),
            )
            .unwrap();
        assert!(matches!(shell, HostToolCall::ShellExec(_)));
        let positional = h
            .pipeline
            .decode_call(
                "fs.read",
                &[serde_json::json!({"path": "a.txt"})],
                &BTreeMap::new(),
            )
            .unwrap_err();
        assert!(
            positional.to_string().contains("keyword arguments only"),
            "single dict argument is rejected: {positional}"
        );
        let unknown = h
            .pipeline
            .decode_call(
                "fs.read",
                &[],
                &BTreeMap::from([("bogus".to_owned(), serde_json::json!(1))]),
            )
            .unwrap_err();
        assert!(unknown.to_string().contains("unexpected keyword argument"));
        let missing = h
            .pipeline
            .decode_call("fs.read", &[], &BTreeMap::new())
            .unwrap_err();
        assert!(
            missing
                .to_string()
                .contains("missing required keyword argument")
        );
        let unknown_tool = h
            .pipeline
            .decode_call("bogus.tool", &[], &BTreeMap::new())
            .unwrap_err();
        assert!(unknown_tool.to_string().contains("unknown tool"));
    }

    #[tokio::test]
    async fn denied_call_never_executes_and_is_logged_atomically() {
        let h = harness(PermissionMode::ReadOnly, vec![], SecretRedactor::empty());
        let call = HostToolCall::FsWrite(FsWriteArgs {
            path: "blocked.txt".to_owned(),
            content: "nope".to_owned(),
            expected_sha256: None,
        });
        let result = h.pipeline.invoke(call_id(), call, CancelToken::new()).await;
        let error = result.unwrap_err();
        assert!(matches!(error, ToolError::PermissionDenied { .. }));
        assert_eq!(error.to_wire_record().code, ToolErrorCode::PermissionDenied);
        assert_eq!(h.fs.call_count(), 0, "denied call never reaches handler");
        assert!(
            !h.workspace.path().join("blocked.txt").exists(),
            "denied call has no side effects"
        );
        let batches = h.sink.batches();
        assert_eq!(batches.len(), 1, "one atomic batch is logged");
        assert_eq!(batches[0].len(), 2, "tool/call and tool/result together");
        assert!(matches!(batches[0][0], SessionEvent::ToolCall { .. }));
        match &batches[0][0] {
            SessionEvent::ToolCall {
                call_id: logged_call_id,
                turn_id: logged_turn_id,
                step_id: logged_step_id,
                payload:
                    ToolCallPayload::HostTool {
                        parent_call_id: logged_parent,
                        ..
                    },
            } => {
                assert_eq!(logged_call_id, &call_id());
                assert_eq!(*logged_turn_id, turn_id());
                assert_eq!(*logged_step_id, step_id());
                assert_eq!(logged_parent, &parent_call_id());
            }
            other => panic!("unexpected event: {other:?}"),
        }
        match &batches[0][1] {
            SessionEvent::ToolResult { outcome, .. } => {
                assert!(matches!(
                    outcome,
                    ToolOutcome::Err(ToolError::PermissionDenied { .. })
                ));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn approval_once_session_grant_exact_match_and_mode_clear() {
        let h = harness(
            PermissionMode::WorkspaceWrite,
            vec![
                ApprovalOutcome::Decided(ApprovalDecision::Once),
                ApprovalOutcome::Decided(ApprovalDecision::Session),
            ],
            SecretRedactor::empty(),
        );
        let first = h
            .pipeline
            .invoke(call_id(), shell_call("printf hi"), CancelToken::new())
            .await
            .unwrap();
        match first {
            HostToolOutput::ShellExec(output) => {
                assert_eq!(output.stdout, "hi");
                assert_eq!(output.exit_code, Some(0));
            }
            other => panic!("unexpected output: {other:?}"),
        }
        assert_eq!(h.clock.pauses(), 1, "approval pauses the program clock");
        assert_eq!(h.approvals.prompts().len(), 1);
        assert_eq!(h.pipeline.grant_count(), 0, "allow once stores no grant");
        let batches = h.sink.batches();
        assert_eq!(batches.len(), 3);
        assert!(matches!(
            batches[0][0],
            SessionEvent::ApprovalRequested { .. }
        ));
        match &batches[1][0] {
            SessionEvent::ApprovalDecided {
                decision,
                decided_by,
                ..
            } => {
                assert_eq!(*decision, ApprovalDecision::Once);
                assert_eq!(*decided_by, ApprovalActor::User);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(batches[2].len(), 2);
        assert!(matches!(batches[2][0], SessionEvent::ToolCall { .. }));
        assert!(matches!(batches[2][1], SessionEvent::ToolResult { .. }));

        let second = h
            .pipeline
            .invoke(call_id(), shell_call("printf hi"), CancelToken::new())
            .await
            .unwrap();
        assert!(matches!(second, HostToolOutput::ShellExec(_)));
        assert_eq!(h.clock.pauses(), 2, "second call re-prompts");
        assert_eq!(h.approvals.prompts().len(), 2);
        assert_eq!(
            h.pipeline.grant_count(),
            1,
            "allow for session stores a grant"
        );
        match &h.sink.batches()[4][0] {
            SessionEvent::ApprovalDecided { decision, .. } => {
                assert_eq!(*decision, ApprovalDecision::Session);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let third = h
            .pipeline
            .invoke(call_id(), shell_call("printf hi"), CancelToken::new())
            .await
            .unwrap();
        assert!(matches!(third, HostToolOutput::ShellExec(_)));
        assert_eq!(h.clock.pauses(), 2, "grant skips approval and pause");
        assert_eq!(h.approvals.prompts().len(), 2, "grant matches exact call");
        assert_eq!(h.sink.batches().len(), 7, "no approval events on grant hit");

        let denied = h
            .pipeline
            .invoke(
                call_id(),
                shell_call("touch denied-marker"),
                CancelToken::new(),
            )
            .await
            .unwrap_err();
        assert!(matches!(denied, ToolError::ApprovalDenied { .. }));
        assert_eq!(h.clock.pauses(), 3, "different command re-prompts");
        assert_eq!(h.approvals.prompts().len(), 3);
        assert!(
            !h.workspace.path().join("denied-marker").exists(),
            "approval denial never executes the command"
        );
        let last = h.sink.batches();
        let denied_batch = last.last().unwrap();
        assert_eq!(denied_batch.len(), 2);
        assert!(matches!(
            denied_batch[1],
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Err(ToolError::ApprovalDenied { .. }),
                ..
            }
        ));

        h.pipeline.set_permission_mode(PermissionMode::ReadOnly);
        assert_eq!(h.pipeline.grant_count(), 0, "mode change clears grants");
        let after_mode_change = h
            .pipeline
            .invoke(call_id(), shell_call("printf hi"), CancelToken::new())
            .await
            .unwrap_err();
        assert!(matches!(
            after_mode_change,
            ToolError::PermissionDenied { .. }
        ));
        assert_eq!(h.clock.pauses(), 3, "denied call does not ask");
    }

    #[tokio::test]
    async fn approval_cancel_settles_cancelled_without_execution() {
        let workspace = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let fs = Arc::new(FakeFs::new());
        let sink = Arc::new(RecordingSink::default());
        let approvals = Arc::new(MockApprovals::blocking());
        let clock = Arc::new(MockClock::default());
        let policy =
            PolicyEngine::with_protected_paths(workspace.path(), Vec::<PathBuf>::new()).unwrap();
        let pipeline = ToolPipeline::new(ToolPipelineConfig {
            session_id: session_id(),
            policy,
            redactor: SecretRedactor::empty(),
            sessions_root: root.path().to_path_buf(),
            budget: ContextBudget::default(),
            fs,
            sink: shared_sink(&sink),
            approvals,
            permission_mode: PermissionMode::WorkspaceWrite,
        })
        .with_clock(shared_clock(&clock));
        pipeline.set_step_context(step_context());
        let cancel = CancelToken::new();
        let cancel_task = cancel.clone();
        let canceller = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            cancel_task.cancel();
        });
        let result = pipeline
            .invoke(call_id(), shell_call("touch cancelled-marker"), cancel)
            .await;
        canceller.await.unwrap();
        assert!(matches!(result, Err(ToolError::Cancelled)));
        assert!(
            !workspace.path().join("cancelled-marker").exists(),
            "cancelled approval never executes"
        );
        assert_eq!(clock.pauses(), 1);
        let batches = sink.batches();
        assert_eq!(batches.len(), 3);
        assert!(matches!(
            batches[0][0],
            SessionEvent::ApprovalRequested { .. }
        ));
        match &batches[1][0] {
            SessionEvent::ApprovalDecided {
                decision,
                decided_by,
                ..
            } => {
                assert_eq!(*decision, ApprovalDecision::Deny);
                assert_eq!(*decided_by, ApprovalActor::Cancelled);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(matches!(
            batches[2][1],
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Err(ToolError::Cancelled),
                ..
            }
        ));
    }

    #[tokio::test]
    async fn forced_drop_during_approval_appends_cancelled_decision_and_pair_once() {
        let workspace = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let fs = Arc::new(FakeFs::new());
        let sink = Arc::new(RecordingSink::default());
        let approvals = Arc::new(MockApprovals::blocking());
        let clock = Arc::new(MockClock::default());
        let policy =
            PolicyEngine::with_protected_paths(workspace.path(), Vec::<PathBuf>::new()).unwrap();
        let pipeline = ToolPipeline::new(ToolPipelineConfig {
            session_id: session_id(),
            policy,
            redactor: SecretRedactor::empty(),
            sessions_root: root.path().to_path_buf(),
            budget: ContextBudget::default(),
            fs,
            sink: shared_sink(&sink),
            approvals,
            permission_mode: PermissionMode::WorkspaceWrite,
        })
        .with_clock(shared_clock(&clock));
        pipeline.set_step_context(step_context());
        let timed = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            pipeline.invoke(
                call_id(),
                shell_call("touch dropped-marker"),
                CancelToken::new(),
            ),
        )
        .await;
        assert!(
            timed.is_err(),
            "blocking approval must time out and drop the binding future"
        );
        assert!(
            !workspace.path().join("dropped-marker").exists(),
            "forced drop never executes the shell handler"
        );
        assert_eq!(clock.pauses(), 1, "approval wait paused the clock once");
        let batches = sink.batches();
        assert_eq!(
            batches.len(),
            3,
            "forced drop appends request, decision, and one call/result pair"
        );
        assert!(matches!(
            batches[0][0],
            SessionEvent::ApprovalRequested { .. }
        ));
        match &batches[1][0] {
            SessionEvent::ApprovalDecided {
                decision,
                decided_by,
                ..
            } => {
                assert_eq!(*decision, ApprovalDecision::Deny);
                assert_eq!(*decided_by, ApprovalActor::Cancelled);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(
            batches[2].len(),
            2,
            "tool/call and tool/result stay one atomic batch"
        );
        assert!(matches!(batches[2][0], SessionEvent::ToolCall { .. }));
        assert!(matches!(
            batches[2][1],
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Err(ToolError::Cancelled),
                ..
            }
        ));
    }

    #[tokio::test]
    async fn dropped_unpolled_binding_future_still_settles_cancelled_pair_once() {
        let h = harness(
            PermissionMode::DangerFullAccess,
            vec![],
            SecretRedactor::empty(),
        );
        let future = h.pipeline.invoke(
            call_id(),
            shell_call("touch dropped-marker"),
            CancelToken::new(),
        );
        drop(future);
        assert_eq!(
            h.fs.call_count(),
            0,
            "never-polled call never reaches the handler"
        );
        assert!(
            !h.workspace.path().join("dropped-marker").exists(),
            "never-polled call has no side effects"
        );
        let batches = h.sink.batches();
        assert_eq!(batches.len(), 1, "exactly one call/result batch");
        assert_eq!(batches[0].len(), 2, "pair is atomic");
        assert!(matches!(batches[0][0], SessionEvent::ToolCall { .. }));
        assert!(matches!(
            batches[0][1],
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Err(ToolError::Cancelled),
                ..
            }
        ));
    }

    #[tokio::test]
    async fn typed_validation_errors_are_logged_before_execution() {
        let h = harness(
            PermissionMode::DangerFullAccess,
            vec![],
            SecretRedactor::empty(),
        );
        let invalid_timeout = HostToolCall::ShellExec(ShellExecArgs {
            command: "touch invalid-marker".to_owned(),
            cwd: None,
            timeout_ms: Some(600_001),
        });
        let result = h
            .pipeline
            .invoke(call_id(), invalid_timeout, CancelToken::new())
            .await;
        assert!(matches!(result, Err(ToolError::Validation { .. })));
        assert!(
            !h.workspace.path().join("invalid-marker").exists(),
            "validation failure never executes"
        );
        let batches = h.sink.batches();
        assert_eq!(batches.len(), 1);
        assert!(matches!(
            batches[0][1],
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Err(ToolError::Validation { .. }),
                ..
            }
        ));
        let invalid_recall = HostToolCall::ContextRecall(ContextRecallArgs {
            block_id: BlockId::new(0),
            offset: None,
            limit: Some(99_999),
        });
        let recall_result = h
            .pipeline
            .invoke(call_id(), invalid_recall, CancelToken::new())
            .await;
        assert!(matches!(recall_result, Err(ToolError::Validation { .. })));
        let unavailable_compact = h
            .pipeline
            .invoke(
                call_id(),
                HostToolCall::ContextCompact(ContextCompactArgs {
                    ranges: None,
                    drop_images_before: None,
                }),
                CancelToken::new(),
            )
            .await;
        assert!(matches!(
            unavailable_compact,
            Err(ToolError::Validation { .. })
        ));
    }

    #[tokio::test]
    async fn one_redaction_pass_scrubs_results_errors_and_logged_events() {
        let redactor = SecretRedactor::new(["pipeline-canary"]).unwrap();
        let h = harness(PermissionMode::DangerFullAccess, vec![], redactor);
        let result = h
            .pipeline
            .invoke(
                call_id(),
                shell_call("printf pipeline-canary"),
                CancelToken::new(),
            )
            .await
            .unwrap();
        match &result {
            HostToolOutput::ShellExec(output) => {
                assert_eq!(output.stdout, "[REDACTED]");
                assert!(!output.stdout.contains("pipeline-canary"));
            }
            other => panic!("unexpected output: {other:?}"),
        }
        let logged = serde_json::to_string(&h.sink.events()).unwrap();
        assert!(
            !logged.contains("pipeline-canary"),
            "logged call arguments and results are redacted"
        );
        assert!(logged.contains("[REDACTED]"), "redaction marker is logged");

        let failing_redactor = SecretRedactor::new(["error-canary"]).unwrap();
        let failing_fs = Arc::new(FakeFs::failing("boom error-canary"));
        let root = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let sink = Arc::new(RecordingSink::default());
        let policy =
            PolicyEngine::with_protected_paths(workspace.path(), Vec::<PathBuf>::new()).unwrap();
        let pipeline = ToolPipeline::new(ToolPipelineConfig {
            session_id: session_id(),
            policy,
            redactor: failing_redactor,
            sessions_root: root.path().to_path_buf(),
            budget: ContextBudget::default(),
            fs: failing_fs,
            sink: shared_sink(&sink),
            approvals: Arc::new(MockApprovals::new(vec![])),
            permission_mode: PermissionMode::DangerFullAccess,
        });
        pipeline.set_step_context(step_context());
        let error = pipeline
            .invoke(
                call_id(),
                HostToolCall::FsRead(FsReadArgs {
                    path: "x".to_owned(),
                    offset: None,
                    limit: None,
                }),
                CancelToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "boom [REDACTED]");
        let logged_errors = serde_json::to_string(&sink.events()).unwrap();
        assert!(!logged_errors.contains("error-canary"));
    }

    #[tokio::test]
    async fn approval_prompt_and_log_redact_secrets() {
        let redactor = SecretRedactor::new(["prompt-canary"]).unwrap();
        let h = harness(
            PermissionMode::WorkspaceWrite,
            vec![ApprovalOutcome::Decided(ApprovalDecision::Once)],
            redactor,
        );
        let result = h
            .pipeline
            .invoke(
                call_id(),
                shell_call("printf prompt-canary"),
                CancelToken::new(),
            )
            .await
            .unwrap();
        match &result {
            HostToolOutput::ShellExec(output) => {
                assert_eq!(output.stdout, "[REDACTED]");
            }
            other => panic!("unexpected output: {other:?}"),
        }
        let prompts = h.approvals.prompts();
        assert_eq!(prompts.len(), 1);
        match &prompts[0].call {
            HostToolCall::ShellExec(args) => {
                assert_eq!(
                    args.command, "printf [REDACTED]",
                    "approval card is sanitized of secrets"
                );
            }
            other => panic!("unexpected prompt call: {other:?}"),
        }
        let logged = serde_json::to_string(&h.sink.events()).unwrap();
        assert!(
            !logged.contains("prompt-canary"),
            "log is sanitized of secrets"
        );
    }

    #[tokio::test]
    async fn context_tools_run_through_pipeline_with_real_session_log() {
        let workspace = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let dir = SessionDir::for_session(root.path(), &session_id());
        dir.ensure_layout().unwrap();
        let log = JsonlLog::for_session(&dir);
        let header: SessionHeader = serde_json::from_value(serde_json::json!({
            "kind": "header",
            "format": 1,
            "session_id": session_id().to_string(),
            "created_at": "2026-01-02T03:04:05.006Z",
            "workspace": workspace.path().to_string_lossy(),
            "app_version": "0.0.0",
        }))
        .unwrap();
        log.create(&header).unwrap();
        let initial = vec![
            SessionEvent::AssistantMessage {
                turn_id: turn_id(),
                step_id: step_id(),
                content: vec![AssistantPart::Text {
                    text: "hello from log".to_owned(),
                }],
                provider_items: vec![],
                finish_reason: None,
            },
            SessionEvent::BlockCompleted {
                block_id: BlockId::new(0),
                first_seq: Seq(0),
                last_seq: Seq(0),
                chars: 14,
                tool_results: 0,
                tools: BTreeMap::new(),
                preview: "hello from log".to_owned(),
            },
        ];
        let envelopes: Vec<EventEnvelope> = initial
            .into_iter()
            .enumerate()
            .map(|(index, event)| {
                let mut value = serde_json::to_value(&event).unwrap();
                let map = value.as_object_mut().unwrap();
                map.insert("seq".to_owned(), serde_json::json!(index as u64));
                map.insert(
                    "ts".to_owned(),
                    serde_json::json!("2026-01-02T03:04:05.006Z"),
                );
                serde_json::from_value(value).unwrap()
            })
            .collect();
        log.append_batch(&envelopes).unwrap();
        let sink = Arc::new(FileSink::open(JsonlLog::for_session(&dir)));
        let policy =
            PolicyEngine::with_protected_paths(workspace.path(), Vec::<PathBuf>::new()).unwrap();
        let pipeline = ToolPipeline::new(ToolPipelineConfig {
            session_id: session_id(),
            policy,
            redactor: SecretRedactor::empty(),
            sessions_root: root.path().to_path_buf(),
            budget: ContextBudget::default(),
            fs: Arc::new(FakeFs::new()),
            sink,
            approvals: Arc::new(MockApprovals::new(vec![])),
            permission_mode: PermissionMode::ReadOnly,
        });
        pipeline.set_step_context(step_context());
        let recall = pipeline
            .invoke(
                CallId::try_new("call_recall".to_owned()).unwrap(),
                HostToolCall::ContextRecall(ContextRecallArgs {
                    block_id: BlockId::new(0),
                    offset: None,
                    limit: None,
                }),
                CancelToken::new(),
            )
            .await
            .unwrap();
        match recall {
            HostToolOutput::ContextRecall(output) => {
                assert_eq!(output.text, "hello from log");
                assert_eq!(output.total_chars, 14);
            }
            other => panic!("unexpected output: {other:?}"),
        }
        let stats = pipeline
            .invoke(
                CallId::try_new("call_stats".to_owned()).unwrap(),
                HostToolCall::ContextStats(ContextStatsArgs::default()),
                CancelToken::new(),
            )
            .await
            .unwrap();
        match stats {
            HostToolOutput::ContextStats(stats) => {
                assert_eq!(stats.effective_input_tokens, 869_952);
                assert_eq!(stats.compactable.count, 1);
                assert_eq!(stats.compactable.from(), Some(BlockId::new(0)));
            }
            other => panic!("unexpected output: {other:?}"),
        }
        let prefix = log.read_valid_prefix().unwrap();
        assert_eq!(prefix.events.len(), 6, "two calls logged atomically");
        assert!(matches!(
            prefix.events[2].event,
            SessionEvent::ToolCall { .. }
        ));
        assert!(matches!(
            prefix.events[3].event,
            SessionEvent::ToolResult { .. }
        ));
        assert!(matches!(
            prefix.events[4].event,
            SessionEvent::ToolCall { .. }
        ));
        assert!(matches!(
            prefix.events[5].event,
            SessionEvent::ToolResult { .. }
        ));
    }

    #[tokio::test]
    async fn tool_executor_runs_policy_without_event_logging() {
        let h = harness(PermissionMode::ReadOnly, vec![], SecretRedactor::empty());
        let ctx = h.pipeline.tool_context();
        let allowed = ToolExecutor::execute(
            &h.pipeline,
            &ctx,
            HostToolCall::FsRead(FsReadArgs {
                path: "file.txt".to_owned(),
                offset: None,
                limit: None,
            }),
            CancelToken::new(),
        )
        .await
        .unwrap();
        assert!(matches!(allowed, HostToolOutput::FsRead(_)));
        assert_eq!(h.fs.call_count(), 1);
        assert!(h.sink.batches().is_empty(), "ToolExecutor emits no events");
        let denied = ToolExecutor::execute(
            &h.pipeline,
            &ctx,
            HostToolCall::FsWrite(FsWriteArgs {
                path: "blocked.txt".to_owned(),
                content: "nope".to_owned(),
                expected_sha256: None,
            }),
            CancelToken::new(),
        )
        .await;
        assert!(matches!(denied, Err(ToolError::PermissionDenied { .. })));
        assert_eq!(h.fs.call_count(), 1, "denied ToolExecutor call never runs");
    }

    #[tokio::test]
    async fn binding_host_requires_an_active_step_context() {
        let h = harness(
            PermissionMode::DangerFullAccess,
            vec![],
            SecretRedactor::empty(),
        );
        h.pipeline.clear_step_context();
        let result = h
            .pipeline
            .invoke(
                call_id(),
                HostToolCall::FsRead(FsReadArgs {
                    path: "file.txt".to_owned(),
                    offset: None,
                    limit: None,
                }),
                CancelToken::new(),
            )
            .await;
        assert!(matches!(result, Err(ToolError::Io { .. })));
        assert_eq!(
            h.fs.call_count(),
            0,
            "no handler ran without a step context"
        );
        assert!(h.sink.batches().is_empty(), "no events were emitted");
    }

    #[tokio::test]
    async fn context_compact_delegates_to_the_injected_handler() {
        struct StubCompactor;
        impl CompactionHandler for StubCompactor {
            fn compact(
                &self,
                _ctx: &ToolContext,
                _args: ContextCompactArgs,
            ) -> Result<ContextStats, ToolError> {
                Ok(ContextStats {
                    last_input_tokens: None,
                    last_cached_input_tokens: None,
                    protected_user_seq: None,
                    context_window: NonZeroU64::new(1_000_000).unwrap(),
                    output_limit_tokens: NonZeroU64::new(128_000).unwrap(),
                    effective_input_tokens: 869_952,
                    reminder_ratio: harutal_core::compaction::Ratio::try_new(0.4).unwrap(),
                    hard_push_ratio: harutal_core::compaction::Ratio::try_new(0.5).unwrap(),
                    enforce_ratio: harutal_core::compaction::Ratio::try_new(0.6).unwrap(),
                    complete_ratio: harutal_core::compaction::Ratio::try_new(0.8).unwrap(),
                    tier_thresholds: None,
                    images: harutal_core::compaction::ImageAggregate::default(),
                    compactable: harutal_core::compaction::CompactableAggregate::default(),
                    summaries: harutal_core::compaction::SummaryAggregate::default(),
                    range: Some(RangeStats {
                        from: BlockId::new(0),
                        to: BlockId::new(0),
                        chars: 0,
                        tool_results: 0,
                        blocks_total: 0,
                        blocks_offset: 0,
                        truncated: false,
                        blocks: Vec::<BlockStatsRow>::new(),
                        summaries: Vec::new(),
                    }),
                    chars_freed: None,
                })
            }
        }
        let workspace = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let policy =
            PolicyEngine::with_protected_paths(workspace.path(), Vec::<PathBuf>::new()).unwrap();
        let pipeline = ToolPipeline::new(ToolPipelineConfig {
            session_id: session_id(),
            policy,
            redactor: SecretRedactor::empty(),
            sessions_root: root.path().to_path_buf(),
            budget: ContextBudget::default(),
            fs: Arc::new(FakeFs::new()),
            sink: Arc::new(RecordingSink::default()),
            approvals: Arc::new(MockApprovals::new(vec![])),
            permission_mode: PermissionMode::ReadOnly,
        })
        .with_compactor(Arc::new(StubCompactor));
        pipeline.set_step_context(step_context());
        let result = pipeline
            .invoke(
                call_id(),
                HostToolCall::ContextCompact(ContextCompactArgs {
                    ranges: None,
                    drop_images_before: None,
                }),
                CancelToken::new(),
            )
            .await
            .unwrap();
        match result {
            HostToolOutput::ContextCompact(stats) => {
                assert_eq!(stats.effective_input_tokens, 869_952);
                assert!(stats.range.is_some());
            }
            other => panic!("unexpected output: {other:?}"),
        }
    }

    #[test]
    fn approval_ids_are_unique_uuidv7_values() {
        let first = next_approval_id();
        let second = next_approval_id();
        assert_ne!(first, second, "approval ids are unique");
        assert_eq!(first.get_version_num(), 7, "approval ids are UUIDv7");
    }
}
