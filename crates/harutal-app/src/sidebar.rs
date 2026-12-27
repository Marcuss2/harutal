//! Workspace/session sidebar and contextual session top bar.
//!
//! Matches the audited Harutal blueprint:
//! - Recessed `236 px` full-height sidebar with the Pinch H brand header, full-width
//!   `+ New session`, Herdr-style triage groups (`Needs attention`, `Active`, `Recent`),
//!   and bottom-pinned workspace switcher + Settings control.
//! - Slim `42 px` contextual top bar inside the central workspace pane showing only the
//!   active session title, exception alerts (`Danger: Full Access`, `<1M window`),
//!   and the Inspector drawer toggle (`Changes N`). `AGENTS.md` lives in the Inspector
//!   `Context` tab, not in the top bar.

use std::path::{Path, PathBuf};
use std::time::Duration;

use egui::{Color32, CornerRadius, Margin, Pos2, Rect, RichText, ScrollArea, Sense, Stroke, Ui};
use egui_extras::{Size, StripBuilder};
use egui_phosphor::regular as icon;
use harutal_core::compaction::CONTEXT_WINDOW_BASELINE;
use harutal_core::events::ReminderTier;
use harutal_core::ids::SessionId;
use harutal_core::policy::PermissionMode;

use crate::os_theme::{
    CORNER_RADIUS_PX, HarutalTheme, TOP_BAR_HEIGHT, paint_brand_wordmark, paint_pinch_h_logo,
    phosphor_family,
};
use crate::paradox_tooltip::{ParadoxTooltipState, TipId};
use crate::view_model::{AppViewModel, PreviewRole, SessionListItem, SessionUiStatus, TopBarView};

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
    /// The user asked to toggle the Settings panel.
    ToggleSettings,
    /// The user asked to close the narrow overlay sidebar drawer.
    CloseDrawer,
}

/// User actions emitted by the contextual top bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopBarAction {
    /// Open or close the narrow overlay sidebar drawer (`< 880 px`).
    ToggleSidebarDrawer,
    /// Open or close the right Inspector drawer.
    ToggleInspector,
    /// Return from Settings/recovery view to the active session.
    BackToSession,
    /// Open Settings (for example from an unconfigured-provider alert).
    OpenSettings,
}

/// Configuration for the contextual session top bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionTopBarOptions {
    /// Whether the sidebar is collapsed into an overlay drawer (`width < 880 px`).
    pub narrow_sidebar: bool,
    /// Whether the right Inspector is currently visible.
    pub inspector_open: bool,
    /// Number of edited/created files in the active session (shown on the Inspector toggle).
    pub file_changes_count: usize,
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
    show_sidebar_with_options(ui, app, settings_open, false, None)
}

