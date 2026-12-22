//! Left navigation sidebar: brand, New Session, nav, workspaces ledger, bottom pinned workspaces.

use egui::scroll_area::ScrollBarVisibility;
use egui::{
    pos2, vec2, Align, Align2, CornerRadius, Layout, Rect, ScrollArea, Sense, Stroke, Ui, UiBuilder,
};
use egui_phosphor::regular as ph;

use crate::scene::{Scene, SessionRow, ThemeDef, Workspace};
use crate::theme::{mix, paint_box, with_alpha};
use crate::widgets::{clickable, hover_t, text_at, wrapped_at};

const PAD_L: f32 = 12.0;
const ROW_H: f32 = 23.0;
const NAV_H: f32 = 28.0;

pub fn draw(ui: &mut Ui, scene: &Scene, theme: &ThemeDef, rect: Rect) {
    let painter = ui.painter().clone();
    let p = &theme.palette;
    let wc = theme.is_wagecage();
    painter.rect_filled(rect, CornerRadius::ZERO, theme.sidebar_bg());

    // Right-hand edge rule.
    if wc {
        painter.rect_filled(
            Rect::from_min_size(
                pos2(rect.right() - 2.0, rect.top()),
                vec2(2.0, rect.height()),
            ),
            CornerRadius::ZERO,
            p.border,
        );
    } else {
        painter.rect_filled(
            Rect::from_min_size(
                pos2(rect.right() - 1.0, rect.top()),
                vec2(1.0, rect.height()),
            ),
            CornerRadius::ZERO,
            p.border_subtle,
        );
    }

    let sb = &scene.sidebar;
    let left = rect.left() + PAD_L;
    let right = rect.right() - 10.0;
    let width = right - left;

    // ---- brand row --------------------------------------------------------
    let brand_cy = rect.top() + 26.0;
    if wc {
        // Blue square mark + tracked uppercase wordmark, like WAGECAGE.WTF.
        let mark = Rect::from_min_size(pos2(left, brand_cy - 7.0), vec2(14.0, 14.0));
        painter.rect_filled(mark, CornerRadius::ZERO, p.accent);
        let label = theme.label_case(&scene.brand);
        text_at(
            &painter,
            pos2(left + 23.0, brand_cy),
            Align2::LEFT_CENTER,
            &label,
            theme.font_brand(18.0),
            p.text,
            2.2,
        );
    } else {
        let mark = Rect::from_min_size(pos2(left, brand_cy - 11.0), vec2(23.0, 23.0));
        paint_box(
            &painter,
            mark,
            theme.radius(7),
            p.accent,
            Some(Stroke::new(1.0, with_alpha(p.on_accent, 28))),
            None,
        );
        // 2x2 dot cluster mark.
        for (dx, dy) in [(-4.2, -4.2), (4.2, -4.2), (-4.2, 4.2), (4.2, 4.2)] {
            painter.circle_filled(mark.center() + vec2(dx, dy), 2.3, p.on_accent);
        }
        text_at(
            &painter,
            pos2(mark.right() + 9.0, brand_cy - 0.5),
            Align2::LEFT_CENTER,
            &scene.brand,
            theme.font_brand(17.5),
            p.text,
            -0.2,
        );
    }
    // Sidebar collapse control.
    let collapse_id = ui.scope_id().with("sidebar-collapse");
    let collapse_rect = Rect::from_center_size(pos2(right - 12.0, brand_cy), vec2(26.0, 26.0));
    let collapse = ui.interact(collapse_rect, collapse_id, Sense::click());
    let ht = hover_t(ui.ctx(), collapse.id, collapse.hovered());
    if ht > 0.0 {
        paint_box(
            &painter,
            collapse_rect,
            theme.radius(theme.radii.sm),
            mix(p.bg_sidebar, p.bg_hover, ht),
            None,
            None,
        );
    }
    if collapse.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    text_at(
        &painter,
        collapse_rect.center(),
        Align2::CENTER_CENTER,
        ph::SIDEBAR_SIMPLE,
        theme.icon_font(16.0),
        mix(p.text_muted, p.text, ht),
        0.0,
    );
    if wc {
        painter.rect_filled(
            Rect::from_min_size(
                pos2(rect.left(), rect.top() + 51.0),
                vec2(rect.width(), 2.0),
            ),
            CornerRadius::ZERO,
            p.border,
        );
        painter.rect_filled(
            Rect::from_min_size(
                pos2(rect.left(), rect.top() + 53.0),
                vec2(rect.width(), 2.0),
            ),
            CornerRadius::ZERO,
            p.accent,
        );
    }

    // ---- New Session button ----------------------------------------------
    let ns_rect = Rect::from_min_size(pos2(left, rect.top() + 62.0), vec2(width, 34.0));
    let ns_id = ui.scope_id().with("new-session");
    let ns = clickable(ui, ns_rect, "new-session-hit");
    let t = hover_t(ui.ctx(), ns_id, ns.hovered());
    if wc {
        let fill = mix(p.bg_surface, p.accent, t);
        let text_color = mix(p.text, p.on_accent, t);
        paint_box(
            &painter,
            ns_rect,
            CornerRadius::ZERO,
            fill,
            Some(Stroke::new(theme.border_px(), p.border_strong)),
            theme.hard_shadow(1.0),
        );
        let label = format!("{}  {}", ph::PLUS, theme.label_case(&sb.new_session));
        let g = crate::theme::layout_text(
            ui,
            &label,
            theme.font_label(12.0),
            text_color,
            f32::INFINITY,
            0,
            0.9,
        );
        painter.galley(ns_rect.center() - g.size() * 0.5, g, text_color);
    } else {
        let fill = mix(p.bg_surface, p.bg_surface2, t);
        let border = mix(p.border_subtle, p.border, t);
        paint_box(
            &painter,
            ns_rect,
            theme.radius(theme.radii.sm),
            fill,
            Some(Stroke::new(1.0, border)),
            None,
        );
        let label = format!("{}  {}", ph::PLUS, sb.new_session);
        let g = crate::theme::layout_text(
            ui,
            &label,
            theme.font_medium(13.0),
            p.text,
            f32::INFINITY,
            0,
            0.0,
        );
        painter.galley(ns_rect.center() - g.size() * 0.5, g, p.text);
    }

    // ---- navigation -------------------------------------------------------
    let mut y = rect.top() + 108.0;
    for (i, item) in sb.primary_nav.iter().enumerate() {
        draw_nav_row(
            ui,
            &painter,
            theme,
            Rect::from_min_size(pos2(left - 4.0, y), vec2(width + 8.0, NAV_H)),
            &item.label,
            nav_icon(&item.icon),
            i,
        );
        y += NAV_H + 2.0;
    }
    y += 6.0;
    for (i, item) in sb.secondary_nav.iter().enumerate() {
        draw_nav_row(
            ui,
            &painter,
            theme,
            Rect::from_min_size(pos2(left - 4.0, y), vec2(width + 8.0, NAV_H)),
            &item.label,
            nav_icon(&item.icon),
            10 + i,
        );
        y += NAV_H + 2.0;
    }

    // ---- Workspaces heading ----------------------------------------------
    let heading_y = y + 10.0;
    let heading_rect = Rect::from_min_size(pos2(left, heading_y), vec2(width, 24.0));
    if wc {
        text_at(
            &painter,
            pos2(heading_rect.left() + 2.0, heading_rect.center().y),
            Align2::LEFT_CENTER,
            &theme.label_case(&sb.workspaces_heading),
            theme.font_label(10.5),
            p.text_muted,
            1.1,
        );
    } else {
        text_at(
            &painter,
            pos2(heading_rect.left() + 2.0, heading_rect.center().y),
            Align2::LEFT_CENTER,
            &sb.workspaces_heading,
            theme.font_medium(11.0),
            p.text_faint,
            0.2,
        );
    }
    for (k, icon) in [
        ph::FOLDER_PLUS,
        ph::SLIDERS_HORIZONTAL,
        ph::MAGNIFYING_GLASS,
    ]
    .into_iter()
    .enumerate()
    {
        let c = pos2(right - 10.0 - k as f32 * 22.0, heading_rect.center().y);
        let r = Rect::from_center_size(c, vec2(22.0, 22.0));
        let resp = ui.interact(r, ui.scope_id().with(("ws-action", k)), Sense::click());
        let ht = hover_t(ui.ctx(), resp.id, resp.hovered());
        if ht > 0.0 {
            paint_box(
                &painter,
                r,
                theme.radius(5),
                mix(p.bg_sidebar, p.bg_hover, ht),
                None,
                None,
            );
        }
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        text_at(
            &painter,
            c,
            Align2::CENTER_CENTER,
            icon,
            theme.icon_font(13.0),
            mix(p.text_faint, p.text, ht),
            0.0,
        );
    }

    // ---- workspace list (scrollable, virtualized by egui ScrollArea) ------
    // Bottom pinned block height.
    let bottom_h = 116.0;
    let bottom_top = rect.bottom() - bottom_h;
    let scroll_rect = Rect::from_min_max(
        pos2(rect.left() + 8.0, heading_rect.bottom() + 6.0),
        pos2(right + 2.0, bottom_top - 4.0),
    );

    let mut scroll_ui = ui.new_child(
        UiBuilder::new()
            .max_rect(scroll_rect)
            .layout(Layout::top_down(Align::Min)),
    );
    scroll_ui.set_clip_rect(ui.clip_rect().intersect(scroll_rect));
    ScrollArea::vertical()
        .id_salt("sidebar-workspaces")
        .auto_shrink([false, false])
        .scroll_bar_visibility(ScrollBarVisibility::AlwaysHidden)
        .show(&mut scroll_ui, |ui| {
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            for (wi, ws) in sb.workspaces.iter().enumerate() {
                draw_workspace_block(ui, theme, ws, wi == 0, wi);
                ui.add_space(2.0);
            }
            // "Show 32 more sessions"
            let (row, resp) =
                ui.allocate_exact_size(vec2(ui.available_width(), 28.0), Sense::click());
            let ht = hover_t(ui.ctx(), resp.id, resp.hovered());
            if ht > 0.0 {
                paint_box(
                    ui.painter(),
                    row,
                    if wc {
                        CornerRadius::ZERO
                    } else {
                        theme.radius(theme.radii.sm)
                    },
                    mix(p.bg_sidebar, p.bg_hover, ht),
                    None,
                    None,
                );
            }
            if resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            let label = format!(
                "{}  {}",
                ph::CARET_DOWN,
                theme.label_case(&sb.more_sessions)
            );
            let font = if wc {
                theme.font_label(10.5)
            } else {
                theme.font_regular(11.5)
            };
            text_at(
                ui.painter(),
                pos2(row.left() + 42.0, row.center().y),
                Align2::LEFT_CENTER,
                &label,
                font,
                mix(p.text_muted, p.accent_hover, ht),
                if wc { 0.6 } else { 0.0 },
            );
        });

    // ---- bottom pinned block ---------------------------------------------
    let mut bottom_ui = ui.new_child(
        UiBuilder::new()
            .max_rect(Rect::from_min_max(
                pos2(rect.left() + 8.0, bottom_top),
                pos2(right + 2.0, rect.bottom() - 4.0),
            ))
            .layout(Layout::top_down(Align::Min)),
    );
    bottom_ui.set_clip_rect(ui.clip_rect().intersect(Rect::from_min_max(
        pos2(rect.left(), bottom_top),
        pos2(rect.right(), rect.bottom()),
    )));
    {
        let b = bottom_ui.painter().clone();
        if wc {
            b.rect_filled(
                Rect::from_min_size(pos2(rect.left(), bottom_top), vec2(rect.width(), 2.0)),
                CornerRadius::ZERO,
                p.border,
            );
        } else {
            b.rect_filled(
                Rect::from_min_size(pos2(rect.left(), bottom_top), vec2(rect.width(), 1.0)),
                CornerRadius::ZERO,
                p.border_subtle,
            );
        }
    }
    bottom_ui.add_space(6.0);
    bottom_ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
    for (wi, ws) in sb.bottom_workspaces.iter().enumerate() {
        draw_workspace_block(&mut bottom_ui, theme, ws, false, 40 + wi);
    }
    // "More" bottom row (nav style).
    let (row, resp) =
        bottom_ui.allocate_exact_size(vec2(bottom_ui.available_width(), 32.0), Sense::click());
    let ht = hover_t(bottom_ui.ctx(), resp.id, resp.hovered());
    let row = row.expand2(vec2(4.0, 0.0));
    if ht > 0.0 {
        paint_box(
            bottom_ui.painter(),
            row,
            if wc {
                CornerRadius::ZERO
            } else {
                theme.radius(theme.radii.sm)
            },
            mix(p.bg_sidebar, p.bg_hover, ht),
            None,
            None,
        );
    }
    if resp.hovered() {
        bottom_ui
            .ctx()
            .set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let icon_color = mix(p.text_faint, p.text, ht);
    let text_color = mix(p.text_secondary, p.text, ht);
    text_at(
        bottom_ui.painter(),
        pos2(row.left() + 16.0, row.center().y),
        Align2::CENTER_CENTER,
        ph::DOTS_THREE,
        theme.icon_font(15.0),
        icon_color,
        0.0,
    );
    let label = theme.label_case(&sb.bottom_nav);
    text_at(
        bottom_ui.painter(),
        pos2(row.left() + 36.0, row.center().y),
        Align2::LEFT_CENTER,
        &label,
        if wc {
            theme.font_label(11.5)
        } else {
            theme.font_regular(13.0)
        },
        text_color,
        if wc { 0.9 } else { 0.0 },
    );
}

fn nav_icon(icon: &str) -> &'static str {
    match icon {
        "insights" => ph::CHART_LINE_UP,
        "code" => ph::GIT_DIFF,
        "tasks" => ph::KANBAN,
        "workboard" => ph::SQUARES_FOUR,
        "search" => ph::MAGNIFYING_GLASS,
        "mcp" => ph::PLUGS_CONNECTED,
        "more" => ph::DOTS_THREE,
        _ => ph::CIRCLE,
    }
}

