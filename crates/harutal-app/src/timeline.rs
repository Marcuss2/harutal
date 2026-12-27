//! Virtualized conversation timeline and event card rendering.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::Read as _;
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use egui::{Color32, CornerRadius, Margin, Rect, RichText, ScrollArea, Sense, Stroke, Ui};
use egui_commonmark::{CommonMarkCache, CommonMarkViewer};
use egui_phosphor::regular as icon;
use harutal_core::content::{AssistantPart, ImageRef, UserContentPart};
use harutal_core::error::{
    DiagnosticError, DiagnosticWarning, SessionDiagnostic, ToolError, ToolErrorCode,
};
use harutal_core::events::{
    ApprovalActor, CompactionTrigger, EventEnvelope, OutputStream, ProgramOutcome, PruneAction,
    ReminderTier, ResetReason, ToolOutcome, ToolResultPayload,
};
use harutal_core::ids::{BlockId, CallId, Seq, Sha256Digest, ToolName};
use harutal_core::llm::ProviderErrorSummary;
use harutal_core::policy::ApprovalDecision;
use harutal_core::tools::{
    FsEditOutput, FsGlobOutput, FsGrepOutput, FsListOutput, FsReadOutput, FsWriteOutput,
    HostToolCall, HostToolOutput, ShellExecOutput,
};
use harutal_store::blobs::{self, BlobLimits};
use harutal_store::fs::SessionDir;
use harutal_store::projection::{
    InstructionsData, UiCompactionCard, UiCompactionStatus, UiCompactionSummary, UiProgramOutput,
    UiProjection, UiTimelineItem, UiToolResult, block_footer, runtime_notice_text,
};

use crate::inspector::render_non_wrapping_diff;
use crate::os_theme::{
    CORNER_RADIUS_PX, HarutalTheme, READING_MAX_WIDTH, centered_column, highlight_code_job,
};
use crate::sidebar::sanitize_untrusted_text;
use crate::view_model::{
    AppViewModel, BlockSummary, Notice, NoticeLevel, SessionLoadError, SessionViewModel,
};

/// Maximum bytes read from one local image blob for a bounded thumbnail.
const MAX_THUMBNAIL_BLOB_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum thumbnail display width in logical pixels.
const THUMBNAIL_MAX_WIDTH: f32 = 320.0;
/// Maximum thumbnail display height in logical pixels.
const THUMBNAIL_MAX_HEIGHT: f32 = 240.0;
/// Maximum decoded thumbnail edge in pixels.
/// Maximum characters kept from an untrusted image filename.
const MAX_NAME_CHARS: usize = 80;
const CODE_BLOCK_MAX_HEIGHT: f32 = 220.0;
const OUTPUT_MAX_HEIGHT: f32 = 220.0;
const DIFF_MAX_HEIGHT: f32 = 260.0;
const SUMMARY_TEXT_MAX_HEIGHT: f32 = 240.0;
const RAW_EVENT_MAX_HEIGHT: f32 = 260.0;
const DEFAULT_ROW_HEIGHT: f32 = 96.0;
const LOAD_ROW_DEFAULT_HEIGHT: f32 = 34.0;
const VIEWPORT_OVERSCAN: f32 = 240.0;
/// Distance from the top of the current window at which scrolling up pre-loads earlier rows.
const TIMELINE_PRELOAD_MARGIN: f32 = 360.0;
/// Default number of trailing rows loaded before older history is requested.
const TIMELINE_WINDOW_INITIAL: usize = 40;
/// Minimum rows added each time earlier history is loaded.
const TIMELINE_WINDOW_CHUNK: usize = 40;
/// Largest chunk added at once when earlier history is loaded.
const TIMELINE_WINDOW_CHUNK_MAX: usize = 320;

/// Returns how many older rows to add for a window that already holds `loaded` rows.
///
/// The chunk grows with the window so a long session (hundreds of blocks) reaches its first row
/// in a handful of scroll-to-top steps instead of one 40-row step per chunk.
fn timeline_window_chunk(loaded: usize) -> usize {
    (loaded / 2).clamp(TIMELINE_WINDOW_CHUNK, TIMELINE_WINDOW_CHUNK_MAX)
}
/// Base width of the turn minimap strip at 1× scale (scales up to 2× on 4K / large font setups).
const MINIMAP_BASE_WIDTH: f32 = 22.0;
/// Base radius of the minimap's "latest message" teardrop at 1× scale.
const MINIMAP_BASE_TEARDROP_RADIUS: f32 = 4.8;
const WARN_COLOR: Color32 = Color32::from_rgb(220, 170, 60);
const ERROR_COLOR: Color32 = Color32::from_rgb(220, 80, 70);
const OK_COLOR: Color32 = Color32::from_rgb(90, 180, 110);
const INFO_COLOR: Color32 = Color32::from_rgb(86, 148, 230);

/// Per-session timeline view state kept in egui temporary memory.
#[derive(Debug, Clone)]
struct TimelineState {
    /// Number of trailing rows currently loaded (`0` means the default window).
    loaded: usize,
    /// Full row count observed on the previous frame.
    prev_total_rows: usize,
    /// Scroll offset in window content coordinates from the previous frame.
    offset: f32,
    /// Scroll viewport height from the previous frame.
    viewport_height: f32,
    /// Whether the viewport was at the bottom (following the conversation).
    following: bool,
    /// Explicit scroll offset to apply on this frame (after loading earlier rows or anchoring).
    pending_offset: Option<f32>,
    /// Next-frame scroll offset and saved `ScrollArea` state restored after a discard anchor pass.
    post_anchor_restore: Option<(f32, egui::scroll_area::State)>,
    /// Pending minimap jump applied on the next frame.
    jump: Option<MinimapJump>,
    /// Measured content height from the previous frame.
    last_content_height: f32,
    /// Measured height of the "load earlier" row.
    load_row_height: Option<f32>,
    /// Whether the "load earlier" row was clicked on the previous frame.
    load_requested: bool,
    /// The collapsible currently auto-opened while following.
    auto_open_key: Option<AutoOpenKey>,
    /// A collapsible that must be opened the next time it renders.
    pending_open: Option<AutoOpenKey>,
    /// A collapsible that must be closed the next time it renders.
    pending_close: Option<AutoOpenKey>,
}

impl Default for TimelineState {
    fn default() -> Self {
        Self {
            loaded: 0,
            prev_total_rows: 0,
            offset: 0.0,
            viewport_height: 0.0,
            following: true,
            pending_offset: None,
            post_anchor_restore: None,
            jump: None,
            last_content_height: 0.0,
            load_row_height: None,
            load_requested: false,
            auto_open_key: None,
            pending_open: None,
            pending_close: None,
        }
    }
}

/// Identity of one collapsible block that auto-opens while following the conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AutoOpenKey {
    /// The provisional streaming reasoning block.
    StreamingReasoning,
    /// A committed reasoning part inside an assistant message.
    Reasoning {
        /// Sequence number of the assistant message.
        seq: u64,
        /// Part index inside the assistant message.
        part: usize,
    },
    /// A `run_code` program card.
    Program {
        /// Outer call identifier.
        call_id: String,
    },
}

/// Actions the timeline emits to the app shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimelineAction {
    /// Open the session logs directory without modifying the log.
    OpenLogs,
    /// Explicitly repair a truncated trailing record, preserving its bytes first.
    RepairTruncatedLog,
    /// Open the right Inspector drawer on the `Changes` tab selected to this file path.
    OpenFileInInspector(String),
    /// Open the full-resolution in-app image lightbox for this attachment.
    OpenImageLightbox(ImageRef),
}

/// Display options controlling inline chrome that moves into the Inspector in the full app shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimelineOptions {
    /// Whether to show the inline raw-events toggle above the timeline.
    pub show_raw_events_toggle: bool,
    /// Whether to render the loaded `AGENTS.md` instructions card inline at the top of the timeline.
    pub show_instructions_row: bool,
    /// Whether to auto-group consecutive completed probe-only `run_code` steps into one row.
    pub group_probes: bool,
}

impl TimelineOptions {
    /// Blueprint app-shell defaults: raw events and `AGENTS.md` live in the right Inspector,
    /// and consecutive read-only exploration runs auto-group cleanly.
    #[must_use]
    pub const fn blueprint() -> Self {
        Self {
            show_raw_events_toggle: false,
            show_instructions_row: false,
            group_probes: true,
        }
    }

    /// Standalone defaults preserving inline raw-events toggle and instructions notice.
    #[must_use]
    pub const fn standalone() -> Self {
        Self {
            show_raw_events_toggle: true,
            show_instructions_row: true,
            group_probes: true,
        }
    }
}

/// Renders the virtualized conversation timeline for the active session with standalone defaults.
///
/// `session_dir` is the session's own directory (the parent of `blobs/`) used only for bounded
/// local image thumbnails; it is never fetched from the network. `raw_events` supplies verbatim
/// log envelopes for the read-only raw event view; when it is empty the session view model's
/// loaded raw events are used. Only rows intersecting the scroll viewport are rendered, and the
/// provisional streaming assistant row is the only row that reads live streaming text.
pub fn show_timeline(
    ui: &mut Ui,
    app: &AppViewModel,
    session_dir: Option<&Path>,
    raw_events: &[EventEnvelope],
) -> Vec<TimelineAction> {
    show_timeline_with_options(
        ui,
        app,
        session_dir,
        raw_events,
        TimelineOptions::standalone(),
    )
}

/// Renders the virtualized conversation timeline using explicit [`TimelineOptions`].
pub fn show_timeline_with_options(
    ui: &mut Ui,
    app: &AppViewModel,
    session_dir: Option<&Path>,
    raw_events: &[EventEnvelope],
    options: TimelineOptions,
) -> Vec<TimelineAction> {
    let mut actions = Vec::new();
    if let Some(error) = &app.session_load_error {
        for notice in &app.notices {
            render_notice(ui, notice);
        }
        render_load_error(ui, error, &mut actions);
        return actions;
    }
    let Some(session) = app.active_session() else {
        render_no_session(ui, app);
        return actions;
    };
    if options.show_raw_events_toggle {
        let events = if raw_events.is_empty() {
            session.raw_events()
        } else {
            raw_events
        };
        let raw_toggle_id = egui::Id::unique("harutal_raw_events_open");
        let mut raw_open = ui
            .ctx()
            .data(|data| data.get_temp::<bool>(raw_toggle_id).unwrap_or(false));
        ui.horizontal_wrapped(|ui| {
            if events.is_empty() {
                ui.label(
                    RichText::new("Raw events unavailable (log not loaded)")
                        .small()
                        .weak(),
                );
            } else if ui
                .selectable_label(
                    raw_open,
                    format!("Raw events (read-only) ({})", events.len()),
                )
                .on_hover_text(
                    "Show original log events verbatim, including shadowed events and failed/unclosed compactions",
                )
                .clicked()
            {
                raw_open = !raw_open;
                ui.ctx()
                    .data_mut(|data| data.insert_temp(raw_toggle_id, raw_open));
            }
        });
        if raw_open && !events.is_empty() {
            show_raw_events(ui, events, &session.projection);
            ui.separator();
        }
    }
    render_session_timeline(ui, app, session, session_dir, options, &mut actions);
    actions
}

struct ProbeStep {
    program: usize,
    nested: Vec<usize>,
}

