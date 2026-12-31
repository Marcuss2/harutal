//! Pre-transaction validation for model block-range compaction.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;

use harutal_core::compaction::{ImageDropCutoff, LiveBlockInfo, LiveSummaryInfo};
use harutal_core::content::{ImageRef, OriginIdentity, UserContentPart};
use harutal_core::error::{CompactionError, ToolError};
use harutal_core::events::{
    CompactionStatus, CompactionTrigger, EventEnvelope, PruneAction, SessionEvent, ToolCallPayload,
};
use harutal_core::ids::{
    ApiProtocol, BaseUrl, BlockId, BlockRange, CallId, CompactionId, ModelId, ProviderId, Seq,
    Sha256Digest, TurnId,
};
use harutal_core::tools::ContextCompactArgs;
use harutal_store::projection::{
    ActiveCompactionMap, CommittedTxSet, ProjectedHistory, ProjectionEngine, runtime_notice_text_at,
};

use crate::compaction::apply::CompactionPlan;

/// Exact span data for one `remove_block` summary, reusable by model and complete compaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SummarySpan {
    /// Continuous union of original block ids folded into the summary.
    pub block_range: BlockRange,
    /// Earliest shadowed sequence number at which the summary is projected.
    pub anchor_seq: Seq,
    /// Sorted, unique transitive closure of shadowed sequence numbers.
    pub shadowed_seqs: Vec<Seq>,
    /// Exact current projected Unicode characters removed by the span.
    pub removed_chars: u64,
    /// Whether the span shadows at least one currently projected user image.
    pub shadows_images: bool,
}

#[derive(Debug, Clone, Copy)]
struct BlockRecord {
    first_seq: Seq,
    last_seq: Seq,
}

#[derive(Debug, Clone)]
struct RangePlan {
    drop_tool_results: bool,
    remove_block: bool,
    summary: Option<String>,
    span: Option<SummarySpan>,
    selected_blocks: Vec<BlockId>,
}

/// Builds the deterministic placeholder origin used for local projection reads.
#[expect(
    clippy::expect_used,
    reason = "placeholder origin fields are valid non-empty literals and a valid URL"
)]
pub(crate) fn projection_origin() -> OriginIdentity {
    OriginIdentity {
        provider: ProviderId::try_new("compaction.validate".to_owned())
            .expect("placeholder provider id is non-empty"),
        base_url: BaseUrl::parse("http://localhost").expect("placeholder base URL is valid"),
        model: ModelId::try_new("unknown".to_owned()).expect("placeholder model id is non-empty"),
        api: ApiProtocol::ChatCompletions,
        prompt_sha256: Sha256Digest::from_bytes(b""),
        sdk_sha256: Sha256Digest::from_bytes(b""),
    }
}

/// Derives the committed active compaction shadow/prune map from raw log events.
#[must_use]
pub fn derive_active_compaction_map(events: &[EventEnvelope]) -> ActiveCompactionMap {
    let committed = CommittedTxSet::from_events(events);
    ActiveCompactionMap::apply_chronological(events, &committed)
}

/// Returns the deterministic recoverable placeholder for one dropped outer tool result.
#[must_use]
pub fn dropped_tool_result_placeholder(block_id: BlockId, call_id: &CallId, seq: Seq) -> String {
    format!(
        "[{block_id} · tool result dropped (call {call_id}, seq {}); use context.recall(block_id=\"{block_id}\")]",
        seq.0
    )
}

/// Returns the deterministic text placeholder naming one dropped image attachment.
#[must_use]
pub fn image_placeholder(image: &ImageRef) -> String {
    let label = match image.name.as_deref().filter(|name| !name.is_empty()) {
        Some(name) => format!("{name}, sha256 {}", image.sha256),
        None => format!("sha256 {}", image.sha256),
    };
    format!(
        "[image dropped: {label} ({}, {} bytes)]",
        image.media_type.mime_type(),
        image.bytes.get()
    )
}

/// Replaces every image part in a user message with a text placeholder, preserving text order.
#[must_use]
pub fn dropped_image_replacement(content: &[UserContentPart]) -> Vec<UserContentPart> {
    content
        .iter()
        .map(|part| match part {
            UserContentPart::Text { text } => UserContentPart::Text { text: text.clone() },
            UserContentPart::Image(image) => UserContentPart::Text {
                text: image_placeholder(image),
            },
        })
        .collect()
}

