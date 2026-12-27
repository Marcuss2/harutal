//! Timeline row model, row building, and collapse state.

use super::*;

pub(super) struct ProbeStep {
    pub(super) program: usize,
    pub(super) nested: Vec<usize>,
}

pub(super) enum RowKind {
    AppNotice(Notice),
    Instructions,
    Item(usize),
    ProgramGroup {
        program: usize,
        nested: Vec<usize>,
    },
    ProbeGroup {
        steps: Vec<ProbeStep>,
    },
    Streaming,
    Interrupted,
    SessionNotice(Notice),
    EmptyHint,
    ProviderDropSummary {
        total: usize,
        records: usize,
        reasons: BTreeMap<String, usize>,
    },
    FileEdits {
        id: String,
        files: Vec<FileEditStat>,
        block_id: Option<BlockId>,
    },
}

/// The block a timeline row belongs to, shown as a small badge while the row is hovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RowBlock {
    /// The row belongs to this completed block.
    Block(BlockId),
    /// The row is part of the pre-block-0 header: leading content before `block 0`.
    PreB0,
}

impl RowBlock {
    /// Returns the short badge label for this block reference.
    pub(super) fn label(self) -> String {
        match self {
            Self::Block(block_id) => block_id.to_string(),
            Self::PreB0 => "before block 0".to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TimelineCacheKey {
    pub(super) session_id: harutal_core::ids::SessionId,
    pub(super) durable_revision: u64,
    pub(super) timeline_len: usize,
    pub(super) has_streaming: bool,
    pub(super) interrupted: bool,
    pub(super) session_notices_len: usize,
    pub(super) app_notices_len: usize,
    pub(super) options: TimelineOptions,
}

pub(super) struct CachedTimelineRows {
    pub(super) key: TimelineCacheKey,
    pub(super) rows: Vec<RowKind>,
    pub(super) turn_entries: Vec<(usize, String)>,
    pub(super) block_seq_ranges: Vec<(Seq, Seq, BlockId)>,
    pub(super) first_block_seq: Option<Seq>,
}

pub(super) fn cached_timeline_rows(
    ctx: &egui::Context,
    app: &AppViewModel,
    session: &SessionViewModel,
    options: TimelineOptions,
) -> Arc<CachedTimelineRows> {
    let key = TimelineCacheKey {
        session_id: session.session_id,
        durable_revision: session.durable_revision(),
        timeline_len: session.timeline().len(),
        has_streaming: !session.streaming_text.is_empty()
            || !session.streaming_reasoning.is_empty(),
        interrupted: session.interrupted,
        session_notices_len: session.notices.len(),
        app_notices_len: app.notices.len(),
        options,
    };
    let cache_id = egui::Id::unique(("harutal_timeline_rows_cache", session.session_id));
    if let Some(cached) = ctx.data(|data| data.get_temp::<Arc<CachedTimelineRows>>(cache_id))
        && cached.key == key
    {
        return cached;
    }
    let rows = build_rows_with_options(app, session, options);
    let timeline = session.timeline();
    let mut turn_entries = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        if let RowKind::Item(item_index) = row
            && let Some(UiTimelineItem::UserMessage { content, .. }) = timeline.get(*item_index)
        {
            turn_entries.push((index, turn_preview(content)));
        }
    }
    let mut block_seq_ranges: Vec<(Seq, Seq, BlockId)> = session
        .block_summaries
        .values()
        .map(|summary| (summary.first_seq, summary.last_seq, summary.block_id))
        .collect();
    block_seq_ranges.sort_unstable_by_key(|(first, _, _)| *first);
    let first_block_seq = block_seq_ranges.first().map(|(first, _, _)| *first);
    let built = Arc::new(CachedTimelineRows {
        key,
        rows,
        turn_entries,
        block_seq_ranges,
        first_block_seq,
    });
    ctx.data_mut(|data| data.insert_temp(cache_id, Arc::clone(&built)));
    built
}

/// Returns the block a timeline row belongs to using O(log B) search over cached block seq ranges.
pub(super) fn row_block_cached(
    row: &RowKind,
    session: &SessionViewModel,
    cached: &CachedTimelineRows,
) -> Option<RowBlock> {
    let ranges = &cached.block_seq_ranges;
    let block_for_seq = |seq: Seq| -> Option<RowBlock> {
        let idx = ranges.partition_point(|(first, _, _)| *first <= seq);
        if let Some((first, last, block_id)) = idx.checked_sub(1).and_then(|i| ranges.get(i))
            && *first <= seq
            && seq <= *last
        {
            return Some(RowBlock::Block(*block_id));
        }
        match cached.first_block_seq {
            Some(first) if seq.0 < first.0 => Some(RowBlock::PreB0),
            _ => None,
        }
    };
    match row {
        RowKind::Instructions => Some(RowBlock::PreB0),
        RowKind::Item(index) => match session.timeline().get(*index)? {
            UiTimelineItem::AssistantMessage { block_id, seq, .. } => block_id
                .map(RowBlock::Block)
                .or_else(|| block_for_seq(*seq)),
            UiTimelineItem::Program { block_id, .. } => block_id.map(RowBlock::Block),
            UiTimelineItem::HostTool { block_id, seq, .. } => block_id
                .map(RowBlock::Block)
                .or_else(|| block_for_seq(*seq)),
            UiTimelineItem::UserMessage { seq, .. } => block_for_seq(*seq).or_else(|| {
                let idx = ranges.partition_point(|(first, _, _)| *first <= *seq);
                ranges
                    .get(idx)
                    .map(|(_, _, block_id)| RowBlock::Block(*block_id))
            }),
            UiTimelineItem::Approval { seq, .. }
            | UiTimelineItem::RuntimeReset { seq, .. }
            | UiTimelineItem::Retry { seq, .. }
            | UiTimelineItem::RequestFailure { seq, .. }
            | UiTimelineItem::Reminder { seq, .. }
            | UiTimelineItem::Diagnostic { seq, .. } => block_for_seq(*seq),
            UiTimelineItem::Compaction(_) => None,
        },
        RowKind::ProgramGroup { program, .. } => match session.timeline().get(*program)? {
            UiTimelineItem::Program { block_id, .. } => block_id.map(RowBlock::Block),
            _ => None,
        },
        RowKind::ProbeGroup { steps } => {
            let last = steps.last()?;
            match session.timeline().get(last.program)? {
                UiTimelineItem::Program { block_id, .. } => block_id.map(RowBlock::Block),
                _ => None,
            }
        }
        RowKind::FileEdits { block_id, .. } => block_id.map(RowBlock::Block),
        RowKind::AppNotice(_)
        | RowKind::Streaming
        | RowKind::Interrupted
        | RowKind::SessionNotice(_)
        | RowKind::EmptyHint
        | RowKind::ProviderDropSummary { .. } => None,
    }
}

/// Returns the block a timeline row belongs to, or the pre-block-0 header exception.
#[cfg(test)]
pub(super) fn row_block(row: &RowKind, session: &SessionViewModel) -> Option<RowBlock> {
    let summaries = &session.block_summaries;
    let first_block_seq = summaries.values().map(|summary| summary.first_seq).min();
    let block_for_seq = |seq: Seq| -> Option<RowBlock> {
        if let Some(summary) = summaries
            .values()
            .find(|summary| summary.first_seq <= seq && seq <= summary.last_seq)
        {
            return Some(RowBlock::Block(summary.block_id));
        }
        match first_block_seq {
            Some(first) if seq.0 < first.0 => Some(RowBlock::PreB0),
            _ => None,
        }
    };
    match row {
        RowKind::Instructions => Some(RowBlock::PreB0),
        RowKind::Item(index) => match session.timeline().get(*index)? {
            UiTimelineItem::AssistantMessage { block_id, seq, .. } => block_id
                .map(RowBlock::Block)
                .or_else(|| block_for_seq(*seq)),
            UiTimelineItem::Program { block_id, .. } => block_id.map(RowBlock::Block),
            UiTimelineItem::HostTool { block_id, seq, .. } => block_id
                .map(RowBlock::Block)
                .or_else(|| block_for_seq(*seq)),
            UiTimelineItem::UserMessage { seq, .. } => block_for_seq(*seq).or_else(|| {
                // A user message precedes the block that answers it.
                summaries
                    .values()
                    .filter(|summary| summary.first_seq > *seq)
                    .min_by_key(|summary| summary.first_seq)
                    .map(|summary| RowBlock::Block(summary.block_id))
            }),
            UiTimelineItem::Approval { seq, .. }
            | UiTimelineItem::RuntimeReset { seq, .. }
            | UiTimelineItem::Retry { seq, .. }
            | UiTimelineItem::RequestFailure { seq, .. }
            | UiTimelineItem::Reminder { seq, .. }
            | UiTimelineItem::Diagnostic { seq, .. } => block_for_seq(*seq),
            UiTimelineItem::Compaction(_) => None,
        },
        RowKind::ProgramGroup { program, .. } => match session.timeline().get(*program)? {
            UiTimelineItem::Program { block_id, .. } => block_id.map(RowBlock::Block),
            _ => None,
        },
        RowKind::ProbeGroup { steps } => {
            let last = steps.last()?;
            match session.timeline().get(last.program)? {
                UiTimelineItem::Program { block_id, .. } => block_id.map(RowBlock::Block),
                _ => None,
            }
        }
        RowKind::FileEdits { block_id, .. } => block_id.map(RowBlock::Block),
        RowKind::AppNotice(_)
        | RowKind::Streaming
        | RowKind::Interrupted
        | RowKind::SessionNotice(_)
        | RowKind::EmptyHint
        | RowKind::ProviderDropSummary { .. } => None,
    }
}

/// Paints the small hover badge naming the block a row belongs to.
pub(super) fn paint_row_block_badge(ui: &Ui, row_rect: Rect, block: RowBlock) -> Rect {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let label = block.label();
    let font = egui::FontId::monospace(11.0);
    let text_color = theme.fg_muted;
    let galley = ui.painter().layout_no_wrap(label, font, text_color);
    let padding = egui::vec2(5.0, 2.0);
    let size = galley.size() + padding * 2.0;
    let pos = egui::pos2(row_rect.right() - size.x - 6.0, row_rect.top() + 3.0);
    let badge = Rect::from_min_size(pos, size);
    let painter = ui.painter();
    painter.rect_filled(badge, f32::from(CORNER_RADIUS_PX), theme.code_bg);
    painter.rect_stroke(
        badge,
        f32::from(CORNER_RADIUS_PX),
        Stroke::new(1.0, theme.border),
        egui::StrokeKind::Inside,
    );
    painter.galley(badge.min + padding, galley, text_color);
    badge
}

impl RowBlock {
    /// Returns the hover hint explaining what clicking the badge copies.
    pub(super) fn copy_hint(self) -> String {
        match self {
            Self::Block(block_id) => {
                format!("Click to copy {block_id}\ncontext.recall(block_id=\"{block_id}\")")
            }
            Self::PreB0 => {
                "the header before block 0 (instructions, leading user messages, runtime resets) — not part of a block".to_owned()
            }
        }
    }
}

/// Added/removed line counts and latest diff for one file edited by the tools in a program step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FileEditStat {
    /// File path as passed to the tool.
    pub(super) path: String,
    /// Added lines counted from the recorded unified diff.
    pub(super) added: u32,
    /// Removed lines counted from the recorded unified diff.
    pub(super) removed: u32,
    /// Latest unified diff recorded for this file in this step.
    pub(super) diff: String,
}

/// Counts added and removed lines in one unified diff, ignoring file headers.
pub(super) fn diff_stats(diff: &str) -> (u32, u32) {
    let mut added = 0_u32;
    let mut removed = 0_u32;
    for line in diff.lines() {
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        if line.starts_with('+') {
            added = added.saturating_add(1);
        } else if line.starts_with('-') {
            removed = removed.saturating_add(1);
        }
    }
    (added, removed)
}

/// Collects per-file edit statistics from the nested host tools of one program step.
pub(super) fn collect_file_edits(
    nested: &[usize],
    timeline: &[UiTimelineItem],
) -> Vec<FileEditStat> {
    let mut by_path: BTreeMap<String, (u32, u32, String)> = BTreeMap::new();
    for &index in nested {
        let Some(UiTimelineItem::HostTool { call, result, .. }) = timeline.get(index) else {
            continue;
        };
        let (path, diff) = match call {
            HostToolCall::FsEdit(args) => {
                let diff = result.as_ref().and_then(|result| match &result.outcome {
                    ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsEdit(out))) => {
                        Some(out.diff.clone())
                    }
                    _ => None,
                });
                (args.path.clone(), diff)
            }
            HostToolCall::FsWrite(args) => {
                let diff = result.as_ref().and_then(|result| match &result.outcome {
                    ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsWrite(out))) => {
                        out.diff.clone()
                    }
                    _ => None,
                });
                (args.path.clone(), diff)
            }
            _ => continue,
        };
        let diff_str = diff.unwrap_or_default();
        let (added, removed) = diff_stats(&diff_str);
        let entry = by_path.entry(path).or_insert((0, 0, String::new()));
        entry.0 = entry.0.saturating_add(added);
        entry.1 = entry.1.saturating_add(removed);
        if !diff_str.is_empty() {
            entry.2 = diff_str;
        }
    }
    by_path
        .into_iter()
        .map(|(path, (added, removed, diff))| FileEditStat {
            path,
            added,
            removed,
            diff,
        })
        .collect()
}

