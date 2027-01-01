//! Non-modal right-anchored Warnings & Diagnostics drawer (ADR 0041 amendment).
//!
//! Renders a pure read-only projection over host-provided `AppWarning` diagnostics
//! (*App & Workspace*) and the active session's durable `diagnostic/warning` events
//! (*This Session*, grouped by *Session start* and *Turn N*, preserving contiguous
//! `provider_items_dropped` aggregation). Read state is strictly UI-only and never rewrites
//! the session event log.

use std::collections::{BTreeMap, BTreeSet};

use egui::{Color32, CornerRadius, Margin, Order, Rect, RichText, ScrollArea, Sense, Stroke, Ui};
use egui_phosphor::regular as icon;
use harutal_core::error::{
    DiagnosticWarning, ProviderItemDropDetail, SessionDiagnostic, provider_items_dropped_text,
};
use harutal_core::skills::{AppWarning, AppWarningAction};
use harutal_store::projection::UiTimelineItem;

use crate::os_theme::{CORNER_RADIUS_PX, HarutalTheme};
use crate::timeline::cards::diagnostic_warning_text;
use crate::view_model::SessionViewModel;

/// Active scope filter inside the Warnings drawer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WarningsFilter {
    /// Show both App & Workspace diagnostics and current-session warnings.
    #[default]
    All,
    /// Show only App & Workspace diagnostics.
    AppAndWorkspace,
    /// Show only the active session's durable warnings.
    ThisSession,
}

/// UI-only state for the non-modal Warnings & Diagnostics drawer.
#[derive(Debug, Default, Clone)]
pub struct WarningsDrawerState {
    /// Whether the drawer is currently visible.
    pub open: bool,
    /// Active source filter pill.
    pub filter: WarningsFilter,
    /// Deterministic warning IDs marked read in this GUI session (never persisted to session logs).
    pub read_ids: BTreeSet<String>,
    /// Expanded `provider_items_dropped` group IDs.
    pub expanded_drop_ids: BTreeSet<String>,
    /// Expanded app diagnostic detail IDs.
    pub expanded_app_ids: BTreeSet<String>,
    /// Latest host-provided app/workspace diagnostics from `warnings.app_diagnostics`.
    pub app_warnings: Vec<AppWarning>,
    /// Two-step confirmation guard for renaming `CLAUDE.md` to `AGENTS.md`.
    pub confirm_move_claude_md: bool,
    /// Optional inline error from an action inside the drawer.
    pub status_error: Option<String>,
}

/// Actions emitted by the Warnings drawer to the application shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WarningsDrawerAction {
    /// Close the drawer.
    Close,
    /// Scroll the session timeline to `turn_key` and expand its inline warnings disclosure.
    JumpToTurn {
        /// Zero-based turn key matching `timeline::rows::RowKind::TurnHeader`.
        turn_key: u64,
    },
    /// Open the Skills Browser.
    OpenSkills,
    /// Open Settings directly on the Providers tab for credential fixes.
    OpenCredentials,
    /// Execute the user-confirmed `CLAUDE.md` -> `AGENTS.md` rename.
    ConfirmMoveClaudeMd,
}

/// One warning item inside a session warning group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionWarningItem {
    /// Single typed diagnostic warning.
    Diagnostic {
        /// Stable deterministic UI ID.
        id: String,
        /// Typed diagnostic payload.
        warning: DiagnosticWarning,
    },
    /// Contiguous `provider_items_dropped` warnings folded into one expandable group.
    ProviderDrops {
        /// Stable deterministic UI ID.
        id: String,
        /// Total dropped items across the group.
        total: usize,
        /// Number of warning events folded together.
        records: usize,
        /// Counts grouped by reason string.
        reasons: BTreeMap<String, usize>,
        /// Per-message drop records when recorded by the host.
        details: Vec<(String, ProviderItemDropDetail)>,
    },
}