enum RowKind {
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
enum RowBlock {
    /// The row belongs to this completed block.
    Block(BlockId),
    /// The row is part of the pre-block-0 header: leading content before `block 0`.
    PreB0,
}

impl RowBlock {
    /// Returns the short badge label for this block reference.
    fn label(self) -> String {
        match self {
            Self::Block(block_id) => block_id.to_string(),
            Self::PreB0 => "before block 0".to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TimelineCacheKey {
    session_id: harutal_core::ids::SessionId,
    durable_revision: u64,
    timeline_len: usize,
    has_streaming: bool,
    interrupted: bool,
    session_notices_len: usize,
    app_notices_len: usize,
    options: TimelineOptions,
}

struct CachedTimelineRows {
    key: TimelineCacheKey,
    rows: Vec<RowKind>,
    turn_entries: Vec<(usize, String)>,
    block_seq_ranges: Vec<(Seq, Seq, BlockId)>,
    first_block_seq: Option<Seq>,
}

fn cached_timeline_rows(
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
fn row_block_cached(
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
fn row_block(row: &RowKind, session: &SessionViewModel) -> Option<RowBlock> {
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
fn paint_row_block_badge(ui: &Ui, row_rect: Rect, block: RowBlock) -> Rect {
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
    fn copy_hint(self) -> String {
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
struct FileEditStat {
    /// File path as passed to the tool.
    path: String,
    /// Added lines counted from the recorded unified diff.
    added: u32,
    /// Removed lines counted from the recorded unified diff.
    removed: u32,
    /// Latest unified diff recorded for this file in this step.
    diff: String,
}

/// Counts added and removed lines in one unified diff, ignoring file headers.
fn diff_stats(diff: &str) -> (u32, u32) {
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
fn collect_file_edits(nested: &[usize], timeline: &[UiTimelineItem]) -> Vec<FileEditStat> {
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

fn is_probe_only_program(program: usize, nested: &[usize], timeline: &[UiTimelineItem]) -> bool {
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
fn build_rows(app: &AppViewModel, session: &SessionViewModel) -> Vec<RowKind> {
    build_rows_with_options(app, session, TimelineOptions::standalone())
}

fn build_rows_with_options(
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

fn estimated_row_height(row: &RowKind, session: &SessionViewModel) -> f32 {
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

fn render_session_timeline(
    ui: &mut Ui,
    app: &AppViewModel,
    session: &SessionViewModel,
    session_dir: Option<&Path>,
    options: TimelineOptions,
    actions: &mut Vec<TimelineAction>,
) {
    let cached_rows = cached_timeline_rows(ui.ctx(), app, session, options);
    let rows = &cached_rows.rows;
    if rows.is_empty() {
        ui.vertical_centered(|ui| {
            ui.label(RichText::new("No messages yet. Type below and press Enter to send.").weak());
        });
        return;
    }
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let state_id = egui::Id::unique(("harutal_timeline_state", session.session_id));
    let mut state: TimelineState = ui
        .ctx()
        .data(|data| data.get_temp(state_id).unwrap_or_default());
    let heights_id = egui::Id::unique(("harutal_timeline_row_heights_arc", session.session_id));
    let heights_arc: Arc<Mutex<HashMap<usize, f32>>> = ui
        .ctx()
        .data(|data| data.get_temp::<Arc<Mutex<HashMap<usize, f32>>>>(heights_id))
        .unwrap_or_else(|| {
            let map = Arc::new(Mutex::new(HashMap::new()));
            ui.ctx()
                .data_mut(|data| data.insert_temp(heights_id, Arc::clone(&map)));
            map
        });
    let heights_guard = heights_arc.lock().unwrap_or_else(PoisonError::into_inner);
    let heights = &*heights_guard;
    let spacing = ui.spacing().item_spacing.y;
    let total_rows = rows.len();
    let row_height = |index: usize| -> f32 {
        heights
            .get(&index)
            .copied()
            .unwrap_or_else(|| estimated_row_height(&rows[index], session))
    };

    // Progressive loading: only the newest window of rows is in the scroll area, so the
    // scrollbar stays short and earlier history is loaded on demand.
    if state.loaded == 0 {
        state.loaded = TIMELINE_WINDOW_INITIAL;
    }
    if !state.following && state.prev_total_rows > 0 && total_rows > state.prev_total_rows {
        // New rows arrived while the user reads older history: grow the window by the same
        // amount so the rows on screen do not shift.
        state.loaded = state
            .loaded
            .saturating_add(total_rows - state.prev_total_rows)
            .min(total_rows);
    }
    state.prev_total_rows = total_rows;
    if let Some(MinimapJump::Row(target)) = state.jump {
        let needed = total_rows.saturating_sub(target);
        if needed > state.loaded {
            state.loaded = needed;
        }
    }
    let mut loaded = state.loaded.min(total_rows).max(1);
    let mut window_start = total_rows - loaded;
    let pointer_over_timeline = ui.rect_contains_pointer(ui.max_rect());
    let scrolling_up = pointer_over_timeline && ui.input(|input| input.smooth_scroll_delta.y > 0.0);
    if window_start > 0
        && (state.load_requested || (state.offset <= TIMELINE_PRELOAD_MARGIN && scrolling_up))
    {
        let new_loaded = (loaded + timeline_window_chunk(loaded)).min(total_rows);
        let new_start = total_rows - new_loaded;
        let mut added: f32 = (new_start..window_start)
            .map(|index| row_height(index) + spacing)
            .sum();
        if new_start == 0 {
            // Once row 0 enters the window, the "Load earlier" row is removed from the top.
            added -= state.load_row_height.unwrap_or(LOAD_ROW_DEFAULT_HEIGHT) + spacing;
        }
        state.pending_offset = Some((state.offset + added).max(0.0));
        loaded = new_loaded;
        window_start = new_start;
    }
    state.load_requested = false;
    state.loaded = loaded;

    // Prefix sums over every row let the minimap place turn markers without rendering them.
    let mut row_tops: Vec<f32> = Vec::with_capacity(total_rows);
    let mut total_all = 0.0_f32;
    for index in 0..total_rows {
        row_tops.push(total_all);
        total_all += row_height(index) + spacing;
    }
    // A minimap jump scrolls with a scroll target instead of an explicit offset so the scroll
    // area clamps it against the real content size and drops the "stuck to bottom" state.
    let mut jump_to_y: Option<f32> = None;
    let mut jump_to_latest = false;
    if let Some(jump) = state.jump.take() {
        match jump {
            MinimapJump::Row(target) => {
                let mut y = if window_start > 0 {
                    state.load_row_height.unwrap_or(LOAD_ROW_DEFAULT_HEIGHT) + spacing
                } else {
                    0.0
                };
                for index in window_start..target.min(total_rows) {
                    y += row_height(index) + spacing;
                }
                jump_to_y = Some(y);
            }
            MinimapJump::Latest => jump_to_latest = true,
        }
    }

    // While following the conversation, exactly one collapsible is auto-opened: the item that
    // is currently streaming. When the next reasoning starts the previous one closes.
    let target = if state.following {
        active_collapse_key(session, rows)
    } else {
        state.auto_open_key.clone()
    };
    if target != state.auto_open_key {
        if let Some(previous) = state.auto_open_key.take() {
            state.pending_close = Some(previous);
        }
        if let Some(key) = &target {
            state.pending_open = Some(key.clone());
        }
        state.auto_open_key = target;
    }

    let window_top_full = row_tops.get(window_start).copied().unwrap_or(0.0);
    let viewport_center_full = window_top_full + state.offset + state.viewport_height * 0.5;

    let mut rendered_heights: Vec<(usize, f32)> = Vec::new();
    let mut rendered_load_height: Option<f32> = None;
    let mut above_anchor_delta = 0.0_f32;
    let mut viewport_min_y = 0.0_f32;
    let mut collapse_toggled = false;
    let had_previous_layout = state.last_content_height > 0.0;
    let show_minimap = ui.available_width() >= 560.0;
    if show_minimap {
        let minimap_metrics =
            MinimapMetrics::for_viewport(ui.available_height().max(1.0), theme.body_px());
        egui::Panel::left(egui::Id::unique((
            "harutal_turn_minimap",
            session.session_id,
        )))
        .resizable(false)
        .exact_size(minimap_metrics.panel_width)
        .show_separator_line(false)
        .frame(egui::Frame::NONE)
        .show(ui, |ui| {
            if let Some(jump) = draw_turn_minimap(
                ui,
                &cached_rows.turn_entries,
                &row_tops,
                total_all,
                viewport_center_full,
                &state,
                &theme,
                minimap_metrics,
            ) {
                state.jump = Some(jump);
            }
        });
    }
    let avail_w = ui.available_width();
    let min_pad = if avail_w < 560.0 { 8.0 } else { 16.0 };
    let (scroll_output_id, scroll_output_state) = {
        let mut positions: Vec<Option<usize>> = Vec::with_capacity(loaded + 1);
        if window_start > 0 {
            positions.push(None);
        }
        positions.extend((window_start..total_rows).map(Some));
        let total = (positions
            .iter()
            .map(|position| match position {
                Some(index) => row_height(*index) + spacing,
                None => state.load_row_height.unwrap_or(LOAD_ROW_DEFAULT_HEIGHT) + spacing,
            })
            .sum::<f32>()
            - spacing)
            .max(0.0);
        let mut area = ScrollArea::vertical()
            .id_salt("harutal_timeline")
            .auto_shrink([false, false]);
        if let Some(offset) = state.pending_offset.take() {
            area = area.vertical_scroll_offset(offset);
        } else if !had_previous_layout {
            // First frame for this session: start at the newest rows instead of the top.
            let bottom = (total - ui.available_height()).max(0.0);
            area = area.vertical_scroll_offset(bottom);
        }
        let output = area.show_viewport(ui, |ui, viewport| {
            viewport_min_y = viewport.min.y;
            ui.set_min_height(total);
            let content_top = ui.cursor().top();
            // Track estimated positions separately from rendered Y so we know exactly which
            // rows sat above the top edge of the viewport before this pass's measurements.
            let mut est_cursor = 0.0_f32;
            let mut pending_skip = 0.0_f32;
            for position in &positions {
                let estimated = match position {
                    Some(index) => row_height(*index) + spacing,
                    None => state.load_row_height.unwrap_or(LOAD_ROW_DEFAULT_HEIGHT) + spacing,
                };
                let est_top = est_cursor;
                let est_bottom = est_top + estimated;
                if est_bottom < viewport.min.y - VIEWPORT_OVERSCAN
                    || est_top > viewport.max.y + VIEWPORT_OVERSCAN
                {
                    pending_skip += estimated;
                    est_cursor = est_bottom;
                    continue;
                }
                if pending_skip > 0.0 {
                    // Coalesce consecutive off-screen rows into a single spacer allocation.
                    ui.add_space((pending_skip - spacing).max(0.0));
                    pending_skip = 0.0;
                }
                let before = ui.cursor().top();
                // Every row gets its own id scope: widgets that derive a persistent id from a
                // constant salt (scroll areas, labels) would otherwise collide across rows,
                // because `ui.scope` reuses one scope id for all siblings.
                let row_salt = match position {
                    Some(index) => ("timeline-row", *index as u64),
                    None => ("timeline-row-load-earlier", 0),
                };
                ui.push_id(row_salt, |ui| {
                    ui.style_mut().interaction.selectable_labels = true;
                    centered_column(ui, READING_MAX_WIDTH, min_pad, |ui| match position {
                        Some(index) => {
                            render_row(
                                ui,
                                &rows[*index],
                                session,
                                session_dir,
                                &mut state,
                                actions,
                            );
                        }
                        None => {
                            if ui
                                .add(theme.secondary_button(format!(
                                    "Load earlier messages ({window_start} older rows)"
                                )))
                                .clicked()
                            {
                                state.load_requested = true;
                            }
                        }
                    });
                });
                let after = ui.cursor().top();
                let consumed = (after - before).max(1.0);
                let delta = consumed - estimated;
                if est_top < viewport.min.y + 1.0 && delta.abs() > 0.5 {
                    above_anchor_delta += delta;
                }
                match position {
                    Some(index) => {
                        rendered_heights.push((*index, (consumed - spacing).max(1.0)));
                    }
                    None => rendered_load_height = Some((consumed - spacing).max(1.0)),
                }
                if let Some(index) = position
                    && let Some(block) = row_block_cached(&rows[*index], session, &cached_rows)
                {
                    let row_rect = Rect::from_min_max(
                        egui::pos2(ui.max_rect().left(), before),
                        egui::pos2(ui.max_rect().right(), after),
                    );
                    if ui.rect_contains_pointer(row_rect) {
                        let badge = paint_row_block_badge(ui, row_rect, block);
                        let response = ui
                            .interact(
                                badge,
                                ui.scope_id().with(("row-block-badge", index)),
                                egui::Sense::click(),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                        if response.clicked() {
                            ui.ctx().copy_text(block.label());
                        }
                        response.on_hover_text(block.copy_hint());
                    }
                }
                est_cursor = est_bottom;
            }
            if pending_skip > 0.0 {
                ui.add_space((pending_skip - spacing).max(0.0));
            }
            collapse_toggled = take_collapse_toggle(ui.ctx());
            let left = ui.max_rect().left();
            if let Some(y) = jump_to_y {
                ui.scroll_to_rect_animation(
                    Rect::from_min_size(egui::pos2(left, content_top + y), egui::vec2(1.0, 1.0)),
                    Some(egui::Align::TOP),
                    egui::style::ScrollAnimation::none(),
                );
            } else if jump_to_latest || (state.following && !collapse_toggled && !scrolling_up) {
                // Follow the conversation (or the minimap's latest jump): keep the newest rows
                // at the bottom. A collapsible toggle or upward scroll detaches immediately so
                // the clicked header or scrolled content never snaps back.
                let bottom = ui.cursor().top() - spacing;
                ui.scroll_to_rect_animation(
                    Rect::from_min_size(egui::pos2(left, bottom - 1.0), egui::vec2(1.0, 1.0)),
                    None,
                    egui::style::ScrollAnimation::none(),
                );
            }
        });
        let offset = output.state.clamped_offset().y;
        let max_offset = (output.content_size.y - output.inner_rect.height()).max(0.0);
        state.last_content_height = output.content_size.y;
        state.offset = offset;
        state.viewport_height = output.inner_rect.height();
        state.following = !scrolling_up && offset >= max_offset - 1.0;
        (output.id, output.state)
    };
    drop(heights_guard);
    let mut heights_changed = false;
    if !rendered_heights.is_empty() {
        let mut stored = heights_arc.lock().unwrap_or_else(PoisonError::into_inner);
        for (index, height) in rendered_heights {
            if stored
                .get(&index)
                .is_none_or(|previous| (previous - height).abs() > 0.5)
            {
                heights_changed = true;
            }
            stored.insert(index, height);
        }
    }
    if rendered_load_height.is_some() {
        if state.load_row_height.is_none_or(|previous| {
            (previous - rendered_load_height.unwrap_or(previous)).abs() > 0.5
        }) {
            heights_changed = true;
        }
        state.load_row_height = rendered_load_height;
    }
    // Restore next-frame scroll state after a same-frame anchor discard pass so pass 0's wheel
    // delta and kinetic velocity apply exactly once without pulling extra unmeasured rows into
    // pass 1.
    if let Some((next_offset, saved_state)) = state.post_anchor_restore.take() {
        saved_state.store(ui.ctx(), scroll_output_id);
        let adjusted_next = (next_offset + above_anchor_delta).max(0.0);
        state.pending_offset = Some(adjusted_next);
        state.offset = adjusted_next;
        if heights_changed {
            ui.ctx().request_repaint();
        }
    } else {
        // Scroll-anchor stabilization: when an unmeasured row above the viewport top renders with
        // a height different from its estimate, re-render pass 1 at `viewport_min_y + delta`
        // (keeping the exact same visible anchor pixel-stable) and carry `pass 0`'s post-wheel
        // offset forward to the next frame.
        let should_anchor = above_anchor_delta.abs() > 0.5
            && !state.following
            && jump_to_y.is_none()
            && !jump_to_latest
            && !collapse_toggled
            && had_previous_layout
            && viewport_min_y > 0.5;
        if should_anchor {
            let pass1_offset = (viewport_min_y + above_anchor_delta).max(0.0);
            let next_offset = (state.offset + above_anchor_delta).max(0.0);
            state.pending_offset = Some(pass1_offset);
            state.post_anchor_restore = Some((next_offset, scroll_output_state));
            state.offset = next_offset;
            ui.ctx()
                .request_discard("timeline scroll anchor stabilized");
        } else if heights_changed {
            // A measured row height changed the layout; repaint once so the view settles
            // immediately instead of shifting on the next unrelated frame.
            ui.ctx().request_repaint();
        }
    }
    ui.ctx().data_mut(|data| data.insert_temp(state_id, state));
}

/// Renders the narrow turn minimap strip to the left of the timeline.
///
/// Each user message is one marker; the turn at the viewport center is highlighted. Clicking a
/// marker returns the full row index to scroll to.
#[cfg(test)]
fn turn_markers(
    session: &SessionViewModel,
    rows: &[RowKind],
    row_tops: &[f32],
    total_height: f32,
) -> Vec<(usize, f32, String)> {
    let timeline = session.timeline();
    let total_height = total_height.max(1.0);
    let mut turns: Vec<(usize, f32, String)> = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        if let RowKind::Item(item_index) = row
            && let Some(UiTimelineItem::UserMessage { content, .. }) = timeline.get(*item_index)
        {
            let top = row_tops.get(index).copied().unwrap_or(0.0);
            turns.push((
                index,
                (top / total_height).clamp(0.0, 1.0),
                turn_preview(content),
            ));
        }
    }
    turns
}

/// What a minimap click asks the timeline to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MinimapJump {
    /// Scroll to the given full row index.
    Row(usize),
    /// Jump to the newest message and follow the conversation again.
    Latest,
}

/// Responsive geometry for the turn minimap so markers remain crisp and easy to hit from
/// 1080p laptops up to 4K monitors and `HiDPI` OS font scales.
#[derive(Debug, Clone, Copy)]
struct MinimapMetrics {
    scale: f32,
    strip_width: f32,
    panel_width: f32,
    pill_width: f32,
    min_pill_height: f32,
    max_pill_height: f32,
    guide_stroke: f32,
    teardrop_radius: f32,
}

impl MinimapMetrics {
    fn for_viewport(avail_height: f32, body_px: f32) -> Self {
        let font_scale = (body_px / 13.0).clamp(1.0, 2.0);
        let height_scale = (avail_height / 820.0).clamp(1.0, 2.0);
        let scale = font_scale.max(height_scale).clamp(1.0, 2.0);
        let strip_width = (MINIMAP_BASE_WIDTH * scale).round();
        Self {
            scale,
            strip_width,
            panel_width: strip_width + (8.0 * scale).round(),
            pill_width: 6.0 * scale,
            min_pill_height: 5.0 * scale,
            max_pill_height: 14.0 * scale,
            guide_stroke: (1.5 * scale).clamp(1.2, 2.6),
            teardrop_radius: MINIMAP_BASE_TEARDROP_RADIUS * scale,
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Minimap needs row geometry, viewport scroll state, theme, and responsive metrics."
)]
fn draw_turn_minimap(
    ui: &mut Ui,
    turn_entries: &[(usize, String)],
    row_tops: &[f32],
    total_height: f32,
    viewport_center_full: f32,
    state: &TimelineState,
    theme: &HarutalTheme,
    metrics: MinimapMetrics,
) -> Option<MinimapJump> {
    if turn_entries.is_empty() {
        return None;
    }
    let total_height = total_height.max(1.0);
    let turns: Vec<(usize, f32, &str)> = turn_entries
        .iter()
        .map(|(index, preview)| {
            let top = row_tops.get(*index).copied().unwrap_or(0.0);
            (
                *index,
                (top / total_height).clamp(0.0, 1.0),
                preview.as_str(),
            )
        })
        .collect();
    let height = ui.available_height().max(1.0);
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(metrics.strip_width, height),
        egui::Sense::click(),
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Session minimap"));
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);

    let latest_y = rect.bottom() - metrics.teardrop_radius * 2.1 - 2.0 * metrics.scale;
    let latest_rect = Rect::from_min_max(
        egui::pos2(
            rect.left(),
            (latest_y - metrics.teardrop_radius * 1.6).max(rect.top()),
        ),
        rect.max,
    );
    let track_top = rect.top() + metrics.max_pill_height * 0.5 + 2.0;
    let track_bottom =
        (latest_rect.top() - metrics.max_pill_height * 0.5 - 4.0 * metrics.scale).max(track_top);
    let track_span = (track_bottom - track_top).max(1.0);
    let marker_y = |fraction: f32| track_top + fraction.clamp(0.0, 1.0) * track_span;

    let viewport_center_fraction = (viewport_center_full / total_height).clamp(0.0, 1.0);
    let active = turns
        .iter()
        .rposition(|(_, fraction, _)| *fraction <= viewport_center_fraction);

    let over_latest = response
        .hover_pos()
        .is_some_and(|pointer| latest_rect.contains(pointer));
    let hovered = if over_latest {
        None
    } else {
        response.hover_pos().and_then(|pointer| {
            turns
                .iter()
                .enumerate()
                .min_by(|(_, (_, left, _)), (_, (_, right, _))| {
                    let left_distance = (marker_y(*left) - pointer.y).abs();
                    let right_distance = (marker_y(*right) - pointer.y).abs();
                    left_distance
                        .partial_cmp(&right_distance)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .map(|(index, _)| index)
        })
    };

    let painter = ui.painter_at(rect);
    let guide = theme.hairline;
    let active_color = theme.accent;
    let idle_color = theme.border_strong;
    let hover_color = theme.fg_sec;
    let dash_height = (track_span / (turns.len() as f32 * 2.2))
        .clamp(metrics.min_pill_height, metrics.max_pill_height);
    let center_x = rect.center().x;
    let first = marker_y(turns[0].1);
    // The guide line runs from the first turn marker all the way down to the latest teardrop.
    painter.line_segment(
        [
            egui::pos2(center_x, first),
            egui::pos2(center_x, latest_y.max(first)),
        ],
        egui::Stroke::new(metrics.guide_stroke, guide),
    );
    for (index, (_, top, _)) in turns.iter().enumerate() {
        let y = marker_y(*top).clamp(
            rect.top() + dash_height * 0.5,
            latest_rect.top() - dash_height * 0.5,
        );
        let is_active = active == Some(index);
        let is_hovered = hovered == Some(index);
        let (half_height, half_width) = if is_active || is_hovered {
            (dash_height * 0.68, metrics.pill_width * 0.62)
        } else {
            (dash_height * 0.5, metrics.pill_width * 0.5)
        };
        if is_hovered {
            painter.rect_filled(
                Rect::from_center_size(
                    egui::pos2(center_x, y),
                    egui::vec2(
                        (half_width + 3.0 * metrics.scale) * 2.0,
                        (half_height + 3.0 * metrics.scale) * 2.0,
                    ),
                ),
                half_width + 3.0 * metrics.scale,
                if is_active {
                    theme.accent_soft
                } else {
                    theme.hover_surface
                },
            );
        }
        let color = if is_active {
            active_color
        } else if is_hovered {
            hover_color
        } else {
            idle_color
        };
        painter.rect_filled(
            Rect::from_center_size(
                egui::pos2(center_x, y),
                egui::vec2(half_width * 2.0, half_height * 2.0),
            ),
            half_width,
            color,
        );
    }
    // The bottom teardrop is the "latest message" target: clicking it returns to the newest
    // rows and resumes following the conversation.
    if over_latest {
        painter.circle_filled(
            egui::pos2(center_x, latest_y + metrics.teardrop_radius * 0.45),
            metrics.teardrop_radius * 1.65,
            theme.hover_surface,
        );
    }
    let latest_color = if over_latest || state.following {
        active_color
    } else {
        idle_color
    };
    paint_teardrop(
        &painter,
        egui::pos2(center_x, latest_y),
        metrics.teardrop_radius,
        latest_color,
    );

    let mut jumped = None;
    if over_latest {
        render_minimap_hover_card(
            ui.ctx(),
            theme,
            rect,
            latest_y,
            "Latest message",
            None,
            "Jump to the newest message and resume following.",
            metrics.scale,
        );
        if response.clicked() {
            jumped = Some(MinimapJump::Latest);
        }
    } else if let Some(index) = hovered {
        let (_, fraction, preview) = &turns[index];
        let y = marker_y(*fraction);
        let status_tag = if active == Some(index) {
            Some("Current")
        } else {
            None
        };
        render_minimap_hover_card(
            ui.ctx(),
            theme,
            rect,
            y,
            &format!("Turn {}", index + 1),
            status_tag,
            preview,
            metrics.scale,
        );
        if response.clicked() {
            jumped = Some(MinimapJump::Row(turns[index].0));
        }
    }
    jumped
}

/// Renders a floating message-preview tooltip directly beside the hovered minimap dot.
#[expect(
    clippy::too_many_arguments,
    reason = "Floating preview card needs screen geometry, turn metadata, and theme."
)]
fn render_minimap_hover_card(
    ctx: &egui::Context,
    theme: &HarutalTheme,
    rail_rect: Rect,
    anchor_y: f32,
    heading: &str,
    status_pill: Option<&str>,
    preview_text: &str,
    scale: f32,
) {
    let screen = ctx.content_rect();
    let card_w = (300.0 * scale.clamp(1.0, 1.35))
        .min((screen.width() - rail_rect.right() - 28.0).max(180.0));
    let height_key = egui::Id::unique("harutal_minimap_preview_h");
    let prev_h = ctx.data(|d| d.get_temp::<f32>(height_key).unwrap_or(68.0));
    let left =
        (rail_rect.right() + 10.0).min((screen.right() - card_w - 12.0).max(screen.left() + 12.0));
    let min_top = rail_rect.top().max(screen.top() + 8.0);
    let max_top = (rail_rect.bottom().min(screen.bottom() - 8.0) - prev_h).max(min_top);
    let top = (anchor_y - prev_h * 0.5).clamp(min_top, max_top);

    let area = egui::Area::new(egui::Id::unique("harutal_minimap_hover_preview"))
        .order(egui::Order::Tooltip)
        .fixed_pos(egui::pos2(left, top))
        .interactable(false)
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(theme.tip_bg)
                .stroke(Stroke::new(1.0, theme.border_strong))
                .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                .inner_margin(Margin::symmetric(11, 8))
                .show(ui, |ui| {
                    let inner_w = card_w - 22.0;
                    ui.set_min_width(inner_w);
                    ui.set_max_width(inner_w);
                    ui.spacing_mut().item_spacing.y = 5.0;
                    egui::Sides::new().shrink_left().show(
                        ui,
                        |ui| {
                            ui.label(RichText::new(heading).strong().small().color(
                                if status_pill.is_some() {
                                    theme.accent
                                } else {
                                    theme.tip_fg
                                },
                            ));
                        },
                        |ui| {
                            if let Some(tag) = status_pill {
                                theme.paint_pill(
                                    ui,
                                    tag,
                                    theme.accent,
                                    theme.accent_soft,
                                    theme.border,
                                );
                            } else {
                                ui.label(
                                    RichText::new("Click to jump").small().color(theme.fg_muted),
                                );
                            }
                        },
                    );
                    let (line_rect, _) =
                        ui.allocate_exact_size(egui::vec2(inner_w, 1.0), egui::Sense::hover());
                    ui.painter().hline(
                        line_rect.x_range(),
                        line_rect.center().y,
                        Stroke::new(1.0, theme.hairline),
                    );
                    ui.add(
                        egui::Label::new(RichText::new(preview_text).small().color(theme.tip_fg))
                            .wrap(),
                    );
                });
        });

    let measured_h = area.response.rect.height();
    if (measured_h - prev_h).abs() > 1.0 && measured_h > 10.0 {
        ctx.data_mut(|d| d.insert_temp(height_key, measured_h));
    }
}

/// Paints a teardrop marker (round head, point at the bottom) used for the latest message.
fn paint_teardrop(painter: &egui::Painter, center: egui::Pos2, radius: f32, color: Color32) {
    painter.circle_filled(center, radius, color);
    painter.add(egui::epaint::Shape::convex_polygon(
        vec![
            egui::pos2(center.x - radius * 0.82, center.y + radius * 0.3),
            egui::pos2(center.x + radius * 0.82, center.y + radius * 0.3),
            egui::pos2(center.x, center.y + radius * 2.1),
        ],
        color,
        egui::Stroke::NONE,
    ));
}

/// Bounded preview of a user message shown when hovering a turn dot on the minimap.
fn turn_preview(content: &[UserContentPart]) -> String {
    const MAX_PREVIEW_CHARS: usize = 220;
    let mut text = String::new();
    for part in content {
        match part {
            UserContentPart::Text { text: part_text } => {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(part_text);
            }
            UserContentPart::Image(_) => {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str("[image]");
            }
        }
    }
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut preview: String = collapsed.chars().take(MAX_PREVIEW_CHARS).collect();
    if collapsed.chars().count() > MAX_PREVIEW_CHARS {
        preview.push('…');
    }
    if preview.is_empty() {
        preview.push_str("(empty message)");
    }
    preview
}

/// Returns the collapsible block that should be open while following the conversation.
fn active_collapse_key(session: &SessionViewModel, rows: &[RowKind]) -> Option<AutoOpenKey> {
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
fn auto_open_override(key: &AutoOpenKey, state: &mut TimelineState) -> Option<bool> {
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

fn render_row(
    ui: &mut Ui,
    row: &RowKind,
    session: &SessionViewModel,
    session_dir: Option<&Path>,
    state: &mut TimelineState,
    actions: &mut Vec<TimelineAction>,
) {
    match row {
        RowKind::AppNotice(notice) | RowKind::SessionNotice(notice) => render_notice(ui, notice),
        RowKind::Instructions => {
            if let Some(instructions) = session.instructions() {
                render_instructions(ui, instructions);
            }
        }
        RowKind::Item(index) => {
            if let Some(item) = session.timeline().get(*index) {
                render_timeline_item(ui, item, session, session_dir, state, actions);
            }
        }
        RowKind::ProgramGroup { program, nested } => {
            let timeline = session.timeline();
            if let Some(item) = timeline.get(*program) {
                render_program_card(ui, item, nested, timeline, &session.block_summaries, state);
            }
        }
        RowKind::ProbeGroup { steps } => {
            render_probe_group(
                ui,
                steps,
                session.timeline(),
                &session.block_summaries,
                state,
            );
        }
        RowKind::Streaming => {
            render_streaming_assistant(
                ui,
                &session.streaming_reasoning,
                &session.streaming_text,
                state,
            );
        }
        RowKind::Interrupted => render_interrupted(ui),
        RowKind::EmptyHint => {
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new("No messages yet. Type below and press Enter to send.").weak(),
                );
            });
        }
        RowKind::ProviderDropSummary {
            total,
            records,
            reasons,
        } => render_provider_drop_summary(ui, *total, *records, reasons),
        RowKind::FileEdits { id, files, .. } => render_file_edits(ui, id, files, actions),
    }
}

/// Renders an auto-grouped exploration run of `>= 2` consecutive read-only probe steps.
///
/// Expands the first 4 steps initially with an explicit `"Show M more steps"` pagination control
/// so long read-only exploration chains never drown the timeline.
fn render_probe_group(
    ui: &mut Ui,
    steps: &[ProbeStep],
    timeline: &[UiTimelineItem],
    block_summaries: &BTreeMap<BlockId, BlockSummary>,
    state: &mut TimelineState,
) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let mut first_block: Option<BlockId> = None;
    let mut last_block: Option<BlockId> = None;
    let mut total_duration = Duration::ZERO;
    let mut first_call_id = String::new();
    for step in steps {
        if let Some(UiTimelineItem::Program {
            call_id,
            block_id,
            duration,
            ..
        }) = timeline.get(step.program)
        {
            if first_call_id.is_empty() {
                first_call_id = call_id.to_string();
            }
            if let Some(bid) = block_id {
                if first_block.is_none() {
                    first_block = Some(*bid);
                }
                last_block = Some(*bid);
            }
            if let Some(d) = duration {
                total_duration = total_duration.saturating_add(*d);
            }
        }
    }
    let block_span = match (first_block, last_block) {
        (Some(a), Some(b)) if a != b => format!("blocks {}–{}", a.as_u64(), b.as_u64()),
        (Some(a), _) => a.to_string(),
        _ => String::new(),
    };
    let duration_text = if total_duration > Duration::ZERO {
        format_duration(total_duration)
    } else {
        String::new()
    };
    let label = format!("Explored {} steps", steps.len());
    let mut details: Vec<(&str, Color32)> = Vec::new();
    if !block_span.is_empty() {
        details.push((&block_span, theme.fg_muted));
    }
    if !duration_text.is_empty() {
        details.push((&duration_text, theme.fg_muted));
    }

    let show_all_id = egui::Id::unique(("harutal_probe_group_all", &first_call_id));
    let mut show_all = ui
        .ctx()
        .data(|data| data.get_temp::<bool>(show_all_id).unwrap_or(false));

    compact_row(
        ui,
        ("probe-group", first_call_id),
        row_atoms(&label, &details),
        None,
        |ui| {
            let visible_count = if show_all {
                steps.len()
            } else {
                steps.len().min(4)
            };
            for step in steps.iter().take(visible_count) {
                if let Some(item) = timeline.get(step.program) {
                    render_program_card(ui, item, &step.nested, timeline, block_summaries, state);
                }
            }
            let remaining = steps.len().saturating_sub(visible_count);
            if remaining > 0
                && ui
                    .add(theme.quiet_button(format!("Show {remaining} more steps"), false))
                    .clicked()
            {
                show_all = true;
                ui.ctx()
                    .data_mut(|data| data.insert_temp(show_all_id, show_all));
            }
        },
    );
}

/// Renders the Tier B mutation card (`Edited +added -removed path`) with a header-level
/// `"Inspector ↗"` deep-link and inline non-wrapping diffs when expanded.
fn render_file_edits(
    ui: &mut Ui,
    id: &str,
    files: &[FileEditStat],
    actions: &mut Vec<TimelineAction>,
) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let added: u32 = files.iter().map(|file| file.added).sum();
    let removed: u32 = files.iter().map(|file| file.removed).sum();
    let count = format!(
        "{} file{}",
        files.len(),
        if files.len() == 1 { "" } else { "s" }
    );
    let primary_path = files.first().map(|f| f.path.as_str()).unwrap_or("");
    let state_id = ui.make_persistent_id(("file-edits", id));
    let mut state =
        egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), state_id, false);
    egui::Frame::new()
        .fill(theme.view_bg)
        .stroke(Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            let mut toggled = false;
            let header_id = ui.scope_id().with(("file-edits-hdr", id));
            let mut hdr = egui::Frame::NONE
                .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                .inner_margin(Margin::symmetric(4, 2))
                .begin(ui);
            {
                let ui = &mut hdr.content_ui;
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let arrow = if state.is_open() {
                        icon::CARET_DOWN
                    } else {
                        icon::CARET_RIGHT
                    };
                    let toggle_resp = ui
                        .add(
                            egui::Label::new(
                                RichText::new(arrow)
                                    .family(crate::os_theme::phosphor_family())
                                    .small()
                                    .color(theme.fg_muted),
                            )
                            .sense(Sense::click()),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    let edited_resp = ui
                        .add(
                            egui::Label::new(
                                RichText::new("Edited").small().strong().color(theme.fg),
                            )
                            .sense(Sense::click()),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    let stats_text = format!("+{added} -{removed}");
                    let stats_resp = ui
                        .add(
                            egui::Label::new(
                                RichText::new(&stats_text)
                                    .monospace()
                                    .small()
                                    .color(if added > 0 { theme.pos } else { theme.danger }),
                            )
                            .sense(Sense::click()),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    let summary_job = if primary_path.is_empty() {
                        let mut job = egui::text::LayoutJob::default();
                        job.append(
                            &count,
                            0.0,
                            egui::TextFormat {
                                font_id: egui::FontId::monospace(11.5),
                                color: theme.fg_sec,
                                ..Default::default()
                            },
                        );
                        job
                    } else {
                        let mut job = egui::text::LayoutJob::default();
                        job.append(
                            primary_path,
                            0.0,
                            egui::TextFormat {
                                font_id: egui::FontId::monospace(11.5),
                                color: theme.fg_sec,
                                ..Default::default()
                            },
                        );
                        job.append(
                            &count,
                            8.0,
                            egui::TextFormat {
                                font_id: egui::FontId::proportional(11.5),
                                color: theme.fg_muted,
                                ..Default::default()
                            },
                        );
                        job
                    };
                    if toggle_resp.clicked() || edited_resp.clicked() || stats_resp.clicked() {
                        toggled = true;
                    }
                    let inspect_reserve = 92.0_f32;
                    let path_w = (ui.available_width() - inspect_reserve).max(40.0);
                    ui.allocate_ui_with_layout(
                        egui::vec2(path_w, 20.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            let path_resp = ui
                                .add(
                                    egui::Label::new(summary_job)
                                        .sense(Sense::click())
                                        .truncate(),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand);
                            if path_resp.clicked() {
                                toggled = true;
                            }
                        },
                    );
                    if let Some(first) = files.first() {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add(
                                    theme
                                        .quiet_button("Inspector", false)
                                        .with_trailing_icon(icon::ARROW_UP_RIGHT)
                                        .with_accessible_label("Inspector ↗")
                                        .min_size(egui::vec2(0.0, 22.0)),
                                )
                                .clicked()
                            {
                                actions
                                    .push(TimelineAction::OpenFileInInspector(first.path.clone()));
                            }
                        });
                    }
                });
            }
            let hdr_rect = hdr.allocate_space(ui).rect;
            let hdr_resp = ui
                .interact(hdr_rect, header_id, Sense::click())
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            if hdr_resp.hovered() {
                hdr.frame.fill = theme.hover_surface;
            }
            hdr.paint(ui);
            if hdr_resp.clicked() {
                toggled = true;
            }
            if toggled {
                state.toggle(ui);
                mark_collapse_toggle(ui);
            }
            state.show_body_unindented(ui, |ui| {
                ui.add_space(6.0);
                ui.spacing_mut().item_spacing.y = 6.0;
                for file in files {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(&file.path)
                                .monospace()
                                .small()
                                .color(theme.fg),
                        );
                        ui.label(
                            RichText::new(format!("+{}", file.added))
                                .monospace()
                                .small()
                                .color(theme.pos),
                        );
                        ui.label(
                            RichText::new(format!("-{}", file.removed))
                                .monospace()
                                .small()
                                .color(theme.danger),
                        );
                        if ui
                            .add(
                                theme
                                    .quiet_button("Inspector", false)
                                    .with_trailing_icon(icon::ARROW_UP_RIGHT)
                                    .with_accessible_label("Inspector ↗"),
                            )
                            .clicked()
                        {
                            actions.push(TimelineAction::OpenFileInInspector(file.path.clone()));
                        }
                    });
                    if !file.diff.is_empty() {
                        render_non_wrapping_diff(
                            ui,
                            ("file-edit-diff", id, &file.path),
                            &file.diff,
                            &theme,
                            DIFF_MAX_HEIGHT,
                        );
                    }
                }
            });
            state.store(ui.ctx());
        });
}
fn render_timeline_item(
    ui: &mut Ui,
    item: &UiTimelineItem,
    session: &SessionViewModel,
    session_dir: Option<&Path>,
    state: &mut TimelineState,
    actions: &mut Vec<TimelineAction>,
) {
    match item {
        UiTimelineItem::UserMessage {
            content,
            shadowed,
            protected,
            ..
        } => render_user_message(ui, content, *shadowed, *protected, session_dir, actions),
        UiTimelineItem::AssistantMessage {
            seq,
            content,
            shadowed,
            ..
        } => render_assistant_message(ui, content, *shadowed, *seq, state),
        UiTimelineItem::Program { .. } => {
            render_program_card(
                ui,
                item,
                &[],
                session.timeline(),
                &session.block_summaries,
                state,
            );
        }
        UiTimelineItem::HostTool { .. } => render_host_tool(ui, item),
        UiTimelineItem::Approval {
            call,
            reason,
            decision,
            ..
        } => render_approval_entry(ui, call, reason.as_deref(), decision.as_ref()),
        UiTimelineItem::Compaction(card) => render_compaction_card(ui, card),
        UiTimelineItem::RuntimeReset {
            reason, shadowed, ..
        } => render_runtime_reset(ui, *reason, *shadowed),
        UiTimelineItem::Retry {
            seq,
            attempt,
            max_attempts,
            delay,
            error,
            ..
        } => render_retry(ui, *seq, *attempt, *max_attempts, *delay, error),
        UiTimelineItem::RequestFailure {
            seq,
            attempts,
            error,
            ..
        } => render_request_failure(ui, *seq, *attempts, error),
        UiTimelineItem::Reminder {
            seq,
            tier,
            input_tokens,
            effective_input_tokens,
            compactable,
            summaries,
        } => render_reminder_audit(
            ui,
            *seq,
            *tier,
            *input_tokens,
            *effective_input_tokens,
            compactable,
            summaries,
        ),
        UiTimelineItem::Diagnostic { diagnostic, .. } => render_diagnostic(ui, diagnostic),
    }
}

fn render_notice(ui: &mut Ui, notice: &Notice) {
    let (label, color) = match notice.level {
        NoticeLevel::Error => ("Error", ERROR_COLOR),
        NoticeLevel::Warning => ("Warning", WARN_COLOR),
        NoticeLevel::Success => ("Success", OK_COLOR),
    };
    ui.group(|ui| {
        ui.label(RichText::new(label).strong().color(color));
        ui.add(
            egui::Label::new(RichText::new(&notice.message))
                .selectable(true)
                .wrap(),
        );
    });
}

fn render_instructions(ui: &mut Ui, instructions: &InstructionsData) {
    ui.group(|ui| {
        ui.label(RichText::new("Project instructions").strong());
        if instructions.files.is_empty() {
            ui.label(RichText::new("No AGENTS.md or AGENTS.local.md files are loaded.").weak());
        } else {
            let files = instructions
                .files
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            ui.add(
                egui::Label::new(RichText::new(format!("Loaded: {files}")).small())
                    .selectable(true)
                    .wrap(),
            );
        }
        if !instructions.text.is_empty() {
            let response = egui::CollapsingHeader::new("Show instructions")
                .id_salt("harutal_instructions")
                .default_open(false)
                .show(ui, |ui| {
                    scroll_code(
                        ui,
                        "instructions-text",
                        &instructions.text,
                        CODE_BLOCK_MAX_HEIGHT,
                    );
                });
            if response.header_response.clicked() {
                mark_collapse_toggle(ui);
            }
        }
    });
}

fn render_user_message(
    ui: &mut Ui,
    content: &[UserContentPart],
    shadowed: bool,
    protected: bool,
    session_dir: Option<&Path>,
    actions: &mut Vec<TimelineAction>,
) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    egui::Frame::new()
        .fill(theme.view_alt)
        .stroke(Stroke::new(1.0, theme.hairline))
        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("User").small().strong().color(theme.fg_sec));
                if protected {
                    ui.label(
                        RichText::new("current message")
                            .small()
                            .color(theme.fg_muted),
                    );
                }
                if shadowed {
                    ui.label(
                        RichText::new("shadowed by compaction")
                            .small()
                            .color(theme.fg_muted),
                    );
                }
            });
            for part in content {
                match part {
                    UserContentPart::Text { text } => render_markdown(ui, text),
                    UserContentPart::Image(image) => {
                        render_image_attachment(ui, image, session_dir, actions);
                    }
                }
            }
        });
}

