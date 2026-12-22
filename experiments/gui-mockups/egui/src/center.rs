//! Center column: top bar + theme control, tab strip, virtualized transcript,
//! and the sticky composer.

use std::sync::Arc;

use egui::scroll_area::ScrollBarVisibility;
use egui::{
    pos2, vec2, Align, Align2, CornerRadius, CursorIcon, FontId, Galley, Layout, Margin, Rect,
    ScrollArea, Sense, Stroke, TextEdit, Ui, UiBuilder,
};
use egui_commonmark::{CommonMarkCache, CommonMarkViewer};
use egui_phosphor::regular as ph;

use crate::app::{AppState, Block, MeasureKey};
use crate::scene::{Scene, ThemeDef};
use crate::theme::{layout_text, mix, paint_box, with_alpha};
use crate::widgets::{clickable, hover_t, text_at};

const COL_W: f32 = 760.0;
const TOPBAR_H: f32 = 48.0;
const TABS_H: f32 = 32.0;
const COMPOSER_H: f32 = 116.0;
const COMPOSER_MARGIN: f32 = 16.0;
const USER_WRAP_W: f32 = 448.0;
const TRANSCRIPT_TOP_PAD: f32 = 14.0;

/// Width of the centered reading column: 760 px wherever the center column is wide
/// enough (1600x1000 and wider), otherwise it shrinks with the center column (minus
/// 16 px side gutters) so the transcript, table and composer never overflow.
pub fn column_width(center_width: f32) -> f32 {
    COL_W.min((center_width - 32.0).max(200.0))
}

pub fn draw(ui: &mut Ui, state: &mut AppState, theme: &ThemeDef, rect: Rect) {
    let painter = ui.painter().clone();
    painter.rect_filled(rect, CornerRadius::ZERO, theme.palette.bg);

    let topbar_rect = Rect::from_min_size(rect.min, vec2(rect.width(), TOPBAR_H));
    let tabs_rect = Rect::from_min_size(
        pos2(rect.left(), rect.top() + TOPBAR_H),
        vec2(rect.width(), TABS_H),
    );
    let col_w = column_width(rect.width());
    let col_left = rect.left() + (rect.width() - col_w) * 0.5;
    let card_rect = Rect::from_min_size(
        pos2(col_left, rect.bottom() - COMPOSER_MARGIN - COMPOSER_H),
        vec2(col_w, COMPOSER_H),
    );
    let transcript_rect = Rect::from_min_max(
        pos2(rect.left(), tabs_rect.bottom()),
        pos2(rect.right(), card_rect.top() - 2.0),
    );

    if draw_topbar(ui, &state.scene, theme, topbar_rect) {
        state.cycle_theme();
    }
    draw_tabstrip(ui, theme, tabs_rect);
    draw_transcript(ui, state, theme, transcript_rect);

    // Soft fade at the bottom of the transcript so scrolled content dissolves into
    // the composer instead of being hard-cut at the viewport edge.
    let fade_h = 28.0;
    let steps = 20;
    for i in 0..steps {
        let t = (i as f32 + 0.5) / steps as f32;
        let alpha = ((t * t * 0.92 + 0.08 * t) * 255.0) as u8;
        let y = transcript_rect.bottom() - fade_h + fade_h * (i as f32 / steps as f32);
        ui.painter().rect_filled(
            Rect::from_min_size(
                pos2(transcript_rect.left(), y),
                vec2(transcript_rect.width(), fade_h / steps as f32 + 0.6),
            ),
            CornerRadius::ZERO,
            with_alpha(theme.palette.bg, alpha),
        );
    }

    draw_composer(ui, &state.scene, theme, card_rect, &mut state.composer_text);
}

// ---------------------------------------------------------------------------
// Top bar
// ---------------------------------------------------------------------------

