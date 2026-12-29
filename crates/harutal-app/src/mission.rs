//! Zoomable Mission Control grid (`Pillar B`, `Ctrl+0`).
//!
//! Displays every real session in the active workspace as a tile with status dot, elapsed time,
//! live summary, compact mini context strip, and a `Review request…` action that opens a bound
//! full approval review.

use egui::{
    CornerRadius, EventFilter, FocusDirection, Id, Key, Margin, Modifiers, RichText, ScrollArea,
    Sense, Stroke, Ui,
};
use egui_phosphor::regular as icon;
use harutal_core::ids::{ApprovalId, SessionId};
use harutal_core::policy::ApprovalDecision;

use crate::approval_card::{
    ApprovalCardData, no_sandbox_caveat, paint_kbd_hint, reason_text,
    show_approval_header_and_arguments,
};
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
    /// Resolve one exact pending approval from its review.
    DecideApproval {
        /// Session owning the approval gate.
        session_id: SessionId,
        /// Exact approval identifier displayed in the review.
        approval_id: ApprovalId,
        /// Allow once or deny.
        decision: ApprovalDecision,
    },
}

/// Session and approval identifiers a Mission Control review is bound to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MissionApprovalTarget {
    /// Session that owns the pending approval.
    pub session_id: SessionId,
    /// Exact pending approval identifier shown in the review.
    pub approval_id: ApprovalId,
}

/// Which review control currently holds keyboard focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ReviewButton {
    /// Approve only this exact call.
    AllowOnce,
    /// Reject this call.
    Deny,
    /// Close the review without deciding.
    #[default]
    Close,
}

impl ReviewButton {
    #[must_use]
    const fn index(self) -> usize {
        match self {
            Self::AllowOnce => 0,
            Self::Deny => 1,
            Self::Close => 2,
        }
    }

    #[must_use]
    const fn from_index(index: usize) -> Option<Self> {
        match index {
            0 => Some(Self::AllowOnce),
            1 => Some(Self::Deny),
            2 => Some(Self::Close),
            _ => None,
        }
    }

    #[must_use]
    const fn next(self) -> Self {
        match self {
            Self::AllowOnce => Self::Deny,
            Self::Deny => Self::Close,
            Self::Close => Self::AllowOnce,
        }
    }

    #[must_use]
    const fn previous(self) -> Self {
        match self {
            Self::AllowOnce => Self::Close,
            Self::Deny => Self::AllowOnce,
            Self::Close => Self::Deny,
        }
    }

    #[must_use]
    const fn label(self) -> &'static str {
        match self {
            Self::AllowOnce => "Allow once",
            Self::Deny => "Deny",
            Self::Close => "Close review",
        }
    }
}

/// Persistent state for Mission Control's full approval review.
///
/// The review stays bound to one session and approval identifier. If that pending approval
/// disappears or is replaced, the review closes instead of retargeting the next request.
#[derive(Debug, Default)]
pub struct MissionApprovalReviewState {
    target: Option<MissionApprovalTarget>,
    focused: ReviewButton,
    needs_initial_focus: bool,
    previous_focus: Option<Id>,
    button_ids: [Option<Id>; 3],
}

impl MissionApprovalReviewState {
    /// Returns the session and approval identifier currently under review.
    #[must_use]
    pub fn target(&self) -> Option<MissionApprovalTarget> {
        self.target
    }

    /// Returns whether a full approval review is open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.target.is_some()
    }

    fn open(&mut self, target: MissionApprovalTarget, ctx: &egui::Context) {
        if self.target == Some(target) {
            return;
        }
        let focused = ctx.memory(|memory| memory.focused());
        let focused_review_button = focused.is_some_and(|id| {
            self.button_ids
                .iter()
                .flatten()
                .any(|button_id| *button_id == id)
        });
        if !focused_review_button {
            self.previous_focus = focused;
        }
        self.target = Some(target);
        self.focused = ReviewButton::Close;
        self.needs_initial_focus = true;
        self.button_ids = [None; 3];
    }

    /// Closes the review without deciding and restores the previously focused widget.
    pub fn close(&mut self, ctx: &egui::Context) {
        if self.target.is_none() {
            return;
        }
        self.restore_focus(ctx);
        self.reset();
    }

    fn reset(&mut self) {
        self.target = None;
        self.focused = ReviewButton::Close;
        self.needs_initial_focus = false;
        self.previous_focus = None;
        self.button_ids = [None; 3];
    }

    fn restore_focus(&self, ctx: &egui::Context) {
        let current = ctx.memory(|memory| memory.focused());
        let previous_is_review_button = self.previous_focus.is_some_and(|id| {
            self.button_ids
                .iter()
                .flatten()
                .any(|button_id| *button_id == id)
        });
        match self.previous_focus {
            Some(previous) if !previous_is_review_button => {
                ctx.memory_mut(|memory| memory.request_focus(previous));
            }
            _ => {
                if let Some(current_id) = current {
                    ctx.memory_mut(|memory| memory.surrender_focus(current_id));
                }
            }
        }
    }
}

