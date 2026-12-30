//! RLM subagent tools (`agents.query`, `agents.spawn_rlm`, `agents.set_result`) and
//! worktree orchestration (ADR 0049).

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use harutal_config::schema::ConfigV1;
use harutal_config::xdg::XdgRoots;
use harutal_core::content::{AssistantPart, OriginIdentity, UserContentPart};
use harutal_core::error::ToolError;
use harutal_core::events::{EventEnvelope, SessionEvent, SessionHeader, TurnEndReason};
use harutal_core::ids::{
    ModelId, PositiveDuration, ProviderId, QueryId, ReasoningLevel, Seq, SessionId, ToolName,
};
use harutal_core::llm::{
    FinishReason, GenerateRequest, HistoryItem, RequestProtocol, ResponsesRequestState,
    StreamEvent, UsageStats, WireToolMode,
};
use harutal_core::policy::ToolContext;
use harutal_core::subagent::{
    DataPayloadRef, GitBranchName, GitCommitOid, MAX_WORKTREE_DIFF_PATHS, SpawnSeedRequest,
    SubagentDepth, SubagentLineage, SubagentName, SubagentSeed, SubagentStatus, SubagentWorkspace,
    WorkspaceRequest, WorktreeCargoTarget, WorktreeDiffSummary,
};
use harutal_core::tools::{
    AgentsQueryArgs, AgentsQueryOutput, AgentsSetResultArgs, AgentsSetResultOutput,
    AgentsSpawnRlmArgs, AgentsSpawnRlmOutput, FieldSpec, ParamSpec, ToolAnnotations,
    ToolDescriptor, ValueType,
};
use harutal_core::traits::{CancelToken, CodeRuntime, LlmClient};
use harutal_llm::ProviderResolver;
use harutal_store::blobs::{BlobLimits, BlobStore};
use harutal_store::fs::SessionDir;
use harutal_store::jsonl::{JsonlLog, JsonlWriter};
use jiff::Timestamp;
use serde_json::Value;
use tokio::process::Command;
use tokio::sync::{Semaphore, mpsc};

use crate::actor::{
    ActorApprovals, ChildSessionOptions, ForwardedApprovals, SessionActor, SessionActorConfig,
    SessionEventSink, SessionResetSink, SessionRole,
};
use crate::protocol::{SessionCommand, SessionCommandHandler as _, UiEvent};
use crate::redact::{SharedRedactor, redact_data_payload_ref, redact_memory_value};
use crate::tools::pipeline::{EventSink, ProgramClockPause};
use crate::turn_loop::lock;

const LEAF_QUERY_SYSTEM_PROMPT: &str = "You are a focused leaf sub-query assistant. Answer the request directly and concisely from the prompt and any attached context. No tools are available.";

#[expect(
    clippy::expect_used,
    reason = "canonical tool-name literals are non-empty"
)]
fn canonical_tool_name(name: &str) -> ToolName {
    ToolName::try_new(name).expect("canonical tool name literal is non-empty")
}

fn param(name: &str, ty: ValueType, required: bool, description: &str) -> ParamSpec {
    ParamSpec {
        name: name.to_owned(),
        ty,
        required,
        description: description.to_owned(),
    }
}

fn field(name: &str, ty: ValueType, required: bool, description: &str) -> FieldSpec {
    FieldSpec {
        name: name.to_owned(),
        ty,
        required,
        description: description.to_owned(),
    }
}

