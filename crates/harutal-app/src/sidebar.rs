//! Workspace/session sidebar and contextual session top bar.
//!
//! Matches the audited Harutal blueprint:
//! - Recessed `236 px` full-height sidebar with the Pinch H brand header, full-width
//!   `+ New session`, Herdr-style triage groups (`Needs attention`, `Active`, `Recent`),
//!   and bottom-pinned workspace switcher + Settings control.
//! - Slim `42 px` contextual top bar inside the central workspace pane showing only the
//!   active session title, exception alerts (`Danger: Full Access`, `<1M window`),
//!   and the Inspector drawer toggle (`Changes N` when closed, `Collapse` when open).
//!   `AGENTS.md` lives in the Inspector `Context` tab, not in the top bar.

use std::path::{Path, PathBuf};
use std::time::Duration;

use egui::{Color32, CornerRadius, Margin, Pos2, Rect, RichText, ScrollArea, Sense, Stroke, Ui};
use egui_phosphor::regular as icon;
use harutal_core::compaction::CONTEXT_WINDOW_BASELINE;
use harutal_core::events::ReminderTier;
use harutal_core::ids::{ApprovalId, SessionId};
use harutal_core::policy::{ApprovalDecision, PermissionMode};

use crate::mission::{
    AUTO_EXPAND_SUBAGENT_LIMIT, MissionAction, MissionApprovalReviewState, SIDEBAR_MEDIUM_WIDTH,
    show_sessions_overview,
};
use crate::os_theme::{
    CORNER_RADIUS_PX, HarutalTheme, TOP_BAR_HEIGHT, mix_color, paint_brand_wordmark,
    paint_pinch_h_logo, phosphor_family,
};
use crate::paradox_tooltip::{ParadoxTooltipState, TipId};
use crate::view_model::{AppViewModel, SessionListItem, SessionUiStatus, TopBarView};

/// Active primary stage mode displayed in the central workspace column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkspaceMode {
    /// Focus Canvas with Context Tape, DSH timeline, and composer dock.
    #[default]
    Session,
    /// Full-width Diff Review flip with inline line comments.
    Review,
}

/// User actions emitted by the sidebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarAction {
    /// The user asked to open a workspace folder; the app shell runs the folder picker.
    OpenWorkspace,
    /// The user asked to create a new session in the open workspace.
    NewSession,
    /// The user selected one session from the list.
    SelectSession(SessionId),
    /// The user committed a new session title (an empty string clears the custom name).
    RenameSession(SessionId, String),
    /// The user held the row's delete button until it filled; delete the session.
    DeleteSession(SessionId),
    /// The user toggled the full-width expanded sessions overview (`→`/`←` or `Ctrl+0`).
    ToggleExpand,
    /// The user decided a pending approval directly from the expanded tree-table.
    DecideApproval {
        /// Session owning the pending approval.
        session_id: SessionId,
        /// Exact approval identifier shown in the review or inline control.
        approval_id: ApprovalId,
        /// Allow once or deny.
        decision: ApprovalDecision,
    },
    /// The user asked to toggle the Settings panel.
    ToggleSettings,
    /// The user asked to toggle the Skills Browser panel.
    ToggleSkills,
    /// The user asked to close the narrow overlay sidebar drawer.
    CloseDrawer,
}

/// Typed navigation & filter state for the sidebar and expanded Master-Detail overview.
///
/// Owned by the application shell instead of hidden inside `egui::Context::data()`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SidebarNavState {
    /// Current session filter query string.
    pub filter_query: String,
    /// Selected session highlighted in the expanded Master-Detail Triage Inspector.
    pub overview_selected: Option<SessionId>,
    /// Per-root explicit fold overrides (`true` = expanded, `false` = collapsed).
    pub subagent_folds: std::collections::BTreeMap<SessionId, bool>,
}

/// Options controlling sidebar presentation and interactive overlays.
#[derive(Default)]
pub struct SidebarOptions<'a> {
    /// Whether the sidebar is shown as a narrow overlay drawer with a close button.
    pub show_close_button: bool,
    /// Whether the sidebar is snapped to full-width expanded overview mode.
    pub expanded: bool,
    /// Whether widening the sidebar past `SIDEBAR_MEDIUM_WIDTH` switches to the tree-table.
    pub progressive_disclosure: bool,
    /// Optional Paradox tooltip state for workspace hover registration.
    pub tooltips: Option<&'a mut ParadoxTooltipState>,
    /// Optional bound approval review state for the progressive-disclosure tree-table.
    pub review: Option<&'a mut MissionApprovalReviewState>,
    /// Typed filter, selection, and tree-fold state owned by the app shell.
    pub nav: Option<&'a mut SidebarNavState>,
    /// Whether the Skills Browser screen is currently open.
    pub skills_open: bool,
    /// Number of pending skill suggestions badged on the footer Skills button.
    pub pending_suggestions_count: usize,
}

/// User actions emitted by the contextual top bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopBarAction {
    /// Collapse/expand the sidebar (or open/close overlay drawer `< 880 px`).
    ToggleSidebarDrawer,
    /// Switch the central stage between `Session` and `Review`.
    SetWorkspaceMode(WorkspaceMode),
    /// Jump to an ancestor session from the subagent lineage breadcrumb.
    SelectSession(SessionId),
    /// Return from Settings/recovery view to the active session.
    BackToSession,
    /// Open Settings (for example from an unconfigured-provider alert).
    OpenSettings,
    /// Open the Compaction settings budget preview to recover from an unusable input budget.
    OpenBudgetSettings,
    /// Toggle the non-modal right-anchored Warnings & Diagnostics drawer.
    ToggleWarningsDrawer,
}

/// Configuration for the contextual session top bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionTopBarOptions<'a> {
    /// Whether the sidebar is collapsed into an overlay drawer (`width < 880 px`).
    pub narrow_sidebar: bool,
    /// Number of edited/created files in the active session (shown on the Inspector toggle).
    pub file_changes_count: usize,
    /// Active stage mode highlighted in the top-bar segmented switch.
    pub mode: WorkspaceMode,
    /// Total added lines across edited files (shown in the `Review` segment).
    pub diff_added: u32,
    /// Total removed lines across edited files (shown in the `Review` segment).
    pub diff_removed: u32,
    /// Clickable ancestor lineage trail (`root -> parent`) when viewing a child subagent.
    pub lineage_trail: &'a [(SessionId, String)],
    /// Number of unread warnings across App & Workspace diagnostics and the active session.
    pub warnings_unread: usize,
    /// Total warning count (used for muted display when all warnings are read).
    pub warnings_total: usize,
    /// Whether the Warnings drawer is currently open.
    pub warnings_open: bool,
}

/// Maximum characters kept in one-line session previews and untrusted captions.
const MAX_PREVIEW_CHARS: usize = 120;

/// Maximum characters kept in a user-supplied session title.
pub const MAX_SESSION_TITLE_CHARS: usize = 120;

/// How long a session row's delete button must be held before it fills and deletes.
const DELETE_HOLD_DURATION: Duration = Duration::from_millis(800);

/// Press-and-hold progress for one session row's delete button.
#[derive(Debug, Clone, Copy, Default)]
struct DeleteHoldState {
    started_at: Option<f64>,
    completed: bool,
}

/// Inline rename editor state for one session row.
#[derive(Debug, Clone, Default)]
struct RenameEditState {
    active: bool,
    draft: String,
    focus_pending: bool,
}

/// Opens the native folder picker for choosing the single v1 workspace root.
///
/// This blocks the calling thread until the dialog closes and must only be called from the app
/// shell in response to [`SidebarAction::OpenWorkspace`], never from headless tests. The dialog
/// runs with `runtime` entered because `rfd`'s portal request spawns tasks on the Tokio runtime.
#[must_use]
pub fn pick_workspace_folder(runtime: &tokio::runtime::Handle) -> Option<PathBuf> {
    crate::portal::with_portal_runtime(runtime, || {
        rfd::FileDialog::new()
            .set_title("Open workspace")
            .pick_folder()
    })
}

