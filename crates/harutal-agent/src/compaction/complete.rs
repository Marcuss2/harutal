//! Host complete compaction, retention, and overflow fallback.
//!
//! Complete compaction is host-driven and runs for `threshold` (exact provider usage at or above
//! `complete_ratio * E`), `overflow` (a context-overflow provider error), or `manual_complete`
//! (GUI Full compaction, including while idle). It retains a suffix of live blocks and indivisible
//! live summaries, summarizes every protected-free prefix span with a fixed seven-section template,
//! validates strict exact-character shrink, applies the transaction through the shared
//! [`CompactionPlan`] path, and refreshes pinned `AGENTS.md` instructions when `b0` is covered.

use std::collections::BTreeSet;
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use harutal_core::compaction::{CompactableUnit, CompactionPolicy, LiveBlockInfo, LiveSummaryInfo};
use harutal_core::content::{AssistantPart, ImageRef, OriginIdentity, UserContentPart};
use harutal_core::error::{CompactionError, SessionDiagnostic, ToolError};
use harutal_core::events::{
    CompactionStatus, CompactionTrigger, EventEnvelope, PruneAction, SessionEvent, ToolCallPayload,
    ToolOutcome, ToolResultPayload,
};
use harutal_core::ids::{
    BlockId, BlockRange, CallId, CompactionId, PromptCacheKey, Seq, SessionId, TurnId,
};
use harutal_core::llm::{
    GenerateRequest, HistoryItem, ProviderError, ProviderErrorKind, RequestProtocol,
    ResponsesRequestState, StreamEvent, UsageStats, WireToolMode,
};
use harutal_core::traits::{BlobReader, CancelToken, LlmClient};
use harutal_store::jsonl::JsonlLog;
use harutal_store::projection::{
    ActiveCompactionMap, ProjectedHistory, ProjectionEngine, append_block_footer,
    expand_context_checkpoints, runtime_notice_text_at, summary_tag, tool_error_content,
    truncate_tool_result,
};

use crate::compaction::apply::{CompactionPlan, apply_plan, next_compaction_id};
use crate::compaction::validate::{
    SummarySpan, derive_active_compaction_map, validate_summary_text,
};
use crate::prompt::PromptManager;
use crate::protocol::AgentError;
use crate::tools::pipeline::EventSink;

/// Fixed seven-section summary template and preservation rules for the summarizer request.
const SUMMARY_SYSTEM_PROMPT: &str = "You are the Harutal complete-compaction summarizer. You receive one protected-free span of the projected session history and must replace it with a compact summary that preserves every exact fact needed to continue the work.\n\nUse exactly these seven Markdown sections in order:\n## Goal\n## Constraints & Preferences\n## Progress\n## Outstanding Work\n## Key Decisions\n## Next Steps\n## Critical Context\n\nPreserve exact paths, commands, errors, identifiers, numbers, user instructions, and user corrections. User images are represented only as short text placeholders; never invent image contents. You have no tools and must not call any. Return only the summary text, with no preamble or trailing commentary.";

/// Dependencies for one host complete-compaction driver.
pub struct CompleteCompactionConfig {
    /// Append-only session log read before each compaction.
    pub log: JsonlLog,
    /// Provider origin identity for the summarizer request.
    pub origin: OriginIdentity,
    /// Active provider protocol; stateful Responses is normalized to a stateless summarizer request.
    pub protocol: RequestProtocol,
    /// Canonical provider client used for summarization.
    pub llm: Arc<dyn LlmClient>,
    /// Immutable session image blobs; the summarizer receives text placeholders only.
    pub blobs: Arc<dyn BlobReader>,
    /// Validated compaction policy, ratios, and summary cap.
    pub policy: CompactionPolicy,
    /// Requested output reserve `O`; clamped to the model maximum for summarizer requests.
    pub output_limit: NonZeroU64,
    /// Model maximum output tokens `max_output_tokens`.
    pub max_output_tokens: NonZeroU64,
    /// Durable event sink used for the transaction and any `AGENTS.md` refresh.
    pub sink: Arc<dyn EventSink>,
    /// Prompt manager whose pinned `AGENTS.md` chain is refreshed after a head replacement.
    pub prompt: Arc<Mutex<PromptManager>>,
    /// Stop cancellation token for summarization waits.
    pub cancel: CancelToken,
    /// Stable per-conversation prompt-cache routing key, when the provider opts in (ADR 0033).
    pub prompt_cache_key: Option<PromptCacheKey>,
    /// Host session identifier for base-URL overrides that need a stable conversation id
    /// (ADR 0039).
    pub session_id: Option<SessionId>,
}