/// Inserts block-owned event sequences from `first_seq..=last_seq` into `shadowed`, excluding
/// compaction transaction events and `instructions/snapshot` events that happened to be emitted
/// inside the block (and any active summary's own `event_seq`).
///
/// Unrelated earlier summaries are only consolidated when explicitly selected through
/// `selected_summaries`, never accidentally swallowed because their creating `context.compact`
/// call ran inside this block.
pub(crate) fn insert_block_shadowed_seqs(
    events: &[EventEnvelope],
    compaction: &ActiveCompactionMap,
    first_seq: Seq,
    last_seq: Seq,
    shadowed: &mut BTreeSet<Seq>,
) {
    let active_summary_event_seqs: BTreeSet<Seq> = compaction
        .active_summaries
        .values()
        .map(|summary| summary.event_seq)
        .collect();
    let excluded_event_seqs: BTreeSet<Seq> = events
        .iter()
        .filter(|env| env.seq >= first_seq && env.seq <= last_seq)
        .filter(|env| {
            matches!(
                env.event,
                SessionEvent::CompactionStart { .. }
                    | SessionEvent::CompactionPrune { .. }
                    | SessionEvent::CompactionSummary { .. }
                    | SessionEvent::CompactionEnd { .. }
                    | SessionEvent::CompactionSummarizer { .. }
                    | SessionEvent::InstructionsSnapshot { .. }
            )
        })
        .map(|env| env.seq)
        .collect();
    for value in first_seq.0..=last_seq.0 {
        let seq = Seq(value);
        if active_summary_event_seqs.contains(&seq) || excluded_event_seqs.contains(&seq) {
            continue;
        }
        shadowed.insert(seq);
    }
}

