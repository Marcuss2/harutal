//! Pure application and session view models reduced from projections and live UI events.
//!
//! The view model owns no files, policy decisions, credentials, or secrets. It consumes the
//! `harutal-store` UI projection and live `harutal-agent` UI events and produces render-ready
//! state for the sidebar, top bar, timeline, composer, approval card, and context meter.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use harutal_agent::protocol::StreamChannel;
use harutal_agent::{ContextBudget, SessionStatus, UiEvent};
use harutal_config::ConfigError;
use harutal_config::schema::{ConfigV1, ResponseState};
use harutal_core::compaction::{
    CONTEXT_WINDOW_BASELINE, CacheUsage, CompactionPolicy, CompactionWarning, ContextStats,
    DEFAULT_OUTPUT_LIMIT_TOKENS,
};
use harutal_core::content::UserContentPart;
use harutal_core::events::{
    ChainResetReason, CompactionStatus, EventEnvelope, ReminderTier, SessionEvent, TurnEndReason,
    ViolationReason,
};
use harutal_core::ids::{
    ApiProtocol, ApprovalId, BlockId, CallId, ModelId, ProviderId, ReasoningLevel, RequestId, Seq,
    SessionId, StepId, ToolName, TurnId, UserMessageRef,
};
use harutal_core::llm::{ModelCapabilities, ProviderErrorSummary, UsageStats};
use harutal_core::policy::{ApprovalPrompt, PermissionMode, SessionGrantKey};
use harutal_core::source::SourceState;
use harutal_core::subagent::SubagentLineage;
use harutal_core::tools::HostToolCall;
use harutal_store::projection::{
    ChainTip, InstructionsData, ProjectionEngine, SessionSummary, SummaryMessageRole,
    UiApprovalCard, UiProjection, UiStatus, UiTimelineItem, expand_context_checkpoints,
};
use jiff::Timestamp;

/// Active-session activity state shown in the bottom bar and used for Send/Stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionUiStatus {
    /// No active turn, compaction, retry, or approval.
    Idle,
    /// Provisional model text or reasoning is streaming.
    Streaming,
    /// A turn is active without provisional streaming output (for example a running program).
    Running,
    /// The root session is waiting at zero token cost for running descendant subagents.
    WaitingForChildren {
        /// Number of actively running descendant subagents.
        running: u32,
    },
    /// A host tool approval is pending.
    AwaitingApproval,
    /// A compaction transaction is in progress.
    Compacting,
    /// A provider request is waiting to retry.
    Retrying {
        /// The attempt that failed.
        attempt: NonZeroU32,
        /// The configured maximum attempts.
        max_attempts: NonZeroU32,
        /// The backoff delay before the next attempt.
        delay: Duration,
    },
}

impl SessionUiStatus {
    /// Returns the short lowercase status label used by the bottom bar.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Streaming => "streaming",
            Self::Running => "running",
            Self::WaitingForChildren { .. } => "waiting on subagents",
            Self::AwaitingApproval => "awaiting approval",
            Self::Compacting => "compacting",
            Self::Retrying { .. } => "retrying",
        }
    }

    /// Returns whether work is active and the composer must show Stop.
    #[must_use]
    pub const fn is_active(self) -> bool {
        match self {
            Self::Idle => false,
            Self::Streaming
            | Self::Running
            | Self::WaitingForChildren { .. }
            | Self::AwaitingApproval
            | Self::Compacting
            | Self::Retrying { .. } => true,
        }
    }

    /// Returns whether provisional model output is streaming.
    #[must_use]
    pub const fn is_streaming(self) -> bool {
        match self {
            Self::Streaming => true,
            Self::Idle
            | Self::Running
            | Self::WaitingForChildren { .. }
            | Self::AwaitingApproval
            | Self::Compacting
            | Self::Retrying { .. } => false,
        }
    }
}

/// Severity of a transient live notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    /// A sanitized error shown inline.
    Error,
    /// A sanitized warning shown inline.
    Warning,
    /// A sanitized success confirmation shown inline.
    Success,
}

/// One transient, sanitized error or warning from a live UI event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    /// Severity of the notice.
    pub level: NoticeLevel,
    /// Sanitized message text.
    pub message: String,
}

impl Notice {
    /// Creates an error notice.
    #[must_use]
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            level: NoticeLevel::Error,
            message: message.into(),
        }
    }

    /// Creates a warning notice.
    #[must_use]
    pub fn warning(message: impl Into<String>) -> Self {
        Self {
            level: NoticeLevel::Warning,
            message: message.into(),
        }
    }

    /// Creates a success notice.
    #[must_use]
    pub fn success(message: impl Into<String>) -> Self {
        Self {
            level: NoticeLevel::Success,
            message: message.into(),
        }
    }
}

/// Inline retry status for the active request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryView {
    /// The request identifier.
    pub request_id: RequestId,
    /// The attempt that failed.
    pub attempt: NonZeroU32,
    /// The configured maximum attempts.
    pub max_attempts: NonZeroU32,
    /// The backoff delay before the next attempt.
    pub delay: Duration,
    /// The sanitized provider error summary.
    pub error: ProviderErrorSummary,
}

impl RetryView {
    /// Returns the inline headline such as `Retrying request (2/3) in 4s`.
    #[must_use]
    pub fn headline(&self) -> String {
        format!(
            "Retrying request ({}/{}) in {}s",
            self.attempt.get(),
            self.max_attempts.get(),
            self.delay.as_secs()
        )
    }
}

/// Exact block metadata recorded by `block/completed` for one completed top-level step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockSummary {
    /// Stable 0-based block identifier.
    pub block_id: BlockId,
    /// First event sequence belonging to the block.
    pub first_seq: Seq,
    /// Last event sequence belonging to the block.
    pub last_seq: Seq,
    /// Exact projected character count at completion.
    pub chars: u64,
    /// Number of outer tool results in the block.
    pub tool_results: u32,
    /// Nested host tool invocation counts by canonical tool name.
    pub tools: BTreeMap<ToolName, u32>,
    /// Bounded one-line preview recorded at completion.
    pub preview: String,
}

/// A pending host approval card view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingApproval {
    /// The host approval identifier, when known.
    pub approval_id: Option<ApprovalId>,
    /// The nested host tool call identifier, when known.
    pub call_id: Option<CallId>,
    /// Canonical tool name.
    pub tool: ToolName,
    /// Exact typed tool call arguments without truncation.
    pub call: HostToolCall,
    /// Exact session grant key this approval would create, when known.
    pub grant_key: Option<SessionGrantKey>,
    /// Optional plain-language approval reason.
    pub reason: Option<String>,
    /// Event sequence of the approval request, when known.
    pub requested_seq: Option<Seq>,
}

impl PendingApproval {
    /// Builds the view from a projected approval card.
    #[must_use]
    pub fn from_ui_card(card: &UiApprovalCard) -> Self {
        Self {
            approval_id: Some(card.approval_id),
            call_id: Some(card.call_id.clone()),
            tool: card.call.tool_name(),
            call: card.call.clone(),
            grant_key: Some(card.grant_key.clone()),
            reason: card.reason.clone(),
            requested_seq: Some(card.requested_seq),
        }
    }

    /// Builds the view from a bare live approval prompt.
    #[must_use]
    pub fn from_prompt(prompt: &ApprovalPrompt) -> Self {
        Self {
            approval_id: None,
            call_id: None,
            tool: prompt.tool.clone(),
            call: prompt.call.clone(),
            grant_key: None,
            reason: Some(prompt.reason.clone()),
            requested_seq: None,
        }
    }

    /// Returns the structured prompt shape for the host-rendered approval card.
    #[must_use]
    pub fn prompt(&self) -> ApprovalPrompt {
        ApprovalPrompt {
            tool: self.tool.clone(),
            call: self.call.clone(),
            reason: self.reason.clone().unwrap_or_default(),
        }
    }

    /// Returns whether the card carries the identifiers needed to submit a decision.
    #[must_use]
    pub fn is_actionable(&self) -> bool {
        self.approval_id.is_some()
    }
}

/// Exact context-meter view derived from the projection and the resolved context budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextMeterView {
    /// Exact provider-reported tokens, budget values, ratios, and aggregates.
    pub stats: ContextStats,
    /// Validated compaction policy used for thresholds and warnings.
    pub policy: CompactionPolicy,
    /// Active tail reminder or enforcement tier, if any.
    pub active_reminder_tier: Option<ReminderTier>,
    /// Visible budget warnings (sub-1M window and `O >= W - B`).
    pub warnings: Vec<CompactionWarning>,
    /// Latest stateful Responses chain link, if any.
    pub chain_tip: Option<ChainTip>,
    /// Why the stateful chain must reset before the next request, if any.
    pub chain_reset_needed: Option<ChainResetReason>,
    /// Current active-session status.
    pub status: SessionUiStatus,
    /// Whether the Full compaction action is enabled (idle only).
    pub full_compaction_enabled: bool,
}

