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
    DiagnosticError, DiagnosticWarning, ProviderItemDropDetail, SessionDiagnostic, ToolError,
    ToolErrorCode, provider_items_dropped_text,
};
use harutal_core::events::{
    ApprovalActor, CompactionTrigger, EventEnvelope, OutputStream, ProgramOutcome, PruneAction,
    ReminderTier, ResetReason, ToolOutcome, ToolResultPayload,
};
use harutal_core::ids::{BlockId, CallId, CompactionId, Seq, SessionId, Sha256Digest, ToolName};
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
    UiProjection, UiSourceReattach, UiTimelineItem, UiToolResult, block_footer,
    runtime_notice_text,
};

use crate::inspector::render_non_wrapping_diff;
use crate::os_theme::{CORNER_RADIUS_PX, HarutalTheme, READING_MAX_WIDTH, highlight_code_job};
use crate::paradox_tooltip::{ParadoxTooltipState, TipId};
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
const USER_MESSAGE_TOP_MARGIN: f32 = 12.0;
/// Gap above an assistant prose block so its hover highlight never merges with the row above.
const MESSAGE_BLOCK_TOP_MARGIN: f32 = 8.0;
const CODE_BLOCK_MAX_HEIGHT: f32 = 420.0;
const OUTPUT_MAX_HEIGHT: f32 = 420.0;
const DIFF_MAX_HEIGHT: f32 = 520.0;
const SUMMARY_TEXT_MAX_HEIGHT: f32 = 360.0;
/// Maximum visible height of an expanded reasoning body before it scrolls.
const REASONING_BODY_MAX_HEIGHT: f32 = 360.0;
const RAW_EVENT_MAX_HEIGHT: f32 = 360.0;
const DEFAULT_ROW_HEIGHT: f32 = 96.0;
const VIEWPORT_OVERSCAN: f32 = 240.0;
/// Base width of the turn minimap strip at 1× scale (scales up to 2× on 4K / large font setups).
const MINIMAP_BASE_WIDTH: f32 = 22.0;
/// Base radius of the minimap's "latest message" teardrop at 1× scale.
const MINIMAP_BASE_TEARDROP_RADIUS: f32 = 4.8;
/// Typed identity for one committed reasoning part inside an assistant message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReasoningPartKey {
    seq: Seq,
    part_index: usize,
}

/// Per-session timeline view state kept in egui temporary memory.
#[derive(Debug, Clone)]
struct TimelineState {
    /// Scroll offset in full timeline content coordinates from the previous frame.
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
    /// Open state of the provisional streaming reasoning row while it is present.
    streaming_reasoning_open: bool,
    /// Whether a provisional streaming reasoning row was present on the previous frame.
    streaming_reasoning_active: bool,
    /// Open state waiting to seed the next newly committed trailing reasoning part.
    pending_reasoning_seed: Option<bool>,
    /// One-frame seed for a newly committed trailing reasoning part.
    reasoning_seed: Option<(ReasoningPartKey, bool)>,
    /// Whether the streaming reasoning slot must reset to closed before its next render.
    reset_streaming_reasoning: bool,
    /// Identity of the last trailing committed reasoning part observed.
    last_reasoning_key: Option<ReasoningPartKey>,
}

impl Default for TimelineState {
    fn default() -> Self {
        Self {
            offset: 0.0,
            viewport_height: 0.0,
            following: true,
            pending_offset: None,
            post_anchor_restore: None,
            jump: None,
            last_content_height: 0.0,
            streaming_reasoning_open: false,
            streaming_reasoning_active: false,
            pending_reasoning_seed: None,
            reasoning_seed: None,
            reset_streaming_reasoning: false,
            last_reasoning_key: None,
        }
    }
}

/// Actions the timeline emits to the app shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimelineAction {
    /// Open the session logs directory without modifying the log.
    OpenLogs,
    /// Explicitly repair a truncated trailing record, preserving its bytes first.
    RepairTruncatedLog,
    /// Open the right Inspector drawer on the `Changes` tab selected to this file path.
    OpenFileInInspector(std::path::PathBuf),
    /// Open the full-resolution in-app image lightbox for this attachment.
    OpenImageLightbox(ImageRef),
    /// Open the bounded verbatim viewer for an original user-message source.
    OpenSource(Seq),
    /// Open a linked child or parent session by id (ADR 0049).
    OpenSession(SessionId),
}

/// Queues a one-shot timeline scroll jump to the row containing `block_id`.
pub fn request_block_jump(ctx: &egui::Context, session_id: SessionId, block_id: BlockId) {
    let key = egui::Id::unique(("harutal_block_jump", session_id));
    ctx.data_mut(|data| data.insert_temp(key, block_id));
}

/// Queues a one-shot timeline scroll jump to the compaction card holding the live summary
/// recorded by `summary_seq`, expanding that card so the summary text is readable.
pub fn request_summary_jump(ctx: &egui::Context, session_id: SessionId, summary_seq: Seq) {
    let key = egui::Id::unique(("harutal_summary_jump", session_id));
    ctx.data_mut(|data| data.insert_temp(key, summary_seq));
}

/// Queues a one-shot timeline scroll jump to the turn header matching `turn_key` and expands
/// that turn's inline ADR 0041 warning disclosure.
pub fn request_turn_warning_jump(ctx: &egui::Context, session_id: SessionId, turn_key: u64) {
    let key = egui::Id::unique(("harutal_turn_warning_jump", session_id));
    ctx.data_mut(|data| data.insert_temp(key, turn_key));
}

/// One-shot request to expand the compaction card with this id on its next render.
fn request_compaction_open(ctx: &egui::Context, compaction_id: CompactionId) {
    let key = egui::Id::unique(("harutal_compaction_open", compaction_id.to_string()));
    ctx.data_mut(|data| data.insert_temp(key, true));
}

/// Consumes the one-shot expand request for a compaction card, if any.
pub(super) fn take_compaction_open(ctx: &egui::Context, compaction_id: CompactionId) -> bool {
    let key = egui::Id::unique(("harutal_compaction_open", compaction_id.to_string()));
    ctx.data_mut(|data| data.remove_temp::<bool>(key).unwrap_or(false))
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
        None,
    )
}

/// Renders the virtualized conversation timeline using explicit [`TimelineOptions`].
pub fn show_timeline_with_options(
    ui: &mut Ui,
    app: &AppViewModel,
    session_dir: Option<&Path>,
    raw_events: &[EventEnvelope],
    options: TimelineOptions,
    tooltips: Option<&mut ParadoxTooltipState>,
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
    render_session_timeline(
        ui,
        app,
        session,
        session_dir,
        options,
        tooltips,
        &mut actions,
    );
    actions
}

