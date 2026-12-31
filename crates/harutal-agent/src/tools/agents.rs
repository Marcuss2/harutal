//! RLM subagent tools and reactive Swarm Board tools (ADR 0049 amended 2026-12-30).
//!
//! Includes `agents.spawn_rlm`, `agents.get_result`, `agents.cancel`, `agents.set_result`,
//! `agents.list_models`, `agents.list_agents`, `swarm.post`, `swarm.read`, and worktree
//! orchestration.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use harutal_config::schema::ConfigV1;
use harutal_config::xdg::XdgRoots;
use harutal_core::content::{AssistantPart, OriginIdentity};
use harutal_core::error::ToolError;
use harutal_core::events::{EventEnvelope, SessionEvent, SessionHeader, TurnEndReason};
use harutal_core::ids::{
    ModelId, ModelSelector, PositiveDuration, ProviderId, ReasoningLevel, Seq, SessionId,
    SwarmPostId, ToolName,
};
use harutal_core::llm::{HistoryItem, ReasoningReplayRequirement, UsageStats};
use harutal_core::policy::ToolContext;
use harutal_core::subagent::{
    AgentRunStatus, DataPayloadRef, GitBranchName, GitCommitOid, MAX_WORKTREE_DIFF_PATHS,
    SpawnSeedRequest, SubagentDepth, SubagentHeartbeat, SubagentLineage, SubagentName,
    SubagentSeed, SubagentStatus, SubagentWorkspace, SwarmAuthor, SwarmMention, WorkspaceRequest,
    WorktreeCargoTarget, WorktreeDiffSummary, deduplicate_subagent_name,
};
use harutal_core::tools::{
    AgentsCancelArgs, AgentsCancelOutput, AgentsGetResultArgs, AgentsGetResultOutput,
    AgentsListAgentsArgs, AgentsListAgentsOutput, AgentsListModelsArgs, AgentsListModelsOutput,
    AgentsSetResultArgs, AgentsSetResultOutput, AgentsSpawnRlmArgs, AgentsSpawnRlmOutput,
    FieldSpec, ParamSpec, RlmAgentEntry, RlmModelEntry, SwarmPostArgs, SwarmPostEntry,
    SwarmPostOutput, SwarmReadArgs, SwarmReadOutput, ToolAnnotations, ToolDescriptor, ValueType,
};
use harutal_core::traits::{CancelToken, CodeRuntime, LlmClient};
use harutal_llm::ProviderResolver;
use harutal_store::blobs::{BlobLimits, BlobStore};
use harutal_store::fs::{SessionDir, StoreError};
use harutal_store::jsonl::{JsonlLog, JsonlWriter};
use harutal_store::projection::{
    ProjectionEngine, SessionRouteState, expand_context_checkpoints, latest_session_route,
};
use jiff::Timestamp;
use serde_json::Value;
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::actor::{
    ActorApprovals, ChildSessionOptions, ForwardedApprovals, SessionActor, SessionActorConfig,
    SessionEventSink, SessionResetSink, SessionRole,
};
use crate::protocol::ChildSessionObserver;
use crate::redact::{SharedRedactor, redact_memory_value, redact_subagent_role};
use crate::swarm::{InboundItem, SessionEndpoint, SharedEndpoint};
use crate::tools::pipeline::{EventSink, ProgramClockPause};
use crate::turn_loop::lock;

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