/// Non-secret, config-derived header data for the top bar and composer gating.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigSummary {
    /// Active provider identifier.
    pub provider: Option<ProviderId>,
    /// Active model identifier.
    pub model: Option<ModelId>,
    /// Active reasoning effort level.
    pub reasoning: Option<ReasoningLevel>,
    /// Session-wide permission mode.
    pub permission_mode: PermissionMode,
    /// Whether the active provider uses stateful Responses.
    pub stateful_responses: bool,
    /// Whether the selected provider exists in configuration.
    pub provider_model_configured: bool,
    /// Whether the active model accepts image input.
    pub image_input: bool,
    /// Effective model context window `W`.
    pub context_window: NonZeroU64,
    /// Effective output reserve `O`.
    pub output_limit_tokens: NonZeroU64,
    /// Validated compaction policy.
    pub compaction_policy: CompactionPolicy,
    /// Effective context window `W` for each configured `(provider, model)` pair.
    pub model_context_windows: BTreeMap<(ProviderId, ModelId), NonZeroU64>,
}

impl Default for ConfigSummary {
    fn default() -> Self {
        Self {
            provider: None,
            model: None,
            reasoning: None,
            permission_mode: PermissionMode::default(),
            stateful_responses: false,
            provider_model_configured: false,
            image_input: false,
            context_window: NonZeroU64::new(CONTEXT_WINDOW_BASELINE).unwrap_or(NonZeroU64::MIN),
            output_limit_tokens: NonZeroU64::new(DEFAULT_OUTPUT_LIMIT_TOKENS)
                .unwrap_or(NonZeroU64::MIN),
            compaction_policy: CompactionPolicy::default(),
            model_context_windows: BTreeMap::new(),
        }
    }
}

impl ConfigSummary {
    /// Extracts non-secret header data from validated configuration and resolved capabilities.
    ///
    /// # Errors
    ///
    /// Returns a configuration error when the compaction ratios are not strictly ascending.
    pub fn from_config(
        config: &ConfigV1,
        capabilities: &ModelCapabilities,
    ) -> Result<Self, ConfigError> {
        let provider = config.providers.get(&config.agent.provider);
        let stateful_responses = provider.is_some_and(|entry| {
            entry.api == ApiProtocol::Responses
                && matches!(
                    entry.response_state,
                    ResponseState::Stateful | ResponseState::Autodetect
                )
        });
        Ok(Self {
            provider: Some(config.agent.provider.clone()),
            model: config.agent.model.clone(),
            reasoning: config.agent.reasoning.clone(),
            permission_mode: config.permissions.mode,
            stateful_responses,
            provider_model_configured: provider.is_some() && config.agent.model.is_some(),
            image_input: capabilities.image_input.value,
            context_window: capabilities.context_window.value,
            output_limit_tokens: config.effective_output_limit(capabilities),
            compaction_policy: config.compaction_policy()?,
            model_context_windows: build_model_context_windows(config, capabilities),
        })
    }

    /// Returns the effective context window `W` for `provider` and `model`, if configured.
    #[must_use]
    pub fn model_context_window(
        &self,
        provider: &ProviderId,
        model: &ModelId,
    ) -> Option<NonZeroU64> {
        self.model_context_windows
            .get(&(provider.clone(), model.clone()))
            .copied()
    }

    /// Returns the resolved context budget for context-meter and threshold calculations.
    #[must_use]
    pub fn context_budget(&self) -> ContextBudget {
        ContextBudget {
            context_window: self.context_window,
            output_limit_tokens: self.output_limit_tokens,
            policy: self.compaction_policy,
        }
    }
}

fn build_model_context_windows(
    config: &ConfigV1,
    capabilities: &ModelCapabilities,
) -> BTreeMap<(ProviderId, ModelId), NonZeroU64> {
    let mut windows = BTreeMap::new();
    for (provider_id, provider_cfg) in &config.providers {
        for (model_id, model_cfg) in &provider_cfg.models {
            let window = config
                .resolve_model_capabilities(provider_id, model_id, None)
                .map_or_else(
                    |_| {
                        model_cfg
                            .context_window
                            .unwrap_or(capabilities.context_window.value)
                    },
                    |resolved| resolved.context_window.value,
                );
            windows.insert((provider_id.clone(), model_id.clone()), window);
        }
    }
    if let Some(active_model_id) = &config.agent.model {
        windows.insert(
            (config.agent.provider.clone(), active_model_id.clone()),
            capabilities.context_window.value,
        );
    }
    windows
}

/// Top-bar data rendered for the open workspace and active session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopBarView {
    /// Open workspace path.
    pub workspace: Option<PathBuf>,
    /// Active provider identifier.
    pub provider: Option<ProviderId>,
    /// Active model identifier.
    pub model: Option<ModelId>,
    /// Active reasoning effort level.
    pub reasoning: Option<ReasoningLevel>,
    /// Session-wide permission mode.
    pub permission_mode: PermissionMode,
    /// Persistent stateful Responses indicator.
    pub stateful_responses: bool,
    /// Whether the selected provider exists in configuration.
    pub provider_model_configured: bool,
    /// Exact provider-reported input tokens, or `None` when unmeasured.
    pub last_input_tokens: Option<u64>,
    /// Exact provider-reported cached input tokens of that same usage.
    pub last_cached_input_tokens: Option<u64>,
    /// Effective input budget `E = max(0, W - O - B)`.
    pub effective_input_tokens: u64,
    /// Effective context window `W`.
    pub context_window: NonZeroU64,
    /// Effective output reserve `O`.
    pub output_limit_tokens: NonZeroU64,
    /// Active-session status.
    pub status: SessionUiStatus,
    /// Active tail reminder or enforcement tier, if any.
    pub active_reminder_tier: Option<ReminderTier>,
}

impl TopBarView {
    /// Returns whether the persistent `danger-full-access` warning badge is required.
    #[must_use]
    pub fn danger_full_access(&self) -> bool {
        self.permission_mode == PermissionMode::DangerFullAccess
    }

    /// Context pressure percentage `last_input_tokens / context_window * 100`, or `None` when unmeasured.
    #[must_use]
    pub fn context_percent(&self) -> Option<f32> {
        let tokens = self.last_input_tokens?;
        let percent = tokens as f64 / self.context_window.get() as f64 * 100.0;
        Some(percent as f32)
    }
}

/// Which participant produced a sidebar preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewRole {
    /// A user message.
    User,
    /// An assistant message.
    Assistant,
}

/// One session entry rendered in the sidebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionListItem {
    /// Session identifier.
    pub session_id: SessionId,
    /// Session workspace root.
    pub workspace: PathBuf,
    /// Session creation timestamp.
    pub created_at: Timestamp,
    /// Last event timestamp.
    pub updated_at: Timestamp,
    /// Last-message preview text.
    pub preview: Option<String>,
    /// Participant that produced the preview.
    pub preview_role: Option<PreviewRole>,
    /// User-supplied session title, when set.
    pub title: Option<String>,
    /// Whether the log has an open turn.
    pub running: bool,
    /// Optional child subagent lineage (`None` for root sessions, ADR 0049).
    pub lineage: Option<SubagentLineage>,
}

impl From<&SessionSummary> for SessionListItem {
    fn from(summary: &SessionSummary) -> Self {
        let preview = summary.last_message.as_ref();
        Self {
            session_id: summary.session_id,
            workspace: summary.workspace.clone(),
            created_at: summary.created_at,
            updated_at: summary.updated_at,
            preview: preview.map(|message| message.preview.clone()),
            preview_role: preview.map(|message| match message.role {
                SummaryMessageRole::User => PreviewRole::User,
                SummaryMessageRole::Assistant => PreviewRole::Assistant,
            }),
            title: summary.title.clone(),
            running: summary.running,
            lineage: summary.lineage.clone(),
        }
    }
}

/// Typed session load or replay error shown in place of a timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionLoadError {
    /// Session that failed to load, when known.
    pub session_id: Option<SessionId>,
    /// Log filename or diagnostic location.
    pub filename: String,
    /// Sanitized diagnostic message.
    pub diagnostic: String,
    /// Whether explicit tail repair is allowed for this error (truncated trailing record only).
    pub repairable: bool,
}

impl SessionLoadError {
    /// Creates a typed load error.
    #[must_use]
    pub fn new(
        session_id: Option<SessionId>,
        filename: impl Into<String>,
        diagnostic: impl Into<String>,
        repairable: bool,
    ) -> Self {
        Self {
            session_id,
            filename: filename.into(),
            diagnostic: diagnostic.into(),
            repairable,
        }
    }
}

static NEXT_SESSION_REVISION: AtomicU64 = AtomicU64::new(1);

/// Monotonic per-instance revision counter for view-layer caches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RevisionCounter(u64);

impl RevisionCounter {
    fn fresh() -> Self {
        Self(NEXT_SESSION_REVISION.fetch_add(1, Ordering::Relaxed))
    }