/// Returns the deterministic RLM subagent tool descriptors (`agents.query`,
/// `agents.spawn_rlm`, `agents.set_result`).
#[must_use]
pub fn descriptors() -> Vec<ToolDescriptor> {
    vec![
        ToolDescriptor {
            name: canonical_tool_name("agents.query"),
            display_name: "agents.query".to_owned(),
            description: "Run a single-shot leaf LLM query without tools or a child session. Safe to fan out concurrently with `asyncio.gather(...)`.".to_owned(),
            params: vec![
                param("prompt", ValueType::Str, true, "Instruction or question for the leaf query."),
                param("context", ValueType::Any, false, "Optional JSON-compatible Python data passed as query context."),
                param("model", ValueType::Str, false, "Optional configured model id override."),
                param("reasoning", ValueType::Str, false, "Optional reasoning effort level override."),
                param("max_output_tokens", ValueType::Int, false, "Optional output token cap for this query."),
            ],
            returns: ValueType::Object {
                name: "AgentQueryResult".to_owned(),
                fields: vec![
                    field("query_id", ValueType::Str, true, "Host-generated query identifier."),
                    field("text", ValueType::Str, true, "Leaf completion text."),
                    field("provider", ValueType::Str, true, "Provider that served the query."),
                    field("model", ValueType::Str, true, "Model that served the query."),
                    field("usage", ValueType::Any, false, "Exact provider-reported token usage, when available."),
                    field("duration_ms", ValueType::Int, true, "Wall-clock duration in milliseconds."),
                ],
            },
            annotations: ToolAnnotations {
                read_only: true,
                destructive: false,
                idempotent: false,
                open_world: true,
            },
            version: "1".to_owned(),
        },
        ToolDescriptor {
            name: canonical_tool_name("agents.spawn_rlm"),
            display_name: "agents.spawn_rlm".to_owned(),
            description: "Spawn or resume a recursive Harutal child session with its own Monty Python worker and tools. Safe to run in parallel with `asyncio.gather(...)`.".to_owned(),
            params: vec![
                param("prompt", ValueType::Str, true, "Task prompt delegated to the child session."),
                param("name", ValueType::Str, false, "Optional roster name (lowercase `[a-z0-9-_]`, 1-32 chars, not `lead` or `all`)."),
                param("context", ValueType::Any, false, "Optional JSON-compatible Python value injected as top-level variable `context` in the child worker without dumping it into the child prompt."),
                param("model", ValueType::Str, false, "Optional configured model id override."),
                param("reasoning", ValueType::Str, false, "Optional reasoning effort level override."),
                param(
                    "workspace",
                    ValueType::Literal(vec!["inherit".to_owned(), "worktree".to_owned()]),
                    false,
                    "Workspace mode: `inherit` (default) shares the caller's tree; `worktree` creates an isolated git worktree and branch.",
                ),
                param("fork", ValueType::Bool, false, "When true, seed the child with the caller's completed-turn history prefix (mutually exclusive with `resume`)."),
                param("board", ValueType::Bool, false, "Whether the child joins the root Swarm Board (default true)."),
                param("resume", ValueType::Str, false, "Existing child `agent_id` from this session tree to resume with a follow-up prompt."),
                param("max_steps", ValueType::Int, false, "Optional maximum step count for this child invocation."),
                param("timeout_ms", ValueType::Int, false, "Optional wall-clock timeout in milliseconds."),
            ],
            returns: ValueType::Object {
                name: "SubagentResult".to_owned(),
                fields: vec![
                    field("agent_id", ValueType::Str, true, "Durable child session id (pass to `resume`)."),
                    field("name", ValueType::Str, true, "Resolved subagent roster name."),
                    field("status", ValueType::Str, true, "Terminal status (`completed`, `max_steps_reached`, `timed_out`, `cancelled`, `failed`, `budget_exhausted`)."),
                    field("text", ValueType::Str, true, "Final assistant text returned by the child."),
                    field("data", ValueType::Any, false, "Structured Python value returned via `tools.agents.set_result`, if set."),
                    field("branch", ValueType::Str, false, "Git branch name when `workspace=\"worktree\"` was used."),
                    field("diff_summary", ValueType::Any, false, "Worktree diff summary (`files_changed`, `insertions`, `deletions`, `paths`)."),
                    field("usage", ValueType::Any, true, "Aggregated exact provider usage across the child invocation."),
                    field("duration_ms", ValueType::Int, true, "Wall-clock duration in milliseconds."),
                ],
            },
            annotations: ToolAnnotations {
                read_only: false,
                destructive: false,
                idempotent: false,
                open_world: true,
            },
            version: "1".to_owned(),
        },
        ToolDescriptor {
            name: canonical_tool_name("agents.set_result"),
            display_name: "agents.set_result".to_owned(),
            description: "Store a structured JSON-compatible Python value returned directly to the parent's `spawn_rlm` result `data` field.".to_owned(),
            params: vec![param(
                "value",
                ValueType::Any,
                true,
                "Any JSON-compatible Python value (`None`, `bool`, `int`, finite `float`, `str`, `list`, `dict` with `str` keys).",
            )],
            returns: ValueType::Object {
                name: "SetResultAck".to_owned(),
                fields: vec![field(
                    "stored",
                    ValueType::Any,
                    true,
                    "Confirmed storage reference (`inline` or `blob`) with exact byte count and shape.",
                )],
            },
            annotations: ToolAnnotations {
                read_only: false,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
            version: "1".to_owned(),
        },
    ]
}

/// Host handler seam for `agents.query`, `agents.spawn_rlm`, and `agents.set_result`.
pub trait AgentToolsHandler: Send + Sync {
    /// Executes one single-shot leaf `agents.query` call.
    fn query<'a>(
        &'a self,
        ctx: &'a ToolContext,
        args: AgentsQueryArgs,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<AgentsQueryOutput, ToolError>> + Send + 'a>>;

    /// Spawns or resumes one recursive `agents.spawn_rlm` child session.
    fn spawn_rlm<'a>(
        &'a self,
        ctx: &'a ToolContext,
        args: AgentsSpawnRlmArgs,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<AgentsSpawnRlmOutput, ToolError>> + Send + 'a>>;

    /// Stores a structured Python result payload for the caller's parent.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError`] when the payload cannot be recorded.
    fn set_result(
        &self,
        ctx: &ToolContext,
        args: AgentsSetResultArgs,
    ) -> Result<AgentsSetResultOutput, ToolError>;
}

/// Shared slot where a child session stores its latest `agents.set_result` payload.
pub(crate) type SubagentResultSlot = Arc<Mutex<Option<DataPayloadRef>>>;

/// Record of one durable child session owned by a root session tree.
#[derive(Debug, Clone)]
struct KnownChild {
    lineage: SubagentLineage,
    workspace_path: PathBuf,
    cargo_target_dir: Option<PathBuf>,
    in_use: bool,
}

/// Shared coordination state for one root session and all of its descendant subagents.
pub(crate) struct SubagentTreeState {
    root_session_id: SessionId,
    root_workspace: PathBuf,
    query_semaphore: Arc<Semaphore>,
    active_children: AtomicU32,
    child_counter: AtomicU32,
    known_children: Mutex<BTreeMap<SessionId, KnownChild>>,
    used_names: Mutex<BTreeSet<SubagentName>>,
}

impl SubagentTreeState {
    /// Creates fresh root tree state bounded by `max_parallel_queries`.
    pub(crate) fn new(
        root_session_id: SessionId,
        root_workspace: PathBuf,
        max_parallel_queries: NonZeroU32,
    ) -> Self {
        let permits = usize::try_from(max_parallel_queries.get()).unwrap_or(16);
        Self {
            root_session_id,
            root_workspace,
            query_semaphore: Arc::new(Semaphore::new(permits)),
            active_children: AtomicU32::new(0),
            child_counter: AtomicU32::new(0),
            known_children: Mutex::new(BTreeMap::new()),
            used_names: Mutex::new(BTreeSet::new()),
        }
    }

    fn try_acquire_child_slot(
        self: &Arc<Self>,
        max_active: NonZeroU32,
    ) -> Result<ActiveChildGuard, ToolError> {
        let limit = max_active.get();
        let mut current = self.active_children.load(Ordering::Acquire);
        loop {
            if current >= limit {
                return Err(ToolError::Validation {
                    message: format!(
                        "active subagent limit reached ({limit}); wait for an active child to settle before spawning another"
                    ),
                });
            }
            match self.active_children.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Ok(ActiveChildGuard {
                        tree: Arc::clone(self),
                    });
                }
                Err(observed) => current = observed,
            }
        }
    }

    fn allocate_name(&self, requested: Option<SubagentName>) -> Result<SubagentName, ToolError> {
        let mut used = lock(&self.used_names);
        if let Some(name) = requested {
            if !used.insert(name.clone()) {
                return Err(ToolError::Validation {
                    message: format!(
                        "subagent name `{name}` is already in use in this session tree"
                    ),
                });
            }
            return Ok(name);
        }
        loop {
            let n = self.child_counter.fetch_add(1, Ordering::Relaxed) + 1;
            let candidate = format!("worker-{n}");
            if let Ok(name) = SubagentName::try_new(candidate)
                && used.insert(name.clone())
            {
                return Ok(name);
            }
        }
    }

    fn release_name(&self, name: &SubagentName) {
        lock(&self.used_names).remove(name);
    }
}

