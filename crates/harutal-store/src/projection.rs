//! Deterministic model-history and user-interface projections of the append-only session log.
//!
//! This module is the single semantic owner for:
//! - committed-compaction filtering and chronological summary supersession;
//! - 64 KiB (1/3 head + 2/3 tail, UTF-8 line-bounded) outer tool-result truncation and the
//!   immutable bare `[block bN]` footer (last outer result of a block only);
//! - block-scoped opaque `ProviderItem` filtering by origin identity;
//! - live block/summary partitions, exact projected character counts, exact provider usage,
//!   lazy measured token deltas, and stateful chain validity.
//!
//! Projections are pure: they never write the session log. `derive_model_history` is deterministic
//! for the same log and committed (`status: "ok"`) compaction transaction set.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::Duration;

use harutal_core::compaction::{
    CompactableAggregate, CompactableUnit, ImageAggregate, LiveBlockInfo, LiveSummaryInfo,
    SummaryAggregate,
};
use harutal_core::content::{AssistantPart, OriginIdentity, ProviderItem, UserContentPart};
use harutal_core::error::{DiagnosticWarning, SessionDiagnostic, ToolError};
use harutal_core::events::{
    ApprovalActor, ChainResetReason, CompactionStatus, CompactionTrigger, EventEnvelope,
    OutputStream, ProgramOutcome, PruneAction, ReminderTier, ResetReason, SessionEvent,
    ToolCallPayload, ToolOutcome, ToolResultPayload,
};
use harutal_core::ids::{
    ApiProtocol, ApprovalId, BlockId, BlockRange, CallId, ChainId, CompactionId, ModelId,
    ProviderId, RequestId, ResponseId, Seq, Sha256Digest, StepId, ToolName, TurnId,
};
use harutal_core::llm::{
    FinishReason, HistoryItem, ProviderErrorSummary, RequestProtocol, ResponsesRequestState,
};
use harutal_core::policy::{ApprovalDecision, SessionGrantKey};
use harutal_core::tools::{HostToolCall, OuterRunCodeCall};

use crate::fs::{SessionDir, StoreError};
use crate::jsonl::JsonlLog;

/// Maximum model-visible byte size of one outer `run_code` tool result (64 KiB).
pub const MODEL_VISIBLE_TOOL_RESULT_CAP_BYTES: usize = 64 * 1024;

/// Byte budget reserved for the truncation marker; the head and tail fit inside the remaining cap.
const TRUNCATION_MARKER_RESERVE_BYTES: usize = 96;

/// Maximum number of Unicode characters kept in a sidebar last-message preview.
const SIDEBAR_PREVIEW_CHARS: usize = 120;

/// Bytes read from the end of the log by the sidebar summary tail scan.
const SIDEBAR_TAIL_SCAN_BYTES: u64 = 256 * 1024;

/// Truncates an outer `run_code` result to the model-visible 64 KiB cap.
///
/// Content that already fits is returned unchanged. Larger content is reduced to a 1/3 head and
/// 2/3 tail on UTF-8 line boundaries (falling back to UTF-8 character boundaries for a giant
/// single line), with an exact omitted-lines/bytes marker between the two parts. The marker is
/// included inside the 64 KiB cap.
#[must_use]
pub fn truncate_tool_result(text: &str) -> String {
    if text.len() <= MODEL_VISIBLE_TOOL_RESULT_CAP_BYTES {
        return text.to_owned();
    }
    let content_budget = MODEL_VISIBLE_TOOL_RESULT_CAP_BYTES - TRUNCATION_MARKER_RESERVE_BYTES;
    let head_budget = content_budget / 3;
    let mut tail_budget = content_budget - head_budget;
    loop {
        let head_end = line_bounded_prefix_end(text, head_budget);
        let tail_start = line_bounded_suffix_start(text, tail_budget);
        let tail_start = tail_start.max(head_end);
        let omitted = &text[head_end..tail_start];
        let omitted_bytes = omitted.len();
        let omitted_lines = count_omitted_lines(omitted);
        let head = &text[..head_end];
        let needs_newline = !head.is_empty() && !head.ends_with('\n');
        let marker = format!("[truncated: {omitted_lines} lines / {omitted_bytes} bytes omitted]");
        let overhead = marker.len() + 1 + usize::from(needs_newline);
        let total = head_end + overhead + (text.len() - tail_start);
        if total <= MODEL_VISIBLE_TOOL_RESULT_CAP_BYTES || tail_budget == 0 {
            let mut out = String::with_capacity(total);
            out.push_str(head);
            if needs_newline {
                out.push('\n');
            }
            out.push_str(&marker);
            out.push('\n');
            out.push_str(&text[tail_start..]);
            return out;
        }
        let excess = total - MODEL_VISIBLE_TOOL_RESULT_CAP_BYTES;
        tail_budget = tail_budget.saturating_sub(excess.max(1));
    }
}

/// Returns the immutable bare block-id footer for a completed block, such as `[block 14]`.
#[must_use]
pub fn block_footer(block_id: BlockId) -> String {
    format!("[{block_id}]")
}

/// Appends the bare block footer to already-truncated result content on its own line.
#[must_use]
pub fn append_block_footer(content: &str, block_id: BlockId) -> String {
    let footer = block_footer(block_id);
    if content.is_empty() {
        footer
    } else if content.ends_with('\n') {
        format!("{content}{footer}")
    } else {
        format!("{content}\n{footer}")
    }
}

/// Returns the immutable bare summary tag for an inclusive block range, such as
/// `[summary block 0–39]`, or `[summary block 14]` for a single-block summary.
#[must_use]
pub fn summary_tag(range: BlockRange) -> String {
    if range.from == range.to {
        format!("[summary {}]", range.from)
    } else {
        format!(
            "[summary block {}–{}]",
            range.from.as_u64(),
            range.to.as_u64()
        )
    }
}

/// Renders the deterministic model-visible text for an error tool result.
///
/// Host-settled `CANCELLED` and crash-recovery `INTERRUPTED` results carry explanatory recovery
/// text; every other error renders its stable wire code and sanitized message.
#[must_use]
pub fn tool_error_content(error: &ToolError) -> String {
    let record = error.to_wire_record();
    match error {
        ToolError::Interrupted => format!(
            "error [{}]: the host process died while this call was running; effects may be partial. Inspect the workspace before retrying.",
            record.code
        ),
        ToolError::Cancelled => format!(
            "error [{}]: the call was cancelled by the user before it completed; effects may be partial. Inspect the workspace before retrying.",
            record.code
        ),
        _ => format!("error [{}]: {}", record.code, record.message),
    }
}

/// Renders the deterministic host runtime notice for a `runtime/reset` reason (without the
/// `<harutal-runtime>` wire tag).
#[must_use]
pub fn runtime_notice_text(reason: ResetReason) -> String {
    format!(
        "Python program state was lost (reason: {}): variables, functions, and imports from earlier programs are gone; files and the session log remain. Re-read files or recreate state before continuing.",
        reset_reason_label(reason)
    )
}

fn reset_reason_label(reason: ResetReason) -> &'static str {
    match reason {
        ResetReason::Stop => "stop",
        ResetReason::Timeout => "timeout",
        ResetReason::OutputLimit => "output_limit",
        ResetReason::ToolCallLimit => "tool_call_limit",
        ResetReason::WorkerExit => "worker_exit",
        ResetReason::IdleEviction => "idle_eviction",
        ResetReason::ToolSetChange => "tool_set_change",
        ResetReason::AppRestart => "app_restart",
    }
}

/// Exact Unicode character count of one projected history item.
///
/// Images contribute zero characters (they are counted by count and bytes); opaque provider items
/// are not counted; a summary item counts its body plus its bare host tag.
#[must_use]
pub fn projected_chars_of_item(item: &HistoryItem) -> u64 {
    match item {
        HistoryItem::ProjectInstructions { text } | HistoryItem::RuntimeNotice { text } => {
            char_count(text)
        }
        HistoryItem::User { content } => user_content_chars(content),
        HistoryItem::Assistant {
            content,
            tool_calls,
            ..
        } => {
            let mut total = 0u64;
            for part in content {
                total = total.saturating_add(char_count(assistant_part_text(part)));
            }
            for call in tool_calls {
                total = total.saturating_add(char_count(&call.args.code));
            }
            total
        }
        HistoryItem::ToolResult {
            content,
            suffix_notices,
            ..
        } => {
            let mut total = char_count(content);
            for notice in suffix_notices {
                total = total.saturating_add(char_count(notice));
            }
            total
        }
        HistoryItem::CompactedSummary { text, tag, .. } => {
            char_count(text).saturating_add(char_count(tag))
        }
    }
}

fn char_count(text: &str) -> u64 {
    u64::try_from(text.chars().count()).unwrap_or(u64::MAX)
}

fn user_content_chars(content: &[UserContentPart]) -> u64 {
    let mut total = 0u64;
    for part in content {
        if let UserContentPart::Text { text } = part {
            total = total.saturating_add(char_count(text));
        }
    }
    total
}

fn assistant_part_text(part: &AssistantPart) -> &str {
    match part {
        AssistantPart::Text { text } | AssistantPart::Reasoning { text } => text,
    }
}

fn assistant_content_chars(content: &[AssistantPart]) -> u64 {
    let mut total = 0u64;
    for part in content {
        total = total.saturating_add(char_count(assistant_part_text(part)));
    }
    total
}

/// Computes the exact projected character count of one completed block from its events.
///
/// The count covers the block's model-visible content: assistant text and reasoning parts, outer
/// `run_code` call code, and outer `run_code` results after 64 KiB truncation with the bare block
/// footer on the final outer result. Crash-recovery and cancelled error results count their
/// deterministic error text. No runtime notices, images, or opaque provider items are counted.
#[must_use]
pub fn compute_block_chars(
    events: &[EventEnvelope],
    first_seq: Seq,
    last_seq: Seq,
    block_id: BlockId,
) -> u64 {
    let mut outer_calls: HashSet<CallId> = HashSet::new();
    for env in events {
        if !in_seq_range(env.seq, first_seq, last_seq) {
            continue;
        }
        if let SessionEvent::ToolCall {
            call_id,
            payload: ToolCallPayload::RunCode(_),
            ..
        } = &env.event
        {
            outer_calls.insert(call_id.clone());
        }
    }
    let mut last_outer_result: Option<Seq> = None;
    for env in events {
        if !in_seq_range(env.seq, first_seq, last_seq) {
            continue;
        }
        if let SessionEvent::ToolResult { call_id, .. } = &env.event
            && outer_calls.contains(call_id)
        {
            last_outer_result = Some(env.seq);
        }
    }
    let mut total = 0u64;
    for env in events {
        if !in_seq_range(env.seq, first_seq, last_seq) {
            continue;
        }
        match &env.event {
            SessionEvent::AssistantMessage { content, .. } => {
                total = total.saturating_add(assistant_content_chars(content));
            }
            SessionEvent::ToolCall {
                payload: ToolCallPayload::RunCode(args),
                ..
            } => {
                total = total.saturating_add(char_count(&args.code));
            }
            SessionEvent::ToolResult {
                call_id, outcome, ..
            } if outer_calls.contains(call_id) => {
                let raw = raw_tool_result_text(outcome);
                let mut content = truncate_tool_result(&raw);
                if last_outer_result == Some(env.seq) {
                    content = append_block_footer(&content, block_id);
                }
                total = total.saturating_add(char_count(&content));
            }
            _ => {}
        }
    }
    total
}

fn raw_tool_result_text(outcome: &ToolOutcome) -> String {
    match outcome {
        ToolOutcome::Ok(ToolResultPayload::RunCode { text }) => text.clone(),
        ToolOutcome::Ok(ToolResultPayload::HostTool(_)) => {
            "[unexpected nested host-tool result on an outer call]".to_owned()
        }
        ToolOutcome::Err(error) => tool_error_content(error),
    }
}

fn in_seq_range(seq: Seq, first: Seq, last: Seq) -> bool {
    first.0 <= seq.0 && seq.0 <= last.0
}

fn line_bounded_prefix_end(text: &str, budget: usize) -> usize {
    let index = text.floor_char_boundary(budget);
    if let Some(position) = text[..index].rfind('\n') {
        return position + 1;
    }
    index
}

fn line_bounded_suffix_start(text: &str, budget: usize) -> usize {
    let raw_start = text.len().saturating_sub(budget);
    let start = text.ceil_char_boundary(raw_start);
    if start == 0 {
        return 0;
    }
    if text.as_bytes()[start - 1] == b'\n' {
        return start;
    }
    if let Some(offset) = text[start..].find('\n') {
        return start + offset + 1;
    }
    start
}

fn count_omitted_lines(omitted: &str) -> usize {
    let newlines = omitted.bytes().filter(|byte| *byte == b'\n').count();
    if omitted.is_empty() || omitted.ends_with('\n') {
        newlines
    } else {
        newlines + 1
    }
}

/// The newest `AGENTS.md` instructions snapshot, as projected at the head of history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstructionsData {
    /// The SHA-256 digest of the rendered instructions text.
    pub sha256: Sha256Digest,
    /// The files that contributed to the snapshot, in load order.
    pub files: Vec<PathBuf>,
    /// The rendered instructions text.
    pub text: String,
}

/// The latest stateful Responses chain link recorded in the log.
///
/// When [`ProjectedHistory::chain_reset_needed`] is `Some`, this is the link that must be reset
/// (its `response_id` is the `previous_response_id` to record), not a usable continuation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainTip {
    /// The host-generated chain identifier.
    pub chain_id: ChainId,
    /// The provider-issued response identifier that is the chain tip.
    pub response_id: ResponseId,
    /// The provider bound to the chain.
    pub provider: ProviderId,
    /// The model bound to the chain.
    pub model: ModelId,
    /// The API protocol bound to the chain.
    pub api: ApiProtocol,
    /// The host-generated request identifier that produced the response.
    pub request_id: RequestId,
}

/// The committed compaction transaction set derived from a log.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommittedTxSet {
    ok_compactions: HashSet<CompactionId>,
}

impl CommittedTxSet {
    /// Collects every compaction id closed by `compaction/end { status: "ok" }`.
    #[must_use]
    pub fn from_events(events: &[EventEnvelope]) -> Self {
        let mut ok_compactions = HashSet::new();
        for env in events {
            if let SessionEvent::CompactionEnd {
                compaction_id,
                status: CompactionStatus::Ok,
            } = &env.event
            {
                ok_compactions.insert(*compaction_id);
            }
        }
        Self { ok_compactions }
    }

    /// Returns whether the compaction transaction committed.
    #[must_use]
    pub fn is_committed(&self, compaction_id: &CompactionId) -> bool {
        self.ok_compactions.contains(compaction_id)
    }
}

/// One live (committed and not superseded) compaction summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveSummary {
    /// Event sequence of the `compaction/summary` event itself.
    pub event_seq: Seq,
    /// Event sequence at which the summary is projected.
    pub anchor_seq: Seq,
    /// Original block range folded into the summary.
    pub block_range: BlockRange,
    /// The summary body text.
    pub text: String,
    /// Exact Unicode character count of `text`.
    pub chars: u64,
    /// Transitive closure of event sequence numbers shadowed by this summary.
    pub shadowed_seqs: BTreeSet<Seq>,
}

/// The active shadow/replacement map of committed compaction transactions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActiveCompactionMap {
    /// Active summaries keyed by anchor sequence number.
    pub active_summaries: BTreeMap<Seq, ActiveSummary>,
    /// All event sequence numbers shadowed by any active summary.
    pub shadowed_seqs: BTreeSet<Seq>,
    /// Newest active prune replacement keyed by targeted event sequence number.
    pub pruned_payloads: BTreeMap<Seq, PruneAction>,
}

impl ActiveCompactionMap {
    /// Applies committed summaries and prunes in chronological `event.seq` order.
    #[must_use]
    pub fn apply_chronological(events: &[EventEnvelope], ok: &CommittedTxSet) -> Self {
        let mut map = Self::default();
        let mut ordered: Vec<&EventEnvelope> = events.iter().collect();
        ordered.sort_by_key(|env| env.seq);
        for env in ordered {
            match &env.event {
                SessionEvent::CompactionPrune {
                    compaction_id,
                    target_seq,
                    action,
                } if ok.is_committed(compaction_id) => {
                    map.pruned_payloads.insert(*target_seq, action.clone());
                }
                SessionEvent::CompactionSummary {
                    compaction_id,
                    block_range,
                    anchor_seq,
                    shadowed_seqs,
                    text,
                    ..
                } if ok.is_committed(compaction_id) => {
                    let mut shadowed: BTreeSet<Seq> = shadowed_seqs.iter().copied().collect();
                    loop {
                        let superseded: Vec<Seq> = map
                            .active_summaries
                            .iter()
                            .filter(|(anchor, existing)| {
                                **anchor == *anchor_seq
                                    || shadowed.contains(&existing.event_seq)
                                    || shadowed.contains(&existing.anchor_seq)
                            })
                            .map(|(anchor, _)| *anchor)
                            .collect();
                        if superseded.is_empty() {
                            break;
                        }
                        for anchor in superseded {
                            if let Some(old) = map.active_summaries.remove(&anchor) {
                                shadowed.insert(old.event_seq);
                                shadowed.insert(old.anchor_seq);
                                shadowed.extend(old.shadowed_seqs.iter().copied());
                            }
                        }
                    }
                    map.shadowed_seqs.extend(shadowed.iter().copied());
                    map.active_summaries.insert(
                        *anchor_seq,
                        ActiveSummary {
                            event_seq: env.seq,
                            anchor_seq: *anchor_seq,
                            block_range: *block_range,
                            text: text.clone(),
                            chars: char_count(text),
                            shadowed_seqs: shadowed,
                        },
                    );
                }
                _ => {}
            }
        }
        map
    }
}

/// The full deterministic model-history projection of a session log.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectedHistory {
    /// The newest rendered system prompt, sent separately from history.
    pub system_prompt: Option<String>,
    /// The newest `AGENTS.md` instructions snapshot, if any.
    pub instructions_snapshot: Option<InstructionsData>,
    /// The projected model-visible history items.
    pub items: Vec<HistoryItem>,
    /// Ordered compactable units: live blocks and live summaries in projected order.
    pub compactable_units: Vec<CompactableUnit>,
    /// Live blocks in block-id order.
    pub live_blocks: Vec<LiveBlockInfo>,
    /// Live summaries in projected order.
    pub live_summaries: Vec<LiveSummaryInfo>,
    /// The protected current user message sequence number, if any.
    pub protected_user_seq: Option<Seq>,
    /// The latest recorded stateful Responses chain link, if any.
    pub chain_tip: Option<ChainTip>,
    /// Why the recorded chain tip must be reset before the next request (`None` when no tip
    /// exists, when a reset was already logged, or when the tip is usable as-is).
    pub chain_reset_needed: Option<ChainResetReason>,
    /// Exact projected Unicode character count of all projected history items.
    pub current_projected_chars: u64,
    /// Exact provider-reported input tokens, cleared by a committed compaction until fresh usage.
    pub last_input_tokens: Option<u64>,
    /// Exact provider-reported cached input tokens of that same usage, cleared the same way.
    pub last_cached_input_tokens: Option<u64>,
    /// Projected user-message images that were not shadowed or replaced by placeholders.
    pub images: ImageAggregate,
    /// The active tail reminder tier, cleared by a committed compaction.
    pub active_reminder_tier: Option<ReminderTier>,
    /// The currently open turn, if the log has a `turn/start` without `turn/end`.
    pub open_turn: Option<TurnId>,
    /// Opaque provider items omitted from the projected history, with stable reasons.
    ///
    /// Full and delta projections expose the same records so a consumer can log each sequence
    /// number once.
    pub provider_item_drops: Vec<ProviderItemDrop>,
}

/// One record of opaque provider items omitted from a projected model history.
///
/// A record is emitted for each `assistant/message` sequence number whose opaque items were
/// omitted, in event sequence order. `reason` is one of the stable values `"shadowed"`,
/// `"altered"`, `"crash_recovered"`, `"block_missing"`, or `"origin_mismatch"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderItemDrop {
    /// Event sequence number of the `assistant/message` whose opaque items were omitted.
    pub seq: Seq,
    /// Stable reason the items were omitted.
    pub reason: String,
    /// Exact number of opaque items omitted for this sequence number.
    pub count: usize,
}

