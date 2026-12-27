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

mod cards;
mod media;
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