/// Host complete-compaction driver shared by threshold, overflow, and manual Full paths.
pub struct CompleteCompactionDriver {
    config: CompleteCompactionConfig,
}

impl CompleteCompactionDriver {
    /// Creates a driver from its explicit dependencies.
    #[must_use]
    pub fn new(config: CompleteCompactionConfig) -> Self {
        Self { config }
    }

    /// Runs one complete compaction transaction for `trigger` and applies it when all spans shrink.
    ///
    /// On success the complete transaction is appended through [`apply_plan`] (preserving its
    /// three-batch crash windows) and, when the transaction replaces the first compactable unit
    /// (`b0`), the pinned `AGENTS.md` chain is re-read and a changed `instructions/snapshot` is
    /// appended after `compaction/end { status: "ok" }`. Pending typed warnings from that load
    /// follow the snapshot as `diagnostic/warning` events.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::Tool`] with [`CompactionError::Noop`] when no segment contains an
    /// eligible block or live summary. An automatic trigger (`threshold`, `overflow`) records that
    /// attempt as a failed transaction; an explicit `manual_complete` Full compaction appends
    /// nothing, because the typed no-op is answered in the UI. Returns a typed error and appends
    /// a failed transaction when a span is empty, the summarizer fails, or the returned text is
    /// oversized or does not strictly shrink. Returns [`ToolError::Cancelled`] and appends a
    /// cancelled transaction when Stop cancels summarization. Also returns store, provider, and
    /// sink errors unchanged.
    pub async fn run(
        &self,
        trigger: CompactionTrigger,
        active_turn: Option<TurnId>,
    ) -> Result<CompactionPlan, AgentError> {
        if trigger == CompactionTrigger::ModelBlocks {
            return Err(AgentError::InvalidState(
                "complete compaction does not accept the model_blocks trigger".to_owned(),
            ));
        }
        let events = expand_context_checkpoints(&self.config.log.read_active_prefix()?.events);
        let history =
            ProjectionEngine::derive_model_history(&events, &self.config.origin, active_turn);
        let compaction = derive_active_compaction_map(&events);
        let compaction_id = next_compaction_id();
        let planned = match plan_spans(&events, &history, &compaction, &self.config.policy, trigger)
        {
            Ok(planned) => planned,
            Err(PlanError::Noop(reason)) => {
                let error =
                    AgentError::Tool(ToolError::Compaction(CompactionError::Noop { reason }));
                if trigger == CompactionTrigger::ManualComplete {
                    // An explicit Full compaction answers the user directly: the typed no-op
                    // needs no durable transaction.
                    return Err(error);
                }
                // An automatic trigger acted on its own, so the log records that it found
                // nothing eligible to summarize.
                let message = error.to_string();
                return self.fail(
                    compaction_id,
                    trigger,
                    CompactionStatus::Failed { error: message },
                    error,
                    Vec::new(),
                );
            }
            Err(PlanError::Failed(error)) => {
                let message = error.to_string();
                return self.fail(
                    compaction_id,
                    trigger,
                    CompactionStatus::Failed { error: message },
                    error,
                    Vec::new(),
                );
            }
        };
        let mut middle_events = Vec::with_capacity(planned.len() * 2);
        let mut summarizer_events = Vec::with_capacity(planned.len());
        for span in &planned {
            if self.config.cancel.is_cancelled() {
                return self.fail(
                    compaction_id,
                    trigger,
                    CompactionStatus::Cancelled,
                    AgentError::Tool(ToolError::Cancelled),
                    summarizer_events,
                );
            }
            let (summary_text, usage, duration) = match self.summarize(&span.content).await {
                Ok(outcome) => (outcome.text, outcome.usage, outcome.duration),
                Err(SummarizeError::Cancelled { usage, duration }) => {
                    summarizer_events.push(summarizer_event(
                        compaction_id,
                        span.span.block_range,
                        usage,
                        duration,
                    ));
                    return self.fail(
                        compaction_id,
                        trigger,
                        CompactionStatus::Cancelled,
                        AgentError::Tool(ToolError::Cancelled),
                        summarizer_events,
                    );
                }
                Err(SummarizeError::Failed {
                    error,
                    usage,
                    duration,
                }) => {
                    summarizer_events.push(summarizer_event(
                        compaction_id,
                        span.span.block_range,
                        usage,
                        duration,
                    ));
                    let message = error.to_string();
                    return self.fail(
                        compaction_id,
                        trigger,
                        CompactionStatus::Failed { error: message },
                        AgentError::Provider(*error),
                        summarizer_events,
                    );
                }
            };
            let audit_event =
                summarizer_event(compaction_id, span.span.block_range, usage, duration);
            summarizer_events.push(audit_event.clone());
            if let Err(error) = validate_summary_text(
                &summary_text,
                &span.span,
                self.config.policy.max_summary_chars,
            ) {
                let message = error.to_string();
                return self.fail(
                    compaction_id,
                    trigger,
                    CompactionStatus::Failed { error: message },
                    AgentError::Tool(error),
                    summarizer_events,
                );
            }
            let chars = char_count(&summary_text);
            middle_events.push(SessionEvent::CompactionSummary {
                compaction_id,
                block_range: span.span.block_range,
                anchor_seq: span.span.anchor_seq,
                shadowed_seqs: span.span.shadowed_seqs.clone(),
                text: summary_text,
                chars,
                chars_freed: Some(span.span.removed_chars.saturating_sub(chars)),
                model: Some(self.config.origin.model.clone()),
            });
            middle_events.push(audit_event);
        }
        let mut transaction = Vec::with_capacity(middle_events.len() + 2);
        transaction.push(SessionEvent::CompactionStart {
            compaction_id,
            trigger,
        });
        transaction.extend(middle_events);
        transaction.push(SessionEvent::CompactionEnd {
            compaction_id,
            status: CompactionStatus::Ok,
        });
        let plan = CompactionPlan {
            compaction_id,
            trigger,
            events: transaction,
            replaced_head: planned.iter().any(|span| span.replaced_head),
            chain_reset: true,
        };
        apply_plan(self.config.sink.as_ref(), &plan)?;
        if plan.replaced_head {
            let (snapshot, warnings) = {
                let mut prompt = self
                    .config
                    .prompt
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let snapshot = prompt.refresh_instructions_if_changed()?;
                let warnings = prompt.take_pending_warnings();
                (snapshot, warnings)
            };
            let mut events = Vec::with_capacity(1 + warnings.len());
            if let Some(event) = snapshot {
                events.push(event);
            }
            events.extend(
                warnings
                    .into_iter()
                    .map(|warning| SessionEvent::Diagnostic(SessionDiagnostic::Warning(warning))),
            );
            if !events.is_empty() {
                self.config.sink.append_batch(&events)?;
            }
        }
        Ok(plan)
    }

