//! Timeline row model, row building, and collapse state.

use super::*;
use harutal_core::events::SessionEvent;
use harutal_core::ids::TurnId;

/// One intermediate step inside an activity cluster or active trailing row.
#[derive(Debug, Clone)]
pub(super) enum ClusterStep {
    /// A committed reasoning part inside an assistant message.
    Reasoning {
        /// Timeline item index of the assistant message.
        item: usize,
        /// Part index inside the assistant message.
        part: usize,
    },
    /// A `run_code` program step and its nested host tool indices.
    Program {
        /// Timeline item index of the program.
        program: usize,
        /// Nested host tool timeline item indices.
        nested: Vec<usize>,
    },
    /// The aggregate file-edit summary derived from a program's nested tools.
    FileEdits {
        /// Stable call id used to salt widget state.
        id: String,
        /// Edited files with line counts and latest diffs.
        files: Vec<FileEditStat>,
        /// Containing block id, when completed.
        block_id: Option<BlockId>,
    },
    /// A standalone host tool call not nested inside a `run_code` program.
    HostTool {
        /// Timeline item index of the host tool.
        index: usize,
    },
}

impl ClusterStep {
    fn stable_key(&self, session: &SessionViewModel) -> String {
        let timeline = session.timeline();
        match self {
            Self::Reasoning { item, part } => {
                let seq = match timeline.get(*item) {
                    Some(UiTimelineItem::AssistantMessage { seq, .. }) => seq.0,
                    _ => *item as u64,
                };
                format!("r-{seq}-{part}")
            }
            Self::Program { program, .. } => match timeline.get(*program) {
                Some(UiTimelineItem::Program { call_id, .. }) => format!("p-{call_id}"),
                _ => format!("p-{program}"),
            },
            Self::FileEdits { id, .. } => format!("e-{id}"),
            Self::HostTool { index } => format!("h-{index}"),
        }
    }

    fn block_ids(&self, session: &SessionViewModel) -> Vec<BlockId> {
        let timeline = session.timeline();
        let mut ids = Vec::new();
        match self {
            Self::Reasoning { item, .. } => {
                if let Some(UiTimelineItem::AssistantMessage { seq, block_id, .. }) =
                    timeline.get(*item)
                {
                    if let Some(id) = block_id {
                        ids.push(*id);
                    } else if let Some(RowBlock::Block(id)) = block_for_seq(session, *seq) {
                        ids.push(id);
                    }
                }
            }
            Self::Program { program, nested } => {
                if let Some(UiTimelineItem::Program { block_id, .. }) = timeline.get(*program)
                    && let Some(id) = block_id
                {
                    ids.push(*id);
                }
                for &index in nested {
                    if let Some(UiTimelineItem::HostTool { seq, block_id, .. }) =
                        timeline.get(index)
                    {
                        if let Some(id) = block_id {
                            ids.push(*id);
                        } else if let Some(RowBlock::Block(id)) = block_for_seq(session, *seq) {
                            ids.push(id);
                        }
                    }
                }
            }
            Self::FileEdits { block_id, .. } => {
                if let Some(id) = block_id {
                    ids.push(*id);
                }
            }
            Self::HostTool { index } => {
                if let Some(UiTimelineItem::HostTool { seq, block_id, .. }) = timeline.get(*index) {
                    if let Some(id) = block_id {
                        ids.push(*id);
                    } else if let Some(RowBlock::Block(id)) = block_for_seq(session, *seq) {
                        ids.push(id);
                    }
                }
            }
        }
        ids
    }

    pub(super) fn block(&self, session: &SessionViewModel) -> Option<RowBlock> {
        row_block_from_ids(self.block_ids(session))
    }

    fn running_tool(&self, session: &SessionViewModel) -> Option<String> {
        let timeline = session.timeline();
        match self {
            Self::Program { program, .. } => match timeline.get(*program) {
                Some(UiTimelineItem::Program { outcome: None, .. }) => Some("prompt".to_owned()),
                _ => None,
            },
            Self::HostTool { index } => match timeline.get(*index) {
                Some(UiTimelineItem::HostTool {
                    call, result: None, ..
                }) => Some(call.tool_name().to_string()),
                _ => None,
            },
            Self::Reasoning { .. } | Self::FileEdits { .. } => None,
        }
    }