/// Returns the display name of a workspace path (its final component, or the full path for `/`).
#[must_use]
pub fn workspace_display_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// Renders untrusted text as one bounded, single-line caption.
///
/// Control characters, bidi overrides, zero-width format characters, and line breaks are
/// replaced by single spaces; repeated whitespace collapses; the result is truncated to
/// `max_chars` characters with a trailing `…`. The text is never interpreted as Markdown or a
/// path.
#[must_use]
pub fn sanitize_untrusted_text(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    for ch in text.chars() {
        if ch.is_whitespace() || ch.is_control() || is_format_control(ch) {
            if !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
            continue;
        }
        if count >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
        count += 1;
    }
    out.trim_end().to_owned()
}

/// Cleans an automatic session title from message text.
///
/// Markdown heading markers, backticks, and emphasis asterisks are stripped; control,
/// bidi, and zero-width characters collapse through [`sanitize_untrusted_text`].
pub(crate) fn clean_session_title(raw: &str, max_chars: usize) -> String {
    let mut parts = Vec::new();
    for word in raw.split_whitespace() {
        if word.chars().all(|ch| ch == '#') {
            continue;
        }
        let cleaned: String = word.chars().filter(|&ch| ch != '`').collect();
        let trimmed = cleaned.trim_matches('*');
        if !trimmed.is_empty() {
            parts.push(trimmed.to_owned());
        }
    }
    sanitize_untrusted_text(&parts.join(" "), max_chars)
}

fn is_format_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}'
    )
}

/// Formats an update timestamp relative to `now` for the session list.
#[must_use]
pub fn format_updated_at(updated_at: jiff::Timestamp, now: jiff::Timestamp) -> String {
    let delta = now.as_second() - updated_at.as_second();
    if delta < 60 {
        "just now".to_owned()
    } else if delta < 3_600 {
        format!("{}m ago", delta / 60)
    } else if delta < 86_400 {
        format!("{}h ago", delta / 3_600)
    } else if delta < 7 * 86_400 {
        format!("{}d ago", delta / 86_400)
    } else {
        updated_at.strftime("%Y-%m-%d").to_string()
    }
}

/// Renders the full-height sidebar with brand header, `+ New session`, triage session list,
/// and bottom-pinned workspace switcher + Settings control.
pub fn show_sidebar(ui: &mut Ui, app: &AppViewModel, settings_open: bool) -> Vec<SidebarAction> {
    show_sidebar_with_options(ui, app, settings_open, SidebarOptions::default())
}