impl SessionWarningItem {
    /// Returns the deterministic UI ID for read-state tracking.
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Diagnostic { id, .. } | Self::ProviderDrops { id, .. } => id,
        }
    }
}

/// Group of durable session warnings belonging to session start or one turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionWarningGroup {
    /// `None` for session-start diagnostics before the first user turn, or `Some(turn_key)`.
    pub turn_key: Option<u64>,
    /// Display label (`Session start` or `Turn N`).
    pub label: String,
    /// Ordered warnings belonging to this group.
    pub items: Vec<SessionWarningItem>,
}

/// Projects durable `diagnostic/warning` events from `session.timeline` into grouped drawer entries.
#[must_use]
pub fn collect_session_warning_groups(session: &SessionViewModel) -> Vec<SessionWarningGroup> {
    let timeline = session.timeline();
    let mut groups: Vec<SessionWarningGroup> = Vec::new();
    let mut current_turn: Option<u64> = None;
    let mut turn_counter: u64 = 0;

    let mut index = 0;
    while index < timeline.len() {
        match &timeline[index] {
            UiTimelineItem::UserMessage { .. } => {
                current_turn = Some(turn_counter);
                turn_counter = turn_counter.saturating_add(1);
                index += 1;
            }
            UiTimelineItem::AssistantMessage { .. } if current_turn.is_none() => {
                current_turn = Some(turn_counter);
                turn_counter = turn_counter.saturating_add(1);
                index += 1;
            }
            UiTimelineItem::Diagnostic {
                seq,
                diagnostic: SessionDiagnostic::Warning(warning),
            } => {
                let id_prefix = format!("session:{}:seq:{}", session.session_id, seq.0);
                let item = if matches!(warning, DiagnosticWarning::ProviderItemsDropped { .. }) {
                    let mut total = 0usize;
                    let mut records = 0usize;
                    let mut reasons: BTreeMap<String, usize> = BTreeMap::new();
                    let mut details: Vec<(String, ProviderItemDropDetail)> = Vec::new();
                    while let Some(UiTimelineItem::Diagnostic {
                        diagnostic:
                            SessionDiagnostic::Warning(DiagnosticWarning::ProviderItemsDropped {
                                count,
                                reason,
                                details: entry_details,
                            }),
                        ..
                    }) = timeline.get(index)
                    {
                        total = total.saturating_add(*count);
                        records = records.saturating_add(1);
                        *reasons.entry(reason.clone()).or_default() += *count;
                        for detail in entry_details {
                            details.push((reason.clone(), detail.clone()));
                        }
                        index += 1;
                    }
                    SessionWarningItem::ProviderDrops {
                        id: format!("{id_prefix}:drops"),
                        total,
                        records,
                        reasons,
                        details,
                    }
                } else {
                    index += 1;
                    SessionWarningItem::Diagnostic {
                        id: id_prefix,
                        warning: warning.clone(),
                    }
                };
                if let Some(group) = groups.last_mut()
                    && group.turn_key == current_turn
                {
                    group.items.push(item);
                } else {
                    let label = match current_turn {
                        Some(key) => format!("Turn {}", key.saturating_add(1)),
                        None => "Session start".to_owned(),
                    };
                    groups.push(SessionWarningGroup {
                        turn_key: current_turn,
                        label,
                        items: vec![item],
                    });
                }
            }
            _ => {
                index += 1;
            }
        }
    }
    groups
}

impl WarningsDrawerState {
    /// Returns the total number of session + app/workspace warnings.
    #[must_use]
    pub fn total_count(&self, session: Option<&SessionViewModel>) -> usize {
        let session_count: usize = session
            .map(collect_session_warning_groups)
            .unwrap_or_default()
            .iter()
            .map(|group| group.items.len())
            .sum();
        self.app_warnings.len().saturating_add(session_count)
    }