    fn bump(&mut self) {
        self.0 = NEXT_SESSION_REVISION.fetch_add(1, Ordering::Relaxed);
    }

    const fn get(self) -> u64 {
        self.0
    }
}

/// Provisional streamed output owned by one active assistant step (never persisted to the log).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActiveStream {
    /// Turn owning the stream, when reported by live `StreamDelta` events.
    pub turn_id: Option<TurnId>,
    /// Step owning the stream, when reported by live `StreamDelta` events.
    pub step_id: Option<StepId>,
    /// Provisional streamed assistant text.
    pub text: String,
    /// Provisional streamed reasoning text.
    pub reasoning: String,
}

impl ActiveStream {
    /// Returns whether neither streamed text nor streamed reasoning contains content.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty() && self.reasoning.is_empty()
    }
}

/// One candidate original user message for navigation/reattachment from a block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceCandidate {
    /// Typed reference to the original `user/message` event.
    pub source: UserMessageRef,
    /// Current visibility/storage state of the source.
    pub state: SourceState,
    /// Exact original text when loaded in the current view (absent for unavailable archived history).
    pub text: Option<String>,
    /// Whether the source is the protected current user message.
    pub protected: bool,
    /// Whether the source is shadowed by a committed summary.
    pub shadowed: bool,
}

impl SourceCandidate {
    /// Returns a short single-line preview of the source text.
    #[must_use]
    pub fn preview(&self, max_chars: usize) -> String {
        let Some(text) = &self.text else {
            return match self.state {
                SourceState::Archived => "(archived source; open to inspect)".to_owned(),
                _ => "(source text unavailable)".to_owned(),
            };
        };
        let mut preview: String = text.chars().take(max_chars).collect();
        if text.chars().count() > max_chars {
            preview.push('…');
        }
        preview.replace('\n', " ")
    }
}

/// Formats one explicit user reattachment as visible text for the outgoing user message.
#[must_use]
pub fn format_reattached_source_block(
    source: UserMessageRef,
    state: SourceState,
    text: &str,
    offset: u64,
    truncated: bool,
    redacted: bool,
) -> String {
    let state_detail = match state {
        SourceState::Live => "live".to_owned(),
        SourceState::Summarized {
            summary_seq,
            block_range,
        } => format!(
            "summarized in summary seq {} (block {}–{})",
            summary_seq.0,
            block_range.from.as_u64(),
            block_range.to.as_u64()
        ),
        SourceState::Archived => "archived".to_owned(),
    };
    let mut header = format!(
        "Reattached user source (seq {}, {state_detail}; exact text{}",
        source.seq().0,
        if redacted { ", redacted" } else { "" }
    );
    if offset > 0 {
        header.push_str(&format!(", from char {offset}"));
    }
    if truncated {
        if offset == 0 {
            header.push_str(", truncated to first page");
        } else {
            header.push_str(", truncated page");
        }
    }
    header.push_str("):");
    let mut out = String::new();
    out.push_str(&header);
    out.push('\n');
    for line in text.lines() {
        out.push_str("> ");
        out.push_str(line);
        out.push('\n');
    }
    if text.is_empty() {
        out.push_str("> \n");
    }
    if truncated {
        out.push_str("[truncated; use context.source(seq=");
        out.push_str(&source.seq().0.to_string());
        if offset > 0 {
            out.push_str(&format!(", offset={offset}"));
        }
        out.push_str(") with offset/limit for more]\n");
    }
    out.trim_end().to_owned()
}

/// Render-ready state for one session, reduced from its UI projection and live UI events.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionViewModel {
    /// Session identifier.
    pub session_id: SessionId,
    /// Session workspace root.
    pub workspace: PathBuf,
    /// Durable UI projection rebuilt from the session log.
    pub projection: UiProjection,
    /// Active-session status derived from durable and live state.
    pub status: SessionUiStatus,
    /// Provisional streamed assistant/reasoning output for the active step; never committed to the log.
    pub active_stream: Option<ActiveStream>,
    /// Transient sanitized errors and warnings from live UI events.
    pub notices: Vec<Notice>,
    /// Whether the last turn ended interrupted (streams are never auto-retried).
    pub interrupted: bool,
    /// Reason the last recorded turn ended, if any.
    pub last_turn_end: Option<TurnEndReason>,
    /// Pending host approval cards.
    pub pending_approvals: Vec<PendingApproval>,
    /// Exact block metadata from `block/completed` events.
    pub block_summaries: BTreeMap<BlockId, BlockSummary>,
    /// Inline retry status, when a request is waiting to retry.
    pub retry: Option<RetryView>,
    /// Active enforcement violation reason, cleared by a committed compaction.
    pub enforcement_violation: Option<ViolationReason>,
    /// Exact raw event envelopes from the last full replay refresh.
    pub raw_events: Vec<EventEnvelope>,
    /// Cumulative provider usage from sealed segments preceding the active segment.
    sealed_usage: UsageStats,
    live_status: Option<SessionStatus>,
    live_compaction: Option<bool>,
    durable_revision: RevisionCounter,
}

impl SessionViewModel {
    /// Builds the view from the full session log, deriving the store UI projection.
    #[must_use]
    pub fn from_events(
        session_id: SessionId,
        workspace: PathBuf,
        events: &[EventEnvelope],
    ) -> Self {
        let projection = ProjectionEngine::derive_ui_state(events);
        let pending_approvals = pending_from_projection(&projection);
        let retry = retry_from_projection(&projection);
        let (last_turn_end, interrupted) = derive_turn_state(events);
        let enforcement_violation = derive_enforcement_violation(events);
        let block_summaries = collect_block_summaries(events);
        let mut view = Self {
            session_id,
            workspace,
            projection,
            status: SessionUiStatus::Idle,
            active_stream: None,
            notices: Vec::new(),
            interrupted,
            last_turn_end,
            pending_approvals,
            block_summaries,
            retry,
            enforcement_violation,
            raw_events: events.to_vec(),
            sealed_usage: UsageStats::default(),
            live_status: None,
            live_compaction: None,
            durable_revision: RevisionCounter::fresh(),
        };
        view.recompute_status();
        view
    }

    /// Builds the view from an already-derived store UI projection.
    #[must_use]
    pub fn from_projection(
        session_id: SessionId,
        workspace: PathBuf,
        projection: UiProjection,
    ) -> Self {
        let pending_approvals = pending_from_projection(&projection);
        let retry = retry_from_projection(&projection);
        let mut view = Self {
            session_id,
            workspace,
            projection,
            status: SessionUiStatus::Idle,
            active_stream: None,
            notices: Vec::new(),
            interrupted: false,
            last_turn_end: None,
            pending_approvals,
            block_summaries: BTreeMap::new(),
            retry,
            enforcement_violation: None,
            raw_events: Vec::new(),
            sealed_usage: UsageStats::default(),
            live_status: None,
            live_compaction: None,
            durable_revision: RevisionCounter::fresh(),
        };
        view.recompute_status();
        view
    }

    /// Replaces durable state from a full session log replay, preserving UI-only drafts and
    /// in-flight provisional streaming output that is not yet committed.
    pub fn apply_events(&mut self, events: &[EventEnvelope]) {
        self.raw_events = events.to_vec();
        self.rebuild_from_raw_events();
    }

    /// Applies events appended to the log since the last full replay.
    ///
    /// The UI projection is derived from the accumulated event list, so this only avoids the
    /// re-read and re-parse of the log, not the derivation.
    pub fn apply_appended_events(&mut self, appended: &[EventEnvelope]) {
        self.raw_events.extend_from_slice(appended);
        self.rebuild_from_raw_events();
    }

    fn rebuild_from_raw_events(&mut self) {
        let projection = ProjectionEngine::derive_ui_state(&self.raw_events);
        let (last_turn_end, interrupted) = derive_turn_state(&self.raw_events);
        self.last_turn_end = last_turn_end;
        self.interrupted = interrupted;
        self.enforcement_violation = derive_enforcement_violation(&self.raw_events);
        self.block_summaries = collect_block_summaries(&self.raw_events);
        self.apply_projection(projection);
    }

    /// Replaces durable state from a refreshed store UI projection.
    ///
    /// The projection must be derived from a log that includes every durable event applied so far.
    pub fn apply_projection(&mut self, projection: UiProjection) {
        self.projection = projection;
        self.pending_approvals = pending_from_projection(&self.projection);
        self.retry = retry_from_projection(&self.projection);
        self.live_compaction = None;
        self.reconcile_provisional();
        self.normalize_live_status();
        self.recompute_status();
        self.durable_revision.bump();
    }