struct ActiveChildGuard {
    tree: Arc<SubagentTreeState>,
}

impl Drop for ActiveChildGuard {
    fn drop(&mut self) {
        self.tree.active_children.fetch_sub(1, Ordering::AcqRel);
    }
}

struct ChildInUseGuard {
    tree: Arc<SubagentTreeState>,
    child_id: SessionId,
}

impl Drop for ChildInUseGuard {
    fn drop(&mut self) {
        if let Some(record) = lock(&self.tree.known_children).get_mut(&self.child_id) {
            record.in_use = false;
        }
    }
}

/// Construction inputs for [`SubagentOrchestrator`].
pub(crate) struct SubagentOrchestratorConfig {
    pub(crate) session_id: SessionId,
    pub(crate) depth: Option<SubagentDepth>,
    pub(crate) workspace: PathBuf,
    pub(crate) cargo_target_dir: Option<PathBuf>,
    pub(crate) xdg: XdgRoots,
    pub(crate) config: ConfigV1,
    pub(crate) worker_binary: PathBuf,
    pub(crate) resolver: Arc<dyn ProviderResolver>,
    pub(crate) llm: Arc<dyn LlmClient>,
    pub(crate) runtime: Arc<dyn CodeRuntime>,
    pub(crate) clock: Arc<dyn ProgramClockPause>,
    pub(crate) sink: Arc<dyn EventSink>,
    pub(crate) log: JsonlLog,
    pub(crate) blobs: Arc<BlobStore>,
    pub(crate) redactor: SharedRedactor,
    pub(crate) tree: Arc<SubagentTreeState>,
    pub(crate) parent_approvals: Arc<ActorApprovals>,
    pub(crate) result_slot: SubagentResultSlot,
}

/// Concrete [`AgentToolsHandler`] executing leaf queries and recursive child `SessionActor`s.
pub(crate) struct SubagentOrchestrator {
    session_id: SessionId,
    depth: Option<SubagentDepth>,
    workspace: PathBuf,
    cargo_target_dir: Option<PathBuf>,
    xdg: XdgRoots,
    config: ConfigV1,
    worker_binary: PathBuf,
    resolver: Arc<dyn ProviderResolver>,
    llm: Arc<dyn LlmClient>,
    runtime: Arc<dyn CodeRuntime>,
    clock: Arc<dyn ProgramClockPause>,
    sink: Arc<dyn EventSink>,
    log: JsonlLog,
    blobs: Arc<BlobStore>,
    redactor: SharedRedactor,
    tree: Arc<SubagentTreeState>,
    parent_approvals: Arc<ActorApprovals>,
    result_slot: SubagentResultSlot,
}

impl SubagentOrchestrator {
    pub(crate) fn new(config: SubagentOrchestratorConfig) -> Self {
        Self {
            session_id: config.session_id,
            depth: config.depth,
            workspace: config.workspace,
            cargo_target_dir: config.cargo_target_dir,
            xdg: config.xdg,
            config: config.config,
            worker_binary: config.worker_binary,
            resolver: config.resolver,
            llm: config.llm,
            runtime: config.runtime,
            clock: config.clock,
            sink: config.sink,
            log: config.log,
            blobs: config.blobs,
            redactor: config.redactor,
            tree: config.tree,
            parent_approvals: config.parent_approvals,
            result_slot: config.result_slot,
        }
    }

    fn resolve_model_route(
        &self,
        model_override: Option<&ModelId>,
        reasoning_override: Option<&ReasoningLevel>,
    ) -> Result<(ProviderId, ModelId, Option<ReasoningLevel>), ToolError> {
        let (provider_id, model_id) = match model_override {
            None => {
                let model =
                    self.config
                        .agent
                        .model
                        .clone()
                        .ok_or_else(|| ToolError::Validation {
                            message: "no model is configured on the parent session".to_owned(),
                        })?;
                (self.config.agent.provider.clone(), model)
            }
            Some(requested) => {
                let on_caller_provider = self.config.agent.model.as_ref() == Some(requested)
                    || self
                        .config
                        .providers
                        .get(&self.config.agent.provider)
                        .is_some_and(|provider| provider.models.contains_key(requested));
                if on_caller_provider {
                    (self.config.agent.provider.clone(), requested.clone())
                } else if let Some((found_provider, _)) = self
                    .config
                    .providers
                    .iter()
                    .find(|(_, provider)| provider.models.contains_key(requested))
                {
                    (found_provider.clone(), requested.clone())
                } else {
                    return Err(ToolError::Validation {
                        message: format!("model `{requested}` is not configured on any provider"),
                    });
                }
            }
        };

        let capabilities = self.resolver.capabilities(&provider_id, &model_id);
        let reasoning_cap = &capabilities.reasoning.value;
        let reasoning = match reasoning_override {
            Some(level) => {
                if !reasoning_cap.supports(level) {
                    return Err(ToolError::Validation {
                        message: format!(
                            "reasoning level `{level}` is not supported by model `{model_id}`"
                        ),
                    });
                }
                Some(level.clone())
            }
            None => {
                if provider_id == self.config.agent.provider
                    && self.config.agent.model.as_ref() == Some(&model_id)
                {
                    self.config.agent.reasoning.clone()
                } else {
                    reasoning_cap.default_level().cloned()
                }
            }
        };
        Ok((provider_id, model_id, reasoning))
    }