/// Renders the slide-out sidebar with progressive disclosure across compact, medium, and
/// full-width expanded layouts.
pub fn show_sidebar_with_options(
    ui: &mut Ui,
    app: &AppViewModel,
    settings_open: bool,
    options: SidebarOptions<'_>,
) -> Vec<SidebarAction> {
    let SidebarOptions {
        show_close_button,
        expanded,
        progressive_disclosure,
        tooltips,
        review,
        nav,
        skills_open,
        pending_suggestions_count,
    } = options;
    let mut fallback_nav = SidebarNavState::default();
    let use_temp_nav = nav.is_none();
    let filter_id = egui::Id::unique(("harutal_sidebar_filter", show_close_button));
    let fold_id = egui::Id::unique("harutal_subagent_tree_fold");
    let nav = if let Some(nav) = nav {
        nav
    } else {
        fallback_nav.filter_query = ui
            .ctx()
            .data(|data| data.get_temp::<String>(filter_id).unwrap_or_default());
        fallback_nav.subagent_folds = ui.ctx().data(|data| {
            data.get_temp::<std::collections::BTreeMap<SessionId, bool>>(fold_id)
                .unwrap_or_default()
        });
        &mut fallback_nav
    };
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let mut actions = Vec::new();
    let sidebar_width = ui.available_width();
    let show_tree_table = !show_close_button
        && (expanded || (progressive_disclosure && sidebar_width >= SIDEBAR_MEDIUM_WIDTH));

    // 44 px Brand header: enlarged 28×28 symmetrical Pinch H logo + bundled bold "HARUTAL" wordmark.
    let header_x = ui.max_rect().x_range();
    let header_resp = egui::Frame::new()
        .fill(theme.win_alt)
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), TOP_BAR_HEIGHT - 16.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    ui.spacing_mut().button_padding = egui::vec2(8.0, 3.0);
                    ui.spacing_mut().interact_size.y = 26.0;
                    let (logo_rect, _) =
                        ui.allocate_exact_size(egui::vec2(28.0, 28.0), Sense::hover());
                    // The Pinch H viewBox carries 8/64 padding on every side; paint it into a
                    // slightly larger rect so the visible mark fills the 28×28 slot and its left
                    // edge aligns with the 12 px sidebar padding instead of looking inset/clipped.
                    let logo_side = logo_rect.width() * 64.0 / 48.0;
                    let logo_paint_rect = Rect::from_center_size(
                        logo_rect.center(),
                        egui::vec2(logo_side, logo_side),
                    );
                    paint_pinch_h_logo(ui.painter(), logo_paint_rect, theme.fg, theme.accent);
                    paint_brand_wordmark(ui, 14.0, theme.fg);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        if show_close_button
                            && ui
                                .add(
                                    theme
                                        .quiet_button("×", false)
                                        .icon_only(icon::X)
                                        .with_accessible_label("Close sidebar")
                                        .min_size(egui::vec2(26.0, 24.0)),
                                )
                                .on_hover_text("Close sidebar")
                                .clicked()
                        {
                            actions.push(SidebarAction::CloseDrawer);
                        }
                        if expanded {
                            if ui
                                .add(
                                    theme
                                        .quiet_button("Collapse", false)
                                        .with_icon(icon::ARROW_LEFT)
                                        .with_accessible_label("Collapse sessions")
                                        .min_size(egui::vec2(0.0, 24.0)),
                                )
                                .on_hover_text("Collapse back to sidebar (Ctrl+0)")
                                .clicked()
                            {
                                actions.push(SidebarAction::ToggleExpand);
                            }
                        } else if ui
                            .add(
                                theme
                                    .quiet_button("→", false)
                                    .icon_only(icon::ARROW_RIGHT)
                                    .with_accessible_label("Expand sessions")
                                    .min_size(egui::vec2(26.0, 24.0)),
                            )
                            .on_hover_text("Expand sessions overview (Ctrl+0)")
                            .clicked()
                        {
                            actions.push(SidebarAction::ToggleExpand);
                        }
                    });
                },
            );
        });
    let header_rect = header_resp.response.rect;
    ui.painter().hline(
        header_x,
        header_rect.bottom() - 0.5,
        Stroke::new(1.0, theme.hairline),
    );

    let filter_text = &mut nav.filter_query;

    let can_create = app.workspace.is_some();
    if show_tree_table {
        // Integrated Option B overview header: Sessions + live triage pills on left; Filter + New session on right.
        let attn_count = app
            .sessions
            .iter()
            .filter(|s| {
                app.session(s.session_id)
                    .and_then(|vm| vm.pending_approval())
                    .is_some()
            })
            .count();
        let active_count = app
            .sessions
            .iter()
            .filter(|s| {
                s.running
                    || app
                        .session(s.session_id)
                        .is_some_and(|vm| vm.status != SessionUiStatus::Idle)
            })
            .count();
        let bar_x = ui.max_rect().x_range();
        let show_filter = app.sessions.len() > 1 || !filter_text.is_empty();
        let stack_filter_row = show_filter && sidebar_width < 600.0;
        let bar_resp = egui::Frame::new()
            .fill(theme.win_alt)
            .inner_margin(Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                egui::Sides::new().spacing(10.0).shrink_left().show(
                    ui,
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        ui.label(
                            RichText::new("Sessions")
                                .size(13.5)
                                .strong()
                                .color(theme.fg),
                        );
                        if attn_count > 0 {
                            theme.paint_pill(
                                ui,
                                &format!("{attn_count} approval"),
                                theme.warn,
                                theme.warn_soft,
                                theme.warn_border,
                            );
                        }
                        if active_count > 0 {
                            theme.paint_pill(
                                ui,
                                &format!("{active_count} active"),
                                theme.accent,
                                theme.accent_soft,
                                Color32::TRANSPARENT,
                            );
                        }
                    },
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let new_btn = ui
                            .add_enabled(
                                can_create,
                                theme
                                    .secondary_button("New session")
                                    .with_icon(icon::PLUS)
                                    .with_accessible_label("+ New session")
                                    .min_size(egui::vec2(116.0, 26.0)),
                            )
                            .on_disabled_hover_text("Open a workspace before creating a session");
                        if new_btn.clicked() {
                            actions.push(SidebarAction::NewSession);
                        }
                        if show_filter && !stack_filter_row {
                            let filter_w = if sidebar_width >= 840.0 { 210.0 } else { 148.0 };
                            ui.add(
                                egui::TextEdit::singleline(filter_text)
                                    .hint_text("Filter sessions…")
                                    .desired_width(filter_w),
                            );
                        }
                    },
                );
                if stack_filter_row {
                    ui.add(
                        egui::TextEdit::singleline(filter_text)
                            .hint_text("Filter sessions…")
                            .desired_width(ui.available_width()),
                    );
                }
            });
        ui.painter().hline(
            bar_x,
            bar_resp.response.rect.bottom() - 0.5,
            Stroke::new(1.0, theme.hairline),
        );
    } else {
        egui::Frame::new()
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                let new_btn = ui
                    .add_enabled(
                        can_create,
                        theme
                            .secondary_button("New session")
                            .with_icon(icon::PLUS)
                            .with_accessible_label("+ New session")
                            .min_size(egui::vec2(ui.available_width(), 28.0)),
                    )
                    .on_disabled_hover_text("Open a workspace before creating a session");
                if new_btn.clicked() {
                    actions.push(SidebarAction::NewSession);
                }
                if app.sessions.len() > 1 || !filter_text.is_empty() {
                    ui.add(
                        egui::TextEdit::singleline(filter_text)
                            .hint_text("Filter sessions…")
                            .desired_width(ui.available_width()),
                    );
                }
            });
    }
    let filter_q = filter_text.trim().to_ascii_lowercase();
    if use_temp_nav {
        let saved = filter_text.clone();
        ui.ctx().data_mut(|data| data.insert_temp(filter_id, saved));
    }

    // Bottom-pinned workspace switcher + Settings footer mounted via `Panel::bottom` so it
    // auto-sizes cleanly at any OS font size and never clips off the bottom edge.
    let footer_id = if show_close_button {
        "harutal_sidebar_footer_drawer"
    } else {
        "harutal_sidebar_footer"
    };
    let footer_min_h = if app.workspace.is_some() {
        (theme.body_px() + theme.meta_px() + 66.0).max(88.0)
    } else {
        (theme.meta_px() + 96.0).max(106.0)
    };
    egui::Panel::bottom(footer_id)
        .min_size(footer_min_h)
        .show_separator_line(false)
        .frame(
            egui::Frame::new()
                .fill(theme.win_alt)
                .inner_margin(Margin::ZERO),
        )
        .show(ui, |ui| {
            paint_hairline(ui, theme.hairline);
            egui::Frame::new()
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 6.0;
                    if let Some(path) = &app.workspace {
                        let display = workspace_display_name(path);
                        let path_str = path.display().to_string();
                        let ws_id = ui.scope_id().with("sidebar_workspace_switch");
                        let mut prepared = egui::Frame::new()
                            .fill(Color32::TRANSPARENT)
                            .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                            .inner_margin(Margin::symmetric(6, 4))
                            .begin(ui);
                        {
                            let content_ui = &mut prepared.content_ui;
                            content_ui.set_min_width(content_ui.available_width());
                            content_ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 1.0;
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&display).strong().color(theme.fg),
                                    )
                                    .truncate(),
                                );
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&path_str)
                                            .monospace()
                                            .small()
                                            .color(theme.fg_muted),
                                    )
                                    .truncate(),
                                );
                            });
                        }
                        let ws_rect = prepared.allocate_space(ui).rect;
                        let ws_resp = ui
                            .interact(ws_rect, ws_id, Sense::click())
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                        if ws_resp.is_pointer_button_down_on() {
                            prepared.frame.fill = theme.accent_soft;
                            prepared.frame.stroke = Stroke::new(1.0, theme.accent);
                        } else if ws_resp.hovered() {
                            prepared.frame.fill = theme.hover_surface;
                            prepared.frame.stroke = Stroke::new(1.0, theme.border);
                        }
                        prepared.paint(ui);
                        if let Some(tips) = tooltips {
                            tips.register_trigger(&ws_resp, TipId::Workspace);
                        } else {
                            let _tip = ws_resp
                                .clone()
                                .on_hover_text("Click to switch workspace folder");
                        }
                        if ws_resp.clicked() {
                            actions.push(SidebarAction::OpenWorkspace);
                        }
                    } else {
                        ui.label(
                            RichText::new("No workspace open")
                                .small()
                                .color(theme.fg_muted),
                        );
                        if ui
                            .add(
                                theme
                                    .secondary_button("Open workspace…")
                                    .with_icon(icon::FOLDER)
                                    .min_size(egui::vec2(ui.available_width(), 26.0)),
                            )
                            .on_hover_text("Choose the single workspace folder for v1")
                            .clicked()
                        {
                            actions.push(SidebarAction::OpenWorkspace);
                        }
                    }
                    render_sidebar_utility_row(
                        ui,
                        &theme,
                        skills_open,
                        pending_suggestions_count,
                        settings_open,
                        &mut actions,
                    );
                });
        });

    // Triage session list / Option B Master-Detail filling all remaining middle height above footer.
    if show_tree_table {
        let mut fallback_review = MissionApprovalReviewState::default();
        let active_review = review.unwrap_or(&mut fallback_review);
        let mut table_actions = Vec::new();
        show_sessions_overview(
            ui,
            app,
            &theme,
            &filter_q,
            expanded,
            active_review,
            (!use_temp_nav).then_some(nav),
            &mut table_actions,
        );
        for act in table_actions {
            match act {
                MissionAction::OpenSession(id) => {
                    actions.push(SidebarAction::SelectSession(id));
                }
                MissionAction::NewSession => actions.push(SidebarAction::NewSession),
                MissionAction::OpenWorkspace => actions.push(SidebarAction::OpenWorkspace),
                MissionAction::DecideApproval {
                    session_id,
                    approval_id,
                    decision,
                } => actions.push(SidebarAction::DecideApproval {
                    session_id,
                    approval_id,
                    decision,
                }),
            }
        }
    } else {
        ScrollArea::vertical()
            .id_salt(("harutal_session_list", show_close_button, expanded))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Frame::new()
                    .inner_margin(Margin::symmetric(8, 2))
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        if app.sessions.is_empty() || app.workspace.is_none() {
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new("No sessions yet")
                                    .small()
                                    .color(theme.fg_muted),
                            );
                        } else {
                            let now = jiff::Timestamp::now();
                            let fold_map = &mut nav.subagent_folds;
                            let mut fold_changed = false;
                            let matches_item = |item: &SessionListItem| -> bool {
                                if filter_q.is_empty() {
                                    return true;
                                }
                                let hay_title = item.title.as_deref().unwrap_or("");
                                let hay_prev = item.preview.as_deref().unwrap_or("");
                                let hay_name = item
                                    .lineage
                                    .as_ref()
                                    .map_or("", |lineage| lineage.name.as_ref());
                                hay_title.to_ascii_lowercase().contains(&filter_q)
                                    || hay_prev.to_ascii_lowercase().contains(&filter_q)
                                    || hay_name.to_ascii_lowercase().contains(&filter_q)
                            };
                            let matches_filter = |item: &SessionListItem| -> bool {
                                matches_item(item)
                                    || app
                                        .child_sessions(item.session_id)
                                        .into_iter()
                                        .any(&matches_item)
                            };
                            let (attention, active_items, recent) = triage_sessions(app);
                            let attention: Vec<_> = attention
                                .into_iter()
                                .filter(|(item, _)| matches_filter(item))
                                .collect();
                            let active_items: Vec<_> = active_items
                                .into_iter()
                                .filter(|item| matches_filter(item))
                                .collect();
                            let recent: Vec<_> = recent
                                .into_iter()
                                .filter(|item| matches_filter(item))
                                .collect();
                            let show_workspace_for = |item: &SessionListItem| {
                                app.workspace.as_deref() != Some(item.workspace.as_path())
                            };
                            let mut render_with_children =
                                |ui: &mut Ui, item: &SessionListItem, row_status: RowStatus| {
                                    render_session_row(
                                        ui,
                                        &theme,
                                        item,
                                        app.active_session_id == Some(item.session_id),
                                        row_status,
                                        now,
                                        show_workspace_for(item),
                                        &mut actions,
                                    );
                                    let children = app.child_sessions(item.session_id);
                                    if children.is_empty() {
                                        return;
                                    }
                                    let auto_expanded =
                                        children.len() <= AUTO_EXPAND_SUBAGENT_LIMIT;
                                    let tree_expanded = !filter_q.is_empty()
                                        || *fold_map
                                            .get(&item.session_id)
                                            .unwrap_or(&auto_expanded);
                                    let mut hidden_settled = 0usize;
                                    for child in &children {
                                        if !filter_q.is_empty() && !matches_item(child) {
                                            continue;
                                        }
                                        let child_has_approval = app
                                            .session(child.session_id)
                                            .and_then(|session| session.pending_approval())
                                            .is_some();
                                        let child_selected =
                                            app.active_session_id == Some(child.session_id);
                                        if !tree_expanded
                                            && !child.running
                                            && !child_has_approval
                                            && !child_selected
                                        {
                                            hidden_settled += 1;
                                            continue;
                                        }
                                        render_subagent_sidebar_row(
                                            ui,
                                            &theme,
                                            app,
                                            child,
                                            child_selected,
                                            &mut actions,
                                        );
                                    }
                                    if hidden_settled > 0 {
                                        ui.horizontal(|ui| {
                                            ui.add_space(16.0);
                                            if ui
                                                .add(
                                                    theme
                                                        .quiet_button(
                                                            format!(
                                                                "+{hidden_settled} settled subagents"
                                                            ),
                                                            false,
                                                        )
                                                        .min_size(egui::vec2(0.0, 20.0)),
                                                )
                                                .clicked()
                                            {
                                                fold_map.insert(item.session_id, true);
                                                fold_changed = true;
                                            }
                                        });
                                    } else if children.len() > AUTO_EXPAND_SUBAGENT_LIMIT
                                        && filter_q.is_empty()
                                    {
                                        ui.horizontal(|ui| {
                                            ui.add_space(16.0);
                                            if ui
                                                .add(
                                                    theme
                                                        .quiet_button("Collapse settled", false)
                                                        .min_size(egui::vec2(0.0, 20.0)),
                                                )
                                                .clicked()
                                            {
                                                fold_map.insert(item.session_id, false);
                                                fold_changed = true;
                                            }
                                        });
                                    }
                                };
                            if !attention.is_empty() {
                                render_triage_group_header(ui, "Needs attention", theme.warn);
                                for (item, row_status) in attention {
                                    render_with_children(ui, item, row_status);
                                }
                                ui.add_space(6.0);
                            }
                            if !active_items.is_empty() {
                                render_triage_group_header(ui, "Active", theme.accent);
                                for item in active_items {
                                    render_with_children(ui, item, RowStatus::Active);
                                }
                                ui.add_space(6.0);
                            }
                            if !recent.is_empty() {
                                render_triage_group_header(ui, "Recent", theme.fg_muted);
                                for item in recent {
                                    render_with_children(ui, item, RowStatus::Idle);
                                }
                            }
                            if fold_changed && use_temp_nav {
                                let saved = nav.subagent_folds.clone();
                                ui.ctx().data_mut(|data| data.insert_temp(fold_id, saved));
                            }
                        }
                    });
            });
    }

    actions
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowStatus {
    Approval,
    LogError,
    Active,
    Idle,
}

