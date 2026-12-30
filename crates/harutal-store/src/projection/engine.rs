//! Model-history projection engine internals.

use super::*;

#[derive(Debug, Clone)]
pub(super) struct BlockRecord {
    pub(super) block_id: BlockId,
    pub(super) first_seq: Seq,
    pub(super) last_seq: Seq,
    pub(super) tools: BTreeMap<ToolName, u32>,
    pub(super) preview: String,
}

#[derive(Debug, Clone)]
pub(super) struct BlockAux {
    pub(super) shadowed: bool,
    pub(super) altered: bool,
    pub(super) crash_recovered: bool,
}

pub(super) const PROVIDER_ITEM_DROP_SHADOWED: &str = "shadowed";
pub(super) const PROVIDER_ITEM_DROP_ALTERED: &str = "altered";
pub(super) const PROVIDER_ITEM_DROP_CRASH_RECOVERED: &str = "crash_recovered";
pub(super) const PROVIDER_ITEM_DROP_BLOCK_MISSING: &str = "block_missing";
pub(super) const PROVIDER_ITEM_DROP_ORIGIN_MISMATCH: &str = "origin_mismatch";

fn provider_item_kind(item: &ProviderItem) -> &'static str {
    let payload = item.payload.as_value();
    if let Some(item_type) = payload.get("type").and_then(|value| value.as_str()) {
        return match item_type {
            "reasoning" => "reasoning",
            "message" => "message",
            "function_call" | "function_call_output" | "tool_call_extras" => "tool_call",
            _ => "opaque",
        };
    }
    if payload.get("reasoning_content").is_some() || payload.get("reasoning").is_some() {
        "reasoning"
    } else {
        "opaque"
    }
}

pub(super) fn record_provider_item_drop<'a>(
    drops: &mut Vec<ProviderItemDrop>,
    seq: Seq,
    block_id: Option<BlockId>,
    reason: &'static str,
    items: impl IntoIterator<Item = &'a ProviderItem>,
) {
    let mut count = 0usize;
    let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
    for item in items {
        count = count.saturating_add(1);
        let entry = kinds
            .entry(provider_item_kind(item).to_owned())
            .or_default();
        *entry = entry.saturating_add(1);
    }
    if count > 0 {
        drops.push(ProviderItemDrop {
            seq,
            block_id,
            reason: reason.to_owned(),
            count,
            kinds,
        });
    }
}

#[derive(Debug, Clone)]
pub(super) struct OuterCallRecord {
    pub(super) seq: Seq,
}

