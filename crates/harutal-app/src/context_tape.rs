//! Interactive Context Tape (`Pillar D`) sitting directly below the session top bar.
//!
//! Renders hidden-by-default prefix prompt segments (`Harness`, `AGENTS.md`, `System`) before
//! `block 0`, followed by exact projected summary and block segments with hover inspection,
//! click-to-jump, and Shift-click range selection.

use std::collections::BTreeSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash as _, Hasher as _};
use std::sync::Arc;

use egui::{Color32, CornerRadius, Margin, Pos2, Rect, RichText, ScrollArea, Sense, Stroke, Ui};
use egui_phosphor::regular as icon;
use harutal_core::ids::{BlockId, Seq, SessionId};
use harutal_store::projection::{UiCompactionSummary, UiTimelineItem};

use crate::context_meter::{ContextMeterModel, format_count, percent_text};
use crate::inspector::SessionFileChange;
use crate::os_theme::{CORNER_RADIUS_PX, HarutalTheme, mix_color};
use crate::paradox_tooltip::{ParadoxTooltipState, TipId};
use crate::view_model::{BlockSummary, SessionViewModel};

/// Prefix prompt section placed before `block 0` on the Context Tape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefixPromptKind {
    /// Built-in Harutal harness instructions and generated Python SDK.
    Harness,
    /// Pinned workspace `AGENTS.md` instruction chain.
    AgentsMd,
    /// User-configured `agent.system_prompt` setting.
    System,
}

impl PrefixPromptKind {
    /// Ordered prefix sections shown left-to-right before `block 0`.
    pub const ALL: [Self; 3] = [Self::Harness, Self::AgentsMd, Self::System];

    const fn short_label(self) -> &'static str {
        match self {
            Self::Harness => "Harness",
            Self::AgentsMd => "AGENTS.md",
            Self::System => "System",
        }
    }

    const fn full_label(self) -> &'static str {
        match self {
            Self::Harness => "Harness prompt",
            Self::AgentsMd => "AGENTS.md",
            Self::System => "System prompt",
        }
    }

    /// Paradox card explaining this prefix segment on the Context Tape legend.
    const fn legend_tip(self) -> TipId {
        match self {
            Self::Harness => TipId::TapeHarness,
            Self::AgentsMd => TipId::AgentsMd,
            Self::System => TipId::TapeSystem,
        }
    }
}

/// Persistent UI state for the interactive Context Tape.
#[derive(Debug, Clone, Default)]
pub struct ContextTapeState {
    /// Currently revealed prefix prompt (`None` keeps all prefix prompts invisible by default).
    pub open_prefix: Option<PrefixPromptKind>,
    /// Selected tape segment indices (excluding prefix prompts).
    selected_blocks: BTreeSet<u64>,
    /// Anchor block id for Shift-click range selection.
    anchor_block: Option<u64>,
}

impl ContextTapeState {
    /// Closes any open prefix prompt panel, returning `true` if one was closed.
    pub fn close_prefix(&mut self) -> bool {
        self.open_prefix.take().is_some()
    }

    /// Clears any selected block range.
    pub fn clear_selection(&mut self) {
        self.selected_blocks.clear();
        self.anchor_block = None;
    }
}

/// Actions emitted by the Context Tape to the app shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextTapeAction {
    /// Scroll the timeline to the selected block.
    JumpToBlock(BlockId),
    /// Scroll the timeline to the compaction card holding this live summary.
    JumpToSummary(Seq),
    /// Open Settings directly on the Agent tab to edit `system_prompt`.
    EditSystemPrompt,
    /// Stage a `context.recall` reference chip onto the composer.
    StageRecall(String),
}

struct PrefixSection {
    kind: PrefixPromptKind,
    source: String,
    chars: usize,
    content: String,
}

#[derive(Clone)]
enum TapeSegKind {
    Prefix(PrefixPromptKind),
    /// One live compaction summary, jumped to on click by its `compaction/summary` event seq.
    Summary {
        seq: Seq,
        from: u64,
        to: u64,
        chars: u64,
        user_sources: Vec<Seq>,
    },
    /// Older blocks folded into one display segment when the session has many blocks.
    FoldedBlocks {
        from: u64,
        to: u64,
        chars: u64,
    },
    Block {
        id: BlockId,
        chars: u64,
        has_edit: bool,
        preview: String,
        active_tail: bool,
    },
}

struct TapeSegment {
    kind: TapeSegKind,
    weight: f32,
}

/// Cache key for the Context Tape prefix metadata and segments.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TapeCacheKey {
    session_id: SessionId,
    durable_revision: u64,
    file_changes_len: usize,
    edited_blocks: BTreeSet<u64>,
    system_prompt_hash: u64,
}

/// Cached Context Tape inputs derived from one session revision.
struct CachedTape {
    key: TapeCacheKey,
    prefixes: Vec<PrefixSection>,
    segments: Vec<TapeSegment>,
}

fn cached_tape(
    ctx: &egui::Context,
    session: &SessionViewModel,
    configured_system_prompt: &str,
    edited_blocks: &BTreeSet<u64>,
    file_changes_len: usize,
) -> Arc<CachedTape> {
    let mut hasher = DefaultHasher::new();
    configured_system_prompt.hash(&mut hasher);
    let key = TapeCacheKey {
        session_id: session.session_id,
        durable_revision: session.durable_revision(),
        file_changes_len,
        edited_blocks: edited_blocks.clone(),
        system_prompt_hash: hasher.finish(),
    };
    let cache_id = egui::Id::unique(("harutal_context_tape_cache", session.session_id));
    if let Some(cached) = ctx.data(|data| data.get_temp::<Arc<CachedTape>>(cache_id))
        && cached.key == key
    {
        return cached;
    }
    let prefixes = extract_prefix_sections(session, configured_system_prompt);
    let segments = build_segments(&prefixes, session, edited_blocks);
    let built = Arc::new(CachedTape {
        key,
        prefixes,
        segments,
    });
    ctx.data_mut(|data| data.insert_temp(cache_id, Arc::clone(&built)));
    built
}