/// Renders the full-width Mission Control overview for the open workspace.
pub fn show_mission_control(
    ui: &mut Ui,
    app: &AppViewModel,
    theme: &HarutalTheme,
    review: &mut MissionApprovalReviewState,
) -> Vec<MissionAction> {
    let mut actions = Vec::new();
    let now = jiff::Timestamp::now();

    ScrollArea::vertical()
        .id_salt("harutal_mission_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            crate::os_theme::centered_column(ui, 1080.0, 24.0, |ui| {
                ui.add_space(16.0);
                ui.spacing_mut().item_spacing.y = 12.0;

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
                                    "Click any session to zoom in, or review pending approvals before allowing.",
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
                    let head_x = ui.available_rect_before_wrap().x_range();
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
                        head_x,
                        head_resp.response.rect.bottom() + 2.0,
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

                // Responsive card grid (min ~300 px per tile). Rows are laid out top-aligned
                // explicitly so tiles sit tight under the header instead of being vertically
                // centered inside a tall `egui::Grid` cell.
                ui.spacing_mut().item_spacing.y = 8.0;
                let avail_w = ui.available_width().max(260.0);
                let gap = 12.0;
                let cols = ((avail_w + gap) / 320.0).floor().clamp(1.0, 3.0) as usize;
                let tile_w = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32).max(220.0);

                // Group child subagents under their root session tiles when the root is present.
                let listed_ids: std::collections::BTreeSet<SessionId> =
                    app.sessions.iter().map(|item| item.session_id).collect();
                let top_level_sessions: Vec<&SessionListItem> = app
                    .sessions
                    .iter()
                    .filter(|item| {
                        !item
                            .lineage
                            .as_ref()
                            .is_some_and(|lineage| listed_ids.contains(&lineage.root_session_id))
                    })
                    .collect();

                for row in top_level_sessions.chunks(cols) {
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for item in row {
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
                                        review,
                                        &mut actions,
                                    );
                                },
                            );
                        }
                    });
                    ui.add_space(gap);
                }

                ui.add_space(24.0);
            });
        });

    show_mission_approval_review(ui.ctx(), app, theme, review, &mut actions);
    actions
}