fn draw_topbar(ui: &mut Ui, scene: &Scene, theme: &ThemeDef, rect: Rect) -> bool {
    let painter = ui.painter().clone();
    let p = &theme.palette;
    let wc = theme.is_wagecage();
    painter.rect_filled(rect, CornerRadius::ZERO, p.bg);
    let rule_h = if wc { 2.0 } else { 1.0 };
    painter.rect_filled(
        Rect::from_min_size(
            pos2(rect.left(), rect.bottom() - rule_h),
            vec2(rect.width(), rule_h),
        ),
        CornerRadius::ZERO,
        if wc { p.border } else { p.border_subtle },
    );

    let cy = rect.center().y - 0.5;
    let tb = &scene.topbar;
    let pill_font = if wc {
        theme.font_label(10.5)
    } else {
        theme.font_medium(11.5)
    };
    let tracking = if wc { 0.6 } else { 0.0 };
    let pill_h = 24.0;

    // ---- theme control (right) -------------------------------------------
    let short = match theme.id.as_str() {
        "wagecage-dark" => "WAGE Dark",
        "wagecage-light" => "WAGE Light",
        _ => "DSH Dark",
    };
    let toggle_content = format!("{}  {}", ph::PALETTE, short);
    let toggle_g = layout_text(
        ui,
        &toggle_content,
        pill_font.clone(),
        p.text_secondary,
        f32::INFINITY,
        0,
        tracking,
    );
    let kbd_font = theme.font_mono_med(10.0);
    let kbd = layout_text(ui, "T", kbd_font, p.text_muted, f32::INFINITY, 0, 0.0);
    let toggle_w = 10.0 + toggle_g.size().x + 8.0 + kbd.size().x + 12.0 + 10.0;
    let btn = Rect::from_min_size(
        pos2(rect.right() - 14.0 - toggle_w, cy - 13.0),
        vec2(toggle_w, 26.0),
    );

    // ---- left content: breadcrumb + pills, dropped gracefully when narrow ----
    let avail_right = btn.left() - 8.0;

    let title_font = if wc {
        theme.font_label_semi(13.0)
    } else {
        theme.font_medium(13.5)
    };
    let title_track = if wc { 0.3 } else { 0.0 };
    let title_w = layout_text(
        ui,
        &scene.session_title,
        title_font.clone(),
        p.text,
        f32::INFINITY,
        0,
        title_track,
    )
    .size()
    .x;
    let ws_font = theme.font_regular(12.5);
    let ws_w = layout_text(
        ui,
        &tb.workspace,
        ws_font.clone(),
        p.text_muted,
        f32::INFINITY,
        0,
        0.0,
    )
    .size()
    .x;
    let caret_g = layout_text(
        ui,
        ph::CARET_RIGHT,
        theme.icon_font(10.0),
        p.text_faint,
        f32::INFINITY,
        0,
        0.0,
    );
    let crumb_w = ws_w + 5.0 + caret_g.size().x + 5.0 + title_w;
    let crumb_used_w = crumb_w + 16.0;
    let title_used_w = title_w + 14.0;

    let mode_text = format!("{}  {}", ph::LIGHTNING, theme.label_case(&tb.mode));
    let mode_g = layout_text(
        ui,
        &mode_text,
        pill_font.clone(),
        p.text_secondary,
        f32::INFINITY,
        0,
        tracking,
    );
    let mode_w = mode_g.size().x + 20.0;

    let badges: Vec<(Arc<Galley>, f32)> = tb
        .badges
        .iter()
        .map(|badge| {
            let content = format!("{}  {}", ph::SPARKLE, theme.label_case(badge));
            let g = layout_text(
                ui,
                &content,
                pill_font.clone(),
                p.text_secondary,
                f32::INFINITY,
                0,
                tracking,
            );
            let w = g.size().x + 20.0;
            (g, w)
        })
        .collect();

    let sub_text = if wc {
        theme.label_case(&tb.subagents)
    } else {
        tb.subagents.clone()
    };
    let sub_font = if wc {
        theme.font_mono(10.5)
    } else {
        theme.font_regular(11.5)
    };
    let sub_track = if wc { 0.2 } else { 0.0 };
    let sub_g = layout_text(
        ui,
        &sub_text,
        sub_font,
        p.text_secondary,
        f32::INFINITY,
        0,
        sub_track,
    );
    let sub_w = 13.0 + 6.0 + sub_g.size().x + 2.0;

    // Everything as in the reference layout first, then drop the least important
    // pieces until the row fits: workspace crumb -> subagents -> badges -> mode pill.
    let mut use_crumb = true;
    let mut show_subagents = true;
    let mut show_badges = vec![true; badges.len()];
    let mut show_mode = true;
    let total = |use_crumb: bool, show_sub: bool, badges_on: &[bool], show_mode: bool| -> f32 {
        let mut t = if use_crumb {
            crumb_used_w
        } else {
            title_used_w
        };
        if show_mode {
            t += mode_w + 8.0;
        }
        for (i, (_, w)) in badges.iter().enumerate() {
            if badges_on.get(i).copied().unwrap_or(false) {
                t += w + 8.0;
            }
        }
        if show_sub {
            t += sub_w;
        }
        t
    };
    let avail_w = (avail_right - rect.left() - 20.0).max(0.0);
    let mut guard = 0;
    while total(use_crumb, show_subagents, &show_badges, show_mode) > avail_w && guard < 16 {
        guard += 1;
        if use_crumb {
            use_crumb = false;
        } else if show_subagents {
            show_subagents = false;
        } else if let Some(slot) = show_badges.iter_mut().rev().find(|b| **b) {
            *slot = false;
        } else if show_mode {
            show_mode = false;
        } else {
            break;
        }
    }

    let mut x = rect.left() + 20.0;
    if use_crumb {
        let r = text_at(
            &painter,
            pos2(x, cy),
            Align2::LEFT_CENTER,
            &tb.workspace,
            ws_font,
            p.text_muted,
            0.0,
        );
        x = r.right() + 5.0;
        let r = text_at(
            &painter,
            pos2(x, cy),
            Align2::LEFT_CENTER,
            ph::CARET_RIGHT,
            theme.icon_font(10.0),
            p.text_faint,
            0.0,
        );
        x = r.right() + 5.0;
        let r = text_at(
            &painter,
            pos2(x, cy),
            Align2::LEFT_CENTER,
            &scene.session_title,
            title_font,
            p.text,
            title_track,
        );
        x = r.right() + 16.0;
    } else {
        let r = text_at(
            &painter,
            pos2(x, cy),
            Align2::LEFT_CENTER,
            &scene.session_title,
            title_font,
            p.text,
            title_track,
        );
        x = r.right() + 14.0;
    }

    if show_mode {
        let pill = Rect::from_min_size(pos2(x, cy - 12.0), vec2(mode_w, pill_h));
        paint_box(
            &painter,
            pill,
            if wc { CornerRadius::ZERO } else { theme.pill() },
            if wc { p.bg_surface3 } else { p.bg_surface },
            Some(Stroke::new(
                if wc { theme.border_px() } else { 1.0 },
                p.border_subtle,
            )),
            None,
        );
        painter.galley(
            pill.center() - mode_g.size() * 0.5,
            mode_g,
            p.text_secondary,
        );
        x = pill.right() + 8.0;
    }

    for (i, (g, w)) in badges.into_iter().enumerate() {
        if !show_badges.get(i).copied().unwrap_or(false) {
            continue;
        }
        let pill = Rect::from_min_size(pos2(x, cy - 12.0), vec2(w, pill_h));
        if wc {
            paint_box(
                &painter,
                pill,
                CornerRadius::ZERO,
                p.accent,
                Some(Stroke::new(theme.border_px(), p.border)),
                None,
            );
            painter.galley(pill.center() - g.size() * 0.5, g, p.on_accent);
        } else {
            paint_box(
                &painter,
                pill,
                theme.pill(),
                p.accent_soft,
                Some(Stroke::new(1.0, with_alpha(p.accent, 110))),
                None,
            );
            painter.galley(pill.center() - g.size() * 0.5, g, p.accent_hover);
        }
        x = pill.right() + 8.0;
    }

    if show_subagents {
        x += 2.0;
        let r = text_at(
            &painter,
            pos2(x, cy),
            Align2::LEFT_CENTER,
            ph::USERS,
            theme.icon_font(13.0),
            if wc { p.accent_hover } else { p.success },
            0.0,
        );
        text_at(
            &painter,
            pos2(r.right() + 6.0, cy),
            Align2::LEFT_CENTER,
            &sub_text,
            if wc {
                theme.font_mono(10.5)
            } else {
                theme.font_regular(11.5)
            },
            p.text_secondary,
            if wc { 0.2 } else { 0.0 },
        );
    }

    // ---- theme toggle button ---------------------------------------------
    let resp = clickable(ui, btn, "theme-toggle");
    let ht = hover_t(ui.ctx(), resp.id, resp.hovered());
    if wc {
        paint_box(
            &painter,
            btn,
            CornerRadius::ZERO,
            mix(p.bg, p.bg_surface3, ht),
            Some(Stroke::new(
                theme.border_px(),
                mix(p.border_subtle, p.accent, ht),
            )),
            None,
        );
    } else {
        paint_box(
            &painter,
            btn,
            theme.radius(theme.radii.sm),
            mix(p.bg, p.bg_surface2, ht),
            Some(Stroke::new(1.0, mix(p.border_subtle, p.border_strong, ht))),
            None,
        );
    }
    painter.galley(
        pos2(btn.left() + 10.0, btn.center().y - toggle_g.size().y * 0.5),
        toggle_g,
        mix(p.text_secondary, p.text, ht),
    );
    let kbd_rect = Rect::from_min_size(
        pos2(
            btn.right() - 10.0 - kbd.size().x - 12.0,
            btn.center().y - 8.0,
        ),
        vec2(kbd.size().x + 12.0, 16.0),
    );
    paint_box(
        &painter,
        kbd_rect,
        if wc {
            CornerRadius::ZERO
        } else {
            CornerRadius::same(4)
        },
        if wc { p.bg_surface3 } else { p.bg_surface2 },
        Some(Stroke::new(
            if wc { 2.0 } else { 1.0 },
            if wc { p.border_subtle } else { p.border },
        )),
        None,
    );
    painter.galley(kbd_rect.center() - kbd.size() * 0.5, kbd, p.text_muted);

    let resp = resp.on_hover_text(
        "Theme: click or press T to cycle  DSH Dark -> WAGECAGE Dark -> WAGECAGE Light",
    );
    resp.clicked()
}