pub(super) fn is_probe_only_program(
    program: usize,
    nested: &[usize],
    timeline: &[UiTimelineItem],
) -> bool {
    let Some(UiTimelineItem::Program { outcome, .. }) = timeline.get(program) else {
        return false;
    };
    if !matches!(outcome, Some(ProgramOutcome::Ok { .. })) {
        return false;
    }
    for &idx in nested {
        let Some(UiTimelineItem::HostTool { call, result, .. }) = timeline.get(idx) else {
            return false;
        };
        let Some(res) = result else {
            return false;
        };
        if matches!(res.outcome, ToolOutcome::Err(_)) {
            return false;
        }
        let is_probe = match call {
            HostToolCall::FsRead(_)
            | HostToolCall::FsList(_)
            | HostToolCall::FsGlob(_)
            | HostToolCall::FsGrep(_)
            | HostToolCall::ContextStats(_)
            | HostToolCall::ContextRecall(_) => true,
            HostToolCall::ShellExec(_) => matches!(
                &res.outcome,
                ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::ShellExec(
                    ShellExecOutput {
                        exit_code: Some(0),
                        timed_out: false,
                        ..
                    }
                )))
            ),
            HostToolCall::FsWrite(_)
            | HostToolCall::FsEdit(_)
            | HostToolCall::ContextCompact(_) => false,
        };
        if !is_probe {
            return false;
        }
    }
    true
}