    fn hydrate_payload(&self, payload: &DataPayloadRef) -> Result<Value, ToolError> {
        match payload {
            DataPayloadRef::Inline(inline) => Ok(inline.value().clone()),
            DataPayloadRef::Blob { digest, .. } => {
                self.blobs
                    .read_data_value(digest)
                    .map_err(|error| ToolError::Io {
                        message: format!("failed to load data blob {digest}: {error}"),
                    })
            }
        }
    }

    async fn execute_query(
        &self,
        args: AgentsQueryArgs,
        cancel: CancelToken,
    ) -> Result<AgentsQueryOutput, ToolError> {
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let permit = {
            let acquire = Arc::clone(&self.tree.query_semaphore).acquire_owned();
            let cancelled = cancel.cancelled();
            tokio::pin!(cancelled);
            tokio::select! {
                biased;
                () = &mut cancelled => return Err(ToolError::Cancelled),
                permit = acquire => permit.map_err(|_closed| ToolError::Cancelled)?,
            }
        };
        let _permit = permit;
        let started = Instant::now();
        let query_id = next_query_id();
        let (provider_id, model_id, reasoning) =
            self.resolve_model_route(args.model.as_ref(), args.reasoning.as_ref())?;
        let provider =
            self.config
                .providers
                .get(&provider_id)
                .ok_or_else(|| ToolError::Validation {
                    message: format!("provider `{provider_id}` is not configured"),
                })?;
        let capabilities = self.resolver.capabilities(&provider_id, &model_id);
        let default_output =
            capabilities.effective_output_limit(self.config.agent.output_limit_tokens);
        let output_limit = match args.max_output_tokens {
            Some(requested) => {
                let capped = requested
                    .get()
                    .min(capabilities.max_output_tokens.value.get());
                NonZeroU64::new(capped).unwrap_or(default_output)
            }
            None => default_output,
        };
        let protocol = match provider.api {
            harutal_core::ids::ApiProtocol::ChatCompletions => RequestProtocol::ChatCompletions,
            harutal_core::ids::ApiProtocol::Responses => RequestProtocol::Responses {
                state: ResponsesRequestState::Stateless,
            },
        };
        let prompt_sha256 =
            harutal_core::ids::Sha256Digest::from_bytes(LEAF_QUERY_SYSTEM_PROMPT.as_bytes());
        let origin = OriginIdentity {
            provider: provider_id.clone(),
            base_url: provider.base_url.clone(),
            model: model_id.clone(),
            api: provider.api,
            prompt_sha256,
            sdk_sha256: prompt_sha256,
        };

        let mut user_text = args.prompt.clone();
        if let Some(context_ref) = &args.context {
            let value = self.hydrate_payload(context_ref)?;
            let serialized = serde_json::to_string(&value).map_err(|error| ToolError::Io {
                message: format!("failed to serialize query context: {error}"),
            })?;
            user_text.push_str("\n\n<context>\n");
            user_text.push_str(&serialized);
            user_text.push_str("\n</context>");
        }
        {
            let redactor = lock(&self.redactor);
            redactor.redact_in_place(&mut user_text);
        }

        let request = GenerateRequest {
            origin,
            protocol,
            system: LEAF_QUERY_SYSTEM_PROMPT.to_owned(),
            history: vec![HistoryItem::User {
                content: vec![UserContentPart::Text { text: user_text }],
            }],
            tool_mode: WireToolMode::None,
            reasoning: reasoning.clone(),
            output_limit,
            prompt_cache_key: None,
            session_id: Some(self.session_id),
        };

        let query_cancel = cancel.child();
        let mut stream = self
            .llm
            .stream(request, self.blobs.as_ref(), query_cancel.clone());
        let mut text = String::new();
        let mut usage: Option<UsageStats> = None;
        let mut finish_reason: Option<FinishReason> = None;
        loop {
            let next = {
                let cancelled = cancel.cancelled();
                tokio::pin!(cancelled);
                tokio::select! {
                    biased;
                    () = &mut cancelled => {
                        query_cancel.cancel();
                        return Err(ToolError::Cancelled);
                    }
                    item = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)) => item,
                }
            };
            match next {
                None => break,
                Some(StreamEvent::TextDelta(delta)) => text.push_str(&delta),
                Some(StreamEvent::Usage(stats)) => usage = Some(stats),
                Some(StreamEvent::Completed {
                    finish_reason: reason,
                    ..
                }) => {
                    finish_reason = Some(reason);
                    break;
                }
                Some(StreamEvent::Failed(error)) => {
                    if error.kind == harutal_core::llm::ProviderErrorKind::Cancelled
                        || cancel.is_cancelled()
                    {
                        return Err(ToolError::Cancelled);
                    }
                    return Err(ToolError::Io {
                        message: format!("agents.query provider error: {}", error.message),
                    });
                }
                Some(_) => {}
            }
        }
        {
            let redactor = lock(&self.redactor);
            redactor.redact_in_place(&mut text);
        }
        let duration = started.elapsed();
        self.sink.append_batch(&[SessionEvent::AgentQuery {
            query_id,
            provider: provider_id.clone(),
            model: model_id.clone(),
            reasoning,
            usage,
            duration,
            finish_reason,
            context_ref: args.context,
        }])?;
        Ok(AgentsQueryOutput {
            query_id,
            text,
            provider: provider_id,
            model: model_id,
            usage,
            duration,
        })
    }

    async fn execute_spawn_rlm(
        &self,
        ctx: &ToolContext,
        args: AgentsSpawnRlmArgs,
        cancel: CancelToken,
    ) -> Result<AgentsSpawnRlmOutput, ToolError> {
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let next_depth = match args.seed {
            SpawnSeedRequest::Resume { .. } => None,
            SpawnSeedRequest::Fresh | SpawnSeedRequest::Fork => {
                let candidate = SubagentDepth::next_from(self.depth).map_err(|error| {
                    ToolError::Validation {
                        message: error.to_string(),
                    }
                })?;
                let max_depth = self.config.limits.subagent_max_depth.get();
                if candidate.get() > max_depth {
                    return Err(ToolError::Validation {
                        message: format!(
                            "subagent depth limit reached (depth {} exceeds max depth {max_depth})",
                            candidate.get()
                        ),
                    });
                }
                Some(candidate)
            }
        };
        let (provider_id, model_id, reasoning) =
            self.resolve_model_route(args.model.as_ref(), args.reasoning.as_ref())?;
        let active_guard = self
            .tree
            .try_acquire_child_slot(self.config.limits.subagent_max_active)?;

        let started = Instant::now();
        let hydrated_context = match &args.context {
            Some(payload) => {
                let mut value = self.hydrate_payload(payload)?;
                let redactor = lock(&self.redactor);
                redact_memory_value(&redactor, &mut value);
                Some(value)
            }
            None => None,
        };

        let (
            child_session_id,
            child_lineage,
            child_workspace_path,
            child_cargo_target_dir,
            seed,
            fork_events,
            _in_use_guard,
        ) = match args.seed {
            SpawnSeedRequest::Resume {
                child_session_id: resume_id,
            } => {
                let mut known = lock(&self.tree.known_children);
                let Some(record) = known.get_mut(&resume_id) else {
                    return Err(ToolError::Validation {
                        message: format!(
                            "cannot resume `{resume_id}`: unknown child session in this session tree"
                        ),
                    });
                };
                if record.in_use {
                    return Err(ToolError::Validation {
                        message: format!(
                            "cannot resume `{resume_id}`: child session is currently active"
                        ),
                    });
                }
                record.in_use = true;
                let lineage = record.lineage.clone();
                let workspace_path = record.workspace_path.clone();
                let cargo_target_dir = record.cargo_target_dir.clone();
                drop(known);
                let guard = ChildInUseGuard {
                    tree: Arc::clone(&self.tree),
                    child_id: resume_id,
                };
                (
                    resume_id,
                    lineage,
                    workspace_path,
                    cargo_target_dir,
                    SubagentSeed::Resume {
                        child_session_id: resume_id,
                    },
                    Vec::new(),
                    guard,
                )
            }
            SpawnSeedRequest::Fresh | SpawnSeedRequest::Fork => {
                let depth = next_depth.unwrap_or(SubagentDepth::new(NonZeroU32::MIN));
                // Collect forked parent prefix BEFORE creating any git worktree so a log read
                // error never leaves an orphan worktree or branch on disk.
                let (seed, fork_events) = match args.seed {
                    SpawnSeedRequest::Fork => {
                        let (parent_seq, events) = self.collect_fork_prefix()?;
                        (SubagentSeed::Fork { parent_seq }, events)
                    }
                    SpawnSeedRequest::Fresh | SpawnSeedRequest::Resume { .. } => {
                        (SubagentSeed::Fresh, Vec::new())
                    }
                };
                let name = self.tree.allocate_name(args.name.clone())?;
                let child_session_id = next_session_id();
                let workspace_setup = match args.workspace {
                    WorkspaceRequest::Inherit => Ok((
                        SubagentWorkspace::Inherit,
                        self.workspace.clone(),
                        self.cargo_target_dir.clone(),
                    )),
                    WorkspaceRequest::Worktree => {
                        create_git_worktree(
                            &self.tree.root_workspace,
                            &self.xdg,
                            self.tree.root_session_id,
                            child_session_id,
                            &name,
                            self.config.limits.worktree_cargo_target,
                        )
                        .await
                    }
                };
                let (subagent_workspace, workspace_path, cargo_target_dir) = match workspace_setup {
                    Ok(setup) => setup,
                    Err(error) => {
                        self.tree.release_name(&name);
                        return Err(error);
                    }
                };
                let lineage = SubagentLineage {
                    root_session_id: self.tree.root_session_id,
                    parent_session_id: self.session_id,
                    depth,
                    name,
                    workspace: subagent_workspace,
                    board: args.board,
                };
                lock(&self.tree.known_children).insert(
                    child_session_id,
                    KnownChild {
                        lineage: lineage.clone(),
                        workspace_path: workspace_path.clone(),
                        cargo_target_dir: cargo_target_dir.clone(),
                        in_use: true,
                    },
                );
                let guard = ChildInUseGuard {
                    tree: Arc::clone(&self.tree),
                    child_id: child_session_id,
                };
                (
                    child_session_id,
                    lineage,
                    workspace_path,
                    cargo_target_dir,
                    seed,
                    fork_events,
                    guard,
                )
            }
        };

        let mut child_config = self.config.clone();
        child_config.agent.provider = provider_id.clone();
        child_config.agent.model = Some(model_id.clone());
        child_config.agent.reasoning = reasoning.clone();
        child_config.agent.max_steps_per_turn = args
            .max_steps
            .unwrap_or(self.config.limits.subagent_default_max_steps);
        // Never allow a child to escalate above the caller's active permission mode.
        child_config.permissions.mode = ctx.permission_mode;

        let child_dir = SessionDir::for_session(&self.xdg.sessions_dir(), &child_session_id);
        child_dir.ensure_layout().map_err(|error| ToolError::Io {
            message: format!("failed to create child session directory: {error}"),
        })?;
        let child_log = JsonlLog::for_session(&child_dir);
        let events_before_count = if child_log.path().exists() {
            child_log
                .read_active_prefix()
                .map(|prefix| prefix.events.len())
                .unwrap_or(0)
        } else {
            let header = SessionHeader::new(
                child_session_id,
                Timestamp::now(),
                child_workspace_path.clone(),
                env!("CARGO_PKG_VERSION"),
            )
            .with_lineage(Some(child_lineage.clone()));
            child_log.create(&header).map_err(|error| ToolError::Io {
                message: format!("failed to create child session header: {error}"),
            })?;
            0
        };

        // Ensure any blob-backed context is also present in the child's own BlobStore.
        if let Some(value) = &hydrated_context {
            let child_blobs = BlobStore::with_limits(
                child_dir.clone(),
                BlobLimits {
                    max_image_bytes: child_config.limits.max_image_bytes,
                    max_pixels: BlobLimits::default().max_pixels,
                },
            );
            let _stored = child_blobs
                .store_data_payload(value.clone(), child_config.limits.subagent_max_data_bytes)
                .map_err(|error| ToolError::Io {
                    message: format!("failed to store child context payload: {error}"),
                })?;
        }

        self.sink.append_batch(&[SessionEvent::SubagentSpawned {
            child_session_id,
            lineage: child_lineage.clone(),
            provider: provider_id,
            model: model_id,
            reasoning,
            seed,
            context_ref: args.context.clone(),
        }])?;

        let child_sink: Arc<dyn EventSink> = Arc::new(SessionEventSink::new(child_log.clone()));
        let child_reset_sink = Arc::new(SessionResetSink::new(
            child_session_id,
            Arc::clone(&child_sink),
        ));
        let child_cancel = cancel.child();
        let child_result_slot: SubagentResultSlot = Arc::new(Mutex::new(None));

        let mut child_actor = SessionActor::new_with_role(
            SessionActorConfig {
                session_id: child_session_id,
                workspace: child_workspace_path.clone(),
                xdg: self.xdg.clone(),
                config: child_config.clone(),
                worker_binary: self.worker_binary.clone(),
                resolver: Arc::clone(&self.resolver),
                llm: Arc::clone(&self.llm),
                runtime: Arc::clone(&self.runtime),
                clock: Arc::clone(&self.clock),
                sink: child_sink,
                cancel: Arc::new(Mutex::new(child_cancel.clone())),
                reset_sink: child_reset_sink,
            },
            SessionRole::Child(Box::new(ChildSessionOptions {
                lineage: child_lineage.clone(),
                tree: Arc::clone(&self.tree),
                forwarded_approvals: ForwardedApprovals {
                    parent: Arc::clone(&self.parent_approvals),
                    child_name: child_lineage.name.clone(),
                },
                subagent_context: hydrated_context,
                result_slot: Arc::clone(&child_result_slot),
                cargo_target_dir: child_cargo_target_dir,
            })),
        )
        .map_err(|error| ToolError::Io {
            message: format!("failed to initialize child subagent actor: {error}"),
        })?;

        if !fork_events.is_empty() {
            append_fork_events(&child_log, &fork_events)?;
        }

        let child_prompt = match &args.context {
            Some(context_ref) => format!(
                "[RLM context is available in Python as top-level variable `context`: {}. Inspect it programmatically in `run_code` instead of assuming its contents.]\n\n{}",
                context_ref.prompt_metadata_summary(),
                args.prompt
            ),
            None => args.prompt.clone(),
        };

        let (ui_tx, _ui_rx) = mpsc::unbounded_channel::<UiEvent>();
        let timed_out = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let timeout_handle = args
            .timeout
            .map(PositiveDuration::as_duration)
            .map(|duration| {
                let cancel_for_timeout = child_cancel.clone();
                let flag = Arc::clone(&timed_out);
                tokio::spawn(async move {
                    tokio::time::sleep(duration).await;
                    flag.store(true, Ordering::Release);
                    cancel_for_timeout.cancel();
                })
            });

        let turn_result = child_actor
            .handle_with_cancel(
                SessionCommand::SendMessage {
                    text: child_prompt,
                    images: Vec::new(),
                },
                Some(child_cancel.clone()),
                ui_tx,
                None,
            )
            .await;

        if let Some(handle) = timeout_handle {
            handle.abort();
        }
        let _close_result = child_actor.close().await;
        drop(active_guard);

        let was_timed_out = timed_out.load(Ordering::Acquire);
        let child_events = child_log
            .read_active_prefix()
            .map(|prefix| prefix.events)
            .unwrap_or_default();
        let invocation_events = if events_before_count <= child_events.len() {
            &child_events[events_before_count..]
        } else {
            &child_events[..]
        };

        let (mut final_text, usage, turn_end_reason) = summarize_child_turn(invocation_events);
        let status = if was_timed_out {
            SubagentStatus::TimedOut
        } else if cancel.is_cancelled() {
            SubagentStatus::Cancelled
        } else if turn_result.is_err() {
            SubagentStatus::Failed
        } else {
            match turn_end_reason {
                Some(TurnEndReason::Complete) => SubagentStatus::Completed,
                Some(TurnEndReason::Limit) => SubagentStatus::MaxStepsReached,
                Some(TurnEndReason::Cancelled | TurnEndReason::Interrupted) => {
                    SubagentStatus::Cancelled
                }
                Some(TurnEndReason::Error) | None => SubagentStatus::Failed,
            }
        };

        if final_text.is_empty()
            && let Err(error) = &turn_result
        {
            final_text = error.to_string();
        }
        {
            let redactor = lock(&self.redactor);
            redactor.redact_in_place(&mut final_text);
        }

        // Copy blob-backed structured result from child BlobStore into parent BlobStore,
        // redacting secrets BEFORE persisting to disk so raw secrets never enter parent blobs.
        let mut data_ref = lock(&child_result_slot).take();
        if let Some(ref mut payload) = data_ref {
            if let DataPayloadRef::Blob { digest, .. } = payload {
                let child_blobs = BlobStore::with_limits(
                    child_dir,
                    BlobLimits {
                        max_image_bytes: child_config.limits.max_image_bytes,
                        max_pixels: BlobLimits::default().max_pixels,
                    },
                );
                let mut value =
                    child_blobs
                        .read_data_value(digest)
                        .map_err(|error| ToolError::Io {
                            message: format!("failed to read child result blob {digest}: {error}"),
                        })?;
                {
                    let redactor = lock(&self.redactor);
                    redact_memory_value(&redactor, &mut value);
                }
                let stored = self
                    .blobs
                    .store_data_payload(value, self.config.limits.subagent_max_data_bytes)
                    .map_err(|error| ToolError::Io {
                        message: format!(
                            "failed to copy child result blob into parent store: {error}"
                        ),
                    })?;
                *payload = stored;
            }
            let redactor = lock(&self.redactor);
            redact_data_payload_ref(&redactor, payload);
        }

        let (branch, diff_summary) = match &child_lineage.workspace {
            SubagentWorkspace::Inherit => (None, None),
            SubagentWorkspace::Worktree {
                branch,
                base_commit,
            } => {
                let summary =
                    compute_worktree_diff_summary(&child_workspace_path, *base_commit).await;
                (Some(branch.clone()), summary)
            }
        };

        let duration = started.elapsed();
        self.sink.append_batch(&[SessionEvent::SubagentSettled {
            child_session_id,
            name: child_lineage.name.clone(),
            status,
            usage,
            duration,
            diff_summary: diff_summary.clone(),
            data_ref: data_ref.clone(),
        }])?;

        if cancel.is_cancelled() && !was_timed_out {
            return Err(ToolError::Cancelled);
        }

        Ok(AgentsSpawnRlmOutput {
            agent_id: child_session_id,
            name: child_lineage.name,
            status,
            text: final_text,
            data: data_ref,
            branch,
            diff_summary,
            usage,
            duration,
        })
    }

    fn collect_fork_prefix(&self) -> Result<(Seq, Vec<SessionEvent>), ToolError> {
        let prefix = self
            .log
            .read_active_prefix()
            .map_err(|error| ToolError::Io {
                message: format!("failed to read parent log for fork: {error}"),
            })?;
        // Include all settled events prior to the current in-flight step so the forked child
        // never inherits an unsettled `tool/call` for the `run_code` that spawned it.
        let mut cutoff = 0usize;
        let mut last_seq = Seq(0);
        for (index, envelope) in prefix.events.iter().enumerate() {
            if matches!(
                envelope.event,
                SessionEvent::TurnEnd { .. }
                    | SessionEvent::BlockCompleted { .. }
                    | SessionEvent::UserMessage { .. }
            ) {
                cutoff = index + 1;
                last_seq = envelope.seq;
            }
        }
        let mut copied = Vec::new();
        for envelope in &prefix.events[..cutoff] {
            if matches!(
                envelope.event,
                SessionEvent::SystemMessage { .. }
                    | SessionEvent::InstructionsSnapshot { .. }
                    | SessionEvent::ResponseChain { .. }
                    | SessionEvent::ResponseChainReset { .. }
                    | SessionEvent::ContextCheckpoint { .. }
            ) {
                continue;
            }
            copied.push(envelope.event.clone());
        }
        Ok((last_seq, copied))
    }
}