// ---------------------------------------------------------------------------
// Tab strip (Chat / Trajectory / Context / Fleet) — presentational chrome from
// the DSH reference; not part of scene.json.
// ---------------------------------------------------------------------------

fn draw_tabstrip(ui: &mut Ui, theme: &ThemeDef, rect: Rect) {
    let painter = ui.painter().clone();
    let p = &theme.palette;
    let wc = theme.is_wagecage();
    painter.rect_filled(rect, CornerRadius::ZERO, p.bg);
    let rule_h = if wc { 2.0 } else { 1.0 };
    painter.rect_filled(
        Rect::from_min_size(
            pos2(rect.left(), rect.bottom() - rule_h),
            vec2(rect.width(), rule_h),
        ),
        CornerRadius::ZERO,
        if wc { p.border } else { p.border_subtle },
    );
    let cy = rect.center().y - 1.0;
    let mut x = rect.left() + 20.0;
    for (i, tab) in ["Chat", "Trajectory", "Context", "Fleet"]
        .iter()
        .enumerate()
    {
        let active = i == 0;
        let label = theme.label_case(tab);
        let font = if wc {
            theme.font_label(10.5)
        } else {
            theme.font_medium(12.0)
        };
        let tracking = if wc { 0.7 } else { 0.0 };
        let g = layout_text(ui, &label, font, p.text, f32::INFINITY, 0, tracking);
        let tab_rect = Rect::from_min_size(pos2(x, cy - 11.0), vec2(g.size().x + 18.0, 22.0));
        let resp = clickable(ui, tab_rect, ("view-tab", i));
        let ht = hover_t(ui.ctx(), resp.id, resp.hovered());
        let color = if wc {
            let fill = if active {
                p.accent
            } else {
                mix(p.bg, p.bg_surface2, ht)
            };
            let border = if active {
                p.border
            } else {
                mix(p.border_subtle, p.border, ht)
            };
            paint_box(
                &painter,
                tab_rect,
                CornerRadius::ZERO,
                fill,
                Some(Stroke::new(theme.border_px(), border)),
                None,
            );
            if active {
                p.on_accent
            } else {
                mix(p.text_muted, p.text, ht)
            }
        } else {
            if active {
                paint_box(
                    &painter,
                    tab_rect,
                    theme.radius(7),
                    p.bg_surface2,
                    Some(Stroke::new(1.0, p.border_subtle)),
                    None,
                );
                p.text
            } else {
                if ht > 0.0 {
                    paint_box(
                        &painter,
                        tab_rect,
                        theme.radius(7),
                        mix(p.bg, p.bg_surface, ht),
                        None,
                        None,
                    );
                }
                mix(p.text_muted, p.text, ht)
            }
        };
        if ht > 0.0 && wc && active {
            // keep active blue stable; no hover change
        }
        painter.galley(tab_rect.center() - g.size() * 0.5, g, color);
        x = tab_rect.right() + 6.0;
    }

    // Right-hand chrome icons (non-functional).
    for (k, icon) in [ph::DOTS_THREE, ph::LIST].into_iter().enumerate() {
        let c = pos2(rect.right() - 22.0 - k as f32 * 26.0, cy);
        let r = Rect::from_center_size(c, vec2(24.0, 24.0));
        let resp = ui.interact(r, ui.scope_id().with(("chrome-icon", k)), Sense::click());
        let ht = hover_t(ui.ctx(), resp.id, resp.hovered());
        if ht > 0.0 {
            paint_box(
                &painter,
                r,
                if wc {
                    CornerRadius::ZERO
                } else {
                    theme.radius(6)
                },
                mix(p.bg, p.bg_hover, ht),
                None,
                None,
            );
        }
        if resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        text_at(
            &painter,
            c,
            Align2::CENTER_CENTER,
            icon,
            theme.icon_font(15.0),
            mix(p.text_muted, p.text, ht),
            0.0,
        );
    }
}