fn render_session_timeline(
    ui: &mut Ui,
    app: &AppViewModel,
    session: &SessionViewModel,
    session_dir: Option<&Path>,
    options: TimelineOptions,
    mut tooltips: Option<&mut ParadoxTooltipState>,
    actions: &mut Vec<TimelineAction>,
) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let pane_w = ui.available_width();
    let min_pad = session_stage_min_pad(pane_w, ui.ctx().content_rect().height(), theme.body_px());
    let stage_content_w = (pane_w - min_pad * 2.0).clamp(120.0, READING_MAX_WIDTH);
    let cached_rows =
        cached_timeline_rows_for_width(ui.ctx(), app, session, options, stage_content_w);
    let rows = &cached_rows.rows;
    if rows.is_empty() {
        ui.vertical_centered(|ui| {
            ui.label(RichText::new("No messages yet. Type below and press Enter to send.").weak());
        });
        return;
    }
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
    // The pinned approval gate above the composer already owns the pending approval; suppress
    // the identical pending timeline record while it is mounted. Settled records stay visible.
    let pinned_approval_id = session
        .pending_approval()
        .filter(|pending| pending.grant_key.is_some())
        .and_then(|pending| pending.approval_id);
    let mut turn_activity_cache: HashMap<u64, bool> = HashMap::new();
    let row_hidden: Vec<bool> = rows
        .iter()
        .map(|row| {
            row.hidden_turn_key().is_some_and(|turn_key| {
                !*turn_activity_cache
                    .entry(turn_key)
                    .or_insert_with(|| turn_activity_open(ui.ctx(), session, turn_key))
            }) || pinned_approval_id.is_some_and(|approval_id| {
                matches!(
                    row,
                    RowKind::Item(index)
                        if matches!(
                            session.timeline().get(*index),
                            Some(UiTimelineItem::Approval {
                                approval_id: item_id,
                                decision: None,
                                ..
                            }) if *item_id == approval_id
                        )
                )
            })
        })
        .collect();
    let row_height = |index: usize| -> f32 {
        if row_hidden[index] {
            return 0.0;
        }
        heights
            .get(&index)
            .copied()
            .unwrap_or(cached_rows.estimated_heights[index])
    };
    let row_spacing = |index: usize| -> f32 { if row_hidden[index] { 0.0 } else { spacing } };

    let pointer_over_timeline = ui.rect_contains_pointer(ui.max_rect());
    let scrolling_up = pointer_over_timeline && ui.input(|input| input.smooth_scroll_delta.y > 0.0);

    // Prefix sums over every row let the minimap place turn markers without rendering them.
    let mut row_tops: Vec<f32> = Vec::with_capacity(total_rows);
    let mut total_all = 0.0_f32;
    for index in 0..total_rows {
        row_tops.push(total_all);
        total_all += row_height(index) + row_spacing(index);
    }
    // A minimap jump scrolls with a scroll target instead of an explicit offset so the scroll
    // area clamps it against the real content size and drops the "stuck to bottom" state.
    let mut jump_to_y: Option<f32> = None;
    let mut jump_to_latest = false;
    let block_jump_key = egui::Id::unique(("harutal_block_jump", session.session_id));
    if let Some(target_block) = ui.ctx().data_mut(|d| {
        let val = d.get_temp::<BlockId>(block_jump_key);
        if val.is_some() {
            d.remove::<BlockId>(block_jump_key);
        }
        val
    }) && let Some(target_row) =
        rows.iter()
            .position(|row| match rows::row_block(row, session) {
                Some(RowBlock::Block(id)) => id == target_block,
                Some(RowBlock::Blocks(lo, hi)) => {
                    target_block.as_u64() >= lo.as_u64() && target_block.as_u64() <= hi.as_u64()
                }
                Some(RowBlock::PreB0) | None => false,
            })
    {
        state.jump = Some(MinimapJump::Row(target_row));
        state.following = false;
    }
    let summary_jump_key = egui::Id::unique(("harutal_summary_jump", session.session_id));
    if let Some(target_summary) = ui.ctx().data_mut(|d| {
        let val = d.get_temp::<Seq>(summary_jump_key);
        if val.is_some() {
            d.remove::<Seq>(summary_jump_key);
        }
        val
    }) && let Some((target_row, compaction_id)) =
        rows.iter().enumerate().find_map(|(index, row)| {
            let RowKind::Item(item_index) = row else {
                return None;
            };
            match session.timeline().get(*item_index) {
                Some(UiTimelineItem::Compaction(card))
                    if card
                        .summaries
                        .iter()
                        .any(|summary| summary.seq == target_summary) =>
                {
                    Some((index, card.compaction_id))
                }
                _ => None,
            }
        })
    {
        // Expand the compaction card so the chosen summary text is visible on arrival.
        request_compaction_open(ui.ctx(), compaction_id);
        state.jump = Some(MinimapJump::Row(target_row));
        state.following = false;
    }
    let warning_jump_key = egui::Id::unique(("harutal_turn_warning_jump", session.session_id));
    if let Some(target_turn) = ui.ctx().data_mut(|d| {
        let val = d.get_temp::<u64>(warning_jump_key);
        if val.is_some() {
            d.remove::<u64>(warning_jump_key);
        }
        val
    }) {
        // Always open the inline ADR 0041 disclosure for the target turn even if already on screen.
        let warnings_id = turn_warnings_state_id(session, target_turn);
        ui.ctx()
            .data_mut(|data| data.insert_temp(warnings_id, true));
        if let Some(target_row) = rows.iter().position(|row| {
            matches!(
                row,
                RowKind::TurnHeader { turn_key, .. } if *turn_key == target_turn
            )
        }) {
            state.jump = Some(MinimapJump::Row(target_row));
            state.following = false;
        }
    }

    if let Some(jump) = state.jump.take() {
        match jump {
            MinimapJump::Row(target) => {
                let mut y = 0.0;
                for index in 0..target.min(total_rows) {
                    y += row_height(index) + row_spacing(index);
                }
                jump_to_y = Some(y);
            }
            MinimapJump::Latest => jump_to_latest = true,
        }
    }

    // Reasoning never auto-opens or auto-closes. Track the provisional streaming row's manual
    // open state so it carries seamlessly into the committed reasoning part, then reset the
    // streaming slot so the next step's thought starts collapsed again.
    let streaming_reasoning_present = !session.provisional_reasoning().is_empty();
    if state.streaming_reasoning_active && !streaming_reasoning_present {
        state.pending_reasoning_seed = Some(state.streaming_reasoning_open);
        state.reset_streaming_reasoning = true;
    }
    state.streaming_reasoning_active = streaming_reasoning_present;
    let trailing_reasoning = session
        .timeline()
        .iter()
        .rev()
        .find_map(|item| match item {
            UiTimelineItem::AssistantMessage { seq, content, .. } => Some(
                content
                    .iter()
                    .rposition(|part| matches!(part, AssistantPart::Reasoning { .. }))
                    .map(|part_index| ReasoningPartKey {
                        seq: *seq,
                        part_index,
                    }),
            ),
            _ => None,
        })
        .flatten();
    if let Some(key) = trailing_reasoning
        && state.last_reasoning_key != Some(key)
    {
        state.last_reasoning_key = Some(key);
        if let Some(open) = state.pending_reasoning_seed.take() {
            state.reasoning_seed = Some((key, open));
        }
    }

    let viewport_center_full = state.offset + state.viewport_height * 0.5;

    let mut rendered_heights: Vec<(usize, f32)> = Vec::new();
    let mut above_anchor_delta = 0.0_f32;
    let mut viewport_min_y = 0.0_f32;
    let mut collapse_toggled = false;
    let had_previous_layout = state.last_content_height > 0.0;
    let show_minimap = pane_w >= 560.0;
    let minimap_metrics =
        MinimapMetrics::for_viewport(ui.available_height().max(1.0), theme.body_px());
    let minimap_w = if show_minimap {
        minimap_metrics.panel_width
    } else {
        0.0
    };
    if show_minimap {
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
    let (scroll_output_id, scroll_output_state) = {
        let total = (total_all
            - if total_rows > 0 && !row_hidden[total_rows - 1] {
                spacing
            } else {
                0.0
            })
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
            // `row_tops` is the precomputed prefix sum over every row, so binary-search the
            // first row overlapping the viewport (plus overscan) instead of walking the entire
            // session history on every scroll frame.
            let visible_start_y = viewport.min.y - VIEWPORT_OVERSCAN;
            let visible_end_y = viewport.max.y + VIEWPORT_OVERSCAN;
            let mut first_visible = row_tops.partition_point(|&top| top < visible_start_y);
            if first_visible > 0 && first_visible <= total_rows {
                let previous = first_visible - 1;
                if !row_hidden[previous]
                    && row_tops[previous] + row_height(previous) + spacing >= visible_start_y
                {
                    first_visible = previous;
                }
            }
            let mut pending_skip = if first_visible < total_rows {
                row_tops[first_visible]
            } else {
                total_all
            };
            for index in first_visible..total_rows {
                if row_hidden[index] {
                    continue;
                }
                let estimated = row_height(index) + spacing;
                let est_top = row_tops[index];
                if est_top > visible_end_y {
                    // Remaining rows sit below the viewport; one trailing spacer covers them.
                    pending_skip = (total_all - est_top).max(0.0);
                    break;
                }
                if pending_skip > 0.0 {
                    // Coalesce consecutive off-screen rows into a single spacer allocation.
                    ui.add_space((pending_skip - spacing).max(0.0));
                    pending_skip = 0.0;
                }
                let row = &rows[index];
                let before = ui.cursor().top();
                // Every row gets its own id scope: widgets that derive a persistent id from a
                // constant salt (scroll areas, labels) would otherwise collide across rows,
                // because `ui.scope` reuses one scope id for all siblings.
                ui.push_id(("timeline-row", index as u64), |ui| {
                    ui.style_mut().interaction.selectable_labels = true;
                    centered_timeline_column(ui, pane_w, minimap_w, min_pad, |ui| {
                        render_row(
                            ui,
                            row,
                            session,
                            session_dir,
                            &mut state,
                            tooltips.as_deref_mut(),
                            actions,
                        );
                    });
                });
                let after = ui.cursor().top();
                let consumed = (after - before).max(1.0);
                let delta = consumed - estimated;
                if est_top < viewport.min.y + 1.0 && delta.abs() > 0.5 {
                    above_anchor_delta += delta;
                }
                rendered_heights.push((index, (consumed - spacing).max(1.0)));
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

/// Horizontal padding for the shared session stage column.
///
/// Wide panes reserve enough gutter for the turn minimap so timeline rows, the Context Tape,
/// approval gate, and composer share identical edges. Narrow portrait panes keep the `8 px`
/// floor and hide the minimap.
pub(crate) fn session_stage_min_pad(central_width: f32, viewport_height: f32, body_px: f32) -> f32 {
    if central_width < 560.0 {
        8.0
    } else {
        let minimap = MinimapMetrics::for_viewport(viewport_height, body_px).panel_width;
        (minimap + 8.0).max(16.0)
    }
}

/// Centers a timeline row inside the same bounded reading column as the Context Tape and
/// Composer, compensating for the left turn-minimap strip so their edges line up on wide displays.
fn centered_timeline_column<R>(
    ui: &mut Ui,
    total_width: f32,
    minimap_width: f32,
    min_pad: f32,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> R {
    let avail = ui.available_width().max(1.0);
    let content_w = (total_width - min_pad * 2.0)
        .clamp(120.0, READING_MAX_WIDTH)
        .min(avail);
    let left_pad = (((total_width - content_w) * 0.5).floor() - minimap_width).max(0.0);
    let orig_spacing_x = ui.spacing().item_spacing.x;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        if left_pad > 0.0 {
            ui.add_space(left_pad);
        }
        ui.allocate_ui_with_layout(
            egui::vec2(content_w, 0.0),
            egui::Layout::top_down(egui::Align::LEFT),
            |ui| {
                ui.spacing_mut().item_spacing.x = orig_spacing_x;
                ui.set_width(content_w);
                ui.set_max_width(content_w);
                add_contents(ui)
            },
        )
        .inner
    })
    .inner
}

/// Default characters per wrapped line at the widest session stage column.
#[cfg(test)]
const APPROX_CHARS_PER_LINE: usize = 144;

/// Derives the approximate wrapped-line width from the rendered stage column width.
fn chars_per_line_for_width(content_width: f32) -> usize {
    ((content_width.max(120.0) / 8.0).round() as usize).max(24)
}

/// Estimates a message row's height from its content so the full virtual list starts close to
/// its measured layout instead of cascading large estimate corrections from the bottom.
#[cfg(test)]
fn estimated_display_row_height(row: &RowKind, session: &SessionViewModel) -> f32 {
    estimated_display_row_height_for_width(row, session, APPROX_CHARS_PER_LINE)
}

fn estimated_display_row_height_for_width(
    row: &RowKind,
    session: &SessionViewModel,
    chars_per_line: usize,
) -> f32 {
    match row {
        RowKind::Item(index) => match session.timeline().get(*index) {
            Some(UiTimelineItem::UserMessage { content, .. }) => {
                let mut lines = 0.0_f32;
                let mut images = 0_u32;
                for part in content {
                    match part {
                        UserContentPart::Text { text } => {
                            lines += estimated_markdown_lines(text, chars_per_line);
                        }
                        UserContentPart::Image(_) => images += 1,
                    }
                }
                52.0 + USER_MESSAGE_TOP_MARGIN + lines.max(1.0) * 18.0 + images as f32 * 160.0
            }
            Some(UiTimelineItem::AssistantMessage { content, .. }) => {
                let mut height = 0.0_f32;
                for part in content {
                    match part {
                        AssistantPart::Reasoning { .. } => height += 28.0,
                        AssistantPart::Text { text } => {
                            height += 10.0 + estimated_markdown_lines(text, chars_per_line) * 18.0;
                        }
                    }
                }
                (height + MESSAGE_BLOCK_TOP_MARGIN).max(28.0)
            }
            _ => estimated_row_height_for_width(row, session, chars_per_line),
        },
        _ => estimated_row_height_for_width(row, session, chars_per_line),
    }
}

fn estimated_markdown_lines(text: &str, chars_per_line: usize) -> f32 {
    let chars_per_line = chars_per_line.max(1);
    let mut lines = 0.0_f32;
    for line in text.lines() {
        let chars = line.chars().count();
        let wrapped = chars.div_ceil(chars_per_line).max(1);
        lines += wrapped as f32;
    }
    lines.max(1.0)
}

fn render_row(
    ui: &mut Ui,
    row: &RowKind,
    session: &SessionViewModel,
    session_dir: Option<&Path>,
    state: &mut TimelineState,
    tooltips: Option<&mut ParadoxTooltipState>,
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
                render_timeline_item(ui, item, session, session_dir, state, tooltips, actions);
            }
        }
        RowKind::AssistantText { item, part } => {
            render_assistant_text(ui, *item, *part, session);
        }
        RowKind::TurnHeader {
            turn_key,
            active,
            started_at,
            duration,
            block,
            warnings,
        } => render_turn_header(
            ui,
            session,
            *turn_key,
            *active,
            *started_at,
            *duration,
            *block,
            warnings,
        ),
        RowKind::ActivityCluster {
            id,
            steps,
            block,
            summary,
            running_tool,
            ..
        } => render_activity_cluster(
            ui,
            id,
            steps,
            *block,
            summary,
            running_tool.as_deref(),
            session,
            state,
            actions,
        ),
        RowKind::IntermediateStep {
            step,
            block,
            running_tool,
            ..
        } => render_intermediate_step(
            ui,
            step,
            *block,
            running_tool.as_deref(),
            session,
            state,
            actions,
        ),
        RowKind::Streaming => {
            render_streaming_assistant(
                ui,
                session.session_id,
                session.provisional_reasoning(),
                session.provisional_text(),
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
            details,
        } => render_provider_drop_summary(ui, *total, *records, reasons, details),
    }
}