    /// Appends a terminal failed or cancelled transaction and returns the original error.
    ///
    /// `extra_events` carries completed `compaction/summarizer` audit records so summarizer usage
    /// and latency remain durable even when the transaction fails or is cancelled.
    fn fail(
        &self,
        compaction_id: CompactionId,
        trigger: CompactionTrigger,
        status: CompactionStatus,
        error: AgentError,
        extra_events: Vec<SessionEvent>,
    ) -> Result<CompactionPlan, AgentError> {
        let mut events = Vec::with_capacity(extra_events.len() + 2);
        events.push(SessionEvent::CompactionStart {
            compaction_id,
            trigger,
        });
        events.extend(extra_events);
        events.push(SessionEvent::CompactionEnd {
            compaction_id,
            status,
        });
        if let Err(sink_error) = self.config.sink.append_batch(&events) {
            return Err(AgentError::Tool(sink_error));
        }
        Err(error)
    }

    /// Sends one bounded summarization request and accumulates its visible text, usage, and
    /// wall-clock duration.
    async fn summarize(&self, content: &str) -> Result<SummarizeOutcome, SummarizeError> {
        let started = Instant::now();
        let request = GenerateRequest {
            origin: self.config.origin.clone(),
            protocol: summarizer_protocol(&self.config.protocol),
            system: SUMMARY_SYSTEM_PROMPT.to_owned(),
            history: vec![HistoryItem::User {
                content: vec![UserContentPart::Text {
                    text: format!(
                        "Compact the following projected session span. Return only the summary text.\n\n{content}"
                    ),
                }],
            }],
            tool_mode: WireToolMode::None,
            reasoning: None,
            output_limit: self.config.output_limit.min(self.config.max_output_tokens),
            prompt_cache_key: self.config.prompt_cache_key.clone(),
            session_id: self.config.session_id,
        };
        let mut stream = self.config.llm.stream(
            request,
            self.config.blobs.as_ref(),
            self.config.cancel.clone(),
        );
        let mut text = String::new();
        let mut usage: Option<UsageStats> = None;
        let mut failure: Option<ProviderError> = None;
        let mut completed = false;
        loop {
            let mut cancelled = false;
            let next = {
                let cancelled_future = self.config.cancel.cancelled();
                tokio::pin!(cancelled_future);
                tokio::select! {
                    biased;
                    () = &mut cancelled_future => {
                        cancelled = true;
                        None
                    }
                    event = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)) => event,
                }
            };
            if cancelled || self.config.cancel.is_cancelled() {
                return Err(SummarizeError::Cancelled {
                    usage,
                    duration: started.elapsed(),
                });
            }
            let Some(event) = next else {
                failure = Some(ProviderError::new(
                    ProviderErrorKind::StreamInterrupted,
                    "summarizer stream ended before a terminal event",
                ));
                break;
            };
            match event {
                StreamEvent::TextDelta(delta) => text.push_str(&delta),
                StreamEvent::ReasoningDelta(_) | StreamEvent::ItemDone(_) => {}
                StreamEvent::Usage(stats) => usage = Some(stats),
                StreamEvent::ToolCallStart { .. }
                | StreamEvent::ToolCallArgsDelta { .. }
                | StreamEvent::ToolCallDone { .. } => {
                    failure = Some(ProviderError::new(
                        ProviderErrorKind::Parse,
                        "complete-compaction summarizer must not call tools",
                    ));
                    break;
                }
                StreamEvent::Completed { .. } => {
                    completed = true;
                    break;
                }
                StreamEvent::Incomplete { reason } => {
                    failure = Some(ProviderError::new(
                        ProviderErrorKind::StreamInterrupted,
                        format!("summarizer response incomplete: {reason}"),
                    ));
                    break;
                }
                StreamEvent::Failed(error) => {
                    if error.kind == ProviderErrorKind::Cancelled {
                        return Err(SummarizeError::Cancelled {
                            usage,
                            duration: started.elapsed(),
                        });
                    }
                    failure = Some(error);
                    break;
                }
            }
        }
        let duration = started.elapsed();
        if let Some(error) = failure {
            return Err(SummarizeError::Failed {
                error: Box::new(error),
                usage,
                duration,
            });
        }
        if !completed {
            return Err(SummarizeError::Failed {
                error: Box::new(ProviderError::new(
                    ProviderErrorKind::StreamInterrupted,
                    "summarizer stream ended without a terminal event",
                )),
                usage,
                duration,
            });
        }
        Ok(SummarizeOutcome {
            text,
            usage,
            duration,
        })
    }
}