    /// Applies one live UI event to the session view.
    pub fn apply_ui_event(&mut self, event: &UiEvent) {
        match event {
            UiEvent::StreamDelta {
                turn_id,
                step_id,
                channel,
                text,
            } => {
                let needs_reset = self.active_stream.as_ref().is_none_or(|stream| {
                    stream.turn_id != Some(*turn_id) || stream.step_id != Some(*step_id)
                });
                if needs_reset {
                    self.active_stream = Some(ActiveStream {
                        turn_id: Some(*turn_id),
                        step_id: Some(*step_id),
                        text: String::new(),
                        reasoning: String::new(),
                    });
                }
                if let Some(stream) = self.active_stream.as_mut() {
                    match channel {
                        StreamChannel::Text => stream.text.push_str(text),
                        StreamChannel::Reasoning => stream.reasoning.push_str(text),
                    }
                }
            }
            UiEvent::EventAppended(envelope) => {
                self.apply_session_event(&envelope.event);
                self.durable_revision.bump();
            }
            UiEvent::RetryScheduled {
                request_id,
                attempt,
                max_attempts,
                delay,
                error,
            } => {
                self.retry = Some(RetryView {
                    request_id: *request_id,
                    attempt: *attempt,
                    max_attempts: *max_attempts,
                    delay: *delay,
                    error: error.clone(),
                });
                self.clear_provisional();
            }
            UiEvent::ApprovalRequired {
                approval_id,
                prompt,
                ..
            } => {
                if let Some(existing) = self.pending_approvals.iter_mut().find(|pending| {
                    pending.approval_id == Some(*approval_id)
                        || (pending.tool == prompt.tool && pending.call == prompt.call)
                }) {
                    existing.approval_id = Some(*approval_id);
                    existing.reason = Some(prompt.reason.clone());
                } else {
                    let mut pending = PendingApproval::from_prompt(prompt);
                    pending.approval_id = Some(*approval_id);
                    self.pending_approvals.push(pending);
                }
            }
            UiEvent::ApprovalDecided { approval_id, .. } => {
                self.pending_approvals
                    .retain(|pending| pending.approval_id != Some(*approval_id));
            }
            UiEvent::StatusChanged(status) => {
                self.live_status = Some(*status);
                match status {
                    SessionStatus::Compacting => self.live_compaction = None,
                    SessionStatus::Idle
                    | SessionStatus::WaitingForChildren { .. }
                    | SessionStatus::Closed => {
                        self.live_compaction = None;
                        self.clear_provisional();
                        self.retry = None;
                    }
                    SessionStatus::RunningTurn | SessionStatus::AwaitingApproval => {}
                }
            }
            UiEvent::CompactionProgress { status } => {
                if matches!(status, CompactionStatus::Ok) {
                    self.projection.context.last_input_tokens = None;
                    self.projection.context.last_cached_input_tokens = None;
                    self.projection.context.since_compaction_cache = CacheUsage::default();
                    self.projection.context.active_reminder_tier = None;
                }
            }
            UiEvent::Error(message) | UiEvent::CommandError { message, .. } => {
                self.notices.push(Notice::error(message.clone()));
                self.durable_revision.bump();
            }
            // Warnings are durable `diagnostic/warning` events summarized on their turn header;
            // they never pin a notice at the bottom of the timeline.
            UiEvent::Warning(_) => {}
        }
        self.recompute_status();
    }

    /// Returns the committed timeline items from the store projection.
    #[must_use]
    pub fn timeline(&self) -> &[UiTimelineItem] {
        &self.projection.timeline
    }

    /// Returns the loaded `AGENTS.md` instructions snapshot, when present.
    #[must_use]
    pub fn instructions(&self) -> Option<&InstructionsData> {
        self.projection.instructions.as_ref()
    }

    /// Returns the first pending approval card, when one is awaiting a decision.
    #[must_use]
    pub fn pending_approval(&self) -> Option<&PendingApproval> {
        self.pending_approvals.first()
    }