impl ProjectedHistory {
    /// Exact current projected character count of live blocks plus live summaries.
    #[must_use]
    pub fn compactable_and_summary_chars(&self) -> u64 {
        let mut total = 0u64;
        for block in &self.live_blocks {
            total = total.saturating_add(block.chars);
        }
        for summary in &self.live_summaries {
            total = total.saturating_add(summary.chars);
        }
        total
    }

    /// Aggregate of live compactable blocks for `context.stats` and reminders.
    #[must_use]
    pub fn compactable_aggregate(&self) -> CompactableAggregate {
        let count = u32::try_from(self.live_blocks.len()).unwrap_or(u32::MAX);
        if count == 0 {
            return CompactableAggregate::default();
        }
        let mut chars = 0u64;
        let mut tool_results = 0u32;
        for block in &self.live_blocks {
            chars = chars.saturating_add(block.chars);
            tool_results = tool_results.saturating_add(block.tool_results);
        }
        CompactableAggregate {
            span: Some(BlockRange {
                from: self.live_blocks[0].block_id,
                to: self.live_blocks[self.live_blocks.len() - 1].block_id,
            }),
            count,
            chars,
            tool_results,
        }
    }

    /// Aggregate of live summaries for `context.stats` and reminders.
    #[must_use]
    pub fn summary_aggregate(&self) -> SummaryAggregate {
        let count = u32::try_from(self.live_summaries.len()).unwrap_or(u32::MAX);
        let mut chars = 0u64;
        for summary in &self.live_summaries {
            chars = chars.saturating_add(summary.chars);
        }
        SummaryAggregate { count, chars }
    }
}

/// Deterministic projection entry points.
pub struct ProjectionEngine;

impl ProjectionEngine {
    /// Derives the model-visible history and exact helper indices for a session log.
    #[must_use]
    pub fn derive_model_history(
        events: &[EventEnvelope],
        origin: &OriginIdentity,
        active_turn: Option<TurnId>,
    ) -> ProjectedHistory {
        let events = expand_context_checkpoints(events);
        project(&events, Some(origin), active_turn, None)
    }

    /// Derives full projection metadata and indices from the complete log but emits only the
    /// history items produced by events with `seq > after_seq`.
    ///
    /// All block, outer-call, and compaction indices are computed from the full `events` slice, so
    /// a `tool/result` whose outer `tool/call` precedes `after_seq` still emits its model-visible
    /// `ToolResult` delta item. Old `instructions/snapshot` and `compaction/summary` items are
    /// skipped by their event sequence number, and chain, usage, and protection metadata reflect
    /// the complete log.
    #[must_use]
    pub fn derive_model_history_delta(
        events: &[EventEnvelope],
        origin: &OriginIdentity,
        active_turn: Option<TurnId>,
        after_seq: Seq,
    ) -> ProjectedHistory {
        let events = expand_context_checkpoints(events);
        let full = project(&events, Some(origin), active_turn, None);
        let mut delta = project(&events, Some(origin), active_turn, Some(after_seq));
        delta.current_projected_chars = full.current_projected_chars;
        delta.provider_item_drops = full.provider_item_drops;
        delta
    }

    /// Derives the complete UI projection (including shadowed and failed/unclosed events).
    #[must_use]
    pub fn derive_ui_state(events: &[EventEnvelope]) -> UiProjection {
        let events = expand_context_checkpoints(events);
        derive_ui_projection(&events)
    }
}

/// Expands segment-start checkpoints into their embedded live events when the slice does not
/// already contain those source events.
///
/// Full-chain reads keep the authoritative old events and leave checkpoints inert;
/// active-segment reads expand the checkpoint to reconstruct context.
#[must_use]
pub fn expand_context_checkpoints(events: &[EventEnvelope]) -> Vec<EventEnvelope> {
    let top_level_seqs: BTreeSet<Seq> = events.iter().map(|event| event.seq).collect();
    let mut expanded = Vec::new();
    for event in events {
        if let SessionEvent::ContextCheckpoint {
            events: embedded, ..
        } = &event.event
        {
            if embedded
                .iter()
                .any(|inner| top_level_seqs.contains(&inner.seq))
            {
                continue;
            }
            expanded.extend(
                embedded
                    .iter()
                    .cloned()
                    .map(|inner| inner.with_checksum(None)),
            );
        } else {
            expanded.push(event.clone());
        }
    }
    expanded
}

/// Selects the live events needed to reconstruct the current projected context after committed
/// compactions.
///
/// This keeps the latest system/instructions plus every non-shadowed event and compaction
/// transaction. Shadowed historical blocks and messages stay only in the older segments.
#[must_use]
pub fn live_events_for_checkpoint(events: &[EventEnvelope]) -> Vec<EventEnvelope> {
    let events = expand_context_checkpoints(events);
    let committed = CommittedTxSet::from_events(&events);
    let compaction = ActiveCompactionMap::apply_chronological(&events, &committed);
    let blocks = collect_blocks(&events);
    let block_aux = build_block_aux(&events, &blocks, &compaction);
    let mut shadowed_block_seqs = BTreeSet::new();
    for (block_id, aux) in &block_aux {
        if aux.shadowed
            && let Some(record) = blocks.get(block_id)
        {
            for seq in record.first_seq.0..=record.last_seq.0 {
                shadowed_block_seqs.insert(Seq(seq));
            }
        }
    }
    events
        .into_iter()
        .filter(|event| {
            !matches!(event.event, SessionEvent::ContextCheckpoint { .. })
                && !compaction.shadowed_seqs.contains(&event.seq)
                && !shadowed_block_seqs.contains(&event.seq)
        })
        .map(|event| event.with_checksum(None))
        .collect()
}

#[derive(Debug, Clone)]
struct BlockRecord {
    block_id: BlockId,
    first_seq: Seq,
    last_seq: Seq,
    tools: BTreeMap<ToolName, u32>,
    preview: String,
}

#[derive(Debug, Clone)]
struct BlockAux {
    shadowed: bool,
    altered: bool,
    crash_recovered: bool,
}

const PROVIDER_ITEM_DROP_SHADOWED: &str = "shadowed";
const PROVIDER_ITEM_DROP_ALTERED: &str = "altered";
const PROVIDER_ITEM_DROP_CRASH_RECOVERED: &str = "crash_recovered";
const PROVIDER_ITEM_DROP_BLOCK_MISSING: &str = "block_missing";
const PROVIDER_ITEM_DROP_ORIGIN_MISMATCH: &str = "origin_mismatch";

fn record_provider_item_drop(
    drops: &mut Vec<ProviderItemDrop>,
    seq: Seq,
    reason: &'static str,
    count: usize,
) {
    if count > 0 {
        drops.push(ProviderItemDrop {
            seq,
            reason: reason.to_owned(),
            count,
        });
    }
}

#[derive(Debug, Clone)]
struct OuterCallRecord {
    seq: Seq,
}

fn collect_blocks(events: &[EventEnvelope]) -> BTreeMap<BlockId, BlockRecord> {
    let mut blocks = BTreeMap::new();
    for env in events {
        if let SessionEvent::BlockCompleted {
            block_id,
            first_seq,
            last_seq,
            tools,
            preview,
            ..
        } = &env.event
        {
            blocks.insert(
                *block_id,
                BlockRecord {
                    block_id: *block_id,
                    first_seq: *first_seq,
                    last_seq: *last_seq,
                    tools: tools.clone(),
                    preview: preview.clone(),
                },
            );
        }
    }
    blocks
}

fn build_seq_to_block(blocks: &BTreeMap<BlockId, BlockRecord>) -> BTreeMap<Seq, BlockId> {
    let mut map = BTreeMap::new();
    for record in blocks.values() {
        for value in record.first_seq.0..=record.last_seq.0 {
            map.insert(Seq(value), record.block_id);
        }
    }
    map
}

fn collect_outer_calls(events: &[EventEnvelope]) -> HashMap<CallId, OuterCallRecord> {
    let mut map = HashMap::new();
    for env in events {
        if let SessionEvent::ToolCall {
            call_id,
            payload: ToolCallPayload::RunCode(_),
            ..
        } = &env.event
        {
            map.insert(call_id.clone(), OuterCallRecord { seq: env.seq });
        }
    }
    map
}

fn build_block_aux(
    events: &[EventEnvelope],
    blocks: &BTreeMap<BlockId, BlockRecord>,
    compaction: &ActiveCompactionMap,
) -> BTreeMap<BlockId, BlockAux> {
    // Recovery marks each synthesized `block/completed` with a typed diagnostic; only marked
    // blocks and blocks containing a real `INTERRUPTED` result lose their provider items.
    let marked_crash_blocks: HashSet<BlockId> = events
        .iter()
        .filter_map(|env| {
            if let SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::CrashRecoveredBlock { block_id },
            )) = &env.event
            {
                Some(*block_id)
            } else {
                None
            }
        })
        .collect();
    let mut aux = BTreeMap::new();
    for record in blocks.values() {
        let block_id = record.block_id;
        // A block is shadowed only by an active summary's block range or by shadowing of one
        // of its own model-visible content events. A nested compaction transaction or summary
        // event that happens to sit inside the block's seq range (for example the summary
        // created by this block) must not shadow the block by itself: merging that summary
        // later adds its event seq to the shadowed closure, which would otherwise drop the
        // still-live creating block.
        let content_shadowed = events.iter().any(|env| {
            in_seq_range(env.seq, record.first_seq, record.last_seq)
                && matches!(
                    env.event,
                    SessionEvent::AssistantMessage { .. }
                        | SessionEvent::ToolCall { .. }
                        | SessionEvent::ToolResult { .. }
                        | SessionEvent::RuntimeReset { .. }
                )
                && compaction.shadowed_seqs.contains(&env.seq)
        });
        let shadowed = content_shadowed
            || compaction
                .active_summaries
                .values()
                .any(|summary| summary.block_range.contains(block_id));
        let altered = compaction
            .pruned_payloads
            .iter()
            .any(|(target_seq, action)| match action {
                PruneAction::ToolResultsDropped {
                    block_id: pruned, ..
                } => {
                    *pruned == block_id
                        || in_seq_range(*target_seq, record.first_seq, record.last_seq)
                }
                PruneAction::ImagesDropped { .. } => false,
            });
        let has_interrupted = events.iter().any(|env| {
            in_seq_range(env.seq, record.first_seq, record.last_seq)
                && matches!(
                    &env.event,
                    SessionEvent::ToolResult {
                        outcome: ToolOutcome::Err(ToolError::Interrupted),
                        ..
                    }
                )
        });
        aux.insert(
            block_id,
            BlockAux {
                shadowed,
                altered,
                crash_recovered: has_interrupted || marked_crash_blocks.contains(&block_id),
            },
        );
    }
    aux
}

fn collect_last_outer_result_seqs(
    events: &[EventEnvelope],
    seq_to_block: &BTreeMap<Seq, BlockId>,
    outer_calls: &HashMap<CallId, OuterCallRecord>,
) -> BTreeMap<BlockId, Seq> {
    let mut map = BTreeMap::new();
    for env in events {
        if let SessionEvent::ToolResult { call_id, .. } = &env.event {
            let Some(call) = outer_calls.get(call_id) else {
                continue;
            };
            let block_id = seq_to_block
                .get(&env.seq)
                .or_else(|| seq_to_block.get(&call.seq))
                .copied();
            if let Some(block_id) = block_id {
                map.insert(block_id, env.seq);
            }
        }
    }
    map
}

fn project(
    events: &[EventEnvelope],
    origin: Option<&OriginIdentity>,
    active_turn: Option<TurnId>,
    emit_after: Option<Seq>,
) -> ProjectedHistory {
    let committed = CommittedTxSet::from_events(events);
    let compaction = ActiveCompactionMap::apply_chronological(events, &committed);
    let blocks = collect_blocks(events);
    let seq_to_block = build_seq_to_block(&blocks);
    let outer_calls = collect_outer_calls(events);
    let block_aux = build_block_aux(events, &blocks, &compaction);
    let last_outer_result = collect_last_outer_result_seqs(events, &seq_to_block, &outer_calls);

    let system_prompt = events.iter().rev().find_map(|env| {
        if let SessionEvent::SystemMessage { text, .. } = &env.event {
            Some(text.clone())
        } else {
            None
        }
    });
    let instructions_with_seq = events.iter().rev().find_map(|env| {
        if let SessionEvent::InstructionsSnapshot {
            sha256,
            files,
            text,
            ..
        } = &env.event
        {
            Some((
                env.seq,
                InstructionsData {
                    sha256: *sha256,
                    files: files.clone(),
                    text: text.clone(),
                },
            ))
        } else {
            None
        }
    });
    let instructions_snapshot = instructions_with_seq
        .as_ref()
        .map(|(_, instructions)| instructions.clone());

    let mut outer_calls_by_step: HashMap<StepId, Vec<(Seq, OuterRunCodeCall)>> = HashMap::new();
    for env in events {
        if let SessionEvent::ToolCall {
            call_id,
            step_id,
            payload: ToolCallPayload::RunCode(args),
            ..
        } = &env.event
        {
            outer_calls_by_step.entry(*step_id).or_default().push((
                env.seq,
                OuterRunCodeCall {
                    call_id: call_id.clone(),
                    args: args.clone(),
                },
            ));
        }
    }

    let mut items: Vec<HistoryItem> = Vec::new();
    let mut provider_item_drops: Vec<ProviderItemDrop> = Vec::new();
    if let Some((snapshot_seq, instructions)) = &instructions_with_seq
        && !instructions.text.is_empty()
        && emit_after.is_none_or(|after| snapshot_seq.0 > after.0)
    {
        items.push(HistoryItem::ProjectInstructions {
            text: instructions.text.clone(),
        });
    }

    let mut block_chars: BTreeMap<BlockId, u64> = BTreeMap::new();
    let mut block_tool_results: BTreeMap<BlockId, u32> = BTreeMap::new();
    for (block_id, aux) in &block_aux {
        if !aux.shadowed {
            block_chars.insert(*block_id, 0);
            block_tool_results.insert(*block_id, 0);
        }
    }
    let mut images = ImageAggregate::default();

    let mut event_idx = 0usize;
    let anchors: Vec<(Seq, &ActiveSummary)> = compaction
        .active_summaries
        .iter()
        .map(|(anchor, summary)| (*anchor, summary))
        .collect();
    let mut anchor_idx = 0usize;
    loop {
        let next_event = events.get(event_idx).map(|env| env.seq);
        let next_anchor = anchors.get(anchor_idx).map(|(anchor, _)| *anchor);
        match (next_event, next_anchor) {
            (None, None) => break,
            (Some(event_seq), Some(anchor_seq)) if anchor_seq < event_seq => {
                let summary = anchors[anchor_idx].1;
                if emit_after.is_none_or(|after| summary.event_seq.0 > after.0) {
                    push_summary_item(&mut items, summary);
                }
                anchor_idx += 1;
            }
            (Some(event_seq), Some(anchor_seq)) if anchor_seq == event_seq => {
                let summary = anchors[anchor_idx].1;
                if emit_after.is_none_or(|after| summary.event_seq.0 > after.0) {
                    push_summary_item(&mut items, summary);
                }
                if let SessionEvent::AssistantMessage { provider_items, .. } =
                    &events[event_idx].event
                {
                    record_provider_item_drop(
                        &mut provider_item_drops,
                        event_seq,
                        PROVIDER_ITEM_DROP_SHADOWED,
                        provider_items.len(),
                    );
                }
                anchor_idx += 1;
                event_idx += 1;
            }
            (Some(_), _) => {
                let env = &events[event_idx];
                let emit = emit_after.is_none_or(|after| env.seq.0 > after.0);
                process_model_event(
                    env,
                    &compaction,
                    &seq_to_block,
                    &outer_calls,
                    &outer_calls_by_step,
                    &block_aux,
                    &last_outer_result,
                    origin,
                    emit,
                    &mut items,
                    &mut block_chars,
                    &mut block_tool_results,
                    &mut images,
                    &mut provider_item_drops,
                );
                event_idx += 1;
            }
            (None, Some(_)) => {
                let summary = anchors[anchor_idx].1;
                if emit_after.is_none_or(|after| summary.event_seq.0 > after.0) {
                    push_summary_item(&mut items, summary);
                }
                anchor_idx += 1;
            }
        }
    }

    let turn_starts: Vec<(Seq, TurnId)> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::TurnStart { turn_id } => Some((env.seq, *turn_id)),
            _ => None,
        })
        .collect();
    let mut live_blocks: Vec<LiveBlockInfo> = Vec::new();
    for record in blocks.values() {
        let Some(aux) = block_aux.get(&record.block_id) else {
            continue;
        };
        if aux.shadowed {
            continue;
        }
        live_blocks.push(LiveBlockInfo {
            block_id: record.block_id,
            first_seq: record.first_seq,
            last_seq: record.last_seq,
            turn_id: turn_starts
                .iter()
                .rev()
                .find(|(seq, _)| *seq <= record.first_seq)
                .map(|(_, turn_id)| *turn_id),
            chars: block_chars.get(&record.block_id).copied().unwrap_or(0),
            tool_results: block_tool_results
                .get(&record.block_id)
                .copied()
                .unwrap_or(0),
            tools: record.tools.clone(),
            preview: record.preview.clone(),
            measured_tokens: None,
        });
    }
    let measured = derive_measured_tokens(events, &blocks, &live_blocks, &block_aux, &compaction);
    for block in &mut live_blocks {
        block.measured_tokens = measured.get(&block.block_id).copied().flatten();
    }

    let mut live_summaries: Vec<LiveSummaryInfo> = compaction
        .active_summaries
        .values()
        .map(|summary| LiveSummaryInfo {
            event_seq: summary.event_seq,
            anchor_seq: summary.anchor_seq,
            block_range: summary.block_range,
            chars: summary.chars,
        })
        .collect();
    live_summaries.sort_by_key(|summary| (summary.anchor_seq, summary.event_seq));

    let mut units: Vec<(Seq, u8, CompactableUnit)> = Vec::new();
    for block in &live_blocks {
        if let Some(record) = blocks.get(&block.block_id) {
            units.push((
                record.first_seq,
                1,
                CompactableUnit::LiveBlock(block.clone()),
            ));
        }
    }
    for summary in &live_summaries {
        units.push((
            summary.anchor_seq,
            0,
            CompactableUnit::LiveSummary(summary.clone()),
        ));
    }
    units.sort_by_key(|(seq, order, _)| (*seq, *order));
    let compactable_units = units.into_iter().map(|(_, _, unit)| unit).collect();

    let protected_user_seq = protected_user_seq(events, active_turn);
    let (chain_tip, chain_reset_needed) = derive_chain(events, origin);
    let (last_input_tokens, last_cached_input_tokens) = derive_last_usage(events);
    let active_reminder_tier = derive_active_reminder_tier(events);
    let open_turn = derive_open_turn(events);
    let current_projected_chars = items.iter().fold(0u64, |total, item| {
        total.saturating_add(projected_chars_of_item(item))
    });

    ProjectedHistory {
        system_prompt,
        instructions_snapshot,
        items,
        compactable_units,
        live_blocks,
        live_summaries,
        protected_user_seq,
        chain_tip,
        chain_reset_needed,
        current_projected_chars,
        last_input_tokens,
        last_cached_input_tokens,
        images,
        active_reminder_tier,
        open_turn,
        provider_item_drops,
    }
}