    /// Returns the number of unread warnings across app/workspace diagnostics and the active session.
    #[must_use]
    pub fn unread_count(&self, session: Option<&SessionViewModel>) -> usize {
        let app_unread = self
            .app_warnings
            .iter()
            .filter(|warning| !self.read_ids.contains(&warning.id))
            .count();
        let session_unread: usize = session
            .map(collect_session_warning_groups)
            .unwrap_or_default()
            .iter()
            .flat_map(|group| &group.items)
            .filter(|item| !self.read_ids.contains(item.id()))
            .count();
        app_unread.saturating_add(session_unread)
    }

    /// Marks every currently known app/workspace and active-session warning read in UI-only state.
    pub fn mark_all_read(&mut self, session: Option<&SessionViewModel>) {
        for warning in &self.app_warnings {
            self.read_ids.insert(warning.id.clone());
        }
        if let Some(session) = session {
            for group in collect_session_warning_groups(session) {
                for item in group.items {
                    self.read_ids.insert(item.id().to_owned());
                }
            }
        }
    }
}

/// Renders the non-modal right-anchored Warnings & Diagnostics drawer below the top bar.
pub fn show_warnings_drawer(
    ctx: &egui::Context,
    theme: &HarutalTheme,
    viewport_rect: Rect,
    top_bar_bottom: f32,
    state: &mut WarningsDrawerState,
    session: Option<&SessionViewModel>,
) -> Vec<WarningsDrawerAction> {
    let mut actions = Vec::new();
    let drawer_w = 420.0_f32.min((viewport_rect.width() - 24.0).max(260.0));
    let drawer_top = top_bar_bottom.max(viewport_rect.top());
    let drawer_h = (viewport_rect.bottom() - drawer_top).max(160.0);
    let drawer_pos = egui::pos2(viewport_rect.right() - drawer_w, drawer_top);

    let session_groups = session
        .map(collect_session_warning_groups)
        .unwrap_or_default();
    let app_count = state.app_warnings.len();
    let session_count: usize = session_groups.iter().map(|group| group.items.len()).sum();
    let all_count = app_count.saturating_add(session_count);
    let unread = state.unread_count(session);

    egui::Area::new(egui::Id::unique("harutal_warnings_drawer"))
        .order(Order::Foreground)
        .fade_in(false)
        .fixed_pos(drawer_pos)
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(theme.win_alt)
                .stroke(Stroke::new(1.0, theme.border_strong))
                .inner_margin(Margin::ZERO)
                .show(ui, |ui| {
                    ui.set_width(drawer_w);
                    ui.set_height(drawer_h);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;

                        // Header bar.
                        egui::Frame::new()
                            .fill(theme.view_bg)
                            .inner_margin(Margin::symmetric(12, 10))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    ui.label(
                                        RichText::new("Warnings")
                                            .strong()
                                            .size(theme.body_px() + 1.0)
                                            .color(theme.fg),
                                    );
                                    if unread > 0 {
                                        theme.paint_pill(
                                            ui,
                                            &format!("{unread} unread"),
                                            theme.warn,
                                            theme.warn_soft,
                                            theme.warn_border,
                                        );
                                    }
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.spacing_mut().item_spacing.x = 4.0;
                                            let close = ui.add(
                                                theme
                                                    .quiet_button("Close warnings", false)
                                                    .icon_only(icon::X)
                                                    .with_accessible_label("Close warnings")
                                                    .min_size(egui::vec2(24.0, 24.0)),
                                            );
                                            if close.clicked() {
                                                actions.push(WarningsDrawerAction::Close);
                                            }
                                            let mark_all = ui.add_enabled(
                                                unread > 0,
                                                theme
                                                    .quiet_button("Mark all read", false)
                                                    .min_size(egui::vec2(0.0, 24.0)),
                                            );
                                            if mark_all.clicked() {
                                                state.mark_all_read(session);
                                            }
                                        },
                                    );
                                });
                            });
                        paint_hline(ui, theme.hairline);

                        // Filter pills.
                        egui::Frame::new()
                            .fill(theme.win_alt)
                            .inner_margin(Margin::symmetric(12, 8))
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                                    for (filter, label) in [
                                        (WarningsFilter::All, format!("All ({all_count})")),
                                        (
                                            WarningsFilter::AppAndWorkspace,
                                            format!("App & Workspace ({app_count})"),
                                        ),
                                        (
                                            WarningsFilter::ThisSession,
                                            format!("Session ({session_count})"),
                                        ),
                                    ] {
                                        let active = state.filter == filter;
                                        if ui
                                            .add(
                                                theme
                                                    .quiet_button(label, active)
                                                    .min_size(egui::vec2(0.0, 24.0)),
                                            )
                                            .clicked()
                                        {
                                            state.filter = filter;
                                        }
                                    }
                                });
                            });
                        paint_hline(ui, theme.hairline);

                        if let Some(error) = &state.status_error {
                            egui::Frame::new()
                                .fill(theme.danger_soft)
                                .inner_margin(Margin::symmetric(12, 6))
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    ui.label(RichText::new(error).small().color(theme.danger));
                                });
                            paint_hline(ui, theme.hairline);
                        }

                        // Scrollable warnings body.
                        ScrollArea::vertical()
                            .id_salt("harutal_warnings_drawer_scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                egui::Frame::new()
                                    .inner_margin(Margin::symmetric(12, 10))
                                    .show(ui, |ui| {
                                        ui.spacing_mut().item_spacing.y = 8.0;
                                        let show_app = matches!(
                                            state.filter,
                                            WarningsFilter::All | WarningsFilter::AppAndWorkspace
                                        );
                                        let show_session = matches!(
                                            state.filter,
                                            WarningsFilter::All | WarningsFilter::ThisSession
                                        );
                                        let visible_count = (if show_app { app_count } else { 0 })
                                            + (if show_session { session_count } else { 0 });
                                        if visible_count == 0 {
                                            ui.add_space(24.0);
                                            ui.vertical_centered(|ui| {
                                                ui.label(
                                                    RichText::new("All clear — no warnings")
                                                        .color(theme.fg_muted),
                                                );
                                                ui.label(
                                                    RichText::new(
                                                        "Workspace notices and warnings from your current session will show up here.",
                                                    )
                                                    .small()
                                                    .color(theme.fg_muted),
                                                );
                                            });
                                            return;
                                        }

                                        if show_app && !state.app_warnings.is_empty() {
                                            section_header(ui, theme, "App & Workspace");
                                            let app_warnings = state.app_warnings.clone();
                                            for warning in &app_warnings {
                                                render_app_warning_card(
                                                    ui,
                                                    theme,
                                                    warning,
                                                    state,
                                                    &mut actions,
                                                );
                                            }
                                        }

                                        if show_session && !session_groups.is_empty() {
                                            section_header(ui, theme, "Current Session");
                                            for group in &session_groups {
                                                render_session_warning_group(
                                                    ui,
                                                    theme,
                                                    group,
                                                    state,
                                                    &mut actions,
                                                );
                                            }
                                        }
                                    });
                            });
                    });
                });
        });

    actions
}