    /// Returns the current bottom-bar status label.
    #[must_use]
    pub fn status_label(&self) -> &'static str {
        self.status.label()
    }

    /// Returns whether any work is active in this session.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.status.is_active()
    }

    /// Returns whether the session has no timeline, no provisional output, and is idle.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.projection.timeline.is_empty()
            && !self.has_provisional_stream()
            && self.status == SessionUiStatus::Idle
            && self.pending_approvals.is_empty()
            && self.retry.is_none()
    }

    /// Returns whether provisional streamed assistant or reasoning output is present.
    #[must_use]
    pub fn has_provisional_stream(&self) -> bool {
        self.active_stream
            .as_ref()
            .is_some_and(|stream| !stream.is_empty())
    }

    /// Returns the provisional streamed assistant text.
    #[must_use]
    pub fn provisional_text(&self) -> &str {
        self.active_stream
            .as_ref()
            .map_or("", |stream| stream.text.as_str())
    }

    /// Returns the provisional streamed reasoning text.
    #[must_use]
    pub fn provisional_reasoning(&self) -> &str {
        self.active_stream
            .as_ref()
            .map_or("", |stream| stream.reasoning.as_str())
    }

    /// Replaces the provisional streamed assistant text for headless test fixtures.
    #[cfg(test)]
    pub(crate) fn set_provisional_text(&mut self, text: impl Into<String>) {
        let stream = self.active_stream.get_or_insert_with(ActiveStream::default);
        stream.text = text.into();
    }

    /// Replaces the provisional streamed reasoning text for headless test fixtures.
    #[cfg(test)]
    pub(crate) fn set_provisional_reasoning(&mut self, reasoning: impl Into<String>) {
        let stream = self.active_stream.get_or_insert_with(ActiveStream::default);
        stream.reasoning = reasoning.into();
    }

    /// Compares every semantic projected and live field, ignoring only the monotonic local
    /// cache-invalidation revision counter.
    #[must_use]
    pub fn same_projected_state(&self, other: &Self) -> bool {
        self.session_id == other.session_id
            && self.workspace == other.workspace
            && self.projection == other.projection
            && self.status == other.status
            && self.active_stream == other.active_stream
            && self.notices == other.notices
            && self.interrupted == other.interrupted
            && self.last_turn_end == other.last_turn_end
            && self.pending_approvals == other.pending_approvals
            && self.block_summaries == other.block_summaries
            && self.retry == other.retry
            && self.enforcement_violation == other.enforcement_violation
            && self.raw_events == other.raw_events
            && self.sealed_usage == other.sealed_usage
            && self.live_status == other.live_status
            && self.live_compaction == other.live_compaction
    }

    /// Returns the raw event envelopes from the last full replay refresh.
    #[must_use]
    pub fn raw_events(&self) -> &[EventEnvelope] {
        &self.raw_events
    }

    /// Returns cumulative provider usage from sealed segments preceding `raw_events`.
    #[must_use]
    pub fn sealed_usage(&self) -> UsageStats {
        self.sealed_usage
    }

    /// Updates cumulative provider usage from sealed segments preceding `raw_events`.
    pub fn set_sealed_usage(&mut self, usage: UsageStats) {
        self.sealed_usage = usage;
    }

    /// Attaches cumulative provider usage from sealed segments preceding `raw_events`.
    #[must_use]
    pub fn with_sealed_usage(mut self, usage: UsageStats) -> Self {
        self.sealed_usage = usage;
        self
    }

    /// Returns the current state of one original user-message source, when resolvable.
    #[must_use]
    pub fn source_state_for(&self, seq: Seq) -> Option<SourceState> {
        let timeline_state = self.projection.timeline.iter().find_map(|item| match item {
            UiTimelineItem::UserMessage {
                seq: item_seq,
                shadowed,
                ..
            } if *item_seq == seq => Some(*shadowed),
            _ => None,
        });
        if let Some(shadowed) = timeline_state {
            if !shadowed {
                return Some(SourceState::Live);
            }
            return self.projection.timeline.iter().find_map(|item| match item {
                UiTimelineItem::Compaction(card) => card.summaries.iter().find_map(|summary| {
                    (summary.active && summary.shadowed_seqs.contains(&seq)).then_some(
                        SourceState::Summarized {
                            summary_seq: summary.seq,
                            block_range: summary.block_range,
                        },
                    )
                }),
                _ => None,
            });
        }
        // Not present in the live/loaded projection: only archived history can hold it.
        let in_raw = self.raw_events.iter().any(|envelope| envelope.seq == seq);
        if in_raw {
            None
        } else {
            Some(SourceState::Archived)
        }
    }

    fn user_message_text(&self, seq: Seq) -> Option<String> {
        self.raw_events
            .iter()
            .find_map(|envelope| match &envelope.event {
                SessionEvent::UserMessage { content, .. } if envelope.seq == seq => {
                    let mut text = String::new();
                    for part in content {
                        match part {
                            UserContentPart::Text { text: part_text } => text.push_str(part_text),
                            UserContentPart::Image(_) => text.push_str("[image omitted]"),
                        }
                    }
                    Some(text)
                }
                _ => None,
            })
    }

    /// Builds one candidate view for an original user-message source.
    #[must_use]
    pub fn source_candidate(&self, seq: Seq) -> SourceCandidate {
        let timeline = self.projection.timeline.iter().find_map(|item| match item {
            UiTimelineItem::UserMessage {
                seq: item_seq,
                shadowed,
                protected,
                ..
            } if *item_seq == seq => Some((*shadowed, *protected)),
            _ => None,
        });
        let state = self.source_state_for(seq).unwrap_or(SourceState::Archived);
        SourceCandidate {
            source: UserMessageRef::new(seq),
            state,
            text: self.user_message_text(seq),
            protected: timeline.is_some_and(|(_, protected)| protected),
            shadowed: timeline.is_some_and(|(shadowed, _)| shadowed)
                || matches!(state, SourceState::Summarized { .. }),
        }
    }

    /// Returns candidate original user-message sources for a reviewed block.
    ///
    /// Candidates are the `user/message` seqs of the block's turn plus, when the block is
    /// shadowed by a live summary, every shadowed `user/message` seq in that summary's closure.
    #[must_use]
    pub fn source_candidates_for_block(&self, block_id: BlockId) -> Vec<SourceCandidate> {
        let mut block_ids = std::collections::BTreeSet::new();
        block_ids.insert(block_id);
        self.source_candidates_for_blocks(&block_ids)
            .remove(&block_id)
            .unwrap_or_default()
    }

    /// Returns candidate original user-message sources for many reviewed blocks in one pass.
    ///
    /// The event log and projected timeline are indexed once, so reviewing a long session with
    /// many edited blocks stays `O(raw_events + timeline + blocks)` instead of scanning the raw
    /// event log twice per block.
    #[must_use]
    pub fn source_candidates_for_blocks(
        &self,
        block_ids: &std::collections::BTreeSet<BlockId>,
    ) -> BTreeMap<BlockId, Vec<SourceCandidate>> {
        let mut result: BTreeMap<BlockId, Vec<SourceCandidate>> =
            block_ids.iter().map(|id| (*id, Vec::new())).collect();
        if block_ids.is_empty() {
            return result;
        }
        let mut raw_by_seq: HashMap<Seq, &EventEnvelope> = HashMap::new();
        let mut user_text_by_seq: HashMap<Seq, String> = HashMap::new();
        let mut turn_user_seqs: HashMap<TurnId, Vec<Seq>> = HashMap::new();
        for envelope in &self.raw_events {
            raw_by_seq.entry(envelope.seq).or_insert(envelope);
            if let SessionEvent::UserMessage {
                turn_id, content, ..
            } = &envelope.event
            {
                turn_user_seqs
                    .entry(*turn_id)
                    .or_default()
                    .push(envelope.seq);
                let mut text = String::new();
                for part in content {
                    match part {
                        UserContentPart::Text { text: part_text } => text.push_str(part_text),
                        UserContentPart::Image(_) => text.push_str("[image omitted]"),
                    }
                }
                user_text_by_seq.entry(envelope.seq).or_insert(text);
            }
        }
        let mut timeline_user: HashMap<Seq, (bool, bool)> = HashMap::new();
        let mut summary_for_seq: HashMap<Seq, (Seq, harutal_core::ids::BlockRange)> =
            HashMap::new();
        let mut active_summary_ranges: Vec<(&harutal_core::ids::BlockRange, &Vec<Seq>)> =
            Vec::new();
        let mut summary_seqs: BTreeSet<Seq> = BTreeSet::new();
        for item in &self.projection.timeline {
            let UiTimelineItem::Compaction(card) = item else {
                continue;
            };
            for summary in &card.summaries {
                summary_seqs.insert(summary.seq);
                if !summary.active {
                    continue;
                }
                active_summary_ranges.push((&summary.block_range, &summary.shadowed_seqs));
                for seq in &summary.shadowed_seqs {
                    summary_for_seq
                        .entry(*seq)
                        .or_insert((summary.seq, summary.block_range));
                }
            }
        }
        for item in &self.projection.timeline {
            if let UiTimelineItem::UserMessage {
                seq,
                shadowed,
                protected,
                ..
            } = item
            {
                timeline_user.entry(*seq).or_insert((*shadowed, *protected));
            }
        }
        let mut block_ranges: Vec<(Seq, Seq)> = self
            .block_summaries
            .values()
            .map(|block| (block.first_seq, block.last_seq))
            .collect();
        block_ranges.sort_unstable();
        let mut merged_ranges: Vec<(Seq, Seq)> = Vec::with_capacity(block_ranges.len());
        for (first, last) in block_ranges {
            if let Some((_, previous_last)) = merged_ranges.last_mut()
                && first <= *previous_last
            {
                if last > *previous_last {
                    *previous_last = last;
                }
            } else {
                merged_ranges.push((first, last));
            }
        }
        let known_non_user = |seq: Seq| -> bool {
            if summary_seqs.contains(&seq) {
                return true;
            }
            let index = merged_ranges.partition_point(|(first, _)| *first <= seq);
            index > 0 && merged_ranges[index - 1].1 >= seq
        };
        let mut targets: Vec<(Seq, BlockId)> = block_ids
            .iter()
            .filter_map(|block_id| {
                self.block_summaries
                    .get(block_id)
                    .map(|block| (block.first_seq, *block_id))
            })
            .collect();
        targets.sort_unstable();
        let mut event_index = 0_usize;
        let mut current_turn: Option<TurnId> = None;
        for (first_seq, block_id) in targets {
            while event_index < self.raw_events.len()
                && self.raw_events[event_index].seq <= first_seq
            {
                match &self.raw_events[event_index].event {
                    SessionEvent::TurnStart { turn_id }
                    | SessionEvent::UserMessage { turn_id, .. } => {
                        current_turn = Some(*turn_id);
                    }
                    SessionEvent::TurnEnd { .. } => current_turn = None,
                    _ => {}
                }
                event_index += 1;
            }
            let mut seqs: BTreeSet<Seq> = BTreeSet::new();
            if let Some(turn_id) = current_turn
                && let Some(turn_seqs) = turn_user_seqs.get(&turn_id)
            {
                seqs.extend(turn_seqs.iter().copied());
            }
            for (range, shadowed_seqs) in &active_summary_ranges {
                if !range.contains(block_id) {
                    continue;
                }
                for seq in *shadowed_seqs {
                    if let Some(envelope) = raw_by_seq.get(seq) {
                        if matches!(envelope.event, SessionEvent::UserMessage { .. }) {
                            seqs.insert(*seq);
                        }
                    } else if !known_non_user(*seq) {
                        // An active checkpoint keeps only live events; an archived user
                        // message in this summary closure is still a selectable source whose
                        // viewer resolves it lazily from sealed history.
                        seqs.insert(*seq);
                    }
                }
            }
            let candidates = seqs
                .into_iter()
                .map(|seq| {
                    let (timeline_shadowed, protected) =
                        timeline_user.get(&seq).copied().unwrap_or((false, false));
                    let state = match timeline_user.get(&seq) {
                        Some((false, _)) => SourceState::Live,
                        Some((true, _)) => summary_for_seq.get(&seq).map_or(
                            SourceState::Archived,
                            |(summary_seq, block_range)| SourceState::Summarized {
                                summary_seq: *summary_seq,
                                block_range: *block_range,
                            },
                        ),
                        None => SourceState::Archived,
                    };
                    SourceCandidate {
                        source: UserMessageRef::new(seq),
                        state,
                        text: user_text_by_seq.get(&seq).cloned(),
                        protected,
                        shadowed: timeline_shadowed
                            || matches!(state, SourceState::Summarized { .. }),
                    }
                })
                .collect();
            result.insert(block_id, candidates);
        }
        result
    }

    /// Monotonic counter incremented whenever durable timeline items, projection state, or notices change.
    #[must_use]
    pub const fn durable_revision(&self) -> u64 {
        self.durable_revision.get()
    }

    /// Pushes a transient sanitized notice.
    pub fn push_notice(&mut self, notice: Notice) {
        self.notices.push(notice);
        self.durable_revision.bump();
    }

    /// Dismisses every transient notice.
    pub fn dismiss_notices(&mut self) {
        self.notices.clear();
        self.durable_revision.bump();
    }

    /// Builds exact `ContextStats` from the projection and resolved context budget.
    #[must_use]
    pub fn context_stats(&self, budget: &ContextBudget) -> ContextStats {
        let policy = budget.policy;
        let w = budget.context_window.get();
        let e = policy.effective_input_budget(budget.context_window, budget.output_limit_tokens);
        ContextStats {
            last_input_tokens: self.projection.context.last_input_tokens,
            last_cached_input_tokens: self.projection.context.last_cached_input_tokens,
            session_cache: self.projection.context.session_cache,
            since_compaction_cache: self.projection.context.since_compaction_cache,
            protected_user_seq: self.projection.context.protected_user_seq,
            context_window: budget.context_window,
            output_limit_tokens: budget.output_limit_tokens,
            effective_input_tokens: e,
            reminder_ratio: policy.thresholds.reminder.as_ratio_of(w),
            hard_push_ratio: policy.thresholds.hard_push.as_ratio_of(w),
            enforce_ratio: policy.thresholds.enforce.as_ratio_of(w),
            complete_ratio: policy.thresholds.complete.as_ratio_of(w),
            tier_thresholds: Some(policy.thresholds.tier_thresholds(w, e)),
            images: self.projection.context.images,
            compactable: self.projection.context.compactable,
            summaries: self.projection.context.summaries,
            memory: self.projection.context.memory.manifest(),
            user_sources: None,
            range: None,
            chars_freed: None,
        }
    }

    /// Builds the context-meter view from the projection and resolved context budget.
    #[must_use]
    pub fn context_meter(&self, budget: &ContextBudget) -> ContextMeterView {
        let stats = self.context_stats(budget);
        let warnings = budget
            .policy
            .warnings(budget.context_window, budget.output_limit_tokens);
        ContextMeterView {
            stats,
            policy: budget.policy,
            active_reminder_tier: self.projection.context.active_reminder_tier,
            warnings,
            chain_tip: self.projection.context.chain_tip.clone(),
            chain_reset_needed: self.projection.context.chain_reset_needed,
            status: self.status,
            full_compaction_enabled: self.status == SessionUiStatus::Idle,
        }
    }

    fn apply_session_event(&mut self, event: &SessionEvent) {
        match event {
            SessionEvent::SystemMessage { text, .. } => {
                self.projection.system_prompt = Some(text.clone());
            }
            SessionEvent::InstructionsSnapshot {
                sha256,
                files,
                text,
            } => {
                self.projection.instructions = Some(InstructionsData {
                    sha256: *sha256,
                    files: files.clone(),
                    text: text.clone(),
                });
            }
            SessionEvent::TurnStart { .. } => {
                self.interrupted = false;
                self.retry = None;
                self.clear_provisional();
            }
            SessionEvent::TurnEnd { reason, .. } => {
                self.last_turn_end = Some(*reason);
                self.interrupted = *reason == TurnEndReason::Interrupted;
                self.retry = None;
                self.clear_provisional();
            }
            SessionEvent::AssistantMessage {
                turn_id, step_id, ..
            } => {
                if self.active_stream.as_ref().is_some_and(|stream| {
                    stream.turn_id == Some(*turn_id) && stream.step_id == Some(*step_id)
                }) {
                    self.clear_provisional();
                }
                self.retry = None;
            }
            SessionEvent::RequestHeader { .. } => {
                self.retry = None;
            }
            SessionEvent::RequestAttempt { .. } | SessionEvent::RequestFailed { .. } => {
                self.retry = None;
                self.clear_provisional();
            }
            SessionEvent::RequestRetry {
                request_id,
                attempt,
                max_attempts,
                delay,
                error,
            } => {
                self.retry = Some(RetryView {
                    request_id: *request_id,
                    attempt: *attempt,
                    max_attempts: *max_attempts,
                    delay: *delay,
                    error: error.clone(),
                });
                self.clear_provisional();
            }
            SessionEvent::Usage {
                input_tokens,
                cached_input_tokens,
                ..
            } => {
                self.projection.context.last_input_tokens = Some(*input_tokens);
                self.projection.context.last_cached_input_tokens = *cached_input_tokens;
                self.projection
                    .context
                    .session_cache
                    .record(*input_tokens, *cached_input_tokens);
                self.projection
                    .context
                    .since_compaction_cache
                    .record(*input_tokens, *cached_input_tokens);
                self.retry = None;
            }
            SessionEvent::ResponseChain {
                chain_id,
                response_id,
                provider,
                model,
                api,
                request_id,
            } => {
                self.projection.context.chain_tip = Some(ChainTip {
                    chain_id: *chain_id,
                    response_id: response_id.clone(),
                    provider: provider.clone(),
                    model: model.clone(),
                    api: *api,
                    request_id: *request_id,
                });
                self.projection.context.chain_reset_needed = None;
            }
            SessionEvent::ResponseChainReset { reason, .. } => {
                self.projection.context.chain_reset_needed = Some(*reason);
            }
            SessionEvent::ApprovalRequested {
                approval_id,
                call_id,
                call,
                grant_key,
                reason,
            } => {
                let card = PendingApproval {
                    approval_id: Some(*approval_id),
                    call_id: Some(call_id.clone()),
                    tool: call.tool_name(),
                    call: call.clone(),
                    grant_key: Some(grant_key.clone()),
                    reason: reason.clone(),
                    requested_seq: None,
                };
                if let Some(existing) = self
                    .pending_approvals
                    .iter_mut()
                    .find(|pending| pending.approval_id == Some(*approval_id))
                {
                    *existing = card;
                } else if let Some(existing) = self
                    .pending_approvals
                    .iter_mut()
                    .find(|pending| pending.call == *call)
                {
                    *existing = card;
                } else {
                    self.pending_approvals.push(card);
                }
            }
            SessionEvent::ApprovalDecided { approval_id, .. } => {
                let before = self.pending_approvals.len();
                self.pending_approvals
                    .retain(|pending| pending.approval_id != Some(*approval_id));
                if self.pending_approvals.len() == before
                    && let Some(index) = self
                        .pending_approvals
                        .iter()
                        .position(|pending| pending.approval_id.is_none())
                {
                    self.pending_approvals.remove(index);
                }
            }
            SessionEvent::CompactionReminder { tier, .. } => {
                self.projection.context.active_reminder_tier = Some(*tier);
            }
            SessionEvent::CompactionStart { .. } => {
                self.live_compaction = Some(true);
            }
            SessionEvent::CompactionEnd { status, .. } => {
                self.live_compaction = Some(false);
                if matches!(status, CompactionStatus::Ok) {
                    self.projection.context.last_input_tokens = None;
                    self.projection.context.last_cached_input_tokens = None;
                    self.projection.context.since_compaction_cache = CacheUsage::default();
                    self.projection.context.active_reminder_tier = None;
                    self.enforcement_violation = None;
                }
            }
            SessionEvent::CompactionViolation { reason, .. } => {
                self.enforcement_violation = Some(*reason);
            }
            SessionEvent::BlockCompleted {
                block_id,
                first_seq,
                last_seq,
                chars,
                tool_results,
                tools,
                preview,
            } => {
                self.block_summaries.insert(
                    *block_id,
                    BlockSummary {
                        block_id: *block_id,
                        first_seq: *first_seq,
                        last_seq: *last_seq,
                        chars: *chars,
                        tool_results: *tool_results,
                        tools: tools.clone(),
                        preview: preview.clone(),
                    },
                );
            }
            _ => {}
        }
    }

    fn clear_provisional(&mut self) {
        self.active_stream = None;
    }

    fn reconcile_provisional(&mut self) {
        if matches!(
            self.projection.status,
            UiStatus::Idle | UiStatus::Compacting { .. } | UiStatus::Retrying { .. }
        ) {
            self.clear_provisional();
            return;
        }
        let Some(active_turn) = self.projection.active_turn else {
            self.clear_provisional();
            return;
        };
        let Some(stream) = self.active_stream.as_ref() else {
            return;
        };
        if stream.turn_id.is_some_and(|turn_id| turn_id != active_turn) {
            self.clear_provisional();
            return;
        }
        if let (Some(turn_id), Some(step_id)) = (stream.turn_id, stream.step_id) {
            let committed = self.projection.timeline.iter().any(|item| {
                matches!(
                    item,
                    UiTimelineItem::AssistantMessage {
                        turn_id: item_turn,
                        step_id: item_step,
                        ..
                    } if *item_turn == turn_id && *item_step == step_id
                )
            });
            if committed {
                self.clear_provisional();
            }
        }
    }

    fn normalize_live_status(&mut self) {
        let agrees_with_projection = match self.live_status {
            Some(SessionStatus::Idle) => matches!(self.projection.status, UiStatus::Idle),
            Some(SessionStatus::RunningTurn) => {
                matches!(self.projection.status, UiStatus::TurnActive { .. })
            }
            Some(SessionStatus::AwaitingApproval) => !self.pending_approvals.is_empty(),
            Some(SessionStatus::Compacting) => {
                matches!(self.projection.status, UiStatus::Compacting { .. })
            }
            Some(SessionStatus::WaitingForChildren { .. } | SessionStatus::Closed) | None => false,
        };
        // A transient live status that contradicts a settled durable idle projection is stale
        // (for example a child session whose actor forwarded `RunningTurn` before the log
        // recorded its `TurnEnd`). Drop it so reloading the log never leaves the session stuck
        // blue. `WaitingForChildren` is deliberately preserved: it is live-only root state.
        let stale_against_idle = matches!(self.projection.status, UiStatus::Idle)
            && matches!(
                self.live_status,
                Some(
                    SessionStatus::RunningTurn
                        | SessionStatus::AwaitingApproval
                        | SessionStatus::Compacting
                )
            );
        if agrees_with_projection || stale_against_idle {
            self.live_status = None;
        }
    }

    fn recompute_status(&mut self) {
        let compacting = match (self.live_status, self.live_compaction) {
            (
                Some(
                    SessionStatus::Idle
                    | SessionStatus::WaitingForChildren { .. }
                    | SessionStatus::Closed,
                ),
                _,
            ) => false,
            (_, Some(open)) => open,
            (Some(SessionStatus::Compacting), _) => true,
            (_, None) => matches!(self.projection.status, UiStatus::Compacting { .. }),
        };
        if compacting {
            self.status = SessionUiStatus::Compacting;
            return;
        }
        if let Some(retry) = &self.retry {
            self.status = SessionUiStatus::Retrying {
                attempt: retry.attempt,
                max_attempts: retry.max_attempts,
                delay: retry.delay,
            };
            return;
        }
        if let UiStatus::Retrying {
            attempt,
            max_attempts,
            delay,
            ..
        } = &self.projection.status
        {
            self.status = SessionUiStatus::Retrying {
                attempt: *attempt,
                max_attempts: *max_attempts,
                delay: *delay,
            };
            return;
        }
        if matches!(self.live_status, Some(SessionStatus::AwaitingApproval))
            || !self.pending_approvals.is_empty()
        {
            self.status = SessionUiStatus::AwaitingApproval;
            return;
        }
        if let Some(SessionStatus::WaitingForChildren { running }) = self.live_status {
            self.status = SessionUiStatus::WaitingForChildren { running };
            return;
        }
        let turn_active = match self.live_status {
            Some(
                SessionStatus::Idle
                | SessionStatus::WaitingForChildren { .. }
                | SessionStatus::Closed,
            ) => false,
            Some(SessionStatus::RunningTurn | SessionStatus::AwaitingApproval) => true,
            Some(SessionStatus::Compacting) | None => {
                matches!(self.projection.status, UiStatus::TurnActive { .. })
            }
        };
        if self.has_provisional_stream() {
            self.status = SessionUiStatus::Streaming;
        } else if turn_active {
            self.status = SessionUiStatus::Running;
        } else {
            self.status = SessionUiStatus::Idle;
        }
    }
}