/// Renders the Context Tape bar directly below the session top bar.
///
/// Every legend entry is a Paradox trigger explaining its segment, and the right-aligned
/// `% cache` readout is the `ContextMeter` trigger (progressive live numbers, cache, budget,
/// threshold, instruction, and full-compaction layers).
#[expect(
    clippy::too_many_arguments,
    reason = "Passes real projection, meter, tooltip state, configured system prompt, and file-change edit markers without wrapper structs."
)]
pub fn show_context_tape(
    ui: &mut Ui,
    state: &mut ContextTapeState,
    theme: &HarutalTheme,
    session: &SessionViewModel,
    meter: Option<&ContextMeterModel>,
    tooltips: Option<&mut ParadoxTooltipState>,
    configured_system_prompt: &str,
    changes: &[SessionFileChange],
    max_width: f32,
    min_pad: f32,
) -> Vec<ContextTapeAction> {
    let mut actions = Vec::new();
    let edited_blocks: BTreeSet<u64> = changes
        .iter()
        .flat_map(|c| {
            c.blocks
                .iter()
                .filter_map(|b| b.block_id.map(BlockId::as_u64))
        })
        .collect();
    let cached = cached_tape(
        ui.ctx(),
        session,
        configured_system_prompt,
        &edited_blocks,
        changes.len(),
    );
    let prefixes = &cached.prefixes;
    let segments = &cached.segments;

    let harness_col = mix_color(theme.fg_muted, theme.win_alt, 0.25);
    let agents_col = mix_color(theme.accent, Color32::from_rgb(0x9b, 0x72, 0xcf), 0.72);
    let sys_col = mix_color(theme.accent, Color32::from_rgb(0x7b, 0x68, 0xa8), 0.78);
    let summary_col = mix_color(theme.view_alt, theme.fg_muted, 0.26);
    let cached_col = mix_color(theme.accent, theme.win_bg, 0.36);
    let uncached_col = mix_color(theme.warn, theme.win_bg, 0.48);

    let bg = theme.win_bg;
    let bar_x = ui.max_rect().x_range();
    let resp = egui::Frame::new()
        .fill(bg)
        .inner_margin(Margin {
            left: 0,
            right: 0,
            top: 6,
            bottom: 7,
        })
        .show(ui, |ui| {
            crate::os_theme::centered_column(ui, max_width, min_pad, |ui| {
                ui.spacing_mut().item_spacing.y = 5.0;

                // Legend & exact right-side usage readout. Every legend entry explains its tape
                // segment through a Paradox card; the readout opens the layered Context card.
                let mut legend_triggers: Vec<(egui::Response, TipId)> = Vec::new();
                let mut readout_trigger: Option<egui::Response> = None;
                egui::Sides::new().spacing(8.0).shrink_left().show(
                    ui,
                    |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            for p in prefixes {
                                let swatch = match p.kind {
                                    PrefixPromptKind::Harness => harness_col,
                                    PrefixPromptKind::AgentsMd => agents_col,
                                    PrefixPromptKind::System => sys_col,
                                };
                                let active = state.open_prefix == Some(p.kind);
                                let btn = prefix_legend_button(
                                    ui,
                                    theme,
                                    p.kind.short_label(),
                                    swatch,
                                    active,
                                );
                                if btn.clicked() {
                                    state.open_prefix = if active { None } else { Some(p.kind) };
                                    state.clear_selection();
                                }
                                legend_triggers.push((btn, p.kind.legend_tip()));
                            }
                            for (label, color, tip) in [
                                ("Summary", summary_col, TipId::TapeSummary),
                                ("Cached", cached_col, TipId::TapeCached),
                                ("Recent", uncached_col, TipId::TapeRecent),
                            ] {
                                legend_triggers.push((legend_swatch(ui, theme, label, color), tip));
                            }
                        });
                    },
                    |ui| {
                        if let Some(m) = meter {
                            let pct = percent_text(&m.stats);
                            let readout = crate::context_meter::cache_hit_percent_text(
                                &m.stats.session_cache,
                            )
                            .map_or_else(|| pct.clone(), |rate| format!("{pct}  cache {rate}"));
                            readout_trigger = Some(legend_readout(ui, theme, &readout));
                        }
                    },
                );
                if let Some(tips) = tooltips {
                    for (response, tip) in &legend_triggers {
                        tips.register_trigger(response, *tip);
                    }
                    if let Some(readout) = &readout_trigger {
                        tips.register_trigger(readout, TipId::ContextMeter);
                    }
                }

                // Horizontal Context Tape bar (18 px).
                let track_w = ui.available_width().max(120.0);
                let (track_rect, _) =
                    ui.allocate_exact_size(egui::vec2(track_w, 18.0), Sense::hover());
                let painter = ui.painter();
                let radius = CornerRadius::same(CORNER_RADIUS_PX);
                painter.rect_filled(track_rect, radius, theme.code_bg);

                let total_weight = segments.iter().map(|s| s.weight).sum::<f32>().max(1.0);
                let mut x = track_rect.left();
                let mut hovered_info: Option<SegmentTooltip> = None;

                let used_fraction = meter.and_then(|m| {
                    let w = m.stats.context_window.get();
                    let used = m.stats.last_input_tokens?;
                    Some((used as f32 / w.max(1) as f32).clamp(0.05, 1.0))
                });
                let fill_w = if let Some(fraction) = used_fraction {
                    (track_w * fraction).max(track_w.min(220.0))
                } else {
                    // No provider usage yet: keep the filled strip to the compact prefix
                    // segments (capped at 15% of the track) instead of inventing 65%.
                    let prefix_min_w: f32 = segments
                        .iter()
                        .filter(|seg| matches!(seg.kind, TapeSegKind::Prefix(_)))
                        .map(|_| 14.0)
                        .sum();
                    prefix_min_w.min(track_w * 0.15)
                };
                let fill_right = if used_fraction.is_some() {
                    track_rect.right()
                } else {
                    (track_rect.left() + fill_w).min(track_rect.right())
                };

                for (idx, seg) in segments.iter().enumerate() {
                    if x >= fill_right {
                        break;
                    }
                    let raw_w = (seg.weight / total_weight) * fill_w;
                    let min_w = match seg.kind {
                        TapeSegKind::Prefix(_) => 14.0,
                        TapeSegKind::Summary { .. } | TapeSegKind::FoldedBlocks { .. } => 18.0,
                        TapeSegKind::Block { .. } => 8.0,
                    };
                    let seg_w = raw_w.max(min_w).min((fill_right - x).max(0.0));
                    if seg_w <= 1.0 {
                        continue;
                    }
                    let seg_rect = Rect::from_min_size(
                        Pos2::new(x, track_rect.top()),
                        egui::vec2(seg_w, track_rect.height()),
                    );
                    let seg_id = ui.scope_id().with(("harutal_tape_seg", idx as u64));
                    let seg_resp = ui
                        .interact(seg_rect, seg_id, Sense::click())
                        .on_hover_cursor(egui::CursorIcon::PointingHand);

                    let (base_fill, selected) = match &seg.kind {
                        TapeSegKind::Prefix(kind) => {
                            let c = match kind {
                                PrefixPromptKind::Harness => harness_col,
                                PrefixPromptKind::AgentsMd => agents_col,
                                PrefixPromptKind::System => sys_col,
                            };
                            (c, state.open_prefix == Some(*kind))
                        }
                        TapeSegKind::Summary { .. } | TapeSegKind::FoldedBlocks { .. } => {
                            (summary_col, false)
                        }
                        TapeSegKind::Block {
                            id, active_tail, ..
                        } => {
                            let c = if *active_tail {
                                uncached_col
                            } else {
                                cached_col
                            };
                            (c, state.selected_blocks.contains(&id.as_u64()))
                        }
                    };
                    let fill = if seg_resp.hovered() || selected {
                        mix_color(base_fill, Color32::WHITE, 0.22)
                    } else {
                        base_fill
                    };
                    ui.painter().rect_filled(seg_rect, 0.0, fill);

                    // Diagonal hatch stripe cue for compacted summaries and folded blocks.
                    if matches!(
                        seg.kind,
                        TapeSegKind::Summary { .. } | TapeSegKind::FoldedBlocks { .. }
                    ) {
                        let clipped = ui.painter().with_clip_rect(seg_rect);
                        let mut hx = seg_rect.left() - seg_rect.height();
                        let stroke = Stroke::new(1.0, Color32::from_black_alpha(64));
                        while hx < seg_rect.right() {
                            clipped.line_segment(
                                [
                                    Pos2::new(hx, seg_rect.bottom()),
                                    Pos2::new(hx + seg_rect.height(), seg_rect.top()),
                                ],
                                stroke,
                            );
                            hx += 6.0;
                        }
                    }

                    // Green top bar on blocks with file edits.
                    if matches!(seg.kind, TapeSegKind::Block { has_edit: true, .. }) {
                        let edit_rect = Rect::from_min_size(
                            seg_rect.left_top(),
                            egui::vec2(seg_rect.width(), 3.0),
                        );
                        ui.painter().rect_filled(edit_rect, 0.0, theme.pos);
                    }

                    // Subtle right separator hairline.
                    ui.painter().vline(
                        seg_rect.right() - 0.5,
                        seg_rect.y_range(),
                        Stroke::new(1.0, Color32::from_black_alpha(70)),
                    );

                    if selected {
                        ui.painter().rect_stroke(
                            seg_rect,
                            0.0,
                            Stroke::new(1.5, theme.fg),
                            egui::StrokeKind::Inside,
                        );
                    }

                    if seg_resp.hovered() {
                        hovered_info = Some(describe_segment(seg, prefixes, seg_rect));
                    }

                    if seg_resp.clicked() {
                        let shift = ui.input(|i| i.modifiers.shift);
                        match &seg.kind {
                            TapeSegKind::Prefix(kind) => {
                                state.open_prefix = if state.open_prefix == Some(*kind) {
                                    None
                                } else {
                                    Some(*kind)
                                };
                                state.clear_selection();
                            }
                            TapeSegKind::Summary { seq, .. } => {
                                state.open_prefix = None;
                                state.clear_selection();
                                actions.push(ContextTapeAction::JumpToSummary(*seq));
                            }
                            TapeSegKind::FoldedBlocks { from, .. } => {
                                state.open_prefix = None;
                                state.clear_selection();
                                actions.push(ContextTapeAction::JumpToBlock(BlockId(*from)));
                            }
                            TapeSegKind::Block { id, .. } => {
                                state.open_prefix = None;
                                let raw = id.as_u64();
                                if shift && let Some(anchor) = state.anchor_block {
                                    let (lo, hi) = if anchor <= raw {
                                        (anchor, raw)
                                    } else {
                                        (raw, anchor)
                                    };
                                    state.selected_blocks.clear();
                                    for b in session.block_summaries.keys() {
                                        let bid = b.as_u64();
                                        if bid >= lo && bid <= hi {
                                            state.selected_blocks.insert(bid);
                                        }
                                    }
                                } else if state.selected_blocks.len() == 1
                                    && state.selected_blocks.contains(&raw)
                                {
                                    state.clear_selection();
                                } else {
                                    state.selected_blocks.clear();
                                    state.selected_blocks.insert(raw);
                                    state.anchor_block = Some(raw);
                                    actions.push(ContextTapeAction::JumpToBlock(*id));
                                }
                            }
                        }
                    }

                    x += seg_w;
                }

                // Threshold ticks (40 / 50 / 60 / 80%).
                for pct in [0.40_f32, 0.50, 0.60, 0.80] {
                    let tx = track_rect.left() + track_rect.width() * pct;
                    ui.painter().vline(
                        tx,
                        track_rect.y_range(),
                        Stroke::new(1.0, Color32::from_white_alpha(38)),
                    );
                }
                ui.painter().rect_stroke(
                    track_rect,
                    radius,
                    Stroke::new(1.0, theme.hairline),
                    egui::StrokeKind::Inside,
                );

                // Hover tooltip popover below the hovered segment.
                if let Some(tip) = hovered_info {
                    let pop_pos = Pos2::new(
                        (tip.rect.left()).min((ui.ctx().content_rect().right() - 310.0).max(8.0)),
                        tip.rect.bottom() + 6.0,
                    );
                    egui::Area::new(egui::Id::unique("harutal_tape_popover"))
                        .order(egui::Order::Tooltip)
                        .interactable(false)
                        .fixed_pos(pop_pos)
                        .show(ui.ctx(), |ui| {
                            egui::Frame::new()
                                .fill(theme.view_bg)
                                .stroke(Stroke::new(1.0, theme.border_strong))
                                .corner_radius(CornerRadius::same(4))
                                .inner_margin(Margin::symmetric(10, 8))
                                .show(ui, |ui| {
                                    ui.set_max_width(292.0);
                                    ui.spacing_mut().item_spacing.y = 4.0;
                                    egui::Sides::new().spacing(8.0).shrink_left().show(
                                        ui,
                                        |ui| {
                                            ui.label(
                                                RichText::new(tip.title)
                                                    .monospace()
                                                    .strong()
                                                    .small()
                                                    .color(theme.fg),
                                            );
                                        },
                                        |ui| {
                                            ui.label(
                                                RichText::new(tip.reference)
                                                    .monospace()
                                                    .small()
                                                    .color(theme.fg_muted),
                                            );
                                        },
                                    );
                                    ui.label(
                                        RichText::new(tip.chars_label)
                                            .monospace()
                                            .small()
                                            .color(theme.fg_sec),
                                    );
                                    if !tip.detail.is_empty() {
                                        ui.label(
                                            RichText::new(tip.detail).small().color(theme.fg_muted),
                                        );
                                    }
                                });
                        });
                }

                // Expandable verbatim prefix viewer (hidden by default).
                if let Some(open_kind) = state.open_prefix
                    && let Some(section) = prefixes.iter().find(|p| p.kind == open_kind)
                {
                    render_prefix_viewer(ui, state, theme, prefixes, section, &mut actions);
                } else if !state.selected_blocks.is_empty() {
                    render_selection_action_bar(ui, state, theme, &mut actions);
                }
            });
        });

    ui.painter().hline(
        bar_x,
        resp.response.rect.bottom() - 0.5,
        Stroke::new(1.0, theme.hairline),
    );

    actions
}