/// Builds the exact span for one `remove_block` summary.
///
/// The span covers every sequence in the selected live blocks, each selected live summary's
/// event seq, anchor seq, and transitive closure, and every currently projected non-active
/// user message and runtime reset inside the span. When `include_head_prefix` is true (model
/// `remove_block` with `from == "block 0"`, or complete compaction), it also absorbs the leading
/// non-active user messages and runtime resets before the first selected unit, stopping at a
/// protected message or any projected content/live summary.
///
/// # Errors
///
/// Returns [`ToolError::Compaction`] with [`CompactionError::InvalidRange`] when a selected
/// unit is not live, and [`CompactionError::ProtectedBoundary`] when the span would cross the
/// protected current user message.
pub fn build_summary_span(
    events: &[EventEnvelope],
    history: &ProjectedHistory,
    compaction: &ActiveCompactionMap,
    selected_blocks: &[BlockId],
    selected_summaries: &[LiveSummaryInfo],
    include_head_prefix: bool,
) -> Result<SummarySpan, ToolError> {
    if selected_blocks.is_empty() && selected_summaries.is_empty() {
        return Err(invalid_range(
            "summary span selects no live block or live summary".to_owned(),
        ));
    }
    let records = collect_block_records(events);
    let live_blocks: BTreeMap<BlockId, &LiveBlockInfo> = history
        .live_blocks
        .iter()
        .map(|block| (block.block_id, block))
        .collect();
    let mut shadowed: BTreeSet<Seq> = BTreeSet::new();
    let mut counted_shadowed: BTreeSet<Seq> = compaction.shadowed_seqs.clone();
    let mut removed_chars = 0u64;
    let mut shadows_images = false;
    let mut range_from: Option<BlockId> = None;
    let mut range_to: Option<BlockId> = None;
    let mut span_start: Option<Seq> = None;
    let mut span_end: Option<Seq> = None;

    for block_id in selected_blocks {
        let Some(block) = live_blocks.get(block_id) else {
            return Err(invalid_range(format!("{block_id} is not live")));
        };
        let Some(record) = records.get(block_id) else {
            return Err(invalid_range(format!(
                "{block_id} has no block/completed record"
            )));
        };
        insert_block_shadowed_seqs(
            events,
            compaction,
            record.first_seq,
            record.last_seq,
            &mut shadowed,
        );
        removed_chars = removed_chars.saturating_add(block.chars);
        widen_range(&mut range_from, &mut range_to, *block_id, *block_id);
        span_start =
            Some(span_start.map_or(record.first_seq, |current| current.min(record.first_seq)));
        span_end = Some(span_end.map_or(record.last_seq, |current| current.max(record.last_seq)));
    }

    for summary in selected_summaries {
        let Some(active) = compaction.active_summaries.get(&summary.anchor_seq) else {
            return Err(invalid_range(format!(
                "summary at seq {} is not live",
                summary.anchor_seq.0
            )));
        };
        shadowed.insert(active.event_seq);
        shadowed.insert(active.anchor_seq);
        shadowed.extend(active.shadowed_seqs.iter().copied());
        counted_shadowed.insert(active.event_seq);
        counted_shadowed.insert(active.anchor_seq);
        counted_shadowed.extend(active.shadowed_seqs.iter().copied());
        removed_chars = removed_chars.saturating_add(summary.chars);
        widen_range(
            &mut range_from,
            &mut range_to,
            summary.block_range.from,
            summary.block_range.to,
        );
        let start = active
            .shadowed_seqs
            .iter()
            .copied()
            .min()
            .unwrap_or(active.anchor_seq)
            .min(active.anchor_seq);
        span_start = Some(span_start.map_or(start, |current| current.min(start)));
        let end = records
            .get(&summary.block_range.to)
            .map_or(active.anchor_seq, |record| record.last_seq);
        span_end = Some(span_end.map_or(end, |current| current.max(end)));
    }

    let Some(start) = span_start else {
        return Err(invalid_range("summary span has no start".to_owned()));
    };
    let Some(end) = span_end else {
        return Err(invalid_range("summary span has no end".to_owned()));
    };
    if let Some(protected) = history.protected_user_seq
        && protected.0 >= start.0
        && protected.0 <= end.0
    {
        return Err(ToolError::Compaction(CompactionError::ProtectedBoundary {
            protected_seq: protected,
        }));
    }

    for env in events {
        if env.seq.0 < start.0 || env.seq.0 > end.0 || counted_shadowed.contains(&env.seq) {
            continue;
        }
        match &env.event {
            SessionEvent::UserMessage { content, .. } => {
                if history.protected_user_seq == Some(env.seq) {
                    return Err(ToolError::Compaction(CompactionError::ProtectedBoundary {
                        protected_seq: env.seq,
                    }));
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

    if include_head_prefix {
        let live_summary_markers: BTreeSet<Seq> = history
            .live_summaries
            .iter()
            .flat_map(|summary| [summary.anchor_seq, summary.event_seq])
            .collect();
        for env in events.iter().rev() {
            if env.seq.0 >= start.0 {
                continue;
            }
            if counted_shadowed.contains(&env.seq) || shadowed.contains(&env.seq) {
                continue;
            }
            if live_summary_markers.contains(&env.seq) {
                break;
            }
            match &env.event {
                SessionEvent::UserMessage { content, .. } => {
                    if history.protected_user_seq == Some(env.seq) {
                        break;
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
                    removed_chars = removed_chars.saturating_add(char_count(
                        &runtime_notice_text_at(events, env.seq, *reason),
                    ));
                }
                SessionEvent::AssistantMessage { .. }
                | SessionEvent::ToolCall { .. }
                | SessionEvent::ToolResult { .. }
                | SessionEvent::CompactionSummary { .. } => break,
                _ => {}
            }
        }
    }

    let Some(anchor_seq) = shadowed.iter().next().copied() else {
        return Err(invalid_range("summary span shadows no events".to_owned()));
    };
    let Some(from) = range_from else {
        return Err(invalid_range("summary span has no block range".to_owned()));
    };
    let Some(to) = range_to else {
        return Err(invalid_range("summary span has no block range".to_owned()));
    };
    let block_range =
        BlockRange::new(from, to).map_err(|error| invalid_range(error.to_string()))?;
    Ok(SummarySpan {
        block_range,
        anchor_seq,
        shadowed_seqs: shadowed.into_iter().collect(),
        removed_chars,
        shadows_images,
    })
}

/// Validates one inline summary against its exact span and the configured character cap.
///
/// # Errors
///
/// Returns [`ToolError::Compaction`] with [`CompactionError::InvalidRange`] for an empty
/// summary, [`CompactionError::SummaryTooLarge`] above `max_summary_chars`, or
/// [`CompactionError::SummaryNotSmaller`] when the span does not shadow images and the summary
/// is not strictly smaller than the exact current projected characters removed.
pub fn validate_summary_text(
    text: &str,
    span: &SummarySpan,
    max_summary_chars: NonZeroU64,
) -> Result<(), ToolError> {
    let summary_chars = char_count(text);
    if summary_chars == 0 {
        return Err(invalid_range("summary must be non-empty".to_owned()));
    }
    if summary_chars > max_summary_chars.get() {
        return Err(ToolError::Compaction(CompactionError::SummaryTooLarge {
            summary_chars,
            limit: max_summary_chars,
        }));
    }
    if !span.shadows_images && summary_chars >= span.removed_chars {
        return Err(ToolError::Compaction(CompactionError::SummaryNotSmaller {
            summary_chars,
            span_chars: span.removed_chars,
        }));
    }
    Ok(())
}

/// Validates one model `context.compact` call and builds its atomic [`CompactionPlan`].
///
/// Every rejection precedes `compaction/start`, appends nothing, resets no chain, and leaves
/// projection unchanged.
///
/// # Errors
///
/// Returns [`ToolError::Compaction`] for invalid ranges, unknown or uncompleted endpoints,
/// overlapping ranges, partial summary overlap, protected boundaries, no-op batches,
/// oversized or non-shrinking summaries, and invalid image cutoffs.
pub fn validate_compaction(
    events: &[EventEnvelope],
    args: &ContextCompactArgs,
    max_summary_chars: NonZeroU64,
    compaction_id: CompactionId,
) -> Result<CompactionPlan, ToolError> {
    let ranges = args.ranges.as_deref().unwrap_or(&[]);
    if ranges.is_empty() && args.drop_images_before.is_none() {
        return Err(noop(
            "context.compact requires at least one range or drop_images_before".to_owned(),
        ));
    }
    let origin = projection_origin();
    let history = ProjectionEngine::derive_model_history(events, &origin, None);
    let compaction = derive_active_compaction_map(events);
    let records = collect_block_records(events);

    let mut planned: Vec<RangePlan> = Vec::with_capacity(ranges.len());
    let mut intervals: Vec<(BlockId, BlockId)> = Vec::with_capacity(ranges.len());
    let mut replaced_head = false;
    for range in ranges {
        let from = range.from;
        let to = range.to;
        if from > to {
            return Err(invalid_range(format!("range from {from} is after to {to}")));
        }
        if !records.contains_key(&from) {
            return Err(unknown_block(from));
        }
        if !records.contains_key(&to) {
            return Err(unknown_block(to));
        }
        let drop_tool_results = range.drop_tool_results.unwrap_or(false);
        let remove_block = range.remove_block.unwrap_or(false);
        if !drop_tool_results && !remove_block {
            return Err(invalid_range(format!(
                "range {from}..{to} must set drop_tool_results and/or remove_block"
            )));
        }
        if remove_block && range.summary.is_none() {
            return Err(invalid_range(format!(
                "remove_block range {from}..{to} requires a summary"
            )));
        }
        if !remove_block && range.summary.is_some() {
            return Err(invalid_range(format!(
                "summary is only allowed when remove_block is true (range {from}..{to})"
            )));
        }
        for (previous_from, previous_to) in &intervals {
            if from.0 <= previous_to.0 && previous_from.0 <= to.0 {
                return Err(invalid_range(format!(
                    "ranges {previous_from}..{previous_to} and {from}..{to} overlap"
                )));
            }
        }
        for summary in &history.live_summaries {
            if range_intersects(from, to, &summary.block_range)
                && !range_contains(from, to, &summary.block_range)
            {
                return Err(ToolError::Compaction(
                    CompactionError::PartialSummaryOverlap {
                        conflict: summary.block_range,
                    },
                ));
            }
        }
        let selected_blocks: Vec<BlockId> = history
            .live_blocks
            .iter()
            .filter(|block| in_range(from, to, block.block_id))
            .map(|block| block.block_id)
            .collect();
        let selected_summaries: Vec<LiveSummaryInfo> = history
            .live_summaries
            .iter()
            .filter(|summary| range_contains(from, to, &summary.block_range))
            .cloned()
            .collect();
        if selected_blocks.is_empty() && selected_summaries.is_empty() {
            return Err(invalid_range(format!(
                "range {from}..{to} selects no live block or live summary"
            )));
        }
        let mut span = None;
        let mut summary_text = None;
        if remove_block {
            let Some(text) = range.summary.clone() else {
                return Err(invalid_range(format!(
                    "remove_block range {from}..{to} requires a summary"
                )));
            };
            let include_head_prefix = from == BlockId::new(0);
            let built = build_summary_span(
                events,
                &history,
                &compaction,
                &selected_blocks,
                &selected_summaries,
                include_head_prefix,
            )?;
            validate_summary_text(&text, &built, max_summary_chars)?;
            if include_head_prefix {
                replaced_head = true;
            }
            span = Some(built);
            summary_text = Some(text);
        } else if live_outer_results(events, &compaction, &records, &selected_blocks).is_empty() {
            return Err(noop(format!(
                "drop_tool_results range {from}..{to} matches no live un-dropped outer tool result"
            )));
        }
        intervals.push((from, to));
        planned.push(RangePlan {
            drop_tool_results,
            remove_block,
            summary: summary_text,
            span,
            selected_blocks,
        });
    }

    let mut tool_prunes: Vec<SessionEvent> = Vec::new();
    let mut summaries: Vec<SessionEvent> = Vec::new();
    let mut batch_shadowed: BTreeSet<Seq> = BTreeSet::new();
    for range in &planned {
        if range.remove_block {
            let Some(span) = &range.span else {
                continue;
            };
            let Some(text) = range.summary.as_deref() else {
                continue;
            };
            let chars = char_count(text);
            summaries.push(SessionEvent::CompactionSummary {
                compaction_id,
                block_range: span.block_range,
                anchor_seq: span.anchor_seq,
                shadowed_seqs: span.shadowed_seqs.clone(),
                text: text.to_owned(),
                chars,
                chars_freed: Some(span.removed_chars.saturating_sub(chars)),
                model: None,
            });
            batch_shadowed.extend(span.shadowed_seqs.iter().copied());
        } else if range.drop_tool_results {
            for block_id in &range.selected_blocks {
                for (call_id, seq) in
                    live_outer_results(events, &compaction, &records, &[*block_id])
                {
                    tool_prunes.push(SessionEvent::CompactionPrune {
                        compaction_id,
                        target_seq: seq,
                        action: PruneAction::ToolResultsDropped {
                            block_id: *block_id,
                            replacement_text: dropped_tool_result_placeholder(
                                *block_id, &call_id, seq,
                            ),
                        },
                    });
                }
            }
        }
    }

    let mut image_prunes: Vec<SessionEvent> = Vec::new();
    if let Some(cutoff) = args.drop_images_before {
        let cutoff_seq = match cutoff {
            ImageDropCutoff::BeforeBlock(block_id) => {
                let Some(record) = records.get(&block_id) else {
                    return Err(unknown_block(block_id));
                };
                record.first_seq
            }
            ImageDropCutoff::BeforeActive => match active_user_seq(events) {
                Some(seq) => seq,
                None => {
                    return Err(invalid_range(
                        "drop_images_before=active requires an active user message".to_owned(),
                    ));
                }
            },
        };
        let protected = history.protected_user_seq;
        let mut matched: Vec<(Seq, Vec<UserContentPart>)> = Vec::new();
        for env in events {
            if env.seq.0 >= cutoff_seq.0 {
                continue;
            }
            let SessionEvent::UserMessage { content, .. } = &env.event else {
                continue;
            };
            if Some(env.seq) == protected || compaction.shadowed_seqs.contains(&env.seq) {
                continue;
            }
            let effective = effective_user_content(env.seq, content, &compaction);
            if has_image(&effective) {
                matched.push((env.seq, content.clone()));
            }
        }
        if matched.is_empty() {
            return Err(noop(
                "drop_images_before matches no undropped image".to_owned(),
            ));
        }
        for (seq, content) in matched {
            if batch_shadowed.contains(&seq) {
                continue;
            }
            image_prunes.push(SessionEvent::CompactionPrune {
                compaction_id,
                target_seq: seq,
                action: PruneAction::ImagesDropped {
                    replacement: dropped_image_replacement(&content),
                },
            });
        }
    }

    let mut middle = Vec::with_capacity(tool_prunes.len() + image_prunes.len() + summaries.len());
    middle.extend(tool_prunes);
    middle.extend(image_prunes);
    middle.extend(summaries);
    if middle.is_empty() {
        return Err(noop("compaction batch would change nothing".to_owned()));
    }
    let mut plan_events = Vec::with_capacity(middle.len() + 2);
    plan_events.push(SessionEvent::CompactionStart {
        compaction_id,
        trigger: CompactionTrigger::ModelBlocks,
    });
    plan_events.extend(middle);
    plan_events.push(SessionEvent::CompactionEnd {
        compaction_id,
        status: CompactionStatus::Ok,
    });
    Ok(CompactionPlan {
        compaction_id,
        trigger: CompactionTrigger::ModelBlocks,
        events: plan_events,
        replaced_head,
        chain_reset: true,
    })
}

fn collect_block_records(events: &[EventEnvelope]) -> BTreeMap<BlockId, BlockRecord> {
    let mut records = BTreeMap::new();
    for env in events {
        if let SessionEvent::BlockCompleted {
            block_id,
            first_seq,
            last_seq,
            ..
        } = &env.event
        {
            records.insert(
                *block_id,
                BlockRecord {
                    first_seq: *first_seq,
                    last_seq: *last_seq,
                },
            );
        }
    }
    records
}

fn active_user_seq(events: &[EventEnvelope]) -> Option<Seq> {
    let mut open_turn: Option<TurnId> = None;
    for env in events {
        match &env.event {
            SessionEvent::TurnStart { turn_id } => open_turn = Some(*turn_id),
            SessionEvent::TurnEnd { turn_id, .. } if open_turn == Some(*turn_id) => {
                open_turn = None;
            }
            _ => {}
        }
    }
    let turn = open_turn?;
    events.iter().rev().find_map(|env| match &env.event {
        SessionEvent::UserMessage { turn_id, .. } if *turn_id == turn => Some(env.seq),
        _ => None,
    })
}

fn live_outer_results(
    events: &[EventEnvelope],
    compaction: &ActiveCompactionMap,
    records: &BTreeMap<BlockId, BlockRecord>,
    selected_blocks: &[BlockId],
) -> Vec<(CallId, Seq)> {
    let mut results = Vec::new();
    for block_id in selected_blocks {
        let Some(record) = records.get(block_id) else {
            continue;
        };
        let outer_calls: BTreeSet<CallId> = events
            .iter()
            .filter(|env| env.seq.0 >= record.first_seq.0 && env.seq.0 <= record.last_seq.0)
            .filter_map(|env| match &env.event {
                SessionEvent::ToolCall {
                    call_id,
                    payload: ToolCallPayload::RunCode(_),
                    ..
                } => Some(call_id.clone()),
                _ => None,
            })
            .collect();
        for env in events {
            if env.seq.0 < record.first_seq.0 || env.seq.0 > record.last_seq.0 {
                continue;
            }
            if let SessionEvent::ToolResult { call_id, .. } = &env.event
                && outer_calls.contains(call_id)
                && !matches!(
                    compaction.pruned_payloads.get(&env.seq),
                    Some(PruneAction::ToolResultsDropped { .. })
                )
            {
                results.push((call_id.clone(), env.seq));
            }
        }
    }
    results
}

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

fn has_image(content: &[UserContentPart]) -> bool {
    content
        .iter()
        .any(|part| matches!(part, UserContentPart::Image(_)))
}

fn user_text_chars(content: &[UserContentPart]) -> u64 {
    content.iter().fold(0u64, |total, part| match part {
        UserContentPart::Text { text } => total.saturating_add(char_count(text)),
        UserContentPart::Image(_) => total,
    })
}

fn char_count(text: &str) -> u64 {
    u64::try_from(text.chars().count()).unwrap_or(u64::MAX)
}

fn widen_range(
    range_from: &mut Option<BlockId>,
    range_to: &mut Option<BlockId>,
    from: BlockId,
    to: BlockId,
) {
    *range_from = Some(range_from.map_or(from, |current| current.min(from)));
    *range_to = Some(range_to.map_or(to, |current| current.max(to)));
}

fn in_range(from: BlockId, to: BlockId, block_id: BlockId) -> bool {
    from.0 <= block_id.0 && block_id.0 <= to.0
}

fn range_intersects(from: BlockId, to: BlockId, range: &BlockRange) -> bool {
    from.0 <= range.to.0 && range.from.0 <= to.0
}

fn range_contains(from: BlockId, to: BlockId, range: &BlockRange) -> bool {
    from.0 <= range.from.0 && range.to.0 <= to.0
}

fn invalid_range(reason: String) -> ToolError {
    ToolError::Compaction(CompactionError::InvalidRange { reason })
}

fn noop(reason: String) -> ToolError {
    ToolError::Compaction(CompactionError::Noop { reason })
}

fn unknown_block(block_id: BlockId) -> ToolError {
    ToolError::Compaction(CompactionError::UnknownBlock {
        block_id: block_id.to_string(),
    })
}

#[cfg(test)]
mod tests;