#[expect(
    clippy::too_many_arguments,
    reason = "tile rendering needs session metadata, theme, review state, and action sink"
)]
fn render_session_tile(
    ui: &mut Ui,
    app: &AppViewModel,
    item: &SessionListItem,
    theme: &HarutalTheme,
    now: jiff::Timestamp,
    tile_w: f32,
    review: &mut MissionApprovalReviewState,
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
    let mut control_used = false;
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
                let review_data = ApprovalCardData::from_pending(approval);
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
                        if let Some(data) = &review_data {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("Reason: {}", reason_text(data)))
                                        .small()
                                        .color(theme.fg_sec),
                                )
                                .wrap(),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(
                                        "Review the complete command and working directory before allowing.",
                                    )
                                    .small()
                                    .color(theme.fg_muted),
                                )
                                .wrap(),
                            );
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                if ui
                                    .add(theme.primary_button("Review request…"))
                                    .clicked()
                                {
                                    review.open(
                                        MissionApprovalTarget {
                                            session_id: item.session_id,
                                            approval_id: data.approval_id,
                                        },
                                        ui.ctx(),
                                    );
                                    control_used = true;
                                }
                                if ui
                                    .add(theme.danger_outline_button("Deny").with_icon(icon::X))
                                    .clicked()
                                {
                                    actions.push(MissionAction::DecideApproval {
                                        session_id: item.session_id,
                                        approval_id: data.approval_id,
                                        decision: ApprovalDecision::Deny,
                                    });
                                    control_used = true;
                                }
                            });
                        } else {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(
                                        "Waiting for host approval details before a decision is possible.",
                                    )
                                    .small()
                                    .color(theme.fg_muted),
                                )
                                .wrap(),
                            );
                        }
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

            // Child subagents grouped under this root tile (ADR 0049).
            let children = app.child_sessions(item.session_id);
            if !children.is_empty() {
                ui.add_space(2.0);
                let line_x = ui.available_rect_before_wrap().x_range();
                let line_y = ui.cursor().top();
                ui.painter()
                    .hline(line_x, line_y, Stroke::new(1.0, theme.hairline));
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!("Subagents ({})", children.len()))
                        .small()
                        .color(theme.fg_muted),
                );
                for child in children {
                    let child_loaded = app.session(child.session_id);
                    let child_needs_approval = child_loaded
                        .and_then(|s| s.pending_approval())
                        .is_some();
                    let child_dot = if child_needs_approval {
                        theme.warn
                    } else if child.running {
                        theme.accent
                    } else {
                        mix_color(theme.fg_muted, theme.win_bg, 0.35)
                    };
                    let depth = child
                        .lineage
                        .as_ref()
                        .map_or(1, |lineage| lineage.depth.get())
                        .min(3);
                    let name = child
                        .lineage
                        .as_ref()
                        .map(|lineage| lineage.name.to_string())
                        .or_else(|| child.title.clone())
                        .unwrap_or_else(|| "subagent".to_owned());
                    let branch = child
                        .lineage
                        .as_ref()
                        .and_then(|lineage| lineage.workspace.branch())
                        .map(|branch| branch.as_ref().to_owned());
                    let row_id = ui
                        .scope_id()
                        .with(("mission_subagent_row", child.session_id));
                    let mut row_frame = egui::Frame::new()
                        .fill(if child_needs_approval {
                            theme.warn_soft
                        } else {
                            theme.win_alt
                        })
                        .stroke(Stroke::new(
                            1.0,
                            if child_needs_approval {
                                theme.warn_border
                            } else {
                                theme.hairline
                            },
                        ))
                        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                        .inner_margin(Margin::symmetric(8, 4))
                        .begin(ui);
                    {
                        let content_ui = &mut row_frame.content_ui;
                        content_ui.set_min_width(content_ui.available_width());
                        content_ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if depth > 1 {
                                ui.add_space(8.0 * (depth - 1) as f32);
                            }
                            let (dot_rect, _) =
                                ui.allocate_exact_size(egui::vec2(6.0, 6.0), Sense::hover());
                            ui.painter()
                                .rect_filled(dot_rect, CornerRadius::same(1), child_dot);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&name).small().strong().color(theme.fg),
                                )
                                .truncate(),
                            );
                            if let Some(branch_name) = &branch {
                                let badge = match branch_name.rsplit('/').next() {
                                    Some(tail) if tail == name => "worktree",
                                    Some(tail) => tail,
                                    None => "worktree",
                                };
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(badge)
                                            .monospace()
                                            .size(10.5)
                                            .color(theme.fg_muted),
                                    )
                                    .truncate(),
                                );
                            }
                            if child_needs_approval {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new("Approval")
                                                .small()
                                                .strong()
                                                .color(theme.warn),
                                        );
                                    },
                                );
                            }
                        });
                    }
                    let row_rect = row_frame.allocate_space(ui).rect;
                    let row_resp = ui
                        .interact(row_rect, row_id, Sense::click())
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    if row_resp.hovered() && !child_needs_approval {
                        row_frame.frame.fill = theme.hover_surface;
                    }
                    row_frame.paint(ui);
                    if row_resp.clicked() {
                        actions.push(MissionAction::OpenSession(child.session_id));
                        control_used = true;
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

    if control_used {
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

fn show_mission_approval_review(
    ctx: &egui::Context,
    app: &AppViewModel,
    theme: &HarutalTheme,
    review: &mut MissionApprovalReviewState,
    actions: &mut Vec<MissionAction>,
) {
    let Some(target) = review.target() else {
        return;
    };
    let data = app
        .session(target.session_id)
        .and_then(|session| {
            session
                .pending_approvals
                .iter()
                .find(|pending| pending.approval_id == Some(target.approval_id))
        })
        .and_then(ApprovalCardData::from_pending);
    let Some(data) = data else {
        // The displayed approval was cancelled, replaced, or its session disappeared.
        review.close(ctx);
        return;
    };

    if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
        review.close(ctx);
        return;
    }

    let focused_before = ctx.memory(|memory| memory.focused());
    let review_has_focus = focused_before.is_some_and(|id| {
        review
            .button_ids
            .iter()
            .flatten()
            .any(|button_id| *button_id == id)
    });
    if let Some(index) = review
        .button_ids
        .iter()
        .position(|id| *id == focused_before)
        && let Some(button) = ReviewButton::from_index(index)
    {
        review.focused = button;
    }

    let mut keyboard_outcome: Option<ReviewButton> = None;
    let mut focus_move: Option<ReviewButton> = None;
    if review_has_focus {
        let enter = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter));
        let shift_tab = ctx.input_mut(|input| input.consume_key(Modifiers::SHIFT, Key::Tab));
        let tab = !shift_tab && ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Tab));
        if enter {
            keyboard_outcome = Some(review.focused);
        } else if shift_tab {
            focus_move = Some(review.focused.previous());
        } else if tab {
            focus_move = Some(review.focused.next());
        }
        if enter || shift_tab || tab {
            ctx.memory_mut(|memory| memory.move_focus(FocusDirection::None));
        }
    }
    if let Some(button) = focus_move {
        review.focused = button;
    }

    let viewport = ctx.content_rect();
    let max_w = (viewport.width() - 48.0).clamp(260.0, 720.0);
    let args_max_height = (viewport.height() * 0.30).clamp(96.0, 240.0);
    let caveat = no_sandbox_caveat(&data.prompt.call);
    let mut clicked: Option<ReviewButton> = None;
    let mut button_ids: [Option<Id>; 3] = [None; 3];

    egui::Modal::new(Id::unique("harutal_mission_approval_review")).show(ctx, |ui| {
        ui.set_max_width(max_w);
        ui.set_min_width(max_w.min(ui.available_width()));
        ui.spacing_mut().item_spacing.y = 8.0;
        ui.label(
            RichText::new("Review request before allowing")
                .strong()
                .color(theme.fg),
        );
        show_approval_header_and_arguments(
            ui,
            theme,
            &data,
            args_max_height,
            "harutal_mission_review_args",
        );
        ui.add(egui::Label::new(RichText::new(&caveat).small().color(theme.warn)).wrap());
        ui.add(
            egui::Label::new(
                RichText::new(
                    "Allow once approves only this call in the displayed session. It does not create a session-wide grant.",
                )
                .small()
                .color(theme.fg_muted),
            )
            .wrap(),
        );

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let allow_once = ui.add(theme.primary_button(ReviewButton::AllowOnce.label()));
            if allow_once.clicked() {
                clicked = Some(ReviewButton::AllowOnce);
            }
            let deny = ui.add(theme.danger_outline_button(ReviewButton::Deny.label()));
            if deny.clicked() {
                clicked = Some(ReviewButton::Deny);
            }
            let close = ui.add(theme.secondary_button(ReviewButton::Close.label()));
            if close.clicked() {
                clicked = Some(ReviewButton::Close);
            }
            button_ids = [Some(allow_once.id), Some(deny.id), Some(close.id)];

            if ui.available_width() > 260.0 {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    for (key, action) in [("Tab", "cycle"), ("Esc", "close"), ("Enter", "activate")]
                    {
                        paint_kbd_hint(ui, theme, key, action);
                    }
                });
            }
        });
    });
    review.button_ids = button_ids;

    let outcome = keyboard_outcome.or(clicked);
    if let Some(button) = outcome {
        match button {
            ReviewButton::AllowOnce => actions.push(MissionAction::DecideApproval {
                session_id: target.session_id,
                approval_id: target.approval_id,
                decision: ApprovalDecision::Once,
            }),
            ReviewButton::Deny => actions.push(MissionAction::DecideApproval {
                session_id: target.session_id,
                approval_id: target.approval_id,
                decision: ApprovalDecision::Deny,
            }),
            ReviewButton::Close => {}
        }
        review.close(ctx);
        return;
    }

    let focused_after = ctx.memory(|memory| memory.focused());
    let focused_index = review.button_ids.iter().position(|id| *id == focused_after);
    let needs_initial_focus = review.needs_initial_focus;
    if needs_initial_focus {
        // egui focuses the first widget in a new modal; keep the non-deciding control focused
        // until the user explicitly navigates to Allow once.
        review.focused = ReviewButton::Close;
        review.needs_initial_focus = false;
    } else if focus_move.is_none()
        && let Some(index) = focused_index
        && let Some(button) = ReviewButton::from_index(index)
    {
        review.focused = button;
    }
    let target_index = review.focused.index();
    if let Some(target_id) = review.button_ids.get(target_index).copied().flatten() {
        if needs_initial_focus || focus_move.is_some() || focused_index.is_none() {
            ctx.memory_mut(|memory| memory.request_focus(target_id));
        }
        ctx.memory_mut(|memory| {
            memory.set_focus_lock_filter(
                target_id,
                EventFilter {
                    tab: true,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                },
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
    use harutal_agent::SecretRedactor;
    use harutal_core::content::UserContentPart;
    use harutal_core::events::{EventEnvelope, SessionEvent};
    use harutal_core::ids::{CallId, Seq, TurnId};
    use harutal_core::policy::SessionGrantKey;
    use harutal_core::tools::{HostToolCall, ShellExecArgs};

    use super::*;
    use crate::view_model::{PreviewRole, SessionViewModel};

    struct MissionState {
        app: AppViewModel,
        theme: HarutalTheme,
        review: MissionApprovalReviewState,
        actions: Vec<MissionAction>,
    }

    fn approval_id(sec: u64) -> ApprovalId {
        ApprovalId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, sec, 0))
    }

    fn redact_approval_event(event: &mut SessionEvent, redactor: &SecretRedactor) {
        if let SessionEvent::ApprovalRequested {
            call,
            grant_key,
            reason,
            ..
        } = event
        {
            if let HostToolCall::ShellExec(args) = call {
                redactor.redact_in_place(&mut args.command);
                if let Some(cwd) = &mut args.cwd {
                    redactor.redact_in_place(cwd);
                }
            }
            if let SessionGrantKey::ShellExec {
                command,
                resolved_cwd,
            } = grant_key
            {
                redactor.redact_in_place(command);
                let original = resolved_cwd.display().to_string();
                let redacted = redactor.redact(&original);
                if redacted != original {
                    *resolved_cwd = PathBuf::from(redacted);
                }
            }
            if let Some(reason) = reason {
                redactor.redact_in_place(reason);
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "fixture builder mirrors the approval payload fields in one call"
    )]
    fn pending_session(
        title: &str,
        command: &str,
        raw_cwd: &str,
        resolved_cwd: &str,
        reason: &str,
        updated_sec: i64,
        approval_sec: u64,
        redactor: &SecretRedactor,
    ) -> (SessionId, SessionListItem, SessionViewModel, ApprovalId) {
        let session_id = SessionId::from_u128(uuid::Uuid::now_v7().as_u128());
        let approval_id = approval_id(approval_sec);
        let turn_id = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, approval_sec, 0));
        let call_id = CallId::try_new(format!("call_{approval_sec}")).unwrap();
        let call = HostToolCall::ShellExec(ShellExecArgs {
            command: command.to_owned(),
            cwd: Some(raw_cwd.to_owned()),
            timeout_ms: Some(5_000),
        });
        let ts = jiff::Timestamp::from_second(updated_sec).unwrap();
        let mut events = vec![
            EventEnvelope::new(Seq(0), ts, SessionEvent::TurnStart { turn_id }),
            EventEnvelope::new(
                Seq(1),
                ts,
                SessionEvent::UserMessage {
                    turn_id,
                    content: vec![UserContentPart::Text {
                        text: title.to_owned(),
                    }],
                },
            ),
            EventEnvelope::new(
                Seq(2),
                ts,
                SessionEvent::ApprovalRequested {
                    approval_id,
                    call_id,
                    call: call.clone(),
                    grant_key: SessionGrantKey::shell_exec(command, resolved_cwd),
                    reason: Some(reason.to_owned()),
                },
            ),
        ];
        for event in &mut events {
            redact_approval_event(&mut event.event, redactor);
        }
        let workspace = PathBuf::from("/tmp/mission-workspace");
        let item = SessionListItem {
            session_id,
            workspace: workspace.clone(),
            created_at: ts,
            updated_at: ts,
            preview: Some(title.to_owned()),
            preview_role: Some(PreviewRole::User),
            title: Some(title.to_owned()),
            running: true,
            lineage: None,
        };
        let view = SessionViewModel::from_events(session_id, workspace, &events);
        (session_id, item, view, approval_id)
    }

    struct TwoSessionFixture {
        app: AppViewModel,
        alpha_id: SessionId,
        alpha_approval: ApprovalId,
        alpha_command: String,
        alpha_cwd: String,
        beta_command: String,
        beta_cwd: String,
    }

    fn two_session_app() -> TwoSessionFixture {
        let redactor = SecretRedactor::new(["top-secret-canary"]).unwrap();
        let raw_alpha_command =
            "printf 'top-secret-canary alpha one\\nalpha two\\nalpha three'\npwd".to_owned();
        let alpha_command = redactor.redact(&raw_alpha_command);
        assert!(alpha_command.contains("[REDACTED]"));
        assert!(!alpha_command.contains("top-secret-canary"));
        let beta_command = "printf 'beta one\\nbeta two\\nbeta three'\npwd".to_owned();
        let (alpha_id, alpha_item, alpha_view, alpha_approval) = pending_session(
            "Alpha session",
            &raw_alpha_command,
            "./alpha-subdir",
            "/tmp/mission-workspace/alpha-subdir",
            "Run the alpha multiline check",
            200,
            20,
            &redactor,
        );
        let (_, beta_item, beta_view, _) = pending_session(
            "Beta session",
            &beta_command,
            "./beta-subdir",
            "/tmp/mission-workspace/beta-subdir",
            "Run the beta multiline check",
            100,
            21,
            &redactor,
        );
        let mut app = AppViewModel::new();
        app.open_workspace(PathBuf::from("/tmp/mission-workspace"));
        app.set_sessions(vec![alpha_item, beta_item]);
        app.upsert_session(alpha_view);
        app.upsert_session(beta_view);
        app.select_session(alpha_id);
        TwoSessionFixture {
            app,
            alpha_id,
            alpha_approval,
            alpha_command,
            alpha_cwd: "/tmp/mission-workspace/alpha-subdir".to_owned(),
            beta_command,
            beta_cwd: "/tmp/mission-workspace/beta-subdir".to_owned(),
        }
    }

    fn mission_harness(
        app: AppViewModel,
        width: f32,
        height: f32,
    ) -> Harness<'static, MissionState> {
        Harness::builder()
            .with_size(egui::Vec2::new(width, height))
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, state| {
                    let actions =
                        show_mission_control(ui, &state.app, &state.theme, &mut state.review);
                    state.actions.extend(actions);
                },
                MissionState {
                    app,
                    theme: HarutalTheme::breeze_dark(),
                    review: MissionApprovalReviewState::default(),
                    actions: Vec::new(),
                },
            )
    }

    fn text_shape_positions(
        shapes: &[egui::epaint::ClippedShape],
        needle: &str,
    ) -> Vec<egui::Pos2> {
        fn walk(shape: &egui::epaint::Shape, needle: &str, out: &mut Vec<egui::Pos2>) {
            match shape {
                egui::epaint::Shape::Text(text) => {
                    if text.galley.text().contains(needle) {
                        out.push(text.pos);
                    }
                }
                egui::epaint::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, needle, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in shapes {
            walk(&clipped.shape, needle, &mut out);
        }
        out
    }

    fn open_first_review(harness: &mut Harness<'_, MissionState>) {
        harness
            .get_all_by_label("Review request…")
            .next()
            .expect("tile review button")
            .click_accesskit();
        harness.step();
        harness.step();
        assert!(harness.state().review.is_open(), "review should open");
    }

    #[test]
    fn tile_shows_compact_fields_without_direct_allow_at_wide_and_portrait_widths() {
        for (width, height) in [(1440.0, 900.0), (480.0, 800.0)] {
            let fixture = two_session_app();
            let mut harness = mission_harness(fixture.app, width, height);
            harness.step();
            harness.step();

            assert_eq!(
                harness.query_all_by_label("Review request…").count(),
                2,
                "each pending tile offers a full review"
            );
            assert!(
                harness.query_by_label("Allow once").is_none(),
                "tiles never expose a direct allow action at {width}px"
            );
            assert!(
                harness
                    .query_all_by_label("Secrets redacted")
                    .next()
                    .is_some(),
                "tiles state redaction at {width}px"
            );
            assert!(
                harness
                    .query_all_by_label_contains("Reason: Run the alpha multiline check")
                    .next()
                    .is_some()
            );
            assert!(
                harness
                    .query_all_by_label_contains("Reason: Run the beta multiline check")
                    .next()
                    .is_some()
            );
            assert!(harness.query_by_label("Alpha session").is_some());
            assert!(harness.query_by_label("Beta session").is_some());
            assert!(
                harness
                    .query_by_label(fixture.alpha_command.as_str())
                    .is_none(),
                "full multiline command is not readable before opening review"
            );
            assert!(
                harness
                    .query_by_label(fixture.beta_command.as_str())
                    .is_none()
            );
            assert!(harness.query_by_label(fixture.alpha_cwd.as_str()).is_none());
            assert!(harness.query_by_label(fixture.beta_cwd.as_str()).is_none());
            for node in harness.query_all_by_label("Review request…") {
                assert!(
                    node.rect().right() <= width - 1.0,
                    "review button {:?} clipped at {width}px",
                    node.rect()
                );
            }
        }
    }

    #[test]
    fn review_shows_complete_redacted_details_without_session_grant() {
        let fixture = two_session_app();
        let mut harness = mission_harness(fixture.app, 1440.0, 900.0);
        harness.step();
        open_first_review(&mut harness);

        assert!(
            harness
                .query_all_by_label("Tool: shell.exec")
                .next()
                .is_some()
        );
        assert!(
            harness
                .query_all_by_label_contains("Reason: Run the alpha multiline check")
                .next()
                .is_some()
        );
        assert!(
            harness
                .query_by_label(fixture.alpha_command.as_str())
                .is_some(),
            "review shows the complete multiline command"
        );
        assert!(
            harness.query_by_label(fixture.alpha_cwd.as_str()).is_some(),
            "review shows the resolved working directory from the host grant key"
        );
        assert!(
            harness
                .query_all_by_label("Secrets redacted")
                .next()
                .is_some()
        );
        assert!(
            harness
                .query_all_by_label_contains("No OS sandbox: this command runs as /bin/bash")
                .next()
                .is_some()
        );
        assert!(
            harness
                .query_all_by_label_contains("does not create a session-wide grant")
                .next()
                .is_some()
        );
        assert!(harness.query_all_by_label("Allow once").next().is_some());
        assert!(harness.query_all_by_label("Deny").next().is_some());
        assert!(harness.query_all_by_label("Close review").next().is_some());
        assert!(
            harness.query_by_label("Allow for session").is_none(),
            "Mission Control review must not add a session-wide grant control"
        );
        assert!(
            harness
                .query_all_by_label_contains("top-secret-canary")
                .next()
                .is_none(),
            "rendered output never contains an unredacted secret"
        );
        assert!(
            harness
                .query_all_by_label_contains("[REDACTED]")
                .next()
                .is_some(),
            "the canary passed through the host redactor and renders as [REDACTED]"
        );
    }

    #[test]
    fn review_long_arguments_scroll_inside_a_bounded_modal() {
        let long_command = (0..120)
            .map(|index| {
                format!("echo line-{index:03} with enough words to occupy the argument well")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let (session_id, item, view, _) = pending_session(
            "Long command session",
            &long_command,
            "./long-subdir",
            "/tmp/mission-workspace/long-subdir",
            "Run the long multiline check",
            200,
            42,
            &SecretRedactor::empty(),
        );
        let mut app = AppViewModel::new();
        app.open_workspace(PathBuf::from("/tmp/mission-workspace"));
        app.set_sessions(vec![item]);
        app.upsert_session(view);
        app.select_session(session_id);
        let mut harness = mission_harness(app, 1440.0, 900.0);
        harness.step();
        open_first_review(&mut harness);

        let close = harness.get_by_label("Close review").rect();
        assert!(
            close.top() >= 0.0 && close.bottom() <= 900.0,
            "bounded review modal must stay inside the viewport: {close:?}"
        );
        let tool = harness.get_by_label("Tool: shell.exec").rect();
        let before = text_shape_positions(&harness.output().shapes, "line-000");
        assert!(
            !before.is_empty(),
            "the long argument text is rendered inside the review"
        );
        let pointer = egui::Pos2::new(720.0, tool.bottom() + 40.0);
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(pointer));
        harness.input_mut().events.push(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -240.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: egui::Modifiers::NONE,
        });
        harness.step();
        harness.step();
        let after = text_shape_positions(&harness.output().shapes, "line-000");
        assert!(
            !after.is_empty(),
            "the scrolled argument text remains rendered"
        );
        assert!(
            after[0].y < before[0].y,
            "the long argument well must scroll: before={:?}, after={:?}",
            before[0],
            after[0]
        );
        let close_after = harness.get_by_label("Close review").rect();
        assert!(
            close_after.top() >= 0.0 && close_after.bottom() <= 900.0,
            "scrolling stays inside the bounded argument well: {close_after:?}"
        );
    }

    #[test]
    fn review_keyboard_navigation_emits_exactly_one_bound_decision() {
        let fixture = two_session_app();
        let alpha_id = fixture.alpha_id;
        let alpha_approval = fixture.alpha_approval;
        let mut harness = mission_harness(fixture.app, 1440.0, 900.0);
        harness.step();
        open_first_review(&mut harness);

        assert_eq!(
            harness.state().review.focused,
            ReviewButton::Close,
            "review opens with the non-deciding control focused"
        );
        harness.key_press(Key::Tab);
        harness.step();
        assert_eq!(harness.state().review.focused, ReviewButton::AllowOnce);
        harness.key_press(Key::Tab);
        harness.step();
        assert_eq!(harness.state().review.focused, ReviewButton::Deny);
        harness.key_press_modifiers(Modifiers::SHIFT, Key::Tab);
        harness.step();
        assert_eq!(harness.state().review.focused, ReviewButton::AllowOnce);

        harness.key_press(Key::Enter);
        harness.step();
        harness.step();
        assert!(!harness.state().review.is_open());
        let decisions: Vec<_> = harness
            .state()
            .actions
            .iter()
            .filter_map(|action| match action {
                MissionAction::DecideApproval {
                    session_id,
                    approval_id,
                    decision,
                } => Some((*session_id, *approval_id, *decision)),
                _ => None,
            })
            .collect();
        assert_eq!(
            decisions,
            vec![(alpha_id, alpha_approval, ApprovalDecision::Once)],
            "one decision bound to the displayed session and approval id"
        );

        // Escape closes the review without deciding.
        let fixture = two_session_app();
        let mut harness = mission_harness(fixture.app, 1440.0, 900.0);
        harness.step();
        open_first_review(&mut harness);
        harness.key_press(Key::Escape);
        harness.step();
        harness.step();
        assert!(!harness.state().review.is_open());
        assert!(harness.state().actions.is_empty());
    }

    #[test]
    fn review_closes_when_approval_is_cancelled_or_replaced() {
        let fixture = two_session_app();
        let alpha_id = fixture.alpha_id;
        let alpha_approval = fixture.alpha_approval;
        let mut harness = mission_harness(fixture.app, 1440.0, 900.0);
        harness.step();
        open_first_review(&mut harness);
        assert_eq!(
            harness.state().review.target(),
            Some(MissionApprovalTarget {
                session_id: alpha_id,
                approval_id: alpha_approval,
            })
        );

        harness
            .state_mut()
            .app
            .session_mut(alpha_id)
            .unwrap()
            .pending_approvals
            .clear();
        harness.step();
        harness.step();
        assert!(
            !harness.state().review.is_open(),
            "cancelling the displayed request closes the review"
        );
        assert!(harness.state().actions.is_empty());

        // Reopen and replace the request with a different approval id while details are open.
        let (_, _, replacement_view, replacement_id) = pending_session(
            "Alpha session",
            "echo replacement",
            "./alpha-subdir",
            "/tmp/mission-workspace/alpha-subdir",
            "Replacement approval",
            200,
            99,
            &SecretRedactor::empty(),
        );
        let replacement_pending = replacement_view.pending_approval().unwrap().clone();
        harness
            .state_mut()
            .app
            .session_mut(alpha_id)
            .unwrap()
            .pending_approvals = vec![replacement_pending.clone()];
        harness.step();
        harness.step();
        open_first_review(&mut harness);
        assert_eq!(
            harness.state().review.target().unwrap().approval_id,
            replacement_id
        );

        let another_id = approval_id(120);
        let mut another_pending = replacement_pending;
        another_pending.approval_id = Some(another_id);
        another_pending.reason = Some("Another approval".to_owned());
        harness
            .state_mut()
            .app
            .session_mut(alpha_id)
            .unwrap()
            .pending_approvals = vec![another_pending];
        harness.step();
        harness.step();
        assert!(
            !harness.state().review.is_open(),
            "replacing the displayed approval closes the stale review"
        );
        assert!(harness.state().actions.is_empty());

        // Clicking the fresh tile opens the replacement id, never the old one.
        open_first_review(&mut harness);
        assert_eq!(
            harness.state().review.target().unwrap().approval_id,
            another_id
        );
        harness.get_by_label("Allow once").click_accesskit();
        harness.step();
        harness.step();
        let decision = harness
            .state()
            .actions
            .iter()
            .find_map(|action| match action {
                MissionAction::DecideApproval {
                    approval_id,
                    decision,
                    ..
                } => Some((*approval_id, *decision)),
                _ => None,
            })
            .expect("decision action");
        assert_eq!(decision, (another_id, ApprovalDecision::Once));
    }
}