fn push_summary_item(items: &mut Vec<HistoryItem>, summary: &ActiveSummary) {
    items.push(HistoryItem::CompactedSummary {
        block_range: summary.block_range,
        text: summary.text.clone(),
        tag: summary_tag(summary.block_range),
    });
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal projection pass keeps the precomputed indices explicit"
)]
fn process_model_event(
    env: &EventEnvelope,
    compaction: &ActiveCompactionMap,
    seq_to_block: &BTreeMap<Seq, BlockId>,
    outer_calls: &HashMap<CallId, OuterCallRecord>,
    outer_calls_by_step: &HashMap<StepId, Vec<(Seq, OuterRunCodeCall)>>,
    block_aux: &BTreeMap<BlockId, BlockAux>,
    last_outer_result: &BTreeMap<BlockId, Seq>,
    origin: Option<&OriginIdentity>,
    emit: bool,
    items: &mut Vec<HistoryItem>,
    block_chars: &mut BTreeMap<BlockId, u64>,
    block_tool_results: &mut BTreeMap<BlockId, u32>,
    images: &mut ImageAggregate,
    provider_item_drops: &mut Vec<ProviderItemDrop>,
) {
    let seq = env.seq;
    match &env.event {
        SessionEvent::UserMessage { content, .. } => {
            if compaction.shadowed_seqs.contains(&seq) {
                return;
            }
            let content = match compaction.pruned_payloads.get(&seq) {
                Some(PruneAction::ImagesDropped { replacement }) => replacement.clone(),
                _ => content.clone(),
            };
            for part in &content {
                if let UserContentPart::Image(image) = part {
                    images.count = images.count.saturating_add(1);
                    images.bytes = images.bytes.saturating_add(image.bytes.get());
                }
            }
            if emit {
                items.push(HistoryItem::User { content });
            }
        }
        SessionEvent::AssistantMessage {
            step_id,
            content,
            provider_items,
            ..
        } => {
            let block_id = seq_to_block.get(&seq).copied();
            let block_state = block_id.and_then(|id| block_aux.get(&id));
            let block_shadowed = block_state.is_some_and(|aux| aux.shadowed);
            if compaction.shadowed_seqs.contains(&seq) || block_shadowed {
                record_provider_item_drop(
                    provider_item_drops,
                    seq,
                    PROVIDER_ITEM_DROP_SHADOWED,
                    provider_items.len(),
                );
                return;
            }
            let tool_calls: Vec<OuterRunCodeCall> = outer_calls_by_step
                .get(step_id)
                .map(|calls| {
                    calls
                        .iter()
                        .filter(|(call_seq, _)| !compaction.shadowed_seqs.contains(call_seq))
                        .map(|(_, call)| call.clone())
                        .collect()
                })
                .unwrap_or_default();
            let block_eligible = block_state
                .is_some_and(|aux| !aux.shadowed && !aux.altered && !aux.crash_recovered);
            let provider_items: Vec<ProviderItem> = if block_eligible {
                let (kept, mismatched): (Vec<&ProviderItem>, Vec<&ProviderItem>) = provider_items
                    .iter()
                    .partition(|item| origin.is_some_and(|current| &item.origin == current));
                record_provider_item_drop(
                    provider_item_drops,
                    seq,
                    PROVIDER_ITEM_DROP_ORIGIN_MISMATCH,
                    mismatched.len(),
                );
                kept.into_iter().cloned().collect()
            } else {
                let reason = match block_state {
                    None => PROVIDER_ITEM_DROP_BLOCK_MISSING,
                    Some(aux) if aux.altered => PROVIDER_ITEM_DROP_ALTERED,
                    Some(aux) if aux.crash_recovered => PROVIDER_ITEM_DROP_CRASH_RECOVERED,
                    Some(_) => PROVIDER_ITEM_DROP_SHADOWED,
                };
                record_provider_item_drop(provider_item_drops, seq, reason, provider_items.len());
                Vec::new()
            };
            let has_content = content
                .iter()
                .any(|part| !assistant_part_text(part).is_empty());
            if !has_content && tool_calls.is_empty() {
                return;
            }
            if let Some(block_id) = block_id
                && let Some(chars) = block_chars.get_mut(&block_id)
            {
                let mut added = assistant_content_chars(content);
                for call in &tool_calls {
                    added = added.saturating_add(char_count(&call.args.code));
                }
                *chars = chars.saturating_add(added);
            }
            if emit {
                items.push(HistoryItem::Assistant {
                    content: content.clone(),
                    provider_items,
                    tool_calls,
                });
            }
        }
        SessionEvent::ToolResult {
            call_id, outcome, ..
        } => {
            let Some(call) = outer_calls.get(call_id) else {
                return;
            };
            let block_id = seq_to_block
                .get(&seq)
                .or_else(|| seq_to_block.get(&call.seq))
                .copied();
            let block_shadowed =
                block_id.is_some_and(|id| block_aux.get(&id).is_some_and(|aux| aux.shadowed));
            if compaction.shadowed_seqs.contains(&seq) || block_shadowed {
                return;
            }
            let dropped = match compaction.pruned_payloads.get(&seq) {
                Some(PruneAction::ToolResultsDropped {
                    replacement_text, ..
                }) => Some(replacement_text.clone()),
                _ => None,
            };
            let content = if let Some(replacement) = dropped.clone() {
                replacement
            } else {
                let raw = raw_tool_result_text(outcome);
                let truncated = truncate_tool_result(&raw);
                let is_last =
                    block_id.and_then(|id| last_outer_result.get(&id).copied()) == Some(seq);
                if is_last && let Some(id) = block_id {
                    append_block_footer(&truncated, id)
                } else {
                    truncated
                }
            };
            if let Some(id) = block_id {
                if let Some(chars) = block_chars.get_mut(&id) {
                    *chars = chars.saturating_add(char_count(&content));
                }
                if dropped.is_none() {
                    let count = block_tool_results.entry(id).or_insert(0);
                    *count = count.saturating_add(1);
                }
            }
            if emit {
                items.push(HistoryItem::ToolResult {
                    call_id: call_id.clone(),
                    content,
                    suffix_notices: Vec::new(),
                });
            }
        }
        SessionEvent::RuntimeReset { reason } => {
            if !emit || compaction.shadowed_seqs.contains(&seq) {
                return;
            }
            let notice = runtime_notice_text(*reason);
            if let Some(HistoryItem::ToolResult { suffix_notices, .. }) = items.last_mut() {
                suffix_notices.push(notice);
            } else {
                items.push(HistoryItem::RuntimeNotice { text: notice });
            }
        }
        _ => {}
    }
}

fn derive_measured_tokens(
    events: &[EventEnvelope],
    blocks: &BTreeMap<BlockId, BlockRecord>,
    live_blocks: &[LiveBlockInfo],
    block_aux: &BTreeMap<BlockId, BlockAux>,
    compaction: &ActiveCompactionMap,
) -> BTreeMap<BlockId, Option<u64>> {
    let mut usages: Vec<(Seq, u64)> = Vec::new();
    let mut ok_compaction_ends: Vec<Seq> = Vec::new();
    let mut content_seqs: Vec<Seq> = Vec::new();
    for env in events {
        match &env.event {
            SessionEvent::Usage { input_tokens, .. } => usages.push((env.seq, *input_tokens)),
            SessionEvent::CompactionEnd {
                status: CompactionStatus::Ok,
                ..
            } => ok_compaction_ends.push(env.seq),
            SessionEvent::UserMessage { .. } | SessionEvent::RuntimeReset { .. } => {
                if !compaction.shadowed_seqs.contains(&env.seq) {
                    content_seqs.push(env.seq);
                }
            }
            SessionEvent::InstructionsSnapshot { .. } => content_seqs.push(env.seq),
            _ => {}
        }
    }
    let mut result = BTreeMap::new();
    for block in live_blocks {
        let Some(record) = blocks.get(&block.block_id) else {
            result.insert(block.block_id, None);
            continue;
        };
        let altered = block_aux
            .get(&block.block_id)
            .is_some_and(|aux| aux.altered);
        if altered {
            result.insert(block.block_id, None);
            continue;
        }
        let previous = usages
            .iter()
            .rev()
            .find(|(seq, _)| seq.0 < record.first_seq.0)
            .copied();
        let next = usages
            .iter()
            .find(|(seq, _)| seq.0 > record.last_seq.0)
            .copied();
        let Some((prev_seq, prev_tokens)) = previous else {
            result.insert(block.block_id, None);
            continue;
        };
        let Some((next_seq, next_tokens)) = next else {
            result.insert(block.block_id, None);
            continue;
        };
        let compaction_between = ok_compaction_ends
            .iter()
            .any(|seq| seq.0 > prev_seq.0 && seq.0 <= next_seq.0);
        let other_blocks_between = live_blocks
            .iter()
            .filter(|other| {
                other.block_id != block.block_id
                    && other.first_seq.0 > prev_seq.0
                    && other.first_seq.0 < next_seq.0
            })
            .count();
        let other_content_between = content_seqs
            .iter()
            .any(|seq| seq.0 > prev_seq.0 && seq.0 < next_seq.0);
        let summary_anchor_between = compaction
            .active_summaries
            .keys()
            .any(|anchor| anchor.0 > prev_seq.0 && anchor.0 < next_seq.0);
        let exact = !compaction_between
            && other_blocks_between == 0
            && !other_content_between
            && !summary_anchor_between;
        let measured = if exact {
            Some(next_tokens.saturating_sub(prev_tokens))
        } else {
            None
        };
        result.insert(block.block_id, measured);
    }
    result
}

/// Returns the last provider-reported `(input_tokens, cached_input_tokens)` pair, both cleared
/// by a committed compaction until fresh usage.
fn derive_last_usage(events: &[EventEnvelope]) -> (Option<u64>, Option<u64>) {
    let mut last_usage: Option<(Seq, u64, Option<u64>)> = None;
    let mut last_ok_compaction_end: Option<Seq> = None;
    for env in events {
        match &env.event {
            SessionEvent::Usage {
                input_tokens,
                cached_input_tokens,
                ..
            } => {
                last_usage = Some((env.seq, *input_tokens, *cached_input_tokens));
            }
            SessionEvent::CompactionEnd {
                status: CompactionStatus::Ok,
                ..
            } => last_ok_compaction_end = Some(env.seq),
            _ => {}
        }
    }
    match last_usage {
        Some((usage_seq, tokens, cached))
            if last_ok_compaction_end.is_none_or(|end| usage_seq.0 > end.0) =>
        {
            (Some(tokens), cached)
        }
        _ => (None, None),
    }
}

fn derive_active_reminder_tier(events: &[EventEnvelope]) -> Option<ReminderTier> {
    let mut last_reminder: Option<(Seq, ReminderTier)> = None;
    let mut last_ok_compaction_end: Option<Seq> = None;
    for env in events {
        match &env.event {
            SessionEvent::CompactionReminder { tier, .. } => {
                last_reminder = Some((env.seq, *tier));
            }
            SessionEvent::CompactionEnd {
                status: CompactionStatus::Ok,
                ..
            } => last_ok_compaction_end = Some(env.seq),
            _ => {}
        }
    }
    match last_reminder {
        Some((seq, tier)) if last_ok_compaction_end.is_none_or(|end| seq.0 > end.0) => Some(tier),
        _ => None,
    }
}

fn derive_open_turn(events: &[EventEnvelope]) -> Option<TurnId> {
    let mut active: Option<TurnId> = None;
    for env in events {
        match &env.event {
            SessionEvent::TurnStart { turn_id } => active = Some(*turn_id),
            SessionEvent::TurnEnd { turn_id, .. } if active == Some(*turn_id) => {
                active = None;
            }
            _ => {}
        }
    }
    active
}

fn protected_user_seq(events: &[EventEnvelope], active_turn: Option<TurnId>) -> Option<Seq> {
    if let Some(turn) = active_turn {
        events.iter().rev().find_map(|env| {
            if let SessionEvent::UserMessage { turn_id, .. } = &env.event
                && *turn_id == turn
            {
                Some(env.seq)
            } else {
                None
            }
        })
    } else {
        events.iter().rev().find_map(|env| {
            if matches!(env.event, SessionEvent::UserMessage { .. }) {
                Some(env.seq)
            } else {
                None
            }
        })
    }
}

fn derive_chain(
    events: &[EventEnvelope],
    origin: Option<&OriginIdentity>,
) -> (Option<ChainTip>, Option<ChainResetReason>) {
    let last_chain = events.iter().rev().find_map(|env| {
        if let SessionEvent::ResponseChain {
            chain_id,
            response_id,
            provider,
            model,
            api,
            request_id,
        } = &env.event
        {
            Some((
                env.seq,
                ChainTip {
                    chain_id: *chain_id,
                    response_id: response_id.clone(),
                    provider: provider.clone(),
                    model: model.clone(),
                    api: *api,
                    request_id: *request_id,
                },
            ))
        } else {
            None
        }
    });
    let Some((chain_seq, tip)) = last_chain else {
        return (None, None);
    };
    let reset_after = events.iter().any(|env| {
        env.seq.0 > chain_seq.0 && matches!(env.event, SessionEvent::ResponseChainReset { .. })
    });
    if reset_after {
        return (None, None);
    }
    let chain_header = events.iter().find_map(|env| {
        if let SessionEvent::RequestHeader {
            request_id,
            origin: header_origin,
            protocol,
            ..
        } = &env.event
            && *request_id == tip.request_id
        {
            Some((env.seq, header_origin.clone(), protocol.clone()))
        } else {
            None
        }
    });
    let Some((header_seq, header_origin, header_protocol)) = chain_header else {
        return (Some(tip), Some(ChainResetReason::StateUnavailable));
    };
    let mut reason = if let Some(current) = origin
        && header_origin != *current
    {
        origin_change_reason(&header_origin, current)
    } else {
        None
    };
    let latest_header = events.iter().rev().find_map(|env| {
        if env.seq.0 > chain_seq.0
            && let SessionEvent::RequestHeader {
                origin: latest_origin,
                protocol: latest_protocol,
                ..
            } = &env.event
        {
            Some((env.seq, latest_origin.clone(), latest_protocol.clone()))
        } else {
            None
        }
    });
    if let Some((latest_seq, latest_origin, latest_protocol)) = latest_header {
        if reason.is_none()
            && let Some(current) = origin
            && latest_origin != *current
        {
            reason = origin_change_reason(&latest_origin, current);
        }
        if reason.is_none() && latest_seq.0 > header_seq.0 {
            reason = protocol_change_reason(&header_protocol, &latest_protocol);
        }
    }
    if reason.is_none() {
        let compaction_after = events.iter().any(|env| {
            env.seq.0 > chain_seq.0
                && matches!(
                    &env.event,
                    SessionEvent::CompactionEnd {
                        status: CompactionStatus::Ok,
                        ..
                    }
                )
        });
        if compaction_after {
            reason = Some(ChainResetReason::Compaction);
        }
    }
    (Some(tip), reason)
}

fn origin_change_reason(old: &OriginIdentity, new: &OriginIdentity) -> Option<ChainResetReason> {
    if old.provider != new.provider || old.base_url != new.base_url {
        Some(ChainResetReason::ProviderChange)
    } else if old.model != new.model {
        Some(ChainResetReason::ModelChange)
    } else if old.api != new.api {
        Some(ChainResetReason::ProtocolChange)
    } else if old.prompt_sha256 != new.prompt_sha256 {
        Some(ChainResetReason::SystemPromptChange)
    } else if old.sdk_sha256 != new.sdk_sha256 {
        Some(ChainResetReason::ToolsChange)
    } else {
        None
    }
}

fn protocol_change_reason(
    old: &RequestProtocol,
    new: &RequestProtocol,
) -> Option<ChainResetReason> {
    if protocol_kind(old) == protocol_kind(new) {
        return None;
    }
    match (old, new) {
        (RequestProtocol::Responses { .. }, RequestProtocol::Responses { .. }) => {
            Some(ChainResetReason::ResponseStateChange)
        }
        _ => Some(ChainResetReason::ProtocolChange),
    }
}

/// Protocol selection without the per-request `previous_response_id`, which differs on every
/// stateful continuation and must not be mistaken for a protocol state change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProtocolKind {
    ChatCompletions,
    ResponsesStateless,
    ResponsesStateful,
}

fn protocol_kind(protocol: &RequestProtocol) -> ProtocolKind {
    match protocol {
        RequestProtocol::ChatCompletions => ProtocolKind::ChatCompletions,
        RequestProtocol::Responses {
            state: ResponsesRequestState::Stateless,
        } => ProtocolKind::ResponsesStateless,
        RequestProtocol::Responses {
            state: ResponsesRequestState::Stateful { .. },
        } => ProtocolKind::ResponsesStateful,
    }
}

// ---------------------------------------------------------------------------
// UI projection
// ---------------------------------------------------------------------------

/// One recorded program output chunk for a UI program card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiProgramOutput {
    /// Event sequence number of the chunk.
    pub seq: Seq,
    /// The standard stream that produced the chunk.
    pub stream: OutputStream,
    /// The coalesced chunk text.
    pub text: String,
}

/// One recorded outer or nested tool result for the UI timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiToolResult {
    /// Event sequence number of the result.
    pub seq: Seq,
    /// The typed success or failure outcome.
    pub outcome: ToolOutcome,
    /// How long the call took.
    pub duration: Duration,
}

/// One approval decision attached to a UI approval card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiApprovalDecision {
    /// The decision reached.
    pub decision: ApprovalDecision,
    /// Who made the decision.
    pub decided_by: ApprovalActor,
}

/// A pending approval card shown in the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiApprovalCard {
    /// The host-generated approval identifier.
    pub approval_id: ApprovalId,
    /// The nested host tool call identifier awaiting approval.
    pub call_id: CallId,
    /// The typed host tool invocation awaiting approval.
    pub call: HostToolCall,
    /// The exact session grant key this approval would create.
    pub grant_key: SessionGrantKey,
    /// An optional human-readable reason for the approval request.
    pub reason: Option<String>,
    /// Event sequence number of the approval request.
    pub requested_seq: Seq,
}

/// One compaction prune action recorded in a UI compaction card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiCompactionPrune {
    /// Event sequence number of the prune event.
    pub seq: Seq,
    /// The targeted event sequence number.
    pub target_seq: Seq,
    /// The replacement action.
    pub action: PruneAction,
}

/// One compaction summary recorded in a UI compaction card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiCompactionSummary {
    /// Event sequence number of the summary event.
    pub seq: Seq,
    /// Original block range folded into the summary.
    pub block_range: BlockRange,
    /// Event sequence at which the summary is projected.
    pub anchor_seq: Seq,
    /// The closure of shadowed event sequence numbers.
    pub shadowed_seqs: Vec<Seq>,
    /// The summary text.
    pub text: String,
    /// Exact Unicode character count of the summary text.
    pub chars: u64,
    /// Exact characters freed when recorded.
    pub chars_freed: Option<u64>,
    /// The model that wrote the summary, when model-written.
    pub model: Option<ModelId>,
    /// Whether this summary is live in the model projection.
    pub active: bool,
    /// The immutable bare summary tag.
    pub tag: String,
}

/// The transaction status shown on a UI compaction marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiCompactionStatus {
    /// The transaction committed (`status: "ok"`).
    Committed,
    /// The transaction failed with a recorded error.
    Failed {
        /// The failure message.
        error: String,
    },
    /// Stop cancelled the transaction before it committed.
    Cancelled,
    /// The transaction has no `compaction/end` (interrupted; recovery closes it as failed).
    Unclosed,
}

/// A compaction marker card shown in the UI timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiCompactionCard {
    /// The host-generated compaction identifier.
    pub compaction_id: CompactionId,
    /// What started the transaction.
    pub trigger: CompactionTrigger,
    /// The transaction status.
    pub status: UiCompactionStatus,
    /// Event sequence of the compaction start.
    pub start_seq: Seq,
    /// Event sequence of the compaction end, when present.
    pub end_seq: Option<Seq>,
    /// Prune actions recorded in this transaction.
    pub prunes: Vec<UiCompactionPrune>,
    /// Summaries recorded in this transaction.
    pub summaries: Vec<UiCompactionSummary>,
}