fn triage_sessions(
    app: &AppViewModel,
) -> (
    Vec<(&SessionListItem, RowStatus)>,
    Vec<&SessionListItem>,
    Vec<&SessionListItem>,
) {
    let mut attention = Vec::new();
    let mut active = Vec::new();
    let mut recent = Vec::new();
    let error_session = app.session_load_error.as_ref().and_then(|e| e.session_id);
    let listed_ids: std::collections::BTreeSet<SessionId> =
        app.sessions.iter().map(|item| item.session_id).collect();

    for item in &app.sessions {
        // Child subagents render indented underneath their root session when the root is listed.
        if item
            .lineage
            .as_ref()
            .is_some_and(|lineage| listed_ids.contains(&lineage.root_session_id))
        {
            continue;
        }
        let children = app.child_sessions(item.session_id);
        let is_selected = app.active_session_id == Some(item.session_id);
        let is_log_error = error_session == Some(item.session_id);
        let child_approval = children.iter().any(|child| {
            app.session(child.session_id)
                .and_then(|session| session.pending_approval())
                .is_some()
        });
        let child_running = children.iter().any(|child| child.running);
        let is_approval = (is_selected && app.top_bar.status == SessionUiStatus::AwaitingApproval)
            || child_approval;
        let is_active =
            item.running || child_running || (is_selected && app.top_bar.status.is_active());
        if is_log_error {
            attention.push((item, RowStatus::LogError));
        } else if is_approval {
            attention.push((item, RowStatus::Approval));
        } else if is_active {
            active.push(item);
        } else {
            recent.push(item);
        }
    }
    (attention, active, recent)
}

fn render_subagent_sidebar_row(
    ui: &mut Ui,
    theme: &HarutalTheme,
    app: &AppViewModel,
    child: &SessionListItem,
    selected: bool,
    actions: &mut Vec<SidebarAction>,
) {
    let depth = child
        .lineage
        .as_ref()
        .map_or(1, |lineage| lineage.depth.get())
        .min(3);
    let indent = 12.0 * depth as f32;
    let has_approval = app
        .session(child.session_id)
        .and_then(|session| session.pending_approval())
        .is_some();
    let dot_color = if has_approval {
        theme.warn
    } else if child.running {
        theme.accent
    } else {
        theme.fg_muted
    };
    let (fill, stroke) = if selected {
        (theme.view_bg, Stroke::new(1.0, theme.border))
    } else if has_approval {
        (theme.warn_soft, Stroke::new(1.0, theme.warn_border))
    } else {
        (Color32::TRANSPARENT, Stroke::NONE)
    };
    let label_text = child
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

    ui.horizontal(|ui| {
        ui.add_space(indent);
        let row_id = ui
            .scope_id()
            .with(("sidebar_subagent_row", child.session_id));
        let mut prepared = egui::Frame::new()
            .fill(fill)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
            .inner_margin(Margin::symmetric(7, 4))
            .begin(ui);
        {
            let content_ui = &mut prepared.content_ui;
            content_ui.set_min_width(content_ui.available_width());
            content_ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                paint_status_square(ui, 5.0, dot_color);
                ui.add(
                    egui::Label::new(RichText::new(&label_text).small().color(if selected {
                        theme.fg
                    } else {
                        theme.fg_sec
                    }))
                    .truncate(),
                );
                if let Some(branch_name) = &branch {
                    let badge = match branch_name.rsplit('/').next() {
                        Some(tail) if tail == label_text => "worktree",
                        Some(tail) => tail,
                        None => "worktree",
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(badge)
                                .monospace()
                                .size(10.0)
                                .color(theme.fg_muted),
                        )
                        .truncate(),
                    );
                }
            });
        }
        let rect = prepared.allocate_space(ui).rect;
        for level in 0..depth {
            let guide_x = rect.left() - 6.0 - 12.0 * level as f32;
            ui.painter()
                .vline(guide_x, rect.y_range(), Stroke::new(1.0, theme.hairline));
        }
        let resp = ui
            .interact(rect, row_id, Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        if resp.hovered() && !selected {
            prepared.frame.fill = theme.hover_surface;
        }
        prepared.paint(ui);
        if resp.clicked() {
            actions.push(SidebarAction::SelectSession(child.session_id));
        }
    });
}

fn render_triage_group_header(ui: &mut Ui, label: &str, color: Color32) {
    ui.horizontal(|ui| {
        ui.add_space(4.0);
        ui.label(RichText::new(label).size(11.0).color(color));
    });
}