fn pending_from_projection(projection: &UiProjection) -> Vec<PendingApproval> {
    projection
        .pending_approvals
        .iter()
        .map(PendingApproval::from_ui_card)
        .collect()
}

fn retry_from_projection(projection: &UiProjection) -> Option<RetryView> {
    let UiStatus::Retrying {
        request_id,
        attempt,
        max_attempts,
        delay,
    } = &projection.status
    else {
        return None;
    };
    let error = projection
        .timeline
        .iter()
        .rev()
        .find_map(|item| match item {
            UiTimelineItem::Retry {
                request_id: retry_request,
                error,
                ..
            } if retry_request == request_id => Some(error.clone()),
            _ => None,
        })?;
    Some(RetryView {
        request_id: *request_id,
        attempt: *attempt,
        max_attempts: *max_attempts,
        delay: *delay,
        error,
    })
}

fn derive_turn_state(events: &[EventEnvelope]) -> (Option<TurnEndReason>, bool) {
    let events = expand_context_checkpoints(events);
    let mut last_turn_end = None;
    let mut interrupted = false;
    for envelope in &events {
        match &envelope.event {
            SessionEvent::TurnStart { .. } => interrupted = false,
            SessionEvent::TurnEnd { reason, .. } => {
                last_turn_end = Some(*reason);
                interrupted = *reason == TurnEndReason::Interrupted;
            }
            _ => {}
        }
    }
    (last_turn_end, interrupted)
}