// ---------------------------------------------------------------------------
// Transcript (virtualized per markdown block)
// ---------------------------------------------------------------------------

struct TranscriptPlan {
    col_w: f32,
    col_x: f32,
    md_w: f32,
    md_pad_x: f32,
    md_pad_y: f32,
    user_galley: Arc<Galley>,
    user_bubble_w: f32,
    user_bubble_h: f32,
    status_y: f32,
    md_top: f32,
    block_ys: Vec<f32>,
    md_bottom: f32,
    total_h: f32,
}

fn plan_transcript(
    ui: &Ui,
    state: &AppState,
    theme: &ThemeDef,
    rect: Rect,
    col_w: f32,
) -> TranscriptPlan {
    let wc = theme.is_wagecage();
    let p = &theme.palette;
    let col_x = ((rect.width() - col_w) * 0.5).max(0.0);
    let body_font = theme.font_regular(13.5);
    let pad_x = 14.0;
    // The bubble never grows past the reading column on narrow windows.
    let user_wrap = USER_WRAP_W.min((col_w - pad_x * 2.0 - 12.0).max(120.0));
    let user_galley = layout_text(
        ui,
        &state.scene.user.text,
        body_font,
        p.text,
        user_wrap,
        0,
        0.0,
    );

    let pad_y = if wc { 12.0 } else { 10.0 };
    let user_bubble_w = (user_galley.size().x + pad_x * 2.0).min(user_wrap + pad_x * 2.0);
    let user_bubble_h = user_galley.size().y + pad_y * 2.0;

    // Bubble + meta row (copy/time) + breathing gap, then "Completed ..." row.
    let meta_h = 18.0;
    let user_block_h = user_bubble_h + 4.0 + meta_h;
    let gap_after_user = 20.0;
    let status_h = 22.0;
    let gap_after_status = if wc { 12.0 } else { 8.0 };
    let status_y = TRANSCRIPT_TOP_PAD + user_block_h + gap_after_user;
    let md_top = status_y + status_h + gap_after_status;

    let md_pad_x = if wc { 18.0 } else { 0.0 };
    let md_pad_y = if wc { 16.0 } else { 0.0 };
    let md_w = col_w - md_pad_x * 2.0;
    let gap_between_blocks = if wc { 12.0 } else { 10.0 };

    let heights = &state.transcript.heights;
    let mut block_ys = Vec::with_capacity(heights.len());
    let mut y = md_top + md_pad_y;
    for (i, h) in heights.iter().enumerate() {
        // A little extra air before section headings.
        if i > 0
            && state.transcript.blocks.get(i).map(|b| b.kind)
                == Some(crate::app::BlockKind::Heading)
        {
            y += 4.0;
        }
        block_ys.push(y);
        y += *h + gap_between_blocks;
    }
    let md_bottom = if heights.is_empty() {
        md_top + md_pad_y * 2.0
    } else {
        y - gap_between_blocks + md_pad_y
    };
    let total_h = md_bottom + 24.0;

    TranscriptPlan {
        col_w,
        col_x,
        md_w,
        md_pad_x,
        md_pad_y,
        user_galley,
        user_bubble_w,
        user_bubble_h,
        status_y,
        md_top,
        block_ys,
        md_bottom,
        total_h,
    }
}

