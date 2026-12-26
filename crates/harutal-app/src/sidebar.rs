//! Workspace/session sidebar and provider/model top bar.

use std::path::{Path, PathBuf};

use egui::{Color32, RichText, ScrollArea, Ui};
use harutal_core::compaction::CONTEXT_WINDOW_BASELINE;
use harutal_core::events::ReminderTier;
use harutal_core::ids::SessionId;
use harutal_core::policy::PermissionMode;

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
    /// The user asked to toggle the Settings panel.
    ToggleSettings,
}

/// Maximum characters kept in one-line session previews and untrusted captions.
const MAX_PREVIEW_CHARS: usize = 120;

/// Danger colour used for the persistent `danger-full-access` warning badge.
const DANGER_COLOR: Color32 = Color32::from_rgb(220, 70, 60);

/// Informational colour used for the persistent stateful Responses badge.
const INFO_COLOR: Color32 = Color32::from_rgb(86, 148, 230);

/// Opens the native folder picker for choosing the single v1 workspace root.
///
/// This blocks the calling thread until the dialog closes and must only be called from the app
/// shell in response to [`SidebarAction::OpenWorkspace`], never from headless tests.
#[must_use]
pub fn pick_workspace_folder() -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title("Open workspace")
        .pick_folder()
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

/// Renders the sidebar: Open workspace, New session, session list, and Settings.
///
/// `settings_open` reflects whether the Settings panel is currently shown. Every user action is
/// returned to the caller; the widget never opens pickers or mutates the view model itself.
pub fn show_sidebar(ui: &mut Ui, app: &AppViewModel, settings_open: bool) -> Vec<SidebarAction> {
    let mut actions = Vec::new();
    ui.vertical(|ui| {
        ui.heading("Harutal");
        if ui
            .button("Open workspace…")
            .on_hover_text("Choose the single workspace folder for v1")
            .clicked()
        {
            actions.push(SidebarAction::OpenWorkspace);
        }
        match &app.workspace {
            Some(path) => {
                ui.label(RichText::new(workspace_display_name(path)).strong());
                ui.add(
                    egui::Label::new(
                        RichText::new(path.display().to_string())
                            .small()
                            .weak()
                            .monospace(),
                    )
                    .selectable(true),
                );
            }
            None => {
                ui.label(RichText::new("No workspace open").weak());
            }
        }
        let can_create = app.workspace.is_some();
        if ui
            .add_enabled(can_create, egui::Button::new("+ New session"))
            .on_disabled_hover_text("Open a workspace before creating a session")
            .clicked()
        {
            actions.push(SidebarAction::NewSession);
        }
        ui.separator();
        ui.label(RichText::new(format!("Sessions ({})", app.sessions.len())).strong());
        let list_height = (ui.available_height() - 36.0).max(60.0);
        ScrollArea::vertical()
            .id_salt("harutal_session_list")
            .max_height(list_height)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if app.sessions.is_empty() {
                    ui.label(RichText::new("No sessions yet").weak());
                } else {
                    let now = jiff::Timestamp::now();
                    for item in &app.sessions {
                        render_session_row(
                            ui,
                            item,
                            app.active_session_id == Some(item.session_id),
                            now,
                            &mut actions,
                        );
                    }
                }
            });
        ui.separator();
        if ui
            .selectable_label(settings_open, "Settings")
            .on_hover_text("Open schema-generated settings")
            .clicked()
        {
            actions.push(SidebarAction::ToggleSettings);
        }
    });
    actions
}

fn render_session_row(
    ui: &mut Ui,
    item: &SessionListItem,
    active: bool,
    now: jiff::Timestamp,
    actions: &mut Vec<SidebarAction>,
) {
    let mut label = format!(
        "{} · {}",
        workspace_display_name(&item.workspace),
        format_updated_at(item.updated_at, now)
    );
    if item.running {
        label.push_str(" · [running]");
    }
    if let Some(preview) = &item.preview {
        let one_line = sanitize_untrusted_text(preview, MAX_PREVIEW_CHARS);
        if !one_line.is_empty() {
            label.push('\n');
            match item.preview_role {
                Some(PreviewRole::User) => label.push_str("You: "),
                Some(PreviewRole::Assistant) => label.push_str("Assistant: "),
                None => {}
            }
            label.push_str(&one_line);
        }
    }
    let clicked = ui
        .push_id(item.session_id, |ui| ui.selectable_label(active, label))
        .inner
        .clicked();
    if clicked {
        actions.push(SidebarAction::SelectSession(item.session_id));
    }
}

/// Renders the top bar for the open workspace and active session.
///
/// Shows the workspace path, provider/model/reasoning, permission mode with a persistent
/// `danger-full-access` warning, the persistent stateful Responses badge, context pressure, the
/// active reminder tier, and the session state.
pub fn show_top_bar(ui: &mut Ui, top_bar: &TopBarView) {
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
        permission_badge(ui, top_bar.permission_mode);
        if top_bar.stateful_responses {
            ui.separator();
            ui.label(RichText::new("Responses: stateful").strong().color(INFO_COLOR))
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
                .color(status_color(&top_bar.status)),
        );
    });
}

fn permission_badge(ui: &mut Ui, mode: PermissionMode) {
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
                    .color(DANGER_COLOR),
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
            let mut text = format!("{provider} · {model}");
            if let Some(reasoning) = &top_bar.reasoning {
                text.push_str(&format!(" · reasoning: {reasoning}"));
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

fn status_color(status: &SessionUiStatus) -> Color32 {
    match status {
        SessionUiStatus::Idle => Color32::GRAY,
        SessionUiStatus::Streaming | SessionUiStatus::Running | SessionUiStatus::Compacting => {
            INFO_COLOR
        }
        SessionUiStatus::AwaitingApproval => DANGER_COLOR,
        SessionUiStatus::Retrying { .. } => Color32::from_rgb(220, 170, 60),
    }
}

fn reminder_tier_label(tier: ReminderTier) -> &'static str {
    match tier {
        ReminderTier::Soft => "soft",
        ReminderTier::Hard => "hard",
        ReminderTier::Enforced => "enforced",
    }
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
    fn sidebar_renders_session_rows_with_preview_running_marker_and_relative_time() {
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
            running: true,
        }];
        let text = render_ui_text(|ui| {
            let _ = show_sidebar(ui, &app, false);
        });
        assert!(text.contains("project · 2m ago · [running]"), "{text}");
        assert!(text.contains("You: hello world evil"), "{text}");
        assert!(!text.contains('\u{202E}'), "{text}");
        assert!(text.contains("Sessions (1)"), "{text}");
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
        assert!(text.contains("+ New session"), "{text}");
        assert!(text.contains("Settings"), "{text}");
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
            text.contains("openai · gpt-5.2 · reasoning: high"),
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