fn turn_activity_state_id(session: &SessionViewModel, turn_key: u64) -> egui::Id {
    egui::Id::unique(("harutal_turn_activity", session.session_id, turn_key))
}

fn turn_activity_open(ctx: &egui::Context, session: &SessionViewModel, turn_key: u64) -> bool {
    egui::collapsing_header::CollapsingState::load_with_default_open(
        ctx,
        turn_activity_state_id(session, turn_key),
        true,
    )
    .is_open()
}

/// Formats a turn-level elapsed span (`4m 18s`, `18s`, `1h 2m`).
pub(super) fn format_turn_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds >= 3_600 {
        format!("{}h {}m", seconds / 3_600, (seconds % 3_600) / 60)
    } else if seconds >= 60 {
        format!("{}m {}s", seconds / 60, seconds % 60)
    } else {
        format!("{seconds}s")
    }
}

fn turn_warnings_state_id(session: &SessionViewModel, turn_key: u64) -> egui::Id {
    egui::Id::unique(("harutal_turn_warnings", session.session_id, turn_key))
}

fn turn_warnings_open(ctx: &egui::Context, session: &SessionViewModel, turn_key: u64) -> bool {
    ctx.data(|data| {
        data.get_temp::<bool>(turn_warnings_state_id(session, turn_key))
            .unwrap_or(false)
    })
}