/// One completed summarizer call's text, provider usage, and wall-clock duration.
struct SummarizeOutcome {
    text: String,
    usage: Option<UsageStats>,
    duration: Duration,
}

fn summarizer_event(
    compaction_id: CompactionId,
    block_range: BlockRange,
    usage: Option<UsageStats>,
    duration: Duration,
) -> SessionEvent {
    SessionEvent::CompactionSummarizer {
        compaction_id,
        block_range,
        usage,
        duration,
    }
}

/// Normalizes the session protocol to a stateless summarizer request.
fn summarizer_protocol(protocol: &RequestProtocol) -> RequestProtocol {
    match protocol {
        RequestProtocol::ChatCompletions => RequestProtocol::ChatCompletions,
        RequestProtocol::Responses { .. } => RequestProtocol::Responses {
            state: ResponsesRequestState::Stateless,
        },
    }
}

enum SummarizeError {
    Cancelled {
        usage: Option<UsageStats>,
        duration: Duration,
    },
    Failed {
        error: Box<ProviderError>,
        usage: Option<UsageStats>,
        duration: Duration,
    },
}

enum PlanError {
    Noop(String),
    Failed(AgentError),
}

struct PlannedSpan {
    span: SummarySpan,
    content: String,
    replaced_head: bool,
}