#[expect(
    clippy::too_many_arguments,
    reason = "row rendering needs selection, status, time, and workspace context"
)]
fn render_session_row(
    ui: &mut Ui,
    theme: &HarutalTheme,
    item: &SessionListItem,
    selected: bool,
    status: RowStatus,
    now: jiff::Timestamp,
    show_workspace: bool,
    actions: &mut Vec<SidebarAction>,
) {
    let (fill, stroke) = if selected {
        (theme.view_bg, Stroke::new(1.0, theme.border))
    } else if matches!(status, RowStatus::Approval | RowStatus::LogError) {
        (theme.warn_soft, Stroke::new(1.0, theme.warn_border))
    } else {
        (Color32::TRANSPARENT, Stroke::NONE)
    };
    let dot_color = match status {
        RowStatus::Approval | RowStatus::LogError => theme.warn,
        RowStatus::Active => theme.accent,
        RowStatus::Idle => theme.fg_muted,
    };

    let ws_name = workspace_display_name(&item.workspace);
    let age = format_updated_at(item.updated_at, now);
    let preview_title = item.preview.as_deref().and_then(|raw| {
        let cleaned = clean_session_title(raw, MAX_PREVIEW_CHARS);
        if cleaned.is_empty() {
            None
        } else {
            Some(cleaned)
        }
    });

    let custom_title = item.title.as_deref().and_then(|raw| {
        let one_line = sanitize_untrusted_text(raw, MAX_SESSION_TITLE_CHARS);
        if one_line.is_empty() {
            None
        } else {
            Some(one_line)
        }
    });
    let current_title = custom_title
        .as_deref()
        .unwrap_or_else(|| preview_title.as_deref().unwrap_or(&ws_name));
    let rename_id = ui.make_persistent_id(("sidebar_session_rename", item.session_id));
    let mut rename = ui
        .ctx()
        .data_mut(|data| data.get_temp::<RenameEditState>(rename_id))
        .unwrap_or_default();
    let editing_now = rename.active;
    let mut title_rect: Option<Rect> = None;
    let mut commit_rename = false;
    let mut cancel_rename = false;

    let delete_size = (theme.body_px() * 1.65).clamp(20.0, 30.0);
    let row_id = ui.scope_id().with(("sidebar_session_row", item.session_id));
    let mut prepared = egui::Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
        .inner_margin(Margin::symmetric(8, 6))
        .begin(ui);
    {
        let content_ui = &mut prepared.content_ui;
        content_ui.set_min_width(content_ui.available_width());
        content_ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                paint_status_square(ui, 6.0, dot_color);
                egui::Sides::new().shrink_left().show(
                    ui,
                    |ui| {
                        if rename.active {
                            let response = ui.add(
                                egui::TextEdit::singleline(&mut rename.draft)
                                    .id_salt(("sidebar_session_rename_input", item.session_id))
                                    .hint_text("Session name")
                                    .desired_width(ui.available_width().max(48.0))
                                    .margin(Margin::symmetric(4, 2)),
                            );
                            if rename.focus_pending {
                                response.request_focus();
                                rename.focus_pending = false;
                            }
                            let escape = ui.input_mut(|input| {
                                input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
                            });
                            if escape {
                                cancel_rename = true;
                            } else if response.lost_focus() {
                                commit_rename = true;
                            }
                        } else {
                            let label = ui.add(
                                egui::Label::new(RichText::new(current_title).color(if selected {
                                    theme.fg
                                } else {
                                    theme.fg_sec
                                }))
                                .truncate(),
                            );
                            title_rect = Some(label.rect);
                        }
                    },
                    |ui| {
                        ui.add_space(delete_size + 2.0);
                    },
                );
            });
            ui.horizontal(|ui| {
                ui.add_space(12.0);
                egui::Sides::new().shrink_left().show(
                    ui,
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if show_workspace {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&ws_name).small().color(theme.fg_muted),
                                )
                                .truncate(),
                            );
                        }
                        let status_pill = match status {
                            RowStatus::Approval => Some(("Approval", theme.warn, theme.warn_soft)),
                            RowStatus::LogError => {
                                Some(("Repair", theme.danger, theme.danger_soft))
                            }
                            RowStatus::Active => Some(("Active", theme.accent, theme.accent_soft)),
                            RowStatus::Idle => None,
                        };
                        if let Some((label, fg, bg)) = status_pill {
                            egui::Frame::new()
                                .fill(bg)
                                .corner_radius(CornerRadius::same(3))
                                .inner_margin(Margin::symmetric(5, 0))
                                .show(ui, |ui| {
                                    ui.label(RichText::new(label).small().color(fg));
                                });
                        }
                    },
                    |ui| {
                        ui.label(RichText::new(&age).small().color(theme.fg_muted));
                    },
                );
            });
        });
    }
    let row_rect = prepared.allocate_space(ui).rect;
    let click_resp = if editing_now {
        ui.interact(row_rect, row_id, Sense::hover())
    } else {
        ui.interact(row_rect, row_id, Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand)
    };
    if editing_now {
        // Keep the row visually stable while the inline name editor owns pointer input.
    } else if click_resp.is_pointer_button_down_on() {
        prepared.frame.fill = theme.accent_soft;
        prepared.frame.stroke = Stroke::new(1.0, theme.accent);
    } else if click_resp.hovered() {
        prepared.frame.fill = theme.hover_surface;
        prepared.frame.stroke = Stroke::new(
            1.0,
            if selected {
                theme.border_strong
            } else {
                theme.border
            },
        );
    }
    prepared.paint(ui);

    // The row's delete control is registered after the row so it wins hit-testing on the
    // top-right corner; holding it fills bottom-up before emitting `DeleteSession`.
    let delete_rect = Rect::from_min_size(
        Pos2::new(row_rect.right() - 8.0 - delete_size, row_rect.top() + 5.0),
        egui::vec2(delete_size, delete_size),
    );
    let delete_id = ui.make_persistent_id(("sidebar_session_delete", item.session_id));
    let delete_resp = ui
        .interact(delete_rect, delete_id, Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    delete_resp
        .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Delete session"));
    let hold_id = ui.make_persistent_id(("sidebar_session_delete_hold", item.session_id));
    let mut hold = ui
        .ctx()
        .data_mut(|data| data.get_temp::<DeleteHoldState>(hold_id))
        .unwrap_or_default();
    let now = ui.input(|input| input.time);
    let (primary_down, primary_pressed, pointer_pos) = ui.input(|input| {
        (
            input.pointer.primary_down(),
            input.pointer.primary_pressed(),
            input.pointer.interact_pos(),
        )
    });
    let pressed_here = primary_pressed && pointer_pos.is_some_and(|pos| delete_rect.contains(pos));
    let pointer_on_button =
        primary_down && pointer_pos.is_some_and(|pos| delete_rect.contains(pos));
    let mut progress = 0.0_f32;
    if pressed_here && !hold.completed {
        hold.started_at = Some(now);
        progress = 0.0;
        ui.ctx().request_repaint_after(Duration::from_millis(16));
    } else if pointer_on_button && !hold.completed {
        let started_at = *hold.started_at.get_or_insert(now);
        let elapsed = (now - started_at).max(0.0);
        progress = (elapsed / DELETE_HOLD_DURATION.as_secs_f64()).clamp(0.0, 1.0) as f32;
        if elapsed >= DELETE_HOLD_DURATION.as_secs_f64() {
            hold.completed = true;
            hold.started_at = None;
            progress = 1.0;
            actions.push(SidebarAction::DeleteSession(item.session_id));
        } else {
            ui.ctx().request_repaint_after(Duration::from_millis(16));
        }
    } else if !primary_down {
        hold = DeleteHoldState::default();
    } else if hold.completed {
        progress = 1.0;
    } else {
        // The pointer left the control while held: cancel the pending delete.
        hold.started_at = None;
    }
    ui.ctx().data_mut(|data| data.insert_temp(hold_id, hold));
    let delete_visible = click_resp.hovered()
        || ui.rect_contains_pointer(row_rect)
        || click_resp.has_focus()
        || delete_resp.hovered()
        || delete_resp.has_focus()
        || delete_resp.is_pointer_button_down_on()
        || pointer_on_button
        || progress > 0.0
        || hold.started_at.is_some()
        || hold.completed;
    paint_session_delete_button(
        ui,
        theme,
        delete_rect,
        &delete_resp,
        progress,
        delete_visible,
    );
    let _ignored = delete_resp.clone().on_hover_text("Hold to delete session");

    let on_title = title_rect.is_some_and(|rect| {
        click_resp
            .interact_pointer_pos()
            .is_some_and(|pos| rect.contains(pos))
    });
    let start_rename = !editing_now && click_resp.double_clicked() && on_title;
    if cancel_rename {
        rename = RenameEditState::default();
    } else if commit_rename {
        let normalized = sanitize_untrusted_text(&rename.draft, MAX_SESSION_TITLE_CHARS);
        let new_title = if normalized.is_empty() {
            None
        } else {
            Some(normalized)
        };
        let unchanged = match (&item.title, new_title.as_deref()) {
            (Some(current), Some(next)) => current == next,
            (None, Some(next)) => next == current_title,
            (None, None) => true,
            (Some(_), None) => false,
        };
        if !unchanged {
            actions.push(SidebarAction::RenameSession(
                item.session_id,
                new_title.unwrap_or_default(),
            ));
        }
        rename = RenameEditState::default();
    } else if start_rename {
        rename.active = true;
        rename.draft = custom_title
            .clone()
            .unwrap_or_else(|| current_title.to_owned());
        rename.focus_pending = true;
        ui.ctx().request_repaint();
    }
    if rename.active {
        ui.ctx()
            .data_mut(|data| data.insert_temp(rename_id, rename));
    } else {
        ui.ctx()
            .data_mut(|data| data.remove::<RenameEditState>(rename_id));
    }

    if click_resp.clicked()
        && !delete_resp.hovered()
        && !pointer_on_button
        && !start_rename
        && !editing_now
    {
        actions.push(SidebarAction::SelectSession(item.session_id));
    }
}