/// One conversation/activity timeline item in the UI projection.
#[derive(Debug, Clone, PartialEq)]
pub enum UiTimelineItem {
    /// A user message.
    UserMessage {
        /// Event sequence number.
        seq: Seq,
        /// The turn that owns the message.
        turn_id: TurnId,
        /// Ordered text and image parts (original content, including shadowed images).
        content: Vec<UserContentPart>,
        /// Whether a committed summary shadows the message from the model projection.
        shadowed: bool,
        /// Whether this is the protected current user message.
        protected: bool,
    },
    /// A completed assistant message.
    AssistantMessage {
        /// Event sequence number.
        seq: Seq,
        /// The turn that owns the message.
        turn_id: TurnId,
        /// The step that produced the message.
        step_id: StepId,
        /// Ordered text and reasoning parts.
        content: Vec<AssistantPart>,
        /// The containing block id, when the step is completed.
        block_id: Option<BlockId>,
        /// Whether a committed summary shadows the containing block.
        shadowed: bool,
        /// The provider finish reason when reported.
        finish_reason: Option<FinishReason>,
    },
    /// A `run_code` program card.
    Program {
        /// The outer call identifier.
        call_id: CallId,
        /// The containing block id, when completed.
        block_id: Option<BlockId>,
        /// The Python source code.
        code: String,
        /// The effective timeout.
        timeout: Duration,
        /// Coalesced stdout/stderr chunks in order.
        output: Vec<UiProgramOutput>,
        /// The program outcome, when it ended.
        outcome: Option<ProgramOutcome>,
        /// How long the program ran, when it ended.
        duration: Option<Duration>,
        /// The model-visible outer `tool/result`, when committed.
        result: Option<UiToolResult>,
    },
    /// A nested host tool card.
    HostTool {
        /// Event sequence number of the tool call.
        seq: Seq,
        /// The nested call identifier.
        call_id: CallId,
        /// The outer `run_code` call that owns this nested call.
        parent_call_id: CallId,
        /// The typed host tool invocation.
        call: HostToolCall,
        /// The nested result, when committed.
        result: Option<UiToolResult>,
        /// The containing block id, when completed.
        block_id: Option<BlockId>,
    },
    /// An approval request and its decision, when recorded.
    Approval {
        /// Event sequence number of the approval request.
        seq: Seq,
        /// The host-generated approval identifier.
        approval_id: ApprovalId,
        /// The nested host tool call identifier awaiting approval.
        call_id: CallId,
        /// The typed host tool invocation.
        call: HostToolCall,
        /// The exact session grant key this approval would create.
        grant_key: SessionGrantKey,
        /// An optional human-readable reason.
        reason: Option<String>,
        /// The decision, when decided.
        decision: Option<UiApprovalDecision>,
    },
    /// A compaction marker (including failed and unclosed transactions).
    Compaction(UiCompactionCard),
    /// A host runtime reset notice.
    RuntimeReset {
        /// Event sequence number.
        seq: Seq,
        /// Why program state was lost.
        reason: ResetReason,
        /// Whether a committed summary shadows the reset.
        shadowed: bool,
    },
    /// An inline retry entry.
    Retry {
        /// Event sequence number.
        seq: Seq,
        /// The request identifier.
        request_id: RequestId,
        /// The attempt that failed.
        attempt: NonZeroU32,
        /// The configured maximum attempts.
        max_attempts: NonZeroU32,
        /// The backoff delay before the next attempt.
        delay: Duration,
        /// The sanitized provider error summary.
        error: ProviderErrorSummary,
    },
    /// An inline final request failure entry.
    RequestFailure {
        /// Event sequence number.
        seq: Seq,
        /// The request identifier.
        request_id: RequestId,
        /// The turn that owns the request.
        turn_id: TurnId,
        /// The step that owns the request.
        step_id: StepId,
        /// The number of attempts made.
        attempts: NonZeroU32,
        /// The sanitized provider error summary.
        error: ProviderErrorSummary,
    },
    /// A log-only compaction reminder audit entry.
    Reminder {
        /// Event sequence number.
        seq: Seq,
        /// The reminder tier that was due.
        tier: ReminderTier,
        /// Exact provider-reported input tokens that triggered the reminder.
        input_tokens: u64,
        /// The effective input budget used to evaluate thresholds.
        effective_input_tokens: u64,
        /// Aggregate compactable blocks recorded at reminder time.
        compactable: CompactableAggregate,
        /// Aggregate live summaries recorded at reminder time.
        summaries: SummaryAggregate,
    },
    /// A typed diagnostic entry.
    Diagnostic {
        /// Event sequence number.
        seq: Seq,
        /// The typed diagnostic record.
        diagnostic: SessionDiagnostic,
    },
}

/// Context-meter values shown in the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiContextMeter {
    /// Exact provider-reported input tokens, or `None` before usage or after compaction.
    pub last_input_tokens: Option<u64>,
    /// Exact provider-reported cached input tokens of that same usage.
    pub last_cached_input_tokens: Option<u64>,
    /// The protected current user message sequence number, when one is protected.
    pub protected_user_seq: Option<Seq>,
    /// Aggregate live compactable blocks.
    pub compactable: CompactableAggregate,
    /// Aggregate live summaries.
    pub summaries: SummaryAggregate,
    /// Projected user-message images.
    pub images: ImageAggregate,
    /// The active tail reminder tier, if any.
    pub active_reminder_tier: Option<ReminderTier>,
    /// The latest recorded stateful Responses chain link.
    pub chain_tip: Option<ChainTip>,
    /// Why the chain must be reset before the next request.
    pub chain_reset_needed: Option<ChainResetReason>,
}

/// The high-level UI activity state derived from the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiStatus {
    /// No open turn, compaction, or retry.
    Idle,
    /// A turn is open.
    TurnActive {
        /// The open turn identifier.
        turn_id: TurnId,
    },
    /// A compaction transaction is open.
    Compacting {
        /// The open compaction identifier.
        compaction_id: CompactionId,
    },
    /// The last request event is a scheduled retry.
    Retrying {
        /// The request identifier.
        request_id: RequestId,
        /// The attempt that failed.
        attempt: NonZeroU32,
        /// The configured maximum attempts.
        max_attempts: NonZeroU32,
        /// The backoff delay before the next attempt.
        delay: Duration,
    },
}

/// Complete UI projection rebuilt from a session log.
#[derive(Debug, Clone, PartialEq)]
pub struct UiProjection {
    /// The newest rendered system prompt.
    pub system_prompt: Option<String>,
    /// The newest `AGENTS.md` instructions snapshot.
    pub instructions: Option<InstructionsData>,
    /// Timeline items in event order (including shadowed and failed/unclosed events).
    pub timeline: Vec<UiTimelineItem>,
    /// Approval cards that are still pending a decision.
    pub pending_approvals: Vec<UiApprovalCard>,
    /// Context-meter values.
    pub context: UiContextMeter,
    /// High-level activity state.
    pub status: UiStatus,
    /// The currently open turn, if any.
    pub active_turn: Option<TurnId>,
    /// Compaction transactions without a closing `compaction/end`.
    pub open_compactions: Vec<CompactionId>,
    /// Failed and unclosed compaction transactions visible in the UI.
    pub failed_compactions: Vec<CompactionId>,
    /// The protected current user message sequence number, if any.
    pub protected_user_seq: Option<Seq>,
}

fn derive_ui_projection(events: &[EventEnvelope]) -> UiProjection {
    let committed = CommittedTxSet::from_events(events);
    let compaction = ActiveCompactionMap::apply_chronological(events, &committed);
    let blocks = collect_blocks(events);
    let seq_to_block = build_seq_to_block(&blocks);
    let block_aux = build_block_aux(events, &blocks, &compaction);
    let open_turn = derive_open_turn(events);
    let protected = protected_user_seq(events, open_turn);
    let active_summary_events: BTreeSet<Seq> = compaction
        .active_summaries
        .values()
        .map(|summary| summary.event_seq)
        .collect();
    let history = project(events, None, open_turn, None);

    let mut system_prompt = None;
    let mut instructions = None;
    let mut timeline: Vec<UiTimelineItem> = Vec::new();
    let mut pending_approvals: Vec<UiApprovalCard> = Vec::new();
    let mut call_index: HashMap<CallId, usize> = HashMap::new();
    let mut approval_index: HashMap<ApprovalId, usize> = HashMap::new();
    let mut compaction_index: HashMap<CompactionId, usize> = HashMap::new();
    let mut open_compactions: Vec<CompactionId> = Vec::new();
    let mut retry_status: Option<UiStatus> = None;

    for env in events {
        let seq = env.seq;
        match &env.event {
            SessionEvent::SystemMessage { text, .. } => system_prompt = Some(text.clone()),
            SessionEvent::InstructionsSnapshot {
                sha256,
                files,
                text,
                ..
            } => {
                instructions = Some(InstructionsData {
                    sha256: *sha256,
                    files: files.clone(),
                    text: text.clone(),
                });
            }
            SessionEvent::UserMessage { turn_id, content } => {
                timeline.push(UiTimelineItem::UserMessage {
                    seq,
                    turn_id: *turn_id,
                    content: content.clone(),
                    shadowed: compaction.shadowed_seqs.contains(&seq),
                    protected: protected == Some(seq),
                });
            }
            SessionEvent::AssistantMessage {
                turn_id,
                step_id,
                content,
                finish_reason,
                ..
            } => {
                let block_id = seq_to_block.get(&seq).copied();
                let shadowed = compaction.shadowed_seqs.contains(&seq)
                    || block_id
                        .is_some_and(|id| block_aux.get(&id).is_some_and(|aux| aux.shadowed));
                timeline.push(UiTimelineItem::AssistantMessage {
                    seq,
                    turn_id: *turn_id,
                    step_id: *step_id,
                    content: content.clone(),
                    block_id,
                    shadowed,
                    finish_reason: *finish_reason,
                });
            }
            SessionEvent::ToolCall {
                call_id, payload, ..
            } => {
                let block_id = seq_to_block.get(&seq).copied();
                match payload {
                    ToolCallPayload::RunCode(args) => {
                        let index = timeline.len();
                        timeline.push(UiTimelineItem::Program {
                            call_id: call_id.clone(),
                            block_id,
                            code: args.code.clone(),
                            timeout: args.timeout.unwrap_or_default(),
                            output: Vec::new(),
                            outcome: None,
                            duration: None,
                            result: None,
                        });
                        call_index.insert(call_id.clone(), index);
                    }
                    ToolCallPayload::HostTool {
                        parent_call_id,
                        call,
                    } => {
                        let index = timeline.len();
                        timeline.push(UiTimelineItem::HostTool {
                            seq,
                            call_id: call_id.clone(),
                            parent_call_id: parent_call_id.clone(),
                            call: call.clone(),
                            result: None,
                            block_id,
                        });
                        call_index.insert(call_id.clone(), index);
                    }
                }
            }
            SessionEvent::ProgramStart {
                call_id,
                code,
                timeout,
            } => {
                if let Some(&index) = call_index.get(call_id)
                    && let UiTimelineItem::Program {
                        code: program_code,
                        timeout: program_timeout,
                        ..
                    } = &mut timeline[index]
                {
                    *program_code = code.clone();
                    *program_timeout = *timeout;
                }
            }
            SessionEvent::ProgramOutput {
                call_id,
                stream,
                text,
            } => {
                if let Some(&index) = call_index.get(call_id)
                    && let UiTimelineItem::Program { output, .. } = &mut timeline[index]
                {
                    output.push(UiProgramOutput {
                        seq,
                        stream: *stream,
                        text: text.clone(),
                    });
                }
            }
            SessionEvent::ProgramEnd {
                call_id,
                outcome,
                duration,
            } => {
                if let Some(&index) = call_index.get(call_id)
                    && let UiTimelineItem::Program {
                        outcome: program_outcome,
                        duration: program_duration,
                        ..
                    } = &mut timeline[index]
                {
                    *program_outcome = Some(outcome.clone());
                    *program_duration = Some(*duration);
                }
            }
            SessionEvent::ToolResult {
                call_id,
                outcome,
                duration,
            } => {
                if let Some(&index) = call_index.get(call_id) {
                    let result = UiToolResult {
                        seq,
                        outcome: outcome.clone(),
                        duration: *duration,
                    };
                    match &mut timeline[index] {
                        UiTimelineItem::Program { result: slot, .. }
                        | UiTimelineItem::HostTool { result: slot, .. } => {
                            *slot = Some(result);
                        }
                        _ => {}
                    }
                }
            }
            SessionEvent::ApprovalRequested {
                approval_id,
                call_id,
                call,
                grant_key,
                reason,
            } => {
                let index = timeline.len();
                timeline.push(UiTimelineItem::Approval {
                    seq,
                    approval_id: *approval_id,
                    call_id: call_id.clone(),
                    call: call.clone(),
                    grant_key: grant_key.clone(),
                    reason: reason.clone(),
                    decision: None,
                });
                approval_index.insert(*approval_id, index);
                pending_approvals.push(UiApprovalCard {
                    approval_id: *approval_id,
                    call_id: call_id.clone(),
                    call: call.clone(),
                    grant_key: grant_key.clone(),
                    reason: reason.clone(),
                    requested_seq: seq,
                });
            }
            SessionEvent::ApprovalDecided {
                approval_id,
                decision,
                decided_by,
            } => {
                if let Some(&index) = approval_index.get(approval_id)
                    && let UiTimelineItem::Approval { decision: slot, .. } = &mut timeline[index]
                {
                    *slot = Some(UiApprovalDecision {
                        decision: *decision,
                        decided_by: *decided_by,
                    });
                }
                pending_approvals.retain(|card| card.approval_id != *approval_id);
            }
            SessionEvent::CompactionStart {
                compaction_id,
                trigger,
            } => {
                let index = timeline.len();
                timeline.push(UiTimelineItem::Compaction(UiCompactionCard {
                    compaction_id: *compaction_id,
                    trigger: *trigger,
                    status: UiCompactionStatus::Unclosed,
                    start_seq: seq,
                    end_seq: None,
                    prunes: Vec::new(),
                    summaries: Vec::new(),
                }));
                compaction_index.insert(*compaction_id, index);
                open_compactions.push(*compaction_id);
            }
            SessionEvent::CompactionPrune {
                compaction_id,
                target_seq,
                action,
            } => {
                if let Some(&index) = compaction_index.get(compaction_id)
                    && let UiTimelineItem::Compaction(card) = &mut timeline[index]
                {
                    card.prunes.push(UiCompactionPrune {
                        seq,
                        target_seq: *target_seq,
                        action: action.clone(),
                    });
                }
            }
            SessionEvent::CompactionSummary {
                compaction_id,
                block_range,
                anchor_seq,
                shadowed_seqs,
                text,
                chars,
                chars_freed,
                model,
            } => {
                if let Some(&index) = compaction_index.get(compaction_id)
                    && let UiTimelineItem::Compaction(card) = &mut timeline[index]
                {
                    card.summaries.push(UiCompactionSummary {
                        seq,
                        block_range: *block_range,
                        anchor_seq: *anchor_seq,
                        shadowed_seqs: shadowed_seqs.clone(),
                        text: text.clone(),
                        chars: *chars,
                        chars_freed: *chars_freed,
                        model: model.clone(),
                        active: active_summary_events.contains(&seq),
                        tag: summary_tag(*block_range),
                    });
                }
            }
            SessionEvent::CompactionEnd {
                compaction_id,
                status,
            } => {
                if let Some(&index) = compaction_index.get(compaction_id)
                    && let UiTimelineItem::Compaction(card) = &mut timeline[index]
                {
                    card.status = match status {
                        CompactionStatus::Ok => UiCompactionStatus::Committed,
                        CompactionStatus::Failed { error } => UiCompactionStatus::Failed {
                            error: error.clone(),
                        },
                        CompactionStatus::Cancelled => UiCompactionStatus::Cancelled,
                    };
                    card.end_seq = Some(seq);
                }
                open_compactions.retain(|id| id != compaction_id);
            }
            SessionEvent::CompactionReminder {
                tier,
                input_tokens,
                effective_input_tokens,
                compactable,
                summaries,
                ..
            } => {
                timeline.push(UiTimelineItem::Reminder {
                    seq,
                    tier: *tier,
                    input_tokens: *input_tokens,
                    effective_input_tokens: *effective_input_tokens,
                    compactable: *compactable,
                    summaries: *summaries,
                });
            }
            SessionEvent::RuntimeReset { reason } => {
                timeline.push(UiTimelineItem::RuntimeReset {
                    seq,
                    reason: *reason,
                    shadowed: compaction.shadowed_seqs.contains(&seq),
                });
            }
            SessionEvent::RequestRetry {
                request_id,
                attempt,
                max_attempts,
                delay,
                error,
            } => {
                timeline.push(UiTimelineItem::Retry {
                    seq,
                    request_id: *request_id,
                    attempt: *attempt,
                    max_attempts: *max_attempts,
                    delay: *delay,
                    error: error.clone(),
                });
                retry_status = Some(UiStatus::Retrying {
                    request_id: *request_id,
                    attempt: *attempt,
                    max_attempts: *max_attempts,
                    delay: *delay,
                });
            }
            SessionEvent::RequestAttempt { .. }
            | SessionEvent::RequestFailed { .. }
            | SessionEvent::Usage { .. }
            | SessionEvent::RequestHeader { .. }
            | SessionEvent::ResponseChain { .. } => {
                retry_status = None;
                if let SessionEvent::RequestFailed {
                    request_id,
                    turn_id,
                    step_id,
                    attempts,
                    error,
                    ..
                } = &env.event
                {
                    timeline.push(UiTimelineItem::RequestFailure {
                        seq,
                        request_id: *request_id,
                        turn_id: *turn_id,
                        step_id: *step_id,
                        attempts: *attempts,
                        error: error.clone(),
                    });
                }
            }
            SessionEvent::Diagnostic(diagnostic) => {
                timeline.push(UiTimelineItem::Diagnostic {
                    seq,
                    diagnostic: diagnostic.clone(),
                });
            }
            _ => {}
        }
    }

    let mut failed_compactions: Vec<CompactionId> = Vec::new();
    for item in &timeline {
        if let UiTimelineItem::Compaction(card) = item {
            match card.status {
                UiCompactionStatus::Failed { .. } | UiCompactionStatus::Unclosed => {
                    failed_compactions.push(card.compaction_id);
                }
                UiCompactionStatus::Committed | UiCompactionStatus::Cancelled => {}
            }
        }
    }

    let status = if let Some(compaction_id) = open_compactions.last() {
        UiStatus::Compacting {
            compaction_id: *compaction_id,
        }
    } else if let Some(retrying) = retry_status {
        retrying
    } else if let Some(turn_id) = open_turn {
        UiStatus::TurnActive { turn_id }
    } else {
        UiStatus::Idle
    };

    let context = UiContextMeter {
        last_input_tokens: history.last_input_tokens,
        last_cached_input_tokens: history.last_cached_input_tokens,
        protected_user_seq: history.protected_user_seq,
        compactable: history.compactable_aggregate(),
        summaries: history.summary_aggregate(),
        images: history.images,
        active_reminder_tier: history.active_reminder_tier,
        chain_tip: history.chain_tip.clone(),
        chain_reset_needed: history.chain_reset_needed,
    };

    UiProjection {
        system_prompt,
        instructions,
        timeline,
        pending_approvals,
        context,
        status,
        active_turn: open_turn,
        open_compactions,
        failed_compactions,
        protected_user_seq: protected,
    }
}

// ---------------------------------------------------------------------------
// Sidebar session summary (line-1 header + tail scan)
// ---------------------------------------------------------------------------

/// Which participant produced the last visible message preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummaryMessageRole {
    /// A user message.
    User,
    /// An assistant message.
    Assistant,
}

/// Bounded preview of the last user or assistant message in a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummaryMessage {
    /// Event sequence number of the message.
    pub seq: Seq,
    /// Timestamp of the message event.
    pub ts: jiff::Timestamp,
    /// Which participant produced the message.
    pub role: SummaryMessageRole,
    /// One-line, bounded preview text.
    pub preview: String,
}

/// Sidebar metadata derived from the line-1 header and a tail scan of the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    /// The host-generated session identifier from the header.
    pub session_id: harutal_core::ids::SessionId,
    /// The session workspace root from the header.
    pub workspace: PathBuf,
    /// The session creation timestamp from the header.
    pub created_at: jiff::Timestamp,
    /// The app version that created the session.
    pub app_version: String,
    /// Timestamp of the last valid event, or the creation timestamp when there are no events.
    pub updated_at: jiff::Timestamp,
    /// Sequence number of the last valid event, if any.
    pub last_seq: Option<Seq>,
    /// The last user or assistant message, if any.
    pub last_message: Option<SessionSummaryMessage>,
    /// The latest user-supplied session title, when one is set.
    pub title: Option<String>,
    /// Whether the log has an open turn without `turn/end`.
    pub running: bool,
}

