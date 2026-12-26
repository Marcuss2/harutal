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
    ActiveCompactionMap, CommittedTxSet, ProjectedHistory, ProjectionEngine, runtime_notice_text,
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
        for value in record.first_seq.0..=record.last_seq.0 {
            shadowed.insert(Seq(value));
        }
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
                removed_chars =
                    removed_chars.saturating_add(char_count(&runtime_notice_text(*reason)));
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
                    removed_chars =
                        removed_chars.saturating_add(char_count(&runtime_notice_text(*reason)));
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
mod tests {
    use std::num::NonZeroU32;
    use std::time::Duration;

    use harutal_core::compaction::ImageDropCutoff;
    use harutal_core::content::{AssistantPart, ImageMediaType};
    use harutal_core::events::{
        CompactionStatus, CompactionTrigger, EventEnvelope, PruneAction, ResetReason, SessionEvent,
        ToolCallPayload, ToolOutcome, ToolResultPayload, TurnEndReason,
    };
    use harutal_core::ids::{
        BlockId, BlockRange, CallId, CompactionId, Seq, Sha256Digest, StepId, TurnId,
    };
    use harutal_core::tools::{ContextCompactArgs, ContextCompactRange, RunCodeArgs};
    use harutal_store::projection::ProjectionEngine;

    use super::*;

    fn ts() -> jiff::Timestamp {
        "2026-01-02T03:04:05.006Z".parse().unwrap()
    }

    fn turn(fill: u8) -> TurnId {
        format!("00000000-0000-7000-8000-0000000000{fill:02x}")
            .parse()
            .unwrap()
    }

    fn step(fill: u8) -> StepId {
        format!("00000000-0000-7000-8000-0000000000{fill:02x}")
            .parse()
            .unwrap()
    }

    fn compaction(fill: u8) -> CompactionId {
        format!("00000000-0000-7000-8000-0000000000{fill:02x}")
            .parse()
            .unwrap()
    }

    fn image(name: Option<&str>) -> ImageRef {
        ImageRef {
            sha256: Sha256Digest::from_bytes(b"image-bytes"),
            media_type: ImageMediaType::Png,
            bytes: NonZeroU64::new(123).unwrap(),
            width: NonZeroU32::new(4).unwrap(),
            height: NonZeroU32::new(5).unwrap(),
            name: name.map(str::to_owned),
        }
    }

    fn block_seqs(first: Seq, last: Seq) -> Vec<Seq> {
        (first.0..=last.0).map(Seq).collect()
    }

    struct Log {
        events: Vec<EventEnvelope>,
        next_block: u64,
        call_counter: u64,
    }

    impl Log {
        fn new() -> Self {
            Self {
                events: Vec::new(),
                next_block: 0,
                call_counter: 0,
            }
        }

        fn push(&mut self, event: SessionEvent) -> Seq {
            let seq = Seq(u64::try_from(self.events.len()).unwrap());
            self.events.push(EventEnvelope::new(seq, ts(), event));
            seq
        }

        fn turn_start(&mut self, turn_id: TurnId) -> Seq {
            self.push(SessionEvent::TurnStart { turn_id })
        }

        fn turn_end(&mut self, turn_id: TurnId, reason: TurnEndReason) -> Seq {
            self.push(SessionEvent::TurnEnd { turn_id, reason })
        }

        fn user(&mut self, turn_id: TurnId, text: &str) -> Seq {
            self.push(SessionEvent::UserMessage {
                turn_id,
                content: vec![UserContentPart::Text {
                    text: text.to_owned(),
                }],
            })
        }

        fn user_with_image(&mut self, turn_id: TurnId, text: &str, image: ImageRef) -> Seq {
            self.push(SessionEvent::UserMessage {
                turn_id,
                content: vec![
                    UserContentPart::Text {
                        text: text.to_owned(),
                    },
                    UserContentPart::Image(image),
                ],
            })
        }

        fn reset(&mut self, reason: ResetReason) -> Seq {
            self.push(SessionEvent::RuntimeReset { reason })
        }

        fn next_block_id(&mut self) -> BlockId {
            let id = BlockId::new(self.next_block);
            self.next_block += 1;
            id
        }

        fn final_block(&mut self, turn_id: TurnId, text: &str) -> (BlockId, Seq, Seq) {
            let block_id = self.next_block_id();
            let first = self.push(SessionEvent::AssistantMessage {
                turn_id,
                step_id: step(1),
                content: vec![AssistantPart::Text {
                    text: text.to_owned(),
                }],
                provider_items: vec![],
                finish_reason: None,
            });
            self.push(SessionEvent::BlockCompleted {
                block_id,
                first_seq: first,
                last_seq: first,
                chars: 0,
                tool_results: 0,
                tools: BTreeMap::new(),
                preview: text.to_owned(),
            });
            (block_id, first, first)
        }