/// Formats the turn-header warning disclosure label (`1 warning`, `2 warnings`).
fn turn_warning_count_label(count: usize) -> String {
    if count == 1 {
        "1 warning".to_owned()
    } else {
        format!("{count} warnings")
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Turn header needs timing, block span, and summarized warnings for one row"
)]
fn render_turn_header(
    ui: &mut Ui,
    session: &SessionViewModel,
    turn_key: u64,
    active: bool,
    started_at: Option<jiff::Timestamp>,
    duration: Option<Duration>,
    block: Option<RowBlock>,
    warnings: &[TurnWarning],
) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let label = if active {
        let elapsed = started_at.map_or(Duration::ZERO, |start| {
            let elapsed = jiff::Timestamp::now().as_second() - start.as_second();
            Duration::from_secs(elapsed.max(0).unsigned_abs())
        });
        format!("Working {}", format_turn_duration(elapsed))
    } else {
        format!(
            "Completed in {}",
            format_turn_duration(duration.unwrap_or_default())
        )
    };
    let mut job = egui::text::LayoutJob::default();
    job.append(
        &label,
        0.0,
        egui::TextFormat {
            font_id: egui::FontId::proportional(11.5),
            color: theme.fg_muted,
            ..Default::default()
        },
    );
    let state_id = turn_activity_state_id(session, turn_key);
    let warnings_id = turn_warnings_state_id(session, turn_key);
    let mut warnings_open = turn_warnings_open(ui.ctx(), session, turn_key);
    let mut toggle_warnings = false;
    let count = warnings.len();
    let _ = caretless_block_with_header(
        ui,
        state_id,
        block,
        true,
        None,
        |ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            let label_response = ui
                .add(egui::Label::new(job).sense(Sense::click()).truncate())
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            let mut suppress_toggle = false;
            if count > 0 {
                // Right-aligned small disclosure: the count sits on the header line and expands
                // the turn's warnings in place.
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let warning_response = ui
                        .add(
                            egui::Label::new(
                                RichText::new(turn_warning_count_label(count))
                                    .size(11.5)
                                    .color(theme.warn),
                            )
                            .sense(Sense::click()),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(if warnings_open {
                            "Hide warnings"
                        } else {
                            "Show warnings"
                        });
                    if warning_response.clicked() {
                        toggle_warnings = true;
                        suppress_toggle = true;
                    }
                });
            }
            BlockHeaderAction {
                clicked: label_response.clicked(),
                suppress_toggle,
            }
        },
        |_| (),
    );
    if toggle_warnings {
        warnings_open = !warnings_open;
        ui.ctx()
            .data_mut(|data| data.insert_temp(warnings_id, warnings_open));
    }
    if warnings_open && count > 0 {
        render_turn_warnings(ui, warnings);
    }
    let hairline_y = ui.cursor().top() - ui.spacing().item_spacing.y;
    ui.painter().hline(
        ui.max_rect().x_range(),
        hairline_y,
        Stroke::new(1.0, theme.hairline),
    );
}