/// Returns the deterministic RLM subagent and Swarm Board tool descriptors.
#[must_use]
pub fn descriptors() -> Vec<ToolDescriptor> {
    vec![
        ToolDescriptor {
            name: canonical_tool_name("agents.spawn_rlm"),
            display_name: "agents.spawn_rlm".to_owned(),
            description: "Spawn or resume a recursive Harutal child session in the background. Always non-blocking: returns a handle immediately; finish your turn to wait reactively at 0 token cost, and call `agents.get_result(agent_id=...)` to hydrate results.".to_owned(),
            params: vec![
                param("prompt", ValueType::Str, true, "Task prompt delegated to the child session."),
                param("name", ValueType::Str, false, "Optional roster name (lowercase `[a-z0-9-_]`, 1-32 chars, not `lead` or `all`); collisions auto-deduplicate to `name-2`, `name-3`, .... Immutable across `resume` (omit on `resume`)."),
                param("role", ValueType::Str, false, "Optional short single-line role describing what this worker owns on the Swarm Board peer roster (trimmed non-empty, <= 120 chars, no newlines or control chars). Shown to the child as `Your roster role` in its initial prompt only when `board=True`; with `board=False` it is metadata only (handle, lineage, `list_agents()`) and never reaches the child — put worker instructions in `prompt`. Immutable across `resume` (omit on `resume`)."),
                param("context", ValueType::Any, false, "Optional JSON-compatible Python value injected as top-level variable `context` in the child worker (`context` is `None` when omitted) without dumping it into the child prompt (prompt receives constant-size shape metadata only). Fixed at initial spawn; omit on `resume`."),
                param("model", ValueType::Str, false, "Optional RLM-enabled model `selector` from `tools.agents.list_models()`. Omit to use the default RLM model or a resumed child's last model."),
                param("reasoning", ValueType::Str, false, "Optional reasoning effort level override."),
                param(
                    "workspace",
                    ValueType::Literal(vec!["inherit".to_owned(), "worktree".to_owned()]),
                    false,
                    "Workspace mode: `inherit` (default) shares the parent tree; `worktree` creates an isolated git worktree and branch. Immutable across `resume` (omit on `resume`).",
                ),
                param("fork", ValueType::Bool, false, "When true, seed the child with the parent completed-turn prefix through the last completed turn end (mutually exclusive with `resume`)."),
                param("board", ValueType::Bool, false, "Whether the child joins the root Swarm Board (default true). Immutable across `resume` (omit on `resume`)."),
                param("resume", ValueType::Str, false, "Existing child `agent_id` from this session tree to resume with a follow-up prompt. Omit `name`, `role`, `context`, `workspace`, and `board` on `resume` (`None` is fine); passing non-null values fails with `VALIDATION`. Optional `model`, `reasoning`, `permissions`, `max_steps`, `timeout_ms`, and `compact_handoff` still apply."),
                param(
                    "permissions",
                    ValueType::Literal(vec![
                        "read-only".to_owned(),
                        "workspace-write".to_owned(),
                        "danger-full-access".to_owned(),
                    ]),
                    false,
                    "Optional narrowed permission mode for this child (cannot exceed the caller's active permission mode).",
                ),
                param("compact_handoff", ValueType::Bool, false, "When true on a model swap during `resume`, compact prior child history into a handoff summary even if not strictly required."),
                param("max_steps", ValueType::Int, false, "Optional maximum step count per turn for this child invocation. `None` (default) uses `limits.subagent_default_max_steps` (`80` by default)."),
                param("timeout_ms", ValueType::Int, false, "Optional wall-clock timeout in milliseconds."),
            ],
            returns: ValueType::Object {
                name: "SubagentHandle".to_owned(),
                fields: vec![
                    field("agent_id", ValueType::Str, true, "Durable child session id (pass to `resume`, `get_result`, or `cancel`)."),
                    field("name", ValueType::Str, true, "Resolved subagent roster name."),
                    field("role", ValueType::Str, false, "Short role describing what this worker owns, if set."),
                    field("status", ValueType::Str, true, "Current execution state (`running` immediately after spawn)."),
                    field("model", ValueType::Str, true, "Display name of the resolved model serving the child."),
                    field("reasoning", ValueType::Str, false, "Resolved reasoning effort level, if any."),
                    field("workspace", ValueType::Str, true, "Workspace mode (`inherit` or `worktree`)."),
                    field("branch", ValueType::Str, false, "Git branch name when `workspace=\"worktree\"` was used."),
                    field("permission_mode", ValueType::Str, true, "Effective permission mode enforced for the child."),
                    field("board", ValueType::Str, true, "Whether the child participates in the root Swarm Board."),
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
            name: canonical_tool_name("agents.get_result"),
            display_name: "agents.get_result".to_owned(),
            description: "Read a child session's latest settled turn result by exact `agent_id`, hydrating structured `data` as native Python. Returns `status: \"running\"` while the child is actively running a turn (including after `resume`); `text`/`data` then still describe the latest settled turn (`None` when none has settled yet), so poll until `status != \"running\"` before consuming a follow-up result.".to_owned(),
            params: vec![param(
                "agent_id",
                ValueType::Str,
                true,
                "Durable child session id returned by `agents.spawn_rlm`.",
            )],
            returns: ValueType::Object {
                name: "SubagentResult".to_owned(),
                fields: vec![
                    field("agent_id", ValueType::Str, true, "Durable child session id."),
                    field("name", ValueType::Str, true, "Roster name of the child."),
                    field("status", ValueType::Str, true, "`running` or terminal status (`completed`, `max_steps_reached`, `timed_out`, `cancelled`, `failed`, `budget_exhausted`)."),
                    field("text", ValueType::Str, false, "Latest settled turn's final assistant text."),
                    field("data", ValueType::Any, false, "Hydrated structured Python value returned via `agents.set_result`, or None."),
                    field("branch", ValueType::Str, false, "Git branch name when `workspace=\"worktree\"` was used."),
                    field("diff_summary", ValueType::Any, false, "Worktree diff summary (`files_changed`, `insertions`, `deletions`, `paths`)."),
                    field("usage", ValueType::Any, true, "Aggregated exact provider usage across the latest settled invocation."),
                    field("duration_ms", ValueType::Int, true, "Wall-clock duration in milliseconds."),
                ],
            },
            annotations: ToolAnnotations {
                read_only: true,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
            version: "1".to_owned(),
        },
        ToolDescriptor {
            name: canonical_tool_name("agents.cancel"),
            display_name: "agents.cancel".to_owned(),
            description: "Cancel one child session and all of its descendants via its CancelToken without cancelling the caller or sibling workers.".to_owned(),
            params: vec![param(
                "agent_id",
                ValueType::Str,
                true,
                "Durable child session id whose subtree should be cancelled.",
            )],
            returns: ValueType::Object {
                name: "SubagentCancelAck".to_owned(),
                fields: vec![
                    field("agent_id", ValueType::Str, true, "Target child session id."),
                    field("cancelled", ValueType::Bool, true, "Whether the target child (or a descendant) was cancelled."),
                    field("descendants_cancelled", ValueType::Int, true, "Number of descendant child sessions cancelled with it."),
                ],
            },
            annotations: ToolAnnotations {
                read_only: false,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
            version: "1".to_owned(),
        },
        ToolDescriptor {
            name: canonical_tool_name("agents.set_result"),
            display_name: "agents.set_result".to_owned(),
            description: "Store a structured JSON-compatible Python value returned directly to the parent's `agents.get_result(agent_id=...)` `data` field.".to_owned(),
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
        ToolDescriptor {
            name: canonical_tool_name("agents.list_models"),
            display_name: "agents.list_models".to_owned(),
            description: "List configured models enabled for RLM subagents (`rlm_enabled = true` with tool calling) with a single unambiguous copyable `selector`.".to_owned(),
            params: vec![],
            returns: ValueType::Object {
                name: "AgentModelsList".to_owned(),
                fields: vec![field(
                    "models",
                    ValueType::List(Box::new(ValueType::Any)),
                    true,
                    "Available RLM models with `selector`, `provider`, `provider_id`, `is_default`, `reasoning_levels`, `default_reasoning`, `context_window`, `image_input`, and `max_concurrent_requests`.",
                )],
            },
            annotations: ToolAnnotations {
                read_only: true,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
            version: "1".to_owned(),
        },
        ToolDescriptor {
            name: canonical_tool_name("agents.list_agents"),
            display_name: "agents.list_agents".to_owned(),
            description: "List child RLM sessions in the current root session tree with role, per-child exact usage, aggregate tree_usage across the root and all descendants, status, model, board participation, and live zero-transcript heartbeat fields.".to_owned(),
            params: vec![],
            returns: ValueType::Object {
                name: "AgentChildrenList".to_owned(),
                fields: vec![
                    field(
                        "agents",
                        ValueType::List(Box::new(ValueType::Any)),
                        true,
                        "Child sessions in this tree with `agent_id`, `name`, `role`, `depth`, `active`, `status`, `board`, `model`, `model_configured`, `reasoning`, `workspace`, `branch`, `permission_mode`, per-child `usage` (`{input_tokens, output_tokens, reasoning_tokens?, cached_input_tokens?}`), `steps`, `elapsed_ms`, and `last_tool`.",
                    ),
                    field(
                        "tree_usage",
                        ValueType::Any,
                        true,
                        "Aggregate exact UsageStats across the root session plus all descendant child sessions (`input_tokens` + `output_tokens` token total drives budget).",
                    ),
                ],
            },
            annotations: ToolAnnotations {
                read_only: true,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
            version: "1".to_owned(),
        },
        ToolDescriptor {
            name: canonical_tool_name("swarm.post"),
            display_name: "swarm.post".to_owned(),
            description: "Append a post (optionally threaded via `reply_to` to an existing post id) to the root session's durable Swarm Board and dispatch `@lead`, `@all`, and `@<name>` mentions reactively.".to_owned(),
            params: vec![
                param(
                    "body",
                    ValueType::Str,
                    true,
                    "Board post body; `@lead`, `@all`, and `@<name>` mentions are parsed and dispatched to joined sessions.",
                ),
                param(
                    "reply_to",
                    ValueType::Str,
                    false,
                    "Optional SwarmPostId of an existing board post to reply to. Unknown post ids fail with VALIDATION.",
                ),
            ],
            returns: ValueType::Object {
                name: "SwarmPostAck".to_owned(),
                fields: vec![
                    field("post_id", ValueType::Str, true, "Host-generated board post id."),
                    field("seq", ValueType::Int, true, "Root-log sequence number of the durable `swarm/post` event."),
                    field("mentions", ValueType::List(Box::new(ValueType::Any)), true, "Parsed mention targets."),
                ],
            },
            annotations: ToolAnnotations {
                read_only: false,
                destructive: false,
                idempotent: false,
                open_world: false,
            },
            version: "1".to_owned(),
        },
        ToolDescriptor {
            name: canonical_tool_name("swarm.read"),
            display_name: "swarm.read".to_owned(),
            description: "Read Swarm Board history deterministically from the root session log. Supplied `since_seq`, `for_me`, and `reply_to` filters compose (AND); matching posts return in ascending `seq` order up to `limit`.".to_owned(),
            params: vec![
                param("since_seq", ValueType::Int, false, "Return posts with sequence number greater than `since_seq`."),
                param("limit", ValueType::Int, false, "Maximum number of posts to return (default 50)."),
                param(
                    "for_me",
                    ValueType::Bool,
                    false,
                    "When true, return posts authored by you, mentioning you or `@all`, or replying directly to a post you authored.",
                ),
                param(
                    "reply_to",
                    ValueType::Str,
                    false,
                    "When supplied, return that post plus its replies ordered by seq (empty list if unknown).",
                ),
            ],
            returns: ValueType::Object {
                name: "SwarmBoardPage".to_owned(),
                fields: vec![field(
                    "posts",
                    ValueType::List(Box::new(ValueType::Any)),
                    true,
                    "Board posts in sequence order with `seq`, `post_id`, `author_session_id`, `author`, `body`, `mentions`, and `reply_to`.",
                )],
            },
            annotations: ToolAnnotations {
                read_only: true,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
            version: "1".to_owned(),
        },
    ]
}

/// Host handler seam for `agents.*` and `swarm.*` tools.
pub trait AgentToolsHandler: Send + Sync {
    /// Spawns or resumes one recursive child session in the background.
    fn spawn_rlm<'a>(
        &'a self,
        ctx: &'a ToolContext,
        args: AgentsSpawnRlmArgs,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<AgentsSpawnRlmOutput, ToolError>> + Send + 'a>>;

    /// Reads a child session's latest settled turn result.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError`] when `agent_id` is unknown in this root tree.
    fn get_result(
        &self,
        ctx: &ToolContext,
        args: AgentsGetResultArgs,
    ) -> Result<AgentsGetResultOutput, ToolError>;

    /// Cancels one child session and its descendants without cancelling the caller.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError`] when `agent_id` is unknown in this root tree.
    fn cancel(
        &self,
        ctx: &ToolContext,
        args: AgentsCancelArgs,
    ) -> Result<AgentsCancelOutput, ToolError>;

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

    /// Lists all configured RLM-enabled, tool-calling models with unambiguous selectors.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError`] when the model catalog cannot be evaluated.
    fn list_models(
        &self,
        ctx: &ToolContext,
        args: AgentsListModelsArgs,
    ) -> Result<AgentsListModelsOutput, ToolError>;

    /// Lists all durable child sessions in the current root tree with live heartbeats.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError`] when child session metadata cannot be read.
    fn list_agents(
        &self,
        ctx: &ToolContext,
        args: AgentsListAgentsArgs,
    ) -> Result<AgentsListAgentsOutput, ToolError>;

    /// Appends a Swarm Board post and dispatches its mentions reactively.
    fn swarm_post<'a>(
        &'a self,
        ctx: &'a ToolContext,
        args: SwarmPostArgs,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<SwarmPostOutput, ToolError>> + Send + 'a>>;

    /// Reads Swarm Board history from the root session log.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError`] when the board cannot be read.
    fn swarm_read(
        &self,
        ctx: &ToolContext,
        args: SwarmReadArgs,
    ) -> Result<SwarmReadOutput, ToolError>;
}

/// Shared slot where a child session stores its latest `agents.set_result` payload.
pub(crate) type SubagentResultSlot = Arc<Mutex<Option<DataPayloadRef>>>;

/// Record of one durable child session owned by a root session tree.
#[derive(Debug, Clone)]
struct KnownChild {
    lineage: SubagentLineage,
    workspace_path: PathBuf,
    cargo_target_dir: Option<PathBuf>,
    rustc_wrapper: Option<PathBuf>,
}

/// Last settled turn snapshot cached for live `agents.get_result` reads.
#[derive(Debug, Clone)]
pub(crate) struct SettledSnapshot {
    pub(crate) status: SubagentStatus,
    pub(crate) text: String,
    pub(crate) data_ref: Option<DataPayloadRef>,
    pub(crate) branch: Option<GitBranchName>,
    pub(crate) diff_summary: Option<WorktreeDiffSummary>,
    pub(crate) usage: UsageStats,
    pub(crate) duration: Duration,
}

/// Live runtime state of one spawned child session driver.
pub(crate) struct LiveChildState {
    pub(crate) running: bool,
    pub(crate) last_settled: Option<SettledSnapshot>,
}

/// Commands sent to a live child session driver task.
pub(crate) enum ChildDriverCommand {
    /// Starts a new turn with a user prompt (initial spawn or `resume`).
    RunPrompt {
        text: String,
        config_update: Option<Box<ConfigV1>>,
        run_swap_compaction: bool,
        timeout: Option<PositiveDuration>,
        guard: Option<ActiveChildGuard>,
    },
    /// Starts an inbound-only wake turn carrying queued `@mention`/settlement notices.
    RunInbound,
    /// Cancels this child subtree and settles any active turn as cancelled.
    Cancel,
}

/// Shared handle for one live child session driver.
pub(crate) struct LiveChild {
    pub(crate) session_id: SessionId,
    pub(crate) lineage: SubagentLineage,
    pub(crate) workspace_path: PathBuf,
    pub(crate) endpoint: SharedEndpoint,
    pub(crate) cancel: Mutex<CancelToken>,
    pub(crate) state: Mutex<LiveChildState>,
    pub(crate) command_tx: mpsc::UnboundedSender<ChildDriverCommand>,
}

impl LiveChild {
    pub(crate) fn cancel_token(&self) -> CancelToken {
        lock(&self.cancel).clone()
    }

    pub(crate) fn is_running(&self) -> bool {
        lock(&self.state).running
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SessionLogStatKey {
    active_exists: bool,
    active_len: u64,
    active_mtime: Option<SystemTime>,
    sealed_count: usize,
}

impl SessionLogStatKey {
    fn from_log(log: &JsonlLog) -> Self {
        let active_meta = std::fs::metadata(log.path()).ok();
        let (active_exists, active_len, active_mtime) = match active_meta {
            Some(meta) => (true, meta.len(), meta.modified().ok()),
            None => (false, 0, None),
        };
        let sealed_count = log
            .path()
            .parent()
            .map(|dir| dir.join("segments"))
            .and_then(|segments_dir| std::fs::read_dir(segments_dir).ok())
            .map_or(0, |entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|entry| entry.file_type().is_ok_and(|ft| ft.is_file()))
                    .count()
            });
        Self {
            active_exists,
            active_len,
            active_mtime,
            sealed_count,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct CachedSessionUsage {
    stat: SessionLogStatKey,
    usage: UsageStats,
}

/// Shared coordination state for one root session and all of its descendant subagents.
pub(crate) struct SubagentTreeState {
    root_session_id: SessionId,
    root_workspace: PathBuf,
    sessions_dir: PathBuf,
    active_children: AtomicU32,
    child_counter: AtomicU32,
    /// Shared live `limits.subagent_tree_max_tokens` (`0` = `None`).
    tree_max_tokens: AtomicU64,
    known_children: Mutex<BTreeMap<SessionId, KnownChild>>,
    used_names: Mutex<BTreeSet<SubagentName>>,
    root_sink: Mutex<Option<Arc<dyn EventSink>>>,
    endpoints: Mutex<BTreeMap<SessionId, SharedEndpoint>>,
    live_children: Mutex<BTreeMap<SessionId, Arc<LiveChild>>>,
    cancelled_sessions: Mutex<BTreeSet<SessionId>>,
    autonomous_hops: AtomicU32,
    sessions_dir_scan: Mutex<Option<(Option<SystemTime>, BTreeSet<SessionId>)>>,
    usage_cache: Mutex<BTreeMap<SessionId, CachedSessionUsage>>,
}

impl SubagentTreeState {
    /// Creates fresh root tree state.
    pub(crate) fn new(
        root_session_id: SessionId,
        root_workspace: PathBuf,
        sessions_dir: PathBuf,
    ) -> Self {
        Self {
            root_session_id,
            root_workspace,
            sessions_dir,
            active_children: AtomicU32::new(0),
            child_counter: AtomicU32::new(0),
            tree_max_tokens: AtomicU64::new(0),
            known_children: Mutex::new(BTreeMap::new()),
            used_names: Mutex::new(BTreeSet::new()),
            root_sink: Mutex::new(None),
            endpoints: Mutex::new(BTreeMap::new()),
            live_children: Mutex::new(BTreeMap::new()),
            cancelled_sessions: Mutex::new(BTreeSet::new()),
            autonomous_hops: AtomicU32::new(0),
            sessions_dir_scan: Mutex::new(None),
            usage_cache: Mutex::new(BTreeMap::new()),
        }
    }

    pub(crate) fn set_tree_max_tokens(&self, limit: Option<NonZeroU64>) {
        self.tree_max_tokens
            .store(limit.map_or(0, NonZeroU64::get), Ordering::Release);
    }

    pub(crate) fn tree_max_tokens(&self) -> Option<NonZeroU64> {
        NonZeroU64::new(self.tree_max_tokens.load(Ordering::Acquire))
    }

    pub(crate) fn set_root_sink(&self, sink: Arc<dyn EventSink>) {
        *lock(&self.root_sink) = Some(sink);
    }

    pub(crate) fn root_sink(&self) -> Option<Arc<dyn EventSink>> {
        lock(&self.root_sink).clone()
    }

    pub(crate) fn register_endpoint(
        &self,
        session_id: SessionId,
    ) -> (SharedEndpoint, mpsc::UnboundedReceiver<()>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let endpoint = Arc::new(SessionEndpoint::new(session_id, tx));
        lock(&self.endpoints).insert(session_id, Arc::clone(&endpoint));
        (endpoint, rx)
    }

    pub(crate) fn endpoint(&self, session_id: SessionId) -> Option<SharedEndpoint> {
        lock(&self.endpoints).get(&session_id).cloned()
    }

    pub(crate) fn register_live_child(&self, child: &Arc<LiveChild>) {
        let parent_cancelled = {
            let cancelled = lock(&self.cancelled_sessions);
            cancelled.contains(&child.session_id)
                || cancelled.contains(&child.lineage.parent_session_id)
        };
        lock(&self.live_children).insert(child.session_id, Arc::clone(child));
        if parent_cancelled {
            child.cancel_token().cancel();
            let _ignored = child.command_tx.send(ChildDriverCommand::Cancel);
        }
    }

    fn is_cancelled(&self, session_id: SessionId) -> bool {
        lock(&self.cancelled_sessions).contains(&session_id)
    }

    fn clear_cancelled(&self, session_id: SessionId) {
        lock(&self.cancelled_sessions).remove(&session_id);
    }

    pub(crate) fn remove_live_child(&self, session_id: SessionId) {
        lock(&self.live_children).remove(&session_id);
    }

    pub(crate) fn remove_endpoint(&self, session_id: SessionId) {
        lock(&self.endpoints).remove(&session_id);
    }

    pub(crate) fn live_child(&self, session_id: SessionId) -> Option<Arc<LiveChild>> {
        lock(&self.live_children).get(&session_id).cloned()
    }

    pub(crate) fn live_children_snapshot(&self) -> BTreeMap<SessionId, Arc<LiveChild>> {
        lock(&self.live_children).clone()
    }

    /// Returns every known, live, or on-disk descendant child session id in this root tree.
    pub(crate) fn descendant_session_ids(&self) -> BTreeSet<SessionId> {
        let mut ids: BTreeSet<SessionId> = lock(&self.known_children).keys().copied().collect();
        ids.extend(lock(&self.live_children).keys().copied());
        ids.remove(&self.root_session_id);
        let dir_mtime = std::fs::metadata(&self.sessions_dir)
            .ok()
            .and_then(|meta| meta.modified().ok());
        let cached = {
            let guard = lock(&self.sessions_dir_scan);
            guard
                .as_ref()
                .filter(|(cached_mtime, _)| cached_mtime.is_some() && *cached_mtime == dir_mtime)
                .map(|(_, cached_ids)| cached_ids.clone())
        };
        if let Some(on_disk) = cached {
            ids.extend(on_disk);
            ids.remove(&self.root_session_id);
            return ids;
        }
        let mut on_disk = BTreeSet::new();
        if let Ok(entries) = std::fs::read_dir(&self.sessions_dir) {
            for entry in entries.flatten() {
                if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                    continue;
                }
                let Some(name) = entry.file_name().to_str().map(ToOwned::to_owned) else {
                    continue;
                };
                let Ok(session_id) = name.parse::<SessionId>() else {
                    continue;
                };
                if session_id == self.root_session_id {
                    continue;
                }
                if ids.contains(&session_id) {
                    on_disk.insert(session_id);
                    continue;
                }
                let log = JsonlLog::for_session(&SessionDir::for_session(
                    &self.sessions_dir,
                    &session_id,
                ));
                if !log.path().exists() {
                    continue;
                }
                let belongs_to_tree = log
                    .read_header()
                    .ok()
                    .and_then(|header| header.lineage().map(|lineage| lineage.root_session_id))
                    == Some(self.root_session_id);
                if belongs_to_tree {
                    on_disk.insert(session_id);
                }
            }
        }
        ids.extend(on_disk.iter().copied());
        *lock(&self.sessions_dir_scan) = Some((dir_mtime, on_disk));
        ids
    }

    /// Reads one session's cumulative usage using a stat-keyed cache, retaining the last-known
    /// usage on transient read errors rather than collapsing to zero.
    pub(crate) fn session_usage(&self, session_id: SessionId, log: &JsonlLog) -> UsageStats {
        let stat = SessionLogStatKey::from_log(log);
        let previous = lock(&self.usage_cache).get(&session_id).copied();
        if let Some(cached) = previous
            && cached.stat == stat
        {
            return cached.usage;
        }
        match session_log_usage(log) {
            Ok(usage) => {
                lock(&self.usage_cache).insert(session_id, CachedSessionUsage { stat, usage });
                usage
            }
            Err(_error) => previous.map_or_else(UsageStats::default, |cached| cached.usage),
        }
    }

    /// Sums exact provider usage across the root session log and every descendant child log.
    pub(crate) fn tree_total_usage(&self) -> UsageStats {
        let root_log = JsonlLog::for_session(&SessionDir::for_session(
            &self.sessions_dir,
            &self.root_session_id,
        ));
        let mut total = self.session_usage(self.root_session_id, &root_log);
        for child_id in self.descendant_session_ids() {
            let child_log =
                JsonlLog::for_session(&SessionDir::for_session(&self.sessions_dir, &child_id));
            total = total.saturating_add(self.session_usage(child_id, &child_log));
        }
        total
    }

    /// Returns `Some((used, limit))` when `limit` is set and total tree tokens reach it.
    pub(crate) fn budget_exceeded(&self, limit: Option<NonZeroU64>) -> Option<(u64, u64)> {
        let cap = limit?;
        let used = self.tree_total_usage().total_tokens();
        (used >= cap.get()).then_some((used, cap.get()))
    }

    /// Returns `Some((used, limit))` when the live root tree token budget is exhausted.
    pub(crate) fn budget_exceeded_live(&self) -> Option<(u64, u64)> {
        self.budget_exceeded(self.tree_max_tokens())
    }

    /// Counts live child sessions in this root tree that are actively executing a turn.
    pub(crate) fn running_child_count(&self) -> u32 {
        lock(&self.live_children)
            .values()
            .filter(|child| child.is_running())
            .count()
            .try_into()
            .unwrap_or(u32::MAX)
    }

    pub(crate) fn try_acquire_child_slot(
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

    fn allocate_name(&self, requested: Option<SubagentName>) -> SubagentName {
        let mut used = lock(&self.used_names);
        if let Some(name) = requested {
            let resolved = deduplicate_subagent_name(&name, |candidate| used.contains(candidate));
            used.insert(resolved.clone());
            return resolved;
        }
        loop {
            let n = self.child_counter.fetch_add(1, Ordering::Relaxed) + 1;
            let candidate = format!("worker-{n}");
            if let Ok(name) = SubagentName::try_new(candidate)
                && used.insert(name.clone())
            {
                return name;
            }
        }
    }

    fn release_name(&self, name: &SubagentName) {
        lock(&self.used_names).remove(name);
    }

    pub(crate) fn reset_autonomous_hops(&self) {
        self.autonomous_hops.store(0, Ordering::Release);
    }

    fn try_autonomous_hop(&self, limit: u32) -> bool {
        let mut current = self.autonomous_hops.load(Ordering::Acquire);
        loop {
            if current >= limit {
                return false;
            }
            match self.autonomous_hops.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(observed) => current = observed,
            }
        }
    }

    fn cancel_subtree(&self, session_id: SessionId, include_self: bool) -> (bool, u32) {
        let live = self.live_children_snapshot();
        let mut targets: Vec<SessionId> = Vec::new();
        if include_self {
            targets.push(session_id);
        }
        let mut frontier = vec![session_id];
        while let Some(parent) = frontier.pop() {
            for (child_id, child) in &live {
                if child.lineage.parent_session_id == parent && !targets.contains(child_id) {
                    targets.push(*child_id);
                    frontier.push(*child_id);
                }
            }
        }
        if !include_self {
            targets.retain(|id| *id != session_id);
        }
        {
            let mut cancelled = lock(&self.cancelled_sessions);
            for target in &targets {
                cancelled.insert(*target);
            }
        }
        let descendants = targets
            .iter()
            .filter(|id| **id != session_id)
            .count()
            .try_into()
            .unwrap_or(u32::MAX);
        let mut cancelled = false;
        for target_id in &targets {
            if let Some(child) = live.get(target_id) {
                child.cancel_token().cancel();
                let _ignored = child.command_tx.send(ChildDriverCommand::Cancel);
                cancelled = true;
            }
        }
        (cancelled, descendants)
    }

    /// Cancels every live descendant of a root session (cascading Stop).
    pub(crate) fn cancel_all_children(&self) -> bool {
        let live = self.live_children_snapshot();
        let mut any = false;
        {
            let mut cancelled = lock(&self.cancelled_sessions);
            for child in live.values() {
                cancelled.insert(child.session_id);
            }
        }
        for child in live.values() {
            child.cancel_token().cancel();
            let _ignored = child.command_tx.send(ChildDriverCommand::Cancel);
            any = true;
        }
        any
    }

    fn deliver_to_session(&self, session_id: SessionId, item: InboundItem) -> bool {
        let Some(endpoint) = self.endpoint(session_id) else {
            return false;
        };
        endpoint.enqueue(item);
        true
    }
}

/// RAII guard that decrements the active child count when a running child settles.
pub(crate) struct ActiveChildGuard {
    tree: Arc<SubagentTreeState>,
}

impl Drop for ActiveChildGuard {
    fn drop(&mut self) {
        self.tree.active_children.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Construction inputs for [`SubagentOrchestrator`].
pub(crate) struct SubagentOrchestratorConfig {
    pub(crate) session_id: SessionId,
    pub(crate) lineage: Option<SubagentLineage>,
    pub(crate) workspace: PathBuf,
    pub(crate) cargo_target_dir: Option<PathBuf>,
    pub(crate) rustc_wrapper: Option<PathBuf>,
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
    pub(crate) child_observer: Option<Arc<dyn ChildSessionObserver>>,
}

/// Concrete [`AgentToolsHandler`] executing recursive child `SessionActor`s and Swarm tools.
pub(crate) struct SubagentOrchestrator {
    session_id: SessionId,
    lineage: Option<SubagentLineage>,
    workspace: PathBuf,
    cargo_target_dir: Option<PathBuf>,
    rustc_wrapper: Option<PathBuf>,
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
    child_observer: Option<Arc<dyn ChildSessionObserver>>,
}

impl SubagentOrchestrator {
    pub(crate) fn new(config: SubagentOrchestratorConfig) -> Self {
        Self {
            session_id: config.session_id,
            lineage: config.lineage,
            workspace: config.workspace,
            cargo_target_dir: config.cargo_target_dir,
            rustc_wrapper: config.rustc_wrapper,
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
            child_observer: config.child_observer,
        }
    }

    fn depth(&self) -> Option<SubagentDepth> {
        self.lineage.as_ref().map(|lineage| lineage.depth)
    }

    fn eligible_rlm_models(&self) -> Vec<EligibleModel> {
        let mut out = Vec::new();
        for (provider_id, provider) in &self.config.providers {
            let mut seen_models: BTreeSet<ModelId> = BTreeSet::new();
            for (model_id, model_cfg) in &provider.models {
                seen_models.insert(model_id.clone());
                if !model_cfg.rlm_enabled {
                    continue;
                }
                let capabilities = self.resolver.capabilities(provider_id, model_id);
                if !capabilities.tool_calling.value {
                    continue;
                }
                let display_name = model_cfg.effective_display_name(model_id).to_owned();
                out.push(EligibleModel {
                    provider_id: provider_id.clone(),
                    provider_display_name: provider.effective_display_name(provider_id).to_owned(),
                    model_id: model_id.clone(),
                    display_name,
                    max_concurrent_requests: model_cfg.max_concurrent_requests,
                    capabilities,
                });
            }
            if self.config.agent.provider == *provider_id
                && let Some(active_model) = &self.config.agent.model
                && !seen_models.contains(active_model)
            {
                let capabilities = self.resolver.capabilities(provider_id, active_model);
                if capabilities.tool_calling.value {
                    let display_name = self.config.model_display_name(provider_id, active_model);
                    let max_concurrent_requests = self
                        .config
                        .providers
                        .get(provider_id)
                        .and_then(|p| p.models.get(active_model))
                        .and_then(|m| m.max_concurrent_requests);
                    out.push(EligibleModel {
                        provider_id: provider_id.clone(),
                        provider_display_name: provider
                            .effective_display_name(provider_id)
                            .to_owned(),
                        model_id: active_model.clone(),
                        display_name,
                        max_concurrent_requests,
                        capabilities,
                    });
                }
            }
        }
        out
    }

    fn resolve_default_rlm_route(
        &self,
        eligible: &[EligibleModel],
    ) -> Result<(ProviderId, ModelId, Option<ReasoningLevel>), ToolError> {
        if let (Some(sub_provider), Some(sub_model)) = (
            self.config.agent.subagent_provider.as_ref(),
            self.config.agent.subagent_model.as_ref(),
        ) {
            if let Some(found) = eligible
                .iter()
                .find(|entry| entry.provider_id == *sub_provider && entry.model_id == *sub_model)
            {
                return Ok((
                    found.provider_id.clone(),
                    found.model_id.clone(),
                    self.config
                        .agent
                        .subagent_reasoning
                        .clone()
                        .or_else(|| found.capabilities.reasoning.value.default_level().cloned()),
                ));
            }
            let display = self.config.model_display_name(sub_provider, sub_model);
            return Err(ToolError::Validation {
                message: format!(
                    "configured default RLM model `{display}` ({sub_provider}/{sub_model}) is no longer configured or is disabled for RLM subagents; update Settings → Agent or pass an explicit `model=` from `tools.agents.list_models()`"
                ),
            });
        }
        let Some(main_model) = self.config.agent.model.as_ref() else {
            return Err(ToolError::Validation {
                message: "no model is configured on the parent session".to_owned(),
            });
        };
        let main_provider = &self.config.agent.provider;
        if let Some(found) = eligible
            .iter()
            .find(|entry| entry.provider_id == *main_provider && entry.model_id == *main_model)
        {
            return Ok((
                found.provider_id.clone(),
                found.model_id.clone(),
                self.config.agent.reasoning.clone(),
            ));
        }
        let display = self.config.model_display_name(main_provider, main_model);
        Err(ToolError::Validation {
            message: format!(
                "default model `{display}` is disabled for RLM subagents; enable it in Settings → Models, set a default RLM model in Settings → Agent, or pass an explicit `model=` from `tools.agents.list_models()`"
            ),
        })
    }

    fn resolve_model_selector(
        &self,
        requested: &ModelSelector,
        eligible: &[EligibleModel],
    ) -> Result<(ProviderId, ModelId), ToolError> {
        let needle = requested.as_ref();
        let needle_lower = needle.to_ascii_lowercase();

        let exact_display: Vec<&EligibleModel> = eligible
            .iter()
            .filter(|entry| entry.display_name == needle)
            .collect();
        if exact_display.len() == 1 {
            return Ok((
                exact_display[0].provider_id.clone(),
                exact_display[0].model_id.clone(),
            ));
        }
        if exact_display.len() > 1 {
            return Err(ambiguous_model_error(needle, &exact_display));
        }

        let ci_display: Vec<&EligibleModel> = eligible
            .iter()
            .filter(|entry| entry.display_name.to_ascii_lowercase() == needle_lower)
            .collect();
        if ci_display.len() == 1 {
            return Ok((
                ci_display[0].provider_id.clone(),
                ci_display[0].model_id.clone(),
            ));
        }
        if ci_display.len() > 1 {
            return Err(ambiguous_model_error(needle, &ci_display));
        }

        let qualified: Vec<&EligibleModel> = eligible
            .iter()
            .filter(|entry| {
                let by_id = format!("{}/{}", entry.provider_id.as_ref(), entry.display_name)
                    .to_ascii_lowercase();
                let by_name = format!("{}/{}", entry.provider_display_name, entry.display_name)
                    .to_ascii_lowercase();
                by_id == needle_lower || by_name == needle_lower
            })
            .collect();
        if qualified.len() == 1 {
            return Ok((
                qualified[0].provider_id.clone(),
                qualified[0].model_id.clone(),
            ));
        }
        if qualified.len() > 1 {
            return Err(ambiguous_model_error(needle, &qualified));
        }

        let wire_matches: Vec<&EligibleModel> = eligible
            .iter()
            .filter(|entry| entry.model_id.as_ref() == needle)
            .collect();
        if wire_matches.len() == 1 {
            return Ok((
                wire_matches[0].provider_id.clone(),
                wire_matches[0].model_id.clone(),
            ));
        }
        if wire_matches.len() > 1 {
            if let Some(on_caller) = wire_matches
                .iter()
                .find(|entry| entry.provider_id == self.config.agent.provider)
            {
                return Ok((on_caller.provider_id.clone(), on_caller.model_id.clone()));
            }
            return Err(ambiguous_model_error(needle, &wire_matches));
        }

        for (provider_id, provider) in &self.config.providers {
            for (model_id, model_cfg) in &provider.models {
                let display = model_cfg.effective_display_name(model_id);
                let matches_disabled = display.eq_ignore_ascii_case(needle)
                    || model_id.as_ref() == needle
                    || format!("{}/{display}", provider_id.as_ref()).eq_ignore_ascii_case(needle);
                if matches_disabled {
                    if !model_cfg.rlm_enabled {
                        return Err(ToolError::Validation {
                            message: format!(
                                "model `{display}` is configured on `{provider_id}` but disabled for RLM subagents (`rlm_enabled = false`); call `tools.agents.list_models()` to see enabled models"
                            ),
                        });
                    }
                    let caps = self.resolver.capabilities(provider_id, model_id);
                    if !caps.tool_calling.value {
                        return Err(ToolError::Validation {
                            message: format!(
                                "model `{display}` does not support tool calling and cannot be used for RLM subagents"
                            ),
                        });
                    }
                }
            }
        }

        Err(ToolError::Validation {
            message: format!(
                "model `{needle}` is not configured or not enabled for RLM subagents; call `tools.agents.list_models()` to inspect available models"
            ),
        })
    }

    fn resolve_model_route(
        &self,
        model_override: Option<&ModelSelector>,
        reasoning_override: Option<&ReasoningLevel>,
    ) -> Result<(ProviderId, ModelId, Option<ReasoningLevel>), ToolError> {
        let eligible = self.eligible_rlm_models();
        let (provider_id, model_id, default_reasoning) = match model_override {
            None => self.resolve_default_rlm_route(&eligible)?,
            Some(requested) => {
                let (provider_id, model_id) = self.resolve_model_selector(requested, &eligible)?;
                let default_reasoning = if provider_id == self.config.agent.provider
                    && self.config.agent.model.as_ref() == Some(&model_id)
                {
                    self.config.agent.reasoning.clone()
                } else {
                    self.resolver
                        .capabilities(&provider_id, &model_id)
                        .reasoning
                        .value
                        .default_level()
                        .cloned()
                };
                (provider_id, model_id, default_reasoning)
            }
        };
        self.finalize_reasoning(provider_id, model_id, reasoning_override, default_reasoning)
    }

    fn finalize_reasoning(
        &self,
        provider_id: ProviderId,
        model_id: ModelId,
        reasoning_override: Option<&ReasoningLevel>,
        fallback_reasoning: Option<ReasoningLevel>,
    ) -> Result<(ProviderId, ModelId, Option<ReasoningLevel>), ToolError> {
        let capabilities = self.resolver.capabilities(&provider_id, &model_id);
        let reasoning_cap = &capabilities.reasoning.value;
        let reasoning = match reasoning_override {
            Some(level) => {
                if !reasoning_cap.supports(level) {
                    return Err(ToolError::Validation {
                        message: format!(
                            "reasoning level `{level}` is not supported by model `{}`",
                            self.config.model_display_name(&provider_id, &model_id)
                        ),
                    });
                }
                Some(level.clone())
            }
            None => fallback_reasoning
                .filter(|level| reasoning_cap.supports(level))
                .or_else(|| reasoning_cap.default_level().cloned()),
        };
        Ok((provider_id, model_id, reasoning))
    }

    fn execute_list_models(&self) -> Result<AgentsListModelsOutput, ToolError> {
        let eligible = self.eligible_rlm_models();
        let default_pair = self
            .resolve_default_rlm_route(&eligible)
            .ok()
            .map(|(provider_id, model_id, _)| (provider_id, model_id));
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for entry in &eligible {
            *counts
                .entry(entry.display_name.to_ascii_lowercase())
                .or_insert(0) += 1;
        }
        let mut models = Vec::with_capacity(eligible.len());
        for entry in eligible {
            let collides = counts
                .get(&entry.display_name.to_ascii_lowercase())
                .copied()
                .unwrap_or(0)
                > 1;
            let raw_selector = if collides {
                format!("{}/{}", entry.provider_id.as_ref(), entry.display_name)
            } else {
                entry.display_name.clone()
            };
            let selector =
                ModelSelector::try_new(raw_selector).map_err(|error| ToolError::Validation {
                    message: format!("invalid model selector for `{}`: {error}", entry.model_id),
                })?;
            let (reasoning_levels, default_reasoning) = match &entry.capabilities.reasoning.value {
                harutal_core::llm::ReasoningCapability::Unsupported => (Vec::new(), None),
                harutal_core::llm::ReasoningCapability::Supported { levels, default } => {
                    (levels.clone(), default.clone())
                }
            };
            let is_default = default_pair
                .as_ref()
                .is_some_and(|(p, m)| *p == entry.provider_id && *m == entry.model_id);
            models.push(RlmModelEntry {
                selector,
                provider: entry.provider_display_name,
                provider_id: entry.provider_id,
                is_default,
                reasoning_levels,
                default_reasoning,
                context_window: entry.capabilities.context_window.value,
                image_input: entry.capabilities.image_input.value,
                max_concurrent_requests: entry.max_concurrent_requests,
            });
        }
        Ok(AgentsListModelsOutput { models })
    }

    fn discover_child_on_disk(&self, child_id: SessionId) -> Option<DiskChildRecord> {
        let dir = SessionDir::for_session(&self.xdg.sessions_dir(), &child_id);
        let log = JsonlLog::for_session(&dir);
        if !log.path().exists() {
            return None;
        }
        let header = log.read_header().ok()?;
        let lineage = header.lineage()?.clone();
        if lineage.root_session_id != self.tree.root_session_id {
            return None;
        }
        let events = log
            .read_active_prefix()
            .map(|prefix| prefix.events)
            .unwrap_or_default();
        let route =
            latest_session_route(&events).or_else(|| self.fallback_route_from_parent_log(child_id));
        let status = last_status_from_events(&events);
        Some(DiskChildRecord {
            lineage,
            workspace_path: header.workspace,
            route,
            status,
        })
    }

    fn fallback_route_from_parent_log(&self, child_id: SessionId) -> Option<SessionRouteState> {
        let prefix = self.log.read_active_prefix().ok()?;
        let expanded = expand_context_checkpoints(&prefix.events);
        expanded.iter().rev().find_map(|env| match &env.event {
            SessionEvent::SubagentSpawned {
                child_session_id,
                provider,
                model,
                reasoning,
                permission_mode,
                ..
            } if *child_session_id == child_id => Some(SessionRouteState {
                provider: provider.clone(),
                model: model.clone(),
                reasoning: reasoning.clone(),
                permission_mode: permission_mode.unwrap_or(self.config.permissions.mode),
            }),
            _ => None,
        })
    }

    fn execute_list_agents(&self) -> AgentsListAgentsOutput {
        let eligible = self.eligible_rlm_models();
        let live_snapshot = self.tree.live_children_snapshot();
        let mut by_id: BTreeMap<SessionId, DiskChildRecord> = BTreeMap::new();

        if let Ok(entries) = std::fs::read_dir(self.xdg.sessions_dir()) {
            for entry in entries.flatten() {
                if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                    continue;
                }
                let Some(name) = entry.file_name().to_str().map(ToOwned::to_owned) else {
                    continue;
                };
                let Ok(session_id) = name.parse::<SessionId>() else {
                    continue;
                };
                if let Some(record) = self.discover_child_on_disk(session_id) {
                    by_id.insert(session_id, record);
                }
            }
        }
        for (child_id, live) in &live_snapshot {
            by_id.entry(*child_id).or_insert_with(|| DiskChildRecord {
                lineage: live.lineage.clone(),
                workspace_path: live.workspace_path.clone(),
                route: self.fallback_route_from_parent_log(*child_id),
                status: None,
            });
        }
        let known_snapshot: BTreeMap<SessionId, KnownChild> =
            lock(&self.tree.known_children).clone();
        for (child_id, known) in &known_snapshot {
            by_id.entry(*child_id).or_insert_with(|| DiskChildRecord {
                lineage: known.lineage.clone(),
                workspace_path: known.workspace_path.clone(),
                route: self.fallback_route_from_parent_log(*child_id),
                status: None,
            });
        }

        let mut agents = Vec::with_capacity(by_id.len());
        let mut children_usage = UsageStats::default();
        for (child_id, record) in by_id {
            let child_log = JsonlLog::for_session(&SessionDir::for_session(
                &self.xdg.sessions_dir(),
                &child_id,
            ));
            let usage = self.tree.session_usage(child_id, &child_log);
            children_usage = children_usage.saturating_add(usage);
            let live = live_snapshot.get(&child_id);
            let (active, live_status) = match live {
                Some(child) => {
                    let state = lock(&child.state);
                    if state.running {
                        (true, None)
                    } else {
                        (false, state.last_settled.as_ref().map(|s| s.status))
                    }
                }
                None => (false, None),
            };
            let heartbeat = live.map_or_else(SubagentHeartbeat::default, |child| {
                child.endpoint.heartbeat_snapshot()
            });
            let (model_display, model_configured, reasoning, permission_mode) =
                if let Some(route) = &record.route {
                    let configured = eligible.iter().any(|entry| {
                        entry.provider_id == route.provider && entry.model_id == route.model
                    });
                    (
                        Some(
                            self.config
                                .model_display_name(&route.provider, &route.model),
                        ),
                        configured,
                        route.reasoning.clone(),
                        Some(route.permission_mode),
                    )
                } else {
                    (None, false, None, None)
                };
            let (workspace, branch) = match &record.lineage.workspace {
                SubagentWorkspace::Inherit => (WorkspaceRequest::Inherit, None),
                SubagentWorkspace::Worktree { branch, .. } => {
                    (WorkspaceRequest::Worktree, Some(branch.clone()))
                }
            };
            let mut role = record.lineage.role.clone();
            if let Some(role) = &mut role {
                redact_subagent_role(&lock(&self.redactor), role);
            }
            agents.push(RlmAgentEntry {
                agent_id: child_id,
                name: record.lineage.name,
                role,
                depth: record.lineage.depth,
                active,
                status: if active {
                    None
                } else {
                    live_status.or(record.status)
                },
                model: model_display,
                model_configured,
                reasoning,
                workspace,
                branch,
                permission_mode,
                board: record.lineage.board,
                usage,
                heartbeat,
            });
        }
        let root_log = JsonlLog::for_session(&SessionDir::for_session(
            &self.xdg.sessions_dir(),
            &self.tree.root_session_id,
        ));
        let root_usage = if root_log.path().exists() {
            self.tree
                .session_usage(self.tree.root_session_id, &root_log)
        } else if self.lineage.is_none() {
            self.tree.session_usage(self.session_id, &self.log)
        } else {
            UsageStats::default()
        };
        AgentsListAgentsOutput {
            agents,
            tree_usage: root_usage.saturating_add(children_usage),
        }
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

    fn ensure_data_in_caller_blobs(
        &self,
        payload: Option<DataPayloadRef>,
        parent_session_id: Option<SessionId>,
    ) -> Option<DataPayloadRef> {
        let payload = payload?;
        let DataPayloadRef::Blob { digest, .. } = &payload else {
            return Some(payload);
        };
        if self.blobs.read_data_value(digest).is_ok() {
            return Some(payload);
        }
        let parent_id = parent_session_id?;
        let parent_dir = SessionDir::for_session(&self.xdg.sessions_dir(), &parent_id);
        let parent_blobs = BlobStore::with_limits(
            parent_dir,
            BlobLimits {
                max_image_bytes: self.config.limits.max_image_bytes,
                max_pixels: BlobLimits::default().max_pixels,
            },
        );
        let value = parent_blobs.read_data_value(digest).ok()?;
        self.blobs
            .store_data_payload(value, self.config.limits.subagent_max_data_bytes)
            .ok()
    }

    fn live_usage_for(&self, child_id: SessionId) -> UsageStats {
        let dir = SessionDir::for_session(&self.xdg.sessions_dir(), &child_id);
        let log = JsonlLog::for_session(&dir);
        let events = log
            .read_active_prefix()
            .map(|prefix| prefix.events)
            .unwrap_or_default();
        let last_turn_start = events
            .iter()
            .rposition(|env| matches!(env.event, SessionEvent::TurnStart { .. }))
            .unwrap_or(0);
        summarize_child_turn(&events[last_turn_start..]).1
    }

    fn latest_parent_settled_event(
        &self,
        parent_session_id: SessionId,
        child_id: SessionId,
    ) -> Option<SettledSnapshot> {
        let dir = SessionDir::for_session(&self.xdg.sessions_dir(), &parent_session_id);
        let log = JsonlLog::for_session(&dir);
        let events = if log.path().exists() {
            log.read_active_prefix()
                .map(|prefix| prefix.events)
                .unwrap_or_default()
        } else {
            self.log
                .read_active_prefix()
                .map(|prefix| prefix.events)
                .unwrap_or_default()
        };
        let expanded = expand_context_checkpoints(&events);
        expanded.iter().rev().find_map(|env| match &env.event {
            SessionEvent::SubagentSettled {
                child_session_id,
                status,
                usage,
                duration,
                diff_summary,
                data_ref,
                ..
            } if *child_session_id == child_id => Some(SettledSnapshot {
                status: *status,
                text: String::new(),
                data_ref: data_ref.clone(),
                branch: None,
                diff_summary: diff_summary.clone(),
                usage: *usage,
                duration: *duration,
            }),
            _ => None,
        })
    }

    fn execute_get_result(&self, agent_id: SessionId) -> Result<AgentsGetResultOutput, ToolError> {
        let live = self.tree.live_child(agent_id);
        if let Some(live) = live {
            let lineage = live.lineage.clone();
            let (running, settled, heartbeat) = {
                let state = lock(&live.state);
                (
                    state.running,
                    state.last_settled.clone(),
                    live.endpoint.heartbeat_snapshot(),
                )
            };
            if let Some(settled) = settled {
                let data = self.ensure_data_in_caller_blobs(
                    settled.data_ref.clone(),
                    Some(lineage.parent_session_id),
                );
                return Ok(AgentsGetResultOutput {
                    agent_id,
                    name: lineage.name.clone(),
                    // Report running whenever a new turn is active even when an earlier
                    // settled turn exists, so callers never mistake stale text/data for
                    // completion of a follow-up or resume.
                    status: if running {
                        AgentRunStatus::Running
                    } else {
                        AgentRunStatus::from(settled.status)
                    },
                    text: Some(settled.text),
                    data,
                    branch: settled.branch,
                    diff_summary: settled.diff_summary,
                    usage: settled.usage,
                    duration: settled.duration,
                });
            }
            let branch = lineage.workspace.branch().cloned();
            return Ok(AgentsGetResultOutput {
                agent_id,
                name: lineage.name,
                status: AgentRunStatus::Running,
                text: None,
                data: None,
                branch,
                diff_summary: None,
                usage: self.live_usage_for(agent_id),
                duration: heartbeat.elapsed,
            });
        }

        let known = lock(&self.tree.known_children).get(&agent_id).cloned();
        let disk = self.discover_child_on_disk(agent_id);
        let lineage = known
            .as_ref()
            .map(|child| child.lineage.clone())
            .or_else(|| disk.as_ref().map(|record| record.lineage.clone()))
            .ok_or_else(|| ToolError::Validation {
                message: format!("unknown child session `{agent_id}` in this root tree"),
            })?;
        let settled = self.latest_parent_settled_event(lineage.parent_session_id, agent_id);
        let child_dir = SessionDir::for_session(&self.xdg.sessions_dir(), &agent_id);
        let child_log = JsonlLog::for_session(&child_dir);
        let child_events = child_log
            .read_active_prefix()
            .map(|prefix| prefix.events)
            .unwrap_or_default();
        let (text, usage, turn_end) = summarize_child_turn(&child_events);
        let branch = lineage.workspace.branch().cloned();
        if let Some(mut settled) = settled {
            if settled.text.is_empty() {
                settled.text = text;
            }
            if settled.branch.is_none() {
                settled.branch = branch;
            }
            let data = self.ensure_data_in_caller_blobs(
                settled.data_ref.clone(),
                Some(lineage.parent_session_id),
            );
            return Ok(AgentsGetResultOutput {
                agent_id,
                name: lineage.name,
                status: AgentRunStatus::from(settled.status),
                text: Some(settled.text),
                data,
                branch: settled.branch,
                diff_summary: settled.diff_summary,
                usage: settled.usage,
                duration: settled.duration,
            });
        }
        let status = match turn_end {
            Some(TurnEndReason::Complete) => AgentRunStatus::Completed,
            Some(TurnEndReason::Limit) => AgentRunStatus::MaxStepsReached,
            Some(TurnEndReason::Cancelled | TurnEndReason::Interrupted) => {
                AgentRunStatus::Cancelled
            }
            Some(TurnEndReason::Error) | None => AgentRunStatus::Failed,
        };
        Ok(AgentsGetResultOutput {
            agent_id,
            name: lineage.name,
            status,
            text: if text.is_empty() { None } else { Some(text) },
            data: None,
            branch,
            diff_summary: None,
            usage,
            duration: Duration::ZERO,
        })
    }

    fn execute_cancel(&self, agent_id: SessionId) -> Result<AgentsCancelOutput, ToolError> {
        let known = self.tree.live_child(agent_id).is_some()
            || lock(&self.tree.known_children).contains_key(&agent_id)
            || self.discover_child_on_disk(agent_id).is_some();
        if !known {
            return Err(ToolError::Validation {
                message: format!("unknown child session `{agent_id}` in this root tree"),
            });
        }
        let (cancelled, descendants_cancelled) = self.tree.cancel_subtree(agent_id, true);
        Ok(AgentsCancelOutput {
            agent_id,
            cancelled,
            descendants_cancelled,
        })
    }

    fn parse_mentions(&self, body: &str) -> Result<Vec<SwarmMention>, ToolError> {
        let live = self.tree.live_children_snapshot();
        let joined_names: BTreeSet<SubagentName> = live
            .values()
            .filter(|child| child.lineage.board.is_joined())
            .map(|child| child.lineage.name.clone())
            .collect();
        let mut mentions = Vec::new();
        let mut chars = body.char_indices().peekable();
        let mut prev: Option<char> = None;
        while let Some((index, ch)) = chars.next() {
            if ch != '@' || prev.is_some_and(|p| p.is_ascii_alphanumeric() || p == '_' || p == '-')
            {
                prev = Some(ch);
                continue;
            }
            let start = index + ch.len_utf8();
            let mut end = start;
            let mut last = Some('@');
            while let Some((_, next)) = chars.peek() {
                if next.is_ascii_alphanumeric() || *next == '-' || *next == '_' {
                    end += next.len_utf8();
                    last = Some(*next);
                    chars.next();
                } else {
                    break;
                }
            }
            prev = last;
            if end == start {
                continue;
            }
            let token = &body[start..end];
            let mention = match token {
                "lead" => SwarmMention::Lead,
                "all" => SwarmMention::All,
                _ => {
                    let name = SubagentName::try_new(token).map_err(|_error| ToolError::Validation {
                        message: format!(
                            "unknown Swarm Board mention target `@{token}`; use `@lead`, `@all`, or a joined child roster name"
                        ),
                    })?;
                    if !joined_names.contains(&name) {
                        return Err(ToolError::Validation {
                            message: format!(
                                "unknown Swarm Board mention target `@{token}`; joined child names: {}",
                                if joined_names.is_empty() {
                                    "none".to_owned()
                                } else {
                                    joined_names
                                        .iter()
                                        .map(ToString::to_string)
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                }
                            ),
                        });
                    }
                    SwarmMention::Agent { name }
                }
            };
            if !mentions.contains(&mention) {
                mentions.push(mention);
            }
        }
        Ok(mentions)
    }

    fn ensure_board_joined(&self, tool: &str) -> Result<(), ToolError> {
        if let Some(lineage) = &self.lineage
            && !lineage.board.is_joined()
        {
            return Err(ToolError::PermissionDenied {
                tool: canonical_tool_name(tool),
                reason: "this child is isolated from the Swarm Board (`board=False`)".to_owned(),
            });
        }
        Ok(())
    }

    /// Reads all Swarm Board posts from the root append-only log in ascending `seq` order.
    fn read_board_posts(&self) -> Result<Vec<SwarmPostEntry>, ToolError> {
        let root_log = JsonlLog::for_session(&SessionDir::for_session(
            &self.xdg.sessions_dir(),
            &self.tree.root_session_id,
        ));
        let log = if root_log.path().exists() {
            root_log
        } else if self.log.path().exists() {
            self.log.clone()
        } else {
            return Ok(Vec::new());
        };
        let prefix = log.read_valid_prefix().map_err(|error| ToolError::Io {
            message: format!("failed to read Swarm Board log: {error}"),
        })?;
        let mut posts: Vec<SwarmPostEntry> = prefix
            .events
            .into_iter()
            .filter_map(|envelope| match envelope.event {
                SessionEvent::SwarmPost {
                    post_id,
                    author_session_id,
                    author,
                    body,
                    mentions,
                    reply_to,
                } => Some(SwarmPostEntry {
                    seq: envelope.seq,
                    post_id,
                    author_session_id,
                    author,
                    body,
                    mentions,
                    reply_to,
                }),
                _ => None,
            })
            .collect();
        posts.sort_by_key(|post| post.seq);
        Ok(posts)
    }

    /// Formats the active `Joined` peer roster prepended to new board children.
    fn active_peer_roster_block(
        &self,
        child_session_id: SessionId,
        child_lineage: &SubagentLineage,
    ) -> String {
        let mut peers: BTreeMap<SessionId, SubagentLineage> = BTreeMap::new();
        let live_snapshot = self.tree.live_children_snapshot();
        for (peer_id, peer) in &live_snapshot {
            if *peer_id == child_session_id
                || !peer.lineage.board.is_joined()
                || peer.lineage.name == child_lineage.name
                || peer.cancel_token().is_cancelled()
                || self.tree.is_cancelled(*peer_id)
            {
                continue;
            }
            peers.insert(*peer_id, peer.lineage.clone());
        }
        for (peer_id, known) in lock(&self.tree.known_children).iter() {
            if *peer_id == child_session_id
                || !known.lineage.board.is_joined()
                || known.lineage.name == child_lineage.name
                || self.tree.is_cancelled(*peer_id)
                || live_snapshot
                    .get(peer_id)
                    .is_some_and(|live| live.cancel_token().is_cancelled())
            {
                continue;
            }
            peers
                .entry(*peer_id)
                .or_insert_with(|| known.lineage.clone());
        }
        let mut ordered: Vec<&SubagentLineage> = peers.values().collect();
        ordered.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then_with(|| left.parent_session_id.cmp(&right.parent_session_id))
        });
        let mut out = String::new();
        if ordered.is_empty() {
            out.push_str(
                "[Active Swarm Board peers: none currently joined. Refresh with tools.agents.list_agents().]\n",
            );
        } else {
            out.push_str(
                "[Active Swarm Board peer roster (other Joined peers in this root tree; refresh via tools.agents.list_agents(), address via @<name>):]\n",
            );
            let redactor = lock(&self.redactor);
            for lineage in ordered {
                let role = lineage
                    .role
                    .as_ref()
                    .map_or_else(|| "none set".to_owned(), |r| redactor.redact(r.as_ref()));
                out.push_str(&format!("- {} (role: {role})\n", lineage.name));
            }
        }
        if let Some(role) = &child_lineage.role {
            let redacted = lock(&self.redactor).redact(role.as_ref());
            out.push_str(&format!("Your roster role: {redacted}.\n"));
        }
        out.push('\n');
        out
    }

    fn dispatch_swarm_post(&self, post: &SwarmPostEntry) {
        if self.tree.budget_exceeded_live().is_some() {
            return;
        }
        let live = self.tree.live_children_snapshot();
        let mut recipients: Vec<(SessionId, bool)> = Vec::new();
        for mention in &post.mentions {
            match mention {
                SwarmMention::Lead => {
                    recipients.push((self.tree.root_session_id, true));
                }
                SwarmMention::All => {
                    recipients.push((self.tree.root_session_id, true));
                    for (child_id, child) in &live {
                        if child.lineage.board.is_joined() {
                            recipients.push((*child_id, false));
                        }
                    }
                }
                SwarmMention::Agent { name } => {
                    if let Some((child_id, _)) = live.iter().find(|(_, child)| {
                        child.lineage.board.is_joined() && child.lineage.name == *name
                    }) {
                        recipients.push((*child_id, false));
                    }
                }
            }
        }
        if matches!(&post.author, SwarmAuthor::Lead) {
            self.tree.reset_autonomous_hops();
        }
        let mut seen: BTreeSet<SessionId> = BTreeSet::new();
        let hop_limit = self.config.limits.swarm_max_autonomous_hops.get();
        for (recipient_id, is_root) in recipients {
            if recipient_id == post.author_session_id || !seen.insert(recipient_id) {
                continue;
            }
            if matches!(&post.author, SwarmAuthor::Agent { .. })
                && !is_root
                && !self.tree.try_autonomous_hop(hop_limit)
            {
                continue;
            }
            let item = InboundItem::BoardPost {
                seq: post.seq,
                post_id: post.post_id,
                author: post.author.clone(),
                body: post.body.clone(),
                mentions: post.mentions.clone(),
                reply_to: post.reply_to,
            };
            let _ignored = self.tree.deliver_to_session(recipient_id, item);
        }
    }

    fn execute_swarm_post(
        &self,
        args: &SwarmPostArgs,
        cancel: &CancelToken,
    ) -> Result<SwarmPostOutput, ToolError> {
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        self.ensure_board_joined("swarm.post")?;
        if let Some(reply_to) = args.reply_to {
            let existing = self.read_board_posts()?;
            if !existing.iter().any(|post| post.post_id == reply_to) {
                return Err(ToolError::Validation {
                    message: format!("unknown Swarm Board reply_to post id `{reply_to}`"),
                });
            }
        }
        let mentions = self.parse_mentions(&args.body)?;
        let (author, author_session_id) = match &self.lineage {
            None => (SwarmAuthor::Lead, self.tree.root_session_id),
            Some(lineage) => (
                SwarmAuthor::Agent {
                    name: lineage.name.clone(),
                },
                self.session_id,
            ),
        };
        let sink = self.tree.root_sink().ok_or_else(|| ToolError::Io {
            message: "Swarm Board root session sink is unavailable".to_owned(),
        })?;
        let post_id = next_swarm_post_id();
        let redacted_body = lock(&self.redactor).redact(&args.body);
        let event = SessionEvent::SwarmPost {
            post_id,
            author_session_id,
            author: author.clone(),
            body: redacted_body.clone(),
            mentions: mentions.clone(),
            reply_to: args.reply_to,
        };
        let seqs = sink.append_batch(std::slice::from_ref(&event))?;
        let seq = seqs.first().copied().ok_or_else(|| ToolError::Io {
            message: "Swarm Board append returned no sequence number".to_owned(),
        })?;
        self.dispatch_swarm_post(&SwarmPostEntry {
            seq,
            post_id,
            author_session_id,
            author,
            body: redacted_body,
            mentions: mentions.clone(),
            reply_to: args.reply_to,
        });
        Ok(SwarmPostOutput {
            post_id,
            seq,
            mentions,
        })
    }

    fn execute_swarm_read(&self, args: SwarmReadArgs) -> Result<SwarmReadOutput, ToolError> {
        self.ensure_board_joined("swarm.read")?;
        let all_posts = self.read_board_posts()?;
        let limit = args.limit.map_or(50_usize, |limit| {
            usize::try_from(limit.get()).unwrap_or(usize::MAX)
        });
        let caller_session_id = self.session_id;
        let is_lead = self.lineage.is_none();
        let caller_name = self.lineage.as_ref().map(|lineage| lineage.name.clone());
        let is_caller_author = |post: &SwarmPostEntry| {
            post.author_session_id == caller_session_id
                || (is_lead
                    && post.author_session_id == self.tree.root_session_id
                    && matches!(post.author, SwarmAuthor::Lead))
        };
        let caller_post_ids: BTreeSet<SwarmPostId> = all_posts
            .iter()
            .filter(|post| is_caller_author(post))
            .map(|post| post.post_id)
            .collect();
        let unknown_thread = args
            .reply_to
            .is_some_and(|target_id| !all_posts.iter().any(|post| post.post_id == target_id));
        if unknown_thread {
            return Ok(SwarmReadOutput { posts: Vec::new() });
        }
        let mut thread_ids: Option<BTreeSet<SwarmPostId>> = args.reply_to.map(|target_id| {
            let mut ids = BTreeSet::new();
            ids.insert(target_id);
            ids
        });
        if let Some(ids) = thread_ids.as_mut() {
            let mut changed = true;
            while changed {
                changed = false;
                for post in &all_posts {
                    if let Some(reply_to) = post.reply_to
                        && ids.contains(&reply_to)
                        && ids.insert(post.post_id)
                    {
                        changed = true;
                    }
                }
            }
        }
        let mut posts = Vec::new();
        for post in &all_posts {
            if let Some(since) = args.since_seq
                && post.seq <= since
            {
                continue;
            }
            if args.for_me {
                let mentions_caller = post.mentions.iter().any(|mention| {
                    matches!(mention, SwarmMention::All)
                        || (is_lead && matches!(mention, SwarmMention::Lead))
                        || caller_name
                            .as_ref()
                            .is_some_and(|name| mention.target_name() == Some(name))
                });
                let replies_to_caller = post
                    .reply_to
                    .is_some_and(|reply_to| caller_post_ids.contains(&reply_to));
                if !(is_caller_author(post) || mentions_caller || replies_to_caller) {
                    continue;
                }
            }
            if let Some(ids) = &thread_ids
                && !ids.contains(&post.post_id)
            {
                continue;
            }
            posts.push(post.clone());
            if posts.len() >= limit {
                break;
            }
        }
        Ok(SwarmReadOutput { posts })
    }

    async fn execute_spawn_rlm(
        &self,
        ctx: &ToolContext,
        args: AgentsSpawnRlmArgs,
        cancel: CancelToken,
    ) -> Result<AgentsSpawnRlmOutput, ToolError> {
        if cancel.is_cancelled() || self.tree.is_cancelled(self.session_id) {
            return Err(ToolError::Cancelled);
        }
        if let Some((used, limit)) = self
            .tree
            .budget_exceeded(self.config.limits.subagent_tree_max_tokens)
        {
            return Err(ToolError::BudgetExceeded { used, limit });
        }
        let next_depth = match args.seed {
            SpawnSeedRequest::Resume { .. } => None,
            SpawnSeedRequest::Fresh | SpawnSeedRequest::Fork => {
                let candidate = SubagentDepth::next_from(self.depth()).map_err(|error| {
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
        if let Some(requested_perm) = args.permissions
            && !requested_perm.is_within(ctx.permission_mode)
        {
            return Err(ToolError::PermissionDenied {
                tool: canonical_tool_name("agents.spawn_rlm"),
                reason: format!(
                    "requested permission mode `{}` exceeds caller mode `{}`",
                    requested_perm.as_str(),
                    ctx.permission_mode.as_str()
                ),
            });
        }

        let (previous_route, resumed_disk_record) = match args.seed {
            SpawnSeedRequest::Resume {
                child_session_id: resume_id,
            } => {
                let disk = self.discover_child_on_disk(resume_id);
                let route = disk
                    .as_ref()
                    .and_then(|record| record.route.clone())
                    .or_else(|| self.fallback_route_from_parent_log(resume_id));
                (route, disk)
            }
            SpawnSeedRequest::Fresh | SpawnSeedRequest::Fork => (None, None),
        };

        let eligible = self.eligible_rlm_models();
        let (provider_id, model_id, reasoning) = match (&args.seed, args.model.as_ref()) {
            (SpawnSeedRequest::Resume { child_session_id }, None) => {
                if let Some(prev) = &previous_route {
                    let still_eligible = eligible.iter().any(|entry| {
                        entry.provider_id == prev.provider && entry.model_id == prev.model
                    });
                    if !still_eligible {
                        let display = self.config.model_display_name(&prev.provider, &prev.model);
                        return Err(ToolError::Validation {
                            message: format!(
                                "child session `{child_session_id}` previously used model `{display}` ({}/{}), which is no longer configured or is disabled for RLM subagents; call `tools.agents.list_models()` and pass `model=...` to swap it",
                                prev.provider, prev.model
                            ),
                        });
                    }
                    self.finalize_reasoning(
                        prev.provider.clone(),
                        prev.model.clone(),
                        args.reasoning.as_ref(),
                        prev.reasoning.clone(),
                    )?
                } else {
                    self.resolve_model_route(None, args.reasoning.as_ref())?
                }
            }
            _ => self.resolve_model_route(args.model.as_ref(), args.reasoning.as_ref())?,
        };
        let model_display = self.config.model_display_name(&provider_id, &model_id);

        let effective_permission_mode = match args.permissions {
            Some(requested) => requested,
            None => match &previous_route {
                Some(prev) if prev.permission_mode.is_within(ctx.permission_mode) => {
                    prev.permission_mode
                }
                _ => ctx.permission_mode,
            },
        };

        let active_guard = self
            .tree
            .try_acquire_child_slot(self.config.limits.subagent_max_active)?;

        if let SpawnSeedRequest::Resume {
            child_session_id: resume_id,
        } = args.seed
            && let Some(live) = self.tree.live_child(resume_id)
        {
            if live.is_running() {
                return Err(ToolError::Validation {
                    message: format!(
                        "cannot resume `{resume_id}`: child session is currently active"
                    ),
                });
            }
            let child_dir = SessionDir::for_session(&self.xdg.sessions_dir(), &resume_id);
            let child_log = JsonlLog::for_session(&child_dir);
            let prior_events = child_log
                .read_active_prefix()
                .map(|prefix| prefix.events)
                .unwrap_or_default();
            let mut child_config = self.config.clone();
            child_config.agent.provider = provider_id.clone();
            child_config.agent.model = Some(model_id.clone());
            child_config.agent.reasoning = reasoning.clone();
            child_config.agent.max_steps_per_turn = args
                .max_steps
                .unwrap_or(self.config.limits.subagent_default_max_steps);
            child_config.permissions.mode = effective_permission_mode;
            let is_model_swap = previous_route
                .as_ref()
                .is_some_and(|prev| prev.provider != provider_id || prev.model != model_id);
            let needs_swap_compaction = if is_model_swap && !prior_events.is_empty() {
                self.evaluate_swap_compaction(
                    &child_config,
                    &provider_id,
                    &model_id,
                    &prior_events,
                    args.compact_handoff,
                )?
            } else {
                false
            };
            let route_changed = previous_route.as_ref().is_none_or(|prev| {
                prev.provider != provider_id
                    || prev.model != model_id
                    || prev.reasoning != reasoning
                    || prev.permission_mode != effective_permission_mode
            });
            if route_changed {
                append_fork_events(
                    &child_log,
                    &[SessionEvent::SessionRoute {
                        provider: provider_id.clone(),
                        model: model_id.clone(),
                        reasoning: reasoning.clone(),
                        permission_mode: effective_permission_mode,
                    }],
                )?;
            }
            self.sink.append_batch(&[SessionEvent::SubagentSpawned {
                child_session_id: resume_id,
                lineage: live.lineage.clone(),
                provider: provider_id.clone(),
                model: model_id.clone(),
                reasoning: reasoning.clone(),
                seed: SubagentSeed::Resume {
                    child_session_id: resume_id,
                },
                context_ref: None,
                permission_mode: Some(effective_permission_mode),
            }])?;
            {
                let mut state = lock(&live.state);
                state.running = true;
            }
            if live
                .command_tx
                .send(ChildDriverCommand::RunPrompt {
                    text: args.prompt.clone(),
                    config_update: Some(Box::new(child_config)),
                    run_swap_compaction: needs_swap_compaction,
                    timeout: args.timeout,
                    guard: Some(active_guard),
                })
                .is_err()
            {
                lock(&live.state).running = false;
                return Err(ToolError::Io {
                    message: "child session driver is no longer running".to_owned(),
                });
            }
            return Ok(AgentsSpawnRlmOutput {
                agent_id: resume_id,
                name: live.lineage.name.clone(),
                role: live.lineage.role.clone(),
                status: AgentRunStatus::Running,
                model: model_display,
                reasoning,
                workspace: workspace_request(&live.lineage.workspace),
                branch: live.lineage.workspace.branch().cloned(),
                permission_mode: effective_permission_mode,
                board: live.lineage.board,
            });
        }

        // Fresh, Fork, or cold Resume: build a new child actor + driver.
        let (
            child_session_id,
            child_lineage,
            child_workspace_path,
            child_cargo_target_dir,
            child_rustc_wrapper,
            seed,
            fork_events,
            hydrated_context,
            started_context_ref,
        ) = match args.seed {
            SpawnSeedRequest::Resume {
                child_session_id: resume_id,
            } => {
                let known = lock(&self.tree.known_children).get(&resume_id).cloned();
                let disk = resumed_disk_record;
                let lineage = known
                        .as_ref()
                        .map(|child| child.lineage.clone())
                        .or_else(|| disk.as_ref().map(|record| record.lineage.clone()))
                        .ok_or_else(|| ToolError::Validation {
                            message: format!(
                                "cannot resume `{resume_id}`: unknown child session in this session tree"
                            ),
                        })?;
                let workspace_path = known
                    .as_ref()
                    .map(|child| child.workspace_path.clone())
                    .or_else(|| disk.as_ref().map(|record| record.workspace_path.clone()))
                    .unwrap_or_else(|| self.workspace.clone());
                let (cargo_target_dir, rustc_wrapper) = known
                    .as_ref()
                    .map(|child| (child.cargo_target_dir.clone(), child.rustc_wrapper.clone()))
                    .unwrap_or_else(|| match lineage.workspace {
                        SubagentWorkspace::Inherit => {
                            (self.cargo_target_dir.clone(), self.rustc_wrapper.clone())
                        }
                        SubagentWorkspace::Worktree { .. } => resolve_worktree_cargo_env(
                            &self.tree.root_workspace,
                            &workspace_path,
                            self.config.limits.worktree_cargo_target,
                        ),
                    });
                let context_ref = self.find_spawn_context_ref(resume_id);
                let hydrated = match &context_ref {
                    Some(payload) => {
                        let mut value = self.hydrate_payload(payload)?;
                        let redactor = lock(&self.redactor);
                        redact_memory_value(&redactor, &mut value);
                        Some(value)
                    }
                    None => None,
                };
                self.tree.clear_cancelled(resume_id);
                lock(&self.tree.known_children).insert(
                    resume_id,
                    KnownChild {
                        lineage: lineage.clone(),
                        workspace_path: workspace_path.clone(),
                        cargo_target_dir: cargo_target_dir.clone(),
                        rustc_wrapper: rustc_wrapper.clone(),
                    },
                );
                (
                    resume_id,
                    lineage,
                    workspace_path,
                    cargo_target_dir,
                    rustc_wrapper,
                    SubagentSeed::Resume {
                        child_session_id: resume_id,
                    },
                    Vec::new(),
                    hydrated,
                    context_ref,
                )
            }
            SpawnSeedRequest::Fresh | SpawnSeedRequest::Fork => {
                let depth = next_depth.unwrap_or(SubagentDepth::new(NonZeroU32::MIN));
                let (seed, fork_events) = match args.seed {
                    SpawnSeedRequest::Fork => {
                        let (parent_seq, events) = self.collect_fork_prefix()?;
                        (SubagentSeed::Fork { parent_seq }, events)
                    }
                    SpawnSeedRequest::Fresh | SpawnSeedRequest::Resume { .. } => {
                        (SubagentSeed::Fresh, Vec::new())
                    }
                };
                let name = self.tree.allocate_name(args.name.clone());
                let child_session_id = next_session_id();
                let workspace_setup = match args.workspace {
                    WorkspaceRequest::Inherit => Ok((
                        SubagentWorkspace::Inherit,
                        self.workspace.clone(),
                        self.cargo_target_dir.clone(),
                        self.rustc_wrapper.clone(),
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
                let (subagent_workspace, workspace_path, cargo_target_dir, rustc_wrapper) =
                    match workspace_setup {
                        Ok(setup) => setup,
                        Err(error) => {
                            self.tree.release_name(&name);
                            return Err(error);
                        }
                    };
                let mut redacted_role = args.role.clone();
                if let Some(role) = &mut redacted_role {
                    redact_subagent_role(&lock(&self.redactor), role);
                }
                let lineage = SubagentLineage {
                    root_session_id: self.tree.root_session_id,
                    parent_session_id: self.session_id,
                    depth,
                    name: name.clone(),
                    role: redacted_role,
                    workspace: subagent_workspace,
                    board: args.board,
                };
                let hydrated = match &args.context {
                    Some(payload) => match self.hydrate_payload(payload) {
                        Ok(mut value) => {
                            let redactor = lock(&self.redactor);
                            redact_memory_value(&redactor, &mut value);
                            Some(value)
                        }
                        Err(error) => {
                            self.tree.release_name(&name);
                            return Err(error);
                        }
                    },
                    None => None,
                };
                lock(&self.tree.known_children).insert(
                    child_session_id,
                    KnownChild {
                        lineage: lineage.clone(),
                        workspace_path: workspace_path.clone(),
                        cargo_target_dir: cargo_target_dir.clone(),
                        rustc_wrapper: rustc_wrapper.clone(),
                    },
                );
                (
                    child_session_id,
                    lineage,
                    workspace_path,
                    cargo_target_dir,
                    rustc_wrapper,
                    seed,
                    fork_events,
                    hydrated,
                    args.context.clone(),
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
        child_config.permissions.mode = effective_permission_mode;

        let child_dir = SessionDir::for_session(&self.xdg.sessions_dir(), &child_session_id);
        child_dir.ensure_layout().map_err(|error| ToolError::Io {
            message: format!("failed to create child session directory: {error}"),
        })?;
        let child_log = JsonlLog::for_session(&child_dir);
        let prior_child_events = if child_log.path().exists() {
            child_log
                .read_active_prefix()
                .map(|prefix| prefix.events)
                .unwrap_or_default()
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
            Vec::new()
        };

        let is_model_swap = matches!(args.seed, SpawnSeedRequest::Resume { .. })
            && previous_route
                .as_ref()
                .is_some_and(|prev| prev.provider != provider_id || prev.model != model_id);
        let needs_swap_compaction = if is_model_swap && !prior_child_events.is_empty() {
            self.evaluate_swap_compaction(
                &child_config,
                &provider_id,
                &model_id,
                &prior_child_events,
                args.compact_handoff,
            )?
        } else {
            false
        };
        let route_changed = previous_route.as_ref().is_none_or(|prev| {
            prev.provider != provider_id
                || prev.model != model_id
                || prev.reasoning != reasoning
                || prev.permission_mode != effective_permission_mode
        });
        if route_changed {
            append_fork_events(
                &child_log,
                &[SessionEvent::SessionRoute {
                    provider: provider_id.clone(),
                    model: model_id.clone(),
                    reasoning: reasoning.clone(),
                    permission_mode: effective_permission_mode,
                }],
            )?;
        }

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
            provider: provider_id.clone(),
            model: model_id.clone(),
            reasoning: reasoning.clone(),
            seed,
            context_ref: started_context_ref.clone(),
            permission_mode: Some(effective_permission_mode),
        }])?;

        let child_sink: Arc<dyn EventSink> = Arc::new(SessionEventSink::new(child_log.clone()));
        let child_reset_sink = Arc::new(SessionResetSink::new(
            child_session_id,
            Arc::clone(&child_sink),
        ));
        let master_cancel = CancelToken::new();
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
                cancel: Arc::new(Mutex::new(master_cancel.clone())),
                reset_sink: child_reset_sink,
                child_observer: self.child_observer.clone(),
            },
            SessionRole::Child(Box::new(ChildSessionOptions {
                lineage: child_lineage.clone(),
                tree: Arc::clone(&self.tree),
                forwarded_approvals: ForwardedApprovals {
                    parent: Arc::clone(&self.parent_approvals),
                    child_session_id,
                    child_name: child_lineage.name.clone(),
                },
                subagent_context: hydrated_context,
                result_slot: Arc::clone(&child_result_slot),
                cargo_target_dir: child_cargo_target_dir,
                rustc_wrapper: child_rustc_wrapper,
            })),
        )
        .map_err(|error| ToolError::Io {
            message: format!("failed to initialize child subagent actor: {error}"),
        })?;

        child_actor
            .ensure_prompt_and_instructions_logged()
            .map_err(|error| ToolError::Io {
                message: format!("failed to record child prompt/instruction events: {error}"),
            })?;

        if !fork_events.is_empty() {
            append_fork_events(&child_log, &fork_events)?;
        }

        let base_prompt = match &started_context_ref {
            Some(context_ref) => format!(
                "[RLM context is available in Python as top-level variable `context`: {}. Inspect it programmatically in `run_code` instead of assuming its contents.]\n\n{}",
                context_ref.prompt_metadata_summary(),
                args.prompt
            ),
            None => args.prompt.clone(),
        };
        // Role is immutable across resume; live resume above keeps its existing conversation and
        // does not receive a fresh roster preamble, while cold resume starts a new driver.
        let child_prompt = if child_lineage.board.is_joined() {
            format!(
                "{}{base_prompt}",
                self.active_peer_roster_block(child_session_id, &child_lineage)
            )
        } else {
            base_prompt
        };

        let endpoint = child_actor.endpoint();
        let wake_rx = child_actor.take_wake_receiver();
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let live = Arc::new(LiveChild {
            session_id: child_session_id,
            lineage: child_lineage.clone(),
            workspace_path: child_workspace_path.clone(),
            endpoint: Arc::clone(&endpoint),
            cancel: Mutex::new(master_cancel),
            state: Mutex::new(LiveChildState {
                running: true,
                last_settled: None,
            }),
            command_tx,
        });
        self.tree.register_live_child(&live);

        let driver_setup = crate::tools::child_driver::ChildDriverSetup {
            actor: child_actor,
            wake_rx,
            command_rx,
            live: Arc::clone(&live),
            tree: Arc::clone(&self.tree),
            runtime: Arc::clone(&self.runtime),
            parent_sink: Arc::clone(&self.sink),
            parent_blobs: Arc::clone(&self.blobs),
            redactor: Arc::clone(&self.redactor),
            xdg: self.xdg.clone(),
            parent_config: self.config.clone(),
            child_dir,
            child_log,
            result_slot: Arc::clone(&child_result_slot),
            child_observer: self.child_observer.clone(),
            initial_command: Some(ChildDriverCommand::RunPrompt {
                text: child_prompt,
                config_update: None,
                run_swap_compaction: needs_swap_compaction,
                timeout: args.timeout,
                guard: None,
            }),
            initial_guard: Some(active_guard),
        };
        crate::tools::child_driver::spawn_child_driver(driver_setup);

        Ok(AgentsSpawnRlmOutput {
            agent_id: child_session_id,
            name: child_lineage.name,
            role: child_lineage.role.clone(),
            status: AgentRunStatus::Running,
            model: model_display,
            reasoning,
            workspace: workspace_request(&child_lineage.workspace),
            branch: child_lineage.workspace.branch().cloned(),
            permission_mode: effective_permission_mode,
            board: child_lineage.board,
        })
    }

    fn find_spawn_context_ref(&self, child_id: SessionId) -> Option<DataPayloadRef> {
        let find_in = |log: &JsonlLog| -> Option<DataPayloadRef> {
            let events = log.read_active_prefix().ok()?.events;
            let expanded = expand_context_checkpoints(&events);
            expanded.iter().rev().find_map(|env| match &env.event {
                SessionEvent::SubagentSpawned {
                    child_session_id,
                    context_ref: Some(payload),
                    ..
                } if *child_session_id == child_id => Some(payload.clone()),
                _ => None,
            })
        };
        if let Some(found) = find_in(&self.log) {
            return Some(found);
        }
        let root_dir =
            SessionDir::for_session(&self.xdg.sessions_dir(), &self.tree.root_session_id);
        let root_log = JsonlLog::for_session(&root_dir);
        if root_log.path().exists() {
            find_in(&root_log)
        } else {
            None
        }
    }

    fn collect_fork_prefix(&self) -> Result<(Seq, Vec<SessionEvent>), ToolError> {
        let prefix = self
            .log
            .read_active_prefix()
            .map_err(|error| ToolError::Io {
                message: format!("failed to read parent log for fork: {error}"),
            })?;
        // Completed-turn boundary only (ADR 0049): mid-turn `UserMessage` or `BlockCompleted`
        // events belong to the in-flight turn of the caller and must not leak into the fork seed.
        let mut cutoff = 0usize;
        let mut last_seq = Seq(0);
        for (index, envelope) in prefix.events.iter().enumerate() {
            if matches!(envelope.event, SessionEvent::TurnEnd { .. }) {
                cutoff = index + 1;
                last_seq = envelope.seq;
            }
        }
        let mut copied = Vec::new();
        for envelope in &prefix.events[..cutoff] {
            // Keep `SystemMessage` and `InstructionsSnapshot` so the forked child projects the
            // exact same system prompt and <project-instructions> prefix as the parent.
            // Chain state, segment checkpoints, and route rows stay per-session.
            if matches!(
                envelope.event,
                SessionEvent::ResponseChain { .. }
                    | SessionEvent::ResponseChainReset { .. }
                    | SessionEvent::ContextCheckpoint { .. }
                    | SessionEvent::SessionRoute { .. }
            ) {
                continue;
            }
            copied.push(envelope.event.clone());
        }
        Ok((last_seq, copied))
    }

    fn evaluate_swap_compaction(
        &self,
        child_config: &ConfigV1,
        provider_id: &ProviderId,
        model_id: &ModelId,
        prior_events: &[EventEnvelope],
        compact_handoff: bool,
    ) -> Result<bool, ToolError> {
        let capabilities = self.resolver.capabilities(provider_id, model_id);
        let new_window = capabilities.context_window.value;
        let output_limit = child_config.effective_output_limit(&capabilities);
        let ui = ProjectionEngine::derive_ui_state(prior_events);
        if let Some(last_tokens) = ui.context.last_input_tokens {
            if last_tokens > new_window.get() {
                let display = self.config.model_display_name(provider_id, model_id);
                return Err(ToolError::Validation {
                    message: format!(
                        "cannot swap child session to `{display}`: existing history ({last_tokens} input tokens) exceeds target context window ({} tokens); start a fresh subagent or choose a larger-context model",
                        new_window.get()
                    ),
                });
            }
            if let Ok(policy) = child_config.compaction_policy() {
                let effective_budget = policy.effective_input_budget(new_window, output_limit);
                let tiers = policy
                    .thresholds
                    .tier_thresholds(new_window.get(), effective_budget);
                if tiers.complete > 0 && last_tokens >= tiers.complete {
                    return Ok(true);
                }
            }
        }
        if compact_handoff {
            return Ok(true);
        }
        if capabilities.reasoning_replay.value == ReasoningReplayRequirement::ReasoningContent
            && let Some(provider) = self.config.providers.get(provider_id)
        {
            let probe_digest = harutal_core::ids::Sha256Digest::from_bytes(b"swap-probe");
            let new_origin = OriginIdentity {
                provider: provider_id.clone(),
                base_url: provider.base_url.clone(),
                model: model_id.clone(),
                api: provider.api,
                prompt_sha256: probe_digest,
                sdk_sha256: probe_digest,
            };
            let projected = ProjectionEngine::derive_model_history(prior_events, &new_origin, None);
            let missing_reasoning_content = projected.items.iter().any(|item| {
                let HistoryItem::Assistant { provider_items, .. } = item else {
                    return false;
                };
                !provider_items.iter().any(|provider_item| {
                    provider_item
                        .payload
                        .as_value()
                        .get("reasoning_content")
                        .and_then(Value::as_str)
                        .is_some_and(|text| !text.is_empty())
                })
            });
            if missing_reasoning_content {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

struct EligibleModel {
    provider_id: ProviderId,
    provider_display_name: String,
    model_id: ModelId,
    display_name: String,
    max_concurrent_requests: Option<NonZeroU32>,
    capabilities: harutal_core::llm::ModelCapabilities,
}

struct DiskChildRecord {
    lineage: SubagentLineage,
    workspace_path: PathBuf,
    route: Option<SessionRouteState>,
    status: Option<SubagentStatus>,
}

fn workspace_request(workspace: &SubagentWorkspace) -> WorkspaceRequest {
    match workspace {
        SubagentWorkspace::Inherit => WorkspaceRequest::Inherit,
        SubagentWorkspace::Worktree { .. } => WorkspaceRequest::Worktree,
    }
}

fn ambiguous_model_error(requested: &str, matches: &[&EligibleModel]) -> ToolError {
    let options: Vec<String> = matches
        .iter()
        .map(|entry| format!("{}/{}", entry.provider_id.as_ref(), entry.display_name))
        .collect();
    ToolError::Validation {
        message: format!(
            "ambiguous model `{requested}` matches multiple RLM-enabled models ({}); specify one of those `provider/display_name` selectors",
            options.join(", ")
        ),
    }
}

fn last_status_from_events(events: &[EventEnvelope]) -> Option<SubagentStatus> {
    let expanded = expand_context_checkpoints(events);
    expanded.iter().rev().find_map(|env| match &env.event {
        SessionEvent::TurnEnd { reason, .. } => Some(match reason {
            TurnEndReason::Complete => SubagentStatus::Completed,
            TurnEndReason::Limit => SubagentStatus::MaxStepsReached,
            TurnEndReason::Cancelled | TurnEndReason::Interrupted => SubagentStatus::Cancelled,
            TurnEndReason::Error => SubagentStatus::Failed,
        }),
        _ => None,
    })
}

impl AgentToolsHandler for SubagentOrchestrator {
    fn spawn_rlm<'a>(
        &'a self,
        ctx: &'a ToolContext,
        args: AgentsSpawnRlmArgs,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<AgentsSpawnRlmOutput, ToolError>> + Send + 'a>> {
        Box::pin(async move { self.execute_spawn_rlm(ctx, args, cancel).await })
    }

    fn get_result(
        &self,
        _ctx: &ToolContext,
        args: AgentsGetResultArgs,
    ) -> Result<AgentsGetResultOutput, ToolError> {
        self.execute_get_result(args.agent_id)
    }

    fn cancel(
        &self,
        _ctx: &ToolContext,
        args: AgentsCancelArgs,
    ) -> Result<AgentsCancelOutput, ToolError> {
        self.execute_cancel(args.agent_id)
    }

    fn set_result(
        &self,
        _ctx: &ToolContext,
        args: AgentsSetResultArgs,
    ) -> Result<AgentsSetResultOutput, ToolError> {
        *lock(&self.result_slot) = Some(args.value.clone());
        Ok(AgentsSetResultOutput { stored: args.value })
    }

    fn list_models(
        &self,
        _ctx: &ToolContext,
        _args: AgentsListModelsArgs,
    ) -> Result<AgentsListModelsOutput, ToolError> {
        self.execute_list_models()
    }

    fn list_agents(
        &self,
        _ctx: &ToolContext,
        _args: AgentsListAgentsArgs,
    ) -> Result<AgentsListAgentsOutput, ToolError> {
        Ok(self.execute_list_agents())
    }

    fn swarm_post<'a>(
        &'a self,
        _ctx: &'a ToolContext,
        args: SwarmPostArgs,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<SwarmPostOutput, ToolError>> + Send + 'a>> {
        Box::pin(async move { self.execute_swarm_post(&args, &cancel) })
    }

    fn swarm_read(
        &self,
        _ctx: &ToolContext,
        args: SwarmReadArgs,
    ) -> Result<SwarmReadOutput, ToolError> {
        self.execute_swarm_read(args)
    }
}

fn append_fork_events(child_log: &JsonlLog, events: &[SessionEvent]) -> Result<(), ToolError> {
    if events.is_empty() {
        return Ok(());
    }
    let mut writer = JsonlWriter::open(child_log.clone()).map_err(|error| ToolError::Io {
        message: format!("failed to open child log: {error}"),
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
            message: format!("failed to write events to child log: {error}"),
        })?;
    Ok(())
}

/// Sums exact provider `Usage` events across all top-level session log entries.
///
/// Reads sealed plus active segments via `read_full_history_context_prefix` without expanding
/// checkpoints (avoiding double-counting embedded events), falling back to the active prefix on
/// read errors and returning zero usage when the log file does not exist.
fn session_log_usage(log: &JsonlLog) -> Result<UsageStats, StoreError> {
    if !log.path().exists() {
        return Ok(UsageStats::default());
    }
    let events = log
        .read_full_history_context_prefix()
        .map(|context| context.prefix.events)
        .or_else(|_err| log.read_active_prefix().map(|prefix| prefix.events))?;
    let mut total = UsageStats::default();
    for envelope in &events {
        if let SessionEvent::Usage {
            input_tokens,
            output_tokens,
            reasoning_tokens,
            cached_input_tokens,
            ..
        } = &envelope.event
        {
            total = total.saturating_add(UsageStats {
                input_tokens: *input_tokens,
                output_tokens: *output_tokens,
                reasoning_tokens: *reasoning_tokens,
                cached_input_tokens: *cached_input_tokens,
            });
        }
    }
    Ok(total)
}

pub(crate) fn summarize_child_turn(
    events: &[EventEnvelope],
) -> (String, UsageStats, Option<TurnEndReason>) {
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

fn detect_sccache_in_path(path_var: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let path_var = path_var?;
    for dir in std::env::split_paths(path_var) {
        let candidate = dir.join("sccache");
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn resolve_worktree_cargo_env(
    root_workspace: &Path,
    worktree_path: &Path,
    cargo_target_mode: WorktreeCargoTarget,
) -> (Option<PathBuf>, Option<PathBuf>) {
    if !root_workspace.join("Cargo.toml").is_file() {
        return (None, None);
    }
    let cargo_target_dir = match cargo_target_mode {
        WorktreeCargoTarget::Isolated => worktree_path.join("target"),
        WorktreeCargoTarget::Shared => root_workspace.join("target"),
    };
    let rustc_wrapper = detect_sccache_in_path(std::env::var_os("PATH").as_deref());
    (Some(cargo_target_dir), rustc_wrapper)
}

async fn create_git_worktree(
    root_workspace: &Path,
    xdg: &XdgRoots,
    root_session_id: SessionId,
    child_session_id: SessionId,
    name: &SubagentName,
    cargo_target_mode: WorktreeCargoTarget,
) -> Result<(SubagentWorkspace, PathBuf, Option<PathBuf>, Option<PathBuf>), ToolError> {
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

    let (cargo_target_dir, rustc_wrapper) =
        resolve_worktree_cargo_env(root_workspace, &worktree_path, cargo_target_mode);

    Ok((
        SubagentWorkspace::Worktree {
            branch,
            base_commit,
        },
        worktree_path,
        cargo_target_dir,
        rustc_wrapper,
    ))
}

pub(crate) async fn compute_worktree_diff_summary(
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

pub(crate) fn next_uuid_v7_bits() -> u128 {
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

fn next_swarm_post_id() -> SwarmPostId {
    SwarmPostId::from_u128(next_uuid_v7_bits())
}

pub(crate) fn next_session_id() -> SessionId {
    SessionId::from_u128(next_uuid_v7_bits())
}

#[cfg(test)]
mod cargo_env_tests {
    use super::*;

    #[test]
    fn detect_sccache_finds_executable_and_skips_non_executable() {
        let dir_empty = tempfile::tempdir().unwrap();
        let dir_nonexec = tempfile::tempdir().unwrap();
        let dir_exec = tempfile::tempdir().unwrap();

        let nonexec = dir_nonexec.path().join("sccache");
        std::fs::write(&nonexec, b"not executable").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&nonexec, std::fs::Permissions::from_mode(0o644)).unwrap();
        }

        let exec = dir_exec.path().join("sccache");
        std::fs::write(&exec, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let path_empty = std::env::join_paths([dir_empty.path()]).unwrap();
        assert_eq!(detect_sccache_in_path(Some(path_empty.as_os_str())), None);
        assert_eq!(detect_sccache_in_path(None), None);

        #[cfg(unix)]
        {
            let path_nonexec = std::env::join_paths([dir_nonexec.path()]).unwrap();
            assert_eq!(detect_sccache_in_path(Some(path_nonexec.as_os_str())), None);
        }

        let path_with_exec =
            std::env::join_paths([dir_empty.path(), dir_nonexec.path(), dir_exec.path()]).unwrap();
        assert_eq!(
            detect_sccache_in_path(Some(path_with_exec.as_os_str())),
            Some(exec)
        );
    }

    #[test]
    fn resolve_worktree_cargo_env_selects_isolated_or_shared_when_cargo_toml_exists() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();

        // Without Cargo.toml, neither mode injects Cargo env vars.
        assert_eq!(
            resolve_worktree_cargo_env(root.path(), wt.path(), WorktreeCargoTarget::Isolated),
            (None, None)
        );
        assert_eq!(
            resolve_worktree_cargo_env(root.path(), wt.path(), WorktreeCargoTarget::Shared),
            (None, None)
        );

        std::fs::write(root.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        let (isolated_dir, _) =
            resolve_worktree_cargo_env(root.path(), wt.path(), WorktreeCargoTarget::Isolated);
        assert_eq!(isolated_dir, Some(wt.path().join("target")));

        let (shared_dir, _) =
            resolve_worktree_cargo_env(root.path(), wt.path(), WorktreeCargoTarget::Shared);
        assert_eq!(shared_dir, Some(root.path().join("target")));
    }
}

#[cfg(test)]
#[path = "agents_phase2b_tests.rs"]
mod phase2b_tests;