fn paint_session_delete_button(
    ui: &Ui,
    theme: &HarutalTheme,
    rect: Rect,
    response: &egui::Response,
    progress: f32,
    visible: bool,
) {
    if !visible {
        return;
    }
    let painter = ui.painter();
    let radius = CornerRadius::same(3);
    let active = progress > 0.0 || response.hovered() || response.is_pointer_button_down_on();
    if active {
        painter.rect_filled(rect, radius, theme.danger_soft);
    }
    let border = if active {
        theme.danger
    } else {
        theme.danger_border
    };
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    );
    let font = egui::FontId::new((rect.height() * 0.58).clamp(11.0, 22.0), phosphor_family());
    let galley = painter.layout_no_wrap(icon::TRASH.to_owned(), font, theme.danger);
    let icon_pos = Pos2::new(
        rect.center().x - galley.size().x * 0.5,
        rect.center().y - galley.size().y * 0.5,
    );
    painter.galley(icon_pos, std::sync::Arc::clone(&galley), theme.danger);
    let progress = progress.clamp(0.0, 1.0);
    if progress > 0.0 {
        let fill_rect = Rect::from_min_max(
            Pos2::new(rect.left(), rect.bottom() - rect.height() * progress),
            rect.right_bottom(),
        );
        let fill_painter = painter.with_clip_rect(fill_rect.intersect(rect));
        fill_painter.rect_filled(rect, radius, theme.danger);
        fill_painter.galley(icon_pos, galley, Color32::WHITE);
    }
}

