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
    CacheUsage, CompactableAggregate, CompactableUnit, ImageAggregate, LiveBlockInfo,
    LiveSummaryInfo, SummaryAggregate,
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
    ProviderId, ReasoningLevel, RequestId, ResponseId, Seq, Sha256Digest, StepId, ToolName, TurnId,
    UserMessageRef,
};
use harutal_core::llm::{
    FinishReason, HistoryItem, ProviderErrorSummary, RequestProtocol, ResponsesRequestState,
};
use harutal_core::memory::{MemoryState, format_reset_key_list};
use harutal_core::policy::{ApprovalDecision, PermissionMode, SessionGrantKey};
use harutal_core::source::SourceState;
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

/// Bytes read from the start of the log when the tail window does not cover the session opener.
const SIDEBAR_PREFIX_SCAN_BYTES: u64 = 256 * 1024;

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

/// Renders the runtime reset notice using the memory state at `seq`.
#[must_use]
pub fn runtime_notice_text_at(events: &[EventEnvelope], seq: Seq, reason: ResetReason) -> String {
    runtime_notice_text_with_memory(reason, &MemoryState::at_seq(events, seq))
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
///
/// This compatibility helper omits the restored memory state; projections call
/// [`runtime_notice_text_with_memory`] with the state at the reset sequence.
#[must_use]
pub fn runtime_notice_text(reason: ResetReason) -> String {
    runtime_notice_text_with_memory(reason, &MemoryState::default())
}

/// Renders the deterministic host runtime notice including the restored `memory.session`
/// key count, exact byte size, and up to 12 redacted key names (ADR 0042).
#[must_use]
pub fn runtime_notice_text_with_memory(reason: ResetReason, memory: &MemoryState) -> String {
    let keys: Vec<_> = memory
        .entries()
        .iter()
        .map(|entry| entry.key.clone())
        .collect();
    let list = format_reset_key_list(&keys);
    let memory_clause = if list.is_empty() {
        format!(
            "`memory.session` was restored from the session log ({} keys, {} bytes)",
            memory.key_count(),
            memory.bytes()
        )
    } else {
        format!(
            "`memory.session` was restored from the session log ({} keys, {} bytes): {list}",
            memory.key_count(),
            memory.bytes()
        )
    };
    format!(
        "Python program state was lost (reason: {}): in-memory variables, functions, and imports were cleared, but your conversation history and workspace files are intact, and {memory_clause}. Recreate only the Python variables or imports you need; there is no need to re-read files already shown in your conversation.",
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
    /// Token-weighted prompt-cache usage over every recorded `usage` event.
    pub session_cache: CacheUsage,
    /// Token-weighted prompt-cache usage since the latest committed compaction.
    pub since_compaction_cache: CacheUsage,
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
    /// Authoritative reduced `memory.session` state from the same events.
    pub memory: MemoryState,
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
    /// Completed block that owns the assistant message, when known.
    pub block_id: Option<BlockId>,
    /// Stable reason the items were omitted.
    pub reason: String,
    /// Exact number of opaque items omitted for this sequence number.
    pub count: usize,
    /// Omitted item counts by normalized safe kind (`reasoning`, `message`, `tool_call`, `opaque`).
    pub kinds: BTreeMap<String, usize>,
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

    /// Capped, value-free `memory.session` manifest, or `None` when empty.
    #[must_use]
    pub fn memory_manifest(&self) -> Option<harutal_core::memory::MemoryManifest> {
        self.memory.manifest()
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
            events: embedded,
            memory,
            ..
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
            if let Some(snapshot) = memory {
                expanded.push(
                    EventEnvelope::new(
                        event.seq,
                        event.ts,
                        SessionEvent::MemorySessionSnapshot(snapshot.clone()),
                    )
                    .with_checksum(None),
                );
            }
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
            let durable_meta = matches!(
                event.event,
                SessionEvent::MemorySessionCommit(_)
                    | SessionEvent::MemorySessionSnapshot(_)
                    | SessionEvent::MemorySessionRejected(_)
                    | SessionEvent::MemoryReminder(_)
                    | SessionEvent::SessionRoute { .. }
            );
            !matches!(event.event, SessionEvent::ContextCheckpoint { .. })
                && (durable_meta
                    || (!compaction.shadowed_seqs.contains(&event.seq)
                        && !shadowed_block_seqs.contains(&event.seq)))
        })
        .map(|event| event.with_checksum(None))
        .collect()
}

/// Durable active route and permission ceiling recovered from a session's event log (ADR 0049).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRouteState {
    /// Configured provider identifier serving this session.
    pub provider: ProviderId,
    /// Resolved wire model identifier serving this session.
    pub model: ModelId,
    /// Optional reasoning level applied to this session.
    pub reasoning: Option<ReasoningLevel>,
    /// Active permission mode enforced for this session.
    pub permission_mode: PermissionMode,
}

/// Returns the most recent [`SessionRouteState`] recorded in `events` (expanding checkpoints).
#[must_use]
pub fn latest_session_route(events: &[EventEnvelope]) -> Option<SessionRouteState> {
    let expanded = expand_context_checkpoints(events);
    expanded.iter().rev().find_map(|env| match &env.event {
        SessionEvent::SessionRoute {
            provider,
            model,
            reasoning,
            permission_mode,
        } => Some(SessionRouteState {
            provider: provider.clone(),
            model: model.clone(),
            reasoning: reasoning.clone(),
            permission_mode: *permission_mode,
        }),
        _ => None,
    })
}

mod engine;
mod ui;

use engine::*;
use ui::derive_ui_projection;
pub use ui::*;

#[cfg(test)]
mod tests;