fn render_app_warning_card(
    ui: &mut Ui,
    theme: &HarutalTheme,
    warning: &AppWarning,
    state: &mut WarningsDrawerState,
    actions: &mut Vec<WarningsDrawerAction>,
) {
    let unread = !state.read_ids.contains(&warning.id);
    let border = if unread {
        theme.warn_border
    } else {
        theme.border
    };
    egui::Frame::new()
        .fill(theme.view_bg)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 4.0;
            egui::Sides::new().shrink_left().show(
                ui,
                |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if unread {
                        paint_dot(ui, 5.0, theme.warn);
                    }
                    ui.add(
                        egui::Label::new(
                            RichText::new(&warning.title)
                                .strong()
                                .small()
                                .color(theme.fg),
                        )
                        .truncate(),
                    );
                },
                |ui| {
                    let source_label = match warning.source.as_str() {
                        "credentials" => "Credentials",
                        "config.toml" => "Settings",
                        "workspace" => "Workspace",
                        "skills" => "Skills",
                        other => other,
                    };
                    theme.paint_pill(
                        ui,
                        source_label,
                        theme.fg_muted,
                        theme.code_bg,
                        theme.hairline,
                    );
                },
            );
            ui.add(
                egui::Label::new(RichText::new(&warning.message).small().color(theme.fg_sec))
                    .wrap(),
            );
            if let Some(detail) = &warning.detail {
                let expanded = state.expanded_app_ids.contains(&warning.id);
                let toggle_label = if expanded {
                    "Hide details"
                } else {
                    "Show details"
                };
                if ui.add(theme.quiet_button(toggle_label, false)).clicked() {
                    if expanded {
                        state.expanded_app_ids.remove(&warning.id);
                    } else {
                        state.expanded_app_ids.insert(warning.id.clone());
                    }
                }
                if expanded {
                    egui::Frame::new()
                        .fill(theme.code_bg)
                        .stroke(Stroke::new(1.0, theme.hairline))
                        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                        .inner_margin(Margin::symmetric(8, 6))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.add(
                                egui::Label::new(
                                    RichText::new(detail)
                                        .monospace()
                                        .small()
                                        .color(theme.fg_sec),
                                )
                                .selectable(true)
                                .wrap(),
                            );
                        });
                }
            }
            if let Some(action) = warning.action {
                ui.horizontal_wrapped(|ui| match action {
                    AppWarningAction::OpenSkills => {
                        if ui.add(theme.secondary_button("Open Skills")).clicked() {
                            state.read_ids.insert(warning.id.clone());
                            actions.push(WarningsDrawerAction::OpenSkills);
                        }
                    }
                    AppWarningAction::OpenCredentials => {
                        if ui.add(theme.secondary_button("Open Credentials")).clicked() {
                            state.read_ids.insert(warning.id.clone());
                            actions.push(WarningsDrawerAction::OpenCredentials);
                        }
                    }
                    AppWarningAction::MoveClaudeMdToAgentsMd => {
                        if state.confirm_move_claude_md {
                            if ui
                                .add(theme.warn_outline_button("Confirm rename"))
                                .clicked()
                            {
                                state.confirm_move_claude_md = false;
                                state.read_ids.insert(warning.id.clone());
                                actions.push(WarningsDrawerAction::ConfirmMoveClaudeMd);
                            }
                            if ui.add(theme.quiet_button("Cancel", false)).clicked() {
                                state.confirm_move_claude_md = false;
                            }
                        } else if ui
                            .add(theme.secondary_button("Rename CLAUDE.md → AGENTS.md"))
                            .clicked()
                        {
                            state.confirm_move_claude_md = true;
                        }
                    }
                });
            }
        });
}