#[cfg(test)]
pub(super) fn build_rows(app: &AppViewModel, session: &SessionViewModel) -> Vec<RowKind> {
    build_rows_with_options(app, session, TimelineOptions::standalone())
}

pub(super) fn build_rows_with_options(
    app: &AppViewModel,
    session: &SessionViewModel,
    options: TimelineOptions,
) -> Vec<RowKind> {
    let mut rows = Vec::new();
    for notice in &app.notices {
        rows.push(RowKind::AppNotice(notice.clone()));
    }
    let timeline = session.timeline();
    let has_instructions = options.show_instructions_row && session.instructions().is_some();
    let has_streaming =
        !session.streaming_text.is_empty() || !session.streaming_reasoning.is_empty();
    let has_session_content = !timeline.is_empty() || has_streaming;
    if has_instructions {
        rows.push(RowKind::Instructions);
    }
    let mut program_by_call: HashMap<CallId, usize> = HashMap::new();
    for (index, item) in timeline.iter().enumerate() {
        if let UiTimelineItem::Program { call_id, .. } = item {
            program_by_call.insert(call_id.clone(), index);
        }
    }
    let mut nested_by_program: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut attached: HashSet<usize> = HashSet::new();
    for (index, item) in timeline.iter().enumerate() {
        if let UiTimelineItem::HostTool { parent_call_id, .. } = item
            && let Some(&program_index) = program_by_call.get(parent_call_id)
        {
            nested_by_program
                .entry(program_index)
                .or_default()
                .push(index);
            attached.insert(index);
        }
    }
    let mut pending_probes: Vec<ProbeStep> = Vec::new();
    let flush_probes = |pending: &mut Vec<ProbeStep>, out: &mut Vec<RowKind>| {
        if pending.len() >= 2 {
            out.push(RowKind::ProbeGroup {
                steps: std::mem::take(pending),
            });
        } else if let Some(single) = pending.pop() {
            out.push(RowKind::ProgramGroup {
                program: single.program,
                nested: single.nested,
            });
        }
    };

    let mut index = 0;
    while index < timeline.len() {
        if attached.contains(&index) {
            index += 1;
            continue;
        }
        if let UiTimelineItem::Diagnostic {
            diagnostic: SessionDiagnostic::Warning(DiagnosticWarning::ProviderItemsDropped { .. }),
            ..
        } = &timeline[index]
        {
            flush_probes(&mut pending_probes, &mut rows);
            let mut total = 0usize;
            let mut records = 0usize;
            let mut reasons: BTreeMap<String, usize> = BTreeMap::new();
            while let Some(UiTimelineItem::Diagnostic {
                diagnostic:
                    SessionDiagnostic::Warning(DiagnosticWarning::ProviderItemsDropped {
                        count,
                        reason,
                    }),
                ..
            }) = timeline.get(index)
            {
                total = total.saturating_add(*count);
                records = records.saturating_add(1);
                let entry = reasons.entry(reason.clone()).or_default();
                *entry = entry.saturating_add(*count);
                index += 1;
            }
            rows.push(RowKind::ProviderDropSummary {
                total,
                records,
                reasons,
            });
            continue;
        }
        if let UiTimelineItem::Program { call_id, .. } = &timeline[index] {
            let nested = nested_by_program.remove(&index).unwrap_or_default();
            let edits = collect_file_edits(&nested, timeline);
            if options.group_probes
                && edits.is_empty()
                && is_probe_only_program(index, &nested, timeline)
            {
                pending_probes.push(ProbeStep {
                    program: index,
                    nested,
                });
            } else {
                flush_probes(&mut pending_probes, &mut rows);
                let edit_id = call_id.to_string();
                let edit_block = match &timeline[index] {
                    UiTimelineItem::Program { block_id, .. } => *block_id,
                    _ => None,
                };
                rows.push(RowKind::ProgramGroup {
                    program: index,
                    nested,
                });
                if !edits.is_empty() {
                    rows.push(RowKind::FileEdits {
                        id: edit_id,
                        files: edits,
                        block_id: edit_block,
                    });
                }
            }
        } else {
            flush_probes(&mut pending_probes, &mut rows);
            rows.push(RowKind::Item(index));
        }
        index += 1;
    }
    flush_probes(&mut pending_probes, &mut rows);
    if has_streaming {
        rows.push(RowKind::Streaming);
    }
    if session.interrupted {
        rows.push(RowKind::Interrupted);
    }
    for notice in &session.notices {
        rows.push(RowKind::SessionNotice(notice.clone()));
    }
    if !has_session_content && session.notices.is_empty() {
        rows.push(RowKind::EmptyHint);
    }
    rows
}