        fn tool_block(
            &mut self,
            turn_id: TurnId,
            assistant_text: &str,
            code: &str,
            result_text: &str,
        ) -> (BlockId, Seq, Seq) {
            self.call_counter += 1;
            let call_id = CallId::try_new(format!("call_{}", self.call_counter)).unwrap();
            let block_id = self.next_block_id();
            let first = self.push(SessionEvent::AssistantMessage {
                turn_id,
                step_id: step(2),
                content: vec![AssistantPart::Text {
                    text: assistant_text.to_owned(),
                }],
                provider_items: vec![],
                finish_reason: None,
            });
            self.push(SessionEvent::ToolCall {
                call_id: call_id.clone(),
                turn_id,
                step_id: step(2),
                payload: ToolCallPayload::RunCode(RunCodeArgs {
                    code: code.to_owned(),
                    timeout: None,
                }),
            });
            let last = self.push(SessionEvent::ToolResult {
                call_id,
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                    text: result_text.to_owned(),
                }),
                duration: Duration::ZERO,
            });
            self.push(SessionEvent::BlockCompleted {
                block_id,
                first_seq: first,
                last_seq: last,
                chars: 0,
                tool_results: 1,
                tools: BTreeMap::new(),
                preview: assistant_text.to_owned(),
            });
            (block_id, first, last)
        }

        fn committed_summary(
            &mut self,
            tx_fill: u8,
            block_range: BlockRange,
            anchor_seq: Seq,
            shadowed_seqs: Vec<Seq>,
            text: &str,
        ) -> Seq {
            let id = compaction(tx_fill);
            self.push(SessionEvent::CompactionStart {
                compaction_id: id,
                trigger: CompactionTrigger::ModelBlocks,
            });
            let summary_seq = self.push(SessionEvent::CompactionSummary {
                compaction_id: id,
                block_range,
                anchor_seq,
                shadowed_seqs,
                text: text.to_owned(),
                chars: u64::try_from(text.chars().count()).unwrap(),
                chars_freed: None,
                model: None,
            });
            self.push(SessionEvent::CompactionEnd {
                compaction_id: id,
                status: CompactionStatus::Ok,
            });
            summary_seq
        }

        fn append_plan(&mut self, plan: &CompactionPlan) {
            for event in &plan.events {
                self.push(event.clone());
            }
        }
    }

    fn remove_range(from: u64, to: u64, summary: &str) -> ContextCompactRange {
        ContextCompactRange {
            from: BlockId::new(from),
            to: BlockId::new(to),
            drop_tool_results: None,
            remove_block: Some(true),
            summary: Some(summary.to_owned()),
        }
    }

    fn drop_range(from: u64, to: u64) -> ContextCompactRange {
        ContextCompactRange {
            from: BlockId::new(from),
            to: BlockId::new(to),
            drop_tool_results: Some(true),
            remove_block: None,
            summary: None,
        }
    }

    fn compact_args(
        ranges: Vec<ContextCompactRange>,
        drop_images_before: Option<ImageDropCutoff>,
    ) -> ContextCompactArgs {
        ContextCompactArgs {
            ranges: Some(ranges),
            drop_images_before,
        }
    }

    fn max_chars() -> NonZeroU64 {
        NonZeroU64::new(128_000).unwrap()
    }

    fn plan_middle(plan: &CompactionPlan) -> &[SessionEvent] {
        &plan.events[1..plan.events.len() - 1]
    }

    fn live_block_chars(events: &[EventEnvelope], id: BlockId) -> u64 {
        let origin = projection_origin();
        let history = ProjectionEngine::derive_model_history(events, &origin, None);
        history
            .live_blocks
            .iter()
            .find(|block| block.block_id == id)
            .unwrap()
            .chars
    }

    #[test]
    fn rejects_missing_reversed_unknown_and_actionless_ranges() {
        let mut log = Log::new();
        let t = turn(1);
        log.turn_start(t);
        let _u = log.user(t, "hello");
        let _ = log.tool_block(t, "a", "print(1)", "1");
        let _ = log.tool_block(t, "b", "print(2)", "2");
        let _in_flight = log.push(SessionEvent::AssistantMessage {
            turn_id: t,
            step_id: step(9),
            content: vec![AssistantPart::Text {
                text: "in flight".to_owned(),
            }],
            provider_items: vec![],
            finish_reason: None,
        });
        let events = log.events;
        let id = compaction(9);
        let missing = validate_compaction(
            &events,
            &ContextCompactArgs {
                ranges: None,
                drop_images_before: None,
            },
            max_chars(),
            id,
        )
        .unwrap_err();
        assert!(matches!(
            missing,
            ToolError::Compaction(CompactionError::Noop { .. })
        ));
        let empty = validate_compaction(&events, &compact_args(Vec::new(), None), max_chars(), id)
            .unwrap_err();
        assert!(matches!(
            empty,
            ToolError::Compaction(CompactionError::Noop { .. })
        ));
        let reversed = validate_compaction(
            &events,
            &compact_args(vec![remove_range(1, 0, "s")], None),
            max_chars(),
            id,
        )
        .unwrap_err();
        assert!(matches!(
            reversed,
            ToolError::Compaction(CompactionError::InvalidRange { .. })
        ));
        let unknown = validate_compaction(
            &events,
            &compact_args(vec![remove_range(0, 2, "s")], None),
            max_chars(),
            id,
        )
        .unwrap_err();
        assert!(matches!(
            unknown,
            ToolError::Compaction(CompactionError::UnknownBlock { block_id })
                if block_id == "block 2"
        ));
        let actionless = validate_compaction(
            &events,
            &compact_args(
                vec![ContextCompactRange {
                    from: BlockId::new(0),
                    to: BlockId::new(0),
                    drop_tool_results: None,
                    remove_block: None,
                    summary: None,
                }],
                None,
            ),
            max_chars(),
            id,
        )
        .unwrap_err();
        assert!(matches!(
            actionless,
            ToolError::Compaction(CompactionError::InvalidRange { .. })
        ));
        let no_summary = validate_compaction(
            &events,
            &compact_args(
                vec![ContextCompactRange {
                    from: BlockId::new(0),
                    to: BlockId::new(0),
                    drop_tool_results: None,
                    remove_block: Some(true),
                    summary: None,
                }],
                None,
            ),
            max_chars(),
            id,
        )
        .unwrap_err();
        assert!(matches!(
            no_summary,
            ToolError::Compaction(CompactionError::InvalidRange { .. })
        ));
        let stray_summary = validate_compaction(
            &events,
            &compact_args(
                vec![ContextCompactRange {
                    from: BlockId::new(0),
                    to: BlockId::new(0),
                    drop_tool_results: Some(true),
                    remove_block: None,
                    summary: Some("x".to_owned()),
                }],
                None,
            ),
            max_chars(),
            id,
        )
        .unwrap_err();
        assert!(matches!(
            stray_summary,
            ToolError::Compaction(CompactionError::InvalidRange { .. })
        ));
    }

    #[test]
    fn allows_separated_ranges_and_rejects_overlapping_batches() {
        let mut log = Log::new();
        let t = turn(1);
        log.turn_start(t);
        let _u = log.user(t, "go");
        for index in 0..5 {
            let _ = log.tool_block(
                t,
                "work",
                &format!("print({index})"),
                "result with enough padding text for the shrink check",
            );
        }
        let events = log.events;
        let id = compaction(9);
        let plan = validate_compaction(
            &events,
            &compact_args(
                vec![remove_range(0, 1, "first"), remove_range(3, 4, "second")],
                None,
            ),
            max_chars(),
            id,
        )
        .unwrap();
        assert_eq!(plan.compaction_id, id);
        assert_eq!(plan.trigger, CompactionTrigger::ModelBlocks);
        assert!(plan.replaced_head);
        assert!(plan.chain_reset);
        let ranges: Vec<BlockRange> = plan_middle(&plan)
            .iter()
            .filter_map(|event| match event {
                SessionEvent::CompactionSummary { block_range, .. } => Some(*block_range),
                _ => None,
            })
            .collect();
        assert_eq!(
            ranges,
            vec![
                BlockRange::new(BlockId::new(0), BlockId::new(1)).unwrap(),
                BlockRange::new(BlockId::new(3), BlockId::new(4)).unwrap(),
            ]
        );
        assert!(matches!(
            plan.events.first(),
            Some(SessionEvent::CompactionStart { .. })
        ));
        assert!(matches!(
            plan.events.last(),
            Some(SessionEvent::CompactionEnd {
                status: CompactionStatus::Ok,
                ..
            })
        ));
        let overlap = validate_compaction(
            &events,
            &compact_args(
                vec![remove_range(0, 2, "first"), remove_range(2, 4, "second")],
                None,
            ),
            max_chars(),
            id,
        )
        .unwrap_err();
        assert!(matches!(
            overlap,
            ToolError::Compaction(CompactionError::InvalidRange { .. })
        ));
        let adjacent = validate_compaction(
            &events,
            &compact_args(
                vec![remove_range(0, 1, "first"), remove_range(2, 4, "second")],
                None,
            ),
            max_chars(),
            id,
        )
        .unwrap();
        assert_eq!(
            plan_middle(&adjacent)
                .iter()
                .filter(|event| matches!(event, SessionEvent::CompactionSummary { .. }))
                .count(),
            2
        );
    }

    #[test]
    fn rejects_partial_summary_overlap_and_merges_whole_summaries() {
        let mut log = Log::new();
        let t = turn(1);
        log.turn_start(t);
        let _u = log.user(t, "go");
        let (_b0, b0_first, b0_last) = log.tool_block(t, "a", "print(0)", "zero result padding");
        let (_b1, b1_first, b1_last) = log.tool_block(t, "b", "print(1)", "one result padding");
        let (_b2, b2_first, b2_last) = log.tool_block(t, "c", "print(2)", "two result padding");
        let (_b3, b3_first, b3_last) = log.tool_block(t, "d", "print(3)", "three result padding");
        let mut shadowed = block_seqs(b0_first, b0_last);
        shadowed.extend(block_seqs(b1_first, b1_last));
        shadowed.extend(block_seqs(b2_first, b2_last));
        shadowed.extend(block_seqs(b3_first, b3_last));
        let s1_seq = log.committed_summary(
            5,
            BlockRange::new(BlockId::new(0), BlockId::new(3)).unwrap(),
            b0_first,
            shadowed,
            "S1 summary text with enough characters",
        );
        let (_b4, b4_first, b4_last) = log.tool_block(t, "e", "print(4)", "four result padding");
        let (_b5, b5_first, b5_last) = log.tool_block(t, "f", "print(5)", "five result padding");
        let events = log.events;
        let id = compaction(9);
        for (from, to) in [(1, 2), (0, 2), (2, 4)] {
            let error = validate_compaction(
                &events,
                &compact_args(vec![remove_range(from, to, "merged")], None),
                max_chars(),
                id,
            )
            .unwrap_err();
            let message = error.to_string();
            match error {
                ToolError::Compaction(CompactionError::PartialSummaryOverlap { conflict }) => {
                    assert_eq!(
                        conflict,
                        BlockRange::new(BlockId::new(0), BlockId::new(3)).unwrap()
                    );
                    assert!(
                        message.contains("start at the summary's start or after its end"),
                        "guidance tells the model how to avoid partial overlap: {message}"
                    );
                }
                other => panic!("expected partial summary overlap, got {other:?}"),
            }
        }
        let merge_only = validate_compaction(
            &events,
            &compact_args(vec![remove_range(0, 3, "merged")], None),
            max_chars(),
            id,
        )
        .unwrap();
        let summary = plan_middle(&merge_only)
            .iter()
            .find_map(|event| match event {
                SessionEvent::CompactionSummary {
                    block_range,
                    anchor_seq,
                    shadowed_seqs,
                    chars,
                    ..
                } => Some((*block_range, *anchor_seq, shadowed_seqs.clone(), *chars)),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            summary.0,
            BlockRange::new(BlockId::new(0), BlockId::new(3)).unwrap()
        );
        assert_eq!(summary.1, b0_first);
        assert!(summary.2.contains(&s1_seq));
        assert!(summary.2.contains(&b0_first));
        assert!(summary.2.contains(&b3_last));
        assert_eq!(summary.3, 6);
        let merge_all = validate_compaction(
            &events,
            &compact_args(vec![remove_range(0, 5, "all")], None),
            max_chars(),
            id,
        )
        .unwrap();
        let all_summary = plan_middle(&merge_all)
            .iter()
            .find_map(|event| match event {
                SessionEvent::CompactionSummary {
                    block_range,
                    anchor_seq,
                    shadowed_seqs,
                    ..
                } => Some((*block_range, *anchor_seq, shadowed_seqs.clone())),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            all_summary.0,
            BlockRange::new(BlockId::new(0), BlockId::new(5)).unwrap()
        );
        assert_eq!(all_summary.1, b0_first);
        assert!(all_summary.2.contains(&s1_seq));
        for seq in block_seqs(b4_first, b4_last)
            .into_iter()
            .chain(block_seqs(b5_first, b5_last))
        {
            assert!(all_summary.2.contains(&seq));
        }
        let tail = validate_compaction(
            &events,
            &compact_args(vec![remove_range(4, 5, "tail")], None),
            max_chars(),
            id,
        )
        .unwrap();
        let tail_summary = plan_middle(&tail)
            .iter()
            .find_map(|event| match event {
                SessionEvent::CompactionSummary {
                    block_range,
                    anchor_seq,
                    ..
                } => Some((*block_range, *anchor_seq)),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            tail_summary.0,
            BlockRange::new(BlockId::new(4), BlockId::new(5)).unwrap()
        );
        assert_eq!(tail_summary.1, b4_first);
        assert!(!tail.replaced_head);
    }

    #[test]
    fn head_absorption_applies_iff_from_b0_and_respects_protected_messages() {
        let mut log = Log::new();
        let t1 = turn(1);
        let t2 = turn(2);
        let t3 = turn(3);
        log.turn_start(t1);
        let reset_seq = log.reset(ResetReason::Timeout);
        let u1 = log.user(t1, "first prompt");
        let (_b0, b0_first, b0_last) = log.tool_block(t1, "a", "print(0)", "zero padding result");
        let (_b1, b1_first, b1_last) = log.tool_block(t1, "b", "print(1)", "one padding result");
        log.turn_end(t1, TurnEndReason::Complete);
        log.turn_start(t2);
        let u2 = log.user(t2, "second prompt");
        let (_b2, b2_first, b2_last) = log.tool_block(t2, "c", "print(2)", "two padding result");
        let (_b3, b3_first, b3_last) = log.tool_block(t2, "d", "print(3)", "three padding result");
        log.turn_end(t2, TurnEndReason::Complete);
        log.turn_start(t3);
        let u3 = log.user(t3, "active prompt");
        let events = log.events.clone();
        let id = compaction(9);

        let middle = validate_compaction(
            &events,
            &compact_args(vec![remove_range(1, 2, "middle")], None),
            max_chars(),
            id,
        )
        .unwrap();
        let middle_summary = plan_middle(&middle)
            .iter()
            .find_map(|event| match event {
                SessionEvent::CompactionSummary {
                    anchor_seq,
                    shadowed_seqs,
                    ..
                } => Some((*anchor_seq, shadowed_seqs.clone())),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            middle_summary.0, b1_first,
            "no head absorption when from != b0"
        );
        assert!(
            !middle_summary.1.contains(&u1),
            "leading user is not absorbed"
        );
        assert!(!middle_summary.1.contains(&reset_seq));
        assert!(middle_summary.1.contains(&u2), "interior user is folded");
        for seq in block_seqs(b1_first, b1_last)
            .into_iter()
            .chain(block_seqs(b2_first, b2_last))
        {
            assert!(middle_summary.1.contains(&seq));
        }
        assert!(!middle.replaced_head);

        let head = validate_compaction(
            &events,
            &compact_args(vec![remove_range(0, 2, "head")], None),
            max_chars(),
            id,
        )
        .unwrap();
        let head_summary = plan_middle(&head)
            .iter()
            .find_map(|event| match event {
                SessionEvent::CompactionSummary {
                    block_range,
                    anchor_seq,
                    shadowed_seqs,
                    ..
                } => Some((*block_range, *anchor_seq, shadowed_seqs.clone())),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            head_summary.0,
            BlockRange::new(BlockId::new(0), BlockId::new(2)).unwrap()
        );
        assert_eq!(
            head_summary.1, reset_seq,
            "head absorption anchors at earliest absorbed seq"
        );
        for seq in [reset_seq, u1, u2] {
            assert!(
                head_summary.2.contains(&seq),
                "head summary must shadow seq {}",
                seq.0
            );
        }
        assert!(
            !head_summary.2.contains(&u3),
            "active user is never shadowed"
        );
        assert!(head.replaced_head);

        // Protected message between selected blocks rejects the crossing span.
        let mut crossing = Log::new();
        let c1 = turn(4);
        let c2 = turn(5);
        crossing.turn_start(c1);
        let cu1 = crossing.user(c1, "old prompt");
        let (_cb0, cb0_first, cb0_last) = crossing.tool_block(c1, "a", "print(0)", "zero padding");
        let (_cb1, cb1_first, cb1_last) = crossing.tool_block(c1, "b", "print(1)", "one padding");
        crossing.turn_end(c1, TurnEndReason::Complete);
        crossing.turn_start(c2);
        let cu2 = crossing.user(c2, "active prompt");
        let (_cb2, cb2_first, cb2_last) = crossing.tool_block(c2, "c", "print(2)", "two padding");
        let (_cb3, cb3_first, cb3_last) = crossing.tool_block(c2, "d", "print(3)", "three padding");
        let crossing_events = crossing.events.clone();
        let boundary = validate_compaction(
            &crossing_events,
            &compact_args(vec![remove_range(0, 3, "cross")], None),
            max_chars(),
            id,
        )
        .unwrap_err();
        assert!(matches!(
            boundary,
            ToolError::Compaction(CompactionError::ProtectedBoundary { protected_seq })
                if protected_seq == cu2
        ));
        let split = validate_compaction(
            &crossing_events,
            &compact_args(
                vec![remove_range(0, 1, "left"), remove_range(2, 3, "right")],
                None,
            ),
            max_chars(),
            id,
        )
        .unwrap();
        let split_summaries: Vec<(BlockRange, Seq, Vec<Seq>)> = plan_middle(&split)
            .iter()
            .filter_map(|event| match event {
                SessionEvent::CompactionSummary {
                    block_range,
                    anchor_seq,
                    shadowed_seqs,
                    ..
                } => Some((*block_range, *anchor_seq, shadowed_seqs.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(split_summaries.len(), 2);
        assert_eq!(
            split_summaries[0].0,
            BlockRange::new(BlockId::new(0), BlockId::new(1)).unwrap()
        );
        assert_eq!(
            split_summaries[0].1, cu1,
            "left span absorbs the old leading user"
        );
        assert!(split_summaries[0].2.contains(&cu1));
        assert!(!split_summaries[0].2.contains(&cu2));
        assert_eq!(
            split_summaries[1].0,
            BlockRange::new(BlockId::new(2), BlockId::new(3)).unwrap()
        );
        assert_eq!(split_summaries[1].1, cb2_first);
        assert!(!split_summaries[1].2.contains(&cu2));
        assert!(split.replaced_head);
        let _ = (cb0_last, cb1_first, cb1_last, cb2_last, cb3_first, cb3_last);

        // An active user message immediately before b0 stops head absorption.
        let mut immediate = Log::new();
        let it = turn(6);
        immediate.turn_start(it);
        let iu = immediate.user(it, "active prompt");
        let (_ib0, ib0_first, ib0_last) = immediate.tool_block(it, "a", "print(0)", "zero padding");
        let immediate_events = immediate.events;
        let immediate_plan = validate_compaction(
            &immediate_events,
            &compact_args(vec![remove_range(0, 0, "head")], None),
            max_chars(),
            id,
        )
        .unwrap();
        let immediate_summary = plan_middle(&immediate_plan)
            .iter()
            .find_map(|event| match event {
                SessionEvent::CompactionSummary {
                    anchor_seq,
                    shadowed_seqs,
                    ..
                } => Some((*anchor_seq, shadowed_seqs.clone())),
                _ => None,
            })
            .unwrap();
        assert_eq!(immediate_summary.0, ib0_first);
        assert!(!immediate_summary.1.contains(&iu));
        for seq in block_seqs(ib0_first, ib0_last) {
            assert!(immediate_summary.1.contains(&seq));
        }
        let _ = (b0_first, b0_last, b3_first, b3_last, cb0_first, cb0_last);
    }

    #[test]
    fn leading_summary_is_not_swallowed_unless_b0_is_selected() {
        let mut log = Log::new();
        let t1 = turn(1);
        let t2 = turn(2);
        log.turn_start(t1);
        let u1 = log.user(t1, "first prompt");
        let (_b0, b0_first, b0_last) = log.tool_block(t1, "a", "print(0)", "zero padding result");
        let (_b1, b1_first, b1_last) = log.tool_block(t1, "b", "print(1)", "one padding result");
        let (_b2, b2_first, b2_last) = log.tool_block(t1, "c", "print(2)", "two padding result");
        let mut shadowed = block_seqs(b0_first, b0_last);
        shadowed.extend(block_seqs(b1_first, b1_last));
        let s1_seq = log.committed_summary(
            5,
            BlockRange::new(BlockId::new(0), BlockId::new(1)).unwrap(),
            b0_first,
            shadowed,
            "leading summary text",
        );
        log.turn_end(t1, TurnEndReason::Complete);
        log.turn_start(t2);
        let _u2 = log.user(t2, "second prompt");
        let events = log.events.clone();
        let id = compaction(9);

        let tail = validate_compaction(
            &events,
            &compact_args(vec![remove_range(2, 2, "tail")], None),
            max_chars(),
            id,
        )
        .unwrap();
        let tail_summary = plan_middle(&tail)
            .iter()
            .find_map(|event| match event {
                SessionEvent::CompactionSummary {
                    anchor_seq,
                    shadowed_seqs,
                    ..
                } => Some((*anchor_seq, shadowed_seqs.clone())),
                _ => None,
            })
            .unwrap();
        assert_eq!(tail_summary.0, b2_first);
        assert!(
            !tail_summary.1.contains(&s1_seq),
            "unselected leading summary survives"
        );
        assert!(
            !tail_summary.1.contains(&u1),
            "leading user before summary survives"
        );
        assert!(!tail.replaced_head);
        for seq in block_seqs(b2_first, b2_last) {
            assert!(tail_summary.1.contains(&seq));
        }

        let merge = validate_compaction(
            &events,
            &compact_args(vec![remove_range(0, 2, "merge")], None),
            max_chars(),
            id,
        )
        .unwrap();
        let merge_summary = plan_middle(&merge)
            .iter()
            .find_map(|event| match event {
                SessionEvent::CompactionSummary {
                    block_range,
                    anchor_seq,
                    shadowed_seqs,
                    ..
                } => Some((*block_range, *anchor_seq, shadowed_seqs.clone())),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            merge_summary.0,
            BlockRange::new(BlockId::new(0), BlockId::new(2)).unwrap()
        );
        assert_eq!(
            merge_summary.1, u1,
            "head absorption absorbs the leading user"
        );
        for seq in [u1, s1_seq, b0_first] {
            assert!(merge_summary.2.contains(&seq));
        }
        for seq in block_seqs(b1_first, b1_last)
            .into_iter()
            .chain(block_seqs(b2_first, b2_last))
        {
            assert!(merge_summary.2.contains(&seq));
        }
        assert!(merge.replaced_head);

        // Steady state: a summary that already absorbed U1 stays untouched by a tail range.
        let mut steady = Log::new();
        let st1 = turn(3);
        let st2 = turn(4);
        steady.turn_start(st1);
        let su1 = steady.user(st1, "first prompt");
        let (_sb0, sb0_first, sb0_last) =
            steady.tool_block(st1, "a", "print(0)", "zero padding result");
        let (_sb1, sb1_first, sb1_last) =
            steady.tool_block(st1, "b", "print(1)", "one padding result");
        steady.turn_end(st1, TurnEndReason::Complete);
        steady.turn_start(st2);
        let _su2 = steady.user(st2, "second prompt");
        let (_sb2, sb2_first, sb2_last) =
            steady.tool_block(st2, "c", "print(2)", "two padding result");
        let first = validate_compaction(
            &steady.events,
            &compact_args(vec![remove_range(0, 1, "absorbed")], None),
            max_chars(),
            id,
        )
        .unwrap();
        assert_eq!(
            plan_middle(&first)
                .iter()
                .find_map(|event| match event {
                    SessionEvent::CompactionSummary { anchor_seq, .. } => Some(*anchor_seq),
                    _ => None,
                })
                .unwrap(),
            su1
        );
        steady.append_plan(&first);
        let steady_events = steady.events.clone();
        let tail2 = validate_compaction(
            &steady_events,
            &compact_args(vec![remove_range(2, 2, "tail")], None),
            max_chars(),
            id,
        )
        .unwrap();
        let tail2_summary = plan_middle(&tail2)
            .iter()
            .find_map(|event| match event {
                SessionEvent::CompactionSummary {
                    anchor_seq,
                    shadowed_seqs,
                    ..
                } => Some((*anchor_seq, shadowed_seqs.clone())),
                _ => None,
            })
            .unwrap();
        assert_eq!(tail2_summary.0, sb2_first);
        assert!(!tail2_summary.1.contains(&su1));
        for seq in block_seqs(sb0_first, sb0_last)
            .into_iter()
            .chain(block_seqs(sb1_first, sb1_last))
        {
            assert!(!tail2_summary.1.contains(&seq));
        }
        let _ = (
            sb0_first, sb0_last, sb1_first, sb1_last, sb2_first, sb2_last,
        );
    }

    #[test]
    fn drop_tool_results_noop_combined_and_exact_shrink() {
        let mut log = Log::new();
        let t = turn(1);
        log.turn_start(t);
        let _u = log.user(t, "go");
        let _ = log.final_block(t, "final answer");
        let long_result = "result body long enough to matter ".repeat(10);
        let (_b1, b1_first, b1_last) = log.tool_block(t, "work", "print(1)", &long_result);
        let (_b2, _b2_first, _b2_last) =
            log.tool_block(t, "more", "print(2)", "second result long enough to matter");
        let result_seq = log
            .events
            .iter()
            .find_map(|env| {
                if env.seq.0 >= b1_first.0
                    && env.seq.0 <= b1_last.0
                    && matches!(env.event, SessionEvent::ToolResult { .. })
                {
                    Some(env.seq)
                } else {
                    None
                }
            })
            .unwrap();
        let events = log.events.clone();
        let id = compaction(9);
        let noop = validate_compaction(
            &events,
            &compact_args(vec![drop_range(0, 0)], None),
            max_chars(),
            id,
        )
        .unwrap_err();
        assert!(matches!(
            noop,
            ToolError::Compaction(CompactionError::Noop { .. })
        ));
        let drop_plan = validate_compaction(
            &events,
            &compact_args(vec![drop_range(1, 1)], None),
            max_chars(),
            id,
        )
        .unwrap();
        assert!(!drop_plan.replaced_head);
        assert!(drop_plan.chain_reset);
        let prune = plan_middle(&drop_plan)
            .iter()
            .find_map(|event| match event {
                SessionEvent::CompactionPrune {
                    target_seq, action, ..
                } => Some((*target_seq, action.clone())),
                _ => None,
            })
            .unwrap();
        assert_eq!(prune.0, result_seq);
        match &prune.1 {
            PruneAction::ToolResultsDropped {
                block_id,
                replacement_text,
            } => {
                assert_eq!(*block_id, BlockId::new(1));
                assert_eq!(
                    *replacement_text,
                    dropped_tool_result_placeholder(
                        BlockId::new(1),
                        &CallId::try_new("call_1".to_owned()).unwrap(),
                        result_seq
                    )
                );
                assert!(replacement_text.contains("block 1"));
                assert!(replacement_text.contains("call call_1"));
                assert!(replacement_text.contains(&format!("seq {}", result_seq.0)));
                assert!(replacement_text.contains("context.recall(block_id=\"block 1\")"));
            }
            other @ PruneAction::ImagesDropped { .. } => {
                panic!("expected tool-results-dropped prune, got {other:?}")
            }
        }
        log.append_plan(&drop_plan);
        let dropped_events = log.events.clone();
        let repeated = validate_compaction(
            &dropped_events,
            &compact_args(vec![drop_range(1, 1)], None),
            max_chars(),
            id,
        )
        .unwrap_err();
        assert!(matches!(
            repeated,
            ToolError::Compaction(CompactionError::Noop { .. })
        ));
        let combined_range = ContextCompactRange {
            from: BlockId::new(1),
            to: BlockId::new(1),
            drop_tool_results: Some(true),
            remove_block: Some(true),
            summary: Some("s".to_owned()),
        };
        let combined = validate_compaction(
            &dropped_events,
            &compact_args(vec![combined_range], None),
            max_chars(),
            id,
        )
        .unwrap();
        assert!(
            plan_middle(&combined)
                .iter()
                .all(|event| matches!(event, SessionEvent::CompactionSummary { .. })),
            "combined removal shadows the span and emits no separate prunes"
        );
        let combined_summary = plan_middle(&combined)
            .iter()
            .find_map(|event| match event {
                SessionEvent::CompactionSummary { shadowed_seqs, .. } => {
                    Some(shadowed_seqs.clone())
                }
                _ => None,
            })
            .unwrap();
        assert!(combined_summary.contains(&b1_first));
        assert!(combined_summary.contains(&b1_last));

        // Exact shrink check against the current projected chars (after the drop).
        let current_chars = live_block_chars(&dropped_events, BlockId::new(1));
        let original_chars = live_block_chars(&events, BlockId::new(1));
        assert!(current_chars < original_chars);
        let too_big = "x".repeat(usize::try_from(original_chars - 1).unwrap());
        let not_smaller = validate_compaction(
            &dropped_events,
            &compact_args(vec![remove_range(1, 1, &too_big)], None),
            max_chars(),
            id,
        )
        .unwrap_err();
        assert!(matches!(
            not_smaller,
            ToolError::Compaction(CompactionError::SummaryNotSmaller {
                summary_chars,
                span_chars,
            }) if summary_chars == original_chars - 1 && span_chars == current_chars
        ));
        let fits = "x".repeat(usize::try_from(current_chars - 1).unwrap());
        assert!(
            validate_compaction(
                &dropped_events,
                &compact_args(vec![remove_range(1, 1, &fits)], None),
                max_chars(),
                id,
            )
            .is_ok()
        );
        let unicode_summary = "é".repeat(usize::try_from(current_chars).unwrap());
        let unicode_error = validate_compaction(
            &dropped_events,
            &compact_args(vec![remove_range(1, 1, &unicode_summary)], None),
            max_chars(),
            id,
        )
        .unwrap_err();
        assert!(matches!(
            unicode_error,
            ToolError::Compaction(CompactionError::SummaryNotSmaller {
                summary_chars,
                ..
            }) if summary_chars == current_chars
        ));
        let tiny_max = NonZeroU64::new(10).unwrap();
        let oversized = validate_compaction(
            &dropped_events,
            &compact_args(vec![remove_range(1, 1, "01234567890")], None),
            tiny_max,
            id,
        )
        .unwrap_err();
        assert!(matches!(
            oversized,
            ToolError::Compaction(CompactionError::SummaryTooLarge {
                summary_chars: 11,
                limit,
            }) if limit == tiny_max
        ));
    }

    #[test]
    fn image_shadowing_waives_shrink_check() {
        let mut with_image = Log::new();
        let t1 = turn(1);
        let t2 = turn(2);
        with_image.turn_start(t1);
        let u1 = with_image.user_with_image(t1, "hi", image(Some("pic.png")));
        let (_b0, b0_first, b0_last) = with_image.tool_block(t1, "w", "print(0)", "r");
        with_image.turn_end(t1, TurnEndReason::Complete);
        with_image.turn_start(t2);
        let _u2 = with_image.user(t2, "next");
        let events = with_image.events.clone();
        let id = compaction(9);
        let long_summary = "x".repeat(200);
        let plan = validate_compaction(
            &events,
            &compact_args(vec![remove_range(0, 0, &long_summary)], None),
            max_chars(),
            id,
        )
        .unwrap();
        let summary = plan_middle(&plan)
            .iter()
            .find_map(|event| match event {
                SessionEvent::CompactionSummary {
                    shadowed_seqs,
                    chars,
                    ..
                } => Some((shadowed_seqs.clone(), *chars)),
                _ => None,
            })
            .unwrap();
        assert_eq!(summary.1, 200);
        assert!(
            summary.0.contains(&u1),
            "head absorption folds the image user message"
        );
        for seq in block_seqs(b0_first, b0_last) {
            assert!(summary.0.contains(&seq));
        }

        let mut without_image = Log::new();
        let wt1 = turn(3);
        let wt2 = turn(4);
        without_image.turn_start(wt1);
        let _wu1 = without_image.user(wt1, "hi");
        let (_wb0, _wb0_first, _wb0_last) = without_image.tool_block(wt1, "w", "print(0)", "r");
        without_image.turn_end(wt1, TurnEndReason::Complete);
        without_image.turn_start(wt2);
        let _wu2 = without_image.user(wt2, "next");
        let error = validate_compaction(
            &without_image.events,
            &compact_args(vec![remove_range(0, 0, &long_summary)], None),
            max_chars(),
            id,
        )
        .unwrap_err();
        assert!(matches!(
            error,
            ToolError::Compaction(CompactionError::SummaryNotSmaller { .. })
        ));
    }

    #[test]
    fn drop_images_before_handles_blocks_active_protected_and_zero_match() {
        let mut log = Log::new();
        let t1 = turn(1);
        let t2 = turn(2);
        let t3 = turn(3);
        log.turn_start(t1);
        let u1 = log.user_with_image(t1, "turn1 text", image(Some("pic-a.png")));
        let (_b0, b0_first, _b0_last) = log.tool_block(t1, "a", "print(0)", "zero padding");
        log.turn_end(t1, TurnEndReason::Complete);
        log.turn_start(t2);
        let u2 = log.user_with_image(t2, "turn2 text", image(Some("pic-b.png")));
        let (_b1, b1_first, _b1_last) = log.tool_block(t2, "b", "print(1)", "one padding");
        log.turn_end(t2, TurnEndReason::Complete);
        log.turn_start(t3);
        let u3 = log.user_with_image(t3, "turn3 text", image(Some("pic-c.png")));
        let events = log.events.clone();
        let id = compaction(9);

        let before_b1 = validate_compaction(
            &events,
            &compact_args(
                Vec::new(),
                Some(ImageDropCutoff::BeforeBlock(BlockId::new(1))),
            ),
            max_chars(),
            id,
        )
        .unwrap();
        let prunes: Vec<(Seq, PruneAction)> = plan_middle(&before_b1)
            .iter()
            .filter_map(|event| match event {
                SessionEvent::CompactionPrune {
                    target_seq, action, ..
                } => Some((*target_seq, action.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(prunes.len(), 2);
        assert_eq!(prunes[0].0, u1);
        assert_eq!(prunes[1].0, u2);
        match &prunes[0].1 {
            PruneAction::ImagesDropped { replacement } => {
                assert_eq!(replacement.len(), 2);
                assert_eq!(
                    replacement[0],
                    UserContentPart::Text {
                        text: "turn1 text".to_owned(),
                    }
                );
                match &replacement[1] {
                    UserContentPart::Text { text } => {
                        assert!(text.contains("pic-a.png"));
                        assert!(text.contains("image/png"));
                        assert!(text.contains("123 bytes"));
                    }
                    other @ UserContentPart::Image(_) => {
                        panic!("expected text placeholder, got {other:?}")
                    }
                }
            }
            other @ PruneAction::ToolResultsDropped { .. } => {
                panic!("expected images-dropped prune, got {other:?}")
            }
        }
        assert!(!before_b1.replaced_head);
        let _ = (b0_first, b1_first);

        let before_b0 = validate_compaction(
            &events,
            &compact_args(
                Vec::new(),
                Some(ImageDropCutoff::BeforeBlock(BlockId::new(0))),
            ),
            max_chars(),
            id,
        )
        .unwrap();
        let before_b0_targets: Vec<Seq> = plan_middle(&before_b0)
            .iter()
            .filter_map(|event| match event {
                SessionEvent::CompactionPrune { target_seq, .. } => Some(*target_seq),
                _ => None,
            })
            .collect();
        assert_eq!(before_b0_targets, vec![u1]);

        let before_active = validate_compaction(
            &events,
            &compact_args(Vec::new(), Some(ImageDropCutoff::BeforeActive)),
            max_chars(),
            id,
        )
        .unwrap();
        let active_targets: Vec<Seq> = plan_middle(&before_active)
            .iter()
            .filter_map(|event| match event {
                SessionEvent::CompactionPrune { target_seq, .. } => Some(*target_seq),
                _ => None,
            })
            .collect();
        assert_eq!(active_targets, vec![u1, u2]);
        assert!(!active_targets.contains(&u3));

        let unknown = validate_compaction(
            &events,
            &compact_args(
                Vec::new(),
                Some(ImageDropCutoff::BeforeBlock(BlockId::new(9))),
            ),
            max_chars(),
            id,
        )
        .unwrap_err();
        assert!(matches!(
            unknown,
            ToolError::Compaction(CompactionError::UnknownBlock { block_id })
                if block_id == "block 9"
        ));

        // Protected active user message is never image-dropped even when before the cutoff.
        let mut protected = Log::new();
        let pt = turn(4);
        protected.turn_start(pt);
        let pu = protected.user_with_image(pt, "protected", image(Some("p.png")));
        let _ = protected.tool_block(pt, "a", "print(0)", "zero padding");
        let protected_error = validate_compaction(
            &protected.events,
            &compact_args(
                Vec::new(),
                Some(ImageDropCutoff::BeforeBlock(BlockId::new(0))),
            ),
            max_chars(),
            id,
        )
        .unwrap_err();
        assert!(matches!(
            protected_error,
            ToolError::Compaction(CompactionError::Noop { .. })
        ));
        let _ = pu;

        // Zero-match cutoff on text-only history.
        let mut text_only = Log::new();
        let tt1 = turn(5);
        let tt2 = turn(6);
        text_only.turn_start(tt1);
        let _ = text_only.user(tt1, "no images");
        let _ = text_only.tool_block(tt1, "a", "print(0)", "zero padding");
        text_only.turn_end(tt1, TurnEndReason::Complete);
        text_only.turn_start(tt2);
        let _ = text_only.user(tt2, "next");
        let zero = validate_compaction(
            &text_only.events,
            &compact_args(
                Vec::new(),
                Some(ImageDropCutoff::BeforeBlock(BlockId::new(0))),
            ),
            max_chars(),
            id,
        )
        .unwrap_err();
        assert!(matches!(
            zero,
            ToolError::Compaction(CompactionError::Noop { .. })
        ));

        // A completed block id remains a valid cutoff after its content was shadowed.
        let mut removed = Log::new();
        let rt1 = turn(7);
        let rt2 = turn(8);
        removed.turn_start(rt1);
        let ru1 = removed.user_with_image(rt1, "old", image(Some("old.png")));
        let (_rb0, rb0_first, rb0_last) = removed.tool_block(rt1, "a", "print(0)", "zero padding");
        let _ = removed.committed_summary(
            4,
            BlockRange::new(BlockId::new(0), BlockId::new(0)).unwrap(),
            rb0_first,
            block_seqs(rb0_first, rb0_last),
            "shadowed block",
        );
        removed.turn_end(rt1, TurnEndReason::Complete);
        removed.turn_start(rt2);
        let _ = removed.user(rt2, "active");
        let removed_plan = validate_compaction(
            &removed.events,
            &compact_args(
                Vec::new(),
                Some(ImageDropCutoff::BeforeBlock(BlockId::new(0))),
            ),
            max_chars(),
            id,
        )
        .unwrap();
        let removed_targets: Vec<Seq> = plan_middle(&removed_plan)
            .iter()
            .filter_map(|event| match event {
                SessionEvent::CompactionPrune { target_seq, .. } => Some(*target_seq),
                _ => None,
            })
            .collect();
        assert_eq!(removed_targets, vec![ru1]);

        // Combining drop_images_before with a summary that shadows the image message emits no
        // separate image prune event for the shadowed message.
        let mut combined = Log::new();
        let ct1 = turn(9);
        let ct2 = turn(10);
        combined.turn_start(ct1);
        let cu1 = combined.user_with_image(ct1, "hi", image(Some("combo.png")));
        let (_cb0, _cb0_first, _cb0_last) =
            combined.tool_block(ct1, "a", "print(0)", "zero padding");
        combined.turn_end(ct1, TurnEndReason::Complete);
        combined.turn_start(ct2);
        let _ = combined.user(ct2, "active");
        let (_cb1, cb1_first, _cb1_last) = combined.tool_block(ct2, "b", "print(1)", "one padding");
        let combined_plan = validate_compaction(
            &combined.events,
            &compact_args(
                vec![remove_range(0, 0, "s")],
                Some(ImageDropCutoff::BeforeBlock(BlockId::new(1))),
            ),
            max_chars(),
            id,
        )
        .unwrap();
        assert!(
            plan_middle(&combined_plan)
                .iter()
                .all(|event| matches!(event, SessionEvent::CompactionSummary { .. })),
            "shadowed image message needs no separate prune"
        );
        let _ = (cu1, cb1_first);
    }

    #[test]
    fn merging_summaries_records_transitive_closure_and_anchor() {
        let mut log = Log::new();
        let t1 = turn(1);
        let t2 = turn(2);
        log.turn_start(t1);
        let u1 = log.user(t1, "first prompt");
        let (_b0, b0_first, b0_last) = log.tool_block(t1, "a", "print(0)", "zero padding result");
        let (_b1, b1_first, b1_last) = log.tool_block(t1, "b", "print(1)", "one padding result");
        let (_b2, b2_first, b2_last) = log.tool_block(t1, "c", "print(2)", "two padding result");
        let (_b3, b3_first, b3_last) = log.tool_block(t1, "d", "print(3)", "three padding result");
        log.turn_end(t1, TurnEndReason::Complete);
        log.turn_start(t2);
        let _u2 = log.user(t2, "second prompt");
        let id = compaction(9);
        let s1_plan = validate_compaction(
            &log.events,
            &compact_args(vec![remove_range(0, 1, "summary-one")], None),
            max_chars(),
            id,
        )
        .unwrap();
        log.append_plan(&s1_plan);
        let s1_event_seq = log
            .events
            .iter()
            .rev()
            .find_map(|env| match &env.event {
                SessionEvent::CompactionSummary { .. } => Some(env.seq),
                _ => None,
            })
            .unwrap();
        let s2_plan = validate_compaction(
            &log.events,
            &compact_args(vec![remove_range(2, 3, "summary-two")], None),
            max_chars(),
            id,
        )
        .unwrap();
        log.append_plan(&s2_plan);
        let s2_event_seq = log
            .events
            .iter()
            .rev()
            .find_map(|env| match &env.event {
                SessionEvent::CompactionSummary { .. } => Some(env.seq),
                _ => None,
            })
            .unwrap();
        let merge = validate_compaction(
            &log.events,
            &compact_args(vec![remove_range(0, 3, "merged")], None),
            max_chars(),
            id,
        )
        .unwrap();
        let merged = plan_middle(&merge)
            .iter()
            .find_map(|event| match event {
                SessionEvent::CompactionSummary {
                    block_range,
                    anchor_seq,
                    shadowed_seqs,
                    chars,
                    ..
                } => Some((*block_range, *anchor_seq, shadowed_seqs.clone(), *chars)),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            merged.0,
            BlockRange::new(BlockId::new(0), BlockId::new(3)).unwrap()
        );
        assert_eq!(
            merged.1, u1,
            "merged summary anchors at the earliest shadowed seq"
        );
        assert_eq!(merged.3, 6);
        assert!(merged.2.contains(&s1_event_seq));
        assert!(merged.2.contains(&s2_event_seq));
        assert!(merged.2.contains(&u1));
        assert!(merged.2.contains(&b0_first));
        for seq in block_seqs(b1_first, b1_last)
            .into_iter()
            .chain(block_seqs(b2_first, b2_last))
            .chain(block_seqs(b3_first, b3_last))
        {
            assert!(merged.2.contains(&seq));
        }
        assert!(merge.replaced_head);
        assert_eq!(
            plan_middle(&merge)
                .iter()
                .filter(|event| matches!(event, SessionEvent::CompactionSummary { .. }))
                .count(),
            1
        );
        let _ = (b0_last, b3_last, s2_plan);
    }

    #[test]
    fn summary_span_counts_interior_user_reset_and_block_chars() {
        let mut log = Log::new();
        let t1 = turn(1);
        let t2 = turn(2);
        let t3 = turn(3);
        log.turn_start(t1);
        let _u1 = log.user(t1, "first prompt");
        let (_b0, _b0_first, _b0_last) = log.tool_block(t1, "a", "print(0)", "zero padding result");
        let (_b1, b1_first, b1_last) = log.tool_block(t1, "b", "print(1)", "one padding result");
        log.turn_end(t1, TurnEndReason::Complete);
        log.turn_start(t2);
        let u2 = log.user(t2, "turn two prompt");
        let (_b2, b2_first, b2_last) = log.tool_block(t2, "c", "print(2)", "two padding result");
        let reset_seq = log.reset(ResetReason::Timeout);
        let (_b3, b3_first, b3_last) = log.tool_block(t2, "d", "print(3)", "three padding result");
        log.turn_end(t2, TurnEndReason::Complete);
        log.turn_start(t3);
        let _u3 = log.user(t3, "active prompt");
        let events = log.events;
        let origin = projection_origin();
        let history = ProjectionEngine::derive_model_history(&events, &origin, None);
        let compaction_map = derive_active_compaction_map(&events);
        let span = build_summary_span(
            &events,
            &history,
            &compaction_map,
            &[BlockId::new(1), BlockId::new(2), BlockId::new(3)],
            &[],
            false,
        )
        .unwrap();
        assert_eq!(
            span.block_range,
            BlockRange::new(BlockId::new(1), BlockId::new(3)).unwrap()
        );
        assert_eq!(span.anchor_seq, b1_first);
        assert!(!span.shadows_images);
        let mut expected = live_block_chars(&events, BlockId::new(1))
            + live_block_chars(&events, BlockId::new(2))
            + live_block_chars(&events, BlockId::new(3));
        expected += u64::try_from("turn two prompt".chars().count()).unwrap();
        expected +=
            u64::try_from(runtime_notice_text(ResetReason::Timeout).chars().count()).unwrap();
        assert_eq!(span.removed_chars, expected);
        assert!(span.shadowed_seqs.contains(&u2));
        assert!(span.shadowed_seqs.contains(&reset_seq));
        for seq in block_seqs(b1_first, b1_last)
            .into_iter()
            .chain(block_seqs(b2_first, b2_last))
            .chain(block_seqs(b3_first, b3_last))
        {
            assert!(span.shadowed_seqs.contains(&seq));
        }
    }
}