fn render_turn_warnings(ui: &mut Ui, warnings: &[TurnWarning]) {
    ui.add_space(4.0);
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 6.0;
        for (index, warning) in warnings.iter().enumerate() {
            ui.push_id(("turn-warning", index), |ui| match warning {
                TurnWarning::Diagnostic(diagnostic) => {
                    render_diagnostic(ui, &SessionDiagnostic::Warning(diagnostic.clone()));
                }
                TurnWarning::ProviderDrops {
                    total,
                    records,
                    reasons,
                    details,
                } => render_provider_drop_summary(ui, *total, *records, reasons, details),
            });
        }
    });
    ui.add_space(2.0);
}

fn render_assistant_text(ui: &mut Ui, item: usize, part: usize, session: &SessionViewModel) {
    let Some(UiTimelineItem::AssistantMessage {
        seq,
        content,
        block_id,
        shadowed,
        ..
    }) = session.timeline().get(item)
    else {
        return;
    };
    let Some(AssistantPart::Text { text }) = content.get(part) else {
        return;
    };
    let block = assistant_block(session, *block_id, *seq);
    prose_block(ui, block, |ui| {
        if *shadowed {
            ui.label(RichText::new("shadowed by compaction").small().weak());
        }
        render_markdown(ui, text);
    });
}

#[expect(
    clippy::too_many_arguments,
    reason = "Cluster rendering needs step list, block span, summary, session, timeline state, and actions."
)]
fn render_activity_cluster(
    ui: &mut Ui,
    id: &str,
    steps: &[ClusterStep],
    block: Option<RowBlock>,
    summary: &str,
    running_tool: Option<&str>,
    session: &SessionViewModel,
    state: &mut TimelineState,
    actions: &mut Vec<TimelineAction>,
) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let summary = running_tool.map_or_else(|| summary.to_owned(), |tool| format!("Running {tool}"));
    let mut job = egui::text::LayoutJob::default();
    job.append(
        ">_ ",
        0.0,
        egui::TextFormat {
            font_id: egui::FontId::monospace(11.0),
            color: theme.fg_muted,
            ..Default::default()
        },
    );
    job.append(
        &summary,
        8.0,
        egui::TextFormat {
            font_id: egui::FontId::proportional(11.5),
            color: theme.fg_sec,
            ..Default::default()
        },
    );
    let state_id = egui::Id::unique(("harutal_cluster_row", session.session_id, id));
    let open_override = state.reasoning_seed.and_then(|(key, open)| {
        if !open {
            return None;
        }
        let contains = steps.iter().any(|step| match step {
            ClusterStep::Reasoning { item, part } => {
                session.timeline().get(*item).is_some_and(|item| {
                    matches!(
                        item,
                        UiTimelineItem::AssistantMessage { seq, .. }
                            if ReasoningPartKey {
                                seq: *seq,
                                part_index: *part,
                            } == key
                    )
                })
            }
            _ => false,
        });
        contains.then_some(true)
    });
    caretless_block(ui, state_id, block, false, open_override, job, |ui| {
        render_cluster_steps(ui, id, steps, session, state, actions);
    });
}

fn render_cluster_steps(
    ui: &mut Ui,
    cluster_id: &str,
    steps: &[ClusterStep],
    session: &SessionViewModel,
    state: &mut TimelineState,
    actions: &mut Vec<TimelineAction>,
) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let show_all_id =
        egui::Id::unique(("harutal_cluster_show_all", session.session_id, cluster_id));
    let show_all = ui
        .ctx()
        .data(|data| data.get_temp::<bool>(show_all_id).unwrap_or(false));
    let visible_count = if show_all {
        steps.len()
    } else {
        steps.len().min(8)
    };
    let top = ui.cursor().top();
    let guide_x = ui.max_rect().left() + 3.0;
    let inner = ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), 0.0),
        egui::Layout::top_down(egui::Align::LEFT),
        |ui| {
            ui.add_space(2.0);
            ui.indent(("cluster-steps", cluster_id), |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                for step in steps.iter().take(visible_count) {
                    render_cluster_step(ui, step, session, state, actions);
                }
                let remaining = steps.len().saturating_sub(visible_count);
                if remaining > 0
                    && ui
                        .add(theme.quiet_button(format!("Show {remaining} more steps"), false))
                        .clicked()
                {
                    ui.ctx()
                        .data_mut(|data| data.insert_temp(show_all_id, true));
                }
            });
        },
    );
    let bottom = inner.response.rect.bottom().max(top + 1.0);
    ui.painter().line_segment(
        [egui::pos2(guide_x, top), egui::pos2(guide_x, bottom)],
        Stroke::new(1.0, theme.hairline),
    );
}

fn render_cluster_step(
    ui: &mut Ui,
    step: &ClusterStep,
    session: &SessionViewModel,
    state: &mut TimelineState,
    actions: &mut Vec<TimelineAction>,
) {
    match step {
        ClusterStep::Reasoning { item, part } => {
            if let Some(UiTimelineItem::AssistantMessage {
                seq,
                content,
                block_id,
                ..
            }) = session.timeline().get(*item)
                && let Some(AssistantPart::Reasoning { text }) = content.get(*part)
            {
                let part_key = ReasoningPartKey {
                    seq: *seq,
                    part_index: *part,
                };
                let seed = state
                    .reasoning_seed
                    .and_then(|(key, open)| (key == part_key).then_some(open));
                if seed.is_some() {
                    state.reasoning_seed = None;
                }
                let block = assistant_block(session, *block_id, *seq);
                render_reasoning_step(
                    ui,
                    session.session_id,
                    text,
                    ("reasoning", seq.0, *part as u64),
                    block,
                    false,
                    seed,
                );
            }
        }
        ClusterStep::Program { program, nested } => {
            if let Some(item) = session.timeline().get(*program) {
                let block = step.block(session);
                render_program_card(
                    ui,
                    session.session_id,
                    item,
                    nested,
                    session.timeline(),
                    &session.block_summaries,
                    state,
                    block,
                );
            }
        }
        ClusterStep::FileEdits {
            id,
            files,
            block_id,
        } => {
            render_file_edits_step(
                ui,
                session.session_id,
                id,
                files,
                block_id.map(RowBlock::Block),
                actions,
            );
        }
        ClusterStep::HostTool { index } => {
            if let Some(item) = session.timeline().get(*index) {
                render_host_tool(ui, session.session_id, item, step.block(session));
            }
        }
    }
}

