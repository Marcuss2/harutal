//! Pure application and session view models reduced from projections and live UI events.
//!
//! The view model owns no files, policy decisions, credentials, or secrets. It consumes the
//! `harutal-store` UI projection and live `harutal-agent` UI events and produces render-ready
//! state for the sidebar, top bar, timeline, composer, approval card, and context meter.

use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use harutal_agent::protocol::StreamChannel;
use harutal_agent::{ContextBudget, SessionStatus, UiEvent};
use harutal_config::ConfigError;
use harutal_config::schema::{ConfigV1, ResponseState};
use harutal_core::compaction::{
    CONTEXT_WINDOW_BASELINE, CompactionPolicy, CompactionWarning, ContextStats,
    DEFAULT_OUTPUT_LIMIT_TOKENS,
};
use harutal_core::events::{
    ChainResetReason, CompactionStatus, EventEnvelope, ReminderTier, SessionEvent, TurnEndReason,
    ViolationReason,
};
use harutal_core::ids::{
    ApiProtocol, ApprovalId, BlockId, CallId, RequestId, Seq, SessionId, StepId, ToolName, TurnId,
};
use harutal_core::llm::{ModelCapabilities, ProviderErrorSummary};
use harutal_core::policy::{ApprovalPrompt, PermissionMode, SessionGrantKey};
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
    pub provider: Option<String>,
    /// Active model identifier.
    pub model: Option<String>,
    /// Active reasoning effort level.
    pub reasoning: Option<String>,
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
            provider: Some(config.agent.provider.as_ref().to_owned()),
            model: Some(config.agent.model.as_ref().to_owned()),
            reasoning: config
                .agent
                .reasoning
                .as_ref()
                .map(|level| level.as_ref().to_owned()),
            permission_mode: config.permissions.mode,
            stateful_responses,
            provider_model_configured: provider.is_some(),
            image_input: capabilities.image_input.value,
            context_window: capabilities.context_window.value,
            output_limit_tokens: config.effective_output_limit(capabilities),
            compaction_policy: config.compaction_policy()?,
        })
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

/// Top-bar data rendered for the open workspace and active session.
#[derive(Debug, Clone, PartialEq)]
pub struct TopBarView {
    /// Open workspace path.
    pub workspace: Option<PathBuf>,
    /// Active provider identifier.
    pub provider: Option<String>,
    /// Active model identifier.
    pub model: Option<String>,
    /// Active reasoning effort level.
    pub reasoning: Option<String>,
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
    pub context_window: u64,
    /// Effective output reserve `O`.
    pub output_limit_tokens: u64,
    /// Context pressure percentage `last_input_tokens / E`, or `None`.
    pub context_percent: Option<f32>,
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

/// Monotonic per-instance revision counter for view-layer caches; ignored by `PartialEq`.
#[derive(Debug, Clone, Copy)]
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

impl PartialEq for RevisionCounter {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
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
    /// Provisional streamed assistant text; never committed to the log.
    pub streaming_text: String,
    /// Provisional streamed reasoning text; never committed to the log.
    pub streaming_reasoning: String,
    /// Transient sanitized errors and warnings from live UI events.
    pub notices: Vec<Notice>,
    /// Whether the last turn ended interrupted (streams are never auto-retried).
    pub interrupted: bool,
    /// Reason the last recorded turn ended, if any.
    pub last_turn_end: Option<TurnEndReason>,
    /// Pending host approval cards.
    pub pending_approvals: Vec<PendingApproval>,
    /// In-memory composer text draft preserved across session switches.
    pub draft: String,
    /// Exact block metadata from `block/completed` events.
    pub block_summaries: BTreeMap<BlockId, BlockSummary>,
    /// Inline retry status, when a request is waiting to retry.
    pub retry: Option<RetryView>,
    /// Active enforcement violation reason, cleared by a committed compaction.
    pub enforcement_violation: Option<ViolationReason>,
    /// Exact raw event envelopes from the last full replay refresh.
    pub raw_events: Vec<EventEnvelope>,
    live_status: Option<SessionStatus>,
    live_compaction: Option<bool>,
    stream_turn_id: Option<TurnId>,
    stream_step_id: Option<StepId>,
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
            streaming_text: String::new(),
            streaming_reasoning: String::new(),
            notices: Vec::new(),
            interrupted,
            last_turn_end,
            pending_approvals,
            draft: String::new(),
            block_summaries,
            retry,
            enforcement_violation,
            raw_events: events.to_vec(),
            live_status: None,
            live_compaction: None,
            stream_turn_id: None,
            stream_step_id: None,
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
            streaming_text: String::new(),
            streaming_reasoning: String::new(),
            notices: Vec::new(),
            interrupted: false,
            last_turn_end: None,
            pending_approvals,
            draft: String::new(),
            block_summaries: BTreeMap::new(),
            retry,
            enforcement_violation: None,
            raw_events: Vec::new(),
            live_status: None,
            live_compaction: None,
            stream_turn_id: None,
            stream_step_id: None,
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
                if self.stream_turn_id != Some(*turn_id) || self.stream_step_id != Some(*step_id) {
                    self.clear_provisional();
                    self.stream_turn_id = Some(*turn_id);
                    self.stream_step_id = Some(*step_id);
                }
                match channel {
                    StreamChannel::Text => self.streaming_text.push_str(text),
                    StreamChannel::Reasoning => self.streaming_reasoning.push_str(text),
                }
            }
            UiEvent::EventAppended(event) => {
                self.apply_session_event(event);
                self.durable_revision.bump();
            }
            UiEvent::ApprovalRequired(prompt) => {
                if let Some(existing) = self
                    .pending_approvals
                    .iter_mut()
                    .find(|pending| pending.tool == prompt.tool && pending.call == prompt.call)
                {
                    existing.reason = Some(prompt.reason.clone());
                } else {
                    self.pending_approvals
                        .push(PendingApproval::from_prompt(prompt));
                }
            }
            UiEvent::StatusChanged(status) => {
                self.live_status = Some(*status);
                match status {
                    SessionStatus::Compacting => self.live_compaction = None,
                    SessionStatus::Idle | SessionStatus::Closed => {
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
                    self.projection.context.active_reminder_tier = None;
                }
            }
            UiEvent::Error(message) | UiEvent::CommandError { message, .. } => {
                self.notices.push(Notice::error(message.clone()));
                self.durable_revision.bump();
            }
            UiEvent::Warning(message) => {
                self.notices.push(Notice::warning(message.clone()));
                self.durable_revision.bump();
            }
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
            && self.streaming_text.is_empty()
            && self.streaming_reasoning.is_empty()
            && self.status == SessionUiStatus::Idle
            && self.pending_approvals.is_empty()
            && self.retry.is_none()
    }

    /// Returns the provisional streamed assistant text.
    #[must_use]
    pub fn provisional_text(&self) -> &str {
        &self.streaming_text
    }