fn prefix_legend_button(
    ui: &mut Ui,
    theme: &HarutalTheme,
    label: &str,
    swatch: Color32,
    active: bool,
) -> egui::Response {
    let font = egui::FontId::proportional(theme.meta_px());
    let text_galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        font,
        if active { theme.fg } else { theme.fg_muted },
    );
    let desired = egui::vec2(text_galley.size().x + 24.0, 20.0);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if active || resp.hovered() {
        ui.painter().rect_filled(
            rect,
            CornerRadius::same(CORNER_RADIUS_PX),
            if active {
                theme.view_bg
            } else {
                theme.hover_surface
            },
        );
        if active {
            ui.painter().rect_stroke(
                rect,
                CornerRadius::same(CORNER_RADIUS_PX),
                Stroke::new(1.0, theme.border),
                egui::StrokeKind::Inside,
            );
        }
    }
    let swatch_rect = Rect::from_center_size(
        Pos2::new(rect.left() + 8.0, rect.center().y),
        egui::vec2(8.0, 8.0),
    );
    ui.painter()
        .rect_filled(swatch_rect, CornerRadius::same(1), swatch);
    ui.painter().galley(
        Pos2::new(
            swatch_rect.right() + 5.0,
            rect.center().y - text_galley.size().y * 0.5,
        ),
        text_galley,
        if active { theme.fg } else { theme.fg_muted },
    );
    resp
}