/// Reads sidebar metadata for a session from line 1 and a tail scan of the log.
///
/// The scan never writes the log. Trailing malformed bytes are tolerated (they are crash
/// artifacts); if the tail does not contain the last message or turn state, the reader falls
/// back to a full scan of the valid prefix.
///
/// # Errors
///
/// Returns a store error when the log cannot be opened or line 1 is not a valid header.
pub fn read_session_summary(log: &JsonlLog) -> Result<SessionSummary, StoreError> {
    let header = log.read_header()?;
    let (tail_events, tail_truncated) = read_tail_events(log.path(), header.checksum().is_some())?;
    let mut updated_at = header.created_at;
    let mut last_seq: Option<Seq> = None;
    let mut last_message: Option<SessionSummaryMessage> = None;
    let mut turn_state: Option<bool> = None;
    let title_cache =
        SessionDir::new(log.path().parent().unwrap_or_else(|| Path::new("."))).read_title()?;
    let has_title_cache = title_cache.is_some();
    let mut title = title_cache.and_then(|raw| {
        let trimmed = raw.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    });
    for env in &tail_events {
        updated_at = env.ts;
        last_seq = Some(env.seq);
        match &env.event {
            SessionEvent::UserMessage { content, .. } => {
                last_message = Some(SessionSummaryMessage {
                    seq: env.seq,
                    ts: env.ts,
                    role: SummaryMessageRole::User,
                    preview: user_preview(content),
                });
            }
            SessionEvent::AssistantMessage { content, .. } => {
                last_message = Some(SessionSummaryMessage {
                    seq: env.seq,
                    ts: env.ts,
                    role: SummaryMessageRole::Assistant,
                    preview: assistant_preview(content),
                });
            }
            SessionEvent::TurnStart { .. } => turn_state = Some(true),
            SessionEvent::TurnEnd { .. } => turn_state = Some(false),
            SessionEvent::SessionRenamed { title: event_title } if !has_title_cache => {
                let trimmed = event_title.trim();
                title = (!trimmed.is_empty()).then(|| trimmed.to_owned());
            }
            _ => {}
        }
    }
    if tail_truncated
        && (turn_state.is_none() || last_message.is_none())
        && let Ok(prefix) = log.scan()
    {
        for env in &prefix.events {
            match &env.event {
                SessionEvent::UserMessage { content, .. } => {
                    last_message = Some(SessionSummaryMessage {
                        seq: env.seq,
                        ts: env.ts,
                        role: SummaryMessageRole::User,
                        preview: user_preview(content),
                    });
                }
                SessionEvent::AssistantMessage { content, .. } => {
                    last_message = Some(SessionSummaryMessage {
                        seq: env.seq,
                        ts: env.ts,
                        role: SummaryMessageRole::Assistant,
                        preview: assistant_preview(content),
                    });
                }
                SessionEvent::TurnStart { .. } => {
                    turn_state = Some(true);
                }
                SessionEvent::TurnEnd { .. } => {
                    turn_state = Some(false);
                }
                SessionEvent::SessionRenamed { title: event_title } if !has_title_cache => {
                    let trimmed = event_title.trim();
                    title = (!trimmed.is_empty()).then(|| trimmed.to_owned());
                }
                _ => {}
            }
        }
        if let Some(last) = prefix.events.last() {
            updated_at = last.ts;
            last_seq = Some(last.seq);
        }
    }
    Ok(SessionSummary {
        session_id: header.session_id,
        workspace: header.workspace,
        created_at: header.created_at,
        app_version: header.app_version,
        updated_at,
        last_seq,
        last_message,
        title,
        running: turn_state.unwrap_or(false),
    })
}