fn render_session_warning_group(
    ui: &mut Ui,
    theme: &HarutalTheme,
    group: &SessionWarningGroup,
    state: &mut WarningsDrawerState,
    actions: &mut Vec<WarningsDrawerAction>,
) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 4.0;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(&group.label)
                    .small()
                    .strong()
                    .color(theme.fg_sec),
            );
            if let Some(turn_key) = group.turn_key {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let jump_label = format!("Jump to {}", group.label);
                    if ui
                        .add(
                            theme
                                .quiet_button(jump_label, false)
                                .with_icon(icon::ARROW_UP_RIGHT)
                                .min_size(egui::vec2(0.0, 22.0)),
                        )
                        .clicked()
                    {
                        for item in &group.items {
                            state.read_ids.insert(item.id().to_owned());
                        }
                        actions.push(WarningsDrawerAction::JumpToTurn { turn_key });
                    }
                });
            }
        });
        for item in &group.items {
            let unread = !state.read_ids.contains(item.id());
            let border = if unread {
                theme.warn_border
            } else {
                theme.border
            };
            egui::Frame::new()
                .fill(theme.view_bg)
                .stroke(Stroke::new(1.0, border))
                .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 4.0;
                    match item {
                        SessionWarningItem::Diagnostic { warning, .. } => {
                            ui.horizontal(|ui| {
                                if unread {
                                    paint_dot(ui, 5.0, theme.warn);
                                }
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(diagnostic_warning_text(warning))
                                            .small()
                                            .color(theme.fg_sec),
                                    )
                                    .selectable(true)
                                    .wrap(),
                                );
                            });
                        }
                        SessionWarningItem::ProviderDrops {
                            id,
                            total,
                            records,
                            reasons,
                            details,
                        } => {
                            let summary = if *records == 1
                                && let Some((reason, _)) = reasons.iter().next()
                            {
                                provider_items_dropped_text(*total, reason)
                            } else {
                                let breakdown = reasons
                                    .iter()
                                    .map(|(reason, count)| format!("{reason}: {count}"))
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                format!(
                                    "{total} provider items were skipped across {records} notices ({breakdown})."
                                )
                            };
                            let expanded = state.expanded_drop_ids.contains(id);
                            ui.horizontal(|ui| {
                                if unread {
                                    paint_dot(ui, 5.0, theme.warn);
                                }
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&summary).small().color(theme.fg_sec),
                                    )
                                    .wrap(),
                                );
                            });
                            let label = if expanded {
                                "Hide details"
                            } else {
                                "Show details"
                            };
                            if ui.add(theme.quiet_button(label, false)).clicked() {
                                if expanded {
                                    state.expanded_drop_ids.remove(id);
                                } else {
                                    state.expanded_drop_ids.insert(id.clone());
                                }
                            }
                            if expanded {
                                egui::Frame::new()
                                    .fill(theme.code_bg)
                                    .stroke(Stroke::new(1.0, theme.hairline))
                                    .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                                    .inner_margin(Margin::symmetric(8, 6))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        if details.is_empty() {
                                            ui.label(
                                                RichText::new(
                                                    "Detailed item information wasn't recorded for these warnings.",
                                                )
                                                .small()
                                                .color(theme.fg_muted),
                                            );
                                        } else {
                                            for (reason, detail) in details {
                                                let block = detail.block_id.map_or_else(
                                                    || "no block".to_owned(),
                                                    |b| b.to_string(),
                                                );
                                                let item_count = if detail.count == 1 {
                                                    "1 item".to_owned()
                                                } else {
                                                    format!("{} items", detail.count)
                                                };
                                                let kinds = if detail.kinds.is_empty() {
                                                    String::new()
                                                } else {
                                                    let joined: Vec<String> = detail
                                                        .kinds
                                                        .iter()
                                                        .map(|(k, v)| format!("{k}:{v}"))
                                                        .collect();
                                                    format!(" [{}]", joined.join(", "))
                                                };
                                                ui.label(
                                                    RichText::new(format!(
                                                        "{block} · seq {} · {item_count}{kinds} · {reason}",
                                                        detail.seq.0
                                                    ))
                                                    .monospace()
                                                    .small()
                                                    .color(theme.fg_sec),
                                                );
                                            }
                                        }
                                    });
                            }
                        }
                    }
                });
        }
    });
}