fn legend_swatch(ui: &mut Ui, theme: &HarutalTheme, label: &str, color: Color32) -> egui::Response {
    let font = egui::FontId::proportional(theme.meta_px());
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, theme.fg_muted);
    let (rect, resp) =
        ui.allocate_exact_size(egui::vec2(galley.size().x + 17.0, 20.0), Sense::hover());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, label));
    if resp.hovered() {
        ui.painter().rect_filled(
            rect,
            CornerRadius::same(CORNER_RADIUS_PX),
            theme.hover_surface,
        );
    }
    let sw = Rect::from_center_size(
        Pos2::new(rect.left() + 4.0, rect.center().y),
        egui::vec2(8.0, 8.0),
    );
    ui.painter().rect_filled(sw, CornerRadius::same(1), color);
    ui.painter().galley(
        Pos2::new(sw.right() + 5.0, rect.center().y - galley.size().y * 0.5),
        galley,
        theme.fg_muted,
    );
    resp
}

/// Right-aligned exact usage readout, sized and highlighted exactly like the legend items.
fn legend_readout(ui: &mut Ui, theme: &HarutalTheme, text: &str) -> egui::Response {
    let font = egui::FontId::monospace(theme.meta_px());
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font, theme.fg_sec);
    let (rect, resp) =
        ui.allocate_exact_size(egui::vec2(galley.size().x + 20.0, 20.0), Sense::hover());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, text));
    if resp.hovered() {
        ui.painter().rect_filled(
            rect,
            CornerRadius::same(CORNER_RADIUS_PX),
            theme.hover_surface,
        );
    }
    ui.painter().galley(
        Pos2::new(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        theme.fg_sec,
    );
    resp
}

fn render_prefix_viewer(
    ui: &mut Ui,
    state: &mut ContextTapeState,
    theme: &HarutalTheme,
    prefixes: &[PrefixSection],
    active: &PrefixSection,
    actions: &mut Vec<ContextTapeAction>,
) {
    egui::Frame::new()
        .fill(theme.view_bg)
        .stroke(Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
        .inner_margin(Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 6.0;
            let mut next_prefix = None;
            let mut close_prefix = false;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for p in prefixes {
                    let is_active = p.kind == active.kind;
                    if ui
                        .add(
                            theme
                                .quiet_button(p.kind.full_label(), is_active)
                                .min_size(egui::vec2(0.0, 24.0)),
                        )
                        .clicked()
                    {
                        next_prefix = Some(p.kind);
                    }
                }
                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!("{} chars", format_count(active.chars as u64)))
                        .monospace()
                        .small()
                        .color(theme.fg_muted),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    if ui
                        .add(
                            theme
                                .quiet_button("×", false)
                                .icon_only(icon::X)
                                .with_accessible_label("Hide prefix prompt")
                                .min_size(egui::vec2(24.0, 24.0)),
                        )
                        .clicked()
                    {
                        close_prefix = true;
                    }
                    if ui
                        .add(
                            theme
                                .quiet_button("Copy", false)
                                .with_icon(icon::COPY)
                                .min_size(egui::vec2(0.0, 24.0)),
                        )
                        .clicked()
                    {
                        ui.ctx().copy_text(active.content.clone());
                    }
                    if active.kind == PrefixPromptKind::System
                        && ui
                            .add(
                                theme
                                    .quiet_button("Edit in Settings", false)
                                    .with_icon(icon::ARROW_SQUARE_OUT)
                                    .min_size(egui::vec2(0.0, 24.0)),
                            )
                            .clicked()
                    {
                        actions.push(ContextTapeAction::EditSystemPrompt);
                    }
                });
            });
            if close_prefix {
                state.open_prefix = None;
            } else if let Some(kind) = next_prefix {
                state.open_prefix = Some(kind);
            }
            ui.label(
                RichText::new(&active.source)
                    .monospace()
                    .small()
                    .color(theme.fg_muted),
            );
            egui::Frame::new()
                .fill(theme.code_bg)
                .stroke(Stroke::new(1.0, theme.hairline))
                .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    // Size the reading window to the viewport so the harness prompt and
                    // AGENTS.md are readable without a tiny three-line peephole. The tape sits
                    // in a top panel whose centered column reports zero available height, so
                    // `min_scrolled_height` is what actually lets the window grow: short prompts
                    // still shrink to their content, long ones fill the bounded window.
                    let viewport_height = ui.ctx().content_rect().height();
                    let max_height = (viewport_height * 0.5).clamp(260.0, 680.0);
                    ScrollArea::vertical()
                        .id_salt(("harutal_prefix_viewer", active.kind as u8))
                        .max_height(max_height)
                        .min_scrolled_height(max_height)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            let body = if active.content.is_empty() {
                                "(empty)"
                            } else {
                                active.content.as_str()
                            };
                            ui.add(
                                egui::Label::new(
                                    RichText::new(body)
                                        .monospace()
                                        .size(theme.mono_px())
                                        .color(theme.fg_sec),
                                )
                                .wrap()
                                .selectable(true),
                            );
                        });
                });
        });
}