    fn collect_categories(&self, session: &SessionViewModel, cats: &mut ActivityCategories) {
        let timeline = session.timeline();
        match self {
            Self::Reasoning { .. } => cats.thought = true,
            Self::Program { program, nested } => {
                if matches!(timeline.get(*program), Some(UiTimelineItem::Program { .. })) {
                    cats.ran_code = true;
                }
                for &index in nested {
                    if let Some(UiTimelineItem::HostTool { call, .. }) = timeline.get(index) {
                        classify_tool_call(call, cats);
                    }
                }
            }
            Self::FileEdits { .. } => cats.edited_files = true,
            Self::HostTool { index } => {
                if let Some(UiTimelineItem::HostTool { call, .. }) = timeline.get(*index) {
                    classify_tool_call(call, cats);
                }
            }
        }
    }
}

#[derive(Default)]
struct ActivityCategories {
    read_files: bool,
    ran_commands: bool,
    ran_code: bool,
    edited_files: bool,
    thought: bool,
}

fn classify_tool_call(call: &HostToolCall, cats: &mut ActivityCategories) {
    match call {
        HostToolCall::FsRead(_)
        | HostToolCall::FsList(_)
        | HostToolCall::FsGlob(_)
        | HostToolCall::FsGrep(_)
        | HostToolCall::GitStatus(_)
        | HostToolCall::GitDiff(_)
        | HostToolCall::GitLog(_)
        | HostToolCall::GitShow(_)
        | HostToolCall::AstSearch(_)
        | HostToolCall::ContextStats(_)
        | HostToolCall::ContextRecall(_)
        | HostToolCall::ContextSource(_) => cats.read_files = true,
        HostToolCall::ShellExec(_) => cats.ran_commands = true,
        HostToolCall::FsWrite(_) | HostToolCall::FsEdit(_) => cats.edited_files = true,
        HostToolCall::AstReplace(args) => {
            if args.dry_run == Some(true) {
                cats.read_files = true;
            } else {
                cats.edited_files = true;
            }
        }
        HostToolCall::ContextCompact(_)
        | HostToolCall::AgentsSpawnRlm(_)
        | HostToolCall::AgentsGetResult(_)
        | HostToolCall::AgentsCancel(_)
        | HostToolCall::AgentsSetResult(_)
        | HostToolCall::AgentsListModels(_)
        | HostToolCall::AgentsListAgents(_)
        | HostToolCall::SwarmPost(_)
        | HostToolCall::SwarmRead(_)
        | HostToolCall::SkillsLoad(_)
        | HostToolCall::SkillsSuggest(_) => {}
    }
}

fn activity_summary(cats: &ActivityCategories) -> String {
    let mut parts = Vec::new();
    if cats.read_files {
        parts.push("Read files");
    }
    if cats.ran_commands {
        parts.push("Ran commands");
    }
    if cats.ran_code {
        parts.push("Ran code");
    }
    if cats.edited_files {
        parts.push("Edited files");
    }
    if parts.is_empty() {
        return if cats.thought {
            "Thought".to_owned()
        } else {
            "Worked".to_owned()
        };
    }
    let lowercase_first = |part: &str| -> String {
        let mut chars = part.chars();
        match chars.next() {
            Some(first) => first.to_lowercase().chain(chars).collect(),
            None => String::new(),
        }
    };
    match parts.len() {
        1 => parts[0].to_owned(),
        2 => format!("{} and {}", parts[0], lowercase_first(parts[1])),
        _ => format!(
            "{}, {}, {}, etc.",
            parts[0],
            lowercase_first(parts[1]),
            lowercase_first(parts[2])
        ),
    }
}

/// One warning summarized on the turn header that recorded it.
///
/// Warnings stay out of the timeline flow (no standalone card, no bottom-pinned notice); the
/// turn header shows their count right-aligned and expands them on click.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TurnWarning {
    /// One typed diagnostic warning.
    Diagnostic(DiagnosticWarning),
    /// Contiguous provider-item drop warnings grouped into one summary.
    ProviderDrops {
        total: usize,
        records: usize,
        reasons: BTreeMap<String, usize>,
        details: Vec<(String, ProviderItemDropDetail)>,
    },
}