fn derive_enforcement_violation(events: &[EventEnvelope]) -> Option<ViolationReason> {
    let events = expand_context_checkpoints(events);
    let mut violation = None;
    for envelope in &events {
        match &envelope.event {
            SessionEvent::CompactionViolation { reason, .. } => violation = Some(*reason),
            SessionEvent::CompactionEnd {
                status: CompactionStatus::Ok,
                ..
            } => violation = None,
            _ => {}
        }
    }
    violation
}

fn collect_block_summaries(events: &[EventEnvelope]) -> BTreeMap<BlockId, BlockSummary> {
    let events = expand_context_checkpoints(events);
    let mut summaries = BTreeMap::new();
    for envelope in &events {
        if let SessionEvent::BlockCompleted {
            block_id,
            first_seq,
            last_seq,
            chars,
            tool_results,
            tools,
            preview,
        } = &envelope.event
        {
            summaries.insert(
                *block_id,
                BlockSummary {
                    block_id: *block_id,
                    first_seq: *first_seq,
                    last_seq: *last_seq,
                    chars: *chars,
                    tool_results: *tool_results,
                    tools: tools.clone(),
                    preview: preview.clone(),
                },
            );
        }
    }
    summaries
}

/// Render-ready state for the open workspace, session list, and active session.
#[derive(Debug, Clone, PartialEq)]
pub struct AppViewModel {
    /// Open workspace path (at most one in v1).
    pub workspace: Option<PathBuf>,
    /// Sidebar session entries sorted by most recently updated.
    pub sessions: Vec<SessionListItem>,
    /// Selected session identifier.
    pub active_session_id: Option<SessionId>,
    /// Top-bar data for the open workspace and active session.
    pub top_bar: TopBarView,
    /// App-level transient notices (workspace and session load errors).
    pub notices: Vec<Notice>,
    /// Typed session load or replay error shown instead of a timeline.
    pub session_load_error: Option<SessionLoadError>,
    config: ConfigSummary,
    views: BTreeMap<SessionId, SessionViewModel>,
}

impl Default for AppViewModel {
    fn default() -> Self {
        Self::new()
    }
}

impl AppViewModel {
    /// Creates an empty app view with no workspace, sessions, or provider configured.
    #[must_use]
    pub fn new() -> Self {
        let mut view = Self {
            workspace: None,
            sessions: Vec::new(),
            active_session_id: None,
            top_bar: TopBarView {
                workspace: None,
                provider: None,
                model: None,
                reasoning: None,
                permission_mode: PermissionMode::default(),
                stateful_responses: false,
                provider_model_configured: false,
                last_input_tokens: None,
                last_cached_input_tokens: None,
                effective_input_tokens: 0,
                context_window: NonZeroU64::new(CONTEXT_WINDOW_BASELINE).unwrap_or(NonZeroU64::MIN),
                output_limit_tokens: NonZeroU64::new(DEFAULT_OUTPUT_LIMIT_TOKENS)
                    .unwrap_or(NonZeroU64::MIN),
                status: SessionUiStatus::Idle,
                active_reminder_tier: None,
            },
            notices: Vec::new(),
            session_load_error: None,
            config: ConfigSummary::default(),
            views: BTreeMap::new(),
        };
        view.refresh_top_bar();
        view
    }

    /// Returns the current non-secret config summary.
    #[must_use]
    pub fn config_summary(&self) -> &ConfigSummary {
        &self.config
    }

    /// Updates the header summary from validated configuration and resolved capabilities.
    ///
    /// # Errors
    ///
    /// Returns a configuration error when the compaction ratios are not strictly ascending.
    pub fn apply_config(
        &mut self,
        config: &ConfigV1,
        capabilities: &ModelCapabilities,
    ) -> Result<(), ConfigError> {
        self.config = ConfigSummary::from_config(config, capabilities)?;
        self.refresh_top_bar();
        Ok(())
    }

    /// Replaces the header summary directly.
    pub fn set_config_summary(&mut self, config: ConfigSummary) {
        self.config = config;
        self.refresh_top_bar();
    }

    /// Opens or closes the single workspace; changing it clears sessions and cached views.
    pub fn set_workspace(&mut self, workspace: Option<PathBuf>) {
        if self.workspace == workspace {
            return;
        }
        self.workspace = workspace;
        self.sessions.clear();
        self.active_session_id = None;
        self.views.clear();
        self.session_load_error = None;
        self.notices.clear();
        self.refresh_top_bar();
    }

    /// Opens one workspace path, replacing any previously open workspace.
    pub fn open_workspace(&mut self, workspace: PathBuf) {
        self.set_workspace(Some(workspace));
    }