fn render_selection_action_bar(
    ui: &mut Ui,
    state: &mut ContextTapeState,
    theme: &HarutalTheme,
    actions: &mut Vec<ContextTapeAction>,
) {
    let first = *state.selected_blocks.first().unwrap_or(&0);
    let last = *state.selected_blocks.last().unwrap_or(&first);
    let label = if first == last {
        format!("block {first}")
    } else {
        format!("blocks {first}–{last}")
    };
    egui::Frame::new()
        .fill(theme.view_bg)
        .stroke(Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            egui::Sides::new().spacing(8.0).shrink_left().show(
                ui,
                |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.label(RichText::new("Selected").small().color(theme.fg_muted));
                        ui.label(
                            RichText::new(&label)
                                .monospace()
                                .strong()
                                .small()
                                .color(theme.fg),
                        );
                    });
                },
                |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if ui
                            .add(
                                theme
                                    .secondary_button("Stage recall")
                                    .with_icon(icon::ARROW_BEND_UP_LEFT),
                            )
                            .clicked()
                        {
                            actions.push(ContextTapeAction::StageRecall(format!(
                                "context.recall(\"block {first}\")"
                            )));
                            state.clear_selection();
                        }
                        if ui.add(theme.quiet_button("Clear", false)).clicked() {
                            state.clear_selection();
                        }
                    });
                },
            );
        });
}

fn extract_prefix_sections(
    session: &SessionViewModel,
    configured_system_prompt: &str,
) -> Vec<PrefixSection> {
    let raw_system = session.projection.system_prompt.as_deref().unwrap_or("");
    let user_prompt = configured_system_prompt.trim();

    let (harness_text, harness_source) = if raw_system.is_empty() {
        (
            "Harness prompt not yet recorded in this session log.".to_owned(),
            "Generated by harutal-agent and harutal-runtime".to_owned(),
        )
    } else if !user_prompt.is_empty() {
        let stripped = raw_system.replace(user_prompt, "").trim().to_owned();
        (
            stripped,
            "Recorded system_message (harness instructions and Python SDK)".to_owned(),
        )
    } else {
        (
            raw_system.to_owned(),
            "Recorded system_message (harness instructions and Python SDK)".to_owned(),
        )
    };

    let (agents_text, agents_source) = session.instructions().map_or_else(
        || {
            (
                String::new(),
                "No AGENTS.md files loaded for this session".to_owned(),
            )
        },
        |inst| {
            let paths: Vec<String> = inst.files.iter().map(|p| p.display().to_string()).collect();
            let src = if paths.is_empty() {
                "Loaded AGENTS.md snapshot".to_owned()
            } else {
                paths.join("  →  ")
            };
            (inst.text.clone(), src)
        },
    );

    vec![
        PrefixSection {
            kind: PrefixPromptKind::Harness,
            source: harness_source,
            chars: harness_text.chars().count(),
            content: harness_text,
        },
        PrefixSection {
            kind: PrefixPromptKind::AgentsMd,
            source: agents_source,
            chars: agents_text.chars().count(),
            content: agents_text,
        },
        PrefixSection {
            kind: PrefixPromptKind::System,
            source: "Settings → Agent → system_prompt".to_owned(),
            chars: user_prompt.chars().count(),
            content: user_prompt.to_owned(),
        },
    ]
}

fn build_segments(
    prefixes: &[PrefixSection],
    session: &SessionViewModel,
    edited_blocks: &BTreeSet<u64>,
) -> Vec<TapeSegment> {
    let mut segs = Vec::new();
    for p in prefixes {
        let weight = (p.chars as f32).clamp(1_200.0, 20_000.0);
        segs.push(TapeSegment {
            kind: TapeSegKind::Prefix(p.kind),
            weight,
        });
    }
    let user_message_seqs: BTreeSet<Seq> = session
        .raw_events()
        .iter()
        .filter_map(|envelope| match &envelope.event {
            harutal_core::events::SessionEvent::UserMessage { .. } => Some(envelope.seq),
            _ => None,
        })
        .collect();
    for summary in live_summaries(session) {
        let user_sources: Vec<Seq> = summary
            .shadowed_seqs
            .iter()
            .copied()
            .filter(|seq| user_message_seqs.contains(seq))
            .collect();
        segs.push(TapeSegment {
            kind: TapeSegKind::Summary {
                seq: summary.seq,
                from: summary.block_range.from.as_u64(),
                to: summary.block_range.to.as_u64(),
                chars: summary.chars,
                user_sources,
            },
            weight: (summary.chars as f32).clamp(2_000.0, 40_000.0),
        });
    }
    let blocks: Vec<&BlockSummary> = session.block_summaries.values().collect();
    // Bound displayed individual block segments so huge sessions remain fast and legible.
    let tail_start = blocks.len().saturating_sub(36);
    if tail_start > 0 {
        let earlier = &blocks[..tail_start];
        let chars: u64 = earlier.iter().map(|b| b.chars).sum();
        let from = earlier.first().map_or(0, |b| b.block_id.as_u64());
        let to = earlier.last().map_or(0, |b| b.block_id.as_u64());
        segs.push(TapeSegment {
            kind: TapeSegKind::FoldedBlocks { from, to, chars },
            weight: (chars as f32).clamp(2_500.0, 40_000.0),
        });
    }
    let visible = &blocks[tail_start..];
    let recent_cutoff = visible.len().saturating_sub(2);
    for (i, b) in visible.iter().enumerate() {
        segs.push(TapeSegment {
            kind: TapeSegKind::Block {
                id: b.block_id,
                chars: b.chars,
                has_edit: edited_blocks.contains(&b.block_id.as_u64()),
                preview: b.preview.clone(),
                active_tail: i >= recent_cutoff,
            },
            weight: (b.chars as f32).clamp(600.0, 24_000.0),
        });
    }
    segs
}