pub(super) fn estimated_row_height(row: &RowKind, session: &SessionViewModel) -> f32 {
    match row {
        RowKind::ProgramGroup { .. }
        | RowKind::ProbeGroup { .. }
        | RowKind::FileEdits { .. }
        | RowKind::ProviderDropSummary { .. }
        | RowKind::Instructions
        | RowKind::Interrupted
        | RowKind::EmptyHint => 32.0,
        RowKind::Item(index) => match session.timeline().get(*index) {
            Some(UiTimelineItem::UserMessage { .. }) => 80.0,
            Some(UiTimelineItem::AssistantMessage { .. }) => 120.0,
            Some(
                UiTimelineItem::Program { .. }
                | UiTimelineItem::HostTool { .. }
                | UiTimelineItem::Compaction(_)
                | UiTimelineItem::RuntimeReset { .. }
                | UiTimelineItem::Retry { .. }
                | UiTimelineItem::Reminder { .. }
                | UiTimelineItem::Diagnostic { .. },
            ) => 32.0,
            Some(UiTimelineItem::Approval { .. } | UiTimelineItem::RequestFailure { .. }) => 72.0,
            None => DEFAULT_ROW_HEIGHT,
        },
        RowKind::Streaming => 120.0,
        RowKind::AppNotice(_) | RowKind::SessionNotice(_) => 56.0,
    }
}