impl AgentToolsHandler for SubagentOrchestrator {
    fn query<'a>(
        &'a self,
        _ctx: &'a ToolContext,
        args: AgentsQueryArgs,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<AgentsQueryOutput, ToolError>> + Send + 'a>> {
        Box::pin(async move { self.execute_query(args, cancel).await })
    }

    fn spawn_rlm<'a>(
        &'a self,
        ctx: &'a ToolContext,
        args: AgentsSpawnRlmArgs,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<AgentsSpawnRlmOutput, ToolError>> + Send + 'a>> {
        Box::pin(async move { self.execute_spawn_rlm(ctx, args, cancel).await })
    }

    fn set_result(
        &self,
        _ctx: &ToolContext,
        args: AgentsSetResultArgs,
    ) -> Result<AgentsSetResultOutput, ToolError> {
        *lock(&self.result_slot) = Some(args.value.clone());
        Ok(AgentsSetResultOutput { stored: args.value })
    }
}

fn append_fork_events(child_log: &JsonlLog, events: &[SessionEvent]) -> Result<(), ToolError> {
    if events.is_empty() {
        return Ok(());
    }
    let mut writer = JsonlWriter::open(child_log.clone()).map_err(|error| ToolError::Io {
        message: format!("failed to open forked child log: {error}"),
    })?;
    let next = writer.next_seq();
    let envelopes: Vec<EventEnvelope> = events
        .iter()
        .enumerate()
        .map(|(idx, event)| {
            let offset = u64::try_from(idx).unwrap_or(u64::MAX);
            EventEnvelope::new(
                Seq(next.0.saturating_add(offset)),
                Timestamp::now(),
                event.clone(),
            )
        })
        .collect();
    writer
        .append_batch(&envelopes)
        .map_err(|error| ToolError::Io {
            message: format!("failed to write forked prefix to child log: {error}"),
        })?;
    Ok(())
}