/// Headings are rendered with our own bold/condensed fonts because egui_commonmark
/// (like egui itself) has no synthetic bold weight: **strong** only brightens color.
/// Returns (text, font, tracking, color).
fn heading_layout(theme: &ThemeDef, source: &str) -> (String, FontId, f32, egui::Color32) {
    let level = source.chars().take_while(|c| *c == '#').count().clamp(1, 4);
    let text = source[level..].trim().to_owned();
    if theme.is_wagecage() {
        let size = match level {
            1 => 19.0,
            2 => 16.5,
            3 => 15.0,
            _ => 14.0,
        };
        (
            text.to_uppercase(),
            theme.font_label(size),
            0.5,
            theme.palette.text,
        )
    } else {
        let size = match level {
            1 => 20.0,
            2 => 17.5,
            3 => 15.5,
            _ => 14.5,
        };
        (text, theme.font_bold(size), 0.0, theme.palette.text)
    }
}

/// One-time (per width/theme) measurement pass: renders every markdown block into
/// an offscreen scratch Ui of the exact content width and records each height.
fn measure_blocks(
    ui: &mut Ui,
    theme: &ThemeDef,
    blocks: &[Block],
    md_w: f32,
    cache: &mut CommonMarkCache,
) -> Vec<f32> {
    let mut scratch = ui.new_child(
        UiBuilder::new()
            .max_rect(Rect::from_min_size(
                pos2(-20000.0, -20000.0),
                vec2(md_w, 100000.0),
            ))
            .layout(Layout::top_down(Align::Min)),
    );
    scratch.set_clip_rect(Rect::NOTHING);
    scratch.spacing_mut().item_spacing = vec2(0.0, 0.0);
    let mut style = theme.build_style();
    theme.markdown_style(&mut style);
    scratch.set_style(style);
    let mut heights = Vec::with_capacity(blocks.len());
    for block in blocks {
        if block.kind == crate::app::BlockKind::Heading {
            let (text, font, track, color) = heading_layout(theme, &block.source);
            let g = layout_text(ui, &text, font, color, md_w, 0, track);
            heights.push(g.size().y.max(1.0) + 2.0);
            continue;
        }
        if block.kind == crate::app::BlockKind::Table {
            if let Some(table) = crate::table::build(ui, theme, &block.source, md_w) {
                heights.push(table.total_h + 2.0);
                continue;
            }
        }
        let inner = scratch.scope(|ui| {
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            CommonMarkViewer::new().show(ui, cache, &block.source);
        });
        heights.push(inner.response.rect.height().max(1.0) + 2.0);
    }
    heights
}