fn render_intermediate_step(
    ui: &mut Ui,
    step: &ClusterStep,
    block: Option<RowBlock>,
    running_tool: Option<&str>,
    session: &SessionViewModel,
    state: &mut TimelineState,
    actions: &mut Vec<TimelineAction>,
) {
    match step {
        ClusterStep::Reasoning { item, part } => {
            if let Some(UiTimelineItem::AssistantMessage {
                seq,
                content,
                block_id,
                ..
            }) = session.timeline().get(*item)
                && let Some(AssistantPart::Reasoning { text }) = content.get(*part)
            {
                let part_key = ReasoningPartKey {
                    seq: *seq,
                    part_index: *part,
                };
                let seed = state
                    .reasoning_seed
                    .and_then(|(key, open)| (key == part_key).then_some(open));
                if seed.is_some() {
                    state.reasoning_seed = None;
                }
                let block = block.or_else(|| assistant_block(session, *block_id, *seq));
                render_reasoning_step(
                    ui,
                    session.session_id,
                    text,
                    ("reasoning", seq.0, *part as u64),
                    block,
                    false,
                    seed,
                );
            }
        }
        ClusterStep::Program { program, nested } => {
            if let Some(item) = session.timeline().get(*program) {
                if running_tool.is_some() {
                    render_running_program_row(ui, session.session_id, item, block);
                } else {
                    render_program_card(
                        ui,
                        session.session_id,
                        item,
                        nested,
                        session.timeline(),
                        &session.block_summaries,
                        state,
                        block,
                    );
                }
            }
        }
        ClusterStep::FileEdits {
            id: edit_id,
            files,
            block_id,
        } => {
            render_file_edits_step(
                ui,
                session.session_id,
                edit_id,
                files,
                block.or_else(|| block_id.map(RowBlock::Block)),
                actions,
            );
        }
        ClusterStep::HostTool { index } => {
            if let Some(item) = session.timeline().get(*index) {
                render_host_tool(ui, session.session_id, item, block);
            }
        }
    }
}

/// Renders the Tier B mutation step (`Edited +added -removed path`) with a header-level
/// `"Inspector ↗"` deep-link and inline non-wrapping diffs when expanded.
fn render_file_edits_step(
    ui: &mut Ui,
    session_id: SessionId,
    id: &str,
    files: &[FileEditStat],
    block: Option<RowBlock>,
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
    let state_id = egui::Id::unique(("harutal_file_edits_row", session_id, id));
    let mut header_inspector_path: Option<String> = None;
    caretless_block_with_header(
        ui,
        state_id,
        block,
        false,
        None,
        |ui| {
            let mut clicked = false;
            let mut suppress_toggle = false;
            ui.spacing_mut().item_spacing.x = 6.0;
            let edited_resp = ui
                .add(
                    egui::Label::new(RichText::new("Edited").small().strong().color(theme.fg))
                        .sense(Sense::click()),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            if edited_resp.clicked() {
                clicked = true;
            }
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
            if stats_resp.clicked() {
                clicked = true;
            }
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
                    &format!(" {count}"),
                    8.0,
                    egui::TextFormat {
                        font_id: egui::FontId::proportional(11.5),
                        color: theme.fg_muted,
                        ..Default::default()
                    },
                );
                job
            };
            let inspect_reserve = if files.is_empty() { 0.0 } else { 92.0 };
            let path_w = (ui.available_width() - inspect_reserve).max(40.0);
            let path_resp = ui
                .allocate_ui_with_layout(
                    egui::vec2(path_w, 20.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.add(
                            egui::Label::new(summary_job)
                                .sense(Sense::click())
                                .truncate(),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                    },
                )
                .inner;
            if path_resp.clicked() {
                clicked = true;
            }
            if let Some(first) = files.first()
                && ui
                    .add(
                        theme
                            .quiet_button("Inspector", false)
                            .with_trailing_icon(icon::ARROW_UP_RIGHT)
                            .with_accessible_label("Inspector ↗")
                            .min_size(egui::vec2(0.0, 22.0)),
                    )
                    .clicked()
            {
                header_inspector_path = Some(first.path.clone());
                suppress_toggle = true;
            }
            BlockHeaderAction {
                clicked,
                suppress_toggle,
            }
        },
        |ui| {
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
                        actions.push(TimelineAction::OpenFileInInspector(
                            std::path::PathBuf::from(&file.path),
                        ));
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
        },
    );
    if let Some(path) = header_inspector_path {
        actions.push(TimelineAction::OpenFileInInspector(
            std::path::PathBuf::from(path),
        ));
    }
}

fn render_timeline_item(
    ui: &mut Ui,
    item: &UiTimelineItem,
    session: &SessionViewModel,
    session_dir: Option<&Path>,
    state: &mut TimelineState,
    tooltips: Option<&mut ParadoxTooltipState>,
    actions: &mut Vec<TimelineAction>,
) {
    match item {
        UiTimelineItem::UserMessage {
            seq,
            content,
            shadowed,
            protected,
            reattached_sources,
            ..
        } => render_user_message(
            ui,
            *seq,
            content,
            *shadowed,
            *protected,
            reattached_sources,
            session,
            session_dir,
            tooltips,
            actions,
        ),
        UiTimelineItem::AssistantMessage {
            seq,
            content,
            shadowed,
            block_id,
            ..
        } => {
            let block = assistant_block(session, *block_id, *seq);
            prose_block(ui, block, |ui| {
                if *shadowed {
                    ui.label(RichText::new("shadowed by compaction").small().weak());
                }
                for part in content {
                    if let AssistantPart::Text { text } = part {
                        render_markdown(ui, text);
                    }
                }
            });
        }
        UiTimelineItem::Program { .. } => {
            let block = item_index_block(session, item);
            render_program_card(
                ui,
                session.session_id,
                item,
                &[],
                session.timeline(),
                &session.block_summaries,
                state,
                block,
            );
        }
        UiTimelineItem::HostTool { .. } => {
            let block = item_index_block(session, item);
            render_host_tool(ui, session.session_id, item, block);
        }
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
        UiTimelineItem::SwarmPost {
            author,
            body,
            mentions,
            ..
        } => render_swarm_post_card(ui, author, body, mentions),
        UiTimelineItem::RuntimeNotice { text, .. } => render_runtime_notice_card(ui, text),
        UiTimelineItem::Subagent {
            child_session_id,
            lineage,
            model,
            status,
            usage,
            duration,
            diff_summary,
            data_ref,
            ..
        } => render_subagent_card(
            ui,
            *child_session_id,
            lineage,
            model.as_ref(),
            *status,
            *usage,
            *duration,
            diff_summary.as_ref(),
            data_ref.as_ref(),
            actions,
        ),
    }
}

fn format_short_duration(duration: Duration) -> String {
    let millis = duration.as_millis();
    if millis < 1_000 {
        format!("{millis}ms")
    } else if millis < 60_000 {
        format!("{:.1}s", duration.as_secs_f64())
    } else {
        let secs = duration.as_secs();
        format!("{}m {}s", secs / 60, secs % 60)
    }
}