fn summarize_child_turn(events: &[EventEnvelope]) -> (String, UsageStats, Option<TurnEndReason>) {
    let mut usage = UsageStats::default();
    let mut last_assistant_text = String::new();
    let mut turn_end_reason = None;
    for envelope in events {
        match &envelope.event {
            SessionEvent::Usage {
                input_tokens,
                output_tokens,
                reasoning_tokens,
                cached_input_tokens,
                ..
            } => {
                usage.input_tokens = usage.input_tokens.saturating_add(*input_tokens);
                usage.output_tokens = usage.output_tokens.saturating_add(*output_tokens);
                if let Some(reasoning) = reasoning_tokens {
                    usage.reasoning_tokens = Some(
                        usage
                            .reasoning_tokens
                            .unwrap_or(0)
                            .saturating_add(*reasoning),
                    );
                }
                if let Some(cached) = cached_input_tokens {
                    usage.cached_input_tokens = Some(
                        usage
                            .cached_input_tokens
                            .unwrap_or(0)
                            .saturating_add(*cached),
                    );
                }
            }
            SessionEvent::AssistantMessage { content, .. } => {
                let mut text = String::new();
                for part in content {
                    if let AssistantPart::Text { text: chunk } = part {
                        text.push_str(chunk);
                    }
                }
                if !text.is_empty() {
                    last_assistant_text = text;
                }
            }
            SessionEvent::TurnEnd { reason, .. } => {
                turn_end_reason = Some(*reason);
            }
            _ => {}
        }
    }
    (last_assistant_text, usage, turn_end_reason)
}