    /// Returns the child subagent sessions belonging to `root_session_id` in DFS pre-order
    /// tree order (each parent's children directly underneath it, ordered by creation time)
    /// so 2+ level recursion renders under its actual parent (ADR 0049).
    #[must_use]
    pub fn child_sessions(&self, root_session_id: SessionId) -> Vec<&SessionListItem> {
        let mut by_parent: BTreeMap<SessionId, Vec<&SessionListItem>> = BTreeMap::new();
        let mut all_children: Vec<&SessionListItem> = Vec::new();
        for item in &self.sessions {
            if let Some(lineage) = &item.lineage
                && lineage.root_session_id == root_session_id
            {
                by_parent
                    .entry(lineage.parent_session_id)
                    .or_default()
                    .push(item);
                all_children.push(item);
            }
        }
        for siblings in by_parent.values_mut() {
            siblings.sort_by_key(|item| (item.created_at, item.session_id));
        }

        fn visit<'a>(
            parent_id: SessionId,
            by_parent: &BTreeMap<SessionId, Vec<&'a SessionListItem>>,
            visited: &mut BTreeSet<SessionId>,
            out: &mut Vec<&'a SessionListItem>,
        ) {
            let Some(children) = by_parent.get(&parent_id) else {
                return;
            };
            for child in children {
                if visited.insert(child.session_id) {
                    out.push(child);
                    visit(child.session_id, by_parent, visited, out);
                }
            }
        }

        let mut ordered = Vec::with_capacity(all_children.len());
        let mut visited = BTreeSet::new();
        visit(root_session_id, &by_parent, &mut visited, &mut ordered);
        // Append any child whose intermediate parent was deleted so nothing is hidden.
        all_children.sort_by_key(|item| {
            let depth = item
                .lineage
                .as_ref()
                .map_or(0, |lineage| lineage.depth.get());
            (depth, item.created_at, item.session_id)
        });
        for child in all_children {
            if visited.insert(child.session_id) {
                ordered.push(child);
            }
        }
        ordered
    }

    /// Replaces the sidebar session list, sorted by most recently updated first.
    pub fn set_sessions(&mut self, sessions: Vec<SessionListItem>) {
        self.sessions = sessions;
        self.sessions
            .sort_by_key(|left| std::cmp::Reverse(left.updated_at));
    }

    /// Replaces the sidebar list from store session summaries.
    pub fn apply_session_summaries(&mut self, summaries: &[SessionSummary]) {
        self.set_sessions(summaries.iter().map(SessionListItem::from).collect());
    }

    /// Inserts or updates one sidebar entry.
    pub fn upsert_session_list_item(&mut self, item: SessionListItem) {
        if let Some(existing) = self
            .sessions
            .iter_mut()
            .find(|entry| entry.session_id == item.session_id)
        {
            *existing = item;
        } else {
            self.sessions.push(item);
        }
        self.sessions
            .sort_by_key(|left| std::cmp::Reverse(left.updated_at));
    }

    /// Updates the user-supplied title shown for one sidebar session.
    pub fn set_session_title(&mut self, session_id: SessionId, title: Option<String>) {
        if let Some(entry) = self
            .sessions
            .iter_mut()
            .find(|entry| entry.session_id == session_id)
        {
            entry.title = title;
        }
        self.refresh_top_bar();
    }

    /// Updates the sidebar running marker for one session.
    pub fn set_session_running(&mut self, session_id: SessionId, running: bool) {
        if let Some(entry) = self
            .sessions
            .iter_mut()
            .find(|entry| entry.session_id == session_id)
        {
            entry.running = running;
        }
    }

    /// Selects one session as active, preserving every session draft.
    pub fn select_session(&mut self, session_id: SessionId) {
        if self.active_session_id != Some(session_id) {
            self.session_load_error = None;
        }
        self.active_session_id = Some(session_id);
        self.refresh_top_bar();
    }

    /// Clears the active session selection.
    pub fn clear_active_session(&mut self) {
        self.active_session_id = None;
        self.refresh_top_bar();
    }

    /// Returns the active session view, when loaded.
    #[must_use]
    pub fn active_session(&self) -> Option<&SessionViewModel> {
        let session_id = self.active_session_id?;
        self.views.get(&session_id)
    }

    /// Returns the active session view for mutation.
    pub fn active_session_mut(&mut self) -> Option<&mut SessionViewModel> {
        let session_id = self.active_session_id?;
        self.views.get_mut(&session_id)
    }

    /// Returns one loaded session view.
    #[must_use]
    pub fn session(&self, session_id: SessionId) -> Option<&SessionViewModel> {
        self.views.get(&session_id)
    }

    /// Returns one loaded session view for mutation.
    pub fn session_mut(&mut self, session_id: SessionId) -> Option<&mut SessionViewModel> {
        self.views.get_mut(&session_id)
    }

    /// Inserts or replaces a session view, selecting it when none is active.
    pub fn upsert_session(&mut self, session: SessionViewModel) {
        let session_id = session.session_id;
        self.views.insert(session_id, session);
        if self.active_session_id.is_none() {
            self.active_session_id = Some(session_id);
        }
        self.refresh_top_bar();
    }

    /// Removes a session view and its sidebar entry.
    pub fn remove_session(&mut self, session_id: SessionId) {
        self.views.remove(&session_id);
        self.sessions.retain(|entry| entry.session_id != session_id);
        if self.active_session_id == Some(session_id) {
            self.active_session_id = None;
        }
        self.refresh_top_bar();
    }

    #[cfg(test)]
    pub(crate) fn evict_session_view_for_test(&mut self, session_id: SessionId) {
        self.views.remove(&session_id);
    }

    /// Rebuilds one session view from the full session log, preserving drafts and notices.
    pub fn apply_session_events(
        &mut self,
        session_id: SessionId,
        workspace: PathBuf,
        events: &[EventEnvelope],
    ) {
        if let Some(view) = self.views.get_mut(&session_id) {
            view.workspace = workspace;
            view.apply_events(events);
        } else {
            let view = SessionViewModel::from_events(session_id, workspace, events);
            self.views.insert(session_id, view);
        }
        self.refresh_top_bar();
    }

    /// Applies events appended to one session log since its last full replay.
    pub fn apply_appended_session_events(
        &mut self,
        session_id: SessionId,
        appended: &[EventEnvelope],
    ) {
        if let Some(view) = self.views.get_mut(&session_id) {
            view.apply_appended_events(appended);
        }
        self.refresh_top_bar();
    }

    /// Replaces durable state for one session from a refreshed store UI projection.
    pub fn apply_session_projection(
        &mut self,
        session_id: SessionId,
        workspace: PathBuf,
        projection: UiProjection,
    ) {
        if let Some(view) = self.views.get_mut(&session_id) {
            view.workspace = workspace;
            view.apply_projection(projection);
        } else {
            let view = SessionViewModel::from_projection(session_id, workspace, projection);
            self.views.insert(session_id, view);
        }
        self.refresh_top_bar();
    }

    /// Applies one live UI event to the session that owns it.
    pub fn apply_ui_event(&mut self, session_id: SessionId, event: &UiEvent) {
        let mut running_update = None;
        let mut updated_at = None;
        if let Some(view) = self.views.get_mut(&session_id) {
            view.apply_ui_event(event);
        }
        if let UiEvent::EventAppended(envelope) = event {
            updated_at = Some(envelope.ts);
            if matches!(envelope.event, SessionEvent::TurnStart { .. }) {
                running_update = Some(true);
            } else if matches!(envelope.event, SessionEvent::TurnEnd { .. }) {
                running_update = Some(false);
            }
        }
        if let Some(ts) = updated_at
            && let Some(item) = self
                .sessions
                .iter_mut()
                .find(|entry| entry.session_id == session_id)
        {
            item.updated_at = ts;
        }
        if let Some(running) = running_update {
            self.set_session_running(session_id, running);
        }
        self.refresh_top_bar();
    }

    /// Pushes an app-level transient notice.
    pub fn push_notice(&mut self, notice: Notice) {
        self.notices.push(notice);
    }

    /// Dismisses every app-level transient notice.
    pub fn dismiss_notices(&mut self) {
        self.notices.clear();
    }

    /// Sets or clears the typed session load or replay error.
    pub fn set_session_load_error(&mut self, error: Option<SessionLoadError>) {
        self.session_load_error = error;
    }

    fn refresh_top_bar(&mut self) {
        let budget = self.config.context_budget();
        let effective_input_tokens = budget
            .policy
            .effective_input_budget(budget.context_window, budget.output_limit_tokens);
        let (last_input_tokens, last_cached_input_tokens, status, active_reminder_tier) =
            match self.active_session() {
                Some(view) => (
                    view.projection.context.last_input_tokens,
                    view.projection.context.last_cached_input_tokens,
                    view.status,
                    view.projection.context.active_reminder_tier,
                ),
                None => (None, None, SessionUiStatus::Idle, None),
            };
        self.top_bar = TopBarView {
            workspace: self.workspace.clone(),
            provider: self.config.provider.clone(),
            model: self.config.model.clone(),
            reasoning: self.config.reasoning.clone(),
            permission_mode: self.config.permission_mode,
            stateful_responses: self.config.stateful_responses,
            provider_model_configured: self.config.provider_model_configured,
            last_input_tokens,
            last_cached_input_tokens,
            effective_input_tokens,
            context_window: budget.context_window,
            output_limit_tokens: budget.output_limit_tokens,
            status,
            active_reminder_tier,
        };
    }
}

#[cfg(test)]
mod tests;
