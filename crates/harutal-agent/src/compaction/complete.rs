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

use harutal_core::compaction::{CompactableUnit, CompactionPolicy, LiveBlockInfo, LiveSummaryInfo};
use harutal_core::content::{AssistantPart, ImageRef, OriginIdentity, UserContentPart};
use harutal_core::error::{CompactionError, SessionDiagnostic, ToolError};
use harutal_core::events::{
    CompactionStatus, CompactionTrigger, EventEnvelope, PruneAction, SessionEvent, ToolCallPayload,
    ToolOutcome, ToolResultPayload,
};
use harutal_core::ids::{BlockId, BlockRange, CallId, CompactionId, PromptCacheKey, Seq, TurnId};
use harutal_core::llm::{
    GenerateRequest, HistoryItem, ProviderError, ProviderErrorKind, RequestProtocol,
    ResponsesRequestState, StreamEvent, WireToolMode,
};
use harutal_core::traits::{BlobReader, CancelToken, LlmClient};
use harutal_store::jsonl::JsonlLog;
use harutal_store::projection::{
    ActiveCompactionMap, ProjectedHistory, ProjectionEngine, append_block_footer,
    expand_context_checkpoints, runtime_notice_text, summary_tag, tool_error_content,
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
        let events =
            expand_context_checkpoints(&self.config.log.read_context_prefix()?.prefix.events);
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
                );
            }
            Err(PlanError::Failed(error)) => {
                let message = error.to_string();
                return self.fail(
                    compaction_id,
                    trigger,
                    CompactionStatus::Failed { error: message },
                    error,
                );
            }
        };
        let mut summary_events = Vec::with_capacity(planned.len());
        for span in &planned {
            if self.config.cancel.is_cancelled() {
                return self.fail(
                    compaction_id,
                    trigger,
                    CompactionStatus::Cancelled,
                    AgentError::Tool(ToolError::Cancelled),
                );
            }
            let summary_text = match self.summarize(&span.content).await {
                Ok(text) => text,
                Err(SummarizeError::Cancelled) => {
                    return self.fail(
                        compaction_id,
                        trigger,
                        CompactionStatus::Cancelled,
                        AgentError::Tool(ToolError::Cancelled),
                    );
                }
                Err(SummarizeError::Failed(error)) => {
                    let message = error.to_string();
                    return self.fail(
                        compaction_id,
                        trigger,
                        CompactionStatus::Failed { error: message },
                        AgentError::Provider(error),
                    );
                }
            };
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
                );
            }
            let chars = char_count(&summary_text);
            summary_events.push(SessionEvent::CompactionSummary {
                compaction_id,
                block_range: span.span.block_range,
                anchor_seq: span.span.anchor_seq,
                shadowed_seqs: span.span.shadowed_seqs.clone(),
                text: summary_text,
                chars,
                chars_freed: Some(span.span.removed_chars.saturating_sub(chars)),
                model: Some(self.config.origin.model.clone()),
            });
        }
        let mut transaction = Vec::with_capacity(summary_events.len() + 2);
        transaction.push(SessionEvent::CompactionStart {
            compaction_id,
            trigger,
        });
        transaction.extend(summary_events);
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
    fn fail(
        &self,
        compaction_id: CompactionId,
        trigger: CompactionTrigger,
        status: CompactionStatus,
        error: AgentError,
    ) -> Result<CompactionPlan, AgentError> {
        let events = [
            SessionEvent::CompactionStart {
                compaction_id,
                trigger,
            },
            SessionEvent::CompactionEnd {
                compaction_id,
                status,
            },
        ];
        if let Err(sink_error) = self.config.sink.append_batch(&events) {
            return Err(AgentError::Tool(sink_error));
        }
        Err(error)
    }

    /// Sends one bounded summarization request and accumulates its visible text.
    async fn summarize(&self, content: &str) -> Result<String, SummarizeError> {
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
        };
        let mut stream = self.config.llm.stream(
            request,
            self.config.blobs.as_ref(),
            self.config.cancel.clone(),
        );
        let mut text = String::new();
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
                return Err(SummarizeError::Cancelled);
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
                StreamEvent::ReasoningDelta(_)
                | StreamEvent::ItemDone(_)
                | StreamEvent::Usage(_) => {}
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
                        return Err(SummarizeError::Cancelled);
                    }
                    failure = Some(error);
                    break;
                }
            }
        }
        if let Some(error) = failure {
            return Err(SummarizeError::Failed(error));
        }
        if !completed {
            return Err(SummarizeError::Failed(ProviderError::new(
                ProviderErrorKind::StreamInterrupted,
                "summarizer stream ended without a terminal event",
            )));
        }
        Ok(text)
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
    Cancelled,
    Failed(ProviderError),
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
        for value in block.first_seq.0..=block.last_seq.0 {
            shadowed.insert(Seq(value));
        }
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
                removed_chars =
                    removed_chars.saturating_add(char_count(&runtime_notice_text(*reason)));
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
                    entries.push((env.seq, runtime_notice_text(*reason)));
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
                sections.push(runtime_notice_text(*reason));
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
mod tests {
    use std::collections::BTreeMap;
    use std::num::{NonZeroU32, NonZeroU64};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use harutal_config::credentials::CredentialRef;
    use harutal_config::schema::{ConfigV1, ModelConfig, ProviderConfig, ResponseState};
    use harutal_config::xdg::XdgRoots;
    use harutal_core::SecretString;
    use harutal_core::content::ImageMediaType;
    use harutal_core::error::{DiagnosticWarning, ImageError};
    use harutal_core::events::{ChainResetReason, EventEnvelope, SessionHeader, TurnEndReason};
    use harutal_core::ids::{
        ApiProtocol, BaseUrl, CallId, ChainId, ModelId, ProviderId, RequestId, ResponseId, Seq,
        SessionId, Sha256Digest, StepId, TurnId,
    };
    use harutal_core::llm::{FinishReason, ModelCapabilities, Provenance, Resolved};
    use harutal_core::tools::RunCodeArgs;
    use harutal_llm::test_support::{MockOpenAiServer, MockResponse};
    use harutal_llm::{HttpLlmClient, ProviderResolver};
    use harutal_store::jsonl::JsonlLog;
    use harutal_store::projection::compute_block_chars;
    use jiff::Timestamp;
    use serde_json::json;