fn render_swarm_post_card(
    ui: &mut Ui,
    author: &harutal_core::subagent::SwarmAuthor,
    body: &str,
    mentions: &[harutal_core::subagent::SwarmMention],
) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let author_label = match author {
        harutal_core::subagent::SwarmAuthor::Lead => "lead".to_owned(),
        harutal_core::subagent::SwarmAuthor::Agent { name } => name.to_string(),
    };
    egui::Frame::new()
        .fill(theme.win_alt)
        .stroke(Stroke::new(1.0, theme.hairline))
        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(
                    RichText::new("Swarm Board")
                        .small()
                        .strong()
                        .color(theme.fg_sec),
                );
                ui.label(
                    RichText::new(format!("@{author_label}"))
                        .monospace()
                        .small()
                        .color(theme.fg_muted),
                );
                if !mentions.is_empty() {
                    let targets = mentions
                        .iter()
                        .map(|mention| match mention {
                            harutal_core::subagent::SwarmMention::Lead => "@lead".to_owned(),
                            harutal_core::subagent::SwarmMention::All => "@all".to_owned(),
                            harutal_core::subagent::SwarmMention::Agent { name } => {
                                format!("@{name}")
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    ui.label(
                        RichText::new(format!("mentions {targets}"))
                            .small()
                            .color(theme.fg_muted),
                    );
                }
            });
            ui.label(RichText::new(sanitize_untrusted_text(body, 2000)).small());
        });
}

fn render_runtime_notice_card(ui: &mut Ui, text: &str) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    egui::Frame::new()
        .fill(theme.win_alt)
        .stroke(Stroke::new(1.0, theme.hairline))
        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new("Runtime notice")
                    .small()
                    .strong()
                    .color(theme.fg_sec),
            );
            ui.label(RichText::new(sanitize_untrusted_text(text, 4000)).small());
        });
}

#[expect(
    clippy::too_many_arguments,
    reason = "subagent timeline card renders lineage, status, usage, diff, data ref, and open action"
)]
fn render_subagent_card(
    ui: &mut Ui,
    child_session_id: SessionId,
    lineage: &harutal_core::subagent::SubagentLineage,
    model: &str,
    status: Option<harutal_core::subagent::SubagentStatus>,
    usage: Option<harutal_core::llm::UsageStats>,
    duration: Option<Duration>,
    diff_summary: Option<&harutal_core::subagent::WorktreeDiffSummary>,
    data_ref: Option<&harutal_core::subagent::DataPayloadRef>,
    actions: &mut Vec<TimelineAction>,
) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let (status_label, status_fg, status_bg) = match status {
        None => ("Running", theme.accent, theme.accent_soft),
        Some(harutal_core::subagent::SubagentStatus::Completed) => {
            ("Completed", theme.pos, theme.pos_soft)
        }
        Some(harutal_core::subagent::SubagentStatus::MaxStepsReached) => {
            ("Max steps", theme.warn, theme.warn_soft)
        }
        Some(harutal_core::subagent::SubagentStatus::TimedOut) => {
            ("Timed out", theme.warn, theme.warn_soft)
        }
        Some(harutal_core::subagent::SubagentStatus::Cancelled) => {
            ("Cancelled", theme.fg_muted, theme.win_alt)
        }
        Some(harutal_core::subagent::SubagentStatus::Failed) => {
            ("Failed", theme.danger, theme.danger_soft)
        }
        Some(harutal_core::subagent::SubagentStatus::BudgetExhausted) => {
            ("Budget cap", theme.warn, theme.warn_soft)
        }
    };

    egui::Frame::new()
        .fill(theme.view_bg)
        .stroke(Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 4.0;
            egui::Sides::new().spacing(8.0).shrink_left().show(
                ui,
                |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        ui.label(
                            RichText::new(format!("Subagent {}", lineage.name))
                                .strong()
                                .color(theme.fg),
                        );
                        egui::Frame::new()
                            .fill(status_bg)
                            .stroke(Stroke::new(1.0, theme.hairline))
                            .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                            .inner_margin(Margin::symmetric(6, 1))
                            .show(ui, |ui| {
                                ui.label(RichText::new(status_label).small().color(status_fg));
                            });
                        if let Some(branch) = lineage.workspace.branch() {
                            ui.label(
                                RichText::new(branch.as_ref())
                                    .monospace()
                                    .small()
                                    .color(theme.fg_muted),
                            );
                        }
                    });
                },
                |ui| {
                    if ui
                        .add(
                            theme
                                .quiet_button("Open session", false)
                                .min_size(egui::vec2(0.0, 22.0)),
                        )
                        .clicked()
                    {
                        actions.push(TimelineAction::OpenSession(child_session_id));
                    }
                },
            );
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                ui.label(
                    RichText::new(sanitize_untrusted_text(model, 48))
                        .monospace()
                        .small()
                        .color(theme.fg_muted),
                );
                if let Some(dur) = duration {
                    ui.label(
                        RichText::new(format_short_duration(dur))
                            .monospace()
                            .small()
                            .color(theme.fg_muted),
                    );
                }
                if let Some(stats) = usage {
                    ui.label(
                        RichText::new(format!(
                            "{} in / {} out",
                            stats.input_tokens, stats.output_tokens
                        ))
                        .monospace()
                        .small()
                        .color(theme.fg_muted),
                    );
                }
                if let Some(diff) = diff_summary
                    && diff.files_changed > 0
                {
                    ui.label(
                        RichText::new(format!(
                            "{} file(s) +{} -{}",
                            diff.files_changed, diff.insertions, diff.deletions
                        ))
                        .monospace()
                        .small()
                        .color(theme.fg_sec),
                    );
                }
                if let Some(payload) = data_ref {
                    ui.label(
                        RichText::new(format!("data {}", payload.shape().describe()))
                            .small()
                            .color(theme.fg_muted),
                    );
                }
            });
        });
}

fn item_index_block(session: &SessionViewModel, item: &UiTimelineItem) -> Option<RowBlock> {
    match item {
        UiTimelineItem::AssistantMessage { block_id, seq, .. }
        | UiTimelineItem::HostTool { block_id, seq, .. } => {
            assistant_block(session, *block_id, *seq)
        }
        UiTimelineItem::Program { block_id, .. } => block_id.map(RowBlock::Block),
        _ => None,
    }
}

fn render_notice(ui: &mut Ui, notice: &Notice) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let (label, color) = match notice.level {
        NoticeLevel::Error => ("Error", theme.danger),
        NoticeLevel::Warning => ("Warning", theme.warn),
        NoticeLevel::Success => ("Success", theme.pos),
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
            let state_id = ui.make_persistent_id("harutal_instructions");
            let mut job = egui::text::LayoutJob::default();
            job.append(
                "Show instructions",
                0.0,
                egui::TextFormat {
                    font_id: egui::FontId::proportional(11.5),
                    color: Color32::PLACEHOLDER,
                    ..Default::default()
                },
            );
            caretless_block(ui, state_id, None, false, None, job, |ui| {
                scroll_code(
                    ui,
                    "instructions-text",
                    &instructions.text,
                    CODE_BLOCK_MAX_HEIGHT,
                );
            });
        }
    });
}