fn render_markdown(ui: &mut Ui, text: &str) {
    if text.trim().is_empty() {
        return;
    }
    let cache = markdown_cache(ui.ctx());
    let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
    let max_w = ui.available_width().max(120.0);
    ui.allocate_ui_with_layout(
        egui::vec2(max_w, 0.0),
        egui::Layout::top_down(egui::Align::LEFT),
        |ui| {
            ui.set_width(max_w);
            ui.set_max_width(max_w);
            // Leave `wrap_mode` at `None` so `CommonMarkViewer` wraps prose/lists inside its
            // main-wrap layout while allowing `egui::Grid` Markdown tables inside horizontal
            // scroll areas to size columns to natural text width instead of squishing column 0.
            ui.style_mut().wrap_mode = None;
            CommonMarkViewer::new()
                .table_column_spacing(16.0)
                .show(ui, &mut guard, text);
        },
    );
}

fn markdown_cache(ctx: &egui::Context) -> Arc<Mutex<CommonMarkCache>> {
    let id = egui::Id::unique("harutal_commonmark_cache");
    if let Some(cache) = ctx.data(|data| data.get_temp::<Arc<Mutex<CommonMarkCache>>>(id)) {
        return cache;
    }
    let cache = Arc::new(Mutex::new(CommonMarkCache::default()));
    ctx.data_mut(|data| data.insert_temp(id, Arc::clone(&cache)));
    cache
}

#[derive(Clone)]
enum ThumbState {
    Loaded(egui::TextureHandle),
    Unavailable(String),
}

type ThumbCache = HashMap<(Sha256Digest, Option<std::path::PathBuf>), ThumbState>;

const THUMBNAIL_CACHE_LIMIT: usize = 64;

fn thumbnail_state(
    ctx: &egui::Context,
    session_dir: Option<&Path>,
    image: &ImageRef,
) -> ThumbState {
    let cache_id = egui::Id::unique("harutal_thumbnail_cache");
    let key = (image.sha256, session_dir.map(Path::to_path_buf));
    if let Some(cached) = ctx.data(|data| {
        let cache = data.get_temp::<ThumbCache>(cache_id)?;
        cache.get(&key).cloned()
    }) {
        return cached;
    }
    let state = load_thumbnail(ctx, session_dir, image);
    let cached = state.clone();
    ctx.data_mut(|data| {
        let cache = data.get_temp_mut_or_default::<ThumbCache>(cache_id);
        if cache.len() >= THUMBNAIL_CACHE_LIMIT {
            cache.clear();
        }
        cache.insert(key, cached);
    });
    state
}

fn load_thumbnail(ctx: &egui::Context, session_dir: Option<&Path>, image: &ImageRef) -> ThumbState {
    let Some(dir) = session_dir else {
        return ThumbState::Unavailable("session blob store is not available".to_owned());
    };
    let session = SessionDir::new(dir);
    let path = session.blob_path(&image.sha256);
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return ThumbState::Unavailable("image blob is missing from this session".to_owned());
        }
        Err(error) => {
            return ThumbState::Unavailable(format!(
                "image blob could not be inspected: {}",
                error.kind()
            ));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
        return ThumbState::Unavailable("image blob is not a regular file".to_owned());
    }
    if metadata.len() > MAX_THUMBNAIL_BLOB_BYTES {
        return ThumbState::Unavailable(format!(
            "image blob exceeds the {MAX_THUMBNAIL_BLOB_BYTES}-byte thumbnail limit"
        ));
    }
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(error) => {
            return ThumbState::Unavailable(format!(
                "image blob could not be opened: {}",
                error.kind()
            ));
        }
    };
    let mut bytes = Vec::new();
    let mut limited = file.take(MAX_THUMBNAIL_BLOB_BYTES + 1);
    if let Err(error) = limited.read_to_end(&mut bytes) {
        return ThumbState::Unavailable(format!("image blob could not be read: {}", error.kind()));
    }
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_THUMBNAIL_BLOB_BYTES {
        return ThumbState::Unavailable("image blob exceeds the thumbnail byte limit".to_owned());
    }
    let actual = Sha256Digest::from_bytes(&bytes);
    if actual != image.sha256 {
        return ThumbState::Unavailable("image blob content does not match its digest".to_owned());
    }
    let limits = BlobLimits {
        max_image_bytes: MAX_THUMBNAIL_BLOB_BYTES,
        max_pixels: blobs::DEFAULT_MAX_PIXELS,
    };
    if let Err(error) = blobs::validate_image(&bytes, &limits) {
        return ThumbState::Unavailable(format!(
            "image blob is not a valid PNG/JPEG/WebP image: {error}"
        ));
    }
    let Some(color_image) = crate::composer::decode_preview(&bytes) else {
        return ThumbState::Unavailable(
            "image could not be decoded within the preview budget".to_owned(),
        );
    };
    let texture = ctx.load_texture(
        format!("harutal-thumb-{}", image.sha256),
        color_image,
        egui::TextureOptions::LINEAR,
    );
    ThumbState::Loaded(texture)
}

fn render_image_attachment(
    ui: &mut Ui,
    image: &ImageRef,
    session_dir: Option<&Path>,
    actions: &mut Vec<TimelineAction>,
) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    match thumbnail_state(ui.ctx(), session_dir, image) {
        ThumbState::Loaded(texture) => {
            let size = thumbnail_display_size(image);
            let img_resp = ui
                .add(egui::Image::new((texture.id(), size)).sense(Sense::click()))
                .on_hover_text("Click to inspect full image");
            if img_resp.clicked() {
                actions.push(TimelineAction::OpenImageLightbox(image.clone()));
            }
            render_image_meta_row(ui, image, &theme);
        }
        ThumbState::Unavailable(reason) => {
            egui::Frame::new()
                .fill(theme.warn_soft)
                .stroke(Stroke::new(1.0, theme.warn_border))
                .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                .inner_margin(Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("Image unavailable")
                            .strong()
                            .color(theme.warn),
                    );
                    ui.add(
                        egui::Label::new(RichText::new(reason).small())
                            .selectable(true)
                            .wrap(),
                    );
                    render_image_meta_row(ui, image, &theme);
                });
        }
    }
}

fn render_image_meta_row(ui: &mut Ui, image: &ImageRef, theme: &HarutalTheme) {
    let name = image.name.as_deref().map_or_else(
        || "untitled image".to_owned(),
        |name| {
            let cleaned = sanitize_untrusted_text(name, MAX_NAME_CHARS);
            if cleaned.is_empty() {
                "untitled image".to_owned()
            } else {
                cleaned
            }
        },
    );
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.add(egui::Label::new(RichText::new(&name).small().color(theme.fg_sec)).selectable(true));
        for chip in [
            format!("{}×{}", image.width.get(), image.height.get()),
            format_bytes(image.bytes.get()),
            image.media_type.as_str().to_owned(),
        ] {
            egui::Frame::new()
                .fill(theme.code_bg)
                .stroke(Stroke::new(1.0, theme.hairline))
                .corner_radius(CornerRadius::same(3))
                .inner_margin(Margin::symmetric(5, 1))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(chip)
                            .small()
                            .monospace()
                            .color(theme.fg_muted),
                    );
                });
        }
    });
}

fn thumbnail_display_size(image: &ImageRef) -> egui::Vec2 {
    let width = image.width.get() as f32;
    let height = image.height.get() as f32;
    let scale = (THUMBNAIL_MAX_WIDTH / width)
        .min(THUMBNAIL_MAX_HEIGHT / height)
        .min(1.0);
    egui::vec2((width * scale).max(1.0), (height * scale).max(1.0))
}

fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} bytes")
    }
}

/// Tight group frame used for timeline blocks so each entry stays compact.
fn card_frame(ui: &Ui) -> egui::Frame {
    egui::Frame::group(ui.style()).inner_margin(egui::Margin::symmetric(6, 3))
}

/// Collapses whitespace and bounds a preview string to `max_chars` Unicode characters.
fn single_line_preview(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return String::new();
    }
    let mut preview: String = collapsed.chars().take(max_chars).collect();
    if collapsed.chars().count() > max_chars {
        preview.push('…');
    }
    preview
}

/// egui temporary-memory key recording that a timeline collapsible header was clicked.
fn collapse_toggle_id() -> egui::Id {
    egui::Id::unique("harutal_timeline_collapse_toggle")
}

/// Records that a timeline collapsible header was clicked on this frame.
fn mark_collapse_toggle(ui: &Ui) {
    ui.ctx()
        .data_mut(|data| data.insert_temp(collapse_toggle_id(), true));
}

/// Reads and clears the collapsible-toggle flag for the current frame.
fn take_collapse_toggle(ctx: &egui::Context) -> bool {
    ctx.data_mut(|data| {
        data.remove_temp::<bool>(collapse_toggle_id())
            .unwrap_or(false)
    })
}

/// Renders one compact single-line collapsible row (label + spaced preview).
fn compact_row<R>(
    ui: &mut Ui,
    id_salt: impl egui::AsIdSalt,
    header: egui::text::LayoutJob,
    open: Option<bool>,
    add_body: impl FnOnce(&mut Ui) -> R,
) -> egui::CollapsingResponse<R> {
    let response = egui::CollapsingHeader::new(header)
        .default_open(false)
        .open(open)
        .id_salt(id_salt)
        .wrap_mode(egui::TextWrapMode::Truncate)
        .show(ui, add_body);
    if response.header_response.clicked() {
        mark_collapse_toggle(ui);
    }
    response
}

/// Builds a single styled `LayoutJob` (`label` followed by spaced detail atoms) so narrow
/// viewports truncate the trailing detail instead of collapsing the leading label (`Think`,
/// `run_code`) into `...`.
fn row_atoms(label: &str, details: &[(&str, Color32)]) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let label_font = egui::FontId::proportional(11.5);
    let detail_font = egui::FontId::proportional(11.5);
    job.append(
        label,
        0.0,
        egui::TextFormat {
            font_id: label_font,
            color: Color32::PLACEHOLDER,
            ..Default::default()
        },
    );
    for (detail, color) in details {
        if detail.is_empty() {
            continue;
        }
        job.append(
            detail,
            8.0,
            egui::TextFormat {
                font_id: detail_font.clone(),
                color: *color,
                ..Default::default()
            },
        );
    }
    job
}

fn render_assistant_message(
    ui: &mut Ui,
    content: &[AssistantPart],
    shadowed: bool,
    seq: Seq,
    state: &mut TimelineState,
) {
    if shadowed {
        ui.label(RichText::new("shadowed by compaction").small().weak());
    }
    for (index, part) in content.iter().enumerate() {
        match part {
            AssistantPart::Reasoning { text } => {
                let key = AutoOpenKey::Reasoning {
                    seq: seq.0,
                    part: index,
                };
                render_reasoning(ui, text, ("reasoning", seq.0, index as u64), &key, state);
            }
            AssistantPart::Text { text } => render_markdown(ui, text),
        }
    }
}