/// Renders the slim `42 px` contextual top bar for the active session workspace.
///
/// Only renders the session title, active status pill (hidden when idle), exception-only
/// alerts (`Danger: Full Access`, `<1M window`, unconfigured provider), and the
/// Inspector drawer toggle (`Changes N` when closed, `Collapse` when open). `AGENTS.md`
/// lives in the Inspector `Context` tab.
pub fn show_session_top_bar(
    ui: &mut Ui,
    top_bar: &TopBarView,
    session_title: &str,
    options: SessionTopBarOptions<'_>,
) -> Vec<TopBarAction> {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let mut actions = Vec::new();
    let dot_color = status_color_for_theme(&top_bar.status, &theme);

    let bar_x = ui.max_rect().x_range();
    let bar_resp = egui::Frame::new()
        .fill(theme.win_bg)
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), TOP_BAR_HEIGHT - 16.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.spacing_mut().button_padding = egui::vec2(8.0, 3.0);
                    ui.spacing_mut().interact_size.y = 24.0;
                    let (left_actions, right_actions) =
                        egui::Sides::new().spacing(8.0).shrink_left().show(
                            ui,
                            |ui| {
                                let mut left_acts = Vec::new();
                                ui.spacing_mut().item_spacing.x = 7.0;
                                if ui
                                    .add(
                                        theme
                                            .quiet_button("☰", false)
                                            .icon_only(if options.narrow_sidebar {
                                                icon::LIST
                                            } else {
                                                icon::SIDEBAR_SIMPLE
                                            })
                                            .with_accessible_label("Toggle sidebar")
                                            .min_size(egui::vec2(26.0, 24.0)),
                                    )
                                    .on_hover_text("Toggle sessions sidebar (Ctrl+B)")
                                    .clicked()
                                {
                                    left_acts.push(TopBarAction::ToggleSidebarDrawer);
                                }

                                if let Some(ws) = &top_bar.workspace {
                                    let ws_name = workspace_display_name(ws);
                                    egui::Frame::new()
                                        .fill(theme.view_alt)
                                        .corner_radius(CornerRadius::same(2))
                                        .inner_margin(Margin::symmetric(6, 2))
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new(ws_name)
                                                    .monospace()
                                                    .small()
                                                    .color(theme.fg_sec),
                                            );
                                        });
                                }

                                paint_status_square(ui, 7.0, dot_color);
                                for (ancestor_id, ancestor_label) in options.lineage_trail {
                                    let crumb = ui
                                        .add(
                                            theme
                                                .quiet_button(ancestor_label, false)
                                                .min_size(egui::vec2(0.0, 22.0)),
                                        )
                                        .on_hover_text("Jump to parent session");
                                    if crumb.clicked() {
                                        left_acts.push(TopBarAction::SelectSession(*ancestor_id));
                                    }
                                    ui.label(RichText::new("/").color(theme.fg_muted));
                                }
                                if top_bar.status != SessionUiStatus::Idle {
                                    let status_bg = match top_bar.status {
                                        SessionUiStatus::AwaitingApproval
                                        | SessionUiStatus::Retrying { .. } => theme.warn_soft,
                                        _ => theme.accent_soft,
                                    };
                                    let status_border = match top_bar.status {
                                        SessionUiStatus::AwaitingApproval
                                        | SessionUiStatus::Retrying { .. } => theme.warn_border,
                                        _ => theme.accent,
                                    };
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(session_title).strong().color(theme.fg),
                                        )
                                        .truncate(),
                                    );
                                    theme.paint_pill(
                                        ui,
                                        &status_text(&top_bar.status),
                                        dot_color,
                                        status_bg,
                                        status_border,
                                    );
                                } else {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(session_title).strong().color(theme.fg),
                                        )
                                        .truncate(),
                                    );
                                }
                                left_acts
                            },
                            |ui| {
                                let mut right_acts = Vec::new();
                                ui.spacing_mut().item_spacing.x = 6.0;

                                // Compact Warnings & Diagnostics drawer trigger (ADR 0041 amendment).
                                let warn_label = if options.warnings_unread > 0 {
                                    format!("{}", options.warnings_unread)
                                } else if options.warnings_total > 0 {
                                    format!("{}", options.warnings_total)
                                } else {
                                    String::new()
                                };
                                let warn_btn = if options.warnings_unread > 0 {
                                    theme
                                        .warn_outline_button(warn_label)
                                        .with_icon(icon::WARNING)
                                        .with_accessible_label("Warnings")
                                        .min_size(egui::vec2(0.0, 24.0))
                                } else if warn_label.is_empty() {
                                    theme
                                        .quiet_button("Warnings", options.warnings_open)
                                        .icon_only(icon::WARNING)
                                        .with_accessible_label("Warnings")
                                        .min_size(egui::vec2(26.0, 24.0))
                                } else {
                                    theme
                                        .quiet_button(warn_label, options.warnings_open)
                                        .with_icon(icon::WARNING)
                                        .with_accessible_label("Warnings")
                                        .min_size(egui::vec2(0.0, 24.0))
                                };
                                if ui
                                    .add(warn_btn)
                                    .on_hover_text(if options.warnings_unread > 0 {
                                        "Open Warnings & Diagnostics drawer (unread warnings)"
                                    } else {
                                        "Open Warnings & Diagnostics drawer"
                                    })
                                    .clicked()
                                {
                                    right_acts.push(TopBarAction::ToggleWarningsDrawer);
                                }

                                // Segmented mode switch matching the A+B+D mockup (zero permanent right column).
                                egui::Frame::new()
                                    .fill(theme.view_bg)
                                    .stroke(Stroke::new(1.0, theme.border))
                                    .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                                    .inner_margin(Margin::same(2))
                                    .show(ui, |ui| {
                                        ui.spacing_mut().item_spacing.x = 2.0;
                                        let review_label = if options.diff_added > 0
                                            || options.diff_removed > 0
                                        {
                                            format!(
                                                "Review +{} -{}",
                                                options.diff_added, options.diff_removed
                                            )
                                        } else if options.file_changes_count > 0 {
                                            format!("Review {}", options.file_changes_count)
                                        } else {
                                            "Review".to_owned()
                                        };
                                        for (mode, label, tip) in [
                                            (WorkspaceMode::Review, review_label, "Full-width diff review (Ctrl+D)"),
                                            (WorkspaceMode::Session, "Session".to_owned(), "Focus canvas & context tape"),
                                        ] {
                                            let active = options.mode == mode;
                                            let font = egui::FontId::proportional(theme.meta_px());
                                            let desired = {
                                                let g = ui.painter().layout_no_wrap(
                                                    label.clone(),
                                                    font.clone(),
                                                    theme.fg,
                                                );
                                                egui::vec2((g.size().x + 18.0).max(40.0), 22.0)
                                            };
                                            let (rect, resp) =
                                                ui.allocate_exact_size(desired, Sense::click());
                                            resp.widget_info(|| {
                                                egui::WidgetInfo::labeled(
                                                    egui::Role::Button,
                                                    true,
                                                    &label,
                                                )
                                            });
                                            let hovered = resp.hovered();
                                            let bg = if active {
                                                theme.view_alt
                                            } else if hovered {
                                                mix_color(theme.view_bg, theme.fg, 0.14)
                                            } else {
                                                Color32::TRANSPARENT
                                            };
                                            let fg = if active || hovered {
                                                theme.fg
                                            } else {
                                                theme.fg_muted
                                            };
                                            ui.painter().rect_filled(
                                                rect,
                                                CornerRadius::same(2),
                                                bg,
                                            );
                                            if active {
                                                ui.painter().rect_stroke(
                                                    rect,
                                                    CornerRadius::same(2),
                                                    Stroke::new(1.0, theme.border),
                                                    egui::StrokeKind::Inside,
                                                );
                                            }
                                            let mut job = egui::text::LayoutJob::default();
                                            if mode == WorkspaceMode::Review {
                                                job.append(
                                                    "Review",
                                                    0.0,
                                                    egui::TextFormat {
                                                        font_id: font.clone(),
                                                        color: fg,
                                                        ..Default::default()
                                                    },
                                                );
                                                if options.diff_added > 0
                                                    || options.diff_removed > 0
                                                {
                                                    if options.diff_added > 0 {
                                                        job.append(
                                                            &format!(" +{}", options.diff_added),
                                                            0.0,
                                                            egui::TextFormat {
                                                                font_id: font.clone(),
                                                                color: theme.pos,
                                                                ..Default::default()
                                                            },
                                                        );
                                                    }
                                                    if options.diff_removed > 0 {
                                                        job.append(
                                                            &format!(" -{}", options.diff_removed),
                                                            0.0,
                                                            egui::TextFormat {
                                                                font_id: font.clone(),
                                                                color: theme.danger,
                                                                ..Default::default()
                                                            },
                                                        );
                                                    }
                                                } else if options.file_changes_count > 0 {
                                                    job.append(
                                                        &format!(" {}", options.file_changes_count),
                                                        0.0,
                                                        egui::TextFormat {
                                                            font_id: font.clone(),
                                                            color: fg,
                                                            ..Default::default()
                                                        },
                                                    );
                                                }
                                            } else {
                                                job.append(
                                                    &label,
                                                    0.0,
                                                    egui::TextFormat {
                                                        font_id: font.clone(),
                                                        color: fg,
                                                        ..Default::default()
                                                    },
                                                );
                                            }
                                            let galley = ui.painter().layout_job(job);
                                            ui.painter().galley(
                                                Pos2::new(
                                                    rect.center().x - galley.size().x * 0.5,
                                                    rect.center().y - galley.size().y * 0.5,
                                                ),
                                                galley,
                                                fg,
                                            );
                                            let resp = resp
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .on_hover_text(tip);
                                            if resp.clicked() {
                                                right_acts.push(TopBarAction::SetWorkspaceMode(mode));
                                            }
                                        }
                                    });

                                // Exception-only alerts (zero noise in normal operation).
                                if top_bar.danger_full_access() {
                                    theme
                                        .paint_pill(
                                            ui,
                                            "Danger: Full Access",
                                            theme.danger,
                                            theme.danger_soft,
                                            theme.danger_border,
                                        )
                                        .on_hover_text(
                                            "Full access is active: tools run without approval prompts. Change the mode in Settings.",
                                        );
                                }

                                if !top_bar.provider_model_configured {
                                    let cfg_btn = ui.add(
                                        theme
                                            .warn_outline_button("Configure provider")
                                            .with_icon(icon::WARNING)
                                            .min_size(egui::vec2(0.0, 24.0)),
                                    );
                                    if cfg_btn.clicked() {
                                        right_acts.push(TopBarAction::OpenSettings);
                                    }
                                }

                                if top_bar.context_window.get() < CONTEXT_WINDOW_BASELINE {
                                    theme
                                        .paint_pill(
                                            ui,
                                            "<1M window",
                                            theme.warn,
                                            theme.warn_soft,
                                            theme.warn_border,
                                        )
                                        .on_hover_text(
                                            "This model's context window is below the 1,000,000-token baseline; compaction thresholds are recomputed from the effective window.",
                                        );
                                }

                                if top_bar.effective_input_tokens == 0 {
                                    let pill = theme.paint_pill(
                                        ui,
                                        "0 budget",
                                        theme.danger,
                                        theme.danger_soft,
                                        theme.danger_border,
                                    );
                                    let response = ui.interact(
                                        pill.rect,
                                        ui.make_persistent_id("harutal-zero-budget-pill"),
                                        Sense::click(),
                                    );
                                    if response.clicked() {
                                        right_acts.push(TopBarAction::OpenBudgetSettings);
                                    }
                                    response.on_hover_text(
                                        "No effective input budget: output reserve plus safety margin fills the context window. Click to review the budget preview and lower agent.output_limit_tokens or raise the model's context_window / max_output_tokens in Settings before sending.",
                                    );
                                }
                                right_acts
                            },
                        );
                    actions.extend(left_actions);
                    actions.extend(right_actions);
                },
            );
        });
    let bar_rect = bar_resp.response.rect;
    ui.painter().hline(
        bar_x,
        bar_rect.bottom() - 0.5,
        Stroke::new(1.0, theme.hairline),
    );
    actions
}