fn draw_transcript(ui: &mut Ui, state: &mut AppState, theme: &ThemeDef, rect: Rect) {
    let wc = theme.is_wagecage();
    let p = theme.palette.clone();
    let theme = theme.clone();
    let scene_user = state.scene.user.clone();
    let scene_elapsed = state.scene.assistant.elapsed.clone();
    let anim_t = state.anim_t;

    // Content width inside the WC bordered assistant panel, derived from the actual
    // center column width so resizing the window re-flows (and re-measures) the
    // markdown blocks, table and user bubble.
    let col_w = column_width(rect.width());
    let md_pad_x = if wc { 18.0 } else { 0.0 };
    let md_w = col_w - md_pad_x * 2.0;
    let key = MeasureKey {
        md_width_bits: md_w.to_bits(),
        theme_id: theme.id.clone(),
    };
    if state.transcript.measured_key.as_ref() != Some(&key)
        || state.transcript.heights.len() != state.transcript.blocks.len()
    {
        let heights = measure_blocks(
            ui,
            &theme,
            &state.transcript.blocks,
            md_w,
            &mut state.transcript.cache,
        );
        state.transcript.heights = heights;
        state.transcript.measured_key = Some(key);
    }

    let plan = plan_transcript(ui, state, &theme, rect, col_w);

    let mut tui = ui.new_child(
        UiBuilder::new()
            .max_rect(rect)
            .layout(Layout::top_down(Align::Min)),
    );
    tui.set_clip_rect(ui.clip_rect().intersect(rect));
    tui.spacing_mut().item_spacing = vec2(0.0, 0.0);

    let mut cache = std::mem::take(&mut state.transcript.cache);
    let blocks = &state.transcript.blocks;
    let heights = &state.transcript.heights;
    let plan_ref = &plan;
    let p = &p;

    let _out = ScrollArea::vertical()
        .id_salt("transcript")
        .auto_shrink([false, false])
        .scroll_bar_visibility(ScrollBarVisibility::AlwaysVisible)
        .show_viewport(&mut tui, |ui, viewport| {
            ui.set_height(plan_ref.total_h);
            let top = ui.max_rect().top();
            let col_left = ui.max_rect().left() + plan_ref.col_x;
            let painter = ui.painter().clone();
            let vis_min = viewport.min.y - 140.0;
            let vis_max = viewport.max.y + 140.0;

            // WAGECAGE: the assistant answer lives inside a square, hard-bordered panel.
            if wc {
                let panel = Rect::from_min_max(
                    pos2(col_left, top + plan_ref.md_top),
                    pos2(col_left + plan_ref.col_w, top + plan_ref.md_bottom),
                );
                paint_box(
                    &painter,
                    panel,
                    CornerRadius::ZERO,
                    p.bg_surface,
                    Some(Stroke::new(theme.border_px(), p.border)),
                    Some((vec2(4.0, 4.0), p.shadow)),
                );
            }

            // ---- user message ------------------------------------------------
            let user_top = TRANSCRIPT_TOP_PAD;
            let user_bottom = user_top + plan_ref.user_bubble_h + 4.0 + 18.0;
            if user_top < vis_max && user_bottom > vis_min {
                let bx = col_left + plan_ref.col_w - plan_ref.user_bubble_w;
                let bubble = Rect::from_min_size(
                    pos2(bx, top + user_top),
                    vec2(plan_ref.user_bubble_w, plan_ref.user_bubble_h),
                );
                if wc {
                    paint_box(
                        &painter,
                        bubble,
                        CornerRadius::ZERO,
                        p.bg_user_bubble,
                        Some(Stroke::new(theme.border_px(), p.border_strong)),
                        Some((vec2(4.0, 4.0), p.shadow)),
                    );
                } else {
                    paint_box(
                        &painter,
                        bubble,
                        theme.radius(theme.radii.lg),
                        p.bg_user_bubble,
                        None,
                        None,
                    );
                }
                let tx = bx + 14.0;
                let ty = top + user_top + if wc { 12.0 } else { 10.0 };
                painter.galley(pos2(tx, ty), plan_ref.user_galley.clone(), p.text);

                // Meta row: time + copy affordance, right aligned under the bubble.
                let meta_cy = bubble.bottom() + 4.0 + 9.0;
                let time_g = layout_text(
                    ui,
                    &scene_user.time,
                    theme.font_mono(10.5),
                    p.text_faint,
                    f32::INFINITY,
                    0,
                    0.0,
                );
                let time_x = bubble.right() - time_g.size().x;
                painter.galley(
                    pos2(time_x, meta_cy - time_g.size().y * 0.5),
                    time_g,
                    p.text_faint,
                );
                text_at(
                    &painter,
                    pos2(time_x - 13.0, meta_cy),
                    Align2::CENTER_CENTER,
                    ph::COPY,
                    theme.icon_font(12.0),
                    p.text_faint,
                    0.0,
                );
            }

            // ---- status row ("Completed in 1m 36s") -------------------------
            if plan_ref.status_y < vis_max && plan_ref.status_y + 22.0 > vis_min {
                let sy = top + plan_ref.status_y + 11.0;
                text_at(
                    &painter,
                    pos2(col_left + 2.0, sy),
                    Align2::CENTER_CENTER,
                    ph::CHECK_CIRCLE,
                    theme.icon_font(14.0),
                    p.success,
                    0.0,
                );
                let elapsed = if wc {
                    theme.label_case(&scene_elapsed)
                } else {
                    scene_elapsed.clone()
                };
                let r = text_at(
                    &painter,
                    pos2(col_left + 22.0, sy),
                    Align2::LEFT_CENTER,
                    &elapsed,
                    if wc {
                        theme.font_label(11.0)
                    } else {
                        theme.font_regular(12.0)
                    },
                    p.text_muted,
                    if wc { 0.6 } else { 0.0 },
                );
                text_at(
                    &painter,
                    pos2(r.right() + 6.0, sy),
                    Align2::CENTER_CENTER,
                    ph::CARET_DOWN,
                    theme.icon_font(9.0),
                    p.text_faint,
                    0.0,
                );
                // Pulsing "live" dot: the scene visibly changes every frame while animating.
                let pulse = 0.5 + 0.5 * (anim_t * 3.2).sin();
                painter.circle_filled(
                    pos2(r.right() + 26.0, sy),
                    1.8 + 0.8 * pulse,
                    with_alpha(p.success, (80.0 + 130.0 * pulse) as u8),
                );
            }

            // ---- assistant markdown blocks (only visible blocks are laid out) --
            for (i, block) in blocks.iter().enumerate() {
                let by = plan_ref.block_ys[i];
                let h = heights[i];
                if by + h < vis_min || by > vis_max {
                    continue;
                }
                let item = Rect::from_min_size(
                    pos2(col_left + plan_ref.md_pad_x, top + by),
                    vec2(plan_ref.md_w, h),
                );
                if block.kind == crate::app::BlockKind::Heading {
                    let (text, font, track, color) = heading_layout(&theme, &block.source);
                    let g = layout_text(ui, &text, font, color, plan_ref.md_w, 0, track);
                    painter.galley(item.min, g, color);
                    continue;
                }
                if block.kind == crate::app::BlockKind::Table {
                    if let Some(table) =
                        crate::table::build(ui, &theme, &block.source, plan_ref.md_w)
                    {
                        crate::table::draw(&painter, &theme, &table, item);
                        continue;
                    }
                }
                let mut child = ui.new_child(
                    UiBuilder::new()
                        .max_rect(item)
                        .layout(Layout::top_down(Align::Min)),
                );
                child.set_clip_rect(ui.clip_rect().intersect(item.expand2(vec2(2.0, 2.0))));
                let mut style: egui::Style = (**ui.style()).clone();
                theme.markdown_style(&mut style);
                child.set_style(style);
                child.spacing_mut().item_spacing = vec2(0.0, 0.0);
                CommonMarkViewer::new().show(&mut child, &mut cache, &block.source);
            }
        });
    state.transcript.cache = cache;
}

