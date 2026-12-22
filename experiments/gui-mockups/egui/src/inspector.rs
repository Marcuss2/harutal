//! Right inspector: tab strip, Tasks header/meta, wrapping filter tags, empty
//! state + New task, and the agent-tree cards.

use egui::{pos2, vec2, Align2, CornerRadius, Rect, Stroke, Ui};
use egui_phosphor::regular as ph;

use crate::app::AppState;
use crate::scene::ThemeDef;
use crate::theme::{layout_text, mix, over, paint_box, with_alpha};
use crate::widgets::{clickable, hover_t, text_at, wrapped_at};

const TABS_H: f32 = 42.0;
const PAD_X: f32 = 14.0;
const BODY_DESC: &str = "Starting with ADR 0002 — Native GUI framework. Details are in ADR 0002 and rust-gui-frameworks.md.";

pub fn draw(ui: &mut Ui, state: &mut AppState, theme: &ThemeDef, rect: Rect) {
    let painter = ui.painter().clone();
    let p = &theme.palette;
    let wc = theme.is_wagecage();
    let scene = &state.scene;
    let active_tab = state.active_tab;
    let active_filter = state.active_filter;
    let mut next_tab: Option<usize> = None;
    let mut next_filter: Option<usize> = None;

    painter.rect_filled(rect, CornerRadius::ZERO, theme.inspector_bg());
    // Left edge rule separating the center column from the inspector.
    if wc {
        painter.rect_filled(
            Rect::from_min_size(pos2(rect.left(), rect.top()), vec2(2.0, rect.height())),
            CornerRadius::ZERO,
            p.border,
        );
    } else {
        painter.rect_filled(
            Rect::from_min_size(pos2(rect.left(), rect.top()), vec2(1.0, rect.height())),
            CornerRadius::ZERO,
            p.border_subtle,
        );
    }

    let left = rect.left() + PAD_X;
    let right = rect.right() - PAD_X;

    // ---- tab strip --------------------------------------------------------
    let tabs_rect = Rect::from_min_size(
        pos2(rect.left() + 4.0, rect.top()),
        vec2(rect.width() - 4.0, TABS_H),
    );
    let rule_h = if wc { 2.0 } else { 1.0 };
    painter.rect_filled(
        Rect::from_min_size(
            pos2(rect.left(), tabs_rect.bottom() - rule_h),
            vec2(rect.width(), rule_h),
        ),
        CornerRadius::ZERO,
        if wc { p.border } else { p.border_subtle },
    );
    let tab_cy = tabs_rect.center().y;
    // Responsive tab strip: full labels + panel controls at the 390 px inspector;
    // on narrower rails (window < ~1440 px) labels tighten and the decorative panel
    // controls are hidden so all four tabs plus "+" still fit; below 290 px the type
    // shrinks once more and any remaining tabs clip rather than overlap.
    let rw = rect.width();
    let (tab_size, tab_pad, tab_track, plus_w, controls_on, tab_gap) = if rw >= 389.0 {
        (
            if wc { 9.0 } else { 10.0 },
            if wc { 3.0 } else { 3.5 },
            if wc { 0.2 } else { 0.0 },
            18.0,
            true,
            2.0,
        )
    } else if rw >= 290.0 {
        (
            if wc { 8.0 } else { 8.4 },
            2.0,
            if wc { 0.1 } else { 0.0 },
            16.0,
            false,
            1.0,
        )
    } else {
        (if wc { 7.0 } else { 7.2 }, 1.5, 0.0, 14.0, false, 1.0)
    };
    let tab_font = if wc {
        theme.font_label(tab_size)
    } else {
        theme.font_medium(tab_size)
    };
    // Reserve space for "+" and two panel controls on the right.
    let controls_w = if controls_on {
        22.0 * 2.0 + 2.0 + 2.0
    } else {
        0.0
    };
    let mut x = left + 2.0;
    let tabs_limit = right - controls_w - plus_w - 4.0;
    for (i, tab) in scene.inspector.tabs.iter().enumerate() {
        let active = i == active_tab;
        let label = theme.label_case(&tab.label);
        let g = layout_text(
            ui,
            &label,
            tab_font.clone(),
            p.text,
            f32::INFINITY,
            0,
            tab_track,
        );
        let w = g.size().x + tab_pad * 2.0;
        if x + w > tabs_limit {
            // No room: stop drawing further tabs rather than overlapping the controls.
            break;
        }
        let tab_rect = Rect::from_min_size(pos2(x, tab_cy - 11.0), vec2(w, 22.0));
        let resp = clickable(ui, tab_rect, ("inspector-tab", i));
        let ht = hover_t(ui.ctx(), resp.id, resp.hovered());
        let color = if wc {
            let fill = if active {
                p.accent
            } else {
                mix(p.bg, p.bg_surface3, ht)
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
        } else if active {
            paint_box(
                &painter,
                tab_rect,
                theme.radius(6),
                p.bg_surface2,
                Some(Stroke::new(1.0, p.border)),
                None,
            );
            p.text
        } else {
            if ht > 0.0 {
                paint_box(
                    &painter,
                    tab_rect,
                    theme.radius(6),
                    mix(p.bg, p.bg_surface, ht),
                    None,
                    None,
                );
            }
            mix(p.text_muted, p.text, ht)
        };
        painter.galley(tab_rect.center() - g.size() * 0.5, g, color);
        if resp.clicked() {
            next_tab = Some(i);
        }
        x += w + tab_gap;
    }

    // "+" add-tab button.
    let plus_rect = Rect::from_center_size(
        pos2(tabs_limit + plus_w * 0.5 + 2.0, tab_cy),
        vec2(20.0, 20.0),
    );
    let plus_resp = clickable(ui, plus_rect, "inspector-tab-plus");
    let ht = hover_t(ui.ctx(), plus_resp.id, plus_resp.hovered());
    if ht > 0.0 {
        paint_box(
            &painter,
            plus_rect,
            if wc {
                CornerRadius::ZERO
            } else {
                theme.radius(5)
            },
            mix(p.bg, p.bg_surface3, ht),
            None,
            None,
        );
    }
    text_at(
        &painter,
        plus_rect.center(),
        Align2::CENTER_CENTER,
        ph::PLUS,
        theme.icon_font(12.0),
        mix(p.text_muted, p.text, ht),
        0.0,
    );

    // Panel controls (two small icon buttons); hidden on compact rail widths.
    if controls_on {
        for (k, icon) in [ph::SQUARES_FOUR, ph::SIDEBAR_SIMPLE]
            .into_iter()
            .enumerate()
        {
            let c = pos2(right - 11.0 - k as f32 * 24.0, tab_cy);
            let r = Rect::from_center_size(c, vec2(22.0, 22.0));
            let resp = clickable(ui, r, ("inspector-control", k));
            let ht = hover_t(ui.ctx(), resp.id, resp.hovered());
            if ht > 0.0 {
                paint_box(
                    &painter,
                    r,
                    if wc {
                        CornerRadius::ZERO
                    } else {
                        theme.radius(5)
                    },
                    mix(p.bg, p.bg_surface3, ht),
                    None,
                    None,
                );
            }
            text_at(
                &painter,
                c,
                Align2::CENTER_CENTER,
                icon,
                theme.icon_font(14.0),
                mix(p.text_muted, p.text, ht),
                0.0,
            );
        }
    }

    // ---- header: title + meta --------------------------------------------
    let mut y = tabs_rect.bottom() + 10.0;
    let inner_w = (rect.width() - 28.0).max(60.0);
    let header_text = if wc {
        theme.label_case(&scene.inspector.title)
    } else {
        scene.inspector.title.clone()
    };
    let header_font = if wc {
        theme.font_label(13.0)
    } else {
        theme.font_medium(13.5)
    };
    // Single row, ellipsized at the rail's inner width instead of overhanging.
    let header_g = layout_text(
        ui,
        &header_text,
        header_font,
        p.text,
        inner_w,
        1,
        if wc { 0.4 } else { 0.0 },
    );
    painter.galley(pos2(left, y), header_g, p.text);
    y += 22.0;

    // Meta row: "Team task board  10 members · 0 tasks" on the left, "9 subagents"
    // on the right. The member/task detail is dropped first when the rail narrows
    // so the two groups never collide; the subagent count stays right-aligned.
    let meta = &scene.inspector.meta;
    let (meta_a, meta_b) = meta.split_once("  ").unwrap_or((meta.as_str(), ""));
    let meta_font = if wc {
        theme.font_mono(9.8)
    } else {
        theme.font_regular(10.8)
    };
    let meta_track = if wc { 0.2 } else { 0.0 };
    let a = if wc {
        theme.label_case(meta_a)
    } else {
        meta_a.to_owned()
    };
    let b = if wc {
        theme.label_case(meta_b)
    } else {
        meta_b.to_owned()
    };
    let sub = if wc {
        theme.label_case(&scene.inspector.subagents)
    } else {
        scene.inspector.subagents.clone()
    };
    let sub_g = layout_text(
        ui,
        &sub,
        meta_font.clone(),
        p.text_muted,
        f32::INFINITY,
        0,
        meta_track,
    );
    let sub_w = sub_g.size().x;
    let a_w = layout_text(
        ui,
        &a,
        meta_font.clone(),
        p.text_secondary,
        f32::INFINITY,
        0,
        meta_track,
    )
    .size()
    .x;
    let b_w = if b.is_empty() {
        0.0
    } else {
        layout_text(
            ui,
            &b,
            meta_font.clone(),
            p.text_faint,
            f32::INFINITY,
            0,
            meta_track,
        )
        .size()
        .x
    };
    let icon_w = 12.5;
    let right_block = sub_w + 7.0 + icon_w;
    let left_limit = right - right_block - 10.0;
    let show_b = !b.is_empty() && (left + icon_w + 5.0 + a_w + 8.0 + b_w) <= left_limit;
    let icon_r = text_at(
        &painter,
        pos2(left + 1.0, y + 8.0),
        Align2::CENTER_CENTER,
        ph::LIST_CHECKS,
        theme.icon_font(icon_w),
        p.text_muted,
        0.0,
    );
    text_at(
        &painter,
        pos2(icon_r.right() + 5.0, y + 8.0),
        Align2::LEFT_CENTER,
        &a,
        meta_font.clone(),
        p.text_secondary,
        meta_track,
    );
    if show_b {
        text_at(
            &painter,
            pos2(icon_r.right() + 5.0 + a_w + 8.0, y + 8.0),
            Align2::LEFT_CENTER,
            &b,
            meta_font.clone(),
            p.text_faint,
            meta_track,
        );
    }
    // Right side: 9 subagents.
    painter.galley(
        pos2(right - sub_w, y + 8.0 - sub_g.size().y * 0.5),
        sub_g,
        p.text_muted,
    );
    text_at(
        &painter,
        pos2(right - sub_w - 7.0, y + 8.0),
        Align2::CENTER_CENTER,
        ph::USERS,
        theme.icon_font(icon_w),
        p.text_muted,
        0.0,
    );
    y += 24.0;

    // ---- wrapping filter tags --------------------------------------------
    let chip_h = 22.0;
    let chip_gap_x = 5.0;
    let chip_gap_y = 5.0;
    let chip_font = if wc {
        theme.font_mono_med(9.5)
    } else {
        theme.font_mono(10.0)
    };
    let chip_track = if wc { 0.3 } else { 0.0 };
    let mut cx = left;
    let mut cy = y;
    for (i, filter) in scene.inspector.filters.iter().enumerate() {
        let active = i == active_filter;
        let label = if wc {
            filter.to_uppercase()
        } else {
            filter.clone()
        };
        let g = layout_text(
            ui,
            &label,
            chip_font.clone(),
            p.text,
            f32::INFINITY,
            0,
            chip_track,
        );
        let w = g.size().x + 14.0;
        if cx + w > right + 0.5 && cx > left {
            cx = left;
            cy += chip_h + chip_gap_y;
        }
        let chip = Rect::from_min_size(pos2(cx, cy), vec2(w, chip_h));
        let resp = clickable(ui, chip, ("filter-chip", i));
        let ht = hover_t(ui.ctx(), resp.id, resp.hovered());
        let color = if wc {
            if active {
                paint_box(
                    &painter,
                    chip,
                    CornerRadius::ZERO,
                    p.accent,
                    Some(Stroke::new(theme.border_px(), p.border)),
                    None,
                );
                p.on_accent
            } else {
                paint_box(
                    &painter,
                    chip,
                    CornerRadius::ZERO,
                    mix(p.bg_surface3, p.bg_active, ht),
                    Some(Stroke::new(
                        theme.border_px(),
                        mix(p.border_subtle, p.border, ht),
                    )),
                    None,
                );
                mix(p.text_secondary, p.text, ht)
            }
        } else if active {
            paint_box(
                &painter,
                chip,
                theme.radius(6),
                p.bg_surface3,
                Some(Stroke::new(1.0, p.border)),
                None,
            );
            p.text
        } else {
            paint_box(
                &painter,
                chip,
                theme.radius(6),
                mix(p.bg_surface, p.bg_hover, ht),
                Some(Stroke::new(1.0, mix(p.border_subtle, p.border, ht))),
                None,
            );
            mix(p.text_muted, p.text_secondary, ht)
        };
        painter.galley(chip.center() - g.size() * 0.5, g, color);
        if resp.clicked() {
            next_filter = Some(i);
        }
        cx += w + chip_gap_x;
    }
    y = cy + chip_h + 14.0;

    // ---- empty state + New task ------------------------------------------
    text_at(
        &painter,
        pos2(left + 1.0, y),
        Align2::LEFT_TOP,
        &scene.inspector.empty,
        theme.font_regular(12.0),
        p.text_muted,
        0.0,
    );
    y += 22.0;

    // "+ New task" button.
    let new_task_label = scene
        .inspector
        .new_task
        .strip_prefix("+ ")
        .unwrap_or(&scene.inspector.new_task);
    let nt_text = format!(
        "{}  {}",
        ph::PLUS,
        if wc {
            theme.label_case(new_task_label)
        } else {
            new_task_label.to_owned()
        }
    );
    let nt_font = if wc {
        theme.font_label(10.5)
    } else {
        theme.font_medium(11.5)
    };
    let nt_track = if wc { 0.6 } else { 0.0 };
    let nt_g = layout_text(
        ui,
        &nt_text,
        nt_font,
        p.text_secondary,
        f32::INFINITY,
        0,
        nt_track,
    );
    let nt_rect = Rect::from_min_size(pos2(left, y), vec2(nt_g.size().x + 22.0, 28.0));
    let nt_resp = clickable(ui, nt_rect, "new-task");
    let ht = hover_t(ui.ctx(), nt_resp.id, nt_resp.hovered());
    if wc {
        paint_box(
            &painter,
            nt_rect,
            CornerRadius::ZERO,
            mix(p.bg_surface3, p.accent, ht),
            Some(Stroke::new(theme.border_px(), p.border_strong)),
            Some((vec2(3.0, 3.0), p.shadow)),
        );
        painter.galley(
            nt_rect.center() - nt_g.size() * 0.5,
            nt_g,
            mix(p.text, p.on_accent, ht),
        );
    } else {
        paint_box(
            &painter,
            nt_rect,
            theme.radius(theme.radii.sm),
            mix(p.bg_surface, p.bg_surface2, ht),
            Some(Stroke::new(1.0, mix(p.border_subtle, p.border, ht))),
            None,
        );
        painter.galley(
            nt_rect.center() - nt_g.size() * 0.5,
            nt_g,
            mix(p.text_secondary, p.text, ht),
        );
    }
    let content_top = nt_rect.bottom();

    if let Some(i) = next_filter {
        state.active_filter = i;
    }
    // ---- body -------------------------------------------------------------
    if active_tab != 0 {
        // Only the Tasks tab is populated in this static mockup.
        let body = Rect::from_min_max(pos2(left, content_top), pos2(right, rect.bottom() - 16.0));
        let msg = "Static mockup: only the Tasks tab is populated.";
        let g = layout_text(
            ui,
            msg,
            theme.font_regular(12.0),
            p.text_muted,
            inner_w,
            0,
            0.0,
        );
        painter.galley(
            pos2(body.center().x - g.size().x * 0.5, body.top() + 120.0),
            g,
            p.text_muted,
        );
        let hint = if wc {
            "SELECT TASKS TO RETURN"
        } else {
            "Select Tasks to return"
        };
        let g2 = layout_text(
            ui,
            hint,
            if wc {
                theme.font_label(10.0)
            } else {
                theme.font_mono(10.0)
            },
            p.text_faint,
            inner_w,
            0,
            if wc { 0.7 } else { 0.0 },
        );
        painter.galley(
            pos2(body.center().x - g2.size().x * 0.5, body.top() + 146.0),
            g2,
            p.text_faint,
        );
        if let Some(i) = next_tab {
            state.active_tab = i;
        }
        return;
    }

    draw_tree(
        ui,
        theme,
        scene,
        rect,
        left,
        right,
        content_top,
        state.anim_t,
    );
    if let Some(i) = next_tab {
        state.active_tab = i;
    }
}

fn dashed_vline(painter: &egui::Painter, x: f32, y0: f32, y1: f32, stroke: Stroke) {
    let dash = 4.0;
    let gap = 3.5;
    let mut y = y0;
    while y < y1 {
        let y_end = (y + dash).min(y1);
        painter.line_segment([pos2(x, y), pos2(x, y_end)], stroke);
        y += dash + gap;
    }
}

fn draw_tree(
    ui: &mut Ui,
    theme: &ThemeDef,
    scene: &crate::scene::Scene,
    rect: Rect,
    _left: f32,
    _right: f32,
    content_top: f32,
    anim_t: f32,
) {
    let painter = ui.painter().clone();
    let p = &theme.palette;
    let wc = theme.is_wagecage();

    // Main card geometry adapts to the rail width: the description excerpt wraps to
    // the inner width (max 3 rows) and the card grows/shrinks with it, so narrow
    // inspectors never overlap the divider/footer.
    let main_w = (rect.width() - 38.0).max(120.0);
    let inner_w = main_w - 28.0;
    let desc_galley = layout_text(
        ui,
        BODY_DESC,
        theme.font_regular(11.5),
        p.text_muted,
        inner_w,
        3,
        0.0,
    );
    let desc_top_off = 82.0;
    let desc_h = desc_galley.size().y;
    let divider_off = desc_top_off + desc_h + 12.0;
    let footer_off = divider_off + 20.0;
    let main_h = footer_off + 20.0;

    // Total tree height, used for vertical placement in the empty inspector space.
    let connector_1 = 20.0;
    let waiting_h = 22.0;
    let connector_2 = 4.0;
    let child_h = 64.0;
    let gap_expand = 8.0;
    let expand_h = 26.0;
    let tree_h = main_h + connector_1 + waiting_h + connector_2 + child_h + gap_expand + expand_h;

    let avail = (rect.bottom() - 18.0 - content_top - tree_h).max(0.0);
    let tree_top = content_top + avail * 0.36;

    let main_rect = Rect::from_min_size(pos2(rect.left() + 26.0, tree_top), vec2(main_w, main_h));
    let main_resp = clickable(ui, main_rect, "main-agent-card");
    let main_ht = hover_t(ui.ctx(), main_resp.id, main_resp.hovered());

    // ---- main agent card --------------------------------------------------
    if wc {
        paint_box(
            &painter,
            main_rect,
            CornerRadius::ZERO,
            mix(p.bg_surface, p.bg_surface3, main_ht * 0.5),
            Some(Stroke::new(
                theme.border_px(),
                mix(p.border_strong, p.accent, main_ht * 0.5),
            )),
            Some((vec2(4.0, 4.0), p.shadow)),
        );
    } else {
        // Soft blue-tinted selection glow + accent outline.
        painter.rect_filled(
            main_rect.expand(3.0),
            theme.radius(theme.radii.lg),
            with_alpha(p.accent, (16.0 + 10.0 * main_ht) as u8),
        );
        paint_box(
            &painter,
            main_rect,
            theme.radius(theme.radii.md),
            mix(
                over(p.bg_surface, p.accent, 0.10),
                over(p.bg_surface, p.accent, 0.16),
                main_ht,
            ),
            Some(Stroke::new(1.5, mix(p.accent, p.accent_hover, main_ht))),
            None,
        );
    }

    let inner_l = main_rect.left() + 14.0;
    let inner_r = main_rect.right() - 14.0;

    // Role row.
    let role_y = main_rect.top() + 20.0;
    let role_icon = text_at(
        &painter,
        pos2(inner_l + 1.0, role_y),
        Align2::CENTER_CENTER,
        ph::ROBOT,
        theme.icon_font(13.0),
        if wc { p.accent_hover } else { p.accent_hover },
        0.0,
    );
    text_at(
        &painter,
        pos2(role_icon.right() + 6.0, role_y),
        Align2::LEFT_CENTER,
        &if wc {
            theme.label_case(&scene.inspector.main_agent.role)
        } else {
            scene.inspector.main_agent.role.clone()
        },
        if wc {
            theme.font_label(10.0)
        } else {
            theme.font_medium(11.0)
        },
        p.text_secondary,
        if wc { 0.7 } else { 0.0 },
    );

    // Title + subtitle.
    text_at(
        &painter,
        pos2(inner_l, main_rect.top() + 38.0),
        Align2::LEFT_TOP,
        &scene.inspector.main_agent.title,
        if wc {
            theme.font_label_semi(13.5)
        } else {
            theme.font_medium(13.5)
        },
        p.text,
        if wc { 0.2 } else { 0.0 },
    );
    text_at(
        &painter,
        pos2(inner_l, main_rect.top() + 60.0),
        Align2::LEFT_TOP,
        &scene.inspector.main_agent.subtitle,
        theme.font_mono(10.5),
        p.text_muted,
        0.0,
    );

    // Description excerpt (from the assistant answer), pre-wrapped to inner_w.
    painter.galley(
        pos2(inner_l, main_rect.top() + desc_top_off),
        desc_galley,
        p.text_muted,
    );

    // Divider + status footer.
    let div_y = main_rect.top() + divider_off;
    painter.line_segment(
        [pos2(inner_l, div_y), pos2(inner_r, div_y)],
        Stroke::new(
            if wc { 2.0 } else { 1.0 },
            if wc { p.border_subtle } else { p.border_subtle },
        ),
    );
    let foot_y = main_rect.top() + footer_off;
    let pulse = 0.5 + 0.5 * (anim_t * 3.2).sin();
    painter.circle_filled(
        pos2(inner_l + 5.0, foot_y),
        2.6 + 0.7 * pulse,
        with_alpha(p.success, (150.0 + 105.0 * pulse) as u8),
    );
    if anim_t > 0.0 {
        painter.circle_stroke(
            pos2(inner_l + 5.0, foot_y),
            4.0 + 2.0 * pulse,
            Stroke::new(1.0, with_alpha(p.success, (70.0 * (1.0 - pulse)) as u8)),
        );
    }
    text_at(
        &painter,
        pos2(inner_l + 16.0, foot_y),
        Align2::LEFT_CENTER,
        &if wc {
            theme.label_case(&scene.inspector.main_agent.state)
        } else {
            scene.inspector.main_agent.state.clone()
        },
        if wc {
            theme.font_label(10.0)
        } else {
            theme.font_medium(11.5)
        },
        p.text_secondary,
        if wc { 0.6 } else { 0.0 },
    );

    // ---- connector + waiting node ----------------------------------------
    let line_x = main_rect.left() + 46.0;
    let wait_y = main_rect.bottom() + connector_1;
    let line_stroke = Stroke::new(
        if wc { 2.0 } else { 1.2 },
        if wc { p.border } else { p.border_strong },
    );
    dashed_vline(
        &painter,
        line_x,
        main_rect.bottom() + 3.0,
        wait_y - 3.0,
        line_stroke,
    );
    let wait_cy = wait_y + waiting_h * 0.5;
    if wc {
        painter.rect_filled(
            Rect::from_center_size(pos2(line_x, wait_cy), vec2(7.0, 7.0)),
            CornerRadius::ZERO,
            p.accent,
        );
    } else {
        painter.circle_filled(pos2(line_x, wait_cy), 3.2, p.text_muted);
        painter.circle_stroke(
            pos2(line_x, wait_cy),
            5.0,
            Stroke::new(1.0, p.border_subtle),
        );
    }
    let count_label = if wc {
        theme.label_case(&scene.inspector.waiting.count)
    } else {
        scene.inspector.waiting.count.clone()
    };
    let cr = text_at(
        &painter,
        pos2(line_x + 12.0, wait_cy),
        Align2::LEFT_CENTER,
        &count_label,
        if wc {
            theme.font_label(10.0)
        } else {
            theme.font_mono(10.5)
        },
        p.text_muted,
        if wc { 0.6 } else { 0.0 },
    );
    // Animated "busy" ellipsis dots.
    for k in 0..3 {
        let phase = (anim_t * 4.0 - k as f32 * 0.55).sin() * 0.5 + 0.5;
        let alpha = if anim_t > 0.0 {
            (60.0 + 150.0 * phase) as u8
        } else {
            110
        };
        painter.circle_filled(
            pos2(cr.right() + 8.0 + k as f32 * 6.0, wait_cy),
            1.3,
            with_alpha(p.text_muted, alpha),
        );
    }

    // ---- child card --------------------------------------------------------
    let child_top = wait_y + waiting_h + connector_2;
    dashed_vline(
        &painter,
        line_x,
        wait_y + waiting_h + 2.0,
        child_top,
        line_stroke,
    );
    let child_w = (main_rect.width() - 66.0).clamp(120.0, 276.0);
    let child_rect = Rect::from_min_size(
        pos2(main_rect.left() - 10.0, child_top),
        vec2(child_w, child_h),
    );
    let child_resp = clickable(ui, child_rect, "child-agent-card");
    let child_ht = hover_t(ui.ctx(), child_resp.id, child_resp.hovered());
    if wc {
        paint_box(
            &painter,
            child_rect,
            CornerRadius::ZERO,
            mix(p.bg_surface2, p.bg_surface, child_ht),
            Some(Stroke::new(
                theme.border_px(),
                mix(p.border_strong, p.border_subtle, child_ht * 0.0),
            )),
            None,
        );
    } else {
        paint_box(
            &painter,
            child_rect,
            theme.radius(theme.radii.md),
            mix(p.bg_surface, p.bg_surface2, child_ht),
            Some(Stroke::new(1.0, mix(p.border_subtle, p.border, child_ht))),
            None,
        );
    }
    let child_icon = text_at(
        &painter,
        pos2(child_rect.left() + 18.0, child_rect.center().y),
        Align2::CENTER_CENTER,
        ph::ROBOT,
        theme.icon_font(14.0),
        p.text_faint,
        0.0,
    );
    let title_x = child_icon.right() + 8.0;
    let _ = wrapped_at(
        ui,
        &painter,
        pos2(title_x, child_rect.center().y - 8.0),
        child_rect.right() - title_x - 12.0,
        &scene.inspector.waiting.title,
        if wc {
            theme.font_regular(12.0)
        } else {
            theme.font_regular(12.5)
        },
        mix(p.text_muted, p.text, child_ht),
        1,
        0.0,
    );

    // ---- Expand row --------------------------------------------------------
    let exp_rect = Rect::from_min_size(
        pos2(child_rect.left(), child_rect.bottom() + gap_expand),
        vec2(96.0, expand_h),
    );
    let exp_resp = clickable(ui, exp_rect, "expand-node");
    let exp_ht = hover_t(ui.ctx(), exp_resp.id, exp_resp.hovered());
    if exp_ht > 0.0 {
        paint_box(
            &painter,
            exp_rect,
            if wc {
                CornerRadius::ZERO
            } else {
                theme.radius(theme.radii.sm)
            },
            mix(p.bg, p.bg_surface, exp_ht),
            None,
            None,
        );
    }
    let exp_label = if wc {
        theme.label_case(&scene.inspector.expand)
    } else {
        scene.inspector.expand.clone()
    };
    let icon_r = text_at(
        &painter,
        pos2(exp_rect.left() + 12.0, exp_rect.center().y),
        Align2::CENTER_CENTER,
        ph::CARET_DOWN,
        theme.icon_font(10.0),
        mix(p.text_faint, p.text, exp_ht),
        0.0,
    );
    text_at(
        &painter,
        pos2(icon_r.right() + 6.0, exp_rect.center().y),
        Align2::LEFT_CENTER,
        &exp_label,
        if wc {
            theme.font_label(10.0)
        } else {
            theme.font_regular(11.5)
        },
        mix(p.text_muted, p.text, exp_ht),
        if wc { 0.6 } else { 0.0 },
    );
}