/// Live compaction summaries in projected order, each owning one Context Tape segment.
fn live_summaries(session: &SessionViewModel) -> Vec<&UiCompactionSummary> {
    let mut summaries: Vec<&UiCompactionSummary> = session
        .projection
        .timeline
        .iter()
        .filter_map(|item| match item {
            UiTimelineItem::Compaction(card) => Some(card),
            _ => None,
        })
        .flat_map(|card| card.summaries.iter())
        .filter(|summary| summary.active)
        .collect();
    summaries.sort_by_key(|summary| (summary.anchor_seq, summary.seq));
    summaries
}

/// Hover card shown under one Context Tape segment.
struct SegmentTooltip {
    /// Tape rectangle the card hangs below.
    rect: Rect,
    /// Segment name (`block 14`, `[summary block 0–39]`, `Harness prompt`).
    title: String,
    /// Short right-aligned reference (`completed`, `summary`, `before block 0`).
    reference: String,
    /// Exact projected character count.
    chars_label: String,
    /// Preview or click hint.
    detail: String,
}

fn describe_segment(seg: &TapeSegment, prefixes: &[PrefixSection], rect: Rect) -> SegmentTooltip {
    let chars_label = |chars: u64| format!("{} chars (exact)", format_count(chars));
    match &seg.kind {
        TapeSegKind::Prefix(kind) => {
            let p = prefixes.iter().find(|p| p.kind == *kind);
            let chars = p.map_or(0, |p| p.chars as u64);
            SegmentTooltip {
                rect,
                title: kind.full_label().to_owned(),
                reference: "before block 0".to_owned(),
                chars_label: chars_label(chars),
                detail: "Click to toggle verbatim prompt".to_owned(),
            }
        }
        TapeSegKind::Summary {
            from,
            to,
            chars,
            user_sources,
            ..
        } => {
            let sources = if user_sources.is_empty() {
                "no shadowed user sources".to_owned()
            } else {
                let list: Vec<String> = user_sources.iter().map(|seq| seq.0.to_string()).collect();
                format!("shadowed user sources seq {}", list.join(", "))
            };
            SegmentTooltip {
                rect,
                title: format!("[summary block {from}–{to}]"),
                reference: "summary".to_owned(),
                chars_label: chars_label(*chars),
                detail: format!("{sources}; click to jump to this summary"),
            }
        }
        TapeSegKind::FoldedBlocks { from, to, chars } => SegmentTooltip {
            rect,
            title: format!("blocks {from}–{to}"),
            reference: "folded".to_owned(),
            chars_label: chars_label(*chars),
            detail: format!("Click to jump to block {from}"),
        },
        TapeSegKind::Block {
            id,
            chars,
            has_edit,
            preview,
            ..
        } => {
            let note = if *has_edit {
                format!("Edited files. {preview}")
            } else {
                preview.clone()
            };
            SegmentTooltip {
                rect,
                title: format!("block {}", id.as_u64()),
                reference: if *has_edit { "edit" } else { "completed" }.to_owned(),
                chars_label: chars_label(*chars),
                detail: note,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use harutal_core::events::{CompactionStatus, EventEnvelope, SessionEvent};
    use harutal_core::ids::{BlockRange, CompactionId, Seq, SessionId};
    use harutal_store::projection::UiTimelineItem;

    use super::*;
    use crate::view_model::SessionViewModel;

    fn ts() -> jiff::Timestamp {
        jiff::Timestamp::from_second(1_800_000_000).unwrap()
    }

    fn env(seq: u64, event: SessionEvent) -> EventEnvelope {
        EventEnvelope::new(Seq(seq), ts(), event)
    }

    fn compaction_id(seconds: u64) -> CompactionId {
        CompactionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, seconds, 0))
    }

    fn session_with_two_live_summaries() -> SessionViewModel {
        let first = compaction_id(10);
        let second = compaction_id(11);
        let events = [
            env(
                0,
                SessionEvent::CompactionStart {
                    compaction_id: first,
                    trigger: harutal_core::events::CompactionTrigger::Threshold,
                },
            ),
            env(
                1,
                SessionEvent::CompactionSummary {
                    compaction_id: first,
                    block_range: BlockRange::new(BlockId::new(0), BlockId::new(3)).unwrap(),
                    anchor_seq: Seq(1),
                    shadowed_seqs: vec![Seq(0)],
                    text: "first summary".to_owned(),
                    chars: 13,
                    chars_freed: Some(500),
                    model: None,
                },
            ),
            env(
                2,
                SessionEvent::CompactionEnd {
                    compaction_id: first,
                    status: CompactionStatus::Ok,
                },
            ),
            env(
                3,
                SessionEvent::CompactionStart {
                    compaction_id: second,
                    trigger: harutal_core::events::CompactionTrigger::ManualComplete,
                },
            ),
            env(
                4,
                SessionEvent::CompactionSummary {
                    compaction_id: second,
                    block_range: BlockRange::new(BlockId::new(7), BlockId::new(9)).unwrap(),
                    anchor_seq: Seq(4),
                    shadowed_seqs: vec![Seq(3)],
                    text: "second summary".to_owned(),
                    chars: 14,
                    chars_freed: Some(700),
                    model: None,
                },
            ),
            env(
                5,
                SessionEvent::CompactionEnd {
                    compaction_id: second,
                    status: CompactionStatus::Ok,
                },
            ),
        ];
        let session_id = SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1, 0));
        SessionViewModel::from_events(session_id, std::path::PathBuf::from("/workspace"), &events)
    }

    #[test]
    fn prefix_viewer_uses_a_tall_reading_window() {
        let text = "line of AGENTS.md guidance\n".repeat(400);
        let events = [env(
            0,
            SessionEvent::InstructionsSnapshot {
                sha256: harutal_core::ids::Sha256Digest::from_bytes(text.as_bytes()),
                files: vec![std::path::PathBuf::from("/workspace/AGENTS.md")],
                text,
            },
        )];
        let session_id = SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1, 0));
        let session = SessionViewModel::from_events(
            session_id,
            std::path::PathBuf::from("/workspace"),
            &events,
        );
        let mut state = ContextTapeState {
            open_prefix: Some(PrefixPromptKind::AgentsMd),
            ..ContextTapeState::default()
        };
        let mut harness = egui_kittest::Harness::builder()
            .with_context_setup(crate::app::install_system_fonts)
            .with_size(egui::vec2(1440.0, 900.0))
            .allow_missing_glyphs()
            .build_ui(|ui| {
                let theme = HarutalTheme::from_ctx_arc(ui.ctx());
                let _ = show_context_tape(
                    ui,
                    &mut state,
                    &theme,
                    &session,
                    None,
                    None,
                    "",
                    &[],
                    800.0,
                    16.0,
                );
            });
        harness.run();
        let theme = HarutalTheme::from_ctx_arc(&harness.ctx);
        let mut tallest_well: f32 = 0.0;
        for clipped in &harness.output().shapes {
            collect_rects(&clipped.shape, theme.code_bg, &mut tallest_well);
        }
        assert!(
            tallest_well >= 400.0,
            "the verbatim viewer should use half the window height, got {tallest_well} px"
        );
    }

    fn collect_rects(shape: &egui::epaint::Shape, fill: egui::Color32, tallest: &mut f32) {
        match shape {
            egui::epaint::Shape::Rect(rect) => {
                if rect.fill == fill {
                    *tallest = tallest.max(rect.rect.height());
                }
            }
            egui::epaint::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect_rects(shape, fill, tallest);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn hover_card_reports_exact_chars_only() {
        let session = session_with_two_live_summaries();
        let segments = build_segments(&[], &session, &BTreeSet::new());
        let summary = segments
            .iter()
            .find(|segment| matches!(segment.kind, TapeSegKind::Summary { .. }))
            .expect("a live summary segment");
        let tip = describe_segment(summary, &[], Rect::ZERO);
        assert_eq!(tip.title, "[summary block 0–3]");
        assert_eq!(tip.chars_label, "13 chars (exact)");
        assert!(!tip.chars_label.contains('≈'));

        let block = TapeSegment {
            kind: TapeSegKind::Block {
                id: BlockId(14),
                chars: 19_968,
                has_edit: false,
                preview: "edited src/lib.rs".to_owned(),
                active_tail: true,
            },
            weight: 19_968.0,
        };
        let tip = describe_segment(&block, &[], Rect::ZERO);
        assert_eq!(tip.chars_label, "19,968 chars (exact)");
        assert!(!tip.chars_label.contains("tokens"));
    }

    #[test]
    fn hovering_a_segment_paints_exact_chars_in_the_popover() {
        let session = session_with_two_live_summaries();
        let mut state = ContextTapeState::default();
        let mut harness = egui_kittest::Harness::builder()
            .with_context_setup(crate::app::install_system_fonts)
            .with_size(egui::vec2(900.0, 400.0))
            .allow_missing_glyphs()
            .build_ui(|ui| {
                let theme = HarutalTheme::from_ctx_arc(ui.ctx());
                let _ = show_context_tape(
                    ui,
                    &mut state,
                    &theme,
                    &session,
                    None,
                    None,
                    "",
                    &[],
                    800.0,
                    16.0,
                );
            });
        harness.run();
        let theme = HarutalTheme::from_ctx_arc(&harness.ctx);
        let mut track: Option<Rect> = None;
        for clipped in &harness.output().shapes {
            collect_track_rect(&clipped.shape, theme.code_bg, &mut track);
        }
        let track = track.expect("the context tape track is painted");
        // Unknown provider usage sizes the filled strip to the compact prefix segments only.
        let hover_x = track.left() + 6.0;
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(egui::pos2(
                hover_x,
                track.center().y,
            )));
        harness.step();
        harness.step();
        let painted = collect_painted_text(&harness.output().shapes);
        assert!(
            painted.contains("Harness prompt"),
            "hovering the first prefix segment shows its card: {painted}"
        );
        assert!(
            painted.contains("chars (exact)"),
            "hover card keeps the exact character count: {painted}"
        );
        assert!(
            !painted.contains('≈'),
            "hover card never renders approximate token counts: {painted}"
        );
    }

    fn collect_track_rect(
        shape: &egui::epaint::Shape,
        fill: egui::Color32,
        track: &mut Option<Rect>,
    ) {
        match shape {
            egui::epaint::Shape::Rect(rect) => {
                if rect.fill == fill && (rect.rect.height() - 18.0).abs() < 0.5 {
                    *track = Some(rect.rect);
                }
            }
            egui::epaint::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect_track_rect(shape, fill, track);
                }
            }
            _ => {}
        }
    }

    fn collect_painted_text(shapes: &[egui::epaint::ClippedShape]) -> String {
        fn walk(shape: &egui::epaint::Shape, out: &mut String) {
            match shape {
                egui::epaint::Shape::Text(text) => {
                    out.push_str(text.galley.text());
                    out.push('\n');
                }
                egui::epaint::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = String::new();
        for clipped in shapes {
            walk(&clipped.shape, &mut out);
        }
        out
    }

    fn context_meter_model() -> ContextMeterModel {
        use std::num::NonZeroU64;

        use harutal_core::compaction::{
            CacheUsage, CompactableAggregate, CompactionPolicy, ContextStats, ImageAggregate,
            SummaryAggregate,
        };

        let policy = CompactionPolicy::default();
        let window = NonZeroU64::new(1_000_000).unwrap();
        let output = NonZeroU64::new(128_000).unwrap();
        let w = window.get();
        let e = policy.effective_input_budget(window, output);
        ContextMeterModel::new(
            ContextStats {
                last_input_tokens: Some(276_592),
                last_cached_input_tokens: Some(276_044),
                session_cache: CacheUsage {
                    input_tokens: 1_500_000,
                    cached_input_tokens: 1_400_000,
                    requests: 4,
                },
                since_compaction_cache: CacheUsage {
                    input_tokens: 276_592,
                    cached_input_tokens: 276_044,
                    requests: 1,
                },
                protected_user_seq: None,
                context_window: window,
                output_limit_tokens: output,
                effective_input_tokens: e,
                reminder_ratio: policy.thresholds.reminder.as_ratio_of(w),
                hard_push_ratio: policy.thresholds.hard_push.as_ratio_of(w),
                enforce_ratio: policy.thresholds.enforce.as_ratio_of(w),
                complete_ratio: policy.thresholds.complete.as_ratio_of(w),
                tier_thresholds: Some(policy.thresholds.tier_thresholds(w, e)),
                images: ImageAggregate::default(),
                compactable: CompactableAggregate::default(),
                summaries: SummaryAggregate::default(),
                memory: None,
                user_sources: None,
                range: None,
                chars_freed: None,
            },
            policy,
            true,
            crate::context_meter::FullCompactionState::Idle,
        )
    }

    #[test]
    fn hovering_top_bar_readout_opens_the_progressive_context_card() {
        use egui_kittest::kittest::Queryable as _;

        use crate::paradox_tooltip::{ParadoxTooltipState, TooltipData};

        struct TipApp {
            tape: ContextTapeState,
            tips: ParadoxTooltipState,
            session: SessionViewModel,
            meter: ContextMeterModel,
        }

        fn tooltip_data(meter: &ContextMeterModel) -> TooltipData<'_> {
            let stats = &meter.stats;
            TooltipData {
                last_input_tokens: stats.last_input_tokens,
                last_cached_input_tokens: stats.last_cached_input_tokens,
                session_cache: stats.session_cache,
                since_compaction_cache: stats.since_compaction_cache,
                effective_input_tokens: stats.effective_input_tokens,
                context_window: stats.context_window.get(),
                output_limit_tokens: stats.output_limit_tokens.get(),
                policy: meter.policy,
                idle: meter.idle,
                full_compaction: meter.full_compaction.clone(),
                summaries_count: stats.summaries.count,
                summaries_chars: stats.summaries.chars,
                provider: Some("mock"),
                model: Some("mock-model"),
                model_display: Some("mock-model".to_owned()),
                reasoning: None,
                stateful_responses: false,
                response_state_mode: "stateless",
                detected_response_state: None,
                agents_md_files: Vec::new(),
                agents_md_chars: 0,
                workspace_path: None,
                session_count: 1,
                max_image_bytes: 0,
                max_images_per_message: 0,
                max_message_image_bytes: 0,
            }
        }

        let app = TipApp {
            tape: ContextTapeState::default(),
            tips: ParadoxTooltipState::default(),
            session: session_with_two_live_summaries(),
            meter: context_meter_model(),
        };
        let mut harness = egui_kittest::Harness::builder()
            .with_context_setup(crate::app::install_system_fonts)
            .with_size(egui::vec2(900.0, 600.0))
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, state: &mut TipApp| {
                    state.tips.begin_frame();
                    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
                    let _ = show_context_tape(
                        ui,
                        &mut state.tape,
                        &theme,
                        &state.session,
                        Some(&state.meter),
                        Some(&mut state.tips),
                        "",
                        &[],
                        800.0,
                        16.0,
                    );
                    let data = tooltip_data(&state.meter);
                    let _ = state.tips.show(ui.ctx(), &theme, &data);
                },
                app,
            );
        harness.step();

        let pump = |harness: &mut egui_kittest::Harness<'_, TipApp>,
                    done: &dyn Fn(&TipApp) -> bool| {
            for _ in 0..120 {
                harness.step();
                if done(harness.state()) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            panic!("condition not reached");
        };

        // The readout matches the legend items in height so the row reads as one typographic line.
        let legend_h = harness.get_by_label("Summary").rect().height();
        let readout_h = harness.get_by_label_contains("cache 93.3%").rect().height();
        assert!(
            (readout_h - legend_h).abs() < 0.5,
            "readout height {readout_h} must match the legend item height {legend_h}"
        );

        // Hovering a legend entry explains its tape segment (here the hatched `Summary` segments).
        harness.get_by_label("Summary").hover();
        pump(&mut harness, &|app| app.tips.is_open());
        harness.step();
        harness.step();
        let painted = collect_painted_text(&harness.output().shapes);
        assert!(
            painted.contains("Compaction summary") && painted.contains("Replaces"),
            "the Summary legend explains what the hatched segments are: {painted}"
        );

        // Leaving the legend dismisses the chain so the readout can open its own card.
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(egui::pos2(880.0, 580.0)));
        harness.step();
        for _ in 0..40 {
            harness.step();
            if !harness.state().tips.is_open() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert!(
            !harness.state().tips.is_open(),
            "leaving the legend dismisses its card"
        );

        // Hovering the top-bar `% cache` readout opens the Paradox Context card (Layer 1).
        harness.get_by_label_contains("cache 93.3%").hover();
        pump(&mut harness, &|app| app.tips.is_open());
        let painted = collect_painted_text(&harness.output().shapes);
        assert!(
            painted.contains("Cached prefix") && painted.contains("Live context available"),
            "the Context card shows live context numbers first: {painted}"
        );
        assert!(
            painted.contains("Instructions"),
            "the Context card carries the Context view instructions row: {painted}"
        );

        // Dwell locks Layer 1; hovering its dotted `Cached prefix` child link discloses the
        // cache detail layer (Layer 2) instead of dumping everything inline.
        pump(&mut harness, &|app| app.tips.is_locked(0));
        harness.get_by_label("276,044 (99.8%)").hover();
        pump(&mut harness, &|app| app.tips.depth() == 2);
        harness.step();
        harness.step();
        assert!(
            harness
                .query_by_label_contains("Session cumulative")
                .is_some(),
            "Layer 2 reports the session cumulative cache rate"
        );
        assert!(
            harness
                .query_by_label_contains("1,400,000 / 1,500,000 tokens (93.3%; 4 req)")
                .is_some(),
            "Layer 2 keeps the exact token-weighted cache counters"
        );
    }

    #[test]
    fn each_live_summary_owns_a_jumpable_tape_segment() {
        let session = session_with_two_live_summaries();
        assert_eq!(live_summaries(&session).len(), 2);
        let segments = build_segments(&[], &session, &BTreeSet::new());
        let summaries: Vec<(Seq, u64, u64, u64)> = segments
            .iter()
            .filter_map(|segment| match segment.kind {
                TapeSegKind::Summary {
                    seq,
                    from,
                    to,
                    chars,
                    ..
                } => Some((seq, from, to, chars)),
                _ => None,
            })
            .collect();
        assert_eq!(summaries, vec![(Seq(1), 0, 3, 13), (Seq(4), 7, 9, 14)]);
        assert!(
            session
                .projection
                .timeline
                .iter()
                .any(|item| matches!(item, UiTimelineItem::Compaction(_)))
        );
    }
}