    /// Returns the provisional streamed reasoning text.
    #[must_use]
    pub fn provisional_reasoning(&self) -> &str {
        &self.streaming_reasoning
    }

    /// Returns the raw event envelopes from the last full replay refresh.
    #[must_use]
    pub fn raw_events(&self) -> &[EventEnvelope] {
        &self.raw_events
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
                if self.stream_turn_id == Some(*turn_id) && self.stream_step_id == Some(*step_id) {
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
            SessionEvent::Usage { input_tokens, .. } => {
                self.projection.context.last_input_tokens = Some(*input_tokens);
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
        self.streaming_text.clear();
        self.streaming_reasoning.clear();
        self.stream_turn_id = None;
        self.stream_step_id = None;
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
        if self
            .stream_turn_id
            .is_some_and(|turn_id| turn_id != active_turn)
        {
            self.clear_provisional();
            return;
        }
        if let (Some(turn_id), Some(step_id)) = (self.stream_turn_id, self.stream_step_id) {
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
            Some(SessionStatus::Closed) | None => false,
        };
        if agrees_with_projection {
            self.live_status = None;
        }
    }

    fn recompute_status(&mut self) {
        let compacting = match (self.live_status, self.live_compaction) {
            (Some(SessionStatus::Idle | SessionStatus::Closed), _) => false,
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
        let turn_active = match self.live_status {
            Some(SessionStatus::Idle | SessionStatus::Closed) => false,
            Some(SessionStatus::RunningTurn | SessionStatus::AwaitingApproval) => true,
            Some(SessionStatus::Compacting) | None => {
                matches!(self.projection.status, UiStatus::TurnActive { .. })
            }
        };
        if !self.streaming_text.is_empty() || !self.streaming_reasoning.is_empty() {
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
                context_window: 0,
                output_limit_tokens: 0,
                context_percent: None,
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

    /// Inserts or replaces a session view, preserving an existing draft and selecting it when none
    /// is active.
    pub fn upsert_session(&mut self, mut session: SessionViewModel) {
        if let Some(existing) = self.views.get(&session.session_id)
            && session.draft.is_empty()
            && !existing.draft.is_empty()
        {
            session.draft = existing.draft.clone();
        }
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
        if let Some(view) = self.views.get_mut(&session_id) {
            view.apply_ui_event(event);
            if let UiEvent::EventAppended(SessionEvent::TurnStart { .. }) = event {
                running_update = Some(true);
            } else if let UiEvent::EventAppended(SessionEvent::TurnEnd { .. }) = event {
                running_update = Some(false);
            }
        }
        if let Some(running) = running_update {
            self.set_session_running(session_id, running);
        }
        self.refresh_top_bar();
    }

    /// Returns the active session composer draft, or an empty string when none is active.
    #[must_use]
    pub fn active_draft(&self) -> &str {
        self.active_session().map_or("", |view| view.draft.as_str())
    }

    /// Updates the active session composer draft.
    pub fn set_active_draft(&mut self, text: String) {
        let Some(session_id) = self.active_session_id else {
            return;
        };
        let Some(view) = self.views.get_mut(&session_id) else {
            return;
        };
        view.draft = text;
    }

    /// Clears the active session composer draft after a successful send.
    pub fn clear_active_draft(&mut self) {
        self.set_active_draft(String::new());
    }

    /// Updates one session composer draft by identifier.
    pub fn set_session_draft(&mut self, session_id: SessionId, text: String) {
        if let Some(view) = self.views.get_mut(&session_id) {
            view.draft = text;
        }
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
        let context_window = budget.context_window.get();
        let context_percent = match last_input_tokens {
            Some(tokens) if context_window > 0 => {
                let percent = tokens as f64 / context_window as f64 * 100.0;
                Some(percent as f32)
            }
            _ => None,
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
            context_window: budget.context_window.get(),
            output_limit_tokens: budget.output_limit_tokens.get(),
            context_percent,
            status,
            active_reminder_tier,
        };
    }
}

#[cfg(test)]
mod tests {
    use harutal_config::credentials::CredentialRef;
    use harutal_config::schema::{
        AgentConfig, CompactionConfig, LimitsConfig, ModelConfig, PermissionsConfig, ProviderConfig,
    };
    use harutal_core::compaction::{CompactableAggregate, ImageAggregate, SummaryAggregate};
    use harutal_core::content::{AssistantPart, OriginIdentity, UserContentPart};
    use harutal_core::events::{
        CompactionTrigger, OutputStream, ProgramOutcome, ToolCallPayload, ToolOutcome,
        ToolResultPayload,
    };
    use harutal_core::ids::{
        BaseUrl, ChainId, CompactionId, ModelId, ProviderId, ReasoningLevel, ResponseId,
        Sha256Digest,
    };
    use harutal_core::llm::{
        ProviderErrorKind, ReasoningCapability, RequestProtocol, ResponsesRequestState,
    };
    use harutal_core::policy::ApprovalDecision;
    use harutal_core::tools::{RunCodeArgs, ShellExecArgs};
    use harutal_store::projection::SessionSummaryMessage;

    use super::*;

    const TS: &str = "2026-01-02T03:04:05.006Z";
    const SESSION_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11";
    const SESSION2_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c21";
    const TURN_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c12";
    const STEP_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c13";
    const REQUEST_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c14";
    const APPROVAL_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c15";
    const COMPACTION_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c16";
    const CHAIN_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c17";
    const OTHER_STEP_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c23";

    fn ts() -> Timestamp {
        TS.parse().unwrap()
    }

    fn session_id() -> SessionId {
        SESSION_ID.parse().unwrap()
    }

    fn session2_id() -> SessionId {
        SESSION2_ID.parse().unwrap()
    }

    fn turn_id() -> TurnId {
        TURN_ID.parse().unwrap()
    }

    fn step_id() -> StepId {
        STEP_ID.parse().unwrap()
    }

    fn request_id() -> RequestId {
        REQUEST_ID.parse().unwrap()
    }

    fn approval_id() -> ApprovalId {
        APPROVAL_ID.parse().unwrap()
    }

    fn compaction_id() -> CompactionId {
        COMPACTION_ID.parse().unwrap()
    }

    fn chain_id() -> ChainId {
        CHAIN_ID.parse().unwrap()
    }

    fn call_id(value: &str) -> CallId {
        CallId::try_new(value.to_owned()).unwrap()
    }

    fn provider_id() -> ProviderId {
        ProviderId::try_new("deepseek".to_owned()).unwrap()
    }

    fn model_id() -> ModelId {
        ModelId::try_new("deepseek-v4".to_owned()).unwrap()
    }

    fn workspace() -> PathBuf {
        PathBuf::from("/tmp/workspace")
    }

    fn env(seq: u64, event: SessionEvent) -> EventEnvelope {
        EventEnvelope::new(Seq(seq), ts(), event)
    }

    fn turn_start() -> SessionEvent {
        SessionEvent::TurnStart { turn_id: turn_id() }
    }

    fn turn_end(reason: TurnEndReason) -> SessionEvent {
        SessionEvent::TurnEnd {
            turn_id: turn_id(),
            reason,
        }
    }

    fn user_message() -> SessionEvent {
        SessionEvent::UserMessage {
            turn_id: turn_id(),
            content: vec![UserContentPart::Text {
                text: "hello".to_owned(),
            }],
        }
    }

    fn assistant_message() -> SessionEvent {
        SessionEvent::AssistantMessage {
            turn_id: turn_id(),
            step_id: step_id(),
            content: vec![
                AssistantPart::Reasoning {
                    text: "why".to_owned(),
                },
                AssistantPart::Text {
                    text: "answer".to_owned(),
                },
            ],
            provider_items: Vec::new(),
            finish_reason: None,
        }
    }

    fn shell_call() -> HostToolCall {
        HostToolCall::ShellExec(ShellExecArgs {
            command: "ls -la".to_owned(),
            cwd: Some("/tmp/workspace".to_owned()),
            timeout_ms: None,
        })
    }

    fn approval_requested() -> SessionEvent {
        SessionEvent::ApprovalRequested {
            approval_id: approval_id(),
            call_id: call_id("call-1"),
            call: shell_call(),
            grant_key: SessionGrantKey::shell_exec("ls -la", "/tmp/workspace"),
            reason: Some("shell requires approval".to_owned()),
        }
    }

    fn provider_error() -> ProviderErrorSummary {
        ProviderErrorSummary {
            kind: ProviderErrorKind::RateLimit { retry_after: None },
            message: "rate limited".to_owned(),
            status_code: Some(429),
            provider_request_id: None,
        }
    }

    fn retry_event(attempt: u32) -> SessionEvent {
        SessionEvent::RequestRetry {
            request_id: request_id(),
            attempt: NonZeroU32::new(attempt).unwrap(),
            max_attempts: NonZeroU32::new(3).unwrap(),
            delay: Duration::from_secs(4),
            error: provider_error(),
        }
    }

    fn request_attempt(attempt: u32) -> SessionEvent {
        SessionEvent::RequestAttempt {
            request_id: request_id(),
            attempt: NonZeroU32::new(attempt).unwrap(),
            max_attempts: NonZeroU32::new(3).unwrap(),
            provider: provider_id(),
            model: model_id(),
            api: ApiProtocol::Responses,
            reasoning: None,
        }
    }

    fn usage_event(tokens: u64) -> SessionEvent {
        SessionEvent::Usage {
            request_id: request_id(),
            attempt: NonZeroU32::new(1).unwrap(),
            input_tokens: tokens,
            output_tokens: 10,
            reasoning_tokens: None,
            cached_input_tokens: None,
        }
    }

    fn reminder_event(tier: ReminderTier) -> SessionEvent {
        SessionEvent::CompactionReminder {
            tier,
            message: "compact".to_owned(),
            input_tokens: 350_000,
            effective_input_tokens: 869_952,
            images: ImageAggregate::default(),
            compactable: CompactableAggregate::default(),
            summaries: SummaryAggregate::default(),
        }
    }

    fn compaction_start() -> SessionEvent {
        SessionEvent::CompactionStart {
            compaction_id: compaction_id(),
            trigger: CompactionTrigger::ManualComplete,
        }
    }

    fn compaction_end(status: CompactionStatus) -> SessionEvent {
        SessionEvent::CompactionEnd {
            compaction_id: compaction_id(),
            status,
        }
    }

    fn instructions_snapshot() -> SessionEvent {
        SessionEvent::InstructionsSnapshot {
            sha256: Sha256Digest::from_bytes(b"instructions"),
            files: vec![
                PathBuf::from("/tmp/workspace/AGENTS.md"),
                PathBuf::from("/tmp/workspace/AGENTS.local.md"),
            ],
            text: "project guidance".to_owned(),
        }
    }

    fn chain_event() -> SessionEvent {
        SessionEvent::ResponseChain {
            chain_id: chain_id(),
            response_id: ResponseId::try_new("resp_1".to_owned()).unwrap(),
            provider: provider_id(),
            model: model_id(),
            api: ApiProtocol::Responses,
            request_id: request_id(),
        }
    }

    fn request_header() -> SessionEvent {
        SessionEvent::RequestHeader {
            request_id: request_id(),
            turn_id: turn_id(),
            step_id: step_id(),
            origin: OriginIdentity {
                provider: provider_id(),
                base_url: BaseUrl::parse("https://api.deepseek.com/v1").unwrap(),
                model: model_id(),
                api: ApiProtocol::Responses,
                prompt_sha256: Sha256Digest::from_bytes(b"prompt"),
                sdk_sha256: Sha256Digest::from_bytes(b"sdk"),
            },
            protocol: RequestProtocol::Responses {
                state: ResponsesRequestState::Stateful {
                    previous_response_id: None,
                },
            },
            reasoning: None,
            prompt_cache_key: None,
        }
    }

    fn block_completed(id: BlockId) -> SessionEvent {
        let mut tools = BTreeMap::new();
        tools.insert(ToolName::try_new("shell.exec".to_owned()).unwrap(), 1);
        SessionEvent::BlockCompleted {
            block_id: id,
            first_seq: Seq(0),
            last_seq: Seq(4),
            chars: 42,
            tool_results: 1,
            tools,
            preview: "ran ls".to_owned(),
        }
    }

    fn list_item(session_id: SessionId, updated_seconds: i64) -> SessionListItem {
        SessionListItem {
            session_id,
            workspace: workspace(),
            created_at: ts(),
            updated_at: Timestamp::from_second(updated_seconds).unwrap(),
            preview: None,
            preview_role: None,
            title: None,
            running: false,
        }
    }

    fn full_turn_events() -> Vec<EventEnvelope> {
        vec![
            env(0, turn_start()),
            env(1, user_message()),
            env(2, request_attempt(1)),
            env(3, retry_event(1)),
            env(4, request_attempt(2)),
            env(5, usage_event(350_000)),
            env(6, assistant_message()),
            env(
                7,
                SessionEvent::ToolCall {
                    call_id: call_id("call-1"),
                    turn_id: turn_id(),
                    step_id: step_id(),
                    payload: ToolCallPayload::RunCode(RunCodeArgs {
                        code: "print(1)".to_owned(),
                        timeout: None,
                    }),
                },
            ),
            env(
                8,
                SessionEvent::ProgramStart {
                    call_id: call_id("call-1"),
                    code: "print(1)".to_owned(),
                    timeout: Duration::from_secs(30),
                },
            ),
            env(
                9,
                SessionEvent::ProgramOutput {
                    call_id: call_id("call-1"),
                    stream: OutputStream::Stdout,
                    text: "1".to_owned(),
                },
            ),
            env(
                10,
                SessionEvent::ProgramEnd {
                    call_id: call_id("call-1"),
                    outcome: ProgramOutcome::Ok { value: None },
                    duration: Duration::from_millis(5),
                },
            ),
            env(
                11,
                SessionEvent::ToolResult {
                    call_id: call_id("call-1"),
                    outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                        text: "1".to_owned(),
                    }),
                    duration: Duration::from_millis(5),
                },
            ),
            env(12, block_completed(BlockId::new(0))),
            env(13, approval_requested()),
            env(
                14,
                SessionEvent::ApprovalDecided {
                    approval_id: approval_id(),
                    decision: ApprovalDecision::Once,
                    decided_by: harutal_core::events::ApprovalActor::User,
                },
            ),
            env(15, turn_end(TurnEndReason::Complete)),
        ]
    }

    fn test_config(stateful: bool) -> ConfigV1 {
        let provider = provider_id();
        let model = model_id();
        let mut models = BTreeMap::new();
        models.insert(
            model.clone(),
            ModelConfig {
                context_window: Some(NonZeroU64::new(1_000_000).unwrap()),
                image_input: Some(true),
                reasoning: Some(
                    ReasoningCapability::supported(
                        vec![ReasoningLevel::try_new("high".to_owned()).unwrap()],
                        None,
                    )
                    .unwrap(),
                ),
                ..ModelConfig::default()
            },
        );
        let mut providers = BTreeMap::new();
        providers.insert(
            provider.clone(),
            ProviderConfig {
                display_name: "DeepSeek".to_owned(),
                base_url: BaseUrl::parse("https://api.deepseek.com/v1").unwrap(),
                api: ApiProtocol::Responses,
                response_state: if stateful {
                    ResponseState::Stateful
                } else {
                    ResponseState::Stateless
                },
                credential: CredentialRef::parse("credential:canary-secret").unwrap(),
                timeout_ms: 600_000,
                max_retries: 3,
                prompt_cache_key: false,
                models,
            },
        );
        ConfigV1 {
            version: 1,
            agent: AgentConfig {
                provider,
                model,
                reasoning: Some(ReasoningLevel::try_new("high".to_owned()).unwrap()),
                system_prompt: "test".to_owned(),
                output_limit_tokens: NonZeroU64::new(128_000).unwrap(),
                max_steps_per_turn: NonZeroU32::new(100).unwrap(),
            },
            permissions: PermissionsConfig {
                mode: PermissionMode::DangerFullAccess,
            },
            compaction: CompactionConfig::default(),
            limits: LimitsConfig::default(),
            providers,
        }
    }

    #[test]
    fn status_labels_and_activity_flags() {
        assert_eq!(SessionUiStatus::Idle.label(), "idle");
        assert_eq!(SessionUiStatus::Streaming.label(), "streaming");
        assert_eq!(SessionUiStatus::Running.label(), "running");
        assert_eq!(
            SessionUiStatus::AwaitingApproval.label(),
            "awaiting approval"
        );
        assert_eq!(SessionUiStatus::Compacting.label(), "compacting");
        let retrying = SessionUiStatus::Retrying {
            attempt: NonZeroU32::new(2).unwrap(),
            max_attempts: NonZeroU32::new(3).unwrap(),
            delay: Duration::from_secs(4),
        };
        assert_eq!(retrying.label(), "retrying");
        assert!(!SessionUiStatus::Idle.is_active());
        assert!(retrying.is_active());
        assert!(SessionUiStatus::Streaming.is_streaming());
        assert!(!SessionUiStatus::Running.is_streaming());
    }

    #[test]
    fn live_idle_running_streaming_running_idle_transitions() {
        let mut view = SessionViewModel::from_events(session_id(), workspace(), &[]);
        assert_eq!(view.status, SessionUiStatus::Idle);
        assert!(view.is_empty());

        view.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::RunningTurn));
        assert_eq!(view.status, SessionUiStatus::Running);

        view.apply_ui_event(&UiEvent::EventAppended(turn_start()));
        view.apply_ui_event(&UiEvent::EventAppended(user_message()));
        assert_eq!(view.status, SessionUiStatus::Running);

        view.apply_ui_event(&UiEvent::StreamDelta {
            turn_id: turn_id(),
            step_id: step_id(),
            channel: StreamChannel::Text,
            text: "Hi".to_owned(),
        });
        assert_eq!(view.status, SessionUiStatus::Streaming);
        assert_eq!(view.provisional_text(), "Hi");
        view.apply_ui_event(&UiEvent::StreamDelta {
            turn_id: turn_id(),
            step_id: step_id(),
            channel: StreamChannel::Text,
            text: "lo".to_owned(),
        });
        view.apply_ui_event(&UiEvent::StreamDelta {
            turn_id: turn_id(),
            step_id: step_id(),
            channel: StreamChannel::Reasoning,
            text: "think".to_owned(),
        });
        assert_eq!(view.provisional_text(), "Hilo");
        assert_eq!(view.provisional_reasoning(), "think");
        assert!(!view.is_empty());

        view.apply_ui_event(&UiEvent::EventAppended(assistant_message()));
        assert!(view.provisional_text().is_empty());
        assert!(view.provisional_reasoning().is_empty());
        assert_eq!(view.status, SessionUiStatus::Running);

        view.apply_ui_event(&UiEvent::EventAppended(turn_end(TurnEndReason::Complete)));
        assert_eq!(view.last_turn_end, Some(TurnEndReason::Complete));
        assert!(!view.interrupted);
        view.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::Idle));
        assert_eq!(view.status, SessionUiStatus::Idle);
    }

    #[test]
    fn stream_delta_for_new_step_resets_provisional() {
        let mut view = SessionViewModel::from_events(session_id(), workspace(), &[]);
        view.apply_ui_event(&UiEvent::StreamDelta {
            turn_id: turn_id(),
            step_id: step_id(),
            channel: StreamChannel::Text,
            text: "old".to_owned(),
        });
        view.apply_ui_event(&UiEvent::StreamDelta {
            turn_id: turn_id(),
            step_id: step_id(),
            channel: StreamChannel::Reasoning,
            text: "old reason".to_owned(),
        });
        let other_step: StepId = OTHER_STEP_ID.parse().unwrap();
        view.apply_ui_event(&UiEvent::StreamDelta {
            turn_id: turn_id(),
            step_id: other_step,
            channel: StreamChannel::Text,
            text: "new".to_owned(),
        });
        assert_eq!(view.provisional_text(), "new");
        assert!(view.provisional_reasoning().is_empty());
        assert_eq!(view.status, SessionUiStatus::Streaming);
    }

    #[test]
    fn stop_and_idle_discard_uncommitted_provisional() {
        let mut view = SessionViewModel::from_events(session_id(), workspace(), &[]);
        view.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::RunningTurn));
        view.apply_ui_event(&UiEvent::StreamDelta {
            turn_id: turn_id(),
            step_id: step_id(),
            channel: StreamChannel::Text,
            text: "partial".to_owned(),
        });
        assert_eq!(view.status, SessionUiStatus::Streaming);
        view.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::Idle));
        assert!(view.provisional_text().is_empty());
        assert_eq!(view.status, SessionUiStatus::Idle);
    }

    #[test]
    fn approval_state_from_projection_and_live_events() {
        let events = vec![
            env(0, turn_start()),
            env(1, user_message()),
            env(2, approval_requested()),
        ];
        let projected = SessionViewModel::from_events(session_id(), workspace(), &events);
        assert_eq!(projected.status, SessionUiStatus::AwaitingApproval);
        let pending = projected.pending_approval().unwrap();
        assert_eq!(pending.approval_id, Some(approval_id()));
        assert_eq!(pending.tool.as_ref(), "shell.exec");
        assert_eq!(pending.requested_seq, Some(Seq(2)));
        assert!(pending.is_actionable());
        assert_eq!(
            pending.grant_key.as_ref(),
            Some(&SessionGrantKey::shell_exec("ls -la", "/tmp/workspace"))
        );
        let prompt = pending.prompt();
        assert_eq!(prompt.tool.as_ref(), "shell.exec");
        assert_eq!(prompt.reason, "shell requires approval");

        let mut live = SessionViewModel::from_events(session_id(), workspace(), &[]);
        live.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::RunningTurn));
        live.apply_ui_event(&UiEvent::EventAppended(approval_requested()));
        assert_eq!(live.status, SessionUiStatus::AwaitingApproval);
        assert_eq!(
            live.pending_approval().unwrap().approval_id,
            Some(approval_id())
        );
        live.apply_ui_event(&UiEvent::ApprovalRequired(prompt));
        assert_eq!(
            live.pending_approval().unwrap().reason.as_deref(),
            Some("shell requires approval")
        );
        live.apply_ui_event(&UiEvent::EventAppended(SessionEvent::ApprovalDecided {
            approval_id: approval_id(),
            decision: ApprovalDecision::Deny,
            decided_by: harutal_core::events::ApprovalActor::User,
        }));
        assert!(live.pending_approval().is_none());
        assert_eq!(live.status, SessionUiStatus::Running);

        let mut prompt_only = SessionViewModel::from_events(session_id(), workspace(), &[]);
        prompt_only.apply_ui_event(&UiEvent::ApprovalRequired(ApprovalPrompt {
            tool: ToolName::try_new("shell.exec".to_owned()).unwrap(),
            call: shell_call(),
            reason: "needs approval".to_owned(),
        }));
        let pending = prompt_only.pending_approval().unwrap();
        assert!(!pending.is_actionable());
        assert_eq!(pending.reason.as_deref(), Some("needs approval"));
        assert_eq!(prompt_only.status, SessionUiStatus::AwaitingApproval);
        prompt_only.apply_ui_event(&UiEvent::EventAppended(SessionEvent::ApprovalDecided {
            approval_id: approval_id(),
            decision: ApprovalDecision::Deny,
            decided_by: harutal_core::events::ApprovalActor::User,
        }));
        assert!(prompt_only.pending_approval().is_none());
    }

    #[test]
    fn approval_refresh_converges_with_replay() {
        let events = vec![
            env(0, turn_start()),
            env(1, user_message()),
            env(2, approval_requested()),
        ];
        let replay = SessionViewModel::from_events(session_id(), workspace(), &events);
        let mut live = SessionViewModel::from_events(session_id(), workspace(), &[]);
        live.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::RunningTurn));
        for envelope in &events {
            live.apply_ui_event(&UiEvent::EventAppended(envelope.event.clone()));
        }
        live.apply_events(&events);
        assert_eq!(live, replay);
        assert_eq!(live.status, SessionUiStatus::AwaitingApproval);
    }

    #[test]
    fn retry_state_enters_and_clears() {
        let mut live = SessionViewModel::from_events(session_id(), workspace(), &[]);
        live.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::RunningTurn));
        live.apply_ui_event(&UiEvent::StreamDelta {
            turn_id: turn_id(),
            step_id: step_id(),
            channel: StreamChannel::Text,
            text: "partial".to_owned(),
        });
        live.apply_ui_event(&UiEvent::EventAppended(retry_event(2)));
        assert_eq!(
            live.status,
            SessionUiStatus::Retrying {
                attempt: NonZeroU32::new(2).unwrap(),
                max_attempts: NonZeroU32::new(3).unwrap(),
                delay: Duration::from_secs(4),
            }
        );
        assert!(live.provisional_text().is_empty());
        let retry = live.retry.as_ref().unwrap();
        assert_eq!(retry.headline(), "Retrying request (2/3) in 4s");
        assert_eq!(retry.error.message, "rate limited");
        live.apply_ui_event(&UiEvent::EventAppended(request_attempt(2)));
        assert!(live.retry.is_none());
        assert_eq!(live.status, SessionUiStatus::Running);
        live.apply_ui_event(&UiEvent::EventAppended(retry_event(3)));
        assert_eq!(live.status.label(), "retrying");
        live.apply_ui_event(&UiEvent::EventAppended(SessionEvent::RequestFailed {
            request_id: request_id(),
            turn_id: turn_id(),
            step_id: step_id(),
            attempts: NonZeroU32::new(3).unwrap(),
            error: provider_error(),
        }));
        assert!(live.retry.is_none());
        assert_eq!(live.status, SessionUiStatus::Running);

        let events = vec![
            env(0, turn_start()),
            env(1, request_attempt(1)),
            env(2, retry_event(1)),
        ];
        let projected = SessionViewModel::from_events(session_id(), workspace(), &events);
        assert_eq!(projected.status.label(), "retrying");
        let retry = projected.retry.as_ref().unwrap();
        assert_eq!(retry.attempt.get(), 1);
        assert_eq!(retry.error.message, "rate limited");
    }

    #[test]
    fn compacting_reminder_tier_and_unclosed_transaction() {
        let mut live = SessionViewModel::from_events(session_id(), workspace(), &[]);
        live.apply_ui_event(&UiEvent::EventAppended(compaction_start()));
        assert_eq!(live.status, SessionUiStatus::Compacting);
        live.apply_ui_event(&UiEvent::EventAppended(reminder_event(ReminderTier::Hard)));
        assert_eq!(
            live.projection.context.active_reminder_tier,
            Some(ReminderTier::Hard)
        );
        live.apply_ui_event(&UiEvent::EventAppended(compaction_end(
            CompactionStatus::Ok,
        )));
        assert_eq!(live.projection.context.active_reminder_tier, None);
        assert_eq!(live.projection.context.last_input_tokens, None);
        assert_eq!(live.status, SessionUiStatus::Idle);

        live.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::Compacting));
        assert_eq!(live.status, SessionUiStatus::Compacting);
        live.apply_ui_event(&UiEvent::EventAppended(compaction_start()));
        live.apply_ui_event(&UiEvent::EventAppended(compaction_end(
            CompactionStatus::Ok,
        )));
        assert_eq!(live.status, SessionUiStatus::Idle);
        live.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::Idle));
        assert_eq!(live.status, SessionUiStatus::Idle);

        let unclosed = vec![
            env(0, compaction_start()),
            env(1, reminder_event(ReminderTier::Soft)),
        ];
        let projected = SessionViewModel::from_events(session_id(), workspace(), &unclosed);
        assert_eq!(projected.status, SessionUiStatus::Compacting);
        assert_eq!(
            projected.projection.failed_compactions,
            vec![compaction_id()]
        );
        assert_eq!(
            projected.projection.context.active_reminder_tier,
            Some(ReminderTier::Soft)
        );
        let meter = projected.context_meter(&ContextBudget::default());
        assert!(!meter.full_compaction_enabled);
        assert_eq!(meter.status, SessionUiStatus::Compacting);
    }

    #[test]
    fn auto_compaction_during_turn_returns_to_running() {
        let mut view = SessionViewModel::from_events(session_id(), workspace(), &[]);
        view.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::RunningTurn));
        view.apply_ui_event(&UiEvent::EventAppended(compaction_start()));
        assert_eq!(view.status, SessionUiStatus::Compacting);
        view.apply_ui_event(&UiEvent::EventAppended(compaction_end(
            CompactionStatus::Ok,
        )));
        assert_eq!(view.status, SessionUiStatus::Running);
    }

    #[test]
    fn exact_context_stats_and_budget_warnings() {
        let events = vec![
            env(0, turn_start()),
            env(1, usage_event(350_000)),
            env(2, reminder_event(ReminderTier::Soft)),
            env(3, turn_end(TurnEndReason::Complete)),
        ];
        let view = SessionViewModel::from_events(session_id(), workspace(), &events);
        assert_eq!(view.projection.context.last_input_tokens, Some(350_000));
        assert_eq!(
            view.projection.context.active_reminder_tier,
            Some(ReminderTier::Soft)
        );
        let budget = ContextBudget::default();
        let stats = view.context_stats(&budget);
        assert_eq!(stats.last_input_tokens, Some(350_000));
        assert_eq!(stats.effective_input_tokens, 869_952);
        assert_eq!(stats.context_window.get(), 1_000_000);
        assert_eq!(stats.output_limit_tokens.get(), 128_000);
        assert_eq!(stats.reminder_ratio.get(), 0.40);
        assert!(stats.range.is_none());
        let meter = view.context_meter(&budget);
        assert!(meter.warnings.is_empty());
        assert!(meter.full_compaction_enabled);
        assert_eq!(meter.active_reminder_tier, Some(ReminderTier::Soft));

        let small_window = ContextBudget {
            context_window: NonZeroU64::new(500_000).unwrap(),
            output_limit_tokens: NonZeroU64::new(128_000).unwrap(),
            policy: CompactionPolicy::default(),
        };
        assert_eq!(
            view.context_stats(&small_window).effective_input_tokens,
            369_952
        );
        let small_meter = view.context_meter(&small_window);
        assert!(small_meter.warnings.iter().any(|warning| matches!(
            warning,
            CompactionWarning::ContextWindowBelowBaseline { .. }
        )));

        let exhausted = ContextBudget {
            context_window: NonZeroU64::new(100_000).unwrap(),
            output_limit_tokens: NonZeroU64::new(100_000).unwrap(),
            policy: CompactionPolicy::default(),
        };
        let exhausted_meter = view.context_meter(&exhausted);
        assert_eq!(exhausted_meter.stats.effective_input_tokens, 0);
        assert!(exhausted_meter.warnings.iter().any(|warning| matches!(
            warning,
            CompactionWarning::OutputLimitExceedsInputBudget { .. }
        )));

        let mut live = SessionViewModel::from_events(session_id(), workspace(), &[]);
        live.apply_ui_event(&UiEvent::EventAppended(usage_event(123)));
        assert_eq!(live.projection.context.last_input_tokens, Some(123));
        live.apply_ui_event(&UiEvent::EventAppended(compaction_end(
            CompactionStatus::Ok,
        )));
        assert_eq!(live.projection.context.last_input_tokens, None);
        live.apply_ui_event(&UiEvent::CompactionProgress {
            status: CompactionStatus::Ok,
        });
        assert_eq!(live.projection.context.last_input_tokens, None);
    }

    #[test]
    fn instructions_notice_and_stateful_chain_indicator() {
        let events = vec![
            env(
                0,
                SessionEvent::SystemMessage {
                    text: "system".to_owned(),
                    sha256: Sha256Digest::from_bytes(b"system"),
                },
            ),
            env(1, instructions_snapshot()),
            env(2, request_header()),
            env(3, chain_event()),
        ];
        let view = SessionViewModel::from_events(session_id(), workspace(), &events);
        assert_eq!(view.projection.system_prompt.as_deref(), Some("system"));
        let instructions = view.instructions().unwrap();
        assert_eq!(instructions.files.len(), 2);
        assert_eq!(
            instructions.files[0],
            PathBuf::from("/tmp/workspace/AGENTS.md")
        );
        assert_eq!(instructions.text, "project guidance");
        assert!(view.projection.context.chain_tip.is_some());
        assert_eq!(view.projection.context.chain_reset_needed, None);

        let mut live = SessionViewModel::from_events(session_id(), workspace(), &[]);
        live.apply_ui_event(&UiEvent::EventAppended(instructions_snapshot()));
        assert!(live.instructions().is_some());
        live.apply_ui_event(&UiEvent::EventAppended(chain_event()));
        assert!(live.projection.context.chain_tip.is_some());
        live.apply_ui_event(&UiEvent::EventAppended(SessionEvent::ResponseChainReset {
            reason: ChainResetReason::ModelChange,
            previous_response_id: None,
        }));
        assert_eq!(
            live.projection.context.chain_reset_needed,
            Some(ChainResetReason::ModelChange)
        );
    }

    #[test]
    fn block_summaries_interrupted_turn_and_enforcement_violation() {
        let events = vec![
            env(0, turn_start()),
            env(1, block_completed(BlockId::new(0))),
            env(
                2,
                SessionEvent::CompactionViolation {
                    step_id: step_id(),
                    reason: ViolationReason::NoCompaction,
                },
            ),
            env(3, compaction_start()),
            env(4, compaction_end(CompactionStatus::Ok)),
            env(5, turn_end(TurnEndReason::Interrupted)),
        ];
        let view = SessionViewModel::from_events(session_id(), workspace(), &events);
        let summary = &view.block_summaries[&BlockId::new(0)];
        assert_eq!(summary.chars, 42);
        assert_eq!(summary.tool_results, 1);
        assert_eq!(
            summary
                .tools
                .get(&ToolName::try_new("shell.exec".to_owned()).unwrap()),
            Some(&1)
        );
        assert_eq!(view.enforcement_violation, None);
        assert!(view.interrupted);
        assert_eq!(view.last_turn_end, Some(TurnEndReason::Interrupted));

        let mut live = SessionViewModel::from_events(session_id(), workspace(), &[]);
        live.apply_ui_event(&UiEvent::EventAppended(turn_start()));
        live.apply_ui_event(&UiEvent::EventAppended(block_completed(BlockId::new(1))));
        assert!(live.block_summaries.contains_key(&BlockId::new(1)));
        live.apply_ui_event(&UiEvent::EventAppended(SessionEvent::CompactionViolation {
            step_id: step_id(),
            reason: ViolationReason::InvalidCompaction,
        }));
        assert_eq!(
            live.enforcement_violation,
            Some(ViolationReason::InvalidCompaction)
        );
        live.apply_ui_event(&UiEvent::EventAppended(compaction_start()));
        live.apply_ui_event(&UiEvent::EventAppended(compaction_end(
            CompactionStatus::Ok,
        )));
        assert_eq!(live.enforcement_violation, None);
        live.apply_ui_event(&UiEvent::EventAppended(turn_end(
            TurnEndReason::Interrupted,
        )));
        assert!(live.interrupted);
        live.apply_ui_event(&UiEvent::EventAppended(turn_start()));
        assert!(!live.interrupted);
    }

    #[test]
    fn drafts_preserved_across_session_switches_and_refreshes() {
        let mut app = AppViewModel::new();
        app.open_workspace(workspace());
        app.set_sessions(vec![
            list_item(session_id(), 10),
            list_item(session2_id(), 20),
        ]);
        app.apply_session_events(session_id(), workspace(), &[]);
        app.apply_session_events(session2_id(), workspace(), &[]);
        app.select_session(session_id());
        app.set_active_draft("draft one".to_owned());
        assert_eq!(app.active_draft(), "draft one");
        app.select_session(session2_id());
        assert_eq!(app.active_draft(), "");
        app.set_active_draft("draft two".to_owned());
        app.select_session(session_id());
        assert_eq!(app.active_draft(), "draft one");
        app.apply_session_projection(
            session_id(),
            workspace(),
            ProjectionEngine::derive_ui_state(&[]),
        );
        assert_eq!(app.active_draft(), "draft one");
        app.clear_active_draft();
        assert_eq!(app.active_draft(), "");
        app.select_session(session2_id());
        assert_eq!(app.active_draft(), "draft two");
    }

    #[test]
    fn replay_rebuild_matches_live_state() {
        let events = full_turn_events();
        let replay = SessionViewModel::from_events(session_id(), workspace(), &events);

        let mut live = SessionViewModel::from_events(session_id(), workspace(), &[]);
        live.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::RunningTurn));
        live.apply_ui_event(&UiEvent::StreamDelta {
            turn_id: turn_id(),
            step_id: step_id(),
            channel: StreamChannel::Reasoning,
            text: "why".to_owned(),
        });
        live.apply_ui_event(&UiEvent::StreamDelta {
            turn_id: turn_id(),
            step_id: step_id(),
            channel: StreamChannel::Text,
            text: "answer".to_owned(),
        });
        for envelope in &events {
            live.apply_ui_event(&UiEvent::EventAppended(envelope.event.clone()));
            if matches!(envelope.event, SessionEvent::ApprovalRequested { .. }) {
                live.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::AwaitingApproval));
                live.apply_ui_event(&UiEvent::ApprovalRequired(ApprovalPrompt {
                    tool: ToolName::try_new("shell.exec".to_owned()).unwrap(),
                    call: shell_call(),
                    reason: "shell requires approval".to_owned(),
                }));
            }
            if matches!(envelope.event, SessionEvent::ApprovalDecided { .. }) {
                live.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::RunningTurn));
            }
        }
        live.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::Idle));
        live.apply_events(&events);

        assert_eq!(live, replay);
        assert_eq!(replay.status, SessionUiStatus::Idle);
        assert_eq!(replay.last_turn_end, Some(TurnEndReason::Complete));
        assert!(replay.streaming_text.is_empty());
        assert!(replay.streaming_reasoning.is_empty());
        assert!(replay.pending_approvals.is_empty());
        assert!(replay.retry.is_none());
        assert_eq!(replay.raw_events, events);
        assert_eq!(replay.block_summaries.len(), 1);

        let mut idempotent = replay.clone();
        idempotent.apply_events(&events);
        assert_eq!(idempotent, replay);
    }

    #[test]
    fn projection_refresh_preserves_provisional_until_committed() {
        let prefix = vec![env(0, turn_start()), env(1, user_message())];
        let mut live = SessionViewModel::from_events(session_id(), workspace(), &prefix);
        assert_eq!(live.status, SessionUiStatus::Running);
        live.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::RunningTurn));
        live.apply_ui_event(&UiEvent::StreamDelta {
            turn_id: turn_id(),
            step_id: step_id(),
            channel: StreamChannel::Text,
            text: "par".to_owned(),
        });
        assert_eq!(live.status, SessionUiStatus::Streaming);
        live.apply_events(&prefix);
        assert_eq!(live.provisional_text(), "par");
        assert_eq!(live.status, SessionUiStatus::Streaming);

        let mut committed = prefix.clone();
        committed.push(env(2, assistant_message()));
        live.apply_events(&committed);
        assert!(live.provisional_text().is_empty());
        assert_eq!(live.status, SessionUiStatus::Running);

        let mut full = committed;
        full.push(env(3, turn_end(TurnEndReason::Complete)));
        live.apply_events(&full);
        assert!(live.provisional_text().is_empty());
        live.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::Idle));
        assert_eq!(live.status, SessionUiStatus::Idle);
    }

    #[test]
    fn transient_notices_and_app_empty_error_states() {
        let mut app = AppViewModel::new();
        assert!(app.workspace.is_none());
        assert!(app.sessions.is_empty());
        assert!(app.active_session().is_none());
        assert!(!app.top_bar.provider_model_configured);
        assert!(!app.top_bar.danger_full_access());
        assert!(!app.top_bar.stateful_responses);
        assert_eq!(app.top_bar.status, SessionUiStatus::Idle);
        assert!(app.top_bar.context_percent.is_none());
        assert_eq!(app.top_bar.effective_input_tokens, 869_952);

        app.push_notice(Notice::error("workspace open failed"));
        assert_eq!(app.notices.len(), 1);
        assert_eq!(app.notices[0].level, NoticeLevel::Error);
        app.dismiss_notices();
        assert!(app.notices.is_empty());

        app.set_session_load_error(Some(SessionLoadError::new(
            Some(session_id()),
            "events.jsonl",
            "sequence gap",
            false,
        )));
        assert_eq!(
            app.session_load_error.as_ref().unwrap().filename,
            "events.jsonl"
        );
        app.select_session(session_id());
        assert!(app.session_load_error.is_none());

        let mut view = SessionViewModel::from_events(session_id(), workspace(), &[]);
        assert!(view.is_empty());
        view.apply_ui_event(&UiEvent::Error("boom".to_owned()));
        view.apply_ui_event(&UiEvent::Warning("careful".to_owned()));
        assert_eq!(view.notices.len(), 2);
        assert_eq!(view.notices[0].level, NoticeLevel::Error);
        assert_eq!(view.notices[1].level, NoticeLevel::Warning);
        assert_eq!(view.notices[1].message, "careful");
        view.dismiss_notices();
        assert!(view.notices.is_empty());
    }

    #[test]
    fn session_list_from_summaries_and_running_markers() {
        let summary = SessionSummary {
            session_id: session_id(),
            workspace: workspace(),
            created_at: ts(),
            app_version: "0.0.0".to_owned(),
            updated_at: ts(),
            last_seq: Some(Seq(4)),
            last_message: Some(SessionSummaryMessage {
                seq: Seq(4),
                ts: ts(),
                role: SummaryMessageRole::Assistant,
                preview: "answer".to_owned(),
            }),
            title: Some("Custom title".to_owned()),
            running: true,
        };
        let item = SessionListItem::from(&summary);
        assert_eq!(item.preview.as_deref(), Some("answer"));
        assert_eq!(item.preview_role, Some(PreviewRole::Assistant));
        assert_eq!(item.title.as_deref(), Some("Custom title"));
        assert!(item.running);

        let mut app = AppViewModel::new();
        app.open_workspace(workspace());
        app.set_sessions(vec![
            list_item(session_id(), 10),
            list_item(session2_id(), 20),
        ]);
        assert_eq!(app.sessions[0].session_id, session2_id());
        app.set_session_running(session_id(), true);
        assert!(
            app.sessions
                .iter()
                .any(|item| item.session_id == session_id() && item.running)
        );
        app.apply_session_events(session_id(), workspace(), &[]);
        app.apply_ui_event(session_id(), &UiEvent::EventAppended(turn_start()));
        assert!(
            app.sessions
                .iter()
                .any(|item| item.session_id == session_id() && item.running)
        );
        app.apply_ui_event(
            session_id(),
            &UiEvent::EventAppended(turn_end(TurnEndReason::Complete)),
        );
        assert!(
            app.sessions
                .iter()
                .any(|item| item.session_id == session_id() && !item.running)
        );
    }

    #[test]
    fn config_summary_top_bar_badges_and_exact_pressure() {
        let config = test_config(true);
        let capabilities = config.resolve_agent_capabilities(None).unwrap();
        let mut app = AppViewModel::new();
        app.apply_config(&config, &capabilities).unwrap();
        assert_eq!(app.config_summary().provider.as_deref(), Some("deepseek"));
        assert_eq!(app.config_summary().model.as_deref(), Some("deepseek-v4"));
        assert_eq!(app.config_summary().reasoning.as_deref(), Some("high"));
        assert!(app.config_summary().provider_model_configured);
        assert!(app.config_summary().image_input);
        assert!(app.config_summary().stateful_responses);
        assert_eq!(
            app.top_bar.permission_mode,
            PermissionMode::DangerFullAccess
        );
        assert!(app.top_bar.danger_full_access());
        assert!(app.top_bar.stateful_responses);
        assert!(app.top_bar.provider_model_configured);
        assert_eq!(app.top_bar.context_window, 1_000_000);
        assert_eq!(app.top_bar.effective_input_tokens, 869_952);

        let debug = format!("{app:?}");
        assert!(
            !debug.contains("canary"),
            "config credentials must not reach the view model"
        );

        let stateless = test_config(false);
        let capabilities = stateless.resolve_agent_capabilities(None).unwrap();
        let summary = ConfigSummary::from_config(&stateless, &capabilities).unwrap();
        assert!(!summary.stateful_responses);

        let mut autodetect = test_config(false);
        autodetect
            .providers
            .get_mut(&ProviderId::try_new("deepseek".to_owned()).unwrap())
            .unwrap()
            .response_state = ResponseState::Autodetect;
        let summary = ConfigSummary::from_config(&autodetect, &capabilities).unwrap();
        assert!(
            summary.stateful_responses,
            "autodetect keeps the provider-side state indicator until a detection exists"
        );

        app.open_workspace(workspace());
        let events = vec![
            env(0, turn_start()),
            env(1, usage_event(350_000)),
            env(2, reminder_event(ReminderTier::Soft)),
            env(3, turn_end(TurnEndReason::Complete)),
        ];
        app.apply_session_events(session_id(), workspace(), &events);
        app.select_session(session_id());
        assert_eq!(app.top_bar.last_input_tokens, Some(350_000));
        assert_eq!(app.top_bar.active_reminder_tier, Some(ReminderTier::Soft));
        let percent = app.top_bar.context_percent.unwrap();
        assert!(
            (percent - 35.0_f32).abs() < 0.05,
            "unexpected context percent {percent}"
        );
        assert_eq!(app.top_bar.status, SessionUiStatus::Idle);
        assert_eq!(app.top_bar.workspace, Some(workspace()));
    }

    #[test]
    fn upsert_and_remove_session_views() {
        let mut app = AppViewModel::new();
        let view = SessionViewModel::from_events(session_id(), workspace(), &[]);
        app.upsert_session(view);
        assert_eq!(app.active_session_id, Some(session_id()));
        assert!(app.active_session().is_some());
        app.set_active_draft("keep me".to_owned());
        app.upsert_session(SessionViewModel::from_events(
            session_id(),
            workspace(),
            &[],
        ));
        assert_eq!(app.active_draft(), "keep me");
        app.upsert_session(SessionViewModel::from_events(
            session2_id(),
            workspace(),
            &[],
        ));
        assert_eq!(app.active_session_id, Some(session_id()));
        app.remove_session(session_id());
        assert!(app.active_session().is_none());
        assert_eq!(app.active_session_id, None);
        assert!(app.session(session2_id()).is_some());
    }

    #[test]
    fn full_compaction_enabled_only_when_idle() {
        let mut view = SessionViewModel::from_events(session_id(), workspace(), &[]);
        let budget = ContextBudget::default();
        assert!(view.context_meter(&budget).full_compaction_enabled);
        view.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::Compacting));
        let meter = view.context_meter(&budget);
        assert_eq!(meter.status, SessionUiStatus::Compacting);
        assert!(!meter.full_compaction_enabled);
        view.apply_ui_event(&UiEvent::StatusChanged(SessionStatus::Idle));
        assert!(view.context_meter(&budget).full_compaction_enabled);
    }
}