    use super::*;
    use crate::actor::SessionEventSink;

    static NEXT_ID: AtomicU64 = AtomicU64::new(1);

    fn next_id() -> u128 {
        u128::from(NEXT_ID.fetch_add(1, Ordering::Relaxed))
    }

    fn session_id() -> SessionId {
        SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1, 0))
    }

    fn turn_id() -> TurnId {
        TurnId::from_u128(next_id())
    }

    fn step_id() -> StepId {
        StepId::from_u128(next_id())
    }

    fn request_id() -> RequestId {
        RequestId::from_u128(next_id())
    }

    struct NoBlobs;

    impl BlobReader for NoBlobs {
        fn read_blob(&self, digest: &Sha256Digest) -> Result<Vec<u8>, ImageError> {
            Err(ImageError::MissingBlob { digest: *digest })
        }
    }

    struct TestResolver {
        max_output_tokens: NonZeroU64,
    }

    impl ProviderResolver for TestResolver {
        fn credential(&self, _provider: &ProviderId) -> Result<SecretString, ProviderError> {
            Ok(SecretString::from("offline-test-secret"))
        }

        fn capabilities(&self, _provider: &ProviderId, _model: &ModelId) -> ModelCapabilities {
            let mut capabilities = ModelCapabilities::conservative_fallback();
            capabilities.max_output_tokens =
                Resolved::new(self.max_output_tokens, Provenance::User);
            capabilities.image_input = Resolved::new(true, Provenance::User);
            capabilities
        }

        fn max_retries(&self, _provider: &ProviderId) -> u32 {
            0
        }

        fn timeout(&self, _provider: &ProviderId) -> Duration {
            Duration::from_secs(5)
        }
    }

    struct TestFixture {
        _temp: tempfile::TempDir,
        workspace: PathBuf,
        log: JsonlLog,
        sink: Arc<SessionEventSink>,
        server: MockOpenAiServer,
        prompt: Arc<Mutex<PromptManager>>,
        llm: Arc<dyn LlmClient>,
        blobs: Arc<dyn BlobReader>,
        origin: OriginIdentity,
        cancel: CancelToken,
        policy: CompactionPolicy,
        output_limit: NonZeroU64,
        max_output_tokens: NonZeroU64,
    }

    impl TestFixture {
        async fn new(agents_md: Option<&str>, policy: CompactionPolicy) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let workspace = root.join("workspace");
            std::fs::create_dir_all(&workspace).unwrap();
            if let Some(content) = agents_md {
                std::fs::write(workspace.join("AGENTS.md"), content).unwrap();
            }
            let xdg = XdgRoots::for_home(&root).unwrap();
            let server = MockOpenAiServer::start(true).await.unwrap();
            let provider_id = ProviderId::try_new("mock".to_owned()).unwrap();
            let model_id = ModelId::try_new("mock-model".to_owned()).unwrap();
            let provider = ProviderConfig {
                display_name: "Offline Mock".to_owned(),
                base_url: BaseUrl::parse(&server.base_url()).unwrap(),
                api: ApiProtocol::Responses,
                response_state: ResponseState::Stateless,
                credential: CredentialRef::parse("credential:offline").unwrap(),
                timeout_ms: 5_000,
                max_retries: 0,
                prompt_cache_key: false,
                models: BTreeMap::from([(model_id.clone(), ModelConfig::default())]),
            };
            let mut config = ConfigV1::default();
            config.agent.provider = provider_id.clone();
            config.agent.model = model_id;
            config.providers.insert(provider_id, provider);
            config.validate().unwrap();
            let prompt = PromptManager::new(&xdg, &workspace, &config, &[]).unwrap();
            let origin = prompt.origin().clone();
            let max_output_tokens = NonZeroU64::new(64_000).unwrap();
            let output_limit = NonZeroU64::new(200_000).unwrap();
            let resolver: Arc<dyn ProviderResolver> = Arc::new(TestResolver { max_output_tokens });
            let llm: Arc<dyn LlmClient> =
                Arc::new(HttpLlmClient::new(resolver, root.join("cache")));
            let log = JsonlLog::new(root.join("events.jsonl"));
            log.create(&SessionHeader::new(
                session_id(),
                Timestamp::now(),
                workspace.clone(),
                "0.0.0",
            ))
            .unwrap();
            let sink = Arc::new(SessionEventSink::new(log.clone()));
            let blobs: Arc<dyn BlobReader> = Arc::new(NoBlobs);
            Self {
                _temp: temp,
                workspace,
                log,
                sink,
                server,
                prompt: Arc::new(Mutex::new(prompt)),
                llm,
                blobs,
                origin,
                cancel: CancelToken::new(),
                policy,
                output_limit,
                max_output_tokens,
            }
        }

        fn driver(&self) -> CompleteCompactionDriver {
            let sink = Arc::clone(&self.sink) as Arc<dyn EventSink>;
            CompleteCompactionDriver::new(CompleteCompactionConfig {
                log: self.log.clone(),
                origin: self.origin.clone(),
                protocol: RequestProtocol::Responses {
                    state: ResponsesRequestState::Stateless,
                },
                llm: Arc::clone(&self.llm),
                blobs: Arc::clone(&self.blobs),
                policy: self.policy,
                output_limit: self.output_limit,
                max_output_tokens: self.max_output_tokens,
                sink,
                prompt: Arc::clone(&self.prompt),
                cancel: self.cancel.clone(),
                prompt_cache_key: None,
            })
        }

        fn append(&self, events: &[SessionEvent]) -> Vec<Seq> {
            self.sink.append_batch(events).unwrap()
        }

        fn events(&self) -> Vec<EventEnvelope> {
            self.log.read_valid_prefix().unwrap().events
        }

        fn projection(&self, active_turn: Option<TurnId>) -> ProjectedHistory {
            ProjectionEngine::derive_model_history(&self.events(), &self.origin, active_turn)
        }
    }

    fn responses_sse(response_id: &str, text: &str) -> String {
        let created = json!({
            "type": "response.created",
            "sequence_number": 1,
            "response": {
                "id": response_id,
                "object": "response",
                "status": "in_progress",
                "model": "mock-model",
                "store": false
            }
        });
        let delta = json!({
            "type": "response.output_text.delta",
            "sequence_number": 2,
            "item_id": "msg_live",
            "output_index": 0,
            "delta": text
        });
        let done = json!({
            "type": "response.output_item.done",
            "sequence_number": 3,
            "output_index": 0,
            "item": {
                "id": "msg_live",
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": text}]
            }
        });
        let completed = json!({
            "type": "response.completed",
            "sequence_number": 4,
            "response": {
                "id": response_id,
                "object": "response",
                "status": "completed",
                "model": "mock-model",
                "store": false,
                "usage": {
                    "input_tokens": 1000,
                    "output_tokens": 50,
                    "total_tokens": 1050
                }
            }
        });
        format!(
            "event: response.created\ndata: {created}\n\nevent: response.output_text.delta\ndata: {delta}\n\nevent: response.output_item.done\ndata: {done}\n\nevent: response.completed\ndata: {completed}\n\n"
        )
    }

    fn push_summary(fixture: &TestFixture, response_id: &str, text: &str) {
        fixture.server.push(
            "/v1/responses",
            MockResponse::sse(&responses_sse(response_id, text)),
        );
    }

    fn start_turn(fixture: &TestFixture, prompt: &str) -> TurnId {
        let turn = turn_id();
        fixture.append(&[
            SessionEvent::TurnStart { turn_id: turn },
            SessionEvent::UserMessage {
                turn_id: turn,
                content: vec![UserContentPart::Text {
                    text: prompt.to_owned(),
                }],
            },
        ]);
        turn
    }

    fn start_turn_with_image(fixture: &TestFixture, prompt: &str, image_name: &str) -> TurnId {
        let turn = turn_id();
        let image = ImageRef {
            sha256: Sha256Digest::from_bytes(image_name.as_bytes()),
            media_type: ImageMediaType::Png,
            bytes: NonZeroU64::new(123).unwrap(),
            width: NonZeroU32::new(10).unwrap(),
            height: NonZeroU32::new(10).unwrap(),
            name: Some(image_name.to_owned()),
        };
        fixture.append(&[
            SessionEvent::TurnStart { turn_id: turn },
            SessionEvent::UserMessage {
                turn_id: turn,
                content: vec![
                    UserContentPart::Text {
                        text: prompt.to_owned(),
                    },
                    UserContentPart::Image(image),
                ],
            },
        ]);
        turn
    }

    fn end_turn(fixture: &TestFixture, turn: TurnId) {
        fixture.append(&[SessionEvent::TurnEnd {
            turn_id: turn,
            reason: TurnEndReason::Complete,
        }]);
    }

    fn count_blocks(events: &[EventEnvelope]) -> usize {
        events
            .iter()
            .filter(|env| matches!(env.event, SessionEvent::BlockCompleted { .. }))
            .count()
    }

    /// Appends one 100-character tool block: 83 assistant chars + `pass` + `ok` + footer.
    fn tool_block(fixture: &TestFixture, turn: TurnId) -> BlockId {
        let events = fixture.events();
        let block_id = BlockId::new(u64::try_from(count_blocks(&events)).unwrap());
        let step = step_id();
        let call_id = CallId::try_new(format!("call_{}", next_id())).unwrap();
        let seqs = fixture.append(&[
            SessionEvent::AssistantMessage {
                turn_id: turn,
                step_id: step,
                content: vec![AssistantPart::Text {
                    text: "a".repeat(83),
                }],
                provider_items: Vec::new(),
                finish_reason: Some(FinishReason::ToolCalls),
            },
            SessionEvent::ToolCall {
                call_id: call_id.clone(),
                turn_id: turn,
                step_id: step,
                payload: ToolCallPayload::RunCode(RunCodeArgs {
                    code: "pass".to_owned(),
                    timeout: None,
                }),
            },
        ]);
        let first_seq = seqs[0];
        let result_seqs = fixture.append(&[SessionEvent::ToolResult {
            call_id,
            outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                text: "ok".to_owned(),
            }),
            duration: Duration::ZERO,
        }]);
        let last_seq = result_seqs[0];
        let events = fixture.events();
        let chars = compute_block_chars(&events, first_seq, last_seq, block_id);
        fixture.append(&[SessionEvent::BlockCompleted {
            block_id,
            first_seq,
            last_seq,
            chars,
            tool_results: 1,
            tools: BTreeMap::new(),
            preview: "preview".to_owned(),
        }]);
        block_id
    }

    fn block_seqs(events: &[EventEnvelope], block_id: BlockId) -> Vec<Seq> {
        let record = events
            .iter()
            .find_map(|env| match &env.event {
                SessionEvent::BlockCompleted {
                    block_id: id,
                    first_seq,
                    last_seq,
                    ..
                } if *id == block_id => Some((*first_seq, *last_seq)),
                _ => None,
            })
            .unwrap();
        (record.0.0..=record.1.0).map(Seq).collect()
    }

    struct SummaryRow {
        block_range: BlockRange,
        anchor_seq: Seq,
        shadowed_seqs: Vec<Seq>,
        text: String,
        chars: u64,
        chars_freed: Option<u64>,
    }

    fn summaries(events: &[EventEnvelope]) -> Vec<SummaryRow> {
        events
            .iter()
            .filter_map(|env| match &env.event {
                SessionEvent::CompactionSummary {
                    block_range,
                    anchor_seq,
                    shadowed_seqs,
                    text,
                    chars,
                    chars_freed,
                    ..
                } => Some(SummaryRow {
                    block_range: *block_range,
                    anchor_seq: *anchor_seq,
                    shadowed_seqs: shadowed_seqs.clone(),
                    text: text.clone(),
                    chars: *chars,
                    chars_freed: *chars_freed,
                }),
                _ => None,
            })
            .collect()
    }

    fn last_end_status(events: &[EventEnvelope]) -> Option<CompactionStatus> {
        events.iter().rev().find_map(|env| match &env.event {
            SessionEvent::CompactionEnd { status, .. } => Some(status.clone()),
            _ => None,
        })
    }

    fn range(from: u64, to: u64) -> BlockRange {
        BlockRange::new(BlockId::new(from), BlockId::new(to)).unwrap()
    }

    #[tokio::test]
    async fn threshold_retains_exact_char_budget_and_requests_seven_section_summary() {
        let fixture = TestFixture::new(None, CompactionPolicy::default()).await;
        let turn = start_turn(&fixture, "work");
        for _ in 0..5 {
            tool_block(&fixture, turn);
        }
        let before = fixture.projection(Some(turn));
        assert_eq!(
            before
                .live_blocks
                .iter()
                .map(|block| block.chars)
                .collect::<Vec<_>>(),
            vec![99, 99, 99, 99, 99]
        );
        push_summary(&fixture, "resp_1", "S1");

        let plan = fixture
            .driver()
            .run(CompactionTrigger::Threshold, Some(turn))
            .await
            .unwrap();
        assert_eq!(plan.trigger, CompactionTrigger::Threshold);
        assert!(plan.replaced_head);
        assert!(plan.chain_reset);

        let events = fixture.events();
        let summaries = summaries(&events);
        assert_eq!(summaries.len(), 1);
        let row = &summaries[0];
        assert_eq!(row.block_range, range(0, 3));
        let mut expected_shadowed: Vec<Seq> = Vec::new();
        for id in 0..4 {
            expected_shadowed.extend(block_seqs(&events, BlockId::new(id)));
        }
        expected_shadowed.sort();
        assert_eq!(row.anchor_seq, expected_shadowed[0]);
        assert_eq!(row.shadowed_seqs, expected_shadowed);
        assert_eq!(row.text, "S1");
        assert_eq!(row.chars, 2);
        assert_eq!(row.chars_freed, Some(394));
        assert_eq!(last_end_status(&events), Some(CompactionStatus::Ok));

        let after = fixture.projection(Some(turn));
        assert_eq!(
            after
                .live_blocks
                .iter()
                .map(|block| block.block_id)
                .collect::<Vec<_>>(),
            vec![BlockId::new(4)]
        );
        assert_eq!(after.live_summaries.len(), 1);
        assert_eq!(after.live_summaries[0].block_range, range(0, 3));
        assert_eq!(after.live_summaries[0].chars, 2);
        assert_eq!(after.last_input_tokens, None);

        let captured = fixture.server.captured_requests();
        assert_eq!(captured.len(), 1);
        let body = captured[0].json().unwrap();
        assert!(body.get("tools").is_none());
        assert_eq!(body["parallel_tool_calls"], json!(false));
        assert_eq!(body["store"], json!(false));
        assert_eq!(body["max_output_tokens"], json!(64_000));
        let instructions = body["instructions"].as_str().unwrap();
        for section in [
            "## Goal",
            "## Constraints & Preferences",
            "## Progress",
            "## Outstanding Work",
            "## Key Decisions",
            "## Next Steps",
            "## Critical Context",
        ] {
            assert!(instructions.contains(section), "missing section {section}");
        }
        let serialized = serde_json::to_string(&body).unwrap();
        assert!(serialized.contains("aaaa"));
        assert!(serialized.contains("[tool result"));
        assert!(!serialized.contains("image_url"));
        assert!(!serialized.contains("input_image"));
        assert!(!serialized.contains("data:image"));
    }

    #[tokio::test]
    async fn overflow_uses_exact_char_budget_even_with_overestimated_window() {
        let fixture = TestFixture::new(None, CompactionPolicy::default()).await;
        let turn = start_turn(&fixture, "work");
        for _ in 0..5 {
            tool_block(&fixture, turn);
        }
        push_summary(&fixture, "resp_overflow", "S1");

        let plan = fixture
            .driver()
            .run(CompactionTrigger::Overflow, Some(turn))
            .await
            .unwrap();
        assert_eq!(plan.trigger, CompactionTrigger::Overflow);
        let events = fixture.events();
        let summaries = summaries(&events);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].block_range, range(0, 3));
        let after = fixture.projection(Some(turn));
        assert_eq!(
            after
                .live_blocks
                .iter()
                .map(|block| block.block_id)
                .collect::<Vec<_>>(),
            vec![BlockId::new(4)]
        );
    }

    #[tokio::test]
    async fn manual_complete_while_idle_retains_newest_block_and_current_prompt() {
        let fixture = TestFixture::new(None, CompactionPolicy::default()).await;
        let first = start_turn(&fixture, "first prompt");
        tool_block(&fixture, first);
        tool_block(&fixture, first);
        end_turn(&fixture, first);
        let second = start_turn(&fixture, "second prompt");
        tool_block(&fixture, second);
        tool_block(&fixture, second);
        end_turn(&fixture, second);
        let before = fixture.projection(None);
        let protected = before.protected_user_seq.unwrap();
        let first_user_seq = fixture
            .events()
            .iter()
            .find_map(|env| match &env.event {
                SessionEvent::UserMessage { .. } => Some(env.seq),
                _ => None,
            })
            .unwrap();
        push_summary(&fixture, "resp_span_1", "S1");
        push_summary(&fixture, "resp_span_2", "S2");

        let plan = fixture
            .driver()
            .run(CompactionTrigger::ManualComplete, None)
            .await
            .unwrap();
        assert!(plan.replaced_head);
        let events = fixture.events();
        let summaries = summaries(&events);
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].block_range, range(0, 1));
        assert_eq!(summaries[0].anchor_seq, first_user_seq);
        assert!(summaries[0].shadowed_seqs.contains(&first_user_seq));
        assert_eq!(summaries[0].text, "S1");
        assert_eq!(summaries[1].block_range, range(2, 2));
        assert_eq!(summaries[1].text, "S2");
        for row in &summaries {
            assert!(!row.shadowed_seqs.contains(&protected));
        }

        let after = fixture.projection(None);
        assert_eq!(
            after
                .live_blocks
                .iter()
                .map(|block| block.block_id)
                .collect::<Vec<_>>(),
            vec![BlockId::new(3)]
        );
        assert_eq!(after.live_summaries.len(), 2);
        let order: Vec<&str> = after
            .items
            .iter()
            .map(|item| match item {
                HistoryItem::CompactedSummary { .. } => "summary",
                HistoryItem::User { .. } => "user",
                _ => "other",
            })
            .collect();
        assert_eq!(order, vec!["summary", "user", "summary", "other", "other"]);
        let captured = fixture.server.captured_requests();
        assert_eq!(captured.len(), 2);
        let first_body = serde_json::to_string(&captured[0].json().unwrap()).unwrap();
        assert!(first_body.contains("first prompt"));
        assert!(!first_body.contains("second prompt"));
        let second_body = serde_json::to_string(&captured[1].json().unwrap()).unwrap();
        assert!(!second_body.contains("second prompt"));
    }

    #[tokio::test]
    async fn complete_compaction_subsumes_live_summary_without_splitting_it() {
        let fixture = TestFixture::new(None, CompactionPolicy::default()).await;
        let turn = start_turn(&fixture, "work");
        for _ in 0..4 {
            tool_block(&fixture, turn);
        }
        let events = fixture.events();
        let b0 = block_seqs(&events, BlockId::new(0));
        let b1 = block_seqs(&events, BlockId::new(1));
        let mut shadowed = b0.clone();
        shadowed.extend(b1.iter().copied());
        shadowed.sort();
        let setup_id = CompactionId::from_u128(9_001);
        fixture.append(&[
            SessionEvent::CompactionStart {
                compaction_id: setup_id,
                trigger: CompactionTrigger::ModelBlocks,
            },
            SessionEvent::CompactionSummary {
                compaction_id: setup_id,
                block_range: range(0, 1),
                anchor_seq: b0[0],
                shadowed_seqs: shadowed,
                text: "OLD_SUMMARY".to_owned(),
                chars: 11,
                chars_freed: None,
                model: None,
            },
            SessionEvent::CompactionEnd {
                compaction_id: setup_id,
                status: CompactionStatus::Ok,
            },
        ]);
        let before = fixture.projection(Some(turn));
        assert_eq!(before.live_summaries.len(), 1);
        assert_eq!(
            before
                .live_blocks
                .iter()
                .map(|block| block.block_id)
                .collect::<Vec<_>>(),
            vec![BlockId::new(2), BlockId::new(3)]
        );
        assert_eq!(
            before
                .compactable_units
                .iter()
                .map(unit_chars)
                .collect::<Vec<_>>(),
            vec![11, 99, 99]
        );
        let old_summary_event_seq = fixture
            .events()
            .iter()
            .find_map(|env| match &env.event {
                SessionEvent::CompactionSummary { compaction_id, .. }
                    if *compaction_id == setup_id =>
                {
                    Some(env.seq)
                }
                _ => None,
            })
            .unwrap();
        push_summary(&fixture, "resp_merge", "NEW_SUMMARY");

        let plan = fixture
            .driver()
            .run(CompactionTrigger::Threshold, Some(turn))
            .await
            .unwrap();
        assert!(plan.replaced_head);
        let events = fixture.events();
        let summaries = summaries(&events);
        assert_eq!(summaries.len(), 2);
        let merged = &summaries[1];
        assert_eq!(merged.block_range, range(0, 2));
        assert_eq!(merged.anchor_seq, b0[0]);
        assert!(merged.shadowed_seqs.contains(&old_summary_event_seq));
        for seq in &b1 {
            assert!(merged.shadowed_seqs.contains(seq));
        }
        for seq in block_seqs(&events, BlockId::new(2)) {
            assert!(merged.shadowed_seqs.contains(&seq));
        }
        assert_eq!(merged.text, "NEW_SUMMARY");
        assert_eq!(merged.chars, 11);
        assert_eq!(merged.chars_freed, Some(99));

        let after = fixture.projection(Some(turn));
        assert_eq!(
            after
                .live_blocks
                .iter()
                .map(|block| block.block_id)
                .collect::<Vec<_>>(),
            vec![BlockId::new(3)]
        );
        assert_eq!(after.live_summaries.len(), 1);
        assert_eq!(after.live_summaries[0].block_range, range(0, 2));
    }

    #[tokio::test]
    async fn non_shrinking_summary_appends_failed_end_and_changes_nothing() {
        let fixture = TestFixture::new(None, CompactionPolicy::default()).await;
        let turn = start_turn(&fixture, "work");
        tool_block(&fixture, turn);
        tool_block(&fixture, turn);
        let before = fixture.events().len();
        push_summary(&fixture, "resp_big", &"x".repeat(150));

        let result = fixture
            .driver()
            .run(CompactionTrigger::ManualComplete, Some(turn))
            .await;
        assert!(matches!(
            result,
            Err(AgentError::Tool(ToolError::Compaction(
                CompactionError::SummaryNotSmaller { .. }
            )))
        ));
        let events = fixture.events();
        assert!(events.len() > before);
        assert!(matches!(
            last_end_status(&events),
            Some(CompactionStatus::Failed { .. })
        ));
        assert!(summaries(&events).is_empty());
        let after = fixture.projection(Some(turn));
        assert_eq!(after.live_blocks.len(), 2);
        assert!(after.live_summaries.is_empty());
    }

    #[tokio::test]
    async fn oversized_and_empty_summaries_append_failed_end() {
        let policy = CompactionPolicy {
            max_summary_chars: NonZeroU64::new(50).unwrap(),
            ..CompactionPolicy::default()
        };
        let fixture = TestFixture::new(None, policy).await;
        let turn = start_turn(&fixture, "work");
        tool_block(&fixture, turn);
        tool_block(&fixture, turn);
        push_summary(&fixture, "resp_oversized", &"x".repeat(60));
        let result = fixture
            .driver()
            .run(CompactionTrigger::ManualComplete, Some(turn))
            .await;
        assert!(matches!(
            result,
            Err(AgentError::Tool(ToolError::Compaction(
                CompactionError::SummaryTooLarge { .. }
            )))
        ));
        let events = fixture.events();
        assert!(matches!(
            last_end_status(&events),
            Some(CompactionStatus::Failed { .. })
        ));
        assert!(summaries(&events).is_empty());

        let empty_fixture = TestFixture::new(None, CompactionPolicy::default()).await;
        let empty_turn = start_turn(&empty_fixture, "work");
        tool_block(&empty_fixture, empty_turn);
        tool_block(&empty_fixture, empty_turn);
        push_summary(&empty_fixture, "resp_empty", "");
        let empty_result = empty_fixture
            .driver()
            .run(CompactionTrigger::ManualComplete, Some(empty_turn))
            .await;
        assert!(matches!(
            empty_result,
            Err(AgentError::Tool(ToolError::Compaction(
                CompactionError::InvalidRange { .. }
            )))
        ));
        let empty_events = empty_fixture.events();
        assert!(matches!(
            last_end_status(&empty_events),
            Some(CompactionStatus::Failed { .. })
        ));
        assert!(summaries(&empty_events).is_empty());
    }

    #[tokio::test]
    async fn no_eligible_content_is_a_noop_with_no_events() {
        let fixture = TestFixture::new(None, CompactionPolicy::default()).await;
        let turn = start_turn(&fixture, "work");
        tool_block(&fixture, turn);
        let before = fixture.events().len();
        let result = fixture
            .driver()
            .run(CompactionTrigger::ManualComplete, Some(turn))
            .await;
        assert!(matches!(
            result,
            Err(AgentError::Tool(ToolError::Compaction(
                CompactionError::Noop { .. }
            )))
        ));
        assert_eq!(fixture.events().len(), before);
        assert!(fixture.server.captured_requests().is_empty());

        let empty_fixture = TestFixture::new(None, CompactionPolicy::default()).await;
        let empty_turn = start_turn(&empty_fixture, "work");
        let empty_before = empty_fixture.events().len();
        let empty_result = empty_fixture
            .driver()
            .run(CompactionTrigger::ManualComplete, Some(empty_turn))
            .await;
        assert!(matches!(
            empty_result,
            Err(AgentError::Tool(ToolError::Compaction(
                CompactionError::Noop { .. }
            )))
        ));
        assert_eq!(empty_fixture.events().len(), empty_before);
    }

    #[tokio::test]
    async fn stop_before_summarization_appends_cancelled_end_without_partial_spans() {
        let fixture = TestFixture::new(None, CompactionPolicy::default()).await;
        let turn = start_turn(&fixture, "work");
        tool_block(&fixture, turn);
        tool_block(&fixture, turn);
        fixture.cancel.cancel();
        let result = fixture
            .driver()
            .run(CompactionTrigger::ManualComplete, Some(turn))
            .await;
        assert!(matches!(
            result,
            Err(AgentError::Tool(ToolError::Cancelled))
        ));
        let events = fixture.events();
        assert!(matches!(
            last_end_status(&events),
            Some(CompactionStatus::Cancelled)
        ));
        assert!(summaries(&events).is_empty());
        let after = fixture.projection(Some(turn));
        assert_eq!(after.live_blocks.len(), 2);
        assert!(after.live_summaries.is_empty());
    }

    #[tokio::test]
    async fn stop_during_summarizer_stream_appends_cancelled_end() {
        let fixture = TestFixture::new(None, CompactionPolicy::default()).await;
        let turn = start_turn(&fixture, "work");
        tool_block(&fixture, turn);
        tool_block(&fixture, turn);
        let mut response = MockResponse::sse(&responses_sse("resp_slow", "S1"));
        response.chunk_delay = Duration::from_millis(200);
        fixture.server.push("/v1/responses", response);
        let driver = fixture.driver();
        let run = driver.run(CompactionTrigger::ManualComplete, Some(turn));
        let cancel_task = async {
            loop {
                if !fixture.server.captured_requests().is_empty() {
                    fixture.cancel.cancel();
                    break;
                }
                tokio::task::yield_now().await;
            }
        };
        let (result, ()) = tokio::join!(run, cancel_task);
        assert!(matches!(
            result,
            Err(AgentError::Tool(ToolError::Cancelled))
        ));
        let events = fixture.events();
        assert!(matches!(
            last_end_status(&events),
            Some(CompactionStatus::Cancelled)
        ));
        assert!(summaries(&events).is_empty());
        let after = fixture.projection(Some(turn));
        assert_eq!(after.live_blocks.len(), 2);
        assert!(after.live_summaries.is_empty());
    }

    #[tokio::test]
    async fn complete_compaction_invalidates_usage_and_requests_chain_reset() {
        let fixture = TestFixture::new(None, CompactionPolicy::default()).await;
        let turn = start_turn(&fixture, "work");
        for _ in 0..3 {
            tool_block(&fixture, turn);
        }
        let req = request_id();
        fixture.append(&[
            SessionEvent::RequestHeader {
                request_id: req,
                turn_id: turn,
                step_id: step_id(),
                origin: fixture.origin.clone(),
                protocol: RequestProtocol::Responses {
                    state: ResponsesRequestState::Stateful {
                        previous_response_id: None,
                    },
                },
                reasoning: None,
                prompt_cache_key: None,
            },
            SessionEvent::ResponseChain {
                chain_id: ChainId::from_u128(77),
                response_id: ResponseId::try_new("resp_chain".to_owned()).unwrap(),
                provider: fixture.origin.provider.clone(),
                model: fixture.origin.model.clone(),
                api: ApiProtocol::Responses,
                request_id: req,
            },
            SessionEvent::Usage {
                request_id: req,
                attempt: NonZeroU32::MIN,
                input_tokens: 500_000,
                output_tokens: 10,
                reasoning_tokens: None,
                cached_input_tokens: None,
            },
        ]);
        let before = fixture.projection(Some(turn));
        assert_eq!(before.last_input_tokens, Some(500_000));
        assert!(before.chain_tip.is_some());
        assert_eq!(before.chain_reset_needed, None);
        push_summary(&fixture, "resp_reset", "S1");

        let plan = fixture
            .driver()
            .run(CompactionTrigger::Threshold, Some(turn))
            .await
            .unwrap();
        assert!(plan.chain_reset);
        let after = fixture.projection(Some(turn));
        assert_eq!(after.last_input_tokens, None);
        assert_eq!(after.chain_reset_needed, Some(ChainResetReason::Compaction));
    }

    #[tokio::test]
    async fn complete_compaction_folds_old_images_and_refreshes_agents_md() {
        let fixture = TestFixture::new(Some("AGENTS v1"), CompactionPolicy::default()).await;
        let initial = {
            let mut prompt = fixture.prompt.lock().unwrap();
            prompt.initial_events()
        };
        fixture.append(&initial);
        let first = start_turn_with_image(&fixture, "old turn", "old.png");
        tool_block(&fixture, first);
        tool_block(&fixture, first);
        end_turn(&fixture, first);
        let second = start_turn_with_image(&fixture, "new turn", "new.png");
        tool_block(&fixture, second);
        end_turn(&fixture, second);
        let snapshot_before = fixture
            .events()
            .iter()
            .filter(|env| matches!(env.event, SessionEvent::InstructionsSnapshot { .. }))
            .count();
        std::fs::write(fixture.workspace.join("AGENTS.md"), "AGENTS v2").unwrap();
        push_summary(&fixture, "resp_images", "S1");

        let plan = fixture
            .driver()
            .run(CompactionTrigger::ManualComplete, None)
            .await
            .unwrap();
        assert!(plan.replaced_head);
        let events = fixture.events();
        let end_index = events
            .iter()
            .position(|env| matches!(env.event, SessionEvent::CompactionEnd { .. }))
            .unwrap();
        let snapshots: Vec<&EventEnvelope> = events
            .iter()
            .filter(|env| matches!(env.event, SessionEvent::InstructionsSnapshot { .. }))
            .collect();
        assert_eq!(snapshots.len(), snapshot_before + 1);
        let refreshed = snapshots.last().unwrap();
        assert!(refreshed.seq.0 > events[end_index].seq.0);
        let SessionEvent::InstructionsSnapshot { text, .. } = &refreshed.event else {
            panic!("expected instructions/snapshot");
        };
        assert!(text.contains("AGENTS v2"));

        let after = fixture.projection(None);
        assert_eq!(after.live_blocks.len(), 1);
        assert_eq!(after.live_summaries.len(), 1);
        assert_eq!(after.images.count, 1);
        let instructions = after.instructions_snapshot.unwrap();
        assert!(instructions.text.contains("AGENTS v2"));

        let captured = fixture.server.captured_requests();
        assert_eq!(captured.len(), 1);
        let body = serde_json::to_string(&captured[0].json().unwrap()).unwrap();
        assert!(body.contains("[image: old.png"));
        assert!(!body.contains("[image: new.png"));
        assert!(!body.contains("image_url"));
        assert!(!body.contains("input_image"));
        assert!(!body.contains("data:image"));
    }

    #[tokio::test]
    async fn noop_complete_compaction_does_not_refresh_agents_md() {
        let fixture = TestFixture::new(Some("AGENTS v1"), CompactionPolicy::default()).await;
        let initial = {
            let mut prompt = fixture.prompt.lock().unwrap();
            prompt.initial_events()
        };
        fixture.append(&initial);
        let turn = start_turn(&fixture, "work");
        tool_block(&fixture, turn);
        std::fs::write(fixture.workspace.join("AGENTS.md"), "AGENTS v2").unwrap();
        let before = fixture.events().len();
        let result = fixture
            .driver()
            .run(CompactionTrigger::ManualComplete, Some(turn))
            .await;
        assert!(matches!(
            result,
            Err(AgentError::Tool(ToolError::Compaction(
                CompactionError::Noop { .. }
            )))
        ));
        assert_eq!(fixture.events().len(), before);
    }

    #[tokio::test]
    async fn complete_compaction_appends_warnings_after_snapshot() {
        let fixture = TestFixture::new(Some("AGENTS v1"), CompactionPolicy::default()).await;
        let initial = {
            let mut prompt = fixture.prompt.lock().unwrap();
            prompt.initial_events()
        };
        fixture.append(&initial);
        let turn = start_turn(&fixture, "work");
        tool_block(&fixture, turn);
        tool_block(&fixture, turn);
        end_turn(&fixture, turn);
        let project_path = fixture.workspace.join("AGENTS.md");
        let truncated = format!("AGENTS v2\n{}", "line\n".repeat(20_000));
        std::fs::write(&project_path, &truncated).unwrap();
        push_summary(&fixture, "resp_warn", "S1");

        let plan = fixture
            .driver()
            .run(CompactionTrigger::ManualComplete, None)
            .await
            .unwrap();
        assert!(plan.replaced_head);
        let events = fixture.events();
        let end_seq = events
            .iter()
            .find_map(|env| match &env.event {
                SessionEvent::CompactionEnd {
                    status: CompactionStatus::Ok,
                    ..
                } => Some(env.seq),
                _ => None,
            })
            .unwrap();
        let snapshot_index = events
            .iter()
            .position(|env| {
                matches!(
                    &env.event,
                    SessionEvent::InstructionsSnapshot { text, .. }
                        if text.contains("AGENTS v2")
                )
            })
            .unwrap();
        let diagnostic_index = events
            .iter()
            .position(|env| {
                matches!(
                    &env.event,
                    SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                        DiagnosticWarning::AgentsMdTruncated { file, .. }
                    )) if *file == project_path
                )
            })
            .unwrap();
        assert!(end_seq.0 < events[snapshot_index].seq.0);
        assert!(events[snapshot_index].seq.0 < events[diagnostic_index].seq.0);
        assert_eq!(diagnostic_index, events.len() - 1);
    }

    #[tokio::test]
    async fn failed_complete_compaction_does_not_refresh_or_emit_warnings() {
        let fixture = TestFixture::new(Some("AGENTS v1"), CompactionPolicy::default()).await;
        let initial = {
            let mut prompt = fixture.prompt.lock().unwrap();
            prompt.initial_events()
        };
        fixture.append(&initial);
        let turn = start_turn(&fixture, "work");
        tool_block(&fixture, turn);
        tool_block(&fixture, turn);
        end_turn(&fixture, turn);
        std::fs::write(
            fixture.workspace.join("AGENTS.md"),
            format!("AGENTS v2\n{}", "line\n".repeat(20_000)),
        )
        .unwrap();
        push_summary(&fixture, "resp_fail", &"x".repeat(200));

        let result = fixture
            .driver()
            .run(CompactionTrigger::ManualComplete, None)
            .await;
        assert!(matches!(
            result,
            Err(AgentError::Tool(ToolError::Compaction(_)))
        ));
        let events = fixture.events();
        assert!(matches!(
            last_end_status(&events),
            Some(CompactionStatus::Failed { .. })
        ));
        assert!(!events.iter().any(|env| matches!(
            &env.event,
            SessionEvent::InstructionsSnapshot { text, .. } if text.contains("AGENTS v2")
        )));
        assert!(
            !events
                .iter()
                .any(|env| matches!(env.event, SessionEvent::Diagnostic(_)))
        );
        assert!(
            fixture
                .prompt
                .lock()
                .unwrap()
                .take_pending_warnings()
                .is_empty()
        );
    }
}