fn section_header(ui: &mut Ui, theme: &HarutalTheme, title: &str) {
    ui.add_space(2.0);
    ui.label(
        RichText::new(title.to_ascii_uppercase())
            .size(10.5)
            .strong()
            .color(theme.fg_muted),
    );
}

fn paint_hline(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter()
        .hline(rect.x_range(), rect.center().y, Stroke::new(1.0, color));
}

fn paint_dot(ui: &mut Ui, size: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), Sense::hover());
    ui.painter().circle_filled(rect.center(), size * 0.5, color);
}

#[cfg(test)]
mod tests {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
    use harutal_core::events::{EventEnvelope, SessionEvent};
    use harutal_core::ids::{BlockId, Seq, SessionId, TurnId};
    use harutal_core::skills::AppWarningKind;
    use jiff::Timestamp;

    use super::*;

    fn ts(sec: i64) -> Timestamp {
        Timestamp::from_second(sec).unwrap()
    }

    fn env(seq: u64, event: SessionEvent) -> EventEnvelope {
        EventEnvelope::new(Seq(seq), ts(100 + seq as i64), event)
    }

    fn sample_session_with_warnings() -> SessionViewModel {
        let sid = SessionId::from_u128(1);
        let turn_id = TurnId::from_u128(2);
        let events = vec![
            env(
                0,
                SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                    DiagnosticWarning::RuntimeNotice {
                        message: "session start warning".to_owned(),
                    },
                )),
            ),
            env(
                1,
                SessionEvent::UserMessage {
                    turn_id,
                    content: vec![harutal_core::content::UserContentPart::Text {
                        text: "hi".to_owned(),
                    }],
                },
            ),
            env(
                2,
                SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                    DiagnosticWarning::ProviderItemsDropped {
                        count: 2,
                        reason: "shadowed".to_owned(),
                        details: vec![ProviderItemDropDetail {
                            seq: Seq(2),
                            block_id: Some(BlockId::new(1)),
                            count: 2,
                            kinds: BTreeMap::from([("reasoning".to_owned(), 2)]),
                        }],
                    },
                )),
            ),
            env(
                3,
                SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                    DiagnosticWarning::ProviderItemsDropped {
                        count: 1,
                        reason: "origin_mismatch".to_owned(),
                        details: Vec::new(),
                    },
                )),
            ),
        ];
        SessionViewModel::from_events(sid, std::path::PathBuf::from("/ws"), &events)
    }

    #[test]
    fn groups_session_warnings_and_aggregates_provider_drops() {
        let session = sample_session_with_warnings();
        let groups = collect_session_warning_groups(&session);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].turn_key, None);
        assert_eq!(groups[0].label, "Session start");
        assert_eq!(groups[0].items.len(), 1);
        assert_eq!(groups[1].turn_key, Some(0));
        assert_eq!(groups[1].label, "Turn 1");
        assert_eq!(groups[1].items.len(), 1);
        match &groups[1].items[0] {
            SessionWarningItem::ProviderDrops {
                total,
                records,
                details,
                ..
            } => {
                assert_eq!(*total, 3);
                assert_eq!(*records, 2);
                assert_eq!(details.len(), 1);
            }
            other @ SessionWarningItem::Diagnostic { .. } => {
                panic!("expected ProviderDrops, got {other:?}");
            }
        }
    }

    #[test]
    fn mark_all_read_filters_and_jump_to_turn_work() {
        let session = sample_session_with_warnings();
        let state = WarningsDrawerState {
            open: true,
            app_warnings: vec![AppWarning {
                id: "app:cred".to_owned(),
                kind: AppWarningKind::CredentialFallback,
                title: "Credential fallback file active".to_owned(),
                source: "credentials".to_owned(),
                message: "Keychain unavailable.".to_owned(),
                detail: None,
                action: Some(AppWarningAction::OpenCredentials),
            }],
            ..WarningsDrawerState::default()
        };
        assert_eq!(state.total_count(Some(&session)), 3);
        assert_eq!(state.unread_count(Some(&session)), 3);

        let mut harness = Harness::builder()
            .with_size(egui::vec2(960.0, 640.0))
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui,
                 st: &mut (
                    WarningsDrawerState,
                    SessionViewModel,
                    Vec<WarningsDrawerAction>,
                )| {
                    let theme = HarutalTheme::breeze_dark();
                    theme.apply_to_ctx(ui.ctx());
                    let rect = ui.ctx().content_rect();
                    st.2 =
                        show_warnings_drawer(ui.ctx(), &theme, rect, 40.0, &mut st.0, Some(&st.1));
                },
                (state, session, Vec::new()),
            );
        harness.step();
        assert!(harness.query_by_label_contains("3 unread").is_some());
        assert!(
            harness
                .query_by_label_contains("Credential fallback file active")
                .is_some()
        );

        // Expand dropped records and click Jump to Turn 1.
        harness.get_by_label("Show details").click();
        harness.step();
        harness.step();
        assert!(harness.query_by_label_contains("block 1").is_some());

        harness.get_by_label("Jump to Turn 1").click();
        harness.step();
        assert!(
            harness
                .state()
                .2
                .contains(&WarningsDrawerAction::JumpToTurn { turn_key: 0 })
        );
        assert_eq!(harness.state().0.unread_count(Some(&harness.state().1)), 2);

        // Filter to App & Workspace only.
        harness.get_by_label("App & Workspace (1)").click();
        harness.step();
        assert!(
            harness
                .query_by_label_contains("session start warning")
                .is_none()
        );

        // Mark all read clears unread count without mutating session.
        harness.get_by_label("Mark all read").click();
        harness.step();
        assert_eq!(harness.state().0.unread_count(Some(&harness.state().1)), 0);
    }

    #[test]
    fn app_warning_cards_share_the_same_width() {
        let state = WarningsDrawerState {
            open: true,
            app_warnings: vec![
                AppWarning {
                    id: "app:short".to_owned(),
                    kind: AppWarningKind::UnknownConfigKey,
                    title: "Short title".to_owned(),
                    source: "config.toml".to_owned(),
                    message: "Short message.".to_owned(),
                    detail: None,
                    action: None,
                },
                AppWarning {
                    id: "app:medium".to_owned(),
                    kind: AppWarningKind::CredentialFallback,
                    title: "Medium title".to_owned(),
                    source: "credentials".to_owned(),
                    message: "A medium-length message that wraps onto another line in the drawer."
                        .to_owned(),
                    detail: None,
                    action: Some(AppWarningAction::OpenCredentials),
                },
                AppWarning {
                    id: "app:long".to_owned(),
                    kind: AppWarningKind::ClaudeMdDetected,
                    title: "Long title".to_owned(),
                    source: "workspace".to_owned(),
                    message: "A much longer diagnostic message that should wrap across several lines in the card without changing the card width at all."
                        .to_owned(),
                    detail: Some("/ws/CLAUDE.md".to_owned()),
                    action: Some(AppWarningAction::MoveClaudeMdToAgentsMd),
                },
            ],
            ..WarningsDrawerState::default()
        };
        let mut harness = Harness::builder()
            .with_size(egui::vec2(960.0, 640.0))
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, st: &mut (WarningsDrawerState, Vec<WarningsDrawerAction>)| {
                    let theme = HarutalTheme::breeze_dark();
                    theme.apply_to_ctx(ui.ctx());
                    let rect = ui.ctx().content_rect();
                    st.1 = show_warnings_drawer(ui.ctx(), &theme, rect, 40.0, &mut st.0, None);
                },
                (state, Vec::new()),
            );
        harness.step();
        let theme = HarutalTheme::breeze_dark();
        let widths: Vec<f32> = harness
            .output()
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::epaint::Shape::Rect(rect) => {
                    let width = rect.rect.width();
                    let height = rect.rect.height();
                    (rect.stroke.color == theme.warn_border && width > 150.0 && height > 30.0)
                        .then_some(width)
                }
                _ => None,
            })
            .collect();
        assert!(
            widths.len() >= 3,
            "expected 3 app warning cards, found {widths:?}"
        );
        let first = widths[0];
        assert!(
            widths.iter().all(|width| (width - first).abs() <= 0.5),
            "warning cards should share one width: {widths:?}"
        );
    }
}