fn read_tail_events(
    path: &Path,
    require_checksum: bool,
) -> Result<(Vec<EventEnvelope>, bool), StoreError> {
    let mut file = File::open(path).map_err(|source| StoreError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let length = file
        .metadata()
        .map_err(|source| StoreError::Io {
            path: path.to_path_buf(),
            source,
        })?
        .len();
    let tail_len = length.min(SIDEBAR_TAIL_SCAN_BYTES);
    let start = length - tail_len;
    file.seek(SeekFrom::Start(start))
        .map_err(|source| StoreError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    let mut bytes = vec![0u8; usize::try_from(tail_len).unwrap_or(0)];
    file.read_exact(&mut bytes)
        .map_err(|source| StoreError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    let mut events = Vec::new();
    let mut lines: Vec<&[u8]> = bytes.split(|byte| *byte == b'\n').collect();
    // A tail that starts mid-file begins with a partial line; drop it.
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    // The final piece is either empty (file ends with newline) or an unterminated trailing
    // fragment; both are ignored as event lines.
    if lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Ok(env) = crate::jsonl::parse_event_line(line, require_checksum) {
            events.push(env);
        }
    }
    Ok((events, start > 0))
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn bound_preview(text: &str) -> String {
    let collapsed = collapse_whitespace(text);
    if collapsed.chars().count() <= SIDEBAR_PREVIEW_CHARS {
        return collapsed;
    }
    let mut out: String = collapsed.chars().take(SIDEBAR_PREVIEW_CHARS).collect();
    out.push('…');
    out
}

fn user_preview(content: &[UserContentPart]) -> String {
    let mut text = String::new();
    let mut images = 0usize;
    for part in content {
        match part {
            UserContentPart::Text { text: part_text } => {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(part_text);
            }
            UserContentPart::Image(_) => images += 1,
        }
    }
    if text.trim().is_empty() && images > 0 {
        return format!("[{images} image(s)]");
    }
    if images > 0 {
        text.push_str(&format!(" [{images} image(s)]"));
    }
    bound_preview(&text)
}

fn assistant_preview(content: &[AssistantPart]) -> String {
    let mut text = String::new();
    for part in content {
        if let AssistantPart::Text { text: part_text } = part {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(part_text);
        }
    }
    if text.trim().is_empty() {
        return "[reasoning]".to_owned();
    }
    bound_preview(&text)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use harutal_core::content::OpaqueProviderPayload;
    use harutal_core::error::DiagnosticWarning;
    use harutal_core::events::{
        ChainResetReason, CompactionStatus, CompactionTrigger, SessionHeader, TurnEndReason,
    };
    use harutal_core::ids::BaseUrl;
    use harutal_core::llm::{ProviderErrorKind, ResponsesRequestState};
    use harutal_core::policy::ApprovalDecision;
    use serde_json::json;

    use super::*;
    use crate::fs::SessionDir;

    const TS: &str = "2026-01-02T03:04:05.006Z";
    const SESSION_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11";
    const TURN_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c12";
    const TURN2_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c22";
    const STEP_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c13";
    const STEP2_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c23";
    const REQUEST_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c14";
    const APPROVAL_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c15";
    const COMPACTION_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c16";
    const COMPACTION2_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c26";
    const CHAIN_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c17";

    fn ts() -> jiff::Timestamp {
        TS.parse().unwrap()
    }

    fn session_id() -> harutal_core::ids::SessionId {
        SESSION_ID.parse().unwrap()
    }

    fn turn_id() -> TurnId {
        TURN_ID.parse().unwrap()
    }

    fn turn2_id() -> TurnId {
        TURN2_ID.parse().unwrap()
    }

    fn step_id() -> StepId {
        STEP_ID.parse().unwrap()
    }

    fn step2_id() -> StepId {
        STEP2_ID.parse().unwrap()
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

    fn compaction2_id() -> CompactionId {
        COMPACTION2_ID.parse().unwrap()
    }

    fn chain_id() -> ChainId {
        CHAIN_ID.parse().unwrap()
    }

    fn call_id(value: &str) -> CallId {
        CallId::try_new(value.to_owned()).unwrap()
    }

    fn response_id(value: &str) -> ResponseId {
        ResponseId::try_new(value.to_owned()).unwrap()
    }

    fn provider_id() -> ProviderId {
        ProviderId::try_new("deepseek".to_owned()).unwrap()
    }

    fn model_id() -> ModelId {
        ModelId::try_new("deepseek-v4".to_owned()).unwrap()
    }

    fn origin() -> OriginIdentity {
        OriginIdentity {
            provider: provider_id(),
            base_url: BaseUrl::parse("https://api.deepseek.com/v1").unwrap(),
            model: model_id(),
            api: ApiProtocol::Responses,
            prompt_sha256: Sha256Digest::from_array([0xab; 32]),
            sdk_sha256: Sha256Digest::from_array([0xcd; 32]),
        }
    }

    fn provider_item() -> ProviderItem {
        ProviderItem {
            origin: origin(),
            payload: OpaqueProviderPayload::from(json!({"type": "reasoning", "id": "r1"})),
        }
    }

    struct LogBuilder {
        events: Vec<SessionEvent>,
    }

    impl LogBuilder {
        fn new() -> Self {
            Self { events: Vec::new() }
        }

        fn push(&mut self, event: SessionEvent) -> Seq {
            let seq = Seq(self.events.len() as u64);
            self.events.push(event);
            seq
        }

        fn envelopes(&self) -> Vec<EventEnvelope> {
            self.events
                .iter()
                .enumerate()
                .map(|(index, event)| EventEnvelope::new(Seq(index as u64), ts(), event.clone()))
                .collect()
        }
    }

    fn user_message(turn_id: TurnId, text: &str) -> SessionEvent {
        SessionEvent::UserMessage {
            turn_id,
            content: vec![UserContentPart::Text {
                text: text.to_owned(),
            }],
        }
    }

    fn assistant_message(
        turn_id: TurnId,
        step_id: StepId,
        text: &str,
        items: Vec<ProviderItem>,
    ) -> SessionEvent {
        SessionEvent::AssistantMessage {
            turn_id,
            step_id,
            content: vec![AssistantPart::Text {
                text: text.to_owned(),
            }],
            provider_items: items,
            finish_reason: None,
        }
    }

    fn run_code_call(call: &str, turn_id: TurnId, step_id: StepId, code: &str) -> SessionEvent {
        SessionEvent::ToolCall {
            call_id: call_id(call),
            turn_id,
            step_id,
            payload: ToolCallPayload::RunCode(harutal_core::tools::RunCodeArgs {
                code: code.to_owned(),
                timeout: None,
            }),
        }
    }

    fn tool_result_ok(call: &str, text: &str) -> SessionEvent {
        SessionEvent::ToolResult {
            call_id: call_id(call),
            outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                text: text.to_owned(),
            }),
            duration: Duration::ZERO,
        }
    }

    fn tool_result_err(call: &str, error: ToolError) -> SessionEvent {
        SessionEvent::ToolResult {
            call_id: call_id(call),
            outcome: ToolOutcome::Err(error),
            duration: Duration::ZERO,
        }
    }

    fn block_completed(
        block_id: u64,
        first: Seq,
        last: Seq,
        tool_results: u32,
        preview: &str,
    ) -> SessionEvent {
        SessionEvent::BlockCompleted {
            block_id: BlockId::new(block_id),
            first_seq: first,
            last_seq: last,
            chars: 0,
            tool_results,
            tools: BTreeMap::new(),
            preview: preview.to_owned(),
        }
    }

    fn compaction_start(id: CompactionId, trigger: CompactionTrigger) -> SessionEvent {
        SessionEvent::CompactionStart {
            compaction_id: id,
            trigger,
        }
    }

    fn compaction_end(id: CompactionId, status: CompactionStatus) -> SessionEvent {
        SessionEvent::CompactionEnd {
            compaction_id: id,
            status,
        }
    }

    fn summary_event(
        id: CompactionId,
        from: u64,
        to: u64,
        anchor: Seq,
        shadowed: Vec<Seq>,
        text: &str,
    ) -> SessionEvent {
        SessionEvent::CompactionSummary {
            compaction_id: id,
            block_range: BlockRange {
                from: BlockId::new(from),
                to: BlockId::new(to),
            },
            anchor_seq: anchor,
            shadowed_seqs: shadowed,
            text: text.to_owned(),
            chars: text.chars().count() as u64,
            chars_freed: None,
            model: None,
        }
    }

    fn prune_event(
        id: CompactionId,
        target: Seq,
        block_id: u64,
        replacement: &str,
    ) -> SessionEvent {
        SessionEvent::CompactionPrune {
            compaction_id: id,
            target_seq: target,
            action: PruneAction::ToolResultsDropped {
                block_id: BlockId::new(block_id),
                replacement_text: replacement.to_owned(),
            },
        }
    }

    #[test]
    fn truncation_respects_cap_lines_and_utf8() {
        assert_eq!(truncate_tool_result("short"), "short");
        let mut text = String::new();
        for index in 0..5000 {
            text.push_str(&format!("line {index} with some payload\n"));
        }
        let truncated = truncate_tool_result(&text);
        assert!(truncated.len() <= MODEL_VISIBLE_TOOL_RESULT_CAP_BYTES);
        assert!(truncated.contains("[truncated:"));
        assert!(truncated.ends_with("line 4999 with some payload\n"));
        let marker = truncated.find("[truncated:").unwrap();
        assert!(truncated[..marker].ends_with('\n'));
        assert!(truncated[marker..].contains("lines /"));
        let giant = "é".repeat(MODEL_VISIBLE_TOOL_RESULT_CAP_BYTES);
        let truncated = truncate_tool_result(&giant);
        assert!(truncated.len() <= MODEL_VISIBLE_TOOL_RESULT_CAP_BYTES);
        assert!(truncated.contains("[truncated:"));
        assert!(truncated.chars().all(|ch| ch == 'é' || ch.is_ascii()));
    }

    #[test]
    fn footer_follows_truncation_and_only_last_outer_result_gets_it() {
        let mut log = LogBuilder::new();
        log.push(user_message(turn_id(), "hello"));
        let assistant_seq = log.push(assistant_message(
            turn_id(),
            step_id(),
            "working",
            Vec::new(),
        ));
        log.push(run_code_call("call_1", turn_id(), step_id(), "print('a')"));
        log.push(run_code_call("call_2", turn_id(), step_id(), "print('b')"));
        log.push(tool_result_ok("call_1", "small result"));
        let big = "x".repeat(MODEL_VISIBLE_TOOL_RESULT_CAP_BYTES + 2048);
        let last_result = log.push(tool_result_ok("call_2", &big));
        log.push(block_completed(0, assistant_seq, last_result, 2, "preview"));
        let events = log.envelopes();
        let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
        assert_eq!(history.items.len(), 4);
        let HistoryItem::Assistant { tool_calls, .. } = &history.items[1] else {
            panic!("expected assistant item");
        };
        assert_eq!(tool_calls.len(), 2);
        let HistoryItem::ToolResult { content: first, .. } = &history.items[2] else {
            panic!("expected first tool result");
        };
        assert_eq!(first, "small result");
        let HistoryItem::ToolResult {
            content: second, ..
        } = &history.items[3]
        else {
            panic!("expected second tool result");
        };
        assert!(second.ends_with("\n[block 0]"));
        assert!(second.contains("[truncated:"));
        let body = second.strip_suffix("\n[block 0]").unwrap();
        assert!(body.len() <= MODEL_VISIBLE_TOOL_RESULT_CAP_BYTES);
        let SessionEvent::ToolResult {
            outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { text }),
            ..
        } = &events[5].event
        else {
            panic!("expected original result event");
        };
        assert_eq!(text, &big);
        assert_eq!(history.live_blocks.len(), 1);
        assert_eq!(history.live_blocks[0].tool_results, 2);
        let expected_chars = projected_chars_of_item(&history.items[1])
            + projected_chars_of_item(&history.items[2])
            + projected_chars_of_item(&history.items[3]);
        assert_eq!(history.live_blocks[0].chars, expected_chars);
        assert_eq!(
            history.current_projected_chars,
            history
                .items
                .iter()
                .map(projected_chars_of_item)
                .sum::<u64>()
        );
    }

    #[test]
    fn provider_items_are_block_scoped_and_origin_filtered() {
        let mut log = LogBuilder::new();
        log.push(user_message(turn_id(), "turn one"));
        let b0_assistant = log.push(assistant_message(
            turn_id(),
            step_id(),
            "a0",
            vec![provider_item()],
        ));
        let b0_call = log.push(run_code_call("call_0", turn_id(), step_id(), "print(0)"));
        let b0_result = log.push(tool_result_ok("call_0", "r0"));
        let b0_block = log.push(block_completed(0, b0_assistant, b0_result, 1, "block 0"));
        let b1_assistant = log.push(assistant_message(
            turn_id(),
            step2_id(),
            "a1",
            vec![provider_item()],
        ));
        let _b1_call = log.push(run_code_call("call_1", turn_id(), step2_id(), "print(1)"));
        let b1_result = log.push(tool_result_ok("call_1", "r1"));
        let _b1_block = log.push(block_completed(1, b1_assistant, b1_result, 1, "block 1"));
        let summary_event_seq = log.push(compaction_start(
            compaction_id(),
            CompactionTrigger::ModelBlocks,
        ));
        let summary_seq = log.push(summary_event(
            compaction_id(),
            0,
            0,
            b0_assistant,
            vec![b0_assistant, b0_call, b0_result, b0_block],
            "sum b0",
        ));
        log.push(compaction_end(compaction_id(), CompactionStatus::Ok));
        let events = log.envelopes();
        let _ = summary_event_seq;
        let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
        let assistant_items: Vec<_> = history
            .items
            .iter()
            .filter_map(|item| match item {
                HistoryItem::Assistant { provider_items, .. } => Some(provider_items),
                _ => None,
            })
            .collect();
        assert_eq!(assistant_items.len(), 1);
        assert_eq!(assistant_items[0].len(), 1);
        assert_eq!(history.live_blocks.len(), 1);
        assert_eq!(history.live_blocks[0].block_id, BlockId::new(1));
        assert_eq!(history.live_summaries.len(), 1);
        assert_eq!(history.live_summaries[0].event_seq, summary_seq);
        let summary_item = history
            .items
            .iter()
            .find_map(|item| match item {
                HistoryItem::CompactedSummary { tag, .. } => Some(tag.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(summary_item, "[summary block 0]");

        let changed_origin = OriginIdentity {
            model: ModelId::try_new("other-model".to_owned()).unwrap(),
            ..origin()
        };
        let history =
            ProjectionEngine::derive_model_history(&events, &changed_origin, Some(turn_id()));
        for item in &history.items {
            if let HistoryItem::Assistant { provider_items, .. } = item {
                assert!(provider_items.is_empty());
            }
        }

        // A committed prune of b1's outer result drops b1's own provider items.
        let mut pruned_log = LogBuilder::new();
        pruned_log.events = log.events.clone();
        pruned_log.push(compaction_start(
            compaction2_id(),
            CompactionTrigger::ModelBlocks,
        ));
        pruned_log.push(prune_event(
            compaction2_id(),
            b1_result,
            1,
            "[block 1 · tool result dropped (call call_1, seq 7); use context.recall(block_id=\"b1\")]",
        ));
        pruned_log.push(compaction_end(compaction2_id(), CompactionStatus::Ok));
        let pruned_events = pruned_log.envelopes();
        let history =
            ProjectionEngine::derive_model_history(&pruned_events, &origin(), Some(turn_id()));
        let b1 = history
            .live_blocks
            .iter()
            .find(|block| block.block_id == BlockId::new(1))
            .unwrap();
        assert_eq!(b1.tool_results, 0);
        for item in &history.items {
            if let HistoryItem::Assistant { provider_items, .. } = item {
                assert!(provider_items.is_empty());
            }
        }
        let dropped = history
            .items
            .iter()
            .find_map(|item| match item {
                HistoryItem::ToolResult { content, .. }
                    if content.contains("tool result dropped") =>
                {
                    Some(content.clone())
                }
                _ => None,
            })
            .unwrap();
        assert!(dropped.contains("call_1"));
        assert!(!dropped.contains("[block 1]"));
    }

    #[test]
    fn crash_recovered_block_drops_provider_items() {
        let mut log = LogBuilder::new();
        log.push(user_message(turn_id(), "crash"));
        let assistant = log.push(assistant_message(
            turn_id(),
            step_id(),
            "partial",
            vec![provider_item()],
        ));
        let call = log.push(run_code_call("call_9", turn_id(), step_id(), "print(9)"));
        let result = log.push(tool_result_err("call_9", ToolError::Interrupted));
        log.push(block_completed(0, assistant, result, 1, "recovered"));
        log.push(SessionEvent::TurnEnd {
            turn_id: turn_id(),
            reason: TurnEndReason::Interrupted,
        });
        let events = log.envelopes();
        let _ = call;
        let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
        let assistant_item = history
            .items
            .iter()
            .find_map(|item| match item {
                HistoryItem::Assistant { provider_items, .. } => Some(provider_items),
                _ => None,
            })
            .unwrap();
        assert!(assistant_item.is_empty());
        let result_content = history
            .items
            .iter()
            .find_map(|item| match item {
                HistoryItem::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            })
            .unwrap();
        assert!(result_content.contains("INTERRUPTED"));
        assert!(result_content.ends_with("[block 0]"));
    }

    #[test]
    fn normal_completed_block_before_open_next_request_retains_provider_items() {
        let mut log = LogBuilder::new();
        log.push(SessionEvent::TurnStart { turn_id: turn_id() });
        log.push(user_message(turn_id(), "crash"));
        let assistant = log.push(assistant_message(
            turn_id(),
            step_id(),
            "partial",
            vec![provider_item()],
        ));
        log.push(run_code_call("call_9", turn_id(), step_id(), "print(9)"));
        let result = log.push(tool_result_ok("call_9", "ok"));
        log.push(block_completed(0, assistant, result, 1, "block 0"));
        // The crash happened during the next request: only its header was committed, and
        // recovery appends only `turn/end { interrupted }` (no synthesized block).
        log.push(SessionEvent::RequestHeader {
            request_id: request_id(),
            turn_id: turn_id(),
            step_id: step2_id(),
            origin: origin(),
            protocol: RequestProtocol::Responses {
                state: ResponsesRequestState::Stateless,
            },
            reasoning: None,
            prompt_cache_key: None,
        });
        let mut events = log.envelopes();
        events.push(EventEnvelope::new(
            Seq(events.len() as u64),
            ts(),
            SessionEvent::TurnEnd {
                turn_id: turn_id(),
                reason: TurnEndReason::Interrupted,
            },
        ));
        let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
        let assistant_item = history
            .items
            .iter()
            .find_map(|item| match item {
                HistoryItem::Assistant { provider_items, .. } => Some(provider_items),
                _ => None,
            })
            .unwrap();
        assert_eq!(assistant_item.len(), 1);
    }

    #[test]
    fn marked_crash_recovered_block_drops_provider_items() {
        let mut log = LogBuilder::new();
        log.push(user_message(turn_id(), "crash"));
        let assistant = log.push(assistant_message(
            turn_id(),
            step_id(),
            "partial",
            vec![provider_item()],
        ));
        log.push(run_code_call("call_9", turn_id(), step_id(), "print(9)"));
        let result = log.push(tool_result_ok("call_9", "ok"));
        log.push(block_completed(0, assistant, result, 1, "recovered"));
        log.push(SessionEvent::Diagnostic(SessionDiagnostic::Warning(
            DiagnosticWarning::CrashRecoveredBlock {
                block_id: BlockId::new(0),
            },
        )));
        log.push(SessionEvent::TurnEnd {
            turn_id: turn_id(),
            reason: TurnEndReason::Interrupted,
        });
        let events = log.envelopes();
        let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
        let assistant_item = history
            .items
            .iter()
            .find_map(|item| match item {
                HistoryItem::Assistant { provider_items, .. } => Some(provider_items),
                _ => None,
            })
            .unwrap();
        assert!(assistant_item.is_empty());
    }

    #[test]
    fn provider_item_drops_record_origin_mismatch_with_exact_count() {
        let mut log = LogBuilder::new();
        log.push(user_message(turn_id(), "hi"));
        let assistant = log.push(assistant_message(
            turn_id(),
            step_id(),
            "answer",
            vec![provider_item(), provider_item()],
        ));
        log.push(block_completed(0, assistant, assistant, 0, "answer"));
        let events = log.envelopes();

        let matching = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
        assert!(matching.provider_item_drops.is_empty());
        let assistant_items = matching
            .items
            .iter()
            .filter_map(|item| match item {
                HistoryItem::Assistant { provider_items, .. } => Some(provider_items.len()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(assistant_items, vec![2]);

        let changed_origin = OriginIdentity {
            model: ModelId::try_new("other-model".to_owned()).unwrap(),
            ..origin()
        };
        let mismatched =
            ProjectionEngine::derive_model_history(&events, &changed_origin, Some(turn_id()));
        assert_eq!(
            mismatched.provider_item_drops,
            vec![ProviderItemDrop {
                seq: assistant,
                reason: "origin_mismatch".to_owned(),
                count: 2,
            }]
        );
        for item in &mismatched.items {
            if let HistoryItem::Assistant { provider_items, .. } = item {
                assert!(provider_items.is_empty());
            }
        }
    }

    #[test]
    fn provider_item_drops_record_crash_recovered_and_altered_blocks() {
        let mut log = LogBuilder::new();
        log.push(user_message(turn_id(), "turn"));
        let b0_assistant = log.push(assistant_message(
            turn_id(),
            step_id(),
            "recovered",
            vec![provider_item(), provider_item()],
        ));
        log.push(run_code_call("call_0", turn_id(), step_id(), "print(0)"));
        let b0_result = log.push(tool_result_err("call_0", ToolError::Interrupted));
        log.push(block_completed(0, b0_assistant, b0_result, 1, "recovered"));

        let b1_assistant = log.push(assistant_message(
            turn_id(),
            step2_id(),
            "altered",
            vec![provider_item(), provider_item()],
        ));
        log.push(run_code_call("call_1", turn_id(), step2_id(), "print(1)"));
        let b1_result = log.push(tool_result_ok("call_1", "r1"));
        log.push(block_completed(1, b1_assistant, b1_result, 1, "altered"));

        log.push(compaction_start(
            compaction2_id(),
            CompactionTrigger::ModelBlocks,
        ));
        log.push(prune_event(
            compaction2_id(),
            b1_result,
            1,
            "[block 1 · tool result dropped]",
        ));
        log.push(compaction_end(compaction2_id(), CompactionStatus::Ok));

        let events = log.envelopes();
        let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
        assert_eq!(
            history.provider_item_drops,
            vec![
                ProviderItemDrop {
                    seq: b0_assistant,
                    reason: "crash_recovered".to_owned(),
                    count: 2,
                },
                ProviderItemDrop {
                    seq: b1_assistant,
                    reason: "altered".to_owned(),
                    count: 2,
                },
            ]
        );
        for item in &history.items {
            if let HistoryItem::Assistant { provider_items, .. } = item {
                assert!(provider_items.is_empty());
            }
        }
    }

    #[test]
    fn provider_item_drops_record_shadowed_block_and_match_delta() {
        let mut log = LogBuilder::new();
        log.push(user_message(turn_id(), "turn one"));
        let b0_assistant = log.push(assistant_message(
            turn_id(),
            step_id(),
            "a0",
            vec![provider_item(), provider_item()],
        ));
        let b0_call = log.push(run_code_call("call_0", turn_id(), step_id(), "print(0)"));
        let b0_result = log.push(tool_result_ok("call_0", "r0"));
        let b0_block = log.push(block_completed(0, b0_assistant, b0_result, 1, "block 0"));
        let b1_assistant = log.push(assistant_message(
            turn_id(),
            step2_id(),
            "a1",
            vec![provider_item()],
        ));
        log.push(run_code_call("call_1", turn_id(), step2_id(), "print(1)"));
        let b1_result = log.push(tool_result_ok("call_1", "r1"));
        log.push(block_completed(1, b1_assistant, b1_result, 1, "block 1"));
        log.push(compaction_start(
            compaction_id(),
            CompactionTrigger::ModelBlocks,
        ));
        log.push(summary_event(
            compaction_id(),
            0,
            0,
            b0_assistant,
            vec![b0_assistant, b0_call, b0_result, b0_block],
            "sum b0",
        ));
        let end_seq = log.push(compaction_end(compaction_id(), CompactionStatus::Ok));
        let events = log.envelopes();
        let full = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
        assert_eq!(
            full.provider_item_drops,
            vec![ProviderItemDrop {
                seq: b0_assistant,
                reason: "shadowed".to_owned(),
                count: 2,
            }]
        );
        let delta = ProjectionEngine::derive_model_history_delta(
            &events,
            &origin(),
            Some(turn_id()),
            end_seq,
        );
        assert_eq!(delta.provider_item_drops, full.provider_item_drops);
    }

    #[test]
    fn provider_item_drops_record_missing_block() {
        let mut log = LogBuilder::new();
        log.push(user_message(turn_id(), "tail"));
        let assistant = log.push(assistant_message(
            turn_id(),
            step_id(),
            "partial",
            vec![provider_item()],
        ));
        let events = log.envelopes();
        let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
        assert_eq!(
            history.provider_item_drops,
            vec![ProviderItemDrop {
                seq: assistant,
                reason: "block_missing".to_owned(),
                count: 1,
            }]
        );
    }

    #[test]
    fn shared_anchor_summaries_supersede_with_transitive_closure() {
        let mut log = LogBuilder::new();
        log.push(user_message(turn_id(), "turns"));
        let b0_assistant = log.push(assistant_message(turn_id(), step_id(), "a0", Vec::new()));
        let b0_call = log.push(run_code_call("call_0", turn_id(), step_id(), "print(0)"));
        let b0_result = log.push(tool_result_ok("call_0", "r0"));
        let b0_block = log.push(block_completed(0, b0_assistant, b0_result, 1, "block 0"));
        let b1_assistant = log.push(assistant_message(turn_id(), step2_id(), "a1", Vec::new()));
        let b1_call = log.push(run_code_call("call_1", turn_id(), step2_id(), "print(1)"));
        let b1_result = log.push(tool_result_ok("call_1", "r1"));
        let b1_block = log.push(block_completed(1, b1_assistant, b1_result, 1, "block 1"));
        let b2_assistant = log.push(assistant_message(
            turn2_id(),
            step2_id(),
            "final",
            Vec::new(),
        ));
        let b2_block = log.push(block_completed(2, b2_assistant, b2_assistant, 0, "block 2"));
        log.push(compaction_start(
            compaction_id(),
            CompactionTrigger::ModelBlocks,
        ));
        let s1 = log.push(summary_event(
            compaction_id(),
            0,
            0,
            b0_assistant,
            vec![b0_assistant, b0_call, b0_result, b0_block],
            "first summary",
        ));
        log.push(compaction_end(compaction_id(), CompactionStatus::Ok));
        log.push(compaction_start(
            compaction2_id(),
            CompactionTrigger::ModelBlocks,
        ));
        // The newer summary only names S1's event seq; closure must add S1's anchor and shadowed seqs.
        log.push(summary_event(
            compaction2_id(),
            0,
            1,
            b0_assistant,
            vec![s1, b1_assistant, b1_call, b1_result, b1_block],
            "merged summary",
        ));
        log.push(compaction_end(compaction2_id(), CompactionStatus::Ok));
        let events = log.envelopes();
        let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
        let summaries: Vec<_> = history
            .items
            .iter()
            .filter_map(|item| match item {
                HistoryItem::CompactedSummary { text, tag, .. } => {
                    Some((text.clone(), tag.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].0, "merged summary");
        assert_eq!(summaries[0].1, "[summary block 0–1]");
        assert_eq!(history.live_summaries.len(), 1);
        assert_eq!(history.live_blocks.len(), 1);
        assert_eq!(history.live_blocks[0].block_id, BlockId::new(2));
        assert_eq!(history.compactable_units.len(), 2);
        assert!(matches!(
            history.compactable_units[0],
            CompactableUnit::LiveSummary(_)
        ));
        assert!(matches!(
            history.compactable_units[1],
            CompactableUnit::LiveBlock(_)
        ));
        let _ = b2_block;
    }

    #[test]
    fn merging_summary_does_not_shadow_creating_block_outside_range() {
        let mut log = LogBuilder::new();
        log.push(user_message(turn_id(), "turns"));
        let b0_assistant = log.push(assistant_message(turn_id(), step_id(), "a0", Vec::new()));
        let b0_call = log.push(run_code_call("call_0", turn_id(), step_id(), "print(0)"));
        let b0_result = log.push(tool_result_ok("call_0", "r0"));
        log.push(block_completed(0, b0_assistant, b0_result, 1, "block 0"));
        let b1_assistant = log.push(assistant_message(turn_id(), step2_id(), "a1", Vec::new()));
        let b1_call = log.push(run_code_call("call_1", turn_id(), step2_id(), "print(1)"));
        let b1_result = log.push(tool_result_ok("call_1", "r1"));
        log.push(block_completed(1, b1_assistant, b1_result, 1, "block 1"));

        let step3: StepId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c33".parse().unwrap();
        let b2_assistant = log.push(assistant_message(
            turn_id(),
            step3,
            "compacting",
            Vec::new(),
        ));
        log.push(run_code_call("call_2", turn_id(), step3, "compact()"));
        log.push(compaction_start(
            compaction_id(),
            CompactionTrigger::ModelBlocks,
        ));
        let s1 = log.push(summary_event(
            compaction_id(),
            0,
            1,
            b0_assistant,
            vec![
                b0_assistant,
                b0_call,
                b0_result,
                b1_assistant,
                b1_call,
                b1_result,
            ],
            "first summary",
        ));
        log.push(compaction_end(compaction_id(), CompactionStatus::Ok));
        let b2_result = log.push(tool_result_ok("call_2", "B2-RESULT"));
        log.push(block_completed(2, b2_assistant, b2_result, 1, "block 2"));

        let step4: StepId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c43".parse().unwrap();
        let b3_assistant = log.push(assistant_message(turn_id(), step4, "merging", Vec::new()));
        log.push(run_code_call("call_3", turn_id(), step4, "merge()"));
        log.push(compaction_start(
            compaction2_id(),
            CompactionTrigger::ModelBlocks,
        ));
        // The merged summary names S1's own event seq, which lies inside b2's seq range.
        let s2 = log.push(summary_event(
            compaction2_id(),
            0,
            1,
            b0_assistant,
            vec![s1],
            "merged summary",
        ));
        log.push(compaction_end(compaction2_id(), CompactionStatus::Ok));
        let b3_result = log.push(tool_result_ok("call_3", "B3-RESULT"));
        log.push(block_completed(3, b3_assistant, b3_result, 1, "block 3"));

        let step5: StepId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c53".parse().unwrap();
        let compaction3: CompactionId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c36".parse().unwrap();
        let b4_assistant = log.push(assistant_message(
            turn_id(),
            step5,
            "merging again",
            Vec::new(),
        ));
        log.push(run_code_call("call_4", turn_id(), step5, "merge2()"));
        log.push(compaction_start(
            compaction3,
            CompactionTrigger::ModelBlocks,
        ));
        // The second merge names S2's event seq, inside b3's seq range.
        log.push(summary_event(
            compaction3,
            0,
            1,
            b0_assistant,
            vec![s2],
            "merged summary again",
        ));
        log.push(compaction_end(compaction3, CompactionStatus::Ok));
        let b4_result = log.push(tool_result_ok("call_4", "B4-RESULT"));
        log.push(block_completed(4, b4_assistant, b4_result, 1, "block 4"));

        let events = log.envelopes();
        let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
        let live_ids: Vec<BlockId> = history
            .live_blocks
            .iter()
            .map(|block| block.block_id)
            .collect();
        assert_eq!(
            live_ids,
            vec![BlockId::new(2), BlockId::new(3), BlockId::new(4)]
        );
        for marker in ["B2-RESULT", "B3-RESULT", "B4-RESULT"] {
            assert!(
                history.items.iter().any(|item| matches!(
                    item,
                    HistoryItem::ToolResult { content, .. } if content.starts_with(marker)
                )),
                "live block result {marker} stays projected"
            );
        }
        assert!(history.items.iter().any(|item| matches!(
            item,
            HistoryItem::Assistant { content, .. }
                if content.iter().any(|part| matches!(
                    part,
                    AssistantPart::Text { text } if text == "compacting"
                ))
        )));
    }

    #[test]
    fn instructions_replace_in_place_without_historical_replay() {
        let mut log = LogBuilder::new();
        log.push(SessionEvent::SystemMessage {
            text: "old system".to_owned(),
            sha256: Sha256Digest::from_array([1; 32]),
        });
        log.push(SessionEvent::InstructionsSnapshot {
            sha256: Sha256Digest::from_array([2; 32]),
            files: vec![PathBuf::from("AGENTS.md")],
            text: "old instructions".to_owned(),
        });
        log.push(user_message(turn_id(), "hello"));
        log.push(SessionEvent::SystemMessage {
            text: "new system".to_owned(),
            sha256: Sha256Digest::from_array([3; 32]),
        });
        log.push(SessionEvent::InstructionsSnapshot {
            sha256: Sha256Digest::from_array([4; 32]),
            files: vec![PathBuf::from("AGENTS.md"), PathBuf::from("AGENTS.local.md")],
            text: "new instructions".to_owned(),
        });
        let events = log.envelopes();
        let history = ProjectionEngine::derive_model_history(&events, &origin(), None);
        assert_eq!(history.system_prompt.as_deref(), Some("new system"));
        let snapshot = history.instructions_snapshot.as_ref().unwrap();
        assert_eq!(snapshot.text, "new instructions");
        assert_eq!(snapshot.files.len(), 2);
        assert_eq!(
            history.items[0],
            HistoryItem::ProjectInstructions {
                text: "new instructions".to_owned()
            }
        );
        assert_eq!(
            history
                .items
                .iter()
                .filter(|item| matches!(item, HistoryItem::ProjectInstructions { .. }))
                .count(),
            1
        );
        // A newest empty snapshot removes the project-instructions item.
        let mut empty_log = LogBuilder::new();
        empty_log.events = log.events.clone();
        empty_log.push(SessionEvent::InstructionsSnapshot {
            sha256: Sha256Digest::from_array([5; 32]),
            files: Vec::new(),
            text: String::new(),
        });
        let events = empty_log.envelopes();
        let history = ProjectionEngine::derive_model_history(&events, &origin(), None);
        assert_eq!(history.instructions_snapshot.as_ref().unwrap().text, "");
        assert!(
            history
                .items
                .iter()
                .all(|item| !matches!(item, HistoryItem::ProjectInstructions { .. }))
        );
    }

    #[test]
    fn compactable_partitions_reflect_prune_and_uncommitted_transactions_are_ignored() {
        let mut log = LogBuilder::new();
        log.push(user_message(turn_id(), "go"));
        let b0_assistant = log.push(assistant_message(turn_id(), step_id(), "a0", Vec::new()));
        let b0_call = log.push(run_code_call("call_0", turn_id(), step_id(), "print(0)"));
        let b0_result = log.push(tool_result_ok("call_0", "r0"));
        let b0_block = log.push(block_completed(0, b0_assistant, b0_result, 1, "block 0"));
        let b1_assistant = log.push(assistant_message(turn_id(), step2_id(), "a1", Vec::new()));
        let _b1_call = log.push(run_code_call("call_1", turn_id(), step2_id(), "print(1)"));
        let b1_result = log.push(tool_result_ok("call_1", "original result"));
        let b1_block = log.push(block_completed(1, b1_assistant, b1_result, 1, "block 1"));
        let b2_assistant = log.push(assistant_message(
            turn2_id(),
            step2_id(),
            "done",
            Vec::new(),
        ));
        log.push(block_completed(2, b2_assistant, b2_assistant, 0, "block 2"));
        log.push(compaction_start(
            compaction_id(),
            CompactionTrigger::ModelBlocks,
        ));
        log.push(summary_event(
            compaction_id(),
            0,
            0,
            b0_assistant,
            vec![b0_assistant, b0_call, b0_result, b0_block],
            "sum0",
        ));
        let placeholder = "[block 1 · tool result dropped (call call_1, seq 9); use context.recall(block_id=\"b1\")]";
        log.push(prune_event(compaction_id(), b1_result, 1, placeholder));
        log.push(compaction_end(compaction_id(), CompactionStatus::Ok));
        let events = log.envelopes();
        let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
        assert_eq!(history.live_blocks.len(), 2);
        assert_eq!(history.live_blocks[0].block_id, BlockId::new(1));
        assert_eq!(history.live_blocks[1].block_id, BlockId::new(2));
        assert_eq!(history.live_blocks[0].tool_results, 0);
        let expected_b1_chars = char_count("a1") + char_count("print(1)") + char_count(placeholder);
        assert_eq!(history.live_blocks[0].chars, expected_b1_chars);
        assert_eq!(history.live_summaries.len(), 1);
        assert_eq!(history.live_summaries[0].chars, char_count("sum0"));
        assert_eq!(history.compactable_units.len(), 3);
        assert!(matches!(
            history.compactable_units[0],
            CompactableUnit::LiveSummary(_)
        ));
        assert!(matches!(
            history.compactable_units[1],
            CompactableUnit::LiveBlock(_)
        ));
        assert!(matches!(
            history.compactable_units[2],
            CompactableUnit::LiveBlock(_)
        ));
        let aggregate = history.compactable_aggregate();
        assert_eq!(aggregate.count, 2);
        assert_eq!(aggregate.tool_results, 0);
        assert_eq!(aggregate.span.unwrap().from, BlockId::new(1));
        assert_eq!(aggregate.span.unwrap().to, BlockId::new(2));
        let _ = b1_block;

        // Unclosed transaction: prune/summary ignored entirely.
        let mut open_log = LogBuilder::new();
        open_log.events = log.events[..14].to_vec();
        open_log.push(compaction_start(
            compaction2_id(),
            CompactionTrigger::ModelBlocks,
        ));
        open_log.push(summary_event(
            compaction2_id(),
            0,
            0,
            b0_assistant,
            vec![b0_assistant, b0_call, b0_result, b0_block],
            "uncommitted",
        ));
        open_log.push(prune_event(compaction2_id(), b1_result, 1, "[dropped]"));
        let open_events = open_log.envelopes();
        let history =
            ProjectionEngine::derive_model_history(&open_events, &origin(), Some(turn_id()));
        assert_eq!(history.live_blocks.len(), 3);
        assert!(history.live_summaries.is_empty());
        let result_content = history.items.iter().find_map(|item| match item {
            HistoryItem::ToolResult { content, .. } if content.starts_with("original result") => {
                Some(())
            }
            _ => None,
        });
        assert!(result_content.is_some());

        // Failed transaction: same as unclosed.
        let mut failed_log = LogBuilder::new();
        failed_log.events = open_log.events.clone();
        failed_log.push(compaction_end(
            compaction2_id(),
            CompactionStatus::Failed {
                error: "boom".to_owned(),
            },
        ));
        let failed_events = failed_log.envelopes();
        let history =
            ProjectionEngine::derive_model_history(&failed_events, &origin(), Some(turn_id()));
        assert_eq!(history.live_blocks.len(), 3);
        assert!(history.live_summaries.is_empty());
    }

    #[test]
    fn exact_usage_clears_on_committed_compaction_and_measured_tokens_are_exact() {
        let mut log = LogBuilder::new();
        log.push(user_message(turn_id(), "start"));
        log.push(SessionEvent::Usage {
            request_id: request_id(),
            attempt: NonZeroU32::MIN,
            input_tokens: 100,
            output_tokens: 10,
            reasoning_tokens: None,
            cached_input_tokens: None,
        });
        let b0_assistant = log.push(assistant_message(turn_id(), step_id(), "a0", Vec::new()));
        let b0_call = log.push(run_code_call("call_0", turn_id(), step_id(), "print(0)"));
        let b0_result = log.push(tool_result_ok("call_0", "r0"));
        let b0_block = log.push(block_completed(0, b0_assistant, b0_result, 1, "block 0"));
        log.push(SessionEvent::Usage {
            request_id: request_id(),
            attempt: NonZeroU32::MIN,
            input_tokens: 150,
            output_tokens: 10,
            reasoning_tokens: None,
            cached_input_tokens: None,
        });
        let b1_assistant = log.push(assistant_message(turn_id(), step2_id(), "a1", Vec::new()));
        let b1_result = log.push(tool_result_ok("call_1", "r1"));
        log.push(block_completed(1, b1_assistant, b1_result, 1, "block 1"));
        log.push(SessionEvent::Usage {
            request_id: request_id(),
            attempt: NonZeroU32::MIN,
            input_tokens: 220,
            output_tokens: 10,
            reasoning_tokens: None,
            cached_input_tokens: None,
        });
        log.push(SessionEvent::CompactionReminder {
            tier: ReminderTier::Soft,
            message: "remember to compact".to_owned(),
            input_tokens: 220,
            effective_input_tokens: 869_952,
            images: ImageAggregate::default(),
            compactable: CompactableAggregate::default(),
            summaries: SummaryAggregate::default(),
        });
        let events = log.envelopes();
        let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
        assert_eq!(history.last_input_tokens, Some(220));
        assert_eq!(history.active_reminder_tier, Some(ReminderTier::Soft));
        let b0 = history
            .live_blocks
            .iter()
            .find(|block| block.block_id == BlockId::new(0))
            .unwrap();
        let b1 = history
            .live_blocks
            .iter()
            .find(|block| block.block_id == BlockId::new(1))
            .unwrap();
        assert_eq!(b0.measured_tokens, Some(50));
        assert_eq!(b1.measured_tokens, Some(70));

        // A committed compaction clears exact input tokens and the active reminder.
        let mut compacted = LogBuilder::new();
        compacted.events = log.events.clone();
        compacted.push(compaction_start(
            compaction_id(),
            CompactionTrigger::ModelBlocks,
        ));
        compacted.push(summary_event(
            compaction_id(),
            0,
            0,
            b0_assistant,
            vec![b0_assistant, b0_call, b0_result, b0_block],
            "sum0",
        ));
        compacted.push(compaction_end(compaction_id(), CompactionStatus::Ok));
        let compacted_events = compacted.envelopes();
        let history =
            ProjectionEngine::derive_model_history(&compacted_events, &origin(), Some(turn_id()));
        assert_eq!(history.last_input_tokens, None);
        assert_eq!(history.active_reminder_tier, None);
        assert_eq!(history.live_blocks.len(), 1);
        assert_eq!(history.live_blocks[0].block_id, BlockId::new(1));
        assert_eq!(history.live_blocks[0].measured_tokens, Some(70));
    }

    #[test]
    fn chain_tip_and_reset_reasons_are_derived_from_the_log() {
        let mut log = LogBuilder::new();
        log.push(user_message(turn_id(), "hi"));
        log.push(SessionEvent::RequestHeader {
            request_id: request_id(),
            turn_id: turn_id(),
            step_id: step_id(),
            origin: origin(),
            protocol: RequestProtocol::Responses {
                state: ResponsesRequestState::Stateless,
            },
            reasoning: None,
            prompt_cache_key: None,
        });
        log.push(SessionEvent::ResponseChain {
            chain_id: chain_id(),
            response_id: response_id("resp_1"),
            provider: provider_id(),
            model: model_id(),
            api: ApiProtocol::Responses,
            request_id: request_id(),
        });
        let events = log.envelopes();
        let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
        let tip = history.chain_tip.as_ref().unwrap();
        assert_eq!(tip.response_id, response_id("resp_1"));
        assert_eq!(history.chain_reset_needed, None);

        let changed_model = OriginIdentity {
            model: ModelId::try_new("other".to_owned()).unwrap(),
            ..origin()
        };
        let history =
            ProjectionEngine::derive_model_history(&events, &changed_model, Some(turn_id()));
        assert_eq!(
            history.chain_reset_needed,
            Some(ChainResetReason::ModelChange)
        );
        let changed_provider = OriginIdentity {
            base_url: BaseUrl::parse("https://other.example/v1").unwrap(),
            ..origin()
        };
        let history =
            ProjectionEngine::derive_model_history(&events, &changed_provider, Some(turn_id()));
        assert_eq!(
            history.chain_reset_needed,
            Some(ChainResetReason::ProviderChange)
        );
        let changed_prompt = OriginIdentity {
            prompt_sha256: Sha256Digest::from_array([9; 32]),
            ..origin()
        };
        let history =
            ProjectionEngine::derive_model_history(&events, &changed_prompt, Some(turn_id()));
        assert_eq!(
            history.chain_reset_needed,
            Some(ChainResetReason::SystemPromptChange)
        );
        let changed_sdk = OriginIdentity {
            sdk_sha256: Sha256Digest::from_array([8; 32]),
            ..origin()
        };
        let history =
            ProjectionEngine::derive_model_history(&events, &changed_sdk, Some(turn_id()));
        assert_eq!(
            history.chain_reset_needed,
            Some(ChainResetReason::ToolsChange)
        );
        let changed_api = OriginIdentity {
            api: ApiProtocol::ChatCompletions,
            ..origin()
        };
        let history =
            ProjectionEngine::derive_model_history(&events, &changed_api, Some(turn_id()));
        assert_eq!(
            history.chain_reset_needed,
            Some(ChainResetReason::ProtocolChange)
        );

        // Committed compaction after the chain tip resets the chain.
        let mut compacted = LogBuilder::new();
        compacted.events = log.events.clone();
        compacted.push(compaction_end(compaction_id(), CompactionStatus::Ok));
        let compacted_events = compacted.envelopes();
        let history =
            ProjectionEngine::derive_model_history(&compacted_events, &origin(), Some(turn_id()));
        assert_eq!(
            history.chain_reset_needed,
            Some(ChainResetReason::Compaction)
        );

        // A logged chain reset clears the tip and the pending reset.
        let mut reset = LogBuilder::new();
        reset.events = log.events.clone();
        reset.push(SessionEvent::ResponseChainReset {
            reason: ChainResetReason::ManualReset,
            previous_response_id: Some(response_id("resp_1")),
        });
        let reset_events = reset.envelopes();
        let history =
            ProjectionEngine::derive_model_history(&reset_events, &origin(), Some(turn_id()));
        assert!(history.chain_tip.is_none());
        assert_eq!(history.chain_reset_needed, None);

        // A protocol state change on a later request header resets the chain.
        let mut state_changed = LogBuilder::new();
        state_changed.events = log.events.clone();
        state_changed.push(SessionEvent::RequestHeader {
            request_id: "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c99".parse().unwrap(),
            turn_id: turn_id(),
            step_id: step_id(),
            origin: origin(),
            protocol: RequestProtocol::Responses {
                state: ResponsesRequestState::Stateful {
                    previous_response_id: None,
                },
            },
            reasoning: None,
            prompt_cache_key: None,
        });
        let state_events = state_changed.envelopes();
        let history =
            ProjectionEngine::derive_model_history(&state_events, &origin(), Some(turn_id()));
        assert_eq!(
            history.chain_reset_needed,
            Some(ChainResetReason::ResponseStateChange)
        );

        // A chain link without its request header is unusable.
        let mut orphan = LogBuilder::new();
        orphan.push(SessionEvent::ResponseChain {
            chain_id: chain_id(),
            response_id: response_id("resp_1"),
            provider: provider_id(),
            model: model_id(),
            api: ApiProtocol::Responses,
            request_id: request_id(),
        });
        let orphan_events = orphan.envelopes();
        let history =
            ProjectionEngine::derive_model_history(&orphan_events, &origin(), Some(turn_id()));
        assert_eq!(
            history.chain_reset_needed,
            Some(ChainResetReason::StateUnavailable)
        );
    }

    #[test]
    fn failed_or_cancelled_stateful_continuation_does_not_reset_chain() {
        let first_request: RequestId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c98".parse().unwrap();
        let second_request: RequestId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c99".parse().unwrap();
        let third_request: RequestId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c9a".parse().unwrap();
        let mut log = LogBuilder::new();
        log.push(user_message(turn_id(), "hi"));
        log.push(SessionEvent::RequestHeader {
            request_id: first_request,
            turn_id: turn_id(),
            step_id: step_id(),
            origin: origin(),
            protocol: RequestProtocol::Responses {
                state: ResponsesRequestState::Stateful {
                    previous_response_id: None,
                },
            },
            reasoning: None,
            prompt_cache_key: None,
        });
        log.push(SessionEvent::ResponseChain {
            chain_id: chain_id(),
            response_id: response_id("resp_1"),
            provider: provider_id(),
            model: model_id(),
            api: ApiProtocol::Responses,
            request_id: first_request,
        });
        // A failed/cancelled stateful continuation logs its request header (with a different
        // previous_response_id) and a failure, but never a ResponseChain. It must neither reset
        // the chain nor advance the tip.
        log.push(SessionEvent::RequestHeader {
            request_id: second_request,
            turn_id: turn_id(),
            step_id: step2_id(),
            origin: origin(),
            protocol: RequestProtocol::Responses {
                state: ResponsesRequestState::Stateful {
                    previous_response_id: Some(response_id("resp_1")),
                },
            },
            reasoning: None,
            prompt_cache_key: None,
        });
        log.push(SessionEvent::RequestFailed {
            request_id: second_request,
            turn_id: turn_id(),
            step_id: step2_id(),
            attempts: NonZeroU32::new(1).unwrap(),
            error: ProviderErrorSummary {
                kind: ProviderErrorKind::Cancelled,
                message: "cancelled".to_owned(),
                status_code: None,
                provider_request_id: None,
            },
        });
        let events = log.envelopes();
        let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
        assert_eq!(
            history.chain_tip.as_ref().unwrap().response_id,
            response_id("resp_1")
        );
        assert_eq!(history.chain_reset_needed, None);

        // Only a committed ResponseChain advances the tip.
        let mut advanced = LogBuilder::new();
        advanced.events = log.events.clone();
        advanced.push(SessionEvent::RequestHeader {
            request_id: third_request,
            turn_id: turn_id(),
            step_id: step2_id(),
            origin: origin(),
            protocol: RequestProtocol::Responses {
                state: ResponsesRequestState::Stateful {
                    previous_response_id: Some(response_id("resp_1")),
                },
            },
            reasoning: None,
            prompt_cache_key: None,
        });
        advanced.push(SessionEvent::ResponseChain {
            chain_id: chain_id(),
            response_id: response_id("resp_2"),
            provider: provider_id(),
            model: model_id(),
            api: ApiProtocol::Responses,
            request_id: third_request,
        });
        let advanced_events = advanced.envelopes();
        let history =
            ProjectionEngine::derive_model_history(&advanced_events, &origin(), Some(turn_id()));
        assert_eq!(
            history.chain_tip.as_ref().unwrap().response_id,
            response_id("resp_2")
        );
        assert_eq!(history.chain_reset_needed, None);
    }

    #[test]
    fn real_protocol_state_changes_still_reset_the_chain() {
        let first_request: RequestId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c98".parse().unwrap();
        let later_request: RequestId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c99".parse().unwrap();
        // A stateful chain followed by a stateless request header resets as a state change.
        let mut log = LogBuilder::new();
        log.push(user_message(turn_id(), "hi"));
        log.push(SessionEvent::RequestHeader {
            request_id: first_request,
            turn_id: turn_id(),
            step_id: step_id(),
            origin: origin(),
            protocol: RequestProtocol::Responses {
                state: ResponsesRequestState::Stateful {
                    previous_response_id: None,
                },
            },
            reasoning: None,
            prompt_cache_key: None,
        });
        log.push(SessionEvent::ResponseChain {
            chain_id: chain_id(),
            response_id: response_id("resp_1"),
            provider: provider_id(),
            model: model_id(),
            api: ApiProtocol::Responses,
            request_id: first_request,
        });
        log.push(SessionEvent::RequestHeader {
            request_id: later_request,
            turn_id: turn_id(),
            step_id: step2_id(),
            origin: origin(),
            protocol: RequestProtocol::Responses {
                state: ResponsesRequestState::Stateless,
            },
            reasoning: None,
            prompt_cache_key: None,
        });
        let events = log.envelopes();
        let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
        assert_eq!(
            history.chain_reset_needed,
            Some(ChainResetReason::ResponseStateChange)
        );
        // A Chat Completions chain followed by a Responses header resets as a protocol change.
        let mut chat = LogBuilder::new();
        chat.push(user_message(turn_id(), "hi"));
        let chat_origin = OriginIdentity {
            api: ApiProtocol::ChatCompletions,
            ..origin()
        };
        chat.push(SessionEvent::RequestHeader {
            request_id: first_request,
            turn_id: turn_id(),
            step_id: step_id(),
            origin: chat_origin,
            protocol: RequestProtocol::ChatCompletions,
            reasoning: None,
            prompt_cache_key: None,
        });
        chat.push(SessionEvent::ResponseChain {
            chain_id: chain_id(),
            response_id: response_id("resp_chat"),
            provider: provider_id(),
            model: model_id(),
            api: ApiProtocol::ChatCompletions,
            request_id: first_request,
        });
        chat.push(SessionEvent::RequestHeader {
            request_id: later_request,
            turn_id: turn_id(),
            step_id: step2_id(),
            origin: origin(),
            protocol: RequestProtocol::Responses {
                state: ResponsesRequestState::Stateless,
            },
            reasoning: None,
            prompt_cache_key: None,
        });
        let chat_events = chat.envelopes();
        let history =
            ProjectionEngine::derive_model_history(&chat_events, &origin(), Some(turn_id()));
        assert_eq!(
            history.chain_reset_needed,
            Some(ChainResetReason::ProtocolChange)
        );
        // Direct kind comparisons ignore only previous_response_id.
        assert_eq!(
            protocol_change_reason(
                &RequestProtocol::ChatCompletions,
                &RequestProtocol::Responses {
                    state: ResponsesRequestState::Stateless,
                },
            ),
            Some(ChainResetReason::ProtocolChange)
        );
        assert_eq!(
            protocol_change_reason(
                &RequestProtocol::Responses {
                    state: ResponsesRequestState::Stateless,
                },
                &RequestProtocol::Responses {
                    state: ResponsesRequestState::Stateful {
                        previous_response_id: Some(response_id("resp_1")),
                    },
                },
            ),
            Some(ChainResetReason::ResponseStateChange)
        );
        assert_eq!(
            protocol_change_reason(
                &RequestProtocol::Responses {
                    state: ResponsesRequestState::Stateful {
                        previous_response_id: None,
                    },
                },
                &RequestProtocol::Responses {
                    state: ResponsesRequestState::Stateful {
                        previous_response_id: Some(response_id("resp_2")),
                    },
                },
            ),
            None
        );
    }

    #[test]
    fn runtime_notices_attach_to_adjacent_tool_result_or_emit_in_place() {
        let mut log = LogBuilder::new();
        log.push(user_message(turn_id(), "go"));
        let assistant = log.push(assistant_message(turn_id(), step_id(), "a", Vec::new()));
        log.push(run_code_call("call_0", turn_id(), step_id(), "print(0)"));
        let result = log.push(tool_result_ok("call_0", "r0"));
        log.push(block_completed(0, assistant, result, 1, "block 0"));
        log.push(SessionEvent::RuntimeReset {
            reason: ResetReason::AppRestart,
        });
        let events = log.envelopes();
        let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
        let last = history.items.last().unwrap();
        let HistoryItem::ToolResult { suffix_notices, .. } = last else {
            panic!("expected trailing tool result");
        };
        assert_eq!(suffix_notices.len(), 1);
        assert!(suffix_notices[0].contains("app_restart"));
        assert!(
            history
                .items
                .iter()
                .all(|item| !matches!(item, HistoryItem::RuntimeNotice { .. }))
        );

        // A reset without an adjacent tool result is emitted as a runtime notice item.
        let mut in_place = LogBuilder::new();
        in_place.push(user_message(turn_id(), "go"));
        in_place.push(SessionEvent::RuntimeReset {
            reason: ResetReason::Timeout,
        });
        let events = in_place.envelopes();
        let history = ProjectionEngine::derive_model_history(&events, &origin(), None);
        assert!(history.items.iter().any(
            |item| matches!(item, HistoryItem::RuntimeNotice { text } if text.contains("timeout"))
        ));
    }

    #[test]
    fn ui_projection_exposes_timeline_approvals_compaction_and_context() {
        let mut log = LogBuilder::new();
        let turn = turn_id();
        log.push(SessionEvent::TurnStart { turn_id: turn });
        log.push(user_message(turn, "hello"));
        let assistant = log.push(assistant_message(turn, step_id(), "answer", Vec::new()));
        let call = call_id("call_1");
        log.push(SessionEvent::ToolCall {
            call_id: call.clone(),
            turn_id: turn,
            step_id: step_id(),
            payload: ToolCallPayload::RunCode(harutal_core::tools::RunCodeArgs {
                code: "print(1)".to_owned(),
                timeout: None,
            }),
        });
        log.push(SessionEvent::ProgramStart {
            call_id: call.clone(),
            code: "print(1)".to_owned(),
            timeout: Duration::from_secs(30),
        });
        log.push(SessionEvent::ProgramOutput {
            call_id: call.clone(),
            stream: OutputStream::Stdout,
            text: "1\n".to_owned(),
        });
        log.push(SessionEvent::ProgramEnd {
            call_id: call.clone(),
            outcome: ProgramOutcome::Ok { value: None },
            duration: Duration::from_millis(5),
        });
        let result = log.push(tool_result_ok("call_1", "ok"));
        log.push(block_completed(0, assistant, result, 1, "block 0"));
        log.push(SessionEvent::TurnEnd {
            turn_id: turn,
            reason: TurnEndReason::Complete,
        });
        log.push(SessionEvent::ApprovalRequested {
            approval_id: approval_id(),
            call_id: call_id("nested_1"),
            call: harutal_core::tools::HostToolCall::FsList(harutal_core::tools::FsListArgs {
                path: None,
            }),
            grant_key: SessionGrantKey::ShellExec {
                command: "ls".to_owned(),
                resolved_cwd: PathBuf::from("/workspace"),
            },
            reason: Some("list files".to_owned()),
        });
        log.push(SessionEvent::ApprovalDecided {
            approval_id: approval_id(),
            decision: ApprovalDecision::Once,
            decided_by: ApprovalActor::User,
        });
        log.push(compaction_start(
            compaction_id(),
            CompactionTrigger::ModelBlocks,
        ));
        log.push(summary_event(
            compaction_id(),
            0,
            0,
            assistant,
            vec![assistant, result],
            "sum",
        ));
        log.push(compaction_end(compaction_id(), CompactionStatus::Ok));
        log.push(SessionEvent::CompactionReminder {
            tier: ReminderTier::Hard,
            message: "compact".to_owned(),
            input_tokens: 500,
            effective_input_tokens: 869_952,
            images: ImageAggregate::default(),
            compactable: CompactableAggregate::default(),
            summaries: SummaryAggregate::default(),
        });
        log.push(SessionEvent::Diagnostic(SessionDiagnostic::Warning(
            DiagnosticWarning::ContextWindowBelowBaseline {
                context_window: 100_000,
                baseline: 1_000_000,
            },
        )));
        log.push(SessionEvent::RuntimeReset {
            reason: ResetReason::Stop,
        });
        let events = log.envelopes();
        let ui = ProjectionEngine::derive_ui_state(&events);
        assert!(ui.pending_approvals.is_empty());
        assert_eq!(ui.status, UiStatus::Idle);
        assert_eq!(ui.protected_user_seq, Some(Seq(1)));
        let program = ui
            .timeline
            .iter()
            .find_map(|item| match item {
                UiTimelineItem::Program {
                    output,
                    outcome,
                    result,
                    ..
                } => Some((output.len(), outcome.is_some(), result.is_some())),
                _ => None,
            })
            .unwrap();
        assert_eq!(program, (1, true, true));
        let approval = ui
            .timeline
            .iter()
            .find_map(|item| match item {
                UiTimelineItem::Approval { decision, .. } => Some(decision.is_some()),
                _ => None,
            })
            .unwrap();
        assert!(approval);
        let compaction = ui
            .timeline
            .iter()
            .find_map(|item| match item {
                UiTimelineItem::Compaction(card) => Some(card.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(compaction.status, UiCompactionStatus::Committed);
        assert_eq!(compaction.summaries.len(), 1);
        assert!(compaction.summaries[0].active);
        assert_eq!(compaction.summaries[0].tag, "[summary block 0]");
        assert!(ui.open_compactions.is_empty());
        assert!(ui.failed_compactions.is_empty());
        assert_eq!(ui.context.active_reminder_tier, Some(ReminderTier::Hard));
        assert_eq!(ui.context.summaries.count, 1);
        assert!(ui.timeline.iter().any(|item| matches!(
            item,
            UiTimelineItem::Reminder {
                tier: ReminderTier::Hard,
                ..
            }
        )));
        assert!(ui.timeline.iter().any(|item| matches!(
            item,
            UiTimelineItem::RuntimeReset {
                reason: ResetReason::Stop,
                ..
            }
        )));
        assert!(
            ui.timeline
                .iter()
                .any(|item| matches!(item, UiTimelineItem::Diagnostic { .. }))
        );
    }

    #[test]
    fn sidebar_summary_reads_header_tail_and_tolerates_trailing_corruption() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path());
        let log = JsonlLog::for_session(&dir);
        let header = SessionHeader::new(session_id(), ts(), PathBuf::from("/workspace"), "0.0.0");
        log.create(&header).unwrap();
        let mut events = LogBuilder::new();
        events.push(SessionEvent::TurnStart { turn_id: turn_id() });
        events.push(user_message(turn_id(), "hello\nworld"));
        events.push(assistant_message(
            turn_id(),
            step_id(),
            "the answer is 42",
            Vec::new(),
        ));
        log.append_batch(&events.envelopes()).unwrap();
        let summary = read_session_summary(&log).unwrap();
        assert_eq!(summary.session_id, session_id());
        assert_eq!(summary.workspace, PathBuf::from("/workspace"));
        assert_eq!(summary.updated_at, ts());
        assert_eq!(summary.last_seq, Some(Seq(2)));
        assert!(summary.running);
        let last = summary.last_message.unwrap();
        assert_eq!(last.role, SummaryMessageRole::Assistant);
        assert_eq!(last.preview, "the answer is 42");

        // Close the turn and append trailing crash garbage; the summary still reads cleanly.
        let mut closing = LogBuilder::new();
        closing.push(SessionEvent::TurnEnd {
            turn_id: turn_id(),
            reason: TurnEndReason::Complete,
        });
        let mut envelopes = closing.envelopes();
        for (index, envelope) in envelopes.iter_mut().enumerate() {
            envelope.seq = Seq(3 + index as u64);
        }
        log.append_batch(&envelopes).unwrap();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(log.path())
            .unwrap();
        use std::io::Write as _;
        file.write_all(b"{malformed trailing line").unwrap();
        let summary = read_session_summary(&log).unwrap();
        assert!(!summary.running);
        assert_eq!(summary.last_seq, Some(Seq(3)));
    }

    #[test]
    fn sidebar_summary_reads_renamed_title_event_and_title_cache() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path());
        let log = JsonlLog::for_session(&dir);
        let header = SessionHeader::new(session_id(), ts(), PathBuf::from("/workspace"), "0.0.0");
        log.create(&header).unwrap();
        let mut events = LogBuilder::new();
        events.push(SessionEvent::SessionRenamed {
            title: "First name".to_owned(),
        });
        events.push(SessionEvent::SessionRenamed {
            title: "Second name".to_owned(),
        });
        log.append_batch(&events.envelopes()).unwrap();
        let summary = read_session_summary(&log).unwrap();
        assert_eq!(summary.title.as_deref(), Some("Second name"));

        dir.write_title("Cached name").unwrap();
        let summary = read_session_summary(&log).unwrap();
        assert_eq!(summary.title.as_deref(), Some("Cached name"));

        dir.write_title("").unwrap();
        let summary = read_session_summary(&log).unwrap();
        assert_eq!(summary.title, None);
    }

    #[test]
    fn sidebar_summary_falls_back_for_long_logs_beyond_tail_window() {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path());
        let log = JsonlLog::for_session(&dir);
        let header = SessionHeader::new(session_id(), ts(), PathBuf::from("/workspace"), "0.0.0");
        log.create(&header).unwrap();
        let mut events = LogBuilder::new();
        events.push(SessionEvent::TurnStart { turn_id: turn_id() });
        events.push(user_message(turn_id(), "first prompt"));
        let big = "z".repeat(1500);
        for index in 0..300 {
            events.push(SessionEvent::ProgramOutput {
                call_id: call_id("call_big"),
                stream: OutputStream::Stdout,
                text: format!("{index}:{big}"),
            });
        }
        log.append_batch(&events.envelopes()).unwrap();
        let summary = read_session_summary(&log).unwrap();
        assert!(summary.running);
        let last = summary.last_message.unwrap();
        assert_eq!(last.role, SummaryMessageRole::User);
        assert_eq!(last.preview, "first prompt");
        assert_eq!(summary.last_seq, Some(Seq(301)));
    }

    #[test]
    fn replay_is_deterministic_and_empty_recovered_assistant_is_omitted() {
        use std::num::{NonZeroU32, NonZeroU64};

        use harutal_core::content::{ImageMediaType, ImageRef};

        let mut log = LogBuilder::new();
        log.push(user_message(turn_id(), "look"));
        let empty_assistant = log.push(SessionEvent::AssistantMessage {
            turn_id: turn_id(),
            step_id: step_id(),
            content: Vec::new(),
            provider_items: vec![provider_item()],
            finish_reason: None,
        });
        log.push(block_completed(
            0,
            empty_assistant,
            empty_assistant,
            0,
            "empty",
        ));
        let empty_with_call = log.push(SessionEvent::AssistantMessage {
            turn_id: turn_id(),
            step_id: step2_id(),
            content: Vec::new(),
            provider_items: Vec::new(),
            finish_reason: None,
        });
        log.push(run_code_call("call_1", turn_id(), step2_id(), "print(1)"));
        let call_result = log.push(tool_result_ok("call_1", "ok"));
        log.push(block_completed(1, empty_with_call, call_result, 1, "call"));
        let events = log.envelopes();
        let first = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
        let second = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
        assert_eq!(first, second);
        let assistants: Vec<_> = first
            .items
            .iter()
            .filter_map(|item| match item {
                HistoryItem::Assistant { tool_calls, .. } => Some(tool_calls.len()),
                _ => None,
            })
            .collect();
        // The empty content-less/call-less recovered assistant is omitted; the call-bearing one stays.
        assert_eq!(assistants, vec![1]);
        assert_eq!(first.live_blocks.len(), 2);
        assert_eq!(first.live_blocks[0].chars, 0);
        assert!(first.live_blocks[1].chars > 0);

        // ImagesDropped replaces user parts and updates the projected image aggregate.
        let image = UserContentPart::Image(ImageRef {
            sha256: Sha256Digest::from_array([7; 32]),
            media_type: ImageMediaType::Png,
            bytes: NonZeroU64::new(100).unwrap(),
            width: NonZeroU32::new(10).unwrap(),
            height: NonZeroU32::new(10).unwrap(),
            name: None,
        });
        let mut image_log = LogBuilder::new();
        image_log.push(SessionEvent::UserMessage {
            turn_id: turn_id(),
            content: vec![
                UserContentPart::Text {
                    text: "see".to_owned(),
                },
                image,
            ],
        });
        let events = image_log.envelopes();
        let history = ProjectionEngine::derive_model_history(&events, &origin(), None);
        assert_eq!(history.images.count, 1);
        assert_eq!(history.images.bytes, 100);
        image_log.push(compaction_start(
            compaction_id(),
            CompactionTrigger::ModelBlocks,
        ));
        image_log.push(SessionEvent::CompactionPrune {
            compaction_id: compaction_id(),
            target_seq: Seq(0),
            action: PruneAction::ImagesDropped {
                replacement: vec![UserContentPart::Text {
                    text: "[image omitted]".to_owned(),
                }],
            },
        });
        image_log.push(compaction_end(compaction_id(), CompactionStatus::Ok));
        let events = image_log.envelopes();
        let history = ProjectionEngine::derive_model_history(&events, &origin(), None);
        assert_eq!(history.images.count, 0);
        assert_eq!(history.images.bytes, 0);
        assert_eq!(
            history.items[0],
            HistoryItem::User {
                content: vec![UserContentPart::Text {
                    text: "[image omitted]".to_owned(),
                }]
            }
        );
    }

    #[test]
    fn delta_projection_emits_tool_result_after_chain_from_full_indices() {
        let mut log = LogBuilder::new();
        log.push(user_message(turn_id(), "hi"));
        log.push(assistant_message(turn_id(), step_id(), "", Vec::new()));
        log.push(run_code_call("call_1", turn_id(), step_id(), "return 1"));
        let chain_seq = log.push(SessionEvent::ResponseChain {
            chain_id: chain_id(),
            response_id: response_id("resp_1"),
            provider: provider_id(),
            model: model_id(),
            api: ApiProtocol::Responses,
            request_id: request_id(),
        });
        log.push(tool_result_ok("call_1", "result-text"));
        log.push(block_completed(0, Seq(1), Seq(4), 1, "preview"));
        log.push(user_message(turn_id(), "follow-up"));
        let events = log.envelopes();
        let full = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
        let delta = ProjectionEngine::derive_model_history_delta(
            &events,
            &origin(),
            Some(turn_id()),
            chain_seq,
        );
        assert_eq!(
            delta.items,
            vec![
                HistoryItem::ToolResult {
                    call_id: call_id("call_1"),
                    content: "result-text\n[block 0]".to_owned(),
                    suffix_notices: Vec::new(),
                },
                HistoryItem::User {
                    content: vec![UserContentPart::Text {
                        text: "follow-up".to_owned(),
                    }],
                },
            ]
        );
        assert_eq!(delta.items, full.items[2..]);
        assert_eq!(delta.chain_tip, full.chain_tip);
        assert_eq!(delta.chain_reset_needed, full.chain_reset_needed);
        assert_eq!(delta.last_input_tokens, full.last_input_tokens);
        assert_eq!(delta.protected_user_seq, full.protected_user_seq);
        assert_eq!(delta.open_turn, full.open_turn);
        assert_eq!(delta.instructions_snapshot, full.instructions_snapshot);
        assert_eq!(delta.live_blocks, full.live_blocks);
        assert_eq!(delta.live_summaries, full.live_summaries);
        assert_eq!(delta.current_projected_chars, full.current_projected_chars);
    }

    #[test]
    fn delta_projection_skips_old_instructions_and_summaries_by_event_seq() {
        let build = |extra_new_snapshot: bool| -> (Vec<EventEnvelope>, Seq) {
            let mut log = LogBuilder::new();
            log.push(SessionEvent::InstructionsSnapshot {
                sha256: Sha256Digest::from_array([0x11; 32]),
                files: Vec::new(),
                text: "old instructions".to_owned(),
            });
            log.push(user_message(turn_id(), "hello"));
            log.push(assistant_message(
                turn_id(),
                step_id(),
                "answer",
                Vec::new(),
            ));
            log.push(block_completed(0, Seq(2), Seq(2), 0, "answer"));
            log.push(compaction_start(
                compaction_id(),
                CompactionTrigger::ManualComplete,
            ));
            log.push(summary_event(
                compaction_id(),
                0,
                0,
                Seq(2),
                vec![Seq(2), Seq(3)],
                "old summary",
            ));
            let after_seq = log.push(compaction_end(compaction_id(), CompactionStatus::Ok));
            log.push(user_message(turn_id(), "new user"));
            if extra_new_snapshot {
                log.push(SessionEvent::InstructionsSnapshot {
                    sha256: Sha256Digest::from_array([0x22; 32]),
                    files: Vec::new(),
                    text: "new instructions".to_owned(),
                });
                log.push(user_message(turn_id(), "latest"));
            }
            (log.envelopes(), after_seq)
        };

        let (events, after_seq) = build(false);
        let full = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
        assert!(full.items.iter().any(|item| matches!(
            item,
            HistoryItem::ProjectInstructions { text } if text == "old instructions"
        )));
        assert!(full.items.iter().any(|item| matches!(
            item,
            HistoryItem::CompactedSummary { text, .. } if text == "old summary"
        )));
        let delta = ProjectionEngine::derive_model_history_delta(
            &events,
            &origin(),
            Some(turn_id()),
            after_seq,
        );
        assert_eq!(
            delta.items,
            vec![HistoryItem::User {
                content: vec![UserContentPart::Text {
                    text: "new user".to_owned(),
                }],
            }]
        );

        let (events, after_seq) = build(true);
        let delta = ProjectionEngine::derive_model_history_delta(
            &events,
            &origin(),
            Some(turn_id()),
            after_seq,
        );
        assert_eq!(
            delta.items,
            vec![
                HistoryItem::ProjectInstructions {
                    text: "new instructions".to_owned(),
                },
                HistoryItem::User {
                    content: vec![UserContentPart::Text {
                        text: "new user".to_owned(),
                    }],
                },
                HistoryItem::User {
                    content: vec![UserContentPart::Text {
                        text: "latest".to_owned(),
                    }],
                },
            ]
        );
    }

    #[test]
    fn checkpoint_events_reconstruct_live_context_after_compaction() {
        let mut log = LogBuilder::new();
        log.push(SessionEvent::SystemMessage {
            text: "harness prompt".to_owned(),
            sha256: Sha256Digest::from_bytes(b"harness prompt"),
        });
        log.push(SessionEvent::InstructionsSnapshot {
            sha256: Sha256Digest::from_bytes(b"agents"),
            files: vec![PathBuf::from("/workspace/AGENTS.md")],
            text: "agents".to_owned(),
        });
        log.push(SessionEvent::TurnStart { turn_id: turn_id() });
        let old_user = log.push(user_message(turn_id(), "old question"));
        let b0_assistant = log.push(assistant_message(turn_id(), step_id(), "a0", Vec::new()));
        let b0_call = log.push(run_code_call("call_0", turn_id(), step_id(), "print(0)"));
        let b0_result = log.push(tool_result_ok("call_0", "r0"));
        let b0_block = log.push(block_completed(0, b0_assistant, b0_result, 1, "block 0"));
        let _current_user = log.push(user_message(turn_id(), "current question"));
        let b1_assistant = log.push(assistant_message(turn_id(), step2_id(), "a1", Vec::new()));
        let b1_call = log.push(run_code_call("call_1", turn_id(), step2_id(), "print(1)"));
        let b1_result = log.push(tool_result_ok("call_1", "r1"));
        let b1_block = log.push(block_completed(1, b1_assistant, b1_result, 1, "block 1"));
        log.push(compaction_start(
            compaction_id(),
            CompactionTrigger::ModelBlocks,
        ));
        let summary_seq = log.push(summary_event(
            compaction_id(),
            0,
            0,
            b0_assistant,
            vec![old_user, b0_assistant, b0_call, b0_result, b0_block],
            "sum b0",
        ));
        log.push(compaction_end(compaction_id(), CompactionStatus::Ok));
        let _ = (b1_call, b1_block);
        let events = log.envelopes();
        let full = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));

        let live = live_events_for_checkpoint(&events);
        assert!(
            live.iter()
                .all(|event| event.seq != old_user && event.seq != b0_assistant)
        );
        assert!(live.iter().any(|event| event.seq == summary_seq));
        let checkpoint = EventEnvelope::new(
            Seq(events.len() as u64),
            ts(),
            SessionEvent::ContextCheckpoint {
                source_seq: Seq(events.len() as u64 - 1),
                events: live,
            },
        );
        let reconstructed =
            ProjectionEngine::derive_model_history(&[checkpoint], &origin(), Some(turn_id()));
        assert_eq!(reconstructed.system_prompt, full.system_prompt);
        assert_eq!(
            reconstructed.instructions_snapshot,
            full.instructions_snapshot
        );
        assert_eq!(reconstructed.items, full.items);
        assert_eq!(reconstructed.live_blocks, full.live_blocks);
        assert_eq!(reconstructed.live_summaries, full.live_summaries);
        assert_eq!(reconstructed.compactable_units, full.compactable_units);
        assert_eq!(reconstructed.protected_user_seq, full.protected_user_seq);
        assert_eq!(
            reconstructed.current_projected_chars,
            full.current_projected_chars
        );
        assert_eq!(reconstructed.provider_item_drops, full.provider_item_drops);
        assert_eq!(reconstructed.images, full.images);
        assert_eq!(reconstructed.chain_tip, full.chain_tip);
        assert_eq!(reconstructed.chain_reset_needed, full.chain_reset_needed);
        assert_eq!(reconstructed.last_input_tokens, full.last_input_tokens);
        assert_eq!(
            reconstructed.active_reminder_tier,
            full.active_reminder_tier
        );
        assert_eq!(reconstructed.open_turn, full.open_turn);
        assert_eq!(full.system_prompt.as_deref(), Some("harness prompt"));
        assert_eq!(
            full.instructions_snapshot
                .as_ref()
                .map(|data| data.text.as_str()),
            Some("agents")
        );
    }
}