fn render_reasoning(
    ui: &mut Ui,
    text: &str,
    id_salt: (&'static str, u64, u64),
    key: &AutoOpenKey,
    state: &mut TimelineState,
) {
    let open = auto_open_override(key, state);
    let preview = single_line_preview(text, 120);
    let atoms = row_atoms("Think", &[(&preview, ui.visuals().weak_text_color())]);
    compact_row(ui, id_salt, atoms, open, |ui| {
        ui.add(
            egui::Label::new(RichText::new(text).monospace().small())
                .selectable(true)
                .wrap(),
        );
    });
}

fn render_streaming_assistant(ui: &mut Ui, reasoning: &str, text: &str, state: &mut TimelineState) {
    if !reasoning.is_empty() {
        render_reasoning(
            ui,
            reasoning,
            ("reasoning-stream", 0, 0),
            &AutoOpenKey::StreamingReasoning,
            state,
        );
    }
    if !text.is_empty() {
        render_markdown(ui, text);
        ui.label(RichText::new("streaming…").small().weak());
    } else if reasoning.is_empty() {
        ui.label(RichText::new("Waiting for output…").small().weak());
    }
}

fn render_program_card(
    ui: &mut Ui,
    item: &UiTimelineItem,
    nested: &[usize],
    timeline: &[UiTimelineItem],
    block_summaries: &BTreeMap<BlockId, BlockSummary>,
    state: &mut TimelineState,
) {
    let UiTimelineItem::Program {
        call_id,
        block_id,
        code,
        timeout,
        output,
        outcome,
        duration,
        result,
    } = item
    else {
        return;
    };
    let (status, color) = program_status(outcome.as_ref());
    let weak = ui.visuals().weak_text_color();
    let mut details: Vec<(String, Color32)> = vec![(status.to_owned(), color)];
    if let Some(duration) = duration {
        details.push((format_duration(*duration), weak));
    }
    if let Some(block_id) = block_id {
        details.push((block_id.to_string(), weak));
        details.push((
            block_tool_counts(*block_id, nested, timeline, block_summaries),
            weak,
        ));
    }
    if *timeout > Duration::ZERO {
        let near_timeout = duration.is_some_and(|d| d.mul_f32(1.33) >= *timeout);
        if matches!(outcome, Some(ProgramOutcome::Timeout)) || near_timeout {
            details.push((format!("timeout {}", format_duration(*timeout)), weak));
        }
    }
    if let Some(footer) = truncated_footer(result.as_ref(), *block_id) {
        details.push((footer, ui.visuals().strong_text_color()));
    }
    let detail_refs: Vec<(&str, Color32)> = details
        .iter()
        .map(|(text, color)| (text.as_str(), *color))
        .collect();
    let open = auto_open_override(
        &AutoOpenKey::Program {
            call_id: call_id.to_string(),
        },
        state,
    );
    compact_row(
        ui,
        ("program-details", call_id.to_string()),
        row_atoms("run_code", &detail_refs),
        open,
        |ui| {
            ui.label(RichText::new("Python").small().weak());
            scroll_code_lang(ui, "program-source", code, "py", CODE_BLOCK_MAX_HEIGHT);
            render_program_output(ui, output);
            render_program_outcome(ui, outcome.as_ref(), output);
            if let Some(result) = result {
                render_program_result(ui, result, *block_id);
            }
        },
    );
    for &nested_index in nested {
        if let Some(nested_item) = timeline.get(nested_index) {
            ui.indent(("nested-tools", call_id.to_string()), |ui| {
                render_host_tool(ui, nested_item);
            });
        }
    }
}

fn program_status(outcome: Option<&ProgramOutcome>) -> (&'static str, Color32) {
    match outcome {
        None => ("running", INFO_COLOR),
        Some(ProgramOutcome::Ok { .. }) => ("ok", OK_COLOR),
        Some(ProgramOutcome::Error { .. }) => ("error", ERROR_COLOR),
        Some(ProgramOutcome::Timeout) => ("timeout", ERROR_COLOR),
        Some(ProgramOutcome::Abort) => ("aborted", WARN_COLOR),
        Some(ProgramOutcome::OutputLimit) => ("output limit", ERROR_COLOR),
        Some(ProgramOutcome::WorkerExit { .. }) => ("worker exit", ERROR_COLOR),
    }
}

fn truncated_footer(result: Option<&UiToolResult>, block_id: Option<BlockId>) -> Option<String> {
    let result = result?;
    let block_id = block_id?;
    let ToolOutcome::Ok(ToolResultPayload::RunCode { text }) = &result.outcome else {
        return None;
    };
    let footer = block_footer(block_id);
    if text.trim_end().ends_with(&footer) || text.contains("[truncated:") {
        Some(footer)
    } else {
        None
    }
}

fn block_tool_counts(
    block_id: BlockId,
    nested: &[usize],
    timeline: &[UiTimelineItem],
    block_summaries: &BTreeMap<BlockId, BlockSummary>,
) -> String {
    let tools: BTreeMap<ToolName, u32> = if let Some(summary) = block_summaries.get(&block_id) {
        summary.tools.clone()
    } else {
        let mut counts: BTreeMap<ToolName, u32> = BTreeMap::new();
        for &index in nested {
            if let Some(UiTimelineItem::HostTool { call, .. }) = timeline.get(index) {
                *counts.entry(call.tool_name()).or_insert(0) += 1;
            }
        }
        counts
    };
    let total: u32 = tools.values().sum();
    if total == 0 {
        return "0 tool calls".to_owned();
    }
    let breakdown = tools
        .iter()
        .map(|(name, count)| format!("{name} ×{count}"))
        .collect::<Vec<_>>()
        .join(", ");
    let noun = if total == 1 {
        "tool call"
    } else {
        "tool calls"
    };
    format!("{total} {noun} ({breakdown})")
}

fn render_program_output(ui: &mut Ui, output: &[UiProgramOutput]) {
    if output.is_empty() {
        return;
    }
    ui.label(RichText::new("Output").small().weak());
    let mut groups: Vec<(OutputStream, String)> = Vec::new();
    for chunk in output {
        if let Some((stream, text)) = groups.last_mut()
            && *stream == chunk.stream
        {
            text.push_str(&chunk.text);
        } else {
            groups.push((chunk.stream, chunk.text.clone()));
        }
    }
    ScrollArea::vertical()
        .id_salt("program-output")
        .max_height(OUTPUT_MAX_HEIGHT)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for (stream, text) in &groups {
                let (label, color) = match stream {
                    OutputStream::Stdout => ("stdout", ui.visuals().text_color()),
                    OutputStream::Stderr => ("stderr", WARN_COLOR),
                };
                ui.label(RichText::new(format!("[{label}]")).small().color(color));
                ui.add(
                    egui::Label::new(RichText::new(text).monospace())
                        .selectable(true)
                        .wrap(),
                );
            }
        });
}

fn render_program_outcome(
    ui: &mut Ui,
    outcome: Option<&ProgramOutcome>,
    output: &[UiProgramOutput],
) {
    match outcome {
        None => {
            ui.label(RichText::new("Program has not ended yet.").small().weak());
        }
        Some(ProgramOutcome::Ok { value }) => {
            if let Some(value) = value {
                ui.label(RichText::new("Result").small().weak());
                scroll_code_lang(
                    ui,
                    "program-result-value",
                    &pretty_json(value),
                    "json",
                    CODE_BLOCK_MAX_HEIGHT,
                );
            }
        }
        Some(ProgramOutcome::Error { message }) => {
            render_program_failure(ui, "error", message, output);
        }
        Some(ProgramOutcome::Timeout) => {
            render_program_failure(ui, "timeout", "the program exceeded its timeout", output);
        }
        Some(ProgramOutcome::Abort) => {
            render_program_failure(ui, "aborted", "the program was stopped", output);
        }
        Some(ProgramOutcome::OutputLimit) => {
            render_program_failure(
                ui,
                "output limit",
                "the program exceeded its output limit",
                output,
            );
        }
        Some(ProgramOutcome::WorkerExit { exit_code }) => {
            let message = match exit_code {
                Some(code) => format!("the worker exited unexpectedly with code {code}"),
                None => "the worker exited unexpectedly".to_owned(),
            };
            render_program_failure(ui, "worker exit", &message, output);
        }
    }
}

fn render_program_failure(ui: &mut Ui, kind: &str, message: &str, output: &[UiProgramOutput]) {
    ui.label(
        RichText::new(format!("Error kind: {kind}"))
            .strong()
            .color(ERROR_COLOR),
    );
    ui.add(
        egui::Label::new(RichText::new(message))
            .selectable(true)
            .wrap(),
    );
    match log_excerpt(output) {
        Some(excerpt) => {
            ui.label(RichText::new("Log excerpt").small().weak());
            scroll_code(ui, "program-failure-excerpt", &excerpt, OUTPUT_MAX_HEIGHT);
        }
        None => {
            ui.label(RichText::new("(no program output)").small().weak());
        }
    }
}

fn log_excerpt(output: &[UiProgramOutput]) -> Option<String> {
    let mut combined = String::new();
    for chunk in output {
        combined.push_str(&chunk.text);
    }
    if combined.is_empty() {
        return None;
    }
    const MAX_EXCERPT_CHARS: usize = 2_000;
    let char_count = combined.chars().count();
    if char_count <= MAX_EXCERPT_CHARS {
        return Some(combined);
    }
    let skip = char_count - MAX_EXCERPT_CHARS;
    let start = combined
        .char_indices()
        .nth(skip)
        .map_or(combined.len(), |(index, _)| index);
    Some(format!("…{}", &combined[start..]))
}

fn render_program_result(ui: &mut Ui, result: &UiToolResult, block_id: Option<BlockId>) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let duration_label = format_duration(result.duration);
    let response = egui::CollapsingHeader::new(row_atoms(
        "Model-visible result",
        &[(&duration_label, theme.fg_muted)],
    ))
    .default_open(false)
    .id_salt(("program-result", result.seq.0))
    .show(ui, |ui| match &result.outcome {
        ToolOutcome::Ok(ToolResultPayload::RunCode { text }) => {
            scroll_code(ui, "program-result-text", text, CODE_BLOCK_MAX_HEIGHT);
            if text.contains("[truncated:") {
                ui.label(
                    RichText::new("Result was truncated to the 64 KiB model-visible cap.")
                        .small()
                        .weak(),
                );
            }
            if let Some(footer) = block_id.map(block_footer)
                && text.trim_end().ends_with(&footer)
            {
                ui.label(RichText::new(footer).monospace().strong());
            }
        }
        ToolOutcome::Ok(ToolResultPayload::HostTool(_)) => {
            ui.label(RichText::new("Unexpected nested tool result for run_code.").weak());
        }
        ToolOutcome::Err(error) => render_tool_error(ui, error),
    });
    if response.header_response.clicked() {
        mark_collapse_toggle(ui);
    }
}

fn render_host_tool(ui: &mut Ui, item: &UiTimelineItem) {
    let UiTimelineItem::HostTool {
        seq,
        call_id,
        call,
        result,
        ..
    } = item
    else {
        return;
    };
    let (status, color) = match result {
        None => ("pending", WARN_COLOR),
        Some(result) => match result.outcome {
            ToolOutcome::Ok(_) => ("ok", OK_COLOR),
            ToolOutcome::Err(_) => ("error", ERROR_COLOR),
        },
    };
    let weak = ui.visuals().weak_text_color();
    let mut details: Vec<(String, Color32)> = vec![
        (single_line_preview(&host_tool_preview(call), 80), weak),
        (status.to_owned(), color),
    ];
    if let Some(result) = result {
        details.push((format_duration(result.duration), weak));
    }
    let detail_refs: Vec<(&str, Color32)> = details
        .iter()
        .map(|(text, color)| (text.as_str(), *color))
        .collect();
    compact_row(
        ui,
        ("host-tool", seq.0, call_id.to_string()),
        row_atoms(host_tool_label(call), &detail_refs),
        None,
        |ui| {
            ui.label(RichText::new("Arguments").small().weak());
            scroll_code_lang(
                ui,
                "tool-arguments",
                &tool_arguments_json(call),
                "json",
                CODE_BLOCK_MAX_HEIGHT,
            );
            match result {
                None => {
                    ui.label(RichText::new("Waiting for result…").weak());
                }
                Some(result) => render_tool_outcome(ui, call, &result.outcome),
            }
        },
    );
}

/// Short human label for one host tool call, as shown in the compact timeline row.
fn host_tool_label(call: &HostToolCall) -> &'static str {
    match call {
        HostToolCall::FsRead(_) => "Read file",
        HostToolCall::FsList(_) => "List files",
        HostToolCall::FsGlob(_) => "Find files",
        HostToolCall::FsGrep(_) => "Find text",
        HostToolCall::FsWrite(_) => "Write file",
        HostToolCall::FsEdit(_) => "Edit file",
        HostToolCall::ShellExec(_) => "Run command",
        HostToolCall::ContextStats(_) => "Context stats",
        HostToolCall::ContextCompact(_) => "Context compact",
        HostToolCall::ContextRecall(_) => "Context recall",
    }
}

/// One-line target preview for one host tool call.
fn host_tool_preview(call: &HostToolCall) -> String {
    match call {
        HostToolCall::FsRead(args) => args.path.clone(),
        HostToolCall::FsList(args) => args.path.clone().unwrap_or_else(|| ".".to_owned()),
        HostToolCall::FsGlob(args) => args.pattern.clone(),
        HostToolCall::FsGrep(args) => args.pattern.clone(),
        HostToolCall::FsWrite(args) => args.path.clone(),
        HostToolCall::FsEdit(args) => args.path.clone(),
        HostToolCall::ShellExec(args) => args.command.clone(),
        HostToolCall::ContextStats(args) => match &args.range {
            Some(range) => format!("block {}..{}", range.from.as_u64(), range.to.as_u64()),
            None => "all".to_owned(),
        },
        HostToolCall::ContextCompact(args) => {
            let ranges = args.ranges.as_ref().map_or(0, Vec::len);
            match (ranges, &args.drop_images_before) {
                (0, Some(_)) => "drop images".to_owned(),
                (count, Some(_)) => format!("{count} range(s) + drop images"),
                (count, None) => format!("{count} range(s)"),
            }
        }
        HostToolCall::ContextRecall(args) => args.block_id.to_string(),
    }
}

fn tool_arguments_json(call: &HostToolCall) -> String {
    match serde_json::to_value(call) {
        Ok(value) => {
            let args = value.get("args").cloned().unwrap_or(value);
            pretty_json(&args)
        }
        Err(error) => format!("<arguments unavailable: {error}>"),
    }
}

fn render_tool_outcome(ui: &mut Ui, call: &HostToolCall, outcome: &ToolOutcome) {
    match outcome {
        ToolOutcome::Err(error) => render_tool_error(ui, error),
        ToolOutcome::Ok(ToolResultPayload::HostTool(output)) => {
            render_host_tool_output(ui, call, output);
        }
        ToolOutcome::Ok(ToolResultPayload::RunCode { text }) => {
            scroll_code(ui, "run-code-result", text, CODE_BLOCK_MAX_HEIGHT);
        }
    }
}

fn render_tool_error(ui: &mut Ui, error: &ToolError) {
    let record = error.to_wire_record();
    let code = tool_error_code_text(record.code);
    ui.label(
        RichText::new(format!("Error [{code}]"))
            .strong()
            .color(ERROR_COLOR),
    );
    ui.add(
        egui::Label::new(RichText::new(record.message))
            .selectable(true)
            .wrap(),
    );
}

fn tool_error_code_text(code: ToolErrorCode) -> String {
    serde_json::to_value(code)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{code:?}"))
}

fn render_host_tool_output(ui: &mut Ui, call: &HostToolCall, output: &HostToolOutput) {
    match output {
        HostToolOutput::FsWrite(FsWriteOutput {
            bytes,
            lines,
            created,
            diff,
            ..
        }) => {
            ui.label(
                RichText::new(format!(
                    "Wrote {bytes} bytes ({lines} lines); created: {}",
                    if *created { "yes" } else { "no" }
                ))
                .small(),
            );
            match diff {
                Some(diff) => render_diff(ui, diff),
                None => {
                    ui.label(RichText::new("No diff recorded.").weak());
                }
            }
        }
        HostToolOutput::FsEdit(FsEditOutput {
            replacements,
            diff,
            first_changed_line,
            ..
        }) => {
            ui.label(RichText::new(format!("Applied {replacements} replacement(s)")).small());
            if let Some(line) = first_changed_line {
                ui.label(RichText::new(format!("First changed line: {line}")).small());
            }
            render_diff(ui, diff);
        }
        HostToolOutput::ShellExec(output) => render_shell_output(ui, call, output),
        HostToolOutput::FsRead(FsReadOutput {
            content,
            start_line,
            end_line,
            total_lines,
            truncated,
            ..
        }) => {
            ui.label(
                RichText::new(format!(
                    "Read lines {start_line}–{end_line} of {total_lines}; truncated: {}",
                    if *truncated { "yes" } else { "no" }
                ))
                .small(),
            );
            scroll_code(ui, "fs-read-content", content, CODE_BLOCK_MAX_HEIGHT);
        }
        HostToolOutput::FsList(FsListOutput { entries }) => {
            let lines = entries
                .iter()
                .map(|entry| {
                    let size = entry
                        .size
                        .map_or_else(String::new, |size| format!(" ({size} bytes)"));
                    format!("{}{size}", entry.name)
                })
                .collect::<Vec<_>>()
                .join("\n");
            if lines.is_empty() {
                ui.label(RichText::new("(empty directory)").weak());
            } else {
                scroll_code(ui, "fs-list-entries", &lines, CODE_BLOCK_MAX_HEIGHT);
            }
        }
        HostToolOutput::FsGlob(FsGlobOutput { paths, truncated }) => {
            ui.label(
                RichText::new(format!(
                    "{} path(s); truncated: {}",
                    paths.len(),
                    if *truncated { "yes" } else { "no" }
                ))
                .small(),
            );
            scroll_code(
                ui,
                "fs-glob-paths",
                &paths.join("\n"),
                CODE_BLOCK_MAX_HEIGHT,
            );
        }
        HostToolOutput::FsGrep(FsGrepOutput { matches, truncated }) => {
            ui.label(
                RichText::new(format!(
                    "{} match(es); truncated: {}",
                    matches.len(),
                    if *truncated { "yes" } else { "no" }
                ))
                .small(),
            );
            let lines = matches
                .iter()
                .map(|item| format!("{}:{}: {}", item.path, item.line, item.text))
                .collect::<Vec<_>>()
                .join("\n");
            scroll_code(ui, "fs-grep-matches", &lines, CODE_BLOCK_MAX_HEIGHT);
        }
        HostToolOutput::ContextStats(stats) | HostToolOutput::ContextCompact(stats) => {
            scroll_code_lang(
                ui,
                "context-stats",
                &pretty_json(stats),
                "json",
                CODE_BLOCK_MAX_HEIGHT,
            );
        }
        HostToolOutput::ContextRecall(output) => {
            let end = output.offset + output.text.chars().count() as u64;
            ui.label(
                RichText::new(format!(
                    "Recalled {} chars {}–{end} of {}; truncated: {}",
                    output.block_id,
                    output.offset,
                    output.total_chars,
                    if output.truncated { "yes" } else { "no" }
                ))
                .small(),
            );
            scroll_code(
                ui,
                "context-recall-text",
                &output.text,
                CODE_BLOCK_MAX_HEIGHT,
            );
        }
    }
}

fn render_shell_output(ui: &mut Ui, call: &HostToolCall, output: &ShellExecOutput) {
    if let HostToolCall::ShellExec(args) = call {
        ui.add(
            egui::Label::new(RichText::new(format!("Command: {}", args.command)).monospace())
                .selectable(true)
                .wrap(),
        );
        ui.add(
            egui::Label::new(
                RichText::new(format!(
                    "Cwd: {}",
                    args.cwd.as_deref().unwrap_or("(workspace default)")
                ))
                .monospace(),
            )
            .selectable(true)
            .wrap(),
        );
    }
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let (exit, exit_fg, exit_bg) = match output.exit_code {
        Some(0) => ("exit code 0".to_owned(), theme.pos, theme.pos_soft),
        Some(code) => (format!("exit code {code}"), theme.danger, theme.danger_soft),
        None => (
            "exit code none (signal or timeout)".to_owned(),
            theme.warn,
            theme.warn_soft,
        ),
    };
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        egui::Frame::new()
            .fill(exit_bg)
            .corner_radius(CornerRadius::same(3))
            .inner_margin(Margin::symmetric(6, 1))
            .show(ui, |ui| {
                ui.label(RichText::new(exit).small().monospace().color(exit_fg));
            });
        if output.timed_out {
            egui::Frame::new()
                .fill(theme.danger_soft)
                .corner_radius(CornerRadius::same(3))
                .inner_margin(Margin::symmetric(6, 1))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("timeout: yes")
                            .small()
                            .monospace()
                            .color(theme.danger),
                    );
                });
        } else {
            ui.label(RichText::new("timeout: no").small().color(theme.fg_muted));
        }
    });
    if !output.stdout.is_empty() {
        ui.label(RichText::new("stdout").small().weak());
        scroll_code(ui, "shell-stdout", &output.stdout, OUTPUT_MAX_HEIGHT);
    }
    if !output.stderr.is_empty() {
        ui.label(RichText::new("stderr").small().weak());
        scroll_code(ui, "shell-stderr", &output.stderr, OUTPUT_MAX_HEIGHT);
    }
    if output.stdout.is_empty() && output.stderr.is_empty() {
        ui.label(RichText::new("(no captured output)").weak());
    }
}

fn render_diff(ui: &mut Ui, diff: &str) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    ui.label(RichText::new("Diff").small().color(theme.fg_muted));
    if diff.is_empty() {
        ui.label(RichText::new("(empty diff)").small().color(theme.fg_muted));
        return;
    }
    render_non_wrapping_diff(ui, "tool-diff", diff, &theme, DIFF_MAX_HEIGHT);
}