/// Plans every protected-free prefix span and its bounded summarizer input.
fn plan_spans(
    events: &[EventEnvelope],
    history: &ProjectedHistory,
    compaction: &ActiveCompactionMap,
    policy: &CompactionPolicy,
    trigger: CompactionTrigger,
) -> Result<Vec<PlannedSpan>, PlanError> {
    let units = &history.compactable_units;
    if units.is_empty() {
        return Err(PlanError::Noop(
            "complete compaction has no compactable blocks or live summaries".to_owned(),
        ));
    }
    let start = retained_start(units, policy, trigger);
    if start == 0 {
        return Err(PlanError::Noop(
            "complete compaction has no eligible prefix to summarize".to_owned(),
        ));
    }
    let prefix_end = unit_position(&units[start]);
    let protected = history
        .protected_user_seq
        .filter(|seq| seq.0 < prefix_end.0);
    let mut segments: Vec<(Option<Seq>, Seq)> = Vec::new();
    match protected {
        Some(protected_seq) => {
            segments.push((None, protected_seq));
            segments.push((Some(protected_seq), prefix_end));
        }
        None => segments.push((None, prefix_end)),
    }
    let mut planned = Vec::new();
    for (lower, upper) in segments {
        let mut selected_blocks = Vec::new();
        let mut selected_summaries = Vec::new();
        for unit in &units[..start] {
            match unit {
                CompactableUnit::LiveBlock(block) if in_segment(block.first_seq, lower, upper) => {
                    selected_blocks.push(block.clone());
                }
                CompactableUnit::LiveSummary(summary)
                    if in_segment(summary.anchor_seq, lower, upper) =>
                {
                    selected_summaries.push(summary.clone());
                }
                _ => {}
            }
        }
        if selected_blocks.is_empty() && selected_summaries.is_empty() {
            continue;
        }
        let span = build_complete_span(
            events,
            history,
            compaction,
            &selected_blocks,
            &selected_summaries,
            lower,
            upper,
        )
        .map_err(PlanError::Failed)?;
        let content = render_span_content(
            events,
            history,
            compaction,
            &selected_blocks,
            &selected_summaries,
            lower,
            upper,
        );
        if content.trim().is_empty() {
            return Err(PlanError::Failed(AgentError::Tool(ToolError::Compaction(
                CompactionError::InvalidRange {
                    reason: "complete compaction span has no content".to_owned(),
                },
            ))));
        }
        let replaced_head = span.block_range.from == BlockId::new(0);
        planned.push(PlannedSpan {
            span,
            content,
            replaced_head,
        });
    }
    if planned.is_empty() {
        return Err(PlanError::Noop(
            "complete compaction has no eligible prefix to summarize".to_owned(),
        ));
    }
    Ok(planned)
}

/// Returns the index of the first retained unit in the projected compactable-unit order.
fn retained_start(
    units: &[CompactableUnit],
    policy: &CompactionPolicy,
    trigger: CompactionTrigger,
) -> usize {
    let last = units.len().saturating_sub(1);
    if trigger == CompactionTrigger::ManualComplete {
        return last;
    }
    let total_chars = units
        .iter()
        .fold(0u64, |total, unit| total.saturating_add(unit_chars(unit)));
    let budget = policy.thresholds.retain_budget(total_chars);
    let mut retained_chars = unit_chars(&units[last]);
    let mut start = last;
    while start > 0 {
        let candidate = unit_chars(&units[start - 1]);
        if retained_chars.saturating_add(candidate) <= budget {
            retained_chars = retained_chars.saturating_add(candidate);
            start -= 1;
        } else {
            break;
        }
    }
    start
}