async fn create_git_worktree(
    root_workspace: &Path,
    xdg: &XdgRoots,
    root_session_id: SessionId,
    child_session_id: SessionId,
    name: &SubagentName,
    cargo_target_mode: WorktreeCargoTarget,
) -> Result<(SubagentWorkspace, PathBuf, Option<PathBuf>), ToolError> {
    let head_output = Command::new("git")
        .arg("-C")
        .arg(root_workspace)
        .args(["rev-parse", "HEAD"])
        .output()
        .await
        .map_err(|error| ToolError::Io {
            message: format!("failed to run git rev-parse HEAD: {error}"),
        })?;
    if !head_output.status.success() {
        let stderr = String::from_utf8_lossy(&head_output.stderr);
        return Err(ToolError::Validation {
            message: format!(
                "workspace=\"worktree\" requires a git repository with at least one commit: {}",
                stderr.trim()
            ),
        });
    }
    let head_hex = String::from_utf8_lossy(&head_output.stdout)
        .trim()
        .to_owned();
    let base_commit = GitCommitOid::from_hex(&head_hex).map_err(|error| ToolError::Io {
        message: format!("invalid git HEAD commit oid `{head_hex}`: {error}"),
    })?;

    let root_short: String = root_session_id
        .to_string()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(8)
        .collect();
    let branch_raw = format!("harutal/{root_short}/{name}");
    let branch = GitBranchName::try_new(branch_raw).map_err(|error| ToolError::Validation {
        message: format!("invalid worktree branch name: {error}"),
    })?;

    let worktrees_root = xdg.state_dir().join("worktrees");
    tokio::fs::create_dir_all(&worktrees_root)
        .await
        .map_err(|error| ToolError::Io {
            message: format!(
                "failed to create worktrees directory {}: {error}",
                worktrees_root.display()
            ),
        })?;
    let worktree_path = worktrees_root.join(child_session_id.to_string());
    let add_output = Command::new("git")
        .arg("-C")
        .arg(root_workspace)
        .args(["worktree", "add", "-b", branch.as_ref()])
        .arg(&worktree_path)
        .arg(base_commit.to_hex())
        .output()
        .await
        .map_err(|error| ToolError::Io {
            message: format!("failed to run git worktree add: {error}"),
        })?;
    if !add_output.status.success() {
        let stderr = String::from_utf8_lossy(&add_output.stderr);
        return Err(ToolError::Io {
            message: format!("git worktree add failed: {}", stderr.trim()),
        });
    }

    let cargo_target_dir = match cargo_target_mode {
        WorktreeCargoTarget::Shared if root_workspace.join("Cargo.toml").is_file() => {
            Some(root_workspace.join("target"))
        }
        WorktreeCargoTarget::Shared | WorktreeCargoTarget::Isolated => None,
    };

    Ok((
        SubagentWorkspace::Worktree {
            branch,
            base_commit,
        },
        worktree_path,
        cargo_target_dir,
    ))
}