fn render_compaction_card(ui: &mut Ui, card: &UiCompactionCard) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let (status_short, status_color) = match &card.status {
        UiCompactionStatus::Committed => ("committed", theme.pos),
        UiCompactionStatus::Failed { .. } => ("failed", theme.danger),
        UiCompactionStatus::Cancelled => ("cancelled", theme.warn),
        UiCompactionStatus::Unclosed => ("unclosed (interrupted)", theme.danger),
    };
    let trigger = match card.trigger {
        CompactionTrigger::ModelBlocks => "model blocks",
        CompactionTrigger::Threshold => "threshold",
        CompactionTrigger::Overflow => "overflow",
        CompactionTrigger::ManualComplete => "manual complete",
    };
    let range = match card.end_seq {
        Some(end) => format!("seq {}–{}", card.start_seq, end),
        None => format!("seq {}–?", card.start_seq),
    };
    let mut header_job = egui::text::LayoutJob::default();
    header_job.append(
        "Compaction",
        0.0,
        egui::TextFormat {
            font_id: egui::FontId::proportional(11.5),
            color: theme.fg_sec,
            ..Default::default()
        },
    );
    header_job.append(
        trigger,
        8.0,
        egui::TextFormat {
            font_id: egui::FontId::proportional(11.5),
            color: theme.fg_muted,
            ..Default::default()
        },
    );
    header_job.append(
        status_short,
        8.0,
        egui::TextFormat {
            font_id: egui::FontId::proportional(11.5),
            color: status_color,
            ..Default::default()
        },
    );
    header_job.append(
        &range,
        8.0,
        egui::TextFormat {
            font_id: egui::FontId::monospace(11.0),
            color: theme.fg_muted,
            ..Default::default()
        },
    );
    egui::Frame::new()
        .fill(theme.view_alt)
        .stroke(Stroke::new(1.0, theme.hairline))
        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            let response = egui::CollapsingHeader::new(header_job)
            .default_open(false)
            .id_salt(("compaction", card.compaction_id.to_string()))
            .show(ui, |ui| {
                ui.label(
                    RichText::new(format!("Status: {status_short}"))
                        .strong()
                        .color(status_color),
                );
                if !card.prunes.is_empty() {
                    ui.label(
                        RichText::new(format!("Prune actions ({})", card.prunes.len())).strong(),
                    );
                    for prune in &card.prunes {
                        render_prune(ui, prune);
                    }
                }
                if !card.summaries.is_empty() {
                    ui.label(
                        RichText::new(format!("Summaries ({})", card.summaries.len())).strong(),
                    );
                    for summary in &card.summaries {
                        render_compaction_summary(ui, summary);
                    }
                }
                match &card.status {
                    UiCompactionStatus::Failed { error } => {
                        ui.label(RichText::new(format!("Failure: {error}")).color(theme.danger));
                    }
                    UiCompactionStatus::Unclosed => {
                        ui.label(
                            RichText::new(
                                "No compaction/end was recorded; recovery treats this transaction as interrupted and it does not alter the transcript.",
                            )
                            .color(theme.danger),
                        );
                    }
                    UiCompactionStatus::Committed | UiCompactionStatus::Cancelled => {}
                }
                ui.label(
                    RichText::new(
                        "Read-only originals for this transaction are visible in the Inspector Log tab.",
                    )
                    .small()
                    .color(theme.fg_muted),
                );
            });
            if response.header_response.clicked() {
                mark_collapse_toggle(ui);
            }
        });
}

fn render_prune(ui: &mut Ui, prune: &harutal_store::projection::UiCompactionPrune) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    match &prune.action {
        PruneAction::ToolResultsDropped {
            block_id,
            replacement_text,
        } => {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(
                    RichText::new(format!("seq {}", prune.seq))
                        .small()
                        .monospace()
                        .color(theme.fg_muted),
                );
                ui.label(
                    RichText::new(format!("target seq {}", prune.target_seq))
                        .small()
                        .monospace()
                        .color(theme.fg_muted),
                );
                ui.label(
                    RichText::new(format!("tool results dropped for {block_id}"))
                        .small()
                        .color(theme.fg_sec),
                );
            });
            if !replacement_text.is_empty() {
                scroll_code(
                    ui,
                    ("prune-replacement", prune.seq.0),
                    replacement_text,
                    120.0,
                );
            }
        }
        PruneAction::ImagesDropped { replacement } => {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(
                    RichText::new(format!("seq {}", prune.seq))
                        .small()
                        .monospace()
                        .color(theme.fg_muted),
                );
                ui.label(
                    RichText::new(format!("target seq {}", prune.target_seq))
                        .small()
                        .monospace()
                        .color(theme.fg_muted),
                );
                ui.label(
                    RichText::new(format!(
                        "images dropped ({} replacement part(s))",
                        replacement.len()
                    ))
                    .small()
                    .color(theme.fg_sec),
                );
            });
            for part in replacement {
                if let UserContentPart::Text { text } = part {
                    ui.add(
                        egui::Label::new(RichText::new(text).monospace())
                            .selectable(true)
                            .wrap(),
                    );
                }
            }
        }
    }
}

fn render_compaction_summary(ui: &mut Ui, summary: &UiCompactionSummary) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    ui.group(|ui| {
        ui.label(RichText::new(&summary.tag).monospace().strong());
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.label(
                RichText::new(format!(
                    "blocks {}–{}",
                    summary.block_range.from.as_u64(),
                    summary.block_range.to.as_u64()
                ))
                .small()
                .monospace()
                .color(theme.fg_sec),
            );
            ui.label(
                RichText::new(format!("anchor seq {}", summary.anchor_seq))
                    .small()
                    .monospace()
                    .color(theme.fg_muted),
            );
            ui.label(
                RichText::new(format!("{} chars", summary.chars))
                    .small()
                    .color(theme.fg_muted),
            );
        });
        if let Some(freed) = summary.chars_freed {
            ui.label(RichText::new(format!("freed {freed} chars")).small());
        }
        if let Some(model) = &summary.model {
            ui.label(RichText::new(format!("model: {model}")).small().weak());
        }
        ui.label(
            RichText::new(if summary.active {
                "live in model projection"
            } else {
                "not live (shadowed)"
            })
            .small()
            .weak(),
        );
        scroll_code(
            ui,
            ("summary-text", summary.seq.0),
            &summary.text,
            SUMMARY_TEXT_MAX_HEIGHT,
        );
    });
}

fn render_retry(
    ui: &mut Ui,
    seq: Seq,
    attempt: NonZeroU32,
    max_attempts: NonZeroU32,
    delay: Duration,
    error: &ProviderErrorSummary,
) {
    let headline = format!(
        "Retrying request ({}/{}) in {}",
        attempt.get(),
        max_attempts.get(),
        format_retry_delay(delay)
    );
    ui.group(|ui| {
        ui.label(RichText::new(&headline).strong().color(WARN_COLOR));
        ui.add(
            egui::Label::new(RichText::new(error_summary_line(error)).small())
                .selectable(true)
                .wrap(),
        );
        let response = egui::CollapsingHeader::new("Details")
            .default_open(false)
            .id_salt(("retry-details", seq.0))
            .show(ui, |ui| {
                let details = error_details(error);
                ui.add(
                    egui::Label::new(RichText::new(&details).monospace())
                        .selectable(true)
                        .wrap(),
                );
                copy_button(ui, &details);
            });
        if response.header_response.clicked() {
            mark_collapse_toggle(ui);
        }
    });
}

fn render_request_failure(
    ui: &mut Ui,
    seq: Seq,
    attempts: NonZeroU32,
    error: &ProviderErrorSummary,
) {
    ui.group(|ui| {
        ui.label(
            RichText::new(format!(
                "Request failed after {} attempt(s)",
                attempts.get()
            ))
            .strong()
            .color(ERROR_COLOR),
        );
        ui.add(
            egui::Label::new(RichText::new(error_summary_line(error)))
                .selectable(true)
                .wrap(),
        );
        let response = egui::CollapsingHeader::new("Details")
            .default_open(false)
            .id_salt(("failure-details", seq.0))
            .show(ui, |ui| {
                let details = error_details(error);
                ui.add(
                    egui::Label::new(RichText::new(&details).monospace())
                        .selectable(true)
                        .wrap(),
                );
                copy_button(ui, &details);
            });
        if response.header_response.clicked() {
            mark_collapse_toggle(ui);
        }
        ui.label(
            RichText::new("Send your message again to retry. There is no Resume button in v1.")
                .small()
                .weak(),
        );
    });
}

fn error_summary_line(error: &ProviderErrorSummary) -> String {
    format!("{}: {}", error.kind, error.message)
}

fn error_details(error: &ProviderErrorSummary) -> String {
    format!(
        "kind: {}\nstatus: {}\nprovider_request_id: {}\nmessage: {}",
        error.kind,
        error
            .status_code
            .map_or_else(|| "none".to_owned(), |code| code.to_string()),
        error.provider_request_id.as_deref().unwrap_or("none"),
        error.message
    )
}

fn render_interrupted(ui: &mut Ui) {
    ui.group(|ui| {
        ui.label(RichText::new("Stream interrupted").strong().color(WARN_COLOR));
        ui.label(
            RichText::new(
                "The last turn ended without a terminal event and was closed as interrupted. It is not retried automatically.",
            )
            .small(),
        );
    });
}

fn render_runtime_reset(ui: &mut Ui, reason: ResetReason, shadowed: bool) {
    ui.group(|ui| {
        ui.label(RichText::new("Runtime reset").strong().color(WARN_COLOR));
        ui.add(
            egui::Label::new(RichText::new(runtime_notice_text(reason)))
                .selectable(true)
                .wrap(),
        );
        if shadowed {
            ui.label(RichText::new("shadowed by compaction").small().weak());
        }
    });
}

fn render_reminder_audit(
    ui: &mut Ui,
    seq: Seq,
    tier: ReminderTier,
    input_tokens: u64,
    effective_input_tokens: u64,
    compactable: &harutal_core::compaction::CompactableAggregate,
    summaries: &harutal_core::compaction::SummaryAggregate,
) {
    let (tier_text, color) = match tier {
        ReminderTier::Soft => ("soft", INFO_COLOR),
        ReminderTier::Hard => ("hard", WARN_COLOR),
        ReminderTier::Enforced => ("enforced", ERROR_COLOR),
    };
    let percent = input_tokens
        .saturating_mul(100)
        .checked_div(effective_input_tokens.max(1))
        .unwrap_or(0);
    let weak = ui.visuals().weak_text_color();
    let tokens_part = format!("{input_tokens}/{effective_input_tokens} tokens ({percent}%)");
    let blocks_part = format!("{} blocks / {} chars", compactable.count, compactable.chars);
    let summaries_part = format!("{} summaries", summaries.count);
    card_frame(ui).show(ui, |ui| {
        compact_row(
            ui,
            ("reminder", seq.0),
            row_atoms(
                "Context reminder",
                &[
                    (tier_text, color),
                    (&tokens_part, weak),
                    (&blocks_part, weak),
                    (&summaries_part, weak),
                ],
            ),
            None,
            |ui| {
                ui.label(
                    RichText::new(format!("Tier: {tier_text}"))
                        .small()
                        .strong()
                        .color(color),
                );
                ui.label(
                    RichText::new(format!(
                        "Exact provider input {input_tokens} of {effective_input_tokens} effective input tokens ({percent}%)"
                    ))
                    .small(),
                );
                ui.label(
                    RichText::new(format!(
                        "Compactable blocks: {} ({} chars, {} tool results); live summaries: {} ({} chars)",
                        compactable.count,
                        compactable.chars,
                        compactable.tool_results,
                        summaries.count,
                        summaries.chars
                    ))
                    .small(),
                );
                ui.label(
                    RichText::new(
                        "Log-only audit entry: the reminder text was appended to that request's tail and is never replayed at a historical position.",
                    )
                    .small()
                    .weak(),
                );
            },
        );
    });
}

fn render_approval_entry(
    ui: &mut Ui,
    call: &HostToolCall,
    reason: Option<&str>,
    decision: Option<&harutal_store::projection::UiApprovalDecision>,
) {
    ui.group(|ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Approval").strong());
            ui.label(RichText::new(call.tool_name().to_string()).monospace());
            let label = match decision {
                None => "pending".to_owned(),
                Some(decision) => {
                    let actor = match decision.decided_by {
                        ApprovalActor::User => "user",
                        ApprovalActor::Policy => "policy",
                        ApprovalActor::Cancelled => "Stop",
                    };
                    match decision.decision {
                        ApprovalDecision::Once => format!("allowed once ({actor})"),
                        ApprovalDecision::Session => format!("allowed for session ({actor})"),
                        ApprovalDecision::Deny => format!("denied ({actor})"),
                    }
                }
            };
            ui.label(RichText::new(label).small().weak());
        });
        if let Some(reason) = reason {
            ui.add(
                egui::Label::new(RichText::new(reason).small())
                    .selectable(true)
                    .wrap(),
            );
        }
    });
}

fn render_diagnostic(ui: &mut Ui, diagnostic: &SessionDiagnostic) {
    match diagnostic {
        SessionDiagnostic::Error(error) => {
            ui.group(|ui| {
                ui.label(RichText::new("Error").strong().color(ERROR_COLOR));
                ui.add(
                    egui::Label::new(RichText::new(diagnostic_error_text(error)))
                        .selectable(true)
                        .wrap(),
                );
            });
        }
        SessionDiagnostic::Warning(warning) => {
            ui.group(|ui| {
                ui.label(RichText::new("Warning").strong().color(WARN_COLOR));
                ui.add(
                    egui::Label::new(RichText::new(diagnostic_warning_text(warning)))
                        .selectable(true)
                        .wrap(),
                );
            });
        }
    }
}

fn diagnostic_error_text(error: &DiagnosticError) -> String {
    match error {
        DiagnosticError::Image { error } => format!("Image: {error}"),
        DiagnosticError::Provider { error } => format!("Provider: {error}"),
        DiagnosticError::Store { message } => format!("Store: {message}"),
        DiagnosticError::Config { message } => format!("Config: {message}"),
        DiagnosticError::Runtime { message } => format!("Runtime: {message}"),
    }
}

fn diagnostic_warning_text(warning: &DiagnosticWarning) -> String {
    match warning {
        DiagnosticWarning::ContextWindowBelowBaseline {
            context_window,
            baseline,
        } => format!(
            "Context window {context_window} is below the {baseline}-token baseline; compaction thresholds were recomputed."
        ),
        DiagnosticWarning::OutputLimitExceedsBudget {
            output_limit_tokens,
            context_window,
            safety_margin_tokens,
        } => format!(
            "Output limit {output_limit_tokens} is at least the context window {context_window} minus the {safety_margin_tokens}-token safety margin; no effective input budget remains."
        ),
        DiagnosticWarning::AgentsMdTruncated {
            file,
            kept_bytes,
            original_bytes,
        } => format!(
            "AGENTS.md was truncated: {} ({kept_bytes} of {original_bytes} bytes kept).",
            file.display()
        ),
        DiagnosticWarning::AgentsMdInvalidUtf8 { file } => format!(
            "AGENTS.md was skipped because it is not valid UTF-8: {}.",
            file.display()
        ),
        DiagnosticWarning::ProviderItemsDropped { count, reason } => {
            format!("{count} provider items were dropped: {reason}.")
        }
        DiagnosticWarning::CrashRecoveredBlock { block_id } => {
            format!("Block {block_id} was recovered by append-only crash recovery.")
        }
        DiagnosticWarning::CredentialFallback { name, message } => {
            format!("Credential `{name}` was loaded from the 0600 fallback file: {message}")
        }
        DiagnosticWarning::CredentialCleanupFailed { name, message } => {
            format!("Credential `{name}` cleanup failed: {message}")
        }
        DiagnosticWarning::RuntimeNotice { message } => message.clone(),
    }
}

fn render_provider_drop_summary(
    ui: &mut Ui,
    total: usize,
    records: usize,
    reasons: &BTreeMap<String, usize>,
) {
    ui.group(|ui| {
        ui.label(RichText::new("Warning").strong().color(WARN_COLOR));
        let detail = if records <= 1 && reasons.len() <= 1 {
            let reason = reasons.keys().next().map_or("unknown", String::as_str);
            format!("{total} provider items were dropped: {reason}.")
        } else {
            let reason_text = reasons
                .iter()
                .map(|(reason, count)| format!("{reason}: {count}"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{total} provider items were dropped across {records} records ({reason_text}).")
        };
        ui.add(
            egui::Label::new(RichText::new(detail))
                .selectable(true)
                .wrap(),
        );
    });
}

fn render_load_error(ui: &mut Ui, error: &SessionLoadError, actions: &mut Vec<TimelineAction>) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let border_color = if error.repairable {
        theme.warn
    } else {
        theme.danger
    };
    ui.add_space(32.0);
    centered_column(ui, 520.0, 12.0, |ui| {
        egui::Frame::new()
            .fill(theme.view_bg)
            .stroke(Stroke::new(2.0, border_color))
            .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 8.0;
                    ui.label(
                        RichText::new("Session could not be loaded")
                            .size(15.0)
                            .strong()
                            .color(border_color),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!(
                                "Log: {}",
                                sanitize_untrusted_text(&error.filename, MAX_NAME_CHARS)
                            ))
                            .small()
                            .monospace()
                            .color(theme.fg_sec),
                        )
                        .selectable(true)
                        .wrap(),
                    );
                    egui::Frame::new()
                        .fill(theme.code_bg)
                        .stroke(Stroke::new(1.0, theme.hairline))
                        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                        .inner_margin(Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&error.diagnostic)
                                        .monospace()
                                        .small()
                                        .color(theme.fg),
                                )
                                .selectable(true)
                                .wrap(),
                            );
                        });
                    if error.repairable {
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "The log was not modified. Repair preserves the unreadable trailing bytes in events.jsonl.truncated and truncates only those trailing bytes.",
                                )
                                .small()
                                .color(theme.fg_muted),
                            )
                            .wrap(),
                        );
                    } else {
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "The log was not modified. Open the logs folder for diagnostics.",
                                )
                                .small()
                                .color(theme.fg_muted),
                            )
                            .wrap(),
                        );
                    }
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if error.repairable
                            && ui
                                .add(theme.primary_button("Repair truncated log"))
                                .clicked()
                        {
                            actions.push(TimelineAction::RepairTruncatedLog);
                        }
                        if ui.add(theme.secondary_button("Open logs")).clicked() {
                            actions.push(TimelineAction::OpenLogs);
                        }
                    });
                });
    });
}

fn render_no_session(ui: &mut Ui, app: &AppViewModel) {
    let message = if app.workspace.is_none() {
        "Open a workspace to begin. Configure a provider in Settings."
    } else if app.sessions.is_empty() {
        "No sessions yet. Create a new session in the sidebar."
    } else {
        "Select a session from the sidebar to view its timeline."
    };
    ui.vertical_centered(|ui| {
        ui.label(RichText::new(message).weak());
    });
}

struct RawEventFlags {
    shadowed: HashSet<Seq>,
    failed_compactions: HashSet<Seq>,
    unclosed_compactions: HashSet<Seq>,
}

impl RawEventFlags {
    fn from_projection(projection: &UiProjection) -> Self {
        let mut shadowed = HashSet::new();
        let mut failed_compactions = HashSet::new();
        let mut unclosed_compactions = HashSet::new();
        for item in &projection.timeline {
            match item {
                UiTimelineItem::UserMessage {
                    seq,
                    shadowed: true,
                    ..
                }
                | UiTimelineItem::AssistantMessage {
                    seq,
                    shadowed: true,
                    ..
                }
                | UiTimelineItem::RuntimeReset {
                    seq,
                    shadowed: true,
                    ..
                } => {
                    shadowed.insert(*seq);
                }
                UiTimelineItem::Compaction(card) => {
                    for summary in &card.summaries {
                        for seq in &summary.shadowed_seqs {
                            shadowed.insert(*seq);
                        }
                    }
                    let target = match &card.status {
                        UiCompactionStatus::Failed { .. } => Some(&mut failed_compactions),
                        UiCompactionStatus::Unclosed => Some(&mut unclosed_compactions),
                        UiCompactionStatus::Committed | UiCompactionStatus::Cancelled => None,
                    };
                    if let Some(target) = target {
                        target.insert(card.start_seq);
                        if let Some(end) = card.end_seq {
                            target.insert(end);
                        }
                        for prune in &card.prunes {
                            target.insert(prune.seq);
                        }
                        for summary in &card.summaries {
                            target.insert(summary.seq);
                        }
                    }
                }
                _ => {}
            }
        }
        Self {
            shadowed,
            failed_compactions,
            unclosed_compactions,
        }
    }

    fn label_for(&self, seq: Seq) -> String {
        let mut marks = Vec::new();
        if self.shadowed.contains(&seq) {
            marks.push("shadowed");
        }
        if self.failed_compactions.contains(&seq) {
            marks.push("failed compaction");
        }
        if self.unclosed_compactions.contains(&seq) {
            marks.push("unclosed compaction (interrupted)");
        }
        marks.join(", ")
    }
}