/// Returns the exact current projected characters of one compactable unit.
fn unit_chars(unit: &CompactableUnit) -> u64 {
    match unit {
        CompactableUnit::LiveBlock(block) => block.chars,
        CompactableUnit::LiveSummary(summary) => summary.chars,
    }
}

/// Returns the projected position of one compactable unit.
fn unit_position(unit: &CompactableUnit) -> Seq {
    match unit {
        CompactableUnit::LiveBlock(block) => block.first_seq,
        CompactableUnit::LiveSummary(summary) => summary.anchor_seq,
    }
}

/// Returns whether a sequence number lies strictly inside one protected-free segment.
fn in_segment(seq: Seq, lower: Option<Seq>, upper: Seq) -> bool {
    lower.is_none_or(|lower| seq.0 > lower.0) && seq.0 < upper.0
}

/// Builds the exact complete-compaction span for one protected-free segment.
fn build_complete_span(
    events: &[EventEnvelope],
    history: &ProjectedHistory,
    compaction: &ActiveCompactionMap,
    selected_blocks: &[LiveBlockInfo],
    selected_summaries: &[LiveSummaryInfo],
    lower: Option<Seq>,
    upper: Seq,
) -> Result<SummarySpan, AgentError> {
    let mut shadowed: BTreeSet<Seq> = BTreeSet::new();
    let mut removed_chars = 0u64;
    let mut shadows_images = false;
    let mut range_from: Option<BlockId> = None;
    let mut range_to: Option<BlockId> = None;
    for block in selected_blocks {
        crate::compaction::validate::insert_block_shadowed_seqs(
            events,
            compaction,
            block.first_seq,
            block.last_seq,
            &mut shadowed,
        );
        removed_chars = removed_chars.saturating_add(block.chars);
        widen_range(
            &mut range_from,
            &mut range_to,
            block.block_id,
            block.block_id,
        );
    }
    for summary in selected_summaries {
        let Some(active) = compaction.active_summaries.get(&summary.anchor_seq) else {
            return Err(invalid_span(
                "live summary disappeared during complete compaction",
            ));
        };
        shadowed.insert(active.event_seq);
        shadowed.insert(active.anchor_seq);
        shadowed.extend(active.shadowed_seqs.iter().copied());
        removed_chars = removed_chars.saturating_add(summary.chars);
        widen_range(
            &mut range_from,
            &mut range_to,
            summary.block_range.from,
            summary.block_range.to,
        );
    }
    for env in events {
        if !in_segment(env.seq, lower, upper) || compaction.shadowed_seqs.contains(&env.seq) {
            continue;
        }
        match &env.event {
            SessionEvent::UserMessage { content, .. } => {
                if history.protected_user_seq == Some(env.seq) {
                    continue;
                }
                let effective = effective_user_content(env.seq, content, compaction);
                shadowed.insert(env.seq);
                removed_chars = removed_chars.saturating_add(user_text_chars(&effective));
                if has_image(&effective) {
                    shadows_images = true;
                }
            }
            SessionEvent::RuntimeReset { reason } => {
                shadowed.insert(env.seq);
                removed_chars = removed_chars.saturating_add(char_count(&runtime_notice_text_at(
                    events, env.seq, *reason,
                )));
            }
            _ => {}
        }
    }
    let Some(anchor_seq) = shadowed.iter().next().copied() else {
        return Err(invalid_span("complete compaction span shadows no events"));
    };
    let Some(from) = range_from else {
        return Err(invalid_span("complete compaction span has no block range"));
    };
    let Some(to) = range_to else {
        return Err(invalid_span("complete compaction span has no block range"));
    };
    let block_range =
        BlockRange::new(from, to).map_err(|error| invalid_span(&error.to_string()))?;
    Ok(SummarySpan {
        block_range,
        anchor_seq,
        shadowed_seqs: shadowed.into_iter().collect(),
        removed_chars,
        shadows_images,
    })
}

