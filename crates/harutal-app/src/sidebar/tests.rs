//! Unit tests for `sidebar`.

use std::num::NonZeroU32;
use std::time::Duration;

use egui_kittest::Harness;
use egui_kittest::kittest::Queryable as _;

use super::*;
use crate::view_model::PreviewRole;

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
        provider: Some(harutal_core::ids::ProviderId::try_new("openai".to_owned()).unwrap()),
        model: Some(harutal_core::ids::ModelId::try_new("gpt-5.2".to_owned()).unwrap()),
        reasoning: Some(harutal_core::ids::ReasoningLevel::try_new("high".to_owned()).unwrap()),
        permission_mode: PermissionMode::WorkspaceWrite,
        stateful_responses: false,
        provider_model_configured: true,
        last_input_tokens: Some(400_000),
        last_cached_input_tokens: None,
        effective_input_tokens: 869_952,
        context_window: std::num::NonZeroU64::new(1_000_000).unwrap(),
        output_limit_tokens: std::num::NonZeroU64::new(128_000).unwrap(),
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
        lineage: None,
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
        lineage: None,
    }];
    let text = render_ui_text(|ui| {
        let _ = show_sidebar(ui, &app, false);
    });
    assert!(text.contains("Active"), "{text}");
    assert!(text.contains("project"), "{text}");
    assert!(text.contains("2m ago"), "{text}");
    assert!(!text.contains('·'), "no middle dots in sidebar: {text}");
    assert!(text.contains("hello world evil"), "{text}");
    assert!(!text.contains("You: "), "{text}");
    assert!(!text.contains("Assistant: "), "{text}");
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
fn sidebar_automatic_title_strips_markdown_and_role_prefix() {
    let mut app = AppViewModel::new();
    app.workspace = Some(PathBuf::from("/workspace/demo"));
    app.sessions = vec![SessionListItem {
        session_id: session_id(16),
        workspace: PathBuf::from("/workspace/demo"),
        created_at: jiff::Timestamp::from_second(1_800_000_000).unwrap(),
        updated_at: jiff::Timestamp::from_second(1_800_000_000).unwrap(),
        preview: Some("## **Fix** `sidebar`\nnow\u{0007}".to_owned()),
        preview_role: Some(PreviewRole::Assistant),
        title: None,
        running: false,
        lineage: None,
    }];
    let text = render_ui_text(|ui| {
        let _ = show_sidebar(ui, &app, false);
    });
    assert!(text.contains("Fix sidebar now"), "{text}");
    assert!(!text.contains("##"), "{text}");
    assert!(!text.contains("**"), "{text}");
    assert!(!text.contains('`'), "{text}");
    assert!(!text.contains("Assistant: "), "{text}");
}

