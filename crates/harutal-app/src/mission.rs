//! Zoomable Mission Control grid (`Pillar B`, `Ctrl+0`).
//!
//! Displays every real session in the active workspace as a tile with status dot, elapsed time,
//! live summary, compact mini context strip, and inline `Allow once` / `Deny` approval controls.

use egui::{CornerRadius, Margin, RichText, ScrollArea, Sense, Stroke, Ui};
use egui_phosphor::regular as icon;
use harutal_core::ids::SessionId;
use harutal_core::policy::ApprovalDecision;

use crate::os_theme::{CORNER_RADIUS_PX, HarutalTheme, mix_color};
use crate::sidebar::{format_updated_at, sanitize_untrusted_text, workspace_display_name};
use crate::view_model::{AppViewModel, SessionListItem, SessionUiStatus};

/// Actions emitted by Mission Control back to the app shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MissionAction {
    /// Zoom into the selected session view.
    OpenSession(SessionId),
    /// Create a new session in the open workspace.
    NewSession,
    /// Open or switch the workspace folder.
    OpenWorkspace,
    /// Resolve a session's pending approval inline from its tile.
    DecideApproval {
        /// Session owning the approval gate.
        session_id: SessionId,
        /// Allow once or deny.
        decision: ApprovalDecision,
    },
}

/// Renders the full-width Mission Control overview for the open workspace.
pub fn show_mission_control(
    ui: &mut Ui,
    app: &AppViewModel,
    theme: &HarutalTheme,
) -> Vec<MissionAction> {
    let mut actions = Vec::new();
    let now = jiff::Timestamp::now();

    ScrollArea::vertical()
        .id_salt("harutal_mission_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            crate::os_theme::centered_column(ui, 1080.0, 24.0, |ui| {
                ui.add_space(16.0);
                ui.spacing_mut().item_spacing.y = 16.0;

                // Header strip.
                egui::Sides::new().spacing(12.0).shrink_left().show(
                    ui,
                    |ui| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.label(
                                RichText::new("Mission Control")
                                    .size(16.0)
                                    .strong()
                                    .color(theme.fg),
                            );
                            ui.label(
                                RichText::new(
                                    "Click any session to zoom in, or approve pending actions inline.",
                                )
                                .small()
                                .color(theme.fg_muted),
                            );
                        });
                    },
                    |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            if ui
                                .add(
                                    theme
                                        .primary_button("New session")
                                        .with_icon(icon::PLUS),
                                )
                                .clicked()
                            {
                                actions.push(MissionAction::NewSession);
                            }
                            if ui
                                .add(
                                    theme
                                        .secondary_button("Open workspace…")
                                        .with_icon(icon::FOLDER),
                                )
                                .clicked()
                            {
                                actions.push(MissionAction::OpenWorkspace);
                            }
                        });
                    },
                );

                // Active project section header.
                if let Some(ws) = &app.workspace {
                    let proj_name = workspace_display_name(ws);
                    let path_str = ws.display().to_string();
                    let head_resp = ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        ui.label(
                            RichText::new(&proj_name)
                                .size(14.5)
                                .strong()
                                .color(theme.fg),
                        );
                        ui.label(
                            RichText::new(&path_str)
                                .monospace()
                                .small()
                                .color(theme.fg_muted),
                        );
                    });
                    ui.painter().hline(
                        head_resp.response.rect.x_range(),
                        head_resp.response.rect.bottom() + 4.0,
                        Stroke::new(1.0, theme.hairline),
                    );
                }

                if app.sessions.is_empty() {
                    ui.add_space(18.0);
                    ui.label(
                        RichText::new("No sessions in this workspace yet.")
                            .color(theme.fg_muted),
                    );
                    return;
                }

                // Responsive card grid (min ~300 px per tile).
                let avail_w = ui.available_width().max(260.0);
                let gap = 12.0;
                let cols = ((avail_w + gap) / 320.0).floor().clamp(1.0, 3.0) as usize;
                let tile_w = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32).max(220.0);

                egui::Grid::new("harutal_mission_grid")
                    .num_columns(cols)
                    .spacing(egui::vec2(gap, gap))
                    .show(ui, |ui| {
                        for (idx, item) in app.sessions.iter().enumerate() {
                            ui.allocate_ui_with_layout(
                                egui::vec2(tile_w, 0.0),
                                egui::Layout::top_down(egui::Align::LEFT),
                                |ui| {
                                    ui.set_width(tile_w);
                                    ui.set_max_width(tile_w);
                                    render_session_tile(
                                        ui,
                                        app,
                                        item,
                                        theme,
                                        now,
                                        tile_w,
                                        &mut actions,
                                    );
                                },
                            );
                            if (idx + 1) % cols == 0 {
                                ui.end_row();
                            }
                        }
                    });

                ui.add_space(24.0);
            });
        });

    actions
}