/// Renders the sidebar with optional drawer close button and Paradox tooltip registration.
pub fn show_sidebar_with_options(
    ui: &mut Ui,
    app: &AppViewModel,
    settings_open: bool,
    show_close_button: bool,
    tooltips: Option<&mut ParadoxTooltipState>,
) -> Vec<SidebarAction> {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let mut actions = Vec::new();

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
                    paint_pinch_h_logo(ui.painter(), logo_rect, theme.fg, theme.accent);
                    paint_brand_wordmark(ui, 15.0, theme.fg);
                    if show_close_button {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add(
                                    theme
                                        .quiet_button("×", false)
                                        .icon_only(icon::X)
                                        .min_size(egui::vec2(26.0, 26.0)),
                                )
                                .on_hover_text("Close sidebar")
                                .clicked()
                            {
                                actions.push(SidebarAction::CloseDrawer);
                            }
                        });
                    }
                },
            );
        });
    let header_rect = header_resp.response.rect;
    ui.painter().hline(
        header_x,
        header_rect.bottom() - 0.5,
        Stroke::new(1.0, theme.hairline),
    );

    egui::Frame::new()
        .inner_margin(Margin::symmetric(10, 10))
        .show(ui, |ui| {
            let can_create = app.workspace.is_some();
            let new_btn = ui
                .add_enabled(
                    can_create,
                    theme
                        .secondary_button("New session")
                        .with_icon(icon::PLUS)
                        .with_accessible_label("+ New session")
                        .min_size(egui::vec2(ui.available_width(), 30.0)),
                )
                .on_disabled_hover_text("Open a workspace before creating a session");
            if new_btn.clicked() {
                actions.push(SidebarAction::NewSession);
            }
        });

    // Bottom-pinned workspace switcher + Settings footer mounted via `Panel::bottom` so it
    // auto-sizes cleanly at any OS font size and never clips off the bottom edge.
    let footer_id = if show_close_button {
        "harutal_sidebar_footer_drawer"
    } else {
        "harutal_sidebar_footer"
    };
    let footer_min_h = if app.workspace.is_some() {
        (theme.body_px() + theme.meta_px() + 34.0).max(60.0)
    } else {
        (theme.meta_px() + 90.0).max(102.0)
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
                    if let Some(path) = &app.workspace {
                        let display = workspace_display_name(path);
                        let path_str = path.display().to_string();
                        let row_h = (theme.body_px() + theme.meta_px() + 14.0).max(38.0);
                        ui.allocate_ui_with_layout(
                            egui::vec2(ui.available_width(), row_h),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                StripBuilder::new(ui)
                                    .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                                    .size(Size::remainder().at_least(80.0))
                                    .size(Size::exact(88.0))
                                    .horizontal(|mut strip| {
                                        strip.cell(|ui| {
                                            let ws_w = ui.available_width().max(64.0);
                                            let ws_id = ui.scope_id().with("sidebar_workspace_switch");
                                            let mut prepared = egui::Frame::new()
                                                .fill(Color32::TRANSPARENT)
                                                .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                                                .inner_margin(Margin::symmetric(6, 4))
                                                .begin(ui);
                                            {
                                                let content_ui = &mut prepared.content_ui;
                                                content_ui.set_width((ws_w - 12.0).max(52.0));
                                                content_ui.set_max_width((ws_w - 12.0).max(52.0));
                                                content_ui.vertical(|ui| {
                                                    ui.spacing_mut().item_spacing.y = 1.0;
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(&display)
                                                                .strong()
                                                                .color(theme.fg),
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
                                                ws_resp
                                                    .clone()
                                                    .on_hover_text("Click to switch workspace folder");
                                            }
                                            if ws_resp.clicked() {
                                                actions.push(SidebarAction::OpenWorkspace);
                                            }
                                        });
                                        strip.cell(|ui| {
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    let settings_btn = ui
                                                        .add(
                                                            theme
                                                                .quiet_button(
                                                                    "Settings",
                                                                    settings_open,
                                                                )
                                                                .with_icon(icon::GEAR)
                                                                .min_size(egui::vec2(84.0, 26.0)),
                                                        )
                                                        .on_hover_text(
                                                            "Open schema-generated settings (Ctrl+,)",
                                                        );
                                                    if settings_btn.clicked() {
                                                        actions.push(SidebarAction::ToggleSettings);
                                                    }
                                                },
                                            );
                                        });
                                    });
                            },
                        );
                    } else {
                        ui.spacing_mut().item_spacing.y = 6.0;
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
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let settings_btn = ui
                                .add(
                                    theme
                                        .quiet_button("Settings", settings_open)
                                        .with_icon(icon::GEAR)
                                        .min_size(egui::vec2(84.0, 26.0)),
                                )
                                .on_hover_text("Open schema-generated settings (Ctrl+,)");
                            if settings_btn.clicked() {
                                actions.push(SidebarAction::ToggleSettings);
                            }
                        });
                    }
                });
        });

    // Triage session list filling all remaining middle height above the auto-sized bottom footer.
    ScrollArea::vertical()
        .id_salt(("harutal_session_list", show_close_button))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Frame::new()
                .inner_margin(Margin::symmetric(8, 2))
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    if app.sessions.is_empty() {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("No sessions yet")
                                .small()
                                .color(theme.fg_muted),
                        );
                    } else {
                        let now = jiff::Timestamp::now();
                        let (attention, active_items, recent) = triage_sessions(app);
                        if !attention.is_empty() {
                            render_triage_group_header(ui, "Needs attention", theme.warn);
                            for (item, row_status) in attention {
                                render_session_row(
                                    ui,
                                    &theme,
                                    item,
                                    app.active_session_id == Some(item.session_id),
                                    row_status,
                                    now,
                                    &mut actions,
                                );
                            }
                            ui.add_space(6.0);
                        }
                        if !active_items.is_empty() {
                            render_triage_group_header(ui, "Active", theme.accent);
                            for item in active_items {
                                render_session_row(
                                    ui,
                                    &theme,
                                    item,
                                    app.active_session_id == Some(item.session_id),
                                    RowStatus::Active,
                                    now,
                                    &mut actions,
                                );
                            }
                            ui.add_space(6.0);
                        }
                        if !recent.is_empty() {
                            render_triage_group_header(ui, "Recent", theme.fg_muted);
                            for item in recent {
                                render_session_row(
                                    ui,
                                    &theme,
                                    item,
                                    app.active_session_id == Some(item.session_id),
                                    RowStatus::Idle,
                                    now,
                                    &mut actions,
                                );
                            }
                        }
                    }
                });
        });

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

    for item in &app.sessions {
        let is_selected = app.active_session_id == Some(item.session_id);
        let is_log_error = error_session == Some(item.session_id);
        let is_approval = is_selected && app.top_bar.status == SessionUiStatus::AwaitingApproval;
        let is_active = item.running || (is_selected && app.top_bar.status.is_active());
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

fn render_triage_group_header(ui: &mut Ui, label: &str, color: Color32) {
    ui.horizontal(|ui| {
        ui.add_space(4.0);
        ui.label(RichText::new(label).size(11.0).color(color));
    });
}

fn render_session_row(
    ui: &mut Ui,
    theme: &HarutalTheme,
    item: &SessionListItem,
    selected: bool,
    status: RowStatus,
    now: jiff::Timestamp,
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
    let preview_line = item.preview.as_deref().and_then(|raw| {
        let one_line = sanitize_untrusted_text(raw, MAX_PREVIEW_CHARS);
        if one_line.is_empty() {
            None
        } else {
            let prefix = match item.preview_role {
                Some(PreviewRole::User) => "You: ",
                Some(PreviewRole::Assistant) => "Assistant: ",
                None => "",
            };
            Some(format!("{prefix}{one_line}"))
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
        .unwrap_or_else(|| preview_line.as_deref().unwrap_or(&ws_name));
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
                        ui.add(
                            egui::Label::new(RichText::new(&ws_name).small().color(theme.fg_muted))
                                .truncate(),
                        );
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
    paint_session_delete_button(ui, theme, delete_rect, &delete_resp, progress);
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
) {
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
/// Inspector drawer toggle (`Changes N`). `AGENTS.md` lives in the Inspector `Context` tab.
pub fn show_session_top_bar(
    ui: &mut Ui,
    top_bar: &TopBarView,
    session_title: &str,
    options: SessionTopBarOptions,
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
                    let (left_action, right_actions) =
                        egui::Sides::new().spacing(8.0).shrink_left().show(
                            ui,
                            |ui| {
                                let mut left_act = None;
                                ui.spacing_mut().item_spacing.x = 8.0;
                                if options.narrow_sidebar
                                    && ui
                                        .add(
                                            theme
                                                .quiet_button("☰", false)
                                                .icon_only(icon::LIST)
                                                .min_size(egui::vec2(26.0, 24.0)),
                                        )
                                        .on_hover_text("Open sessions sidebar")
                                        .clicked()
                                {
                                    left_act = Some(TopBarAction::ToggleSidebarDrawer);
                                }

                                paint_status_square(ui, 7.0, dot_color);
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
                                left_act
                            },
                            |ui| {
                                let mut right_acts = Vec::new();
                                ui.spacing_mut().item_spacing.x = 6.0;
                                let insp_label = if options.file_changes_count > 0 {
                                    format!("Changes {}", options.file_changes_count)
                                } else {
                                    "Inspector".to_owned()
                                };
                                if ui
                                    .add(
                                        theme
                                            .quiet_button(insp_label, options.inspector_open)
                                            .with_icon(icon::SIDEBAR_SIMPLE)
                                            .min_size(egui::vec2(0.0, 24.0)),
                                    )
                                    .on_hover_text("Toggle Inspector drawer (Ctrl+Shift+I)")
                                    .clicked()
                                {
                                    right_acts.push(TopBarAction::ToggleInspector);
                                }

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

                                if top_bar.context_window < CONTEXT_WINDOW_BASELINE {
                                    theme.paint_pill(
                                        ui,
                                        "<1M window",
                                        theme.warn,
                                        theme.warn_soft,
                                        theme.warn_border,
                                    );
                                }

                                if top_bar.effective_input_tokens == 0 {
                                    theme.paint_pill(
                                        ui,
                                        "0 budget",
                                        theme.danger,
                                        theme.danger_soft,
                                        theme.danger_border,
                                    );
                                }
                                right_acts
                            },
                        );
                    if let Some(act) = left_action {
                        actions.push(act);
                    }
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
                    if narrow_sidebar
                        && ui
                            .add(
                                theme
                                    .quiet_button("☰", false)
                                    .icon_only(icon::LIST)
                                    .min_size(egui::vec2(26.0, 24.0)),
                            )
                            .on_hover_text("Open sessions sidebar")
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
                "Provider-side response state is enabled; the provider retains response state per its retention policy. With response_state = autodetect this falls back to stateless after the provider rejects chain continuation.",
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
    let mut text = match top_bar.context_percent {
        Some(percent) if top_bar.effective_input_tokens > 0 => format!("Context {percent:.0}%"),
        _ => "Context —".to_owned(),
    };
    if top_bar.context_window < CONTEXT_WINDOW_BASELINE {
        text.push_str(" (sub-1M window)");
    }
    if top_bar.effective_input_tokens == 0 {
        text.push_str(" (no effective input budget)");
    }
    text
}

fn context_pressure_hover(top_bar: &TopBarView) -> String {
    match top_bar.last_input_tokens {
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
        other => other.label().to_owned(),
    }
}

fn status_color_for_theme(status: &SessionUiStatus, theme: &HarutalTheme) -> Color32 {
    match status {
        SessionUiStatus::Idle => theme.fg_muted,
        SessionUiStatus::Streaming | SessionUiStatus::Running | SessionUiStatus::Compacting => {
            theme.accent
        }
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
mod tests {
    use std::num::NonZeroU32;
    use std::time::Duration;

    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;

    use super::*;

    #[test]
    fn sanitizes_untrusted_captions() {
        let raw = "  evil\u{202E}name\nwith\u{0000}controls\tand   spaces  ";
        assert_eq!(
            sanitize_untrusted_text(raw, 80),
            "evil name with controls and spaces"
        );
        assert_eq!(sanitize_untrusted_text("abcdef", 3), "abc…");
        assert_eq!(sanitize_untrusted_text("   ", 10), "");
    }

    #[test]
    fn formats_relative_update_times() {
        let base = jiff::Timestamp::from_second(1_800_000_000).unwrap();
        let earlier = |seconds: i64| jiff::Timestamp::from_second(1_800_000_000 - seconds).unwrap();
        assert_eq!(format_updated_at(earlier(10), base), "just now");
        assert_eq!(format_updated_at(earlier(120), base), "2m ago");
        assert_eq!(format_updated_at(earlier(7_200), base), "2h ago");
        assert_eq!(format_updated_at(earlier(3 * 86_400), base), "3d ago");
        assert_eq!(format_updated_at(earlier(30 * 86_400), base), "2026-12-16");
    }

    #[test]
    fn workspace_display_name_uses_final_component() {
        assert_eq!(
            workspace_display_name(Path::new("/home/me/project")),
            "project"
        );
        assert_eq!(workspace_display_name(Path::new("/")), "/");
    }

    fn session_id(seconds: u64) -> SessionId {
        SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, seconds, 0))
    }

    fn sample_top_bar() -> TopBarView {
        TopBarView {
            workspace: Some(PathBuf::from("/workspace/demo")),
            provider: Some("openai".to_owned()),
            model: Some("gpt-5.2".to_owned()),
            reasoning: Some("high".to_owned()),
            permission_mode: PermissionMode::WorkspaceWrite,
            stateful_responses: false,
            provider_model_configured: true,
            last_input_tokens: Some(400_000),
            last_cached_input_tokens: None,
            effective_input_tokens: 869_952,
            context_window: 1_000_000,
            output_limit_tokens: 128_000,
            context_percent: Some(45.98),
            status: SessionUiStatus::Idle,
            active_reminder_tier: None,
        }
    }

    fn collect_shape_text(shapes: &[egui::epaint::ClippedShape]) -> String {
        let mut out = String::new();
        for clipped in shapes {
            collect_one_shape(&clipped.shape, &mut out);
        }
        out
    }

    fn collect_one_shape(shape: &egui::epaint::Shape, out: &mut String) {
        match shape {
            egui::epaint::Shape::Text(text) => {
                out.push_str(text.galley.text());
                out.push('\n');
            }
            egui::epaint::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect_one_shape(shape, out);
                }
            }
            _ => {}
        }
    }

    fn render_ui_text(mut build: impl FnMut(&mut Ui)) -> String {
        let ctx = egui::Context::default();
        crate::app::install_system_fonts(&ctx);
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1100.0, 900.0),
            )),
            ..Default::default()
        };
        let output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| build(ui));
        });
        let text = collect_shape_text(&output.shapes);
        output.drop_without_applying_deltas();
        text
    }

    fn click_sidebar(
        app: &AppViewModel,
        settings_open: bool,
        label_contains: &str,
    ) -> Vec<SidebarAction> {
        let mut harness = Harness::builder()
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, actions: &mut Vec<SidebarAction>| {
                    actions.extend(show_sidebar(ui, app, settings_open));
                },
                Vec::new(),
            );
        harness.run();
        harness.get_by_label_contains(label_contains).click();
        harness.run();
        harness.state().clone()
    }

    #[test]
    fn sidebar_emits_open_workspace_settings_new_session_and_select_actions() {
        let mut app = AppViewModel::new();
        assert_eq!(
            click_sidebar(&app, false, "Open workspace"),
            vec![SidebarAction::OpenWorkspace]
        );
        assert_eq!(
            click_sidebar(&app, false, "Settings"),
            vec![SidebarAction::ToggleSettings]
        );
        assert!(click_sidebar(&app, false, "+ New session").is_empty());

        app.workspace = Some(PathBuf::from("/workspace/demo"));
        let id = session_id(10);
        app.sessions = vec![SessionListItem {
            session_id: id,
            workspace: PathBuf::from("/workspace/demo"),
            created_at: jiff::Timestamp::from_second(1_800_000_000).unwrap(),
            updated_at: jiff::Timestamp::from_second(1_800_000_000).unwrap(),
            preview: Some("preview one".to_owned()),
            preview_role: Some(PreviewRole::User),
            title: None,
            running: false,
        }];
        assert_eq!(
            click_sidebar(&app, false, "+ New session"),
            vec![SidebarAction::NewSession]
        );
        assert_eq!(
            click_sidebar(&app, false, "preview one"),
            vec![SidebarAction::SelectSession(id)]
        );
    }

    #[test]
    fn sidebar_renders_triage_groups_with_sanitized_preview_and_relative_time() {
        let now = jiff::Timestamp::now();
        let updated_at = jiff::Timestamp::from_second(now.as_second() - 120).unwrap();
        let mut app = AppViewModel::new();
        app.workspace = Some(PathBuf::from("/workspace/demo"));
        app.sessions = vec![SessionListItem {
            session_id: session_id(11),
            workspace: PathBuf::from("/home/me/project"),
            created_at: updated_at,
            updated_at,
            preview: Some("hello\nworld\u{202E}evil".to_owned()),
            preview_role: Some(PreviewRole::User),
            title: None,
            running: true,
        }];
        let text = render_ui_text(|ui| {
            let _ = show_sidebar(ui, &app, false);
        });
        assert!(text.contains("Active"), "{text}");
        assert!(text.contains("project"), "{text}");
        assert!(text.contains("2m ago"), "{text}");
        assert!(!text.contains('·'), "no middle dots in sidebar: {text}");
        assert!(text.contains("You: hello world evil"), "{text}");
        assert!(!text.contains('\u{202E}'), "{text}");
        assert!(!text.contains("No workspace open"), "{text}");
    }

    #[test]
    fn sidebar_shows_empty_states_without_workspace() {
        let app = AppViewModel::new();
        let text = render_ui_text(|ui| {
            let _ = show_sidebar(ui, &app, false);
        });
        assert!(text.contains("No workspace open"), "{text}");
        assert!(text.contains("No sessions yet"), "{text}");
        assert!(text.contains("Open workspace…"), "{text}");
        assert!(text.contains("New session"), "{text}");
        assert!(text.contains("Settings"), "{text}");
    }

    #[test]
    fn sidebar_prefers_custom_title_over_preview() {
        let mut app = AppViewModel::new();
        app.workspace = Some(PathBuf::from("/workspace/demo"));
        app.sessions = vec![SessionListItem {
            session_id: session_id(13),
            workspace: PathBuf::from("/workspace/demo"),
            created_at: jiff::Timestamp::from_second(1_800_000_000).unwrap(),
            updated_at: jiff::Timestamp::from_second(1_800_000_000).unwrap(),
            preview: Some("preview text".to_owned()),
            preview_role: Some(PreviewRole::User),
            title: Some("Release checklist".to_owned()),
            running: false,
        }];
        let text = render_ui_text(|ui| {
            let _ = show_sidebar(ui, &app, false);
        });
        assert!(text.contains("Release checklist"), "{text}");
        assert!(!text.contains("You: preview text"), "{text}");
    }

    #[test]
    fn sidebar_double_click_title_edits_and_emits_rename() {
        let mut app = AppViewModel::new();
        app.workspace = Some(PathBuf::from("/workspace/demo"));
        let id = session_id(14);
        app.sessions = vec![SessionListItem {
            session_id: id,
            workspace: PathBuf::from("/workspace/demo"),
            created_at: jiff::Timestamp::from_second(1_800_000_000).unwrap(),
            updated_at: jiff::Timestamp::from_second(1_800_000_000).unwrap(),
            preview: Some("Original name".to_owned()),
            preview_role: Some(PreviewRole::User),
            title: None,
            running: false,
        }];
        let mut harness = Harness::builder()
            .with_step_dt(0.05)
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, actions: &mut Vec<SidebarAction>| {
                    actions.extend(show_sidebar(ui, &app, false));
                },
                Vec::new(),
            );
        harness.run();
        let center = harness
            .query_by_label_contains("You: Original name")
            .expect("session title renders")
            .rect()
            .center();
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(center));
        for _ in 0..2 {
            for pressed in [true, false] {
                harness.input_mut().events.push(egui::Event::PointerButton {
                    pos: center,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                });
            }
        }
        harness.step();
        harness.step();
        let editor = harness
            .query_by_role(egui::accesskit::Role::TextInput)
            .expect("double-click opens an inline title editor");
        assert!(editor.is_focused(), "inline title editor takes focus");
        editor.set_text_value_accesskit("Release checklist");
        harness.step();
        harness.key_press(egui::Key::Enter);
        harness.step();
        harness.step();
        assert!(
            harness
                .state()
                .iter()
                .any(|action| matches!(action, SidebarAction::RenameSession(session, title) if *session == id && title == "Release checklist")),
            "{:?}",
            harness.state()
        );
    }

    #[test]
    fn sidebar_escape_cancels_title_editing_without_rename() {
        let mut app = AppViewModel::new();
        app.workspace = Some(PathBuf::from("/workspace/demo"));
        let id = session_id(15);
        app.sessions = vec![SessionListItem {
            session_id: id,
            workspace: PathBuf::from("/workspace/demo"),
            created_at: jiff::Timestamp::from_second(1_800_000_000).unwrap(),
            updated_at: jiff::Timestamp::from_second(1_800_000_000).unwrap(),
            preview: Some("Keep me".to_owned()),
            preview_role: Some(PreviewRole::User),
            title: None,
            running: false,
        }];
        let mut harness = Harness::builder()
            .with_step_dt(0.05)
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, actions: &mut Vec<SidebarAction>| {
                    actions.extend(show_sidebar(ui, &app, false));
                },
                Vec::new(),
            );
        harness.run();
        let center = harness
            .query_by_label_contains("You: Keep me")
            .expect("session title renders")
            .rect()
            .center();
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(center));
        for _ in 0..2 {
            for pressed in [true, false] {
                harness.input_mut().events.push(egui::Event::PointerButton {
                    pos: center,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                });
            }
        }
        harness.step();
        harness.step();
        let editor = harness
            .query_by_role(egui::accesskit::Role::TextInput)
            .expect("double-click opens an inline title editor");
        editor.set_text_value_accesskit("Discarded");
        harness.step();
        harness.key_press(egui::Key::Escape);
        harness.step();
        harness.step();
        assert!(
            harness
                .state()
                .iter()
                .all(|action| !matches!(action, SidebarAction::RenameSession(..))),
            "{:?}",
            harness.state()
        );
        assert!(
            harness.query_by_label_contains("You: Keep me").is_some(),
            "cancelled editing restores the original title"
        );
    }

    #[test]
    fn sidebar_delete_button_requires_a_full_hold_and_cancels_on_early_release() {
        let mut app = AppViewModel::new();
        app.workspace = Some(PathBuf::from("/workspace/demo"));
        let id = session_id(12);
        app.sessions = vec![SessionListItem {
            session_id: id,
            workspace: PathBuf::from("/workspace/demo"),
            created_at: jiff::Timestamp::from_second(1_800_000_000).unwrap(),
            updated_at: jiff::Timestamp::from_second(1_800_000_000).unwrap(),
            preview: Some("Delete me".to_owned()),
            preview_role: Some(PreviewRole::User),
            title: None,
            running: false,
        }];
        let mut harness = Harness::builder()
            .with_step_dt(0.05)
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, actions: &mut Vec<SidebarAction>| {
                    actions.extend(show_sidebar(ui, &app, false));
                },
                Vec::new(),
            );
        harness.run();
        let rect = harness.get_by_label_contains("Delete session").rect();
        let center = rect.center();

        // Press and release before the fill completes: nothing is deleted or selected.
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(center));
        harness.step();
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: center,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        harness.step();
        for _ in 0..4 {
            harness.step();
        }
        assert!(
            !harness
                .state()
                .iter()
                .any(|action| matches!(action, SidebarAction::DeleteSession(_))),
            "early release must not delete: {:?}",
            harness.state()
        );
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: center,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        harness.step();
        harness.step();
        assert!(harness.state().is_empty(), "{:?}", harness.state());

        // Press and hold past the threshold: the row emits exactly one delete action.
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: center,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        harness.step();
        for _ in 0..24 {
            harness.step();
            if harness
                .state()
                .iter()
                .any(|action| matches!(action, SidebarAction::DeleteSession(_)))
            {
                break;
            }
        }
        assert_eq!(harness.state(), &vec![SidebarAction::DeleteSession(id)]);
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: center,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        harness.step();
        assert_eq!(
            harness
                .state()
                .iter()
                .filter(|action| matches!(action, SidebarAction::DeleteSession(_)))
                .count(),
            1,
            "holding must emit one delete action, not repeat"
        );
    }

    #[test]
    fn session_top_bar_shows_exception_alerts_only_when_active() {
        let idle = sample_top_bar();
        let quiet = render_ui_text(|ui| {
            let _ = show_session_top_bar(
                ui,
                &idle,
                "Refactor theme",
                SessionTopBarOptions {
                    narrow_sidebar: false,
                    inspector_open: true,
                    file_changes_count: 3,
                },
            );
        });
        assert!(quiet.contains("Refactor theme"), "{quiet}");
        assert!(quiet.contains("Changes 3"), "{quiet}");
        assert!(!quiet.contains("Danger"), "{quiet}");
        assert!(!quiet.contains("Stateful"), "{quiet}");
        assert!(!quiet.contains("AGENTS.md"), "{quiet}");

        let mut noisy = sample_top_bar();
        noisy.permission_mode = PermissionMode::DangerFullAccess;
        noisy.stateful_responses = true;
        let alerts = render_ui_text(|ui| {
            let _ = show_session_top_bar(
                ui,
                &noisy,
                "Refactor theme",
                SessionTopBarOptions {
                    narrow_sidebar: true,
                    inspector_open: false,
                    file_changes_count: 0,
                },
            );
        });
        assert!(alerts.contains("Danger: Full Access"), "{alerts}");
        assert!(
            !alerts.contains("Stateful"),
            "the top bar never advertises provider-side response state: {alerts}"
        );
        assert!(alerts.contains("Inspector"), "{alerts}");
    }

    #[test]
    fn top_bar_renders_workspace_model_permission_badges_context_and_state() {
        let mut top_bar = sample_top_bar();
        top_bar.permission_mode = PermissionMode::DangerFullAccess;
        top_bar.stateful_responses = true;
        top_bar.status = SessionUiStatus::Retrying {
            attempt: NonZeroU32::new(2).unwrap(),
            max_attempts: NonZeroU32::new(3).unwrap(),
            delay: Duration::from_secs(4),
        };
        top_bar.active_reminder_tier = Some(ReminderTier::Hard);
        let text = render_ui_text(|ui| show_top_bar(ui, &top_bar));
        assert!(text.contains("/workspace/demo"), "{text}");
        assert!(
            text.contains("openai / gpt-5.2 (reasoning: high)"),
            "{text}"
        );
        assert!(
            text.contains("DANGER: danger-full-access (no approval prompts)"),
            "{text}"
        );
        assert!(text.contains("Responses: stateful"), "{text}");
        assert!(text.contains("Context 46%"), "{text}");
        assert!(text.contains("reminder: hard"), "{text}");
        assert!(text.contains("state: retrying 2/3"), "{text}");
    }

    #[test]
    fn top_bar_hides_danger_and_stateful_badges_when_inactive() {
        let top_bar = sample_top_bar();
        let text = render_ui_text(|ui| show_top_bar(ui, &top_bar));
        assert!(text.contains("permission: workspace-write"), "{text}");
        assert!(!text.contains("DANGER"), "{text}");
        assert!(!text.contains("Responses: stateful"), "{text}");
        assert!(text.contains("state: idle"), "{text}");
    }

    #[test]
    fn context_pressure_hover_reports_cached_input_tokens() {
        let mut top_bar = sample_top_bar();
        top_bar.last_input_tokens = Some(647_976);
        top_bar.last_cached_input_tokens = Some(647_436);
        let hover = context_pressure_hover(&top_bar);
        assert!(hover.contains("647976"), "{hover}");
        assert!(hover.contains("647436 of them cached"), "{hover}");
        assert!(hover.contains("resets the cached prefix"), "{hover}");
        top_bar.last_cached_input_tokens = None;
        let hover = context_pressure_hover(&top_bar);
        assert!(!hover.contains("of them cached"), "{hover}");
    }

    #[test]
    fn top_bar_shows_unconfigured_model_and_context_warnings() {
        let mut top_bar = sample_top_bar();
        top_bar.provider = None;
        top_bar.model = None;
        top_bar.reasoning = None;
        top_bar.provider_model_configured = false;
        top_bar.last_input_tokens = None;
        top_bar.effective_input_tokens = 0;
        top_bar.context_window = 500_000;
        top_bar.context_percent = None;
        let text = render_ui_text(|ui| show_top_bar(ui, &top_bar));
        assert!(
            text.contains("No provider/model configured — open Settings"),
            "{text}"
        );
        assert!(text.contains("Context —"), "{text}");
        assert!(text.contains("(sub-1M window)"), "{text}");
        assert!(text.contains("(no effective input budget)"), "{text}");
        let mut unconfigured = sample_top_bar();
        unconfigured.provider_model_configured = false;
        let text = render_ui_text(|ui| show_top_bar(ui, &unconfigured));
        assert!(
            text.contains("No provider/model configured — open Settings"),
            "{text}"
        );
    }
}
