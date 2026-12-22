//! Small shared painting/interaction helpers used by the sidebar, transcript and inspector.

use egui::{
    Align2, Color32, CursorIcon, FontId, Galley, Id, Painter, Pos2, Rect, Response, Sense, Stroke,
    Ui, Vec2,
};
use std::sync::Arc;

use crate::theme::layout_text;

/// Hover transition (0..=1) that respects egui's animation time.
pub fn hover_t(ctx: &egui::Context, id: Id, hovered: bool) -> f32 {
    ctx.animate_bool_with_time(id, hovered, 0.08)
}

/// Allocate an interaction over an already-painted rect.
pub fn clickable(
    ui: &mut Ui,
    rect: Rect,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
) -> Response {
    let resp = ui.interact(rect, ui.scope_id().with(id_salt), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp
}

/// Paint a single-line string with optional letter tracking. Returns its rect.
pub fn text_at(
    painter: &Painter,
    pos: Pos2,
    align: Align2,
    text: &str,
    font: FontId,
    color: Color32,
    tracking: f32,
) -> Rect {
    let mut job = egui::text::LayoutJob::default();
    job.append(
        text,
        0.0,
        egui::text::TextFormat {
            font_id: font,
            color,
            extra_letter_spacing: tracking,
            ..Default::default()
        },
    );
    let galley = painter.layout_job(job);
    let rect = align.anchor_size(pos, galley.size());
    painter.galley(rect.min, galley, color);
    rect
}

/// Paint wrapped text at pos, limited to width/max_rows, with optional tracking.
pub fn wrapped_at(
    ui: &Ui,
    painter: &Painter,
    pos: Pos2,
    width: f32,
    text: &str,
    font: FontId,
    color: Color32,
    max_rows: usize,
    tracking: f32,
) -> Rect {
    let galley = layout_text(ui, text, font, color, width, max_rows, tracking);
    let rect = Rect::from_min_size(pos, galley.size());
    painter.galley(pos, galley, color);
    rect
}

/// Lay out and paint a single-line string, returning galley + rect for custom layout.
pub fn galley_at(
    painter: &Painter,
    pos: Pos2,
    text: &str,
    font: FontId,
    color: Color32,
    tracking: f32,
) -> Rect {
    text_at(painter, pos, Align2::LEFT_TOP, text, font, color, tracking)
}

pub fn galley_size(ui: &Ui, text: &str, font: FontId, tracking: f32) -> Vec2 {
    let g = layout_text(ui, text, font, Color32::WHITE, f32::INFINITY, 0, tracking);
    g.size()
}

pub fn galley_arc(ui: &Ui, text: &str, font: FontId, color: Color32, tracking: f32) -> Arc<Galley> {
    layout_text(ui, text, font, color, f32::INFINITY, 0, tracking)
}

/// Small pill / tag label with optional icon glyph embedded in the text.
pub fn badge(
    ui: &mut Ui,
    painter: &Painter,
    rect: Rect,
    fill: Color32,
    border: Option<Stroke>,
    corner: egui::CornerRadius,
    text: &str,
    font: FontId,
    color: Color32,
    tracking: f32,
) {
    crate::theme::paint_box(painter, rect, corner, fill, border, None);
    let g = layout_text(ui, text, font, color, f32::INFINITY, 0, tracking);
    let pos = rect.center() - g.size() * 0.5;
    painter.galley(pos, g, color);
}

/// Helper to draw an outlined rect with a hard offset shadow only when the theme asks for it.
pub fn shadow_for(theme: &crate::scene::ThemeDef, offset: f32) -> Option<(Vec2, Color32)> {
    theme.hard_shadow(offset)
}