fn render_session_tile(
    ui: &mut Ui,
    app: &AppViewModel,
    item: &SessionListItem,
    theme: &HarutalTheme,
    now: jiff::Timestamp,
    tile_w: f32,
    actions: &mut Vec<MissionAction>,
) {
    let loaded = app.session(item.session_id);
    let pending_approval = loaded.and_then(|s| s.pending_approval());
    let is_active_ui = loaded.is_some_and(|s| s.status != SessionUiStatus::Idle) || item.running;
    let needs_attn = pending_approval.is_some();

    let border = if needs_attn {
        Stroke::new(2.0, theme.warn)
    } else if app.active_session_id == Some(item.session_id) {
        Stroke::new(1.0, theme.accent)
    } else {
        Stroke::new(1.0, theme.border)
    };

    let tile_title = item
        .title
        .as_deref()
        .or(item.preview.as_deref())
        .map(|s| sanitize_untrusted_text(s, 72))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Untitled session".to_owned());

    let elapsed = format_updated_at(item.updated_at, now);
    let dot_color = if needs_attn {
        theme.warn
    } else if is_active_ui {
        theme.accent
    } else {
        mix_color(theme.fg_muted, theme.win_bg, 0.35)
    };

    let card_id = ui
        .scope_id()
        .with(("harutal_mission_tile", item.session_id));
    let mut inline_decision = None;
    let prepared = egui::Frame::new()
        .fill(theme.view_bg)
        .stroke(border)
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_width((tile_w - 28.0).max(160.0));
            ui.spacing_mut().item_spacing.y = 8.0;

            // Header row: status dot + title + elapsed time.
            egui::Sides::new().spacing(8.0).shrink_left().show(
                ui,
                |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 7.0;
                        let (dot_rect, _) =
                            ui.allocate_exact_size(egui::vec2(7.0, 7.0), Sense::hover());
                        ui.painter()
                            .rect_filled(dot_rect, CornerRadius::same(1), dot_color);
                        ui.add(
                            egui::Label::new(RichText::new(&tile_title).strong().color(theme.fg))
                                .truncate(),
                        );
                    });
                },
                |ui| {
                    ui.label(
                        RichText::new(&elapsed)
                            .monospace()
                            .small()
                            .color(theme.fg_muted),
                    );
                },
            );

            // Inline approval box or live summary.
            if let Some(approval) = pending_approval {
                egui::Frame::new()
                    .fill(theme.warn_soft)
                    .stroke(Stroke::new(1.0, theme.warn_border))
                    .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                    .inner_margin(Margin::symmetric(9, 7))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 6.0;
                        egui::Sides::new().spacing(6.0).shrink_left().show(
                            ui,
                            |ui| {
                                ui.label(
                                    RichText::new(format!("Approval required {}", approval.tool))
                                        .small()
                                        .strong()
                                        .color(theme.warn),
                                );
                            },
                            |ui| {
                                ui.label(
                                    RichText::new("Secrets redacted")
                                        .small()
                                        .color(theme.fg_muted),
                                );
                            },
                        );
                        let cmd_preview = sanitize_untrusted_text(
                            &serde_json::to_string(&approval.call).unwrap_or_default(),
                            90,
                        );
                        egui::Frame::new()
                            .fill(theme.code_bg)
                            .corner_radius(CornerRadius::same(2))
                            .inner_margin(Margin::symmetric(6, 4))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(cmd_preview)
                                            .monospace()
                                            .small()
                                            .color(theme.fg_sec),
                                    )
                                    .truncate(),
                                );
                            });
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if ui
                                .add(theme.primary_button("Allow once").with_icon(icon::CHECK))
                                .clicked()
                            {
                                inline_decision = Some(ApprovalDecision::Once);
                            }
                            if ui
                                .add(theme.danger_outline_button("Deny").with_icon(icon::X))
                                .clicked()
                            {
                                inline_decision = Some(ApprovalDecision::Deny);
                            }
                        });
                    });
            } else {
                let live_line = loaded
                    .and_then(|s| s.block_summaries.values().last().map(|b| b.preview.clone()))
                    .or_else(|| item.preview.clone())
                    .map(|s| sanitize_untrusted_text(&s, 96))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "Ready for prompt".to_owned());
                ui.add(
                    egui::Label::new(RichText::new(live_line).small().color(theme.fg_sec))
                        .truncate(),
                );
            }

            // Mini context tape strip (6 px).
            let (strip_rect, _) =
                ui.allocate_exact_size(egui::vec2(ui.available_width(), 6.0), Sense::hover());
            ui.painter()
                .rect_filled(strip_rect, CornerRadius::same(2), theme.code_bg);
            if let Some(session) = loaded {
                let ctx = &session.projection.context;
                let window = app.top_bar.context_window.max(1);
                if let Some(used) = ctx.last_input_tokens {
                    let frac = (used as f32 / window as f32).clamp(0.02, 1.0);
                    let cached_frac = ctx
                        .last_cached_input_tokens
                        .map_or(0.0, |c| (c as f32 / used.max(1) as f32).clamp(0.0, 1.0));
                    let total_w = strip_rect.width() * frac;
                    let cached_w = total_w * cached_frac;
                    let cached_col = mix_color(theme.accent, theme.win_bg, 0.30);
                    let uncached_col = mix_color(theme.warn, theme.win_bg, 0.44);
                    if cached_w > 0.5 {
                        ui.painter().rect_filled(
                            egui::Rect::from_min_size(
                                strip_rect.left_top(),
                                egui::vec2(cached_w, strip_rect.height()),
                            ),
                            CornerRadius::same(2),
                            cached_col,
                        );
                    }
                    if total_w - cached_w > 0.5 {
                        ui.painter().rect_filled(
                            egui::Rect::from_min_size(
                                egui::pos2(strip_rect.left() + cached_w, strip_rect.top()),
                                egui::vec2(total_w - cached_w, strip_rect.height()),
                            ),
                            CornerRadius::same(2),
                            uncached_col,
                        );
                    }
                }
            }

            // Footer meta row.
            let blocks = loaded.map_or(0, |s| s.block_summaries.len());
            let pct_label = loaded
                .and_then(|s| s.projection.context.last_input_tokens)
                .map_or_else(String::new, |used| {
                    let w = app.top_bar.context_window.max(1);
                    format!("{:.1}%", (used as f64 / w as f64) * 100.0)
                });
            egui::Sides::new().spacing(8.0).shrink_left().show(
                ui,
                |ui| {
                    ui.label(
                        RichText::new(if blocks == 1 {
                            "1 block".to_owned()
                        } else {
                            format!("{blocks} blocks")
                        })
                        .monospace()
                        .small()
                        .color(theme.fg_muted),
                    );
                },
                |ui| {
                    if !pct_label.is_empty() {
                        ui.label(
                            RichText::new(pct_label)
                                .monospace()
                                .small()
                                .color(theme.fg_muted),
                        );
                    }
                },
            );
        });

    if let Some(decision) = inline_decision {
        actions.push(MissionAction::DecideApproval {
            session_id: item.session_id,
            decision,
        });
        return;
    }

    let click_resp = ui
        .interact(prepared.response.rect, card_id, Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    if click_resp.hovered() && !needs_attn {
        ui.painter().rect_stroke(
            prepared.response.rect,
            CornerRadius::same(4),
            Stroke::new(1.0, theme.border_strong),
            egui::StrokeKind::Inside,
        );
    }
    if click_resp.clicked() {
        actions.push(MissionAction::OpenSession(item.session_id));
    }
}