async fn compute_worktree_diff_summary(
    worktree_path: &Path,
    base_commit: GitCommitOid,
) -> Option<WorktreeDiffSummary> {
    let mut paths: BTreeSet<PathBuf> = BTreeSet::new();
    let mut insertions: u64 = 0;
    let mut deletions: u64 = 0;

    if let Ok(output) = Command::new("git")
        .arg("-C")
        .arg(worktree_path)
        .args(["diff", "--numstat", &base_commit.to_hex()])
        .output()
        .await
        && output.status.success()
    {
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            let mut parts = line.splitn(3, '\t');
            let Some(add_str) = parts.next() else {
                continue;
            };
            let Some(del_str) = parts.next() else {
                continue;
            };
            let Some(path_str) = parts.next() else {
                continue;
            };
            if let Ok(added) = add_str.parse::<u64>() {
                insertions = insertions.saturating_add(added);
            }
            if let Ok(deleted) = del_str.parse::<u64>() {
                deletions = deletions.saturating_add(deleted);
            }
            if !path_str.is_empty() {
                paths.insert(PathBuf::from(path_str));
            }
        }
    }

    if let Ok(output) = Command::new("git")
        .arg("-C")
        .arg(worktree_path)
        .args(["ls-files", "--others", "--exclude-standard"])
        .output()
        .await
        && output.status.success()
    {
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            if !line.is_empty() {
                let rel = PathBuf::from(line);
                if let Ok(bytes) = tokio::fs::read(worktree_path.join(&rel)).await {
                    let lines = bytes.iter().filter(|byte| **byte == b'\n').count() as u64;
                    let count = if bytes.is_empty() {
                        0
                    } else if bytes.ends_with(b"\n") {
                        lines
                    } else {
                        lines.saturating_add(1)
                    };
                    insertions = insertions.saturating_add(count);
                }
                paths.insert(rel);
            }
        }
    }

    let files_changed = u32::try_from(paths.len()).unwrap_or(u32::MAX);
    let paths: Vec<PathBuf> = paths.into_iter().take(MAX_WORKTREE_DIFF_PATHS).collect();
    Some(WorktreeDiffSummary {
        files_changed,
        insertions,
        deletions,
        paths,
    })
}

static ID_COUNTER: AtomicU64 = AtomicU64::new(0);

fn next_uuid_v7_bits() -> u128 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let millis = u64::try_from(now.as_millis()).unwrap_or(u64::MAX);
    let counter = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = u64::from(now.subsec_nanos());
    let pid = u64::from(std::process::id());
    let rand_a = (counter ^ pid ^ 0x5a5a) & 0x0fff;
    let mut state =
        millis ^ nanos.rotate_left(19) ^ (pid << 32) ^ counter.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    state = (state ^ (state >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    state = (state ^ (state >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    let rand_b = (state ^ (state >> 31)) & ((1u64 << 62) - 1);
    let mut bytes = [0u8; 16];
    bytes[..6].copy_from_slice(&millis.to_be_bytes()[2..8]);
    bytes[6] = 0x70 | (((rand_a >> 8) as u8) & 0x0f);
    bytes[7] = (rand_a & 0xff) as u8;
    let rand_b_bytes = rand_b.to_be_bytes();
    bytes[8] = 0x80 | (rand_b_bytes[0] & 0x3f);
    bytes[9..].copy_from_slice(&rand_b_bytes[1..]);
    u128::from_be_bytes(bytes)
}

fn next_query_id() -> QueryId {
    QueryId::from_u128(next_uuid_v7_bits())
}

fn next_session_id() -> SessionId {
    SessionId::from_u128(next_uuid_v7_bits())
}