/// Returns the collapsible block that should be open while following the conversation.
pub(super) fn active_collapse_key(
    session: &SessionViewModel,
    rows: &[RowKind],
) -> Option<AutoOpenKey> {
    if !session.streaming_reasoning.is_empty() {
        return Some(AutoOpenKey::StreamingReasoning);
    }
    if !session.is_active() {
        // Nothing is live: committed details stay collapsed by default.
        return None;
    }
    let timeline = session.timeline();
    for row in rows.iter().rev() {
        match row {
            RowKind::ProgramGroup { program, .. } => {
                if let Some(UiTimelineItem::Program {
                    call_id,
                    outcome: None,
                    ..
                }) = timeline.get(*program)
                {
                    return Some(AutoOpenKey::Program {
                        call_id: call_id.to_string(),
                    });
                }
                return None;
            }
            RowKind::Item(index) => {
                if let Some(UiTimelineItem::AssistantMessage { seq, content, .. }) =
                    timeline.get(*index)
                    && let Some(part) = content
                        .iter()
                        .rposition(|part| matches!(part, AssistantPart::Reasoning { .. }))
                {
                    return Some(AutoOpenKey::Reasoning { seq: seq.0, part });
                }
                return None;
            }
            RowKind::Streaming => return None,
            _ => {}
        }
    }
    None
}

/// Returns the one-frame open override for a collapsible header matching the pending auto-open
/// state.
///
/// `None` leaves the header's own click-to-toggle state alone.
pub(super) fn auto_open_override(key: &AutoOpenKey, state: &mut TimelineState) -> Option<bool> {
    if state.pending_open.as_ref() == Some(key) {
        state.pending_open = None;
        if state.pending_close.as_ref() == Some(key) {
            state.pending_close = None;
        }
        return Some(true);
    }
    if state.pending_close.as_ref() == Some(key) {
        state.pending_close = None;
        return Some(false);
    }
    None
}
