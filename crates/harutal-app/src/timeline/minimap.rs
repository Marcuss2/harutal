//! Turn minimap strip rendering and preview.

use super::*;

/// Renders the narrow turn minimap strip to the left of the timeline.
///
/// Each user message is one marker; the turn at the viewport center is highlighted. Clicking a
/// marker returns the full row index to scroll to.
#[cfg(test)]
pub(super) fn turn_markers(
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
pub(super) enum MinimapJump {
    /// Scroll to the given full row index.
    Row(usize),
    /// Jump to the newest message and follow the conversation again.
    Latest,
}

/// Responsive geometry for the turn minimap so markers remain crisp and easy to hit from
/// 1080p laptops up to 4K monitors and `HiDPI` OS font scales.
#[derive(Debug, Clone, Copy)]
pub(super) struct MinimapMetrics {
    pub(super) scale: f32,
    pub(super) strip_width: f32,
    pub(super) panel_width: f32,
    pub(super) pill_width: f32,
    pub(super) min_pill_height: f32,
    pub(super) max_pill_height: f32,
    pub(super) guide_stroke: f32,
    pub(super) teardrop_radius: f32,
}

impl MinimapMetrics {
    pub(super) fn for_viewport(avail_height: f32, body_px: f32) -> Self {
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
pub(super) fn draw_turn_minimap(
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
    // Keep every turn in the session on the proportional rail, even for long sessions with
    // hundreds of turns. Marker positions are computed once so hit-testing, hover previews,
    // and painting all agree on the exact same geometry.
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
    let dash_height = (track_span / (turns.len() as f32 * 2.2))
        .clamp(metrics.min_pill_height, metrics.max_pill_height);
    let min_marker_y = rect.top() + dash_height * 0.5;
    let max_marker_y = (latest_rect.top() - dash_height * 0.5).max(min_marker_y);
    let marker_ys: Vec<f32> = turns
        .iter()
        .map(|(_, fraction, _)| marker_y(*fraction).clamp(min_marker_y, max_marker_y))
        .collect();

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
            let mut best: Option<(usize, f32)> = None;
            for (index, y) in marker_ys.iter().enumerate() {
                let distance = (y - pointer.y).abs();
                if best.is_none_or(|(_, best_distance)| distance < best_distance) {
                    best = Some((index, distance));
                }
            }
            best.map(|(index, _)| index)
        })
    };

    let painter = ui.painter_at(rect);
    let guide = theme.hairline;
    let active_color = theme.accent;
    let idle_color = theme.border_strong;
    let hover_color = theme.fg_sec;
    let center_x = rect.center().x;
    let first = marker_ys[0];
    // The guide line runs from the first turn marker all the way down to the latest teardrop.
    painter.line_segment(
        [
            egui::pos2(center_x, first),
            egui::pos2(center_x, latest_y.max(first)),
        ],
        egui::Stroke::new(metrics.guide_stroke, guide),
    );
    for (index, (_, _, _)) in turns.iter().enumerate() {
        let y = marker_ys[index];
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
        let (_, _, preview) = &turns[index];
        let y = marker_ys[index];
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
pub(super) fn render_minimap_hover_card(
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
pub(super) fn paint_teardrop(
    painter: &egui::Painter,
    center: egui::Pos2,
    radius: f32,
    color: Color32,
) {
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
pub(super) fn turn_preview(content: &[UserContentPart]) -> String {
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