pub(super) fn collect_blocks(events: &[EventEnvelope]) -> BTreeMap<BlockId, BlockRecord> {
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

pub(super) fn build_seq_to_block(
    blocks: &BTreeMap<BlockId, BlockRecord>,
) -> BTreeMap<Seq, BlockId> {
    let mut map = BTreeMap::new();
    for record in blocks.values() {
        for value in record.first_seq.0..=record.last_seq.0 {
            map.insert(Seq(value), record.block_id);
        }
    }
    map
}

pub(super) fn collect_outer_calls(events: &[EventEnvelope]) -> HashMap<CallId, OuterCallRecord> {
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

pub(super) fn build_block_aux(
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

pub(super) fn collect_last_outer_result_seqs(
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

pub(super) fn project(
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

    let memory = MemoryState::from_events(events);
    let runtime_notices: BTreeMap<Seq, String> = events
        .iter()
        .filter_map(|env| {
            if let SessionEvent::RuntimeReset { reason } = &env.event {
                let state = MemoryState::at_seq(events, env.seq);
                Some((env.seq, runtime_notice_text_with_memory(*reason, &state)))
            } else {
                None
            }
        })
        .collect();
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
                        seq_to_block.get(&event_seq).copied(),
                        PROVIDER_ITEM_DROP_SHADOWED,
                        provider_items.iter(),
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
                    &runtime_notices,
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
    let (session_cache, since_compaction_cache) = derive_cache_usage(events);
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
        session_cache,
        since_compaction_cache,
        images,
        active_reminder_tier,
        open_turn,
        provider_item_drops,
        memory,
    }
}

pub(super) fn push_summary_item(items: &mut Vec<HistoryItem>, summary: &ActiveSummary) {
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
pub(super) fn process_model_event(
    env: &EventEnvelope,
    compaction: &ActiveCompactionMap,
    seq_to_block: &BTreeMap<Seq, BlockId>,
    outer_calls: &HashMap<CallId, OuterCallRecord>,
    outer_calls_by_step: &HashMap<StepId, Vec<(Seq, OuterRunCodeCall)>>,
    block_aux: &BTreeMap<BlockId, BlockAux>,
    last_outer_result: &BTreeMap<BlockId, Seq>,
    runtime_notices: &BTreeMap<Seq, String>,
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
                    block_id,
                    PROVIDER_ITEM_DROP_SHADOWED,
                    provider_items.iter(),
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
                    block_id,
                    PROVIDER_ITEM_DROP_ORIGIN_MISMATCH,
                    mismatched.iter().copied(),
                );
                kept.into_iter().cloned().collect()
            } else {
                let reason = match block_state {
                    None => PROVIDER_ITEM_DROP_BLOCK_MISSING,
                    Some(aux) if aux.altered => PROVIDER_ITEM_DROP_ALTERED,
                    Some(aux) if aux.crash_recovered => PROVIDER_ITEM_DROP_CRASH_RECOVERED,
                    Some(_) => PROVIDER_ITEM_DROP_SHADOWED,
                };
                record_provider_item_drop(
                    provider_item_drops,
                    seq,
                    block_id,
                    reason,
                    provider_items.iter(),
                );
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
        SessionEvent::RuntimeNotice { text } => {
            if !emit || compaction.shadowed_seqs.contains(&seq) {
                return;
            }
            items.push(HistoryItem::RuntimeNotice { text: text.clone() });
        }
        SessionEvent::RuntimeReset { reason } => {
            if !emit || compaction.shadowed_seqs.contains(&seq) {
                return;
            }
            let notice = runtime_notices
                .get(&seq)
                .cloned()
                .unwrap_or_else(|| runtime_notice_text(*reason));
            if let Some(HistoryItem::ToolResult { suffix_notices, .. }) = items.last_mut() {
                suffix_notices.push(notice);
            } else {
                items.push(HistoryItem::RuntimeNotice { text: notice });
            }
        }
        _ => {}
    }
}

pub(super) fn derive_measured_tokens(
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
            SessionEvent::UserMessage { .. }
            | SessionEvent::RuntimeReset { .. }
            | SessionEvent::RuntimeNotice { .. } => {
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
pub(super) fn derive_last_usage(events: &[EventEnvelope]) -> (Option<u64>, Option<u64>) {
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

/// Returns token-weighted prompt-cache usage for the whole session and since the latest committed
/// compaction. Usage events without cache telemetry are excluded from both rates.
pub(super) fn derive_cache_usage(events: &[EventEnvelope]) -> (CacheUsage, CacheUsage) {
    let last_ok_compaction_end = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionEnd {
                status: CompactionStatus::Ok,
                ..
            } => Some(env.seq),
            _ => None,
        })
        .max_by_key(|seq| seq.0);
    let mut session = CacheUsage::default();
    let mut since_compaction = CacheUsage::default();
    for env in events {
        let SessionEvent::Usage {
            input_tokens,
            cached_input_tokens,
            ..
        } = &env.event
        else {
            continue;
        };
        session.record(*input_tokens, *cached_input_tokens);
        if last_ok_compaction_end.is_none_or(|end| env.seq.0 > end.0) {
            since_compaction.record(*input_tokens, *cached_input_tokens);
        }
    }
    (session, since_compaction)
}

pub(super) fn derive_active_reminder_tier(events: &[EventEnvelope]) -> Option<ReminderTier> {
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

pub(super) fn derive_open_turn(events: &[EventEnvelope]) -> Option<TurnId> {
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

pub(super) fn protected_user_seq(
    events: &[EventEnvelope],
    active_turn: Option<TurnId>,
) -> Option<Seq> {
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

pub(super) fn derive_chain(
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

pub(super) fn origin_change_reason(
    old: &OriginIdentity,
    new: &OriginIdentity,
) -> Option<ChainResetReason> {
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

pub(super) fn protocol_change_reason(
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
pub(super) enum ProtocolKind {
    ChatCompletions,
    ResponsesStateless,
    ResponsesStateful,
}

pub(super) fn protocol_kind(protocol: &RequestProtocol) -> ProtocolKind {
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