/// Renders a slim contextual top bar for non-session screens (Settings, Workspace, Recovery).
pub fn show_utility_top_bar(
    ui: &mut Ui,
    title: &str,
    narrow_sidebar: bool,
    back_label: Option<&str>,
) -> Vec<TopBarAction> {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let mut actions = Vec::new();
    let bar_x = ui.max_rect().x_range();
    let bar_resp = egui::Frame::new()
        .fill(theme.win_bg)
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), TOP_BAR_HEIGHT - 16.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.spacing_mut().button_padding = egui::vec2(8.0, 3.0);
                    ui.spacing_mut().interact_size.y = 24.0;
                    if ui
                        .add(
                            theme
                                .quiet_button("☰", false)
                                .icon_only(if narrow_sidebar {
                                    icon::LIST
                                } else {
                                    icon::SIDEBAR_SIMPLE
                                })
                                .with_accessible_label("Toggle sidebar")
                                .min_size(egui::vec2(26.0, 24.0)),
                        )
                        .on_hover_text("Toggle sessions sidebar (Ctrl+B)")
                        .clicked()
                    {
                        actions.push(TopBarAction::ToggleSidebarDrawer);
                    }
                    ui.label(RichText::new(title).strong().color(theme.fg));
                    if let Some(label) = back_label {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add(
                                    theme
                                        .quiet_button(label, false)
                                        .with_icon(icon::ARROW_LEFT)
                                        .min_size(egui::vec2(0.0, 24.0)),
                                )
                                .clicked()
                            {
                                actions.push(TopBarAction::BackToSession);
                            }
                        });
                    }
                },
            );
        });
    let bar_rect = bar_resp.response.rect;
    ui.painter().hline(
        bar_x,
        bar_rect.bottom() - 0.5,
        Stroke::new(1.0, theme.hairline),
    );
    actions
}

/// Renders the legacy diagnostic summary bar for direct callers and unit tests.
pub fn show_top_bar(ui: &mut Ui, top_bar: &TopBarView) {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    ui.horizontal_wrapped(|ui| {
        match &top_bar.workspace {
            Some(path) => {
                ui.add(
                    egui::Label::new(RichText::new(path.display().to_string()).monospace())
                        .selectable(true),
                );
            }
            None => {
                ui.label(RichText::new("No workspace").weak());
            }
        }
        ui.separator();
        ui.label(RichText::new(model_summary(top_bar)).strong());
        ui.separator();
        permission_badge(ui, top_bar.permission_mode, &theme);
        if top_bar.stateful_responses {
            ui.separator();
            ui.label(
                RichText::new("Responses: stateful")
                    .strong()
                    .color(theme.accent),
            )
            .on_hover_text(
                "Provider-side response state is enabled; the provider retains response state per its retention policy. With response_state = autodetect this falls back to stateless after the provider rejects or ignores chain continuation.",
            );
        }
        ui.separator();
        ui.label(RichText::new(context_pressure_text(top_bar)).strong())
            .on_hover_text(context_pressure_hover(top_bar));
        if let Some(tier) = top_bar.active_reminder_tier {
            ui.label(RichText::new(format!("reminder: {}", reminder_tier_label(tier))).weak());
        }
        ui.separator();
        ui.label(
            RichText::new(format!("state: {}", status_text(&top_bar.status)))
                .strong()
                .color(status_color_for_theme(&top_bar.status, &theme)),
        );
    });
}

fn permission_badge(ui: &mut Ui, mode: PermissionMode, theme: &HarutalTheme) {
    match mode {
        PermissionMode::ReadOnly => {
            ui.label(RichText::new("permission: read-only").weak());
        }
        PermissionMode::WorkspaceWrite => {
            ui.label(RichText::new("permission: workspace-write").weak());
        }
        PermissionMode::DangerFullAccess => {
            ui.label(
                RichText::new("DANGER: danger-full-access (no approval prompts)")
                    .strong()
                    .color(theme.danger),
            )
            .on_hover_text(
                "Full access is active for this session: tools run without approval prompts. Change the mode in Settings.",
            );
        }
    }
}

fn model_summary(top_bar: &TopBarView) -> String {
    if !top_bar.provider_model_configured {
        return "No provider/model configured — open Settings".to_owned();
    }
    match (&top_bar.provider, &top_bar.model) {
        (Some(provider), Some(model)) => {
            let mut text = format!("{provider} / {model}");
            if let Some(reasoning) = &top_bar.reasoning {
                text.push_str(&format!(" (reasoning: {reasoning})"));
            }
            text
        }
        _ => "No provider/model configured — open Settings".to_owned(),
    }
}

fn context_pressure_text(top_bar: &TopBarView) -> String {
    let mut text = match top_bar.context_percent() {
        Some(percent) if top_bar.effective_input_tokens > 0 => format!("Context {percent:.0}%"),
        _ => "Context —".to_owned(),
    };
    if top_bar.context_window.get() < CONTEXT_WINDOW_BASELINE {
        text.push_str(" (sub-1M window)");
    }
    if top_bar.effective_input_tokens == 0 {
        text.push_str(" (no effective input budget)");
    }
    text
}

fn context_pressure_hover(top_bar: &TopBarView) -> String {
    let text = match top_bar.last_input_tokens {
        Some(tokens) => {
            let cache = match top_bar.last_cached_input_tokens {
                Some(cached) => format!(", {cached} of them cached"),
                None => String::new(),
            };
            format!(
                "exact provider-reported last_input_tokens {tokens}{cache} / effective input budget {} (context window {}); a compaction resets the cached prefix, so the next request re-reads the retained context uncached",
                top_bar.effective_input_tokens, top_bar.context_window
            )
        }
        None => format!(
            "no provider usage recorded yet (or cleared by compaction); effective input budget {}, context window {}",
            top_bar.effective_input_tokens, top_bar.context_window
        ),
    };
    if top_bar.effective_input_tokens == 0 {
        format!(
            "{text}; no input budget remains: lower agent.output_limit_tokens or raise the model's context_window / max_output_tokens in Settings before sending"
        )
    } else {
        text
    }
}

fn status_text(status: &SessionUiStatus) -> String {
    match status {
        SessionUiStatus::Retrying {
            attempt,
            max_attempts,
            ..
        } => format!(
            "{} {}/{}",
            status.label(),
            attempt.get(),
            max_attempts.get()
        ),
        SessionUiStatus::WaitingForChildren { running } => {
            format!("Waiting on {running} subagents")
        }
        other => other.label().to_owned(),
    }
}

fn status_color_for_theme(status: &SessionUiStatus, theme: &HarutalTheme) -> Color32 {
    match status {
        SessionUiStatus::Idle => theme.fg_muted,
        SessionUiStatus::Streaming
        | SessionUiStatus::Running
        | SessionUiStatus::WaitingForChildren { .. }
        | SessionUiStatus::Compacting => theme.accent,
        SessionUiStatus::AwaitingApproval | SessionUiStatus::Retrying { .. } => theme.warn,
    }
}

fn reminder_tier_label(tier: ReminderTier) -> &'static str {
    match tier {
        ReminderTier::Soft => "soft",
        ReminderTier::Hard => "hard",
        ReminderTier::Enforced => "enforced",
    }
}

fn paint_status_square(ui: &mut Ui, size: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), Sense::hover());
    ui.painter().rect_filled(
        Rect::from_center_size(rect.center(), egui::vec2(size, size)),
        1.0,
        color,
    );
}

fn render_sidebar_utility_row(
    ui: &mut Ui,
    theme: &HarutalTheme,
    skills_open: bool,
    pending_suggestions_count: usize,
    settings_open: bool,
    actions: &mut Vec<SidebarAction>,
) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let skills_btn = ui
            .add(
                theme
                    .quiet_button("Skills", skills_open)
                    .with_icon(icon::SPARKLE)
                    .with_accessible_label("Skills")
                    .min_size(egui::vec2(0.0, 26.0)),
            )
            .on_hover_text("Open Skills Browser");
        if skills_btn.clicked() {
            actions.push(SidebarAction::ToggleSkills);
        }
        if pending_suggestions_count > 0 {
            theme.paint_pill(
                ui,
                &pending_suggestions_count.to_string(),
                theme.accent,
                theme.accent_soft,
                theme.accent,
            );
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let settings_btn = ui
                .add(
                    theme
                        .quiet_button("Settings", settings_open)
                        .with_icon(icon::GEAR)
                        .min_size(egui::vec2(0.0, 26.0)),
                )
                .on_hover_text("Open schema-generated settings (Ctrl+,)");
            if settings_btn.clicked() {
                actions.push(SidebarAction::ToggleSettings);
            }
        });
    });
}

fn paint_hairline(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().line_segment(
        [
            Pos2::new(rect.left(), rect.center().y),
            Pos2::new(rect.right(), rect.center().y),
        ],
        Stroke::new(1.0, color),
    );
}

#[cfg(test)]
mod tests;