#[test]
fn sidebar_delete_control_is_hidden_on_idle_rows() {
    let mut app = AppViewModel::new();
    app.workspace = Some(PathBuf::from("/workspace/demo"));
    app.sessions = vec![SessionListItem {
        session_id: session_id(17),
        workspace: PathBuf::from("/workspace/demo"),
        created_at: jiff::Timestamp::from_second(1_800_000_000).unwrap(),
        updated_at: jiff::Timestamp::from_second(1_800_000_000).unwrap(),
        preview: Some("Quiet row".to_owned()),
        preview_role: Some(PreviewRole::User),
        title: None,
        running: false,
        lineage: None,
    }];
    let text = render_ui_text(|ui| {
        let _ = show_sidebar(ui, &app, false);
    });
    assert!(text.contains("Quiet row"), "{text}");
    assert!(
        !text.contains(icon::TRASH),
        "idle session rows must not paint the trash control: {text}"
    );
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
        lineage: None,
    }];
    let text = render_ui_text(|ui| {
        let _ = show_sidebar(ui, &app, false);
    });
    assert!(text.contains("Release checklist"), "{text}");
    assert!(!text.contains("preview text"), "{text}");
    assert!(!text.contains("You: "), "{text}");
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
        lineage: None,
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
        .query_by_label_contains("Original name")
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
        lineage: None,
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
        .query_by_label_contains("Keep me")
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
        harness.query_by_label_contains("Keep me").is_some(),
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
        lineage: None,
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
                file_changes_count: 3,
                mode: WorkspaceMode::Session,
                diff_added: 12,
                diff_removed: 4,
                lineage_trail: &[],
                warnings_unread: 0,
                warnings_total: 0,
                warnings_open: false,
            },
        );
    });
    assert!(quiet.contains("Refactor theme"), "{quiet}");
    assert!(quiet.contains("Session"), "{quiet}");
    assert!(quiet.contains("Review +12 -4"), "{quiet}");
    assert!(
        !quiet.contains("Context") && !quiet.contains("Log"),
        "context telemetry lives in the top-bar Context card, so no Context/Log stage buttons: {quiet}"
    );
    assert!(!quiet.contains("Danger"), "{quiet}");
    assert!(!quiet.contains("Stateful"), "{quiet}");
    assert!(!quiet.contains("AGENTS.md"), "{quiet}");

    let closed = render_ui_text(|ui| {
        let _ = show_session_top_bar(
            ui,
            &idle,
            "Refactor theme",
            SessionTopBarOptions {
                narrow_sidebar: false,
                file_changes_count: 3,
                mode: WorkspaceMode::Review,
                diff_added: 0,
                diff_removed: 0,
                lineage_trail: &[],
                warnings_unread: 0,
                warnings_total: 0,
                warnings_open: false,
            },
        );
    });
    assert!(closed.contains("Review 3"), "{closed}");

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
                file_changes_count: 0,
                mode: WorkspaceMode::Session,
                diff_added: 0,
                diff_removed: 0,
                lineage_trail: &[],
                warnings_unread: 0,
                warnings_total: 0,
                warnings_open: false,
            },
        );
    });
    assert!(alerts.contains("Danger: Full Access"), "{alerts}");
    assert!(alerts.contains("Session"), "{alerts}");
    assert!(
        !alerts.contains("Stateful"),
        "the top bar never advertises provider-side response state: {alerts}"
    );
}

#[test]
fn session_top_bar_renders_clickable_lineage_breadcrumb() {
    let top_bar = sample_top_bar();
    let root_id = SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 910, 0));
    let parent_id = SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 911, 0));
    let trail = vec![
        (root_id, "RLM Phase 1 Rollout".to_owned()),
        (parent_id, "impl-1".to_owned()),
    ];
    let mut harness = Harness::builder()
        .with_size(egui::vec2(960.0, 120.0))
        .with_context_setup(crate::app::install_system_fonts)
        .allow_missing_glyphs()
        .build_ui_state(
            |ui, emitted: &mut Vec<TopBarAction>| {
                emitted.extend(show_session_top_bar(
                    ui,
                    &top_bar,
                    "test-runner",
                    SessionTopBarOptions {
                        narrow_sidebar: false,
                        file_changes_count: 0,
                        mode: WorkspaceMode::Session,
                        diff_added: 0,
                        diff_removed: 0,
                        lineage_trail: &trail,
                        warnings_unread: 0,
                        warnings_total: 0,
                        warnings_open: false,
                    },
                ));
            },
            Vec::new(),
        );
    harness.step();
    harness.get_by_label("RLM Phase 1 Rollout").click();
    harness.step();
    assert!(
        harness
            .state()
            .contains(&TopBarAction::SelectSession(root_id)),
        "clicking root breadcrumb must emit SelectSession(root_id)"
    );
    harness.get_by_label("impl-1").click();
    harness.step();
    assert!(
        harness
            .state()
            .contains(&TopBarAction::SelectSession(parent_id)),
        "clicking parent breadcrumb must emit SelectSession(parent_id)"
    );
}

#[test]
fn waiting_for_children_status_text_reports_running_count() {
    assert_eq!(
        status_text(&SessionUiStatus::WaitingForChildren { running: 3 }),
        "Waiting on 3 subagents"
    );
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
    assert!(text.contains("Context 40%"), "{text}");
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
    top_bar.context_window = std::num::NonZeroU64::new(500_000).unwrap();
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