/// Renders the read-only raw event view for `events`, marking shadowed events and failed or
/// unclosed compaction transactions from the current projection.
pub fn show_raw_events(ui: &mut Ui, events: &[EventEnvelope], projection: &UiProjection) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let flags = RawEventFlags::from_projection(projection);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.label(RichText::new("Raw events (read-only)").strong());
        egui::Frame::new()
            .fill(theme.code_bg)
            .stroke(Stroke::new(1.0, theme.hairline))
            .corner_radius(CornerRadius::same(3))
            .inner_margin(Margin::symmetric(6, 1))
            .show(ui, |ui| {
                ui.label(
                    RichText::new(format!("{} events", events.len()))
                        .small()
                        .monospace()
                        .color(theme.fg_muted),
                );
            });
    });
    ui.label(
        RichText::new(
            "Original log events verbatim. Shadowed events and failed/unclosed compactions never alter the transcript.",
        )
        .small()
        .weak(),
    );
    ScrollArea::vertical()
        .id_salt("harutal_raw_events")
        .max_height(RAW_EVENT_MAX_HEIGHT)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            if events.is_empty() {
                ui.label(RichText::new("No events recorded.").weak());
            }
            for envelope in events {
                let marks = flags.label_for(envelope.seq);
                let mut job = egui::text::LayoutJob::default();
                job.append(
                    &format!("seq {}", envelope.seq.0),
                    0.0,
                    egui::TextFormat {
                        font_id: egui::FontId::monospace(11.5),
                        color: theme.fg_muted,
                        ..Default::default()
                    },
                );
                job.append(
                    envelope.event.event_type(),
                    8.0,
                    egui::TextFormat {
                        font_id: egui::FontId::proportional(12.0),
                        color: theme.fg,
                        ..Default::default()
                    },
                );
                if !marks.is_empty() {
                    job.append(
                        &marks,
                        8.0,
                        egui::TextFormat {
                            font_id: egui::FontId::proportional(11.5),
                            color: theme.warn,
                            ..Default::default()
                        },
                    );
                }
                egui::CollapsingHeader::new(job)
                    .id_salt(("raw-event", envelope.seq.0))
                    .default_open(false)
                    .show(ui, |ui| {
                        let pretty =
                            serde_json::to_string_pretty(envelope).unwrap_or_else(|error| {
                                format!("<event could not be rendered: {error}>")
                            });
                        ui.add(
                            egui::Label::new(RichText::new(&pretty).monospace())
                                .selectable(true)
                                .wrap(),
                        );
                        copy_button(ui, &pretty);
                    });
            }
        });
}

fn pretty_json<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string_pretty(value)
        .unwrap_or_else(|error| format!("<value could not be rendered: {error}>"))
}

fn format_duration(duration: Duration) -> String {
    let millis = duration.as_millis();
    if millis < 1_000 {
        format!("{millis} ms")
    } else {
        format!("{:.1} s", millis as f64 / 1_000.0)
    }
}

fn format_retry_delay(delay: Duration) -> String {
    let millis = delay.as_millis();
    if millis < 1_000 {
        format!("{millis}ms")
    } else if millis % 1_000 == 0 {
        format!("{}s", millis / 1_000)
    } else {
        format!("{:.1}s", millis as f64 / 1_000.0)
    }
}

fn scroll_code(ui: &mut Ui, id_salt: impl egui::AsIdSalt, text: &str, max_height: f32) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    egui::Frame::new()
        .fill(theme.code_bg)
        .stroke(Stroke::new(1.0, theme.hairline))
        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ScrollArea::both()
                .id_salt(id_salt)
                .max_height(max_height)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(RichText::new(text).monospace().small().color(theme.fg))
                            .selectable(true)
                            .extend(),
                    );
                });
        });
}

fn scroll_code_lang(
    ui: &mut Ui,
    id_salt: impl egui::AsIdSalt,
    text: &str,
    language: &str,
    max_height: f32,
) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    egui::Frame::new()
        .fill(theme.code_bg)
        .stroke(Stroke::new(1.0, theme.hairline))
        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ScrollArea::both()
                .id_salt(id_salt)
                .max_height(max_height)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    let job = highlight_code_job(ui, &theme, text, language);
                    ui.add(egui::Label::new(job).selectable(true).extend());
                });
        });
}