/// Widens an inclusive block-id range.
fn widen_range(
    range_from: &mut Option<BlockId>,
    range_to: &mut Option<BlockId>,
    from: BlockId,
    to: BlockId,
) {
    let current_from = *range_from;
    *range_from = Some(current_from.map_or(from, |current| current.min(from)));
    let current_to = *range_to;
    *range_to = Some(current_to.map_or(to, |current| current.max(to)));
}

/// Builds the deterministic invalid-range error for an internal complete-compaction span failure.
fn invalid_span(reason: &str) -> AgentError {
    AgentError::Tool(ToolError::Compaction(CompactionError::InvalidRange {
        reason: reason.to_owned(),
    }))
}

/// Renders the currently projected content of one complete-compaction span for the summarizer.
fn render_span_content(
    events: &[EventEnvelope],
    history: &ProjectedHistory,
    compaction: &ActiveCompactionMap,
    selected_blocks: &[LiveBlockInfo],
    selected_summaries: &[LiveSummaryInfo],
    lower: Option<Seq>,
    upper: Seq,
) -> String {
    let mut entries: Vec<(Seq, String)> = Vec::new();
    for block in selected_blocks {
        let rendered = render_block_content(events, compaction, block);
        if !rendered.is_empty() {
            entries.push((block.first_seq, rendered));
        }
    }
    for summary in selected_summaries {
        if let Some(active) = compaction.active_summaries.get(&summary.anchor_seq) {
            let tag = summary_tag(summary.block_range);
            entries.push((summary.anchor_seq, format!("{tag}\n{}", active.text)));
        }
    }
    let selected_block_ranges: Vec<(u64, u64)> = selected_blocks
        .iter()
        .map(|block| (block.first_seq.0, block.last_seq.0))
        .collect();
    for env in events {
        if !in_segment(env.seq, lower, upper) || compaction.shadowed_seqs.contains(&env.seq) {
            continue;
        }
        match &env.event {
            SessionEvent::UserMessage { content, .. } => {
                if history.protected_user_seq == Some(env.seq) {
                    continue;
                }
                let effective = effective_user_content(env.seq, content, compaction);
                let rendered = render_user_content(&effective);
                if !rendered.is_empty() {
                    entries.push((env.seq, rendered));
                }
            }
            SessionEvent::RuntimeReset { reason } => {
                let inside_block = selected_block_ranges
                    .iter()
                    .any(|(first, last)| *first <= env.seq.0 && env.seq.0 <= *last);
                if !inside_block {
                    entries.push((env.seq, runtime_notice_text_at(events, env.seq, *reason)));
                }
            }
            _ => {}
        }
    }
    entries.sort_by_key(|(seq, _)| *seq);
    entries
        .into_iter()
        .map(|(_, text)| text)
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Renders one currently live block from the current projection state.
fn render_block_content(
    events: &[EventEnvelope],
    compaction: &ActiveCompactionMap,
    block: &LiveBlockInfo,
) -> String {
    let mut outer_calls: BTreeSet<CallId> = BTreeSet::new();
    let mut last_outer_result: Option<Seq> = None;
    for env in events {
        if !in_block(env.seq, block) {
            continue;
        }
        match &env.event {
            SessionEvent::ToolCall {
                call_id,
                payload: ToolCallPayload::RunCode(_),
                ..
            } => {
                outer_calls.insert(call_id.clone());
            }
            SessionEvent::ToolResult { call_id, .. } if outer_calls.contains(call_id) => {
                last_outer_result = Some(env.seq);
            }
            _ => {}
        }
    }
    let mut sections: Vec<String> = Vec::new();
    for env in events {
        if !in_block(env.seq, block) {
            continue;
        }
        match &env.event {
            SessionEvent::AssistantMessage { content, .. } => {
                let mut text = String::new();
                for part in content {
                    if let AssistantPart::Text { text: part_text } = part {
                        text.push_str(part_text);
                    }
                }
                if !text.is_empty() {
                    sections.push(text);
                }
            }
            SessionEvent::ToolCall {
                call_id,
                payload: ToolCallPayload::RunCode(args),
                ..
            } => {
                let encoded = serde_json::to_string(args).unwrap_or_else(|_| "{}".to_owned());
                sections.push(format!("[tool call {call_id}] run_code\n{encoded}"));
            }
            SessionEvent::ToolResult {
                call_id, outcome, ..
            } if outer_calls.contains(call_id) => {
                let content = projected_tool_result_content(
                    env.seq,
                    call_id,
                    outcome,
                    compaction,
                    block,
                    last_outer_result,
                );
                sections.push(format!("[tool result {call_id}]\n{content}"));
            }
            SessionEvent::RuntimeReset { reason } => {
                sections.push(runtime_notice_text_at(events, env.seq, *reason));
            }
            _ => {}
        }
    }
    sections.join("\n\n")
}

/// Returns the current projected content for one outer `run_code` result.
fn projected_tool_result_content(
    seq: Seq,
    call_id: &CallId,
    outcome: &ToolOutcome,
    compaction: &ActiveCompactionMap,
    block: &LiveBlockInfo,
    last_outer_result: Option<Seq>,
) -> String {
    if let Some(PruneAction::ToolResultsDropped {
        replacement_text, ..
    }) = compaction.pruned_payloads.get(&seq)
    {
        return replacement_text.clone();
    }
    let raw = match outcome {
        ToolOutcome::Ok(ToolResultPayload::RunCode { text }) => text.clone(),
        ToolOutcome::Ok(ToolResultPayload::HostTool(_)) => {
            format!("[unexpected nested host-tool result for {call_id}]")
        }
        ToolOutcome::Err(error) => tool_error_content(error),
    };
    let truncated = truncate_tool_result(&raw);
    if last_outer_result == Some(seq) {
        append_block_footer(&truncated, block.block_id)
    } else {
        truncated
    }
}

/// Returns whether a sequence number belongs to one live block's event range.
fn in_block(seq: Seq, block: &LiveBlockInfo) -> bool {
    block.first_seq.0 <= seq.0 && seq.0 <= block.last_seq.0
}

/// Returns the effective user content after any committed image-drop prune.
fn effective_user_content(
    seq: Seq,
    content: &[UserContentPart],
    compaction: &ActiveCompactionMap,
) -> Vec<UserContentPart> {
    match compaction.pruned_payloads.get(&seq) {
        Some(PruneAction::ImagesDropped { replacement }) => replacement.clone(),
        _ => content.to_vec(),
    }
}

/// Renders user text with short attachment placeholders instead of image bytes.
fn render_user_content(content: &[UserContentPart]) -> String {
    let mut parts = Vec::new();
    for part in content {
        match part {
            UserContentPart::Text { text } => parts.push(text.clone()),
            UserContentPart::Image(image) => parts.push(image_placeholder(image)),
        }
    }
    parts.join("\n")
}

/// Returns a short text placeholder naming one image attachment.
fn image_placeholder(image: &ImageRef) -> String {
    let label = match image.name.as_deref().filter(|name| !name.is_empty()) {
        Some(name) => format!("{name}, sha256 {}", image.sha256),
        None => format!("sha256 {}", image.sha256),
    };
    format!(
        "[image: {label} ({}, {} bytes)]",
        image.media_type.mime_type(),
        image.bytes.get()
    )
}

/// Returns the exact Unicode character count of the text parts of a user message.
fn user_text_chars(content: &[UserContentPart]) -> u64 {
    let mut total = 0u64;
    for part in content {
        if let UserContentPart::Text { text } = part {
            total = total.saturating_add(char_count(text));
        }
    }
    total
}

/// Returns whether the content contains any projected image part.
fn has_image(content: &[UserContentPart]) -> bool {
    content
        .iter()
        .any(|part| matches!(part, UserContentPart::Image(_)))
}

/// Returns the exact Unicode character count as `u64`.
fn char_count(text: &str) -> u64 {
    u64::try_from(text.chars().count()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests;