pub(super) enum RowKind {
    AppNotice(Notice),
    Instructions,
    Item(usize),
    AssistantText {
        item: usize,
        part: usize,
    },
    TurnHeader {
        turn_key: u64,
        active: bool,
        started_at: Option<jiff::Timestamp>,
        duration: Option<Duration>,
        block: Option<RowBlock>,
        warnings: Vec<TurnWarning>,
    },
    ActivityCluster {
        turn_key: u64,
        id: String,
        steps: Vec<ClusterStep>,
        block: Option<RowBlock>,
        summary: String,
        running_tool: Option<String>,
    },
    IntermediateStep {
        turn_key: u64,
        step: ClusterStep,
        block: Option<RowBlock>,
        running_tool: Option<String>,
    },
    Streaming,
    Interrupted,
    SessionNotice(Notice),
    EmptyHint,
    ProviderDropSummary {
        total: usize,
        records: usize,
        reasons: BTreeMap<String, usize>,
        details: Vec<(String, ProviderItemDropDetail)>,
    },
}

impl RowKind {
    /// Returns the turn key whose activity header hides this intermediate row.
    pub(super) fn hidden_turn_key(&self) -> Option<u64> {
        match self {
            Self::ActivityCluster { turn_key, .. } | Self::IntermediateStep { turn_key, .. } => {
                Some(*turn_key)
            }
            _ => None,
        }
    }
}

/// The block a timeline row belongs to, shown as a right-aligned label while the block is hovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RowBlock {
    /// The row belongs to this completed block.
    Block(BlockId),
    /// The row spans this inclusive block range.
    Blocks(BlockId, BlockId),
    /// The row is part of the pre-block-0 header: leading content before `block 0`.
    PreB0,
}

impl RowBlock {
    /// Returns the short label for this block reference.
    pub(super) fn label(self) -> String {
        match self {
            Self::Block(block_id) => block_id.to_string(),
            Self::Blocks(first, last) if first == last => first.to_string(),
            Self::Blocks(first, last) => format!("blocks {}–{}", first.as_u64(), last.as_u64()),
            Self::PreB0 => "before block 0".to_owned(),
        }
    }

    /// Returns the text copied when the right-aligned block label is clicked.
    pub(super) fn copy_text(self) -> String {
        self.label()
    }

    /// Returns the hover hint explaining what clicking the label copies.
    pub(super) fn copy_hint(self) -> String {
        match self {
            Self::Block(block_id) => {
                format!("Click to copy {block_id} for context.recall(block_id=\"{block_id}\")")
            }
            Self::Blocks(first, last) => format!(
                "Click to copy blocks {}–{}",
                first.as_u64(),
                last.as_u64()
            ),
            Self::PreB0 => {
                "the header before block 0 (instructions, leading user messages, runtime resets) — not part of a block".to_owned()
            }
        }
    }
}