fn copy_button(ui: &mut Ui, text: &str) {
    if ui
        .small_button("Copy")
        .on_hover_text("Copy to clipboard")
        .clicked()
    {
        ui.ctx().copy_text(text.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::num::NonZeroU32;
    use std::path::PathBuf;

    use egui::{Rect, pos2, vec2};
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
    use harutal_core::compaction::{CompactableAggregate, ImageAggregate, SummaryAggregate};
    use harutal_core::content::{
        AssistantPart, ImageMediaType, ImageRef, ProgramValue, UserContentPart,
    };
    use harutal_core::error::{DiagnosticError, DiagnosticWarning, ImageError, ToolError};
    use harutal_core::events::{
        ApprovalActor, CompactionStatus, EventEnvelope, OutputStream, ProgramOutcome, PruneAction,
        ReminderTier, ResetReason, SessionEvent, ToolCallPayload, ToolOutcome, ToolResultPayload,
        TurnEndReason,
    };
    use harutal_core::ids::{
        BlockId, BlockRange, CallId, CompactionId, ModelId, RequestId, Seq, SessionId,
        Sha256Digest, StepId, ToolName, TurnId,
    };
    use harutal_core::llm::{ProviderErrorKind, ProviderErrorSummary};
    use harutal_core::policy::{ApprovalDecision, PermissionMode};
    use harutal_core::tools::{
        FsEditArgs, FsEditOutput, HostToolCall, HostToolOutput, RunCodeArgs, ShellExecArgs,
        ShellExecOutput,
    };
    use harutal_store::blobs::BlobStore;
    use harutal_store::fs::SessionDir;
    use harutal_store::projection::UiCompactionCard;

    use super::*;
    use crate::view_model::{AppViewModel, SessionLoadError, SessionUiStatus, TopBarView};

    fn session_id() -> SessionId {
        SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1, 0))
    }

    fn turn_id() -> TurnId {
        TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 2, 0))
    }

    fn step_id() -> StepId {
        StepId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 3, 0))
    }

    fn request_id() -> RequestId {
        RequestId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 4, 0))
    }

    fn compaction_id(seconds: u64) -> CompactionId {
        CompactionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, seconds, 0))
    }

    fn workspace() -> PathBuf {
        PathBuf::from("/workspace/demo")
    }

    fn ts() -> jiff::Timestamp {
        jiff::Timestamp::from_second(1_800_000_000).unwrap()
    }

    fn env(seq: u64, event: SessionEvent) -> EventEnvelope {
        EventEnvelope::new(Seq(seq), ts(), event)
    }

    fn call_id(value: &str) -> CallId {
        CallId::try_new(value.to_owned()).unwrap()
    }

    fn tool_name(value: &str) -> ToolName {
        ToolName::try_new(value.to_owned()).unwrap()
    }

    fn app_with(session: SessionViewModel) -> AppViewModel {
        let mut app = AppViewModel::new();
        app.workspace = Some(workspace());
        app.top_bar = TopBarView {
            workspace: Some(workspace()),
            provider: Some("openai".to_owned()),
            model: Some("gpt-5.2".to_owned()),
            reasoning: Some("high".to_owned()),
            permission_mode: PermissionMode::WorkspaceWrite,
            stateful_responses: false,
            provider_model_configured: true,
            last_input_tokens: Some(400_000),
            last_cached_input_tokens: None,
            effective_input_tokens: 869_952,
            context_window: 1_000_000,
            output_limit_tokens: 128_000,
            context_percent: Some(45.98),
            status: SessionUiStatus::Idle,
            active_reminder_tier: None,
        };
        app.upsert_session(session);
        app
    }

    fn collect_shape_text(shapes: &[egui::epaint::ClippedShape]) -> String {
        let mut out = String::new();
        for clipped in shapes {
            collect_one_shape(&clipped.shape, &mut out);
        }
        out
    }

    fn collect_one_shape(shape: &egui::epaint::Shape, out: &mut String) {
        match shape {
            egui::epaint::Shape::Text(text) => {
                out.push_str(text.galley.text());
                out.push('\n');
            }
            egui::epaint::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect_one_shape(shape, out);
                }
            }
            _ => {}
        }
    }

    fn render_text_with_size(
        app: &AppViewModel,
        session_dir: Option<&Path>,
        raw: &[EventEnvelope],
        size: egui::Vec2,
    ) -> String {
        let ctx = egui::Context::default();
        crate::app::install_system_fonts(&ctx);
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), size)),
            ..Default::default()
        };
        let output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_timeline(ui, app, session_dir, raw);
            });
        });
        let text = collect_shape_text(&output.shapes);
        output.drop_without_applying_deltas();
        text
    }

    fn render_text(
        app: &AppViewModel,
        session_dir: Option<&Path>,
        raw: &[EventEnvelope],
    ) -> String {
        render_text_with_size(app, session_dir, raw, vec2(1100.0, 2400.0))
    }

    fn render_scrolled_text_with_size(
        app: &AppViewModel,
        session_dir: Option<&Path>,
        raw: &[EventEnvelope],
        size: egui::Vec2,
        wheel_frames: usize,
    ) -> String {
        let ctx = egui::Context::default();
        crate::app::install_system_fonts(&ctx);
        let mut input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), size)),
            ..Default::default()
        };
        let mut text = String::new();
        for frame in 0..=wheel_frames {
            if frame > 0 {
                input.events = vec![
                    egui::Event::PointerMoved(pos2(size.x * 0.5, size.y * 0.5)),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: vec2(0.0, -400.0),
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Unknown,
                        modifiers: egui::Modifiers::NONE,
                    },
                ];
            }
            let output = ctx.run_ui(input.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = show_timeline(ui, app, session_dir, raw);
                });
            });
            text = collect_shape_text(&output.shapes);
            output.drop_without_applying_deltas();
        }
        text
    }

    fn user_message(seq: u64, content: Vec<UserContentPart>) -> EventEnvelope {
        env(
            seq,
            SessionEvent::UserMessage {
                turn_id: turn_id(),
                content,
            },
        )
    }

    fn sample_png() -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]));
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgba8(image)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .unwrap();
        bytes
    }

    #[test]
    fn empty_session_shows_hint_without_placeholder_assistant() {
        let session = SessionViewModel::from_events(session_id(), workspace(), &[]);
        assert!(session.is_empty());
        let app = app_with(session);
        let text = render_text(&app, None, &[]);
        assert!(text.contains("No messages yet"), "{text}");
        assert!(!text.contains("Assistant"), "{text}");
    }

    #[test]
    fn damaged_session_shows_filename_diagnostic_and_open_logs_action() {
        let session = SessionViewModel::from_events(session_id(), workspace(), &[]);
        let mut app = app_with(session);
        app.session_load_error = Some(SessionLoadError {
            session_id: Some(session_id()),
            filename: "events.jsonl".to_owned(),
            diagnostic: "line 3: malformed event envelope".to_owned(),
            repairable: false,
        });
        let text = render_text(&app, None, &[]);
        assert!(text.contains("Session could not be loaded"), "{text}");
        assert!(text.contains("events.jsonl"), "{text}");
        assert!(text.contains("malformed event envelope"), "{text}");
        assert!(text.contains("The log was not modified"), "{text}");

        let mut harness = Harness::builder()
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, actions: &mut Vec<TimelineAction>| {
                    actions.extend(show_timeline(ui, &app, None, &[]));
                },
                Vec::new(),
            );
        harness.run();
        harness.get_by_label("Open logs").click();
        harness.run();
        assert_eq!(harness.state(), &vec![TimelineAction::OpenLogs]);
    }

    #[test]
    fn repairable_load_error_shows_repair_action_and_tail_explanation() {
        let session = SessionViewModel::from_events(session_id(), workspace(), &[]);
        let mut app = app_with(session);
        app.session_load_error = Some(SessionLoadError {
            session_id: Some(session_id()),
            filename: "events.jsonl".to_owned(),
            diagnostic: "malformed trailing line 3".to_owned(),
            repairable: true,
        });
        let text = render_text(&app, None, &[]);
        assert!(text.contains("events.jsonl.truncated"), "{text}");
        assert!(text.contains("only those trailing bytes"), "{text}");

        let mut harness = Harness::builder()
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, actions: &mut Vec<TimelineAction>| {
                    actions.extend(show_timeline(ui, &app, None, &[]));
                },
                Vec::new(),
            );
        harness.run();
        assert!(harness.query_by_label("Open logs").is_some());
        harness.get_by_label("Repair truncated log").click();
        harness.run();
        assert_eq!(harness.state(), &vec![TimelineAction::RepairTruncatedLog]);
    }

    #[test]
    fn user_message_renders_markdown_and_bounded_thumbnail_with_safe_caption() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = BlobStore::new(SessionDir::new(dir.path()));
        let stored = blobs.put_atomic(&sample_png()).unwrap();
        let present = stored.image_ref(Some("evil\u{202E}shot.png".to_owned()));
        let missing = ImageRef {
            sha256: Sha256Digest::from_bytes(b"missing-image"),
            media_type: ImageMediaType::Png,
            bytes: std::num::NonZeroU64::new(10).unwrap(),
            width: std::num::NonZeroU32::new(4).unwrap(),
            height: std::num::NonZeroU32::new(3).unwrap(),
            name: Some("gone.png".to_owned()),
        };
        let events = [user_message(
            0,
            vec![
                UserContentPart::Text {
                    text: "# Hello **world**".to_owned(),
                },
                UserContentPart::Image(present),
                UserContentPart::Image(missing),
            ],
        )];
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let text = render_text(&app, Some(dir.path()), &events);
        assert!(text.contains("Hello"), "{text}");
        assert!(text.contains("world"), "{text}");
        assert!(text.contains("evil shot.png"), "{text}");
        assert!(!text.contains('\u{202E}'), "{text}");
        assert!(text.contains("2×2"), "{text}");
        assert!(text.contains("png"), "{text}");
        assert!(!text.contains('·'), "no middle dots in image meta: {text}");
        assert!(text.contains("Image unavailable"), "{text}");
        assert!(
            text.contains("image blob is missing from this session"),
            "{text}"
        );
        assert!(text.contains("gone.png"), "{text}");
    }

    #[test]
    fn corrupt_and_symlink_blobs_show_placeholders() {
        let dir = tempfile::tempdir().unwrap();
        let blobs_dir = SessionDir::new(dir.path()).blobs_dir();
        std::fs::create_dir_all(&blobs_dir).unwrap();
        let corrupt_bytes = b"not an image";
        let corrupt_digest = Sha256Digest::from_bytes(corrupt_bytes);
        std::fs::write(
            SessionDir::new(dir.path()).blob_path(&corrupt_digest),
            corrupt_bytes,
        )
        .unwrap();
        let corrupt = ImageRef {
            sha256: corrupt_digest,
            media_type: ImageMediaType::Png,
            bytes: std::num::NonZeroU64::new(12).unwrap(),
            width: std::num::NonZeroU32::new(1).unwrap(),
            height: std::num::NonZeroU32::new(1).unwrap(),
            name: None,
        };
        let symlink_digest = Sha256Digest::from_bytes(b"symlink-target");
        let target = dir.path().join("outside.png");
        std::fs::write(&target, sample_png()).unwrap();
        std::os::unix::fs::symlink(
            &target,
            SessionDir::new(dir.path()).blob_path(&symlink_digest),
        )
        .unwrap();
        let symlink = ImageRef {
            sha256: symlink_digest,
            media_type: ImageMediaType::Png,
            bytes: std::num::NonZeroU64::new(70).unwrap(),
            width: std::num::NonZeroU32::new(2).unwrap(),
            height: std::num::NonZeroU32::new(2).unwrap(),
            name: Some("link.png".to_owned()),
        };
        let events = [user_message(
            0,
            vec![
                UserContentPart::Image(corrupt),
                UserContentPart::Image(symlink),
            ],
        )];
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let text = render_text(&app, Some(dir.path()), &events);
        assert!(text.contains("not a valid PNG/JPEG/WebP image"), "{text}");
        assert!(text.contains("image blob is not a regular file"), "{text}");
        assert!(text.contains("untitled image"), "{text}");
    }

    #[test]
    fn assistant_message_renders_markdown_code_and_collapsed_reasoning() {
        let events = [env(
            0,
            SessionEvent::AssistantMessage {
                turn_id: turn_id(),
                step_id: step_id(),
                content: vec![
                    AssistantPart::Reasoning {
                        text: "private chain of thought".to_owned(),
                    },
                    AssistantPart::Text {
                        text: "Final **answer**\n\n```rust\nfn main() {}\n```".to_owned(),
                    },
                ],
                provider_items: Vec::new(),
                finish_reason: None,
            },
        )];
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let text = render_text(&app, None, &events);
        assert!(text.contains("Final"), "{text}");
        assert!(text.contains("answer"), "{text}");
        assert!(text.contains("fn main()"), "{text}");
        assert!(text.contains("Think"), "{text}");
        assert_eq!(
            text.matches("private chain of thought").count(),
            1,
            "the reasoning body stays collapsed; only the one-line preview shows: {text}"
        );
    }

    #[test]
    fn streaming_assistant_mutates_only_the_active_row() {
        let events = [user_message(
            0,
            vec![UserContentPart::Text {
                text: "committed message".to_owned(),
            }],
        )];
        let mut session = SessionViewModel::from_events(session_id(), workspace(), &events);
        session.streaming_text = "partial one".to_owned();
        session.streaming_reasoning = "live thought".to_owned();
        let mut app = app_with(session);
        let first = render_text(&app, None, &events);
        assert!(first.contains("committed message"), "{first}");
        assert!(first.contains("partial one"), "{first}");
        assert!(first.contains("streaming…"), "{first}");
        assert!(first.contains("Think"), "{first}");
        assert!(
            first.matches("live thought").count() >= 2,
            "the active streaming reasoning auto-opens while following: {first}"
        );
        app.active_session_mut().unwrap().streaming_text = "partial two".to_owned();
        let second = render_text(&app, None, &events);
        assert!(second.contains("committed message"), "{second}");
        assert!(second.contains("partial two"), "{second}");
        assert!(!second.contains("partial one"), "{second}");
    }

    #[test]
    fn program_card_renders_source_outputs_duration_result_footer_and_nested_tools() {
        let outer = call_id("outer-1");
        let edit_call = HostToolCall::FsEdit(FsEditArgs {
            path: "src/lib.rs".to_owned(),
            old_string: Some("old".to_owned()),
            new_string: Some("new".to_owned()),
            replace_all: None,
            edits: None,
            expected_sha256: None,
        });
        let shell_call = HostToolCall::ShellExec(ShellExecArgs {
            command: "echo hi".to_owned(),
            cwd: None,
            timeout_ms: Some(5_000),
        });
        let mut tools = BTreeMap::new();
        tools.insert(tool_name("fs.edit"), 1);
        tools.insert(tool_name("shell.exec"), 1);
        let events = [
            env(
                0,
                SessionEvent::ToolCall {
                    call_id: outer.clone(),
                    turn_id: turn_id(),
                    step_id: step_id(),
                    payload: ToolCallPayload::RunCode(RunCodeArgs {
                        code: "print('hi')".to_owned(),
                        timeout: Some(Duration::from_secs(30)),
                    }),
                },
            ),
            env(
                1,
                SessionEvent::ProgramStart {
                    call_id: outer.clone(),
                    code: "print('hi')".to_owned(),
                    timeout: Duration::from_secs(30),
                },
            ),
            env(
                2,
                SessionEvent::ProgramOutput {
                    call_id: outer.clone(),
                    stream: OutputStream::Stdout,
                    text: "hi\n".to_owned(),
                },
            ),
            env(
                3,
                SessionEvent::ProgramEnd {
                    call_id: outer.clone(),
                    outcome: ProgramOutcome::Ok {
                        value: Some(ProgramValue::Int(7)),
                    },
                    duration: Duration::from_millis(1_500),
                },
            ),
            env(
                4,
                SessionEvent::ToolCall {
                    call_id: call_id("nested-1"),
                    turn_id: turn_id(),
                    step_id: step_id(),
                    payload: ToolCallPayload::HostTool {
                        parent_call_id: outer.clone(),
                        call: edit_call,
                    },
                },
            ),
            env(
                5,
                SessionEvent::ToolResult {
                    call_id: call_id("nested-1"),
                    outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsEdit(
                        FsEditOutput {
                            replacements: 1,
                            diff: "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n"
                                .to_owned(),
                            first_changed_line: Some(1),
                            sha256: Sha256Digest::from_bytes(b"edited"),
                        },
                    ))),
                    duration: Duration::from_millis(20),
                },
            ),
            env(
                6,
                SessionEvent::ToolCall {
                    call_id: call_id("nested-2"),
                    turn_id: turn_id(),
                    step_id: step_id(),
                    payload: ToolCallPayload::HostTool {
                        parent_call_id: outer.clone(),
                        call: shell_call,
                    },
                },
            ),
            env(
                7,
                SessionEvent::ToolResult {
                    call_id: call_id("nested-2"),
                    outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(
                        HostToolOutput::ShellExec(ShellExecOutput {
                            exit_code: Some(0),
                            stdout: "hi\n".to_owned(),
                            stderr: String::new(),
                            timed_out: false,
                        }),
                    )),
                    duration: Duration::from_millis(30),
                },
            ),
            env(
                8,
                SessionEvent::ToolResult {
                    call_id: outer,
                    outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                        text: "[truncated: 4 lines / 400 bytes omitted]\n[block 0]".to_owned(),
                    }),
                    duration: Duration::from_millis(2_000),
                },
            ),
            env(
                9,
                SessionEvent::BlockCompleted {
                    block_id: BlockId::new(0),
                    first_seq: Seq(0),
                    last_seq: Seq(9),
                    chars: 1_000,
                    tool_results: 1,
                    tools,
                    preview: "run_code".to_owned(),
                },
            ),
        ];
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let text = render_text(&app, None, &events);
        assert!(text.contains("run_code"), "{text}");
        assert!(text.contains("ok"), "{text}");
        assert!(text.contains("1.5 s"), "{text}");
        assert!(text.contains("block 0"), "{text}");
        assert!(
            text.contains("2 tool calls (fs.edit ×1, shell.exec ×1)"),
            "{text}"
        );
        assert!(text.contains("[block 0]"), "{text}");
        assert!(
            !text.contains("print('hi')"),
            "program details start collapsed: {text}"
        );
        assert!(
            !text.contains("Arguments"),
            "nested tool details start collapsed: {text}"
        );
        assert!(text.contains("Edited"), "{text}");
        assert!(text.contains("1 file"), "{text}");
        assert!(text.contains("+1 -1"), "{text}");

        let mut harness = Harness::builder()
            .with_context_setup(crate::app::install_system_fonts)
            .with_size(vec2(1100.0, 2400.0))
            .allow_missing_glyphs()
            .build_ui(|ui| {
                let _ = show_timeline(ui, &app, None, &events);
            });
        harness.run();
        harness.get_by_label_contains("run_code").click();
        harness.run();
        let expanded = collect_shape_text(&harness.output().shapes);
        assert!(expanded.contains("print('hi')"), "{expanded}");
        assert!(expanded.contains("[stdout]"), "{expanded}");
        assert!(expanded.contains("Result"), "{expanded}");
        assert!(expanded.contains('7'), "{expanded}");
        assert!(expanded.contains("Edit file"), "{expanded}");
        assert!(expanded.contains("Run command"), "{expanded}");
        assert!(
            !expanded.contains("Arguments"),
            "nested tool details stay collapsed until opened: {expanded}"
        );
        harness.get_by_label_contains("Edit file").click();
        harness.run();
        let nested = collect_shape_text(&harness.output().shapes);
        assert!(nested.contains("Arguments"), "{nested}");
        assert!(nested.contains("-old"), "{nested}");
        assert!(nested.contains("+new"), "{nested}");
        harness.get_by_label_contains("Run command").click();
        harness.run();
        let shell = collect_shape_text(&harness.output().shapes);
        assert!(shell.contains("Command: echo hi"), "{shell}");
        assert!(shell.contains("Cwd: (workspace default)"), "{shell}");
        assert!(shell.contains("exit code 0"), "{shell}");
        assert!(shell.contains("timeout: no"), "{shell}");
    }

    #[test]
    fn compaction_markers_and_raw_event_view_show_ranges_summaries_and_failures() {
        let committed = compaction_id(10);
        let failed = compaction_id(11);
        let unclosed = compaction_id(12);
        let events = [
            env(
                0,
                SessionEvent::CompactionStart {
                    compaction_id: committed,
                    trigger: CompactionTrigger::ManualComplete,
                },
            ),
            env(
                1,
                SessionEvent::CompactionPrune {
                    compaction_id: committed,
                    target_seq: Seq(0),
                    action: PruneAction::ToolResultsDropped {
                        block_id: BlockId::new(0),
                        replacement_text: "[tool results dropped for b0]".to_owned(),
                    },
                },
            ),
            env(
                2,
                SessionEvent::CompactionSummary {
                    compaction_id: committed,
                    block_range: BlockRange::new(BlockId::new(0), BlockId::new(1)).unwrap(),
                    anchor_seq: Seq(2),
                    shadowed_seqs: vec![Seq(0), Seq(1)],
                    text: "summary text body".to_owned(),
                    chars: 17,
                    chars_freed: Some(420),
                    model: Some(ModelId::try_new("gpt-5.2".to_owned()).unwrap()),
                },
            ),
            env(
                3,
                SessionEvent::CompactionEnd {
                    compaction_id: committed,
                    status: CompactionStatus::Ok,
                },
            ),
            env(
                4,
                SessionEvent::CompactionStart {
                    compaction_id: failed,
                    trigger: CompactionTrigger::Threshold,
                },
            ),
            env(
                5,
                SessionEvent::CompactionEnd {
                    compaction_id: failed,
                    status: CompactionStatus::Failed {
                        error: "summary too large".to_owned(),
                    },
                },
            ),
            env(
                6,
                SessionEvent::CompactionStart {
                    compaction_id: unclosed,
                    trigger: CompactionTrigger::Overflow,
                },
            ),
        ];
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let collapsed = render_text(&app, None, &events);
        assert!(
            collapsed.contains("Compactionmanual completecommittedseq 0–3")
                || (collapsed.contains("Compaction")
                    && collapsed.contains("manual complete")
                    && collapsed.contains("committed")
                    && collapsed.contains("seq 0–3")),
            "{collapsed}"
        );
        assert!(
            collapsed.contains("threshold")
                && collapsed.contains("failed")
                && collapsed.contains("seq 4–5"),
            "{collapsed}"
        );
        assert!(
            collapsed.contains("overflow")
                && collapsed.contains("unclosed (interrupted)")
                && collapsed.contains("seq 6–?"),
            "{collapsed}"
        );

        let mut harness = Harness::builder()
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui(|ui| {
                let _ = show_timeline(ui, &app, None, &events);
            });
        harness.run();
        harness.get_by_label_contains("manual complete").click();
        harness.run();
        let expanded = collect_shape_text(&harness.output().shapes);
        assert!(expanded.contains("[summary block 0–1]"), "{expanded}");
        assert!(expanded.contains("blocks 0–1"), "{expanded}");
        assert!(expanded.contains("17 chars"), "{expanded}");
        assert!(expanded.contains("freed 420 chars"), "{expanded}");
        assert!(expanded.contains("model: gpt-5.2"), "{expanded}");
        assert!(expanded.contains("summary text body"), "{expanded}");
        assert!(
            expanded.contains("[tool results dropped for b0]"),
            "{expanded}"
        );
        harness.get_by_label_contains("threshold").click();
        harness.run();
        let expanded_failed = collect_shape_text(&harness.output().shapes);
        assert!(
            expanded_failed.contains("Failure: summary too large"),
            "{expanded_failed}"
        );

        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let raw = session.raw_events();
        let ctx = egui::Context::default();
        crate::app::install_system_fonts(&ctx);
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1100.0, 900.0))),
            ..Default::default()
        };
        let output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                show_raw_events(ui, raw, &session.projection);
            });
        });
        let raw_text = collect_shape_text(&output.shapes);
        output.drop_without_applying_deltas();
        assert!(raw_text.contains("Raw events (read-only)"), "{raw_text}");
        assert!(raw_text.contains("7 events"), "{raw_text}");
        assert!(raw_text.contains("shadowed"), "{raw_text}");
        assert!(raw_text.contains("failed compaction"), "{raw_text}");
        assert!(raw_text.contains("unclosed compaction"), "{raw_text}");
    }

    #[test]
    fn retry_failure_diagnostics_reminder_and_interrupted_render_sanitized_entries() {
        let summary = ProviderErrorSummary {
            kind: ProviderErrorKind::RateLimit { retry_after: None },
            message: "slow down".to_owned(),
            status_code: Some(429),
            provider_request_id: Some("req-1".to_owned()),
        };
        let approval_id = harutal_core::ids::ApprovalId::new_v7(uuid::Timestamp::from_unix(
            uuid::NoContext,
            5,
            0,
        ));
        let events = [
            env(
                0,
                SessionEvent::RequestRetry {
                    request_id: request_id(),
                    attempt: NonZeroU32::new(2).unwrap(),
                    max_attempts: NonZeroU32::new(3).unwrap(),
                    delay: Duration::from_secs(4),
                    error: summary.clone(),
                },
            ),
            env(
                1,
                SessionEvent::RequestFailed {
                    request_id: request_id(),
                    turn_id: turn_id(),
                    step_id: step_id(),
                    attempts: NonZeroU32::new(3).unwrap(),
                    error: summary,
                },
            ),
            env(
                2,
                SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                    DiagnosticWarning::ContextWindowBelowBaseline {
                        context_window: 500_000,
                        baseline: 1_000_000,
                    },
                )),
            ),
            env(
                3,
                SessionEvent::Diagnostic(SessionDiagnostic::Error(DiagnosticError::Runtime {
                    message: "worker crashed".to_owned(),
                })),
            ),
            env(
                4,
                SessionEvent::CompactionReminder {
                    tier: ReminderTier::Soft,
                    message: "reminder".to_owned(),
                    input_tokens: 400_000,
                    effective_input_tokens: 869_952,
                    images: ImageAggregate::default(),
                    compactable: CompactableAggregate::default(),
                    summaries: SummaryAggregate::default(),
                },
            ),
            env(
                5,
                SessionEvent::RuntimeReset {
                    reason: ResetReason::AppRestart,
                },
            ),
            env(
                6,
                SessionEvent::ApprovalRequested {
                    approval_id,
                    call_id: call_id("nested-approval"),
                    call: HostToolCall::ShellExec(ShellExecArgs {
                        command: "rm -rf build".to_owned(),
                        cwd: None,
                        timeout_ms: None,
                    }),
                    grant_key: harutal_core::policy::SessionGrantKey::shell_exec(
                        "rm -rf build",
                        "/workspace/demo",
                    ),
                    reason: Some("deletes build output".to_owned()),
                },
            ),
            env(
                7,
                SessionEvent::ApprovalDecided {
                    approval_id,
                    decision: ApprovalDecision::Once,
                    decided_by: ApprovalActor::User,
                },
            ),
            env(
                8,
                SessionEvent::TurnEnd {
                    turn_id: turn_id(),
                    reason: TurnEndReason::Interrupted,
                },
            ),
        ];
        let mut session = SessionViewModel::from_events(session_id(), workspace(), &events);
        session.interrupted = true;
        let app = app_with(session);
        let text = render_text(&app, None, &events);
        assert!(text.contains("Retrying request (2/3) in 4s"), "{text}");
        assert!(text.contains("rate_limit: slow down"), "{text}");
        assert!(text.contains("Request failed after 3 attempt(s)"), "{text}");
        assert!(text.contains("Send your message again to retry"), "{text}");
        assert!(text.contains("There is no Resume button in v1"), "{text}");
        assert!(
            text.contains("Context window 500000 is below the 1000000-token baseline"),
            "{text}"
        );
        assert!(text.contains("Runtime: worker crashed"), "{text}");
        assert!(text.contains("Context reminder"), "{text}");
        assert!(text.contains("soft"), "{text}");
        assert!(text.contains("Runtime reset"), "{text}");
        assert!(text.contains("Approval"), "{text}");
        assert!(text.contains("shell.exec"), "{text}");
        assert!(text.contains("allowed once (user)"), "{text}");
        assert!(text.contains("Stream interrupted"), "{text}");
    }

    #[test]
    fn instructions_notice_names_loaded_files() {
        let events = [env(
            0,
            SessionEvent::InstructionsSnapshot {
                sha256: Sha256Digest::from_bytes(b"instructions"),
                files: vec![
                    PathBuf::from("/workspace/demo/AGENTS.md"),
                    PathBuf::from("/workspace/demo/AGENTS.local.md"),
                ],
                text: "# Rules".to_owned(),
            },
        )];
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let text = render_text(&app, None, &events);
        assert!(text.contains("Project instructions"), "{text}");
        assert!(
            text.contains("Loaded: /workspace/demo/AGENTS.md, /workspace/demo/AGENTS.local.md"),
            "{text}"
        );
        assert!(text.contains("Show instructions"), "{text}");
    }

    fn render_frames_with(
        app: &AppViewModel,
        session_dir: Option<&Path>,
        raw: &[EventEnvelope],
        size: egui::Vec2,
        frames: usize,
        events: impl Fn(usize) -> Vec<egui::Event>,
    ) -> String {
        let ctx = egui::Context::default();
        crate::app::install_system_fonts(&ctx);
        let mut text = String::new();
        for frame in 0..frames {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), size)),
                events: events(frame),
                ..Default::default()
            };
            let output = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = show_timeline(ui, app, session_dir, raw);
                });
            });
            text = collect_shape_text(&output.shapes);
            output.drop_without_applying_deltas();
        }
        text
    }

    fn wheel_up() -> egui::Event {
        egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: vec2(0.0, 400.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn many_messages(count: u64) -> (Vec<EventEnvelope>, AppViewModel) {
        let events: Vec<EventEnvelope> = (0..count)
            .map(|index| {
                user_message(
                    index,
                    vec![UserContentPart::Text {
                        text: format!("message {index}"),
                    }],
                )
            })
            .collect();
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        (events, app)
    }

    #[test]
    fn timeline_window_chunk_grows_with_the_loaded_window() {
        assert_eq!(
            timeline_window_chunk(TIMELINE_WINDOW_INITIAL),
            TIMELINE_WINDOW_CHUNK
        );
        assert_eq!(timeline_window_chunk(80), 40);
        assert_eq!(timeline_window_chunk(400), 200);
        assert_eq!(timeline_window_chunk(100_000), TIMELINE_WINDOW_CHUNK_MAX);
        let mut loaded = TIMELINE_WINDOW_INITIAL;
        let mut steps = 0;
        while loaded < 1_500 {
            loaded += timeline_window_chunk(loaded);
            steps += 1;
        }
        assert!(
            steps <= 12,
            "a 1,500-row session reaches its first row in a few loads: {steps}"
        );
    }

    #[test]
    fn timeline_loads_progressively_from_the_newest_rows() {
        let (events, app) = many_messages(60);
        let text = render_text_with_size(&app, None, &events, vec2(900.0, 400.0));
        assert!(text.contains("message 59"), "{text}");
        assert!(
            !text.contains("message 0"),
            "older history starts unloaded: {text}"
        );
    }

    #[test]
    fn scrolling_up_loads_earlier_rows() {
        let (events, app) = many_messages(60);
        let text = render_frames_with(&app, None, &events, vec2(900.0, 400.0), 40, |_| {
            vec![egui::Event::PointerMoved(pos2(450.0, 200.0)), wheel_up()]
        });
        let rendered: Vec<usize> = text
            .lines()
            .filter_map(|line| line.strip_prefix("message "))
            .filter_map(|index| index.parse::<usize>().ok())
            .collect();
        assert!(
            rendered.contains(&0),
            "scrolling up loads and reaches the first message: {rendered:?}"
        );
    }

    #[test]
    fn scrolling_up_through_unmeasured_variable_height_rows_does_not_jitter() {
        // Alternate short 1-line rows and tall 14-line Markdown rows so unmeasured rows above
        // the viewport have large height deltas (`> 180 px`) when first measured.
        let mut events = Vec::new();
        for index in 0..60_u64 {
            let text = if index.is_multiple_of(3) {
                let mut body = format!("anchor-row-{index:02}\n\n");
                for line in 0..14 {
                    body.push_str(&format!(
                        "- Detailed verification bullet {line} for turn {index} ensuring large row height.\n"
                    ));
                }
                body
            } else {
                format!("anchor-row-{index:02}")
            };
            events.push(user_message(index, vec![UserContentPart::Text { text }]));
        }
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);

        let ctx = egui::Context::default();
        crate::app::install_system_fonts(&ctx);
        let size = vec2(900.0, 500.0);

        let anchor_positions = |shapes: &[egui::epaint::ClippedShape]| -> BTreeMap<usize, f32> {
            let mut map = BTreeMap::new();
            for clipped in shapes {
                if let egui::Shape::Text(text_shape) = &clipped.shape {
                    let s = text_shape.galley.text();
                    if let Some(rest) = s.strip_prefix("anchor-row-")
                        && let Some(num) = rest.get(..2).and_then(|d| d.parse::<usize>().ok())
                    {
                        map.entry(num).or_insert(text_shape.pos.y);
                    }
                }
            }
            map
        };

        // Settle at bottom first.
        let mut prev_pos = BTreeMap::new();
        for _ in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), size)),
                ..Default::default()
            };
            let out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = show_timeline(ui, &app, None, &events);
                });
            });
            prev_pos = anchor_positions(&out.shapes);
            out.drop_without_applying_deltas();
        }

        // Scroll up 35 times with 120 px ticks; every shared visible anchor must move smoothly
        // downward on screen (never jumping upward/backward or teleporting by uncompensated deltas).
        let wheel_tick = 120.0_f32;
        for step in 0..35 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), size)),
                events: vec![
                    egui::Event::PointerMoved(pos2(450.0, 250.0)),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: vec2(0.0, wheel_tick),
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Unknown,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            };
            let out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = show_timeline(ui, &app, None, &events);
                });
            });
            let curr_pos = anchor_positions(&out.shapes);
            for (row_idx, &prev_y) in &prev_pos {
                if let Some(&curr_y) = curr_pos.get(row_idx)
                    && prev_y >= 20.0
                    && prev_y <= size.y - 20.0
                {
                    let dy = curr_y - prev_y;
                    assert!(
                        dy >= -2.0 && dy <= wheel_tick + 8.0,
                        "step {step} row {row_idx} jittered on upward scroll: prev_y={prev_y:.1}, curr_y={curr_y:.1}, dy={dy:.1}"
                    );
                }
            }
            prev_pos = curr_pos;
            out.drop_without_applying_deltas();
        }
    }

    #[test]
    fn turn_minimap_markers_cover_every_user_message() {
        let (events, app) = many_messages(12);
        let session = app.active_session().expect("session");
        let rows = build_rows(&app, session);
        let row_tops: Vec<f32> = (0..rows.len()).map(|index| index as f32 * 100.0).collect();
        let total = rows.len() as f32 * 100.0;
        let markers = turn_markers(session, &rows, &row_tops, total);
        assert_eq!(markers.len(), 12, "one marker per user message");
        assert_eq!(markers[0].2, "message 0");
        assert_eq!(markers[11].2, "message 11");
        for pair in markers.windows(2) {
            assert!(pair[0].1 < pair[1].1, "markers are ordered top to bottom");
        }
        assert!(markers.iter().all(|(_, y, _)| (0.0..=1.0).contains(y)));
        let _ = (events, &app);
    }

    #[test]
    fn turn_minimap_click_jumps_to_an_earlier_turn() {
        let (events, app) = many_messages(60);
        let mut harness = Harness::builder()
            .with_context_setup(crate::app::install_system_fonts)
            .with_size(vec2(900.0, 400.0))
            .allow_missing_glyphs()
            .build_ui(|ui| {
                let _ = show_timeline(ui, &app, None, &events);
            });
        harness.run();
        let at_bottom = collect_shape_text(&harness.output().shapes);
        assert!(at_bottom.contains("message 59"), "{at_bottom}");
        let point = pos2(8.0, 45.0);
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(point));
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: point,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        harness.step();
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: point,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        for _ in 0..20 {
            harness.step();
        }
        let jumped = collect_shape_text(&harness.output().shapes);
        let rendered: Vec<usize> = jumped
            .lines()
            .filter_map(|line| line.strip_prefix("message "))
            .filter_map(|index| index.parse::<usize>().ok())
            .collect();
        assert!(
            rendered.iter().any(|index| *index <= 5),
            "clicking the top minimap marker jumps to an early turn: {rendered:?}"
        );
    }

    #[test]
    fn turn_minimap_bottom_bar_jumps_to_the_latest_message() {
        let (events, app) = many_messages(60);
        let mut harness = Harness::builder()
            .with_context_setup(crate::app::install_system_fonts)
            .with_size(vec2(900.0, 400.0))
            .allow_missing_glyphs()
            .build_ui(|ui| {
                let _ = show_timeline(ui, &app, None, &events);
            });
        harness.run();
        let click = |harness: &mut Harness<'_, ()>, point: egui::Pos2| {
            harness
                .input_mut()
                .events
                .push(egui::Event::PointerMoved(point));
            harness.input_mut().events.push(egui::Event::PointerButton {
                pos: point,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            });
            harness.step();
            harness.input_mut().events.push(egui::Event::PointerButton {
                pos: point,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            });
            // The jump settles the scroll area over several frames.
            for _ in 0..20 {
                harness.step();
            }
        };
        click(&mut harness, pos2(8.0, 45.0));
        let early = collect_shape_text(&harness.output().shapes);
        assert!(
            !early.contains("message 59"),
            "the early jump leaves the newest rows: {early}"
        );
        click(&mut harness, pos2(8.0, 394.0));
        let latest = collect_shape_text(&harness.output().shapes);
        assert!(
            latest.contains("message 59"),
            "the bottom minimap bar jumps to the latest message: {latest}"
        );
    }

    #[test]
    fn expanding_a_row_while_following_keeps_the_view_stable() {
        let mut events: Vec<EventEnvelope> = (0..6)
            .map(|index| {
                user_message(
                    index,
                    vec![UserContentPart::Text {
                        text: format!("message {index}"),
                    }],
                )
            })
            .collect();
        let reasoning = (0..40)
            .map(|line| format!("reasoning line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        events.push(env(
            6,
            SessionEvent::AssistantMessage {
                turn_id: turn_id(),
                step_id: step_id(),
                content: vec![
                    AssistantPart::Reasoning { text: reasoning },
                    AssistantPart::Text {
                        text: "final answer".to_owned(),
                    },
                ],
                provider_items: Vec::new(),
                finish_reason: None,
            },
        ));
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let mut harness = Harness::builder()
            .with_context_setup(crate::app::install_system_fonts)
            .with_size(vec2(900.0, 300.0))
            .allow_missing_glyphs()
            .build_ui(|ui| {
                let _ = show_timeline(ui, &app, None, &events);
            });
        harness.run();
        let before = collect_shape_text(&harness.output().shapes);
        let first_before = before
            .lines()
            .find(|line| line.starts_with("message "))
            .map(str::to_owned);
        assert!(
            first_before.is_some(),
            "the timeline shows the newest rows at the bottom: {before}"
        );
        harness.get_by_label_contains("Think").click();
        for _ in 0..10 {
            harness.step();
        }
        let after = collect_shape_text(&harness.output().shapes);
        assert!(
            after.contains("Think"),
            "the clicked row stays visible: {after}"
        );
        let first_after = after
            .lines()
            .find(|line| line.starts_with("message "))
            .map(str::to_owned);
        assert_eq!(
            first_before, first_after,
            "expanding keeps the clicked row in place and pushes the rest down: {after}"
        );
        // The expanded body sits below the header, so scrolling down reveals it.
        for _ in 0..20 {
            harness
                .input_mut()
                .events
                .push(egui::Event::PointerMoved(pos2(450.0, 150.0)));
            harness.input_mut().events.push(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: vec2(0.0, -400.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: egui::Modifiers::NONE,
            });
            harness.step();
        }
        let scrolled = collect_shape_text(&harness.output().shapes);
        assert!(
            scrolled.contains("reasoning line 39"),
            "the expanded reasoning body is below the header: {scrolled}"
        );
    }

    #[test]
    fn following_auto_opens_the_streaming_reasoning_and_closes_it_on_the_next_one() {
        let events = [env(
            0,
            SessionEvent::AssistantMessage {
                turn_id: turn_id(),
                step_id: step_id(),
                content: vec![AssistantPart::Reasoning {
                    text: "first thought".to_owned(),
                }],
                provider_items: Vec::new(),
                finish_reason: None,
            },
        )];
        let mut session = SessionViewModel::from_events(session_id(), workspace(), &events);
        session.streaming_reasoning = "second thought".to_owned();
        let app = app_with(session);
        let text = render_frames_with(&app, None, &events, vec2(900.0, 800.0), 20, |_| Vec::new());
        assert!(
            text.matches("second thought").count() >= 2,
            "the streaming reasoning auto-opens while following: {text}"
        );
        assert_eq!(
            text.matches("first thought").count(),
            1,
            "the previous reasoning closes when the next one starts: {text}"
        );
    }

    #[test]
    fn details_start_collapsed_when_not_following_live_output() {
        let events = [env(
            0,
            SessionEvent::AssistantMessage {
                turn_id: turn_id(),
                step_id: step_id(),
                content: vec![AssistantPart::Reasoning {
                    text: "settled thought".to_owned(),
                }],
                provider_items: Vec::new(),
                finish_reason: None,
            },
        )];
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let text = render_text(&app, None, &events);
        assert!(text.contains("Think"), "{text}");
        assert_eq!(
            text.matches("settled thought").count(),
            1,
            "committed reasoning stays collapsed on the first frame: {text}"
        );
    }

    #[test]
    fn scrolled_timeline_renders_multiple_visible_rows() {
        let events: Vec<EventEnvelope> = (0..60)
            .map(|index| {
                user_message(
                    index,
                    vec![UserContentPart::Text {
                        text: format!("message {index}"),
                    }],
                )
            })
            .collect();
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let text = render_scrolled_text_with_size(&app, None, &events, vec2(900.0, 400.0), 8);
        let rendered: Vec<usize> = text
            .lines()
            .filter_map(|line| line.strip_prefix("message "))
            .filter_map(|index| index.parse::<usize>().ok())
            .collect();
        assert!(
            !rendered.contains(&0),
            "timeline should have scrolled away from the first message: {rendered:?}"
        );
        assert!(
            rendered.len() >= 2,
            "scrolled timeline should render multiple visible rows, not only the first: {rendered:?}"
        );
    }

    fn two_block_events() -> Vec<EventEnvelope> {
        let block = |seq: u64, block_id: u64, first: u64, last: u64, preview: &str| {
            env(
                seq,
                SessionEvent::BlockCompleted {
                    block_id: BlockId::new(block_id),
                    first_seq: Seq(first),
                    last_seq: Seq(last),
                    chars: 100,
                    tool_results: 0,
                    tools: BTreeMap::new(),
                    preview: preview.to_owned(),
                },
            )
        };
        vec![
            user_message(
                0,
                vec![UserContentPart::Text {
                    text: "first prompt".to_owned(),
                }],
            ),
            env(
                1,
                SessionEvent::AssistantMessage {
                    turn_id: turn_id(),
                    step_id: step_id(),
                    content: vec![AssistantPart::Text {
                        text: "first answer".to_owned(),
                    }],
                    provider_items: Vec::new(),
                    finish_reason: None,
                },
            ),
            block(2, 0, 1, 1, "first answer"),
            user_message(
                3,
                vec![UserContentPart::Text {
                    text: "second prompt".to_owned(),
                }],
            ),
            env(
                4,
                SessionEvent::AssistantMessage {
                    turn_id: turn_id(),
                    step_id: step_id(),
                    content: vec![AssistantPart::Text {
                        text: "second answer".to_owned(),
                    }],
                    provider_items: Vec::new(),
                    finish_reason: None,
                },
            ),
            block(5, 1, 4, 4, "second answer"),
        ]
    }

    #[test]
    fn row_block_maps_messages_to_blocks_and_the_pre_b0_header() {
        let events = two_block_events();
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let session = app.active_session().unwrap();
        let rows = build_rows(&app, session);
        let labels: Vec<Option<String>> = rows
            .iter()
            .map(|row| row_block(row, session).map(RowBlock::label))
            .collect();
        assert_eq!(
            labels,
            vec![
                Some("before block 0".to_owned()),
                Some("block 0".to_owned()),
                Some("block 1".to_owned()),
                Some("block 1".to_owned()),
            ],
            "leading messages are the pre-block-0 header, assistant messages carry their own block"
        );
    }

    fn find_text_pos(shape: &egui::epaint::Shape, text: &str) -> Option<egui::Pos2> {
        match shape {
            egui::epaint::Shape::Text(shape) if shape.galley.text() == text => {
                Some(shape.pos + egui::vec2(4.0, 4.0))
            }
            egui::epaint::Shape::Vec(shapes) => shapes.iter().find_map(|s| find_text_pos(s, text)),
            _ => None,
        }
    }

    fn badge_text_position(
        shapes: &[egui::epaint::ClippedShape],
        text: &str,
    ) -> Option<egui::Pos2> {
        shapes
            .iter()
            .find_map(|clipped| find_text_pos(&clipped.shape, text))
    }

    #[test]
    fn clicking_the_hover_block_badge_copies_the_block_id() {
        let events = two_block_events();
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let mut harness = Harness::builder()
            .with_context_setup(crate::app::install_system_fonts)
            .with_size(vec2(900.0, 800.0))
            .allow_missing_glyphs()
            .build_ui(|ui| {
                let _ = show_timeline(ui, &app, None, &events);
            });
        harness.run();
        harness.get_by_label_contains("second answer").hover();
        for _ in 0..4 {
            harness.step();
        }
        let badge = badge_text_position(&harness.output().shapes, "block 1").expect("b1 badge");
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(badge));
        harness.step();
        for pressed in [true, false] {
            harness.input_mut().events.push(egui::Event::PointerButton {
                pos: badge,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::default(),
            });
            harness.step();
        }
        assert!(
            harness
                .output()
                .platform_output
                .commands
                .iter()
                .any(|command| {
                    matches!(command, egui::OutputCommand::CopyText(text) if text == "block 1")
                }),
            "clicking the badge copies the block id"
        );
    }

    #[test]
    fn hovering_a_message_paints_its_block_badge() {
        let events = two_block_events();
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let mut harness = Harness::builder()
            .with_context_setup(crate::app::install_system_fonts)
            .with_size(vec2(900.0, 800.0))
            .allow_missing_glyphs()
            .build_ui(|ui| {
                let _ = show_timeline(ui, &app, None, &events);
            });
        harness.run();
        let idle = collect_shape_text(&harness.output().shapes);
        assert!(
            !idle.lines().any(|line| line == "block 0"),
            "no block badge before hovering: {idle}"
        );
        harness.get_by_label_contains("second answer").hover();
        for _ in 0..4 {
            harness.step();
        }
        let hovered = collect_shape_text(&harness.output().shapes);
        assert!(
            hovered.lines().any(|line| line == "block 1"),
            "hovering the response message shows its block: {hovered}"
        );
        harness.get_by_label_contains("first prompt").hover();
        for _ in 0..4 {
            harness.step();
        }
        let header = collect_shape_text(&harness.output().shapes);
        assert!(
            header.lines().any(|line| line == "before block 0"),
            "hovering pre-block-0 content shows the header exception: {header}"
        );
    }

    #[test]
    fn diff_stats_counts_added_and_removed_lines() {
        let diff = "--- a/x.rs\n+++ b/x.rs\n@@ -1,2 +1,2 @@\n-old\n+new\n context\n-gone\n+added\n";
        assert_eq!(diff_stats(diff), (2, 2));
        assert_eq!(diff_stats(""), (0, 0));
    }

    #[test]
    fn retry_delay_and_duration_formatting_is_deterministic() {
        assert_eq!(format_retry_delay(Duration::from_secs(4)), "4s");
        assert_eq!(format_retry_delay(Duration::from_millis(2_500)), "2.5s");
        assert_eq!(format_retry_delay(Duration::from_millis(250)), "250ms");
        assert_eq!(format_duration(Duration::from_millis(350)), "350 ms");
        assert_eq!(format_duration(Duration::from_millis(1_500)), "1.5 s");
        assert_eq!(format_bytes(512), "512 bytes");
        assert_eq!(format_bytes(2_048), "2.0 KiB");
        assert_eq!(format_bytes(3 * 1024 * 1024), "3.0 MiB");
    }

    #[test]
    fn consecutive_provider_drop_warnings_render_one_summary() {
        let warning = |count, reason: &str| {
            SessionEvent::Diagnostic(harutal_core::error::SessionDiagnostic::Warning(
                DiagnosticWarning::ProviderItemsDropped {
                    count,
                    reason: reason.to_owned(),
                },
            ))
        };
        let events = vec![
            env(0, warning(2, "shadowed")),
            env(1, warning(1, "origin_mismatch")),
            env(2, warning(1, "origin_mismatch")),
        ];
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let text = render_text_with_size(&app, None, &events, vec2(900.0, 400.0));
        assert_eq!(text.matches("Warning").count(), 1, "{text}");
        assert!(
            text.contains(
                "4 provider items were dropped across 3 records (origin_mismatch: 2, shadowed: 2)."
            ),
            "{text}"
        );
    }

    #[test]
    fn compaction_card_helper_renders_failed_status() {
        let card = UiCompactionCard {
            compaction_id: compaction_id(20),
            trigger: CompactionTrigger::Overflow,
            status: UiCompactionStatus::Failed {
                error: "boom".to_owned(),
            },
            start_seq: Seq(0),
            end_seq: Some(Seq(1)),
            prunes: Vec::new(),
            summaries: Vec::new(),
        };
        let mut harness = Harness::builder()
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui(|ui| render_compaction_card(ui, &card));
        harness.run();
        let text = collect_shape_text(&harness.output().shapes);
        assert!(
            text.contains("Compaction")
                && text.contains("overflow")
                && text.contains("failed")
                && text.contains("seq 0–1"),
            "{text}"
        );
    }

    #[test]
    fn compaction_card_with_two_summaries_and_prunes_has_no_id_clash() {
        let summary = |seq: u64, from: u64, to: u64, active: bool| UiCompactionSummary {
            seq: Seq(seq),
            block_range: BlockRange {
                from: BlockId::new(from),
                to: BlockId::new(to),
            },
            anchor_seq: Seq(0),
            shadowed_seqs: Vec::new(),
            text: format!("summary {seq} text"),
            chars: 16,
            chars_freed: Some(100),
            model: None,
            active,
            tag: format!("[summary block {from}–{to}]"),
        };
        let prune = |seq: u64, block: u64| harutal_store::projection::UiCompactionPrune {
            seq: Seq(seq),
            target_seq: Seq(0),
            action: PruneAction::ToolResultsDropped {
                block_id: BlockId::new(block),
                replacement_text: format!("[block {block} · tool result dropped]"),
            },
        };
        let card = UiCompactionCard {
            compaction_id: compaction_id(21),
            trigger: CompactionTrigger::ManualComplete,
            status: UiCompactionStatus::Committed,
            start_seq: Seq(0),
            end_seq: Some(Seq(3)),
            prunes: vec![prune(1, 3), prune(2, 4)],
            summaries: vec![summary(4, 0, 2, false), summary(5, 3, 4, true)],
        };
        let mut harness = Harness::builder()
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui(|ui| render_compaction_card(ui, &card));
        harness.run();
        harness.get_by_label_contains("manual complete").click();
        harness.run();
        let text = collect_shape_text(&harness.output().shapes);
        assert!(text.contains("summary 4 text"), "{text}");
        assert!(text.contains("summary 5 text"), "{text}");
        assert!(text.contains("[block 3 · tool result dropped]"), "{text}");
        assert!(text.contains("[block 4 · tool result dropped]"), "{text}");
        for clash in ["First use of", "Second use of", "Double use of"] {
            assert!(!text.contains(clash), "id clash ({clash}) in: {text}");
        }
    }

    #[test]
    fn raw_events_toggle_reveals_verbatim_event_rows() {
        let events = [user_message(
            0,
            vec![UserContentPart::Text {
                text: "hello".to_owned(),
            }],
        )];
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let mut harness = Harness::builder()
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui(|ui| {
                let _ = show_timeline(ui, &app, None, &events);
            });
        harness.run();
        let before = collect_shape_text(&harness.output().shapes);
        assert!(!before.contains("user/message"), "{before}");
        harness
            .get_by_label_contains("Raw events (read-only)")
            .click();
        harness.run();
        let after = collect_shape_text(&harness.output().shapes);
        assert!(
            after.contains("seq 0") && after.contains("user/message"),
            "{after}"
        );
    }

    #[test]
    fn tool_error_and_image_errors_render_typed_codes() {
        let dir = tempfile::tempdir().unwrap();
        let missing = ImageError::MissingBlob {
            digest: Sha256Digest::from_bytes(b"absent"),
        };
        let events = [
            env(
                0,
                SessionEvent::ToolResult {
                    call_id: call_id("nested"),
                    outcome: ToolOutcome::Err(ToolError::PermissionDenied {
                        tool: tool_name("shell.exec"),
                        reason: "read-only mode".to_owned(),
                    }),
                    duration: Duration::from_millis(5),
                },
            ),
            env(
                1,
                SessionEvent::Diagnostic(SessionDiagnostic::Error(DiagnosticError::Image {
                    error: missing,
                })),
            ),
        ];
        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let text = render_text(&app, Some(dir.path()), &events);
        assert!(text.contains("Image:"), "{text}");
        assert!(text.contains("is missing"), "{text}");
    }

    #[test]
    fn consecutive_read_only_probe_steps_group_with_pagination_and_hide_null_result() {
        let mut events = Vec::new();
        let mut seq = 0u64;
        for step in 0..6u64 {
            let outer = call_id(&format!("prog-{step}"));
            let nested = call_id(&format!("read-{step}"));
            let code = format!("await tools.fs.read(path=\"file_{step}.rs\")");
            events.push(env(
                seq,
                SessionEvent::ToolCall {
                    turn_id: turn_id(),
                    step_id: step_id(),
                    call_id: outer.clone(),
                    payload: ToolCallPayload::RunCode(RunCodeArgs {
                        code: code.clone(),
                        timeout: None,
                    }),
                },
            ));
            seq += 1;
            events.push(env(
                seq,
                SessionEvent::ProgramStart {
                    call_id: outer.clone(),
                    code,
                    timeout: Duration::from_secs(300),
                },
            ));
            seq += 1;
            events.push(env(
                seq,
                SessionEvent::ToolCall {
                    turn_id: turn_id(),
                    step_id: step_id(),
                    call_id: nested.clone(),
                    payload: ToolCallPayload::HostTool {
                        parent_call_id: outer.clone(),
                        call: HostToolCall::FsRead(harutal_core::tools::FsReadArgs {
                            path: format!("file_{step}.rs"),
                            offset: None,
                            limit: None,
                        }),
                    },
                },
            ));
            seq += 1;
            events.push(env(
                seq,
                SessionEvent::ToolResult {
                    call_id: nested,
                    outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsRead(
                        FsReadOutput {
                            content: "fn main() {}\n".to_owned(),
                            start_line: 1,
                            end_line: 1,
                            total_lines: 1,
                            truncated: false,
                            sha256: Sha256Digest::from_bytes(b"fn main() {}\n"),
                        },
                    ))),
                    duration: Duration::from_millis(8),
                },
            ));
            seq += 1;
            events.push(env(
                seq,
                SessionEvent::ProgramEnd {
                    call_id: outer.clone(),
                    outcome: ProgramOutcome::Ok { value: None },
                    duration: Duration::from_millis(12),
                },
            ));
            seq += 1;
            events.push(env(
                seq,
                SessionEvent::ToolResult {
                    call_id: outer,
                    outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                        text: format!("[block {step}]"),
                    }),
                    duration: Duration::from_millis(12),
                },
            ));
            seq += 1;
            let mut tools = BTreeMap::new();
            tools.insert(tool_name("fs.read"), 1);
            events.push(env(
                seq,
                SessionEvent::BlockCompleted {
                    block_id: BlockId::new(step),
                    first_seq: Seq(seq - 6),
                    last_seq: Seq(seq),
                    chars: 80,
                    tool_results: 1,
                    tools,
                    preview: format!("fs.read file_{step}.rs"),
                },
            ));
            seq += 1;
        }

        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let mut harness = Harness::builder()
            .with_context_setup(crate::app::install_system_fonts)
            .with_size(vec2(1000.0, 800.0))
            .allow_missing_glyphs()
            .build_ui(|ui| {
                let _ = show_timeline_with_options(
                    ui,
                    &app,
                    None,
                    &events,
                    TimelineOptions::blueprint(),
                );
            });
        harness.run();
        let collapsed = collect_shape_text(&harness.output().shapes);
        assert!(
            collapsed.contains("Explored 6 steps"),
            "6 consecutive probe steps collapse into one exploration row: {collapsed}"
        );
        assert!(
            collapsed.contains("blocks 0–5"),
            "grouped header reports block span: {collapsed}"
        );
        assert!(
            !collapsed.contains("Show 2 more steps"),
            "pagination button hidden while collapsed: {collapsed}"
        );

        harness.get_by_label_contains("Explored 6 steps").click();
        harness.run();
        let expanded_four = collect_shape_text(&harness.output().shapes);
        assert!(
            expanded_four.contains("Show 2 more steps"),
            "expanding 6 steps initially reveals 4 + pagination control: {expanded_four}"
        );
        assert!(
            expanded_four.contains("1 tool call (fs.read ×1)"),
            "singular tool call grammar fixed: {expanded_four}"
        );
        assert!(
            !expanded_four.contains("timeout 300.0 s"),
            "default timeout noise suppressed for fast steps: {expanded_four}"
        );

        harness.get_by_label("Show 2 more steps").click();
        harness.run();
        let expanded_all = collect_shape_text(&harness.output().shapes);
        assert!(
            expanded_all.contains("block 5"),
            "clicking pagination reveals remaining steps: {expanded_all}"
        );
    }

    #[test]
    fn minimap_metrics_scale_for_4k_and_hidpi_viewports() {
        let laptop = MinimapMetrics::for_viewport(800.0, 13.0);
        let qhd = MinimapMetrics::for_viewport(1280.0, 14.0);
        let four_k = MinimapMetrics::for_viewport(2000.0, 16.0);

        assert!(
            (laptop.scale - 1.0).abs() < 0.01,
            "laptop scale: {laptop:?}"
        );
        assert!(
            qhd.scale > laptop.scale + 0.4,
            "QHD viewport must enlarge minimap: laptop={laptop:?}, qhd={qhd:?}"
        );
        assert!(
            (four_k.scale - 2.0).abs() < 0.01,
            "4K viewport scales to 2x cap: {four_k:?}"
        );
        assert!(
            four_k.strip_width >= 40.0 && four_k.pill_width >= 11.0,
            "4K minimap must stay easy to see and click: {four_k:?}"
        );
    }

    #[test]
    fn minimap_hover_shows_user_message_preview_beside_dot() {
        let turn1 = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 500, 0));
        let turn2 = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 600, 0));
        let first_prompt = "Audit the sidebar layout and remove all middle dot separators.";
        let second_prompt = "Scale the session minimap for 4K displays and show hover previews.";
        let events = [
            env(0, SessionEvent::TurnStart { turn_id: turn1 }),
            env(
                1,
                SessionEvent::UserMessage {
                    turn_id: turn1,
                    content: vec![UserContentPart::Text {
                        text: first_prompt.to_owned(),
                    }],
                },
            ),
            env(
                2,
                SessionEvent::AssistantMessage {
                    turn_id: turn1,
                    step_id: StepId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 501, 0)),
                    content: vec![AssistantPart::Text {
                        text: "Done auditing the sidebar layout.".to_owned(),
                    }],
                    finish_reason: Some(harutal_core::llm::FinishReason::Stop),
                    provider_items: Vec::new(),
                },
            ),
            env(
                3,
                SessionEvent::TurnEnd {
                    turn_id: turn1,
                    reason: TurnEndReason::Complete,
                },
            ),
            env(4, SessionEvent::TurnStart { turn_id: turn2 }),
            env(
                5,
                SessionEvent::UserMessage {
                    turn_id: turn2,
                    content: vec![UserContentPart::Text {
                        text: second_prompt.to_owned(),
                    }],
                },
            ),
            env(
                6,
                SessionEvent::AssistantMessage {
                    turn_id: turn2,
                    step_id: StepId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 601, 0)),
                    content: vec![AssistantPart::Text {
                        text: "Scaled the minimap and added hover previews.".to_owned(),
                    }],
                    finish_reason: Some(harutal_core::llm::FinishReason::Stop),
                    provider_items: Vec::new(),
                },
            ),
            env(
                7,
                SessionEvent::TurnEnd {
                    turn_id: turn2,
                    reason: TurnEndReason::Complete,
                },
            ),
        ];

        let session = SessionViewModel::from_events(session_id(), workspace(), &events);
        let app = app_with(session);
        let mut harness = Harness::builder()
            .with_context_setup(crate::app::install_system_fonts)
            .with_size(vec2(1000.0, 800.0))
            .allow_missing_glyphs()
            .build_ui(|ui| {
                let _ = show_timeline_with_options(
                    ui,
                    &app,
                    None,
                    &events,
                    TimelineOptions::blueprint(),
                );
            });
        harness.run();
        let rail = harness.get_by_label("Session minimap").rect();
        // Hover over the top (Turn 1) marker on the minimap rail.
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(pos2(
                rail.center().x,
                rail.top() + 18.0,
            )));
        harness.step();
        harness.step();
        let text = collect_shape_text(&harness.output().shapes);
        assert!(text.contains("Turn 1"), "expected Turn 1 heading: {text}");
        assert!(
            text.contains("Audit the sidebar layout"),
            "expected Turn 1 user prompt in minimap preview card: {text}"
        );
    }
}