// ---------------------------------------------------------------------------
// Composer
// ---------------------------------------------------------------------------

fn draw_composer(
    ui: &mut Ui,
    scene: &Scene,
    theme: &ThemeDef,
    card: Rect,
    composer_text: &mut String,
) {
    let painter = ui.painter().clone();
    let p = &theme.palette;
    let wc = theme.is_wagecage();
    let c = &scene.composer;

    let input_id = ui.scope_id().with("composer-input");
    let focused = ui.ctx().memory(|m| m.has_focus(input_id));

    // Card surface.
    if wc {
        paint_box(
            &painter,
            card,
            CornerRadius::ZERO,
            p.bg_composer,
            Some(Stroke::new(
                theme.border_px(),
                if focused { p.accent } else { p.border_strong },
            )),
            Some((vec2(4.0, 4.0), p.shadow)),
        );
    } else {
        paint_box(
            &painter,
            card,
            theme.radius(theme.radii.lg),
            p.bg_composer,
            Some(Stroke::new(
                1.0,
                if focused {
                    mix(p.border, p.accent, 0.6)
                } else {
                    p.border
                },
            )),
            None,
        );
    }

    // ---- text input -------------------------------------------------------
    let edit_rect = Rect::from_min_size(
        pos2(card.left() + 18.0, card.top() + 13.0),
        vec2(card.width() - 36.0, 42.0),
    );
    let mut te_ui = ui.new_child(
        UiBuilder::new()
            .max_rect(edit_rect)
            .layout(Layout::top_down(Align::Min)),
    );
    te_ui.set_clip_rect(ui.clip_rect().intersect(edit_rect));
    te_ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
    let body_font: FontId = theme.font_regular(13.5);
    let hint = egui::RichText::new(c.placeholder.clone())
        .color(p.text_faint)
        .font(body_font.clone());
    let _ = te_ui.add(
        TextEdit::multiline(composer_text)
            .id(input_id)
            .hint_text(hint)
            .frame(egui::Frame::NONE)
            .desired_rows(1)
            .desired_width(f32::INFINITY)
            .margin(Margin::ZERO)
            .font(body_font)
            .text_color(p.text),
    );

    // ---- control row ------------------------------------------------------
    let cy = card.bottom() - 28.0;

    // Plus button.
    let plus_rect = Rect::from_center_size(pos2(card.left() + 30.0, cy), vec2(28.0, 28.0));
    let plus_resp = clickable(ui, plus_rect, "composer-plus");
    let ht = hover_t(ui.ctx(), plus_resp.id, plus_resp.hovered());
    if wc {
        paint_box(
            &painter,
            plus_rect,
            CornerRadius::ZERO,
            mix(p.bg_surface, p.bg_active, ht),
            Some(Stroke::new(
                theme.border_px(),
                mix(p.border_subtle, p.accent, ht),
            )),
            None,
        );
    } else {
        paint_box(
            &painter,
            plus_rect,
            theme.radius(theme.radii.pill),
            mix(p.bg_composer, p.bg_surface3, ht),
            None,
            None,
        );
    }
    text_at(
        &painter,
        plus_rect.center(),
        Align2::CENTER_CENTER,
        ph::PLUS,
        theme.icon_font(15.0),
        mix(p.text_muted, p.text, ht),
        0.0,
    );

    // Permission chip: shield + "Full access" + caret.
    let perm_label = theme.label_case(&c.permission);
    let content = format!("{}  {}  {}", ph::SHIELD_CHECK, perm_label, ph::CARET_DOWN);
    let perm_font = if wc {
        theme.font_label(10.5)
    } else {
        theme.font_regular(12.0)
    };
    let perm_track = if wc { 0.6 } else { 0.0 };
    let g = layout_text(
        ui,
        &content,
        perm_font,
        p.text_secondary,
        f32::INFINITY,
        0,
        perm_track,
    );
    let perm_rect = Rect::from_center_size(
        pos2(plus_rect.right() + 6.0 + (g.size().x + 16.0) * 0.5, cy),
        vec2(g.size().x + 16.0, 28.0),
    );
    let perm_resp = clickable(ui, perm_rect, "composer-permission");
    let ht = hover_t(ui.ctx(), perm_resp.id, perm_resp.hovered());
    if ht > 0.0 {
        paint_box(
            &painter,
            perm_rect,
            if wc {
                CornerRadius::ZERO
            } else {
                theme.radius(theme.radii.sm)
            },
            mix(p.bg_composer, p.bg_surface3, ht),
            None,
            None,
        );
    }
    painter.galley(
        perm_rect.center() - g.size() * 0.5,
        g,
        mix(p.text_muted, p.text_secondary, ht),
    );

    // ---- right cluster (right to left) -----------------------------------
    // Send button.
    let send_size = 30.0;
    let send_rect = Rect::from_center_size(
        pos2(card.right() - 16.0 - send_size * 0.5, cy),
        vec2(send_size, send_size),
    );
    let send_resp = clickable(ui, send_rect, "composer-send");
    let ht_send = hover_t(ui.ctx(), send_resp.id, send_resp.hovered());
    let has_text = !composer_text.trim().is_empty();
    if wc {
        paint_box(
            &painter,
            send_rect,
            CornerRadius::ZERO,
            mix(p.accent, p.accent_hover, ht_send),
            Some(Stroke::new(theme.border_px(), p.border)),
            Some((vec2(3.0, 3.0), p.shadow)),
        );
        text_at(
            &painter,
            send_rect.center(),
            Align2::CENTER_CENTER,
            ph::ARROW_UP,
            theme.icon_font(15.0),
            p.on_accent,
            0.0,
        );
    } else {
        let base = if has_text {
            p.accent
        } else {
            mix(p.bg_composer, p.accent, 0.78)
        };
        painter.circle_filled(
            send_rect.center(),
            send_size * 0.5,
            mix(base, p.accent_hover, ht_send),
        );
        text_at(
            &painter,
            send_rect.center(),
            Align2::CENTER_CENTER,
            ph::ARROW_UP,
            theme.icon_font(16.0),
            p.on_accent,
            0.0,
        );
    }
    let mut right_x = send_rect.left() - 10.0;
    // Right-cluster items are dropped right-to-left when the composer gets narrow,
    // so the model selector / speed / meter never collide with the permission chip.
    let left_limit = perm_rect.right() + 8.0;

    // Model selector (ghost button).
    let model_content = format!("{}  {}  {}", ph::SPARKLE, c.model, ph::CARET_DOWN);
    let model_font = if wc {
        theme.font_mono(10.5)
    } else {
        theme.font_regular(12.0)
    };
    let model_g = layout_text(
        ui,
        &model_content,
        model_font,
        p.text_secondary,
        f32::INFINITY,
        0,
        0.0,
    );
    let model_rect = Rect::from_min_size(
        pos2(right_x - model_g.size().x - 16.0, cy - 14.0),
        vec2(model_g.size().x + 16.0, 28.0),
    );
    if model_rect.left() >= left_limit {
        let model_resp = clickable(ui, model_rect, "composer-model");
        let ht_m = hover_t(ui.ctx(), model_resp.id, model_resp.hovered());
        if ht_m > 0.0 {
            paint_box(
                &painter,
                model_rect,
                if wc {
                    CornerRadius::ZERO
                } else {
                    theme.radius(theme.radii.sm)
                },
                mix(p.bg_composer, p.bg_surface3, ht_m),
                None,
                None,
            );
        }
        painter.galley(
            model_rect.center() - model_g.size() * 0.5,
            model_g,
            mix(p.text_muted, p.text, ht_m),
        );
        right_x = model_rect.left() - 8.0;
    }

    // Speed ("0.28x").
    if wc {
        let g = layout_text(
            ui,
            &c.speed,
            theme.font_mono(10.0),
            p.text_secondary,
            f32::INFINITY,
            0,
            0.0,
        );
        let tag = Rect::from_center_size(
            pos2(right_x - (g.size().x + 14.0) * 0.5, cy),
            vec2(g.size().x + 14.0, 22.0),
        );
        if tag.left() >= left_limit {
            paint_box(
                &painter,
                tag,
                CornerRadius::ZERO,
                p.bg_surface3,
                Some(Stroke::new(2.0, p.border_subtle)),
                None,
            );
            painter.galley(tag.center() - g.size() * 0.5, g, p.text_secondary);
            right_x = tag.left() - 10.0;
        }
    } else {
        let g = layout_text(
            ui,
            &c.speed,
            theme.font_mono(10.5),
            p.text_muted,
            f32::INFINITY,
            0,
            0.0,
        );
        let pos = pos2(right_x - g.size().x, cy - g.size().y * 0.5);
        if pos.x >= left_limit {
            painter.galley(pos, g, p.text_muted);
            right_x = pos.x - 12.0;
        }
    }

    // Context meter pill: ring + "0% / 0%".
    let meter_font = theme.font_mono(10.0);
    let meter_text = layout_text(
        ui,
        &c.meter,
        meter_font,
        p.text_secondary,
        f32::INFINITY,
        0,
        0.0,
    );
    let ring_size = 11.0;
    let meter_w = 8.0 + ring_size + 6.0 + meter_text.size().x + 9.0;
    let meter = Rect::from_min_size(pos2(right_x - meter_w, cy - 12.0), vec2(meter_w, 24.0));
    if meter.left() < left_limit {
        return;
    }
    if wc {
        paint_box(
            &painter,
            meter,
            CornerRadius::ZERO,
            p.bg_surface3,
            Some(Stroke::new(2.0, p.border_subtle)),
            None,
        );
    } else {
        paint_box(
            &painter,
            meter,
            theme.pill(),
            p.bg_surface,
            Some(Stroke::new(1.0, p.border_subtle)),
            None,
        );
    }
    let ring_c = pos2(meter.left() + 8.0 + ring_size * 0.5, cy);
    if wc {
        // Square ring to keep the editorial language.
        painter.rect_stroke(
            Rect::from_center_size(ring_c, vec2(ring_size - 2.0, ring_size - 2.0)),
            CornerRadius::ZERO,
            Stroke::new(1.5, p.text_muted),
            egui::StrokeKind::Inside,
        );
    } else {
        painter.circle_stroke(
            ring_c,
            ring_size * 0.5 - 1.0,
            Stroke::new(1.5, p.border_strong),
        );
    }
    painter.galley(
        pos2(
            meter.left() + 8.0 + ring_size + 6.0,
            cy - meter_text.size().y * 0.5,
        ),
        meter_text,
        p.text_secondary,
    );
}