fn row_block_from_ids(mut ids: Vec<BlockId>) -> Option<RowBlock> {
    if ids.is_empty() {
        return None;
    }
    ids.sort_unstable();
    let first = *ids.first()?;
    let last = *ids.last()?;
    if first == last {
        Some(RowBlock::Block(first))
    } else {
        Some(RowBlock::Blocks(first, last))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TimelineCacheKey {
    pub(super) session_id: harutal_core::ids::SessionId,
    pub(super) durable_revision: u64,
    pub(super) timeline_len: usize,
    pub(super) has_streaming: bool,
    pub(super) is_active: bool,
    pub(super) interrupted: bool,
    pub(super) session_notices_len: usize,
    pub(super) app_notices_len: usize,
    pub(super) options: TimelineOptions,
    pub(super) chars_per_line: usize,
}

pub(super) struct CachedTimelineRows {
    pub(super) key: TimelineCacheKey,
    pub(super) rows: Vec<RowKind>,
    pub(super) turn_entries: Vec<(usize, String)>,
    /// Estimated row heights computed once per cache build, read in `O(1)` while scrolling.
    pub(super) estimated_heights: Vec<f32>,
}

#[cfg(test)]
pub(super) fn cached_timeline_rows(
    ctx: &egui::Context,
    app: &AppViewModel,
    session: &SessionViewModel,
    options: TimelineOptions,
) -> Arc<CachedTimelineRows> {
    let viewport_width = ctx.content_rect().width();
    let viewport_width = if viewport_width < 120.0 {
        READING_MAX_WIDTH
    } else {
        viewport_width
    };
    let min_pad = if viewport_width < 560.0 { 8.0 } else { 16.0 };
    let content_width = (viewport_width - min_pad * 2.0).clamp(120.0, READING_MAX_WIDTH);
    cached_timeline_rows_for_width(ctx, app, session, options, content_width)
}

pub(super) fn cached_timeline_rows_for_width(
    ctx: &egui::Context,
    app: &AppViewModel,
    session: &SessionViewModel,
    options: TimelineOptions,
    content_width: f32,
) -> Arc<CachedTimelineRows> {
    let chars_per_line = chars_per_line_for_width(content_width);
    let key = TimelineCacheKey {
        session_id: session.session_id,
        durable_revision: session.durable_revision(),
        timeline_len: session.timeline().len(),
        has_streaming: session.has_provisional_stream(),
        is_active: session.is_active(),
        interrupted: session.interrupted,
        session_notices_len: session.notices.len(),
        app_notices_len: app.notices.len(),
        options,
        chars_per_line,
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
    let estimated_heights = rows
        .iter()
        .map(|row| estimated_display_row_height_for_width(row, session, chars_per_line))
        .collect();
    let built = Arc::new(CachedTimelineRows {
        key,
        rows,
        turn_entries,
        estimated_heights,
    });
    ctx.data_mut(|data| data.insert_temp(cache_id, Arc::clone(&built)));
    built
}

pub(super) fn block_for_seq(session: &SessionViewModel, seq: Seq) -> Option<RowBlock> {
    let summaries = &session.block_summaries;
    if let Some(summary) = summaries
        .values()
        .find(|summary| summary.first_seq <= seq && seq <= summary.last_seq)
    {
        return Some(RowBlock::Block(summary.block_id));
    }
    let first_block_seq = summaries.values().map(|summary| summary.first_seq).min();
    match first_block_seq {
        Some(first) if seq.0 < first.0 => Some(RowBlock::PreB0),
        _ => None,
    }
}

pub(super) fn user_block(session: &SessionViewModel, seq: Seq) -> Option<RowBlock> {
    block_for_seq(session, seq).or_else(|| {
        session
            .block_summaries
            .values()
            .filter(|summary| summary.first_seq > seq)
            .min_by_key(|summary| summary.first_seq)
            .map(|summary| RowBlock::Block(summary.block_id))
    })
}

pub(super) fn assistant_block(
    session: &SessionViewModel,
    block_id: Option<BlockId>,
    seq: Seq,
) -> Option<RowBlock> {
    block_id
        .map(RowBlock::Block)
        .or_else(|| block_for_seq(session, seq))
}

/// Returns the block a timeline row belongs to, or the pre-block-0 header exception.
pub(super) fn row_block(row: &RowKind, session: &SessionViewModel) -> Option<RowBlock> {
    let timeline = session.timeline();
    match row {
        RowKind::Instructions => Some(RowBlock::PreB0),
        RowKind::Item(index) => match timeline.get(*index)? {
            UiTimelineItem::AssistantMessage { block_id, seq, .. }
            | UiTimelineItem::HostTool { block_id, seq, .. } => {
                assistant_block(session, *block_id, *seq)
            }
            UiTimelineItem::Program { block_id, .. } => block_id.map(RowBlock::Block),
            UiTimelineItem::UserMessage { seq, .. } => user_block(session, *seq),
            UiTimelineItem::Approval { seq, .. }
            | UiTimelineItem::RuntimeReset { seq, .. }
            | UiTimelineItem::Retry { seq, .. }
            | UiTimelineItem::RequestFailure { seq, .. }
            | UiTimelineItem::Reminder { seq, .. }
            | UiTimelineItem::SwarmPost { seq, .. }
            | UiTimelineItem::RuntimeNotice { seq, .. }
            | UiTimelineItem::Subagent { seq, .. }
            | UiTimelineItem::Diagnostic { seq, .. } => block_for_seq(session, *seq),
            UiTimelineItem::Compaction(_) => None,
        },
        RowKind::AssistantText { item, .. } => match timeline.get(*item)? {
            UiTimelineItem::AssistantMessage { block_id, seq, .. } => {
                assistant_block(session, *block_id, *seq)
            }
            _ => None,
        },
        RowKind::TurnHeader { block, .. }
        | RowKind::ActivityCluster { block, .. }
        | RowKind::IntermediateStep { block, .. } => *block,
        RowKind::AppNotice(_)
        | RowKind::Streaming
        | RowKind::Interrupted
        | RowKind::SessionNotice(_)
        | RowKind::EmptyHint
        | RowKind::ProviderDropSummary { .. } => None,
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

#[cfg(test)]
pub(super) fn build_rows(app: &AppViewModel, session: &SessionViewModel) -> Vec<RowKind> {
    build_rows_with_options(app, session, TimelineOptions::standalone())
}

struct TurnTiming {
    starts: HashMap<TurnId, jiff::Timestamp>,
    ends: HashMap<TurnId, jiff::Timestamp>,
}

impl TurnTiming {
    fn from_session(session: &SessionViewModel) -> Self {
        let mut starts = HashMap::new();
        let mut ends = HashMap::new();
        for envelope in session.raw_events() {
            match &envelope.event {
                SessionEvent::TurnStart { turn_id } => {
                    starts.entry(*turn_id).or_insert(envelope.ts);
                }
                SessionEvent::TurnEnd { turn_id, .. } => {
                    ends.insert(*turn_id, envelope.ts);
                }
                _ => {}
            }
        }
        Self { starts, ends }
    }

    fn for_turn(&self, turn_id: Option<TurnId>) -> (Option<jiff::Timestamp>, Option<Duration>) {
        let Some(turn_id) = turn_id else {
            return (None, None);
        };
        let started_at = self.starts.get(&turn_id).copied();
        let duration = started_at
            .zip(self.ends.get(&turn_id).copied())
            .and_then(|(start, end)| {
                let seconds = end.as_second() - start.as_second();
                (seconds >= 0).then(|| Duration::from_secs(seconds.unsigned_abs()))
            });
        (started_at, duration)
    }
}

fn call_turns(session: &SessionViewModel) -> HashMap<CallId, TurnId> {
    let mut map = HashMap::new();
    for envelope in session.raw_events() {
        if let SessionEvent::ToolCall {
            call_id, turn_id, ..
        } = &envelope.event
        {
            map.insert(call_id.clone(), *turn_id);
        }
    }
    map
}

struct TurnContext {
    key: u64,
    turn_id: Option<TurnId>,
    active: bool,
    header_index: Option<usize>,
    block_ids: Vec<BlockId>,
    warnings: Vec<TurnWarning>,
}

impl TurnContext {
    fn new(
        key: u64,
        turn_id: Option<TurnId>,
        start_index: usize,
        last_turn_start: usize,
        session_active: bool,
    ) -> Self {
        Self {
            key,
            turn_id,
            active: session_active && start_index == last_turn_start,
            header_index: None,
            block_ids: Vec::new(),
            warnings: Vec::new(),
        }
    }

    fn add_blocks(&mut self, ids: impl IntoIterator<Item = BlockId>) {
        self.block_ids.extend(ids);
    }
}

fn ensure_turn_header(rows: &mut Vec<RowKind>, turn: &mut TurnContext, timing: &TurnTiming) {
    if turn.header_index.is_some() {
        return;
    }
    let (started_at, duration) = timing.for_turn(turn.turn_id);
    let index = rows.len();
    rows.push(RowKind::TurnHeader {
        turn_key: turn.key,
        active: turn.active,
        started_at,
        duration,
        block: None,
        warnings: Vec::new(),
    });
    turn.header_index = Some(index);
}

fn finalize_turn(rows: &mut [RowKind], turn: &TurnContext) {
    if let Some(index) = turn.header_index
        && let Some(RowKind::TurnHeader {
            block, warnings, ..
        }) = rows.get_mut(index)
    {
        *block = row_block_from_ids(turn.block_ids.clone());
        *warnings = turn.warnings.clone();
    }
}

fn flush_pending_steps(
    rows: &mut Vec<RowKind>,
    pending: &mut Vec<ClusterStep>,
    turn: &mut TurnContext,
    session: &SessionViewModel,
) {
    if pending.is_empty() {
        return;
    }
    if turn.active {
        for step in std::mem::take(pending) {
            let block = step.block(session);
            let running_tool = step.running_tool(session);
            let block_ids = step.block_ids(session);
            turn.add_blocks(block_ids);
            rows.push(RowKind::IntermediateStep {
                turn_key: turn.key,
                step,
                block,
                running_tool,
            });
        }
    } else {
        let steps = std::mem::take(pending);
        let mut cats = ActivityCategories::default();
        let mut block_ids = Vec::new();
        let mut running_tool = None;
        for step in &steps {
            step.collect_categories(session, &mut cats);
            block_ids.extend(step.block_ids(session));
            if running_tool.is_none() {
                running_tool = step.running_tool(session);
            }
        }
        let summary = activity_summary(&cats);
        let block = row_block_from_ids(block_ids.clone());
        turn.add_blocks(block_ids);
        let stable = steps
            .first()
            .map_or_else(|| "cluster".to_owned(), |step| step.stable_key(session));
        rows.push(RowKind::ActivityCluster {
            turn_key: turn.key,
            id: format!("{}-{stable}", turn.key),
            steps,
            block,
            summary,
            running_tool,
        });
    }
}

/// Contiguous `provider_items_dropped` warnings folded into one aggregate summary.
struct ProviderDropTotals {
    total: usize,
    records: usize,
    reasons: BTreeMap<String, usize>,
    details: Vec<(String, ProviderItemDropDetail)>,
}

/// Advances `index` past a run of contiguous `provider_items_dropped` warnings, aggregating
/// their item counts, record counts, per-reason totals, and stored detail records.
fn collect_provider_drops(timeline: &[UiTimelineItem], index: &mut usize) -> ProviderDropTotals {
    let mut totals = ProviderDropTotals {
        total: 0,
        records: 0,
        reasons: BTreeMap::new(),
        details: Vec::new(),
    };
    while let Some(UiTimelineItem::Diagnostic {
        diagnostic:
            SessionDiagnostic::Warning(DiagnosticWarning::ProviderItemsDropped {
                count,
                reason,
                details,
            }),
        ..
    }) = timeline.get(*index)
    {
        totals.total = totals.total.saturating_add(*count);
        totals.records = totals.records.saturating_add(1);
        let entry = totals.reasons.entry(reason.clone()).or_default();
        *entry = entry.saturating_add(*count);
        for detail in details {
            totals.details.push((reason.clone(), detail.clone()));
        }
        *index += 1;
    }
    totals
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
    let running_work = timeline.iter().any(|item| {
        matches!(
            item,
            UiTimelineItem::Program { outcome: None, .. }
                | UiTimelineItem::HostTool { result: None, .. }
        )
    });
    let session_active = session.is_active() || running_work;
    let last_turn_start = timeline
        .iter()
        .rposition(|item| matches!(item, UiTimelineItem::UserMessage { .. }))
        .unwrap_or(0);
    let timing = TurnTiming::from_session(session);
    let call_turns = call_turns(session);
    let has_instructions = options.show_instructions_row && session.instructions().is_some();
    let has_streaming = session.has_provisional_stream();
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

    let mut current_turn: Option<TurnContext> = None;
    let mut turn_counter = 0_u64;
    let mut pending_steps: Vec<ClusterStep> = Vec::new();

    let mut index = 0;
    while index < timeline.len() {
        if attached.contains(&index) {
            index += 1;
            continue;
        }
        // Warnings recorded while a turn is open are summarized on that turn's header: they
        // never occupy their own timeline row and never pin a notice under the timeline.
        if let UiTimelineItem::Diagnostic {
            diagnostic: SessionDiagnostic::Warning(warning),
            ..
        } = &timeline[index]
            && current_turn.is_some()
        {
            if matches!(warning, DiagnosticWarning::ProviderItemsDropped { .. }) {
                let drops = collect_provider_drops(timeline, &mut index);
                if let Some(turn) = current_turn.as_mut() {
                    ensure_turn_header(&mut rows, turn, &timing);
                    turn.warnings.push(TurnWarning::ProviderDrops {
                        total: drops.total,
                        records: drops.records,
                        reasons: drops.reasons,
                        details: drops.details,
                    });
                }
                continue;
            }
            if let Some(turn) = current_turn.as_mut() {
                ensure_turn_header(&mut rows, turn, &timing);
                turn.warnings.push(TurnWarning::Diagnostic(warning.clone()));
            }
            index += 1;
            continue;
        }
        // Outside a turn (session-start diagnostics) contiguous drop warnings still fold into
        // one summary row.
        if let UiTimelineItem::Diagnostic {
            diagnostic: SessionDiagnostic::Warning(DiagnosticWarning::ProviderItemsDropped { .. }),
            ..
        } = &timeline[index]
        {
            let drops = collect_provider_drops(timeline, &mut index);
            rows.push(RowKind::ProviderDropSummary {
                total: drops.total,
                records: drops.records,
                reasons: drops.reasons,
                details: drops.details,
            });
            continue;
        }

        match &timeline[index] {
            UiTimelineItem::UserMessage { turn_id, .. } => {
                if let Some(turn) = current_turn.as_mut() {
                    flush_pending_steps(&mut rows, &mut pending_steps, turn, session);
                    finalize_turn(&mut rows, turn);
                }
                let key = turn_counter;
                turn_counter = turn_counter.saturating_add(1);
                current_turn = Some(TurnContext::new(
                    key,
                    Some(*turn_id),
                    index,
                    last_turn_start,
                    session_active,
                ));
                rows.push(RowKind::Item(index));
            }
            UiTimelineItem::AssistantMessage {
                turn_id,
                seq,
                block_id,
                content,
                ..
            } => {
                let incoming = Some(*turn_id);
                if current_turn.is_none() {
                    let key = turn_counter;
                    turn_counter = turn_counter.saturating_add(1);
                    current_turn = Some(TurnContext::new(
                        key,
                        incoming,
                        index,
                        last_turn_start,
                        session_active,
                    ));
                } else if let Some(turn) = current_turn.as_mut()
                    && turn.turn_id.is_none()
                {
                    turn.turn_id = incoming;
                }
                let assistant_block = assistant_block(session, *block_id, *seq);
                let assistant_block_id = match assistant_block {
                    Some(RowBlock::Block(id)) => Some(id),
                    _ => None,
                };
                for (part_index, part) in content.iter().enumerate() {
                    match part {
                        AssistantPart::Reasoning { .. } => {
                            if let Some(turn) = current_turn.as_mut() {
                                ensure_turn_header(&mut rows, turn, &timing);
                                if let Some(id) = assistant_block_id {
                                    turn.add_blocks([id]);
                                }
                            }
                            pending_steps.push(ClusterStep::Reasoning {
                                item: index,
                                part: part_index,
                            });
                        }
                        AssistantPart::Text { text } => {
                            if text.trim().is_empty() {
                                continue;
                            }
                            if let Some(turn) = current_turn.as_mut() {
                                flush_pending_steps(&mut rows, &mut pending_steps, turn, session);
                                if let Some(id) = assistant_block_id {
                                    turn.add_blocks([id]);
                                }
                            }
                            rows.push(RowKind::AssistantText {
                                item: index,
                                part: part_index,
                            });
                        }
                    }
                }
            }
            UiTimelineItem::Program {
                call_id, block_id, ..
            } => {
                ensure_turn_for_call(
                    &mut current_turn,
                    &mut turn_counter,
                    call_turns.get(call_id).copied(),
                    index,
                    last_turn_start,
                    session_active,
                );
                if let Some(turn) = current_turn.as_mut() {
                    ensure_turn_header(&mut rows, turn, &timing);
                    if let Some(id) = block_id {
                        turn.add_blocks([*id]);
                    }
                }
                let nested = nested_by_program.remove(&index).unwrap_or_default();
                let edits = collect_file_edits(&nested, timeline);
                pending_steps.push(ClusterStep::Program {
                    program: index,
                    nested,
                });
                if !edits.is_empty() {
                    pending_steps.push(ClusterStep::FileEdits {
                        id: call_id.to_string(),
                        files: edits,
                        block_id: *block_id,
                    });
                }
            }
            UiTimelineItem::HostTool {
                call_id, block_id, ..
            } => {
                ensure_turn_for_call(
                    &mut current_turn,
                    &mut turn_counter,
                    call_turns.get(call_id).copied(),
                    index,
                    last_turn_start,
                    session_active,
                );
                if let Some(turn) = current_turn.as_mut() {
                    ensure_turn_header(&mut rows, turn, &timing);
                    if let Some(id) = block_id {
                        turn.add_blocks([*id]);
                    }
                }
                pending_steps.push(ClusterStep::HostTool { index });
            }
            _ => {
                if let Some(turn) = current_turn.as_mut() {
                    flush_pending_steps(&mut rows, &mut pending_steps, turn, session);
                }
                rows.push(RowKind::Item(index));
            }
        }
        index += 1;
    }
    if let Some(turn) = current_turn.as_mut() {
        flush_pending_steps(&mut rows, &mut pending_steps, turn, session);
    }
    if has_streaming {
        if !session.provisional_reasoning().is_empty()
            && let Some(turn) = current_turn.as_mut()
            && turn.active
        {
            ensure_turn_header(&mut rows, turn, &timing);
        }
        rows.push(RowKind::Streaming);
    }
    if let Some(turn) = current_turn.as_ref() {
        finalize_turn(&mut rows, turn);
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

fn ensure_turn_for_call(
    current_turn: &mut Option<TurnContext>,
    turn_counter: &mut u64,
    call_turn: Option<TurnId>,
    start_index: usize,
    last_turn_start: usize,
    session_active: bool,
) {
    match current_turn.as_mut() {
        None => {
            let key = *turn_counter;
            *turn_counter = turn_counter.saturating_add(1);
            *current_turn = Some(TurnContext::new(
                key,
                call_turn,
                start_index,
                last_turn_start,
                session_active,
            ));
        }
        Some(turn) => {
            if turn.turn_id.is_none() {
                turn.turn_id = call_turn;
            }
        }
    }
}

#[cfg(test)]
pub(super) fn estimated_row_height(row: &RowKind, session: &SessionViewModel) -> f32 {
    estimated_row_height_for_width(row, session, APPROX_CHARS_PER_LINE)
}

pub(super) fn estimated_row_height_for_width(
    row: &RowKind,
    session: &SessionViewModel,
    chars_per_line: usize,
) -> f32 {
    match row {
        RowKind::TurnHeader { .. }
        | RowKind::ActivityCluster { .. }
        | RowKind::IntermediateStep { .. }
        | RowKind::ProviderDropSummary { .. }
        | RowKind::Instructions
        | RowKind::Interrupted
        | RowKind::EmptyHint => 28.0,
        RowKind::AssistantText { item, part } => match session.timeline().get(*item) {
            Some(UiTimelineItem::AssistantMessage { content, .. }) => match content.get(*part) {
                Some(AssistantPart::Text { text }) => {
                    MESSAGE_BLOCK_TOP_MARGIN
                        + 10.0
                        + estimated_markdown_lines(text, chars_per_line) * 18.0
                }
                _ => 28.0,
            },
            _ => DEFAULT_ROW_HEIGHT,
        },
        RowKind::Item(index) => match session.timeline().get(*index) {
            Some(UiTimelineItem::UserMessage { .. }) => 80.0,
            Some(UiTimelineItem::AssistantMessage { .. }) => 120.0,
            Some(
                UiTimelineItem::Program { .. }
                | UiTimelineItem::HostTool { .. }
                | UiTimelineItem::Compaction(_)
                | UiTimelineItem::Reminder { .. }
                | UiTimelineItem::Diagnostic { .. },
            ) => 32.0,
            Some(UiTimelineItem::RuntimeReset {
                reason, shadowed, ..
            }) => {
                let lines = estimated_markdown_lines(&runtime_notice_text(*reason), chars_per_line);
                let shadow_line = if *shadowed { 18.0 } else { 0.0 };
                (46.0 + lines * 18.0 + shadow_line).max(64.0)
            }
            Some(UiTimelineItem::Retry { error, .. }) => {
                let lines = estimated_markdown_lines(
                    &super::cards::error_summary_line(error),
                    chars_per_line,
                );
                64.0 + lines * 18.0
            }
            Some(UiTimelineItem::RequestFailure { error, .. }) => {
                let lines = estimated_markdown_lines(
                    &super::cards::error_summary_line(error),
                    chars_per_line,
                );
                88.0 + lines * 18.0
            }
            Some(UiTimelineItem::Approval { .. }) => 72.0,
            Some(UiTimelineItem::SwarmPost { .. }) => 52.0,
            Some(UiTimelineItem::RuntimeNotice { .. }) => 48.0,
            Some(UiTimelineItem::Subagent { .. }) => 64.0,
            None => DEFAULT_ROW_HEIGHT,
        },
        RowKind::Streaming => 120.0,
        RowKind::AppNotice(_) | RowKind::SessionNotice(_) => 56.0,
    }
}