fn draw_nav_row(
    ui: &mut Ui,
    painter: &egui::Painter,
    theme: &ThemeDef,
    rect: Rect,
    label: &str,
    icon: &str,
    idx: usize,
) {
    if label.is_empty() {
        return;
    }
    let p = &theme.palette;
    let wc = theme.is_wagecage();
    let resp = ui.interact(rect, ui.scope_id().with(("nav", idx)), Sense::click());
    let ht = hover_t(ui.ctx(), resp.id, resp.hovered());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if wc {
        if ht > 0.0 {
            paint_box(
                painter,
                rect,
                CornerRadius::ZERO,
                mix(p.bg_sidebar, p.bg_active, ht),
                None,
                None,
            );
            painter.rect_filled(
                Rect::from_min_size(
                    pos2(rect.left(), rect.top() + 2.0),
                    vec2(3.0, rect.height() - 4.0),
                ),
                CornerRadius::ZERO,
                with_alpha(p.accent, (ht * 255.0) as u8),
            );
        }
        painter.rect_filled(
            Rect::from_min_size(
                pos2(rect.left(), rect.bottom() - 1.0),
                vec2(rect.width(), 1.0),
            ),
            CornerRadius::ZERO,
            with_alpha(p.border_subtle, 150),
        );
    } else if ht > 0.0 {
        paint_box(
            painter,
            rect,
            theme.radius(theme.radii.sm),
            mix(p.bg_sidebar, p.bg_hover, ht),
            None,
            None,
        );
    }
    let icon_c = pos2(rect.left() + 16.0, rect.center().y);
    let label_x = rect.left() + 36.0;
    let icon_color = if wc {
        mix(p.text_muted, p.accent_hover, ht)
    } else {
        mix(p.text_muted, p.text, ht)
    };
    let text_color = if wc {
        mix(p.text_secondary, p.text, ht)
    } else {
        mix(p.text_secondary, p.text, ht)
    };
    text_at(
        painter,
        icon_c,
        Align2::CENTER_CENTER,
        icon,
        theme.icon_font(15.5),
        icon_color,
        0.0,
    );
    if wc {
        text_at(
            painter,
            pos2(label_x, rect.center().y),
            Align2::LEFT_CENTER,
            &theme.label_case(label),
            theme.font_label(11.5),
            text_color,
            0.9,
        );
    } else {
        text_at(
            painter,
            pos2(label_x, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            theme.font_regular(13.0),
            text_color,
            0.0,
        );
    }
}

/// Draw one workspace header plus its session rows inside the current Ui (allocating
/// [row_w, row_h] per row).
fn draw_workspace_block(ui: &mut Ui, theme: &ThemeDef, ws: &Workspace, primary: bool, wi: usize) {
    let p = &theme.palette;
    let wc = theme.is_wagecage();
    let row_w = ui.available_width();

    // Header row.
    let (rect, resp) = ui.allocate_exact_size(vec2(row_w, ROW_H), Sense::click());
    let ht = hover_t(ui.ctx(), resp.id, resp.hovered());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let painter = ui.painter().clone();
    if wc {
        if ht > 0.0 {
            paint_box(
                &painter,
                rect,
                CornerRadius::ZERO,
                mix(p.bg_sidebar, p.bg_active, ht),
                None,
                None,
            );
        }
    } else if ht > 0.0 {
        paint_box(
            &painter,
            rect,
            theme.radius(theme.radii.sm),
            mix(p.bg_sidebar, p.bg_hover, ht),
            None,
            None,
        );
    }
    let open = ws.open || !ws.sessions.is_empty();
    let chevron_x = rect.left() + 8.0;
    text_at(
        &painter,
        pos2(chevron_x, rect.center().y),
        Align2::CENTER_CENTER,
        if open {
            ph::CARET_DOWN
        } else {
            ph::CARET_RIGHT
        },
        theme.icon_font(10.0),
        p.text_faint,
        0.0,
    );
    let folder_x = rect.left() + 24.0;
    text_at(
        &painter,
        pos2(folder_x, rect.center().y),
        Align2::CENTER_CENTER,
        ph::FOLDER_SIMPLE,
        theme.icon_font(13.0),
        if primary && !wc {
            p.accent
        } else {
            p.text_faint
        },
        0.0,
    );
    let name_x = rect.left() + 38.0;
    let name_w = rect.right() - name_x - 8.0;
    let name = if wc {
        theme.label_case(&ws.name)
    } else {
        ws.name.clone()
    };
    let name_color = if primary { p.text } else { p.text_secondary };
    let _ = wrapped_at(
        ui,
        &painter,
        pos2(name_x, rect.center().y - 8.0),
        name_w,
        &name,
        if wc {
            theme.font_label_semi(11.5)
        } else {
            theme.font_medium(12.5)
        },
        mix(name_color, p.text, ht * 0.4),
        1,
        if wc { 0.7 } else { 0.0 },
    );

    for (si, session) in ws.sessions.iter().enumerate() {
        draw_session_row(ui, theme, session, (wi, si));
    }
}

fn draw_session_row(ui: &mut Ui, theme: &ThemeDef, session: &SessionRow, _key: (usize, usize)) {
    let p = &theme.palette;
    let wc = theme.is_wagecage();
    let row_w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(row_w, ROW_H), Sense::click());
    let ht = hover_t(ui.ctx(), resp.id, resp.hovered());
    let painter = ui.painter().clone();
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let active = session.active;
    let active_t = if active { 1.0 } else { 0.0 };

    if wc {
        let row = Rect::from_min_max(
            pos2(rect.left() + 2.0, rect.top() + 1.0),
            pos2(rect.right() - 2.0, rect.bottom() - 1.0),
        );
        // Ledger rule between rows.
        painter.rect_filled(
            Rect::from_min_size(
                pos2(rect.left() + 4.0, rect.bottom() - 1.0),
                vec2(rect.width() - 8.0, 1.0),
            ),
            CornerRadius::ZERO,
            with_alpha(p.border_subtle, 170),
        );
        if active {
            paint_box(
                &painter,
                row,
                CornerRadius::ZERO,
                p.bg_active,
                Some(Stroke::new(theme.border_px(), p.border_strong)),
                None,
            );
            painter.rect_filled(
                Rect::from_min_size(
                    pos2(row.left() + 5.0, row.top() + 5.0),
                    vec2(5.0, row.height() - 10.0),
                ),
                CornerRadius::ZERO,
                p.accent,
            );
        } else if ht > 0.0 {
            paint_box(
                &painter,
                row,
                CornerRadius::ZERO,
                mix(p.bg_sidebar, p.bg_active, ht),
                None,
                None,
            );
            painter.rect_filled(
                Rect::from_min_size(
                    pos2(row.left(), row.top()),
                    vec2((3.0 * ht).round(), row.height()),
                ),
                CornerRadius::ZERO,
                with_alpha(p.accent, (ht * 255.0) as u8),
            );
        }
    } else if active {
        let row = Rect::from_min_size(
            pos2(rect.left() + 1.0, rect.top() + 1.0),
            vec2(rect.width() - 2.0, rect.height() - 2.0),
        );
        paint_box(
            &painter,
            row,
            theme.radius(theme.radii.sm),
            p.bg_active,
            None,
            None,
        );
    } else if ht > 0.0 {
        let row = Rect::from_min_size(
            pos2(rect.left() + 1.0, rect.top() + 1.0),
            vec2(rect.width() - 2.0, rect.height() - 2.0),
        );
        paint_box(
            &painter,
            row,
            theme.radius(theme.radii.sm),
            mix(p.bg_sidebar, p.bg_hover, ht),
            None,
            None,
        );
    }

    // Age (right aligned, monospace).
    let age_color = if active {
        if wc {
            p.text_secondary
        } else {
            p.accent_hover
        }
    } else {
        p.text_faint
    };
    let age_font = theme.font_mono(10.5);
    if !session.age.is_empty() {
        text_at(
            &painter,
            pos2(rect.right() - 10.0, rect.center().y),
            Align2::RIGHT_CENTER,
            &theme.label_case(&session.age),
            age_font,
            age_color,
            0.0,
        );
    }
    let age_w = if session.age.is_empty() { 0.0 } else { 30.0 };
    let title_x = if wc {
        rect.left() + 20.0
    } else {
        rect.left() + 36.0
    };
    let title_w = (rect.right() - 6.0 - age_w - title_x).max(20.0);
    let title_color = mix(
        if active { p.text } else { p.text_muted },
        p.text,
        0.25 + active_t * 0.25 + ht * 0.3,
    );
    let title = &session.title;
    let font = if wc {
        theme.font_regular(11.8)
    } else {
        theme.font_regular(12.0)
    };
    let _ = wrapped_at(
        ui,
        &painter,
        pos2(title_x, rect.center().y - 8.0),
        title_w,
        title,
        font,
        title_color,
        1,
        0.0,
    );
}