#[expect(
    clippy::too_many_arguments,
    reason = "User message rendering needs sequence, content, flags, session, image dir, and actions."
)]
fn render_user_message(
    ui: &mut Ui,
    seq: Seq,
    content: &[UserContentPart],
    shadowed: bool,
    protected: bool,
    reattached_sources: &[UiSourceReattach],
    session: &SessionViewModel,
    session_dir: Option<&Path>,
    tooltips: Option<&mut ParadoxTooltipState>,
    actions: &mut Vec<TimelineAction>,
) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let block = user_block(session, seq);
    let timestamp = session
        .raw_events()
        .iter()
        .find(|envelope| envelope.seq == seq)
        .map(|envelope| envelope.ts.strftime("%H:%M").to_string());
    let block_label_width = block.map_or(0.0, |block| {
        ui.painter()
            .layout_no_wrap(block.label(), egui::FontId::monospace(11.0), theme.fg_muted)
            .size()
            .x
    });
    let hover_id = ui.make_persistent_id("user-message-hover");
    let pointer = ui.ctx().pointer_interact_pos();
    let hovered_prev = ui
        .ctx()
        .data(|data| data.get_temp::<Rect>(hover_id))
        .zip(pointer)
        .is_some_and(|(rect, pos)| rect.contains(pos));
    let full_width = ui.available_width();
    let bubble_width = (full_width * 0.78).clamp(160.0_f32.min(full_width), full_width);
    ui.add_space(USER_MESSAGE_TOP_MARGIN);
    let bg_idx = ui.painter().add(egui::Shape::Noop);
    let top = ui.cursor().top();
    ui.allocate_ui_with_layout(
        egui::vec2(full_width, 0.0),
        egui::Layout::right_to_left(egui::Align::Min),
        |ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(bubble_width, 0.0),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    ui.set_width(bubble_width);
                    egui::Frame::new()
                        .fill(theme.view_alt)
                        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.set_min_width(bubble_width - 24.0);
                            ui.set_max_width(bubble_width - 24.0);
                            ui.spacing_mut().item_spacing.y = 4.0;
                            for part in content {
                                match part {
                                    UserContentPart::Text { text } => render_markdown(ui, text),
                                    UserContentPart::Image(image) => {
                                        render_image_attachment(ui, image, session_dir, actions);
                                    }
                                }
                            }
                            for reattached in reattached_sources {
                                ui.label(
                                    RichText::new(format!(
                                        "reattached {} ({}) {} chars{}",
                                        reattached.source,
                                        reattached.state.label(),
                                        reattached.chars,
                                        if reattached.truncated {
                                            " (truncated)"
                                        } else {
                                            ""
                                        }
                                    ))
                                    .small()
                                    .color(theme.fg_muted),
                                )
                                .on_hover_text(format!(
                                    "Explicitly reattached source (sha256 {})",
                                    reattached.sha256
                                ));
                            }
                        });
                },
            );
        },
    );
    ui.allocate_ui_with_layout(
        egui::vec2(full_width, 0.0),
        egui::Layout::right_to_left(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if let Some(timestamp) = &timestamp {
                ui.label(
                    RichText::new(timestamp)
                        .small()
                        .monospace()
                        .color(theme.fg_muted),
                );
            }
            if protected {
                ui.label(
                    RichText::new("current message")
                        .small()
                        .color(theme.fg_muted),
                );
            }
            if let Some(state) = session.source_state_for(seq) {
                let source_tip = match state {
                    harutal_core::source::SourceState::Live => None,
                    harutal_core::source::SourceState::Summarized { block_range, .. } => {
                        Some(TipId::SourceSummarized(Some(block_range)))
                    }
                    harutal_core::source::SourceState::Archived => Some(TipId::SourceArchived),
                };
                if let Some(tip) = source_tip {
                    let response = ui.add(
                        theme
                            .quiet_button(format!("source {}", state.label()), false)
                            .min_size(egui::vec2(0.0, 20.0)),
                    );
                    if let Some(tips) = tooltips {
                        tips.register_trigger(&response, tip);
                    }
                    if response.clicked() {
                        actions.push(TimelineAction::OpenSource(seq));
                    }
                }
            }
            if shadowed {
                ui.label(
                    RichText::new("shadowed by compaction")
                        .small()
                        .color(theme.fg_muted),
                );
            }
            if !protected
                && ui
                    .add(
                        theme
                            .quiet_button("Reattach", false)
                            .min_size(egui::vec2(0.0, 20.0)),
                    )
                    .on_hover_text("Inspect and explicitly reattach this original user message")
                    .clicked()
            {
                actions.push(TimelineAction::OpenSource(seq));
            }
            if hovered_prev && let Some(block) = block {
                let response = ui
                    .allocate_ui_with_layout(
                        egui::vec2(block_label_width + 4.0, 18.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(block.label())
                                        .monospace()
                                        .size(11.0)
                                        .color(theme.fg_muted),
                                )
                                .sense(Sense::click()),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(block.copy_hint())
                        },
                    )
                    .inner;
                if response.clicked() {
                    ui.ctx().copy_text(block.copy_text());
                }
            }
        },
    );
    let bottom = ui.cursor().top().max(top + 1.0);
    let block_rect = Rect::from_min_max(
        egui::pos2(ui.max_rect().left(), top),
        egui::pos2(ui.max_rect().right(), bottom),
    );
    let hovered_now = ui
        .ctx()
        .pointer_interact_pos()
        .is_some_and(|pos| block_rect.contains(pos));
    if hovered_now {
        ui.painter().set(
            bg_idx,
            egui::Shape::rect_filled(block_rect, CornerRadius::same(4), theme.block_hover_surface),
        );
    }
    ui.ctx()
        .data_mut(|data| data.insert_temp(hover_id, block_rect));
    if hovered_now != hovered_prev {
        ui.ctx().request_repaint();
    }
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
            // Keep a thin, always-visible horizontal scroll bar on overflowing Markdown tables
            // so wide cells show a clear scroll affordance instead of clipping at the border.
            ui.style_mut().spacing.scroll = egui::style::ScrollStyle::thin();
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

pub(crate) mod cards;
pub(crate) mod media;
mod minimap;
mod program;
mod raw;
mod rows;

use cards::*;
use media::*;
use minimap::*;
use program::*;
pub use raw::show_raw_events;
use raw::*;
use rows::*;

#[cfg(test)]
mod tests;
