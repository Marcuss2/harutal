//! Interactive Context Tape (`Pillar D`) sitting directly below the session top bar.
//!
//! Renders hidden-by-default prefix prompt segments (`Harness`, `AGENTS.md`, `System`) before
//! `block 0`, followed by exact projected summary and block segments with hover inspection,
//! click-to-jump, and Shift-click range selection.

use std::collections::BTreeSet;

use egui::{Color32, CornerRadius, Margin, Pos2, Rect, RichText, ScrollArea, Sense, Stroke, Ui};
use egui_phosphor::regular as icon;
use harutal_core::ids::BlockId;

use crate::context_meter::{ContextMeterModel, format_count, percent_text};
use crate::inspector::SessionFileChange;
use crate::os_theme::{CORNER_RADIUS_PX, HarutalTheme, mix_color};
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
    /// Open the full Context view (for exact metrics and compaction controls).
    OpenContextView,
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
    Summary {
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

/// Renders the Context Tape bar directly below the session top bar.
#[expect(
    clippy::too_many_arguments,
    reason = "Passes real projection, meter, configured system prompt, and file-change edit markers without wrapper structs."
)]
pub fn show_context_tape(
    ui: &mut Ui,
    state: &mut ContextTapeState,
    theme: &HarutalTheme,
    session: &SessionViewModel,
    meter: Option<&ContextMeterModel>,
    configured_system_prompt: &str,
    changes: &[SessionFileChange],
    max_width: f32,
    min_pad: f32,
) -> Vec<ContextTapeAction> {
    let mut actions = Vec::new();
    let prefixes = extract_prefix_sections(session, configured_system_prompt);
    let edited_blocks: BTreeSet<u64> = changes
        .iter()
        .flat_map(|c| {
            c.blocks
                .iter()
                .filter_map(|b| b.block_id.map(BlockId::as_u64))
        })
        .collect();
    let segments = build_segments(&prefixes, session, &edited_blocks);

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

                // Legend & exact right-side usage button.
                egui::Sides::new().spacing(8.0).shrink_left().show(
                    ui,
                    |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            for p in &prefixes {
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
                                )
                                .on_hover_text(format!(
                                    "{} ({} chars) — click to toggle verbatim view",
                                    p.kind.full_label(),
                                    format_count(p.chars as u64)
                                ));
                                if btn.clicked() {
                                    state.open_prefix = if active { None } else { Some(p.kind) };
                                    state.clear_selection();
                                }
                            }
                            legend_swatch(ui, theme, "Summary", summary_col);
                            legend_swatch(ui, theme, "Cached", cached_col);
                            legend_swatch(ui, theme, "Recent", uncached_col);
                        });
                    },
                    |ui| {
                        let readout = meter.map_or_else(
                            || "Context".to_owned(),
                            |m| {
                                let pct = percent_text(&m.stats);
                                if let Some(rate) = crate::context_meter::cache_hit_percent_text(
                                    &m.stats.session_cache,
                                ) {
                                    format!("{pct}  cache {rate}")
                                } else {
                                    pct
                                }
                            },
                        );
                        if ui
                            .add(
                                theme
                                    .quiet_button(readout, false)
                                    .min_size(egui::vec2(0.0, 22.0)),
                            )
                            .on_hover_text("Open full Context view and compaction controls")
                            .clicked()
                        {
                            actions.push(ContextTapeAction::OpenContextView);
                        }
                    },
                );

                // Horizontal Context Tape bar (18 px).
                let track_w = ui.available_width().max(120.0);
                let (track_rect, _) =
                    ui.allocate_exact_size(egui::vec2(track_w, 18.0), Sense::hover());
                let painter = ui.painter();
                let radius = CornerRadius::same(CORNER_RADIUS_PX);
                painter.rect_filled(track_rect, radius, theme.code_bg);

                let total_weight = segments.iter().map(|s| s.weight).sum::<f32>().max(1.0);
                let mut x = track_rect.left();
                let mut hovered_info: Option<(Rect, String, String, String, String)> = None;

                let used_fraction = meter
                    .and_then(|m| {
                        let w = m.stats.context_window.get();
                        let used = m.stats.last_input_tokens?;
                        Some((used as f32 / w.max(1) as f32).clamp(0.05, 1.0))
                    })
                    .unwrap_or(0.65);
                let fill_w = (track_w * used_fraction).max(track_w.min(220.0));

                for (idx, seg) in segments.iter().enumerate() {
                    let raw_w = (seg.weight / total_weight) * fill_w;
                    let min_w = match seg.kind {
                        TapeSegKind::Prefix(_) => 14.0,
                        TapeSegKind::Summary { .. } => 18.0,
                        TapeSegKind::Block { .. } => 8.0,
                    };
                    let seg_w = raw_w.max(min_w).min((track_rect.right() - x).max(0.0));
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
                        TapeSegKind::Summary { .. } => (summary_col, false),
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

                    // Diagonal hatch stripe cue for compacted summaries.
                    if matches!(seg.kind, TapeSegKind::Summary { .. }) {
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
                        hovered_info = Some(describe_segment(seg, &prefixes, seg_rect));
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
                            TapeSegKind::Summary { .. } => {
                                state.open_prefix = None;
                                actions.push(ContextTapeAction::OpenContextView);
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
                if let Some((seg_rect, title, ref_label, size_label, detail)) = hovered_info {
                    let pop_pos = Pos2::new(
                        (seg_rect.left()).min((ui.ctx().content_rect().right() - 310.0).max(8.0)),
                        seg_rect.bottom() + 6.0,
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
                                                RichText::new(title)
                                                    .monospace()
                                                    .strong()
                                                    .small()
                                                    .color(theme.fg),
                                            );
                                        },
                                        |ui| {
                                            ui.label(
                                                RichText::new(ref_label)
                                                    .monospace()
                                                    .small()
                                                    .color(theme.fg_muted),
                                            );
                                        },
                                    );
                                    ui.label(
                                        RichText::new(size_label)
                                            .monospace()
                                            .small()
                                            .color(theme.fg_sec),
                                    );
                                    if !detail.is_empty() {
                                        ui.label(
                                            RichText::new(detail).small().color(theme.fg_muted),
                                        );
                                    }
                                });
                        });
                }

                // Expandable verbatim prefix viewer (hidden by default).
                if let Some(open_kind) = state.open_prefix
                    && let Some(section) = prefixes.iter().find(|p| p.kind == open_kind)
                {
                    render_prefix_viewer(ui, state, theme, &prefixes, section, &mut actions);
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

fn legend_swatch(ui: &mut Ui, theme: &HarutalTheme, label: &str, color: Color32) {
    let font = egui::FontId::proportional(theme.meta_px());
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, theme.fg_muted);
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(galley.size().x + 17.0, 20.0), Sense::hover());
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
                    ScrollArea::vertical()
                        .id_salt(("harutal_prefix_viewer", active.kind as u8))
                        .max_height(210.0)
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
                            .add(theme.secondary_button("Context & compact"))
                            .clicked()
                        {
                            state.clear_selection();
                            actions.push(ContextTapeAction::OpenContextView);
                        }
                        if ui.add(theme.secondary_button("Stage recall")).clicked() {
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
    if session.projection.context.summaries.count > 0 {
        let chars = session.projection.context.summaries.chars;
        segs.push(TapeSegment {
            kind: TapeSegKind::Summary {
                from: 0,
                to: 0,
                chars,
            },
            weight: (chars as f32).clamp(2_000.0, 40_000.0),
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
            kind: TapeSegKind::Summary { from, to, chars },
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

fn describe_segment(
    seg: &TapeSegment,
    prefixes: &[PrefixSection],
    rect: Rect,
) -> (Rect, String, String, String, String) {
    match &seg.kind {
        TapeSegKind::Prefix(kind) => {
            let p = prefixes.iter().find(|p| p.kind == *kind);
            let chars = p.map_or(0, |p| p.chars as u64);
            (
                rect,
                kind.full_label().to_owned(),
                "before block 0".to_owned(),
                format!("{} chars (exact)", format_count(chars)),
                "Click to toggle verbatim prompt".to_owned(),
            )
        }
        TapeSegKind::Summary { from, to, chars } => (
            rect,
            if from == to && *from == 0 {
                "Compacted summary".to_owned()
            } else {
                format!("blocks {from}–{to}")
            },
            "summary".to_owned(),
            format!("{} chars (exact)", format_count(*chars)),
            "Click to open full Context view".to_owned(),
        ),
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
            (
                rect,
                format!("block {}", id.as_u64()),
                if *has_edit { "edit" } else { "completed" }.to_owned(),
                format!("{} chars (exact)", format_count(*chars)),
                note,
            )
        }
    }
}
