// Headless `wgpu` visual-parity rendering and pixel-color verification tests.
//
// Renders the real `HarutalApp` across themes, hover/focus highlights, approval gates,
// Paradox nested tooltips, Settings, recovery screens, and portrait `480px` layouts using
// `egui_kittest`'s cross-platform `wgpu` renderer.
//
// Set `HARUTAL_SNAPSHOT_DIR=/path/to/dir` to write lossless PNG screenshots for every
// scenario for direct side-by-side inspection against `docs/design/ui-blueprint/prototype.html`.

use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;
use std::time::Duration;

use egui::{Color32, Pos2, Rect, Vec2};
use harutal_core::content::{AssistantPart, ImageMediaType, ImageRef, UserContentPart};
use harutal_core::events::{
    EventEnvelope, ProgramOutcome, SessionEvent, SessionHeader, ToolCallPayload, ToolOutcome,
    ToolResultPayload, TurnEndReason,
};
use harutal_core::ids::{
    ApprovalId, BlockId, CallId, RequestId, Seq, SessionId, Sha256Digest, StepId, ToolName, TurnId,
};
use harutal_core::policy::{PermissionMode, SessionGrantKey};
use harutal_core::tools::{
    FsEditArgs, FsEditOutput, FsReadArgs, FsReadOutput, HostToolCall, HostToolOutput, RunCodeArgs,
    ShellExecArgs,
};
use harutal_store::fs::SessionDir;
use harutal_store::jsonl::JsonlLog;
use image::RgbaImage;

use super::*;
use crate::inspector::InspectorTab;
use crate::os_theme::HarutalTheme;
use crate::paradox_tooltip::TipId;
use crate::settings::SettingsTab;
use crate::view_model::{PreviewRole, SessionListItem, SessionUiStatus};

fn snapshot_dir() -> Option<PathBuf> {
    std::env::var_os("HARUTAL_SNAPSHOT_DIR").map(PathBuf::from)
}

fn save_if_requested(name: &str, img: &RgbaImage) {
    if let Some(dir) = snapshot_dir() {
        fs::create_dir_all(&dir).expect("create snapshot directory");
        img.save(dir.join(format!("{name}.png")))
            .expect("write snapshot png");
    }
}

fn pixel_at(img: &RgbaImage, x: u32, y: u32) -> Color32 {
    let x = x.min(img.width().saturating_sub(1));
    let y = y.min(img.height().saturating_sub(1));
    let [r, g, b, a] = img.get_pixel(x, y).0;
    Color32::from_rgba_unmultiplied(r, g, b, a)
}

fn color_distance(a: Color32, b: Color32) -> u32 {
    u32::from(a.r().abs_diff(b.r()))
        + u32::from(a.g().abs_diff(b.g()))
        + u32::from(a.b().abs_diff(b.b()))
}

fn assert_pixel_near(img: &RgbaImage, x: u32, y: u32, expected: Color32, tol: u32, label: &str) {
    let actual = pixel_at(img, x, y);
    let dist = color_distance(actual, expected);
    assert!(
        dist <= tol,
        "{label} at ({x},{y}): expected rgb({},{},{}) got rgb({},{},{}) (dist={dist} > tol={tol})",
        expected.r(),
        expected.g(),
        expected.b(),
        actual.r(),
        actual.g(),
        actual.b(),
    );
}

fn apply_theme(harness: &mut Harness<'_, HarutalApp>, theme: HarutalTheme) {
    theme.apply_to_ctx(&harness.ctx);
    harness.state_mut().theme = theme;
}

fn build_rich_session(env: &TestEnv) -> SessionId {
    let session_id = SessionId::from_u128(uuid::Uuid::now_v7().as_u128());
    let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &session_id);
    dir.ensure_layout().unwrap();

    // Store a real PNG blob so the timeline thumbnail renders cleanly.
    let mut img_buf = image::RgbaImage::new(160, 96);
    for (x, y, px) in img_buf.enumerate_pixels_mut() {
        let border = x < 2 || y < 2 || x >= 158 || y >= 94;
        *px = if border {
            image::Rgba([61, 174, 233, 255])
        } else if y < 24 {
            image::Rgba([35, 38, 41, 255])
        } else {
            image::Rgba([27, 30, 32, 255])
        };
    }
    let mut png_bytes = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(img_buf)
        .write_to(&mut png_bytes, image::ImageFormat::Png)
        .unwrap();
    let png_bytes = png_bytes.into_inner();
    let digest = Sha256Digest::from_bytes(&png_bytes);
    fs::write(dir.blob_path(&digest), &png_bytes).unwrap();

    let log = JsonlLog::for_session(&dir);
    log.create(&SessionHeader::new(
        session_id,
        jiff::Timestamp::now(),
        env.workspace.clone(),
        "0.0.0",
    ))
    .unwrap();

    let ts = jiff::Timestamp::now();
    let turn_id = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 10, 0));
    let push_ev = |events: &mut Vec<EventEnvelope>, event: SessionEvent| -> Seq {
        let s = Seq(events.len() as u64);
        events.push(EventEnvelope::new(s, ts, event));
        s
    };

    let mut events = Vec::new();
    push_ev(
        &mut events,
        SessionEvent::InstructionsSnapshot {
            files: vec![env.workspace.join("AGENTS.md")],
            text: "# Harutal agent guide\nDesktop GUI only; code mode only; verify with clippy."
                .to_owned(),
            sha256: Sha256Digest::from_bytes(b"agents-md"),
        },
    );
    push_ev(&mut events, SessionEvent::TurnStart { turn_id });
    push_ev(
        &mut events,
        SessionEvent::UserMessage {
            turn_id,
            content: vec![
                UserContentPart::Text {
                    text: "Audit the native Qt theme loader and tighten the sidebar & inspector spacing so it matches the HTML blueprint.".to_owned(),
                },
                UserContentPart::Image(ImageRef {
                    sha256: digest,
                    media_type: ImageMediaType::Png,
                    bytes: NonZeroU64::new(png_bytes.len() as u64).unwrap(),
                    width: NonZeroU32::new(160).unwrap(),
                    height: NonZeroU32::new(96).unwrap(),
                    name: Some("breeze-reference.png".to_owned()),
                }),
            ],
        },
    );

    // Five consecutive read-only probe steps -> auto-grouped into "Explored 5 steps · blocks 0–4".
    for i in 0..5u64 {
        let step_id = StepId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 20 + i, 0));
        let outer = CallId::try_new(format!("call_probe_{i}")).unwrap();
        let inner = CallId::try_new(format!("call_fs_{i}")).unwrap();
        let code = format!("await tools.fs.read(path=\"crates/harutal-app/src/mod_{i}.rs\")");
        let first_seq = push_ev(
            &mut events,
            SessionEvent::ToolCall {
                turn_id,
                step_id,
                call_id: outer.clone(),
                payload: ToolCallPayload::RunCode(RunCodeArgs {
                    code: code.clone(),
                    timeout: None,
                }),
            },
        );
        push_ev(
            &mut events,
            SessionEvent::ProgramStart {
                call_id: outer.clone(),
                code,
                timeout: Duration::from_secs(300),
            },
        );
        push_ev(
            &mut events,
            SessionEvent::ToolCall {
                turn_id,
                step_id,
                call_id: inner.clone(),
                payload: ToolCallPayload::HostTool {
                    parent_call_id: outer.clone(),
                    call: HostToolCall::FsRead(FsReadArgs {
                        path: format!("crates/harutal-app/src/mod_{i}.rs"),
                        offset: Some(1),
                        limit: Some(80),
                    }),
                },
            },
        );
        push_ev(
            &mut events,
            SessionEvent::ToolResult {
                call_id: inner,
                outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsRead(
                    FsReadOutput {
                        content: "pub const CORNER_RADIUS_PX: u8 = 2;\n".to_owned(),
                        start_line: 1,
                        end_line: 1,
                        total_lines: 1,
                        truncated: false,
                        sha256: Sha256Digest::from_bytes(b"mod"),
                    },
                ))),
                duration: Duration::from_millis(6),
            },
        );
        push_ev(
            &mut events,
            SessionEvent::ProgramEnd {
                call_id: outer.clone(),
                outcome: ProgramOutcome::Ok { value: None },
                duration: Duration::from_millis(12),
            },
        );
        let last_seq = push_ev(
            &mut events,
            SessionEvent::ToolResult {
                call_id: outer,
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                    text: format!("[block {i}]"),
                }),
                duration: Duration::from_millis(12),
            },
        );
        let mut tools = BTreeMap::new();
        tools.insert(ToolName::try_new("fs.read").unwrap(), 1);
        push_ev(
            &mut events,
            SessionEvent::BlockCompleted {
                block_id: BlockId::new(i),
                first_seq,
                last_seq,
                chars: 1_240 + i * 310,
                tool_results: 1,
                tools,
                preview: format!("fs.read crates/harutal-app/src/mod_{i}.rs"),
            },
        );
    }

    // One mutation step editing os_theme.rs -> renders Tier B FileEdits card + Inspector Changes diff.
    let edit_step = StepId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 30, 0));
    let edit_outer = CallId::try_new("call_edit_prog".to_owned()).unwrap();
    let edit_inner = CallId::try_new("call_edit_fs".to_owned()).unwrap();
    let edit_code = "await tools.fs.edit(path=\"crates/harutal-app/src/os_theme.rs\", old_string=\"4\", new_string=\"2\")".to_owned();
    let edit_first_seq = push_ev(
        &mut events,
        SessionEvent::ToolCall {
            turn_id,
            step_id: edit_step,
            call_id: edit_outer.clone(),
            payload: ToolCallPayload::RunCode(RunCodeArgs {
                code: edit_code.clone(),
                timeout: None,
            }),
        },
    );
    push_ev(
        &mut events,
        SessionEvent::ProgramStart {
            call_id: edit_outer.clone(),
            code: edit_code,
            timeout: Duration::from_secs(300),
        },
    );
    push_ev(
        &mut events,
        SessionEvent::ToolCall {
            turn_id,
            step_id: edit_step,
            call_id: edit_inner.clone(),
            payload: ToolCallPayload::HostTool {
                parent_call_id: edit_outer.clone(),
                call: HostToolCall::FsEdit(FsEditArgs {
                    path: "crates/harutal-app/src/os_theme.rs".to_owned(),
                    old_string: Some("pub const CORNER_RADIUS_PX: u8 = 4;".to_owned()),
                    new_string: Some("pub const CORNER_RADIUS_PX: u8 = 2;".to_owned()),
                    replace_all: Some(false),
                    edits: None,
                    expected_sha256: None,
                }),
            },
        },
    );
    let unified_diff = concat!(
        "--- a/crates/harutal-app/src/os_theme.rs\n",
        "+++ b/crates/harutal-app/src/os_theme.rs\n",
        "@@ -18,7 +18,8 @@\n",
        " use egui::{Color32, Context, FontFamily, FontId, Margin, Painter, Pos2, Rect, Stroke, TextStyle};\n",
        " \n",
        "-/// Default logical corner radius (`4 px`).\n",
        "-pub const CORNER_RADIUS_PX: u8 = 4;\n",
        "+/// Default logical corner radius (`2 px`) for Swiss Technical Instrument geometry.\n",
        "+pub const CORNER_RADIUS_PX: u8 = 2;\n",
        "+pub const SIDEBAR_DEFAULT_WIDTH: f32 = 236.0;\n",
        " /// Minimum left sidebar width in logical pixels.\n",
    );
    push_ev(
        &mut events,
        SessionEvent::ToolResult {
            call_id: edit_inner,
            outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsEdit(
                FsEditOutput {
                    replacements: 1,
                    diff: unified_diff.to_owned(),
                    first_changed_line: Some(20),
                    sha256: Sha256Digest::from_bytes(b"os_theme_new"),
                },
            ))),
            duration: Duration::from_millis(9),
        },
    );
    push_ev(
        &mut events,
        SessionEvent::ProgramEnd {
            call_id: edit_outer.clone(),
            outcome: ProgramOutcome::Ok { value: None },
            duration: Duration::from_millis(18),
        },
    );
    let edit_last_seq = push_ev(
        &mut events,
        SessionEvent::ToolResult {
            call_id: edit_outer,
            outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                text: "[block 5]".to_owned(),
            }),
            duration: Duration::from_millis(18),
        },
    );
    let mut edit_tools = BTreeMap::new();
    edit_tools.insert(ToolName::try_new("fs.edit").unwrap(), 1);
    push_ev(
        &mut events,
        SessionEvent::BlockCompleted {
            block_id: BlockId::new(5),
            first_seq: edit_first_seq,
            last_seq: edit_last_seq,
            chars: 2_480,
            tool_results: 1,
            tools: edit_tools,
            preview: "fs.edit crates/harutal-app/src/os_theme.rs".to_owned(),
        },
    );

    // Assistant prose + reasoning + exact provider usage (28.8% usage, 92% cached).
    let ans_step = StepId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 40, 0));
    let ans_first = push_ev(
        &mut events,
        SessionEvent::AssistantMessage {
            turn_id,
            step_id: ans_step,
            content: vec![
                AssistantPart::Reasoning {
                    text: "Checking kdeglobals RGB mapping and verifying 2px corner radii across buttons, cards, and tabs.".to_owned(),
                },
                AssistantPart::Text {
                    text: "Updated `os_theme.rs` to enforce the **2 px** radius and `236 px` recessed sidebar width.\n\n- Verified primary & muted contrast ratios (`>= 4.5:1`)\n- Kept unified diffs horizontal-scroll with zero line wrapping\n- Moved `AGENTS.md` into the Inspector **Context** tab".to_owned(),
                },
            ],
            provider_items: Vec::new(),
            finish_reason: None,
        },
    );
    let ans_last = push_ev(
        &mut events,
        SessionEvent::Usage {
            request_id: RequestId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 41, 0)),
            attempt: NonZeroU32::new(1).unwrap(),
            input_tokens: 264_569,
            output_tokens: 1_420,
            cached_input_tokens: Some(243_400),
            reasoning_tokens: Some(320),
        },
    );
    push_ev(
        &mut events,
        SessionEvent::BlockCompleted {
            block_id: BlockId::new(6),
            first_seq: ans_first,
            last_seq: ans_last,
            chars: 640,
            tool_results: 0,
            tools: BTreeMap::new(),
            preview: "Updated os_theme.rs to enforce 2 px radius".to_owned(),
        },
    );
    push_ev(
        &mut events,
        SessionEvent::TurnEnd {
            turn_id,
            reason: TurnEndReason::Complete,
        },
    );

    log.append_batch(&events).unwrap();
    session_id
}

fn seed_sidebar_triage_sessions(harness: &mut Harness<'_, HarutalApp>, active_id: SessionId) {
    let now = jiff::Timestamp::now();
    let workspace = harness.state().view.workspace.clone().unwrap();
    let active_item = SessionListItem {
        session_id: active_id,
        workspace: workspace.clone(),
        created_at: now,
        updated_at: now,
        preview: Some("Audit native Qt theme loader & spacing".to_owned()),
        preview_role: Some(PreviewRole::User),
        running: false,
    };
    let running_id = SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 101, 0));
    let recent_id = SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 102, 0));
    let running_item = SessionListItem {
        session_id: running_id,
        workspace: workspace.clone(),
        created_at: jiff::Timestamp::from_second(now.as_second() - 360).unwrap(),
        updated_at: jiff::Timestamp::from_second(now.as_second() - 120).unwrap(),
        preview: Some("Run workspace clippy & compaction tests".to_owned()),
        preview_role: Some(PreviewRole::Assistant),
        running: true,
    };
    let recent_item = SessionListItem {
        session_id: recent_id,
        workspace,
        created_at: jiff::Timestamp::from_second(now.as_second() - 7_200).unwrap(),
        updated_at: jiff::Timestamp::from_second(now.as_second() - 3_600).unwrap(),
        preview: Some("Investigate JSONL compaction log growth".to_owned()),
        preview_role: Some(PreviewRole::User),
        running: false,
    };
    harness
        .state_mut()
        .view
        .set_sessions(vec![active_item, running_item, recent_item]);
}

#[test]
fn visual_parity_renders_all_blueprint_scenarios_with_exact_theme_pixels() {
    let env = TestEnv::new();
    let session_id = build_rich_session(&env);
    let mut harness = env.harness(true);
    let dark = HarutalTheme::breeze_dark();
    let light = HarutalTheme::breeze_light();

    // 1. Active session — Breeze Dark, 1440x900, Inspector Changes tab showing diff.
    harness.set_size(Vec2::new(1440.0, 900.0));
    apply_theme(&mut harness, dark.clone());
    seed_sidebar_triage_sessions(&mut harness, session_id);
    harness.state_mut().select_session(session_id);
    harness.state_mut().inspector.tab = InspectorTab::Changes;
    harness.step();
    harness.step();
    harness.step();

    let img_dark = harness.render().expect("wgpu render dark 1440");
    assert_eq!(img_dark.dimensions(), (1440, 900), "exact viewport size");
    // Verify surface hierarchy pixels: sidebar (win_alt) != central canvas (win_bg).
    assert_pixel_near(
        &img_dark,
        20,
        450,
        dark.win_alt,
        8,
        "sidebar background matches Breeze Dark win_alt",
    );
    assert_pixel_near(
        &img_dark,
        260,
        200,
        dark.win_bg,
        8,
        "central canvas matches Breeze Dark win_bg",
    );
    assert_pixel_near(
        &img_dark,
        1420,
        860,
        dark.win_alt,
        8,
        "inspector background matches Breeze Dark win_alt",
    );
    // Top-bar toggle must be a crisp centered button, never stretched to full 42px header height.
    let changes_btn = harness
        .query_by_label("Changes 1")
        .expect("top bar Changes 1 button");
    assert!(
        changes_btn.rect().height() <= 28.0,
        "top bar Changes 1 toggle stretched vertically: {:?}",
        changes_btn.rect()
    );
    // Sidebar Settings footer button must sit cleanly inside the 900px viewport (never clipped).
    let settings_btn = harness
        .query_by_label("Settings")
        .expect("sidebar Settings button");
    assert!(
        settings_btn.rect().bottom() <= 896.0,
        "sidebar Settings button clipped off bottom: {:?}",
        settings_btn.rect()
    );
    // Composer model label must NEVER overlap the right-aligned Send button.
    let send_btn = harness.query_by_label("Send").expect("composer Send button");
    if let Some(model_lbl) = harness.query_by_label_contains("mock · mock-model") {
        assert!(
            model_lbl.rect().right() <= send_btn.rect().left(),
            "composer model label {:?} overlaps Send button {:?}",
            model_lbl.rect(),
            send_btn.rect()
        );
    }
    // Full-width unified diff add/delete stripes must paint cleanly to the right of short lines.
    if let Some(add_line) = harness.query_by_label_contains("+pub const CORNER_RADIUS_PX: u8 = 2;") {
        let sample_x = (add_line.rect().right() as u32 + 24).min(1415);
        let sample_y = add_line.rect().center().y as u32;
        assert_pixel_near(
            &img_dark,
            sample_x,
            sample_y,
            dark.diff_add_bg(),
            10,
            "full-width diff add stripe extends across diff well",
        );
    }
    save_if_requested("01-active-dark-1440", &img_dark);

    // 2. Active session — Breeze Light, 1440x900, Inspector Context tab (AGENTS.md + blocks).
    apply_theme(&mut harness, light.clone());
    harness.state_mut().inspector.tab = InspectorTab::Context;
    harness.step();
    harness.step();
    let img_light = harness.render().expect("wgpu render light 1440");
    assert_pixel_near(
        &img_light,
        20,
        450,
        light.win_alt,
        8,
        "sidebar background matches Breeze Light win_alt",
    );
    assert_pixel_near(
        &img_light,
        260,
        200,
        light.win_bg,
        8,
        "central canvas matches Breeze Light win_bg",
    );
    save_if_requested("02-active-light-1440", &img_light);

    // 3. Hover highlights — Breeze Dark, 1440x900 (verify sidebar hover fill changes pixels).
    apply_theme(&mut harness, dark.clone());
    harness.state_mut().inspector.tab = InspectorTab::Changes;
    harness.step();
    let mut hovered_row_sample: Option<(u32, u32)> = None;
    if let Some(node) = harness.query_by_label_contains("Run workspace clippy") {
        let rect = node.rect();
        let c = rect.center();
        hovered_row_sample = Some(((rect.left() as u32).saturating_sub(2).max(16), rect.bottom() as u32 + 4));
        harness.input_mut().events.push(egui::Event::PointerMoved(c));
    }
    harness.step();
    harness.step();
    let img_hover = harness.render().expect("wgpu render hover 1440");
    if let Some((sx, sy)) = hovered_row_sample {
        assert_pixel_near(
            &img_hover,
            sx,
            sy,
            dark.view_alt,
            12,
            "hovered sidebar session row paints view_alt highlight fill",
        );
    }
    save_if_requested("03-hover-sidebar-1440", &img_hover);
    // Clear pointer off hoverable widgets so egui truncation tooltips do not bleed into later captures.
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(Pos2::new(1436.0, 4.0)));
    harness.step();

    // 4. Paradox locked nested tooltip stack (Layer 0 ContextMeter + Layer 1 EffectiveBudget).
    harness.state_mut().tooltips.open_locked(
        TipId::ContextMeter,
        Rect::from_min_size(Pos2::new(420.0, 845.0), Vec2::new(90.0, 24.0)),
        0,
    );
    harness.step();
    let layer0_top = harness
        .state()
        .tooltips
        .layer_rect(0)
        .map_or(620.0, |r| r.top() + 56.0);
    harness.state_mut().tooltips.open_locked(
        TipId::EffectiveBudget,
        Rect::from_min_size(Pos2::new(580.0, layer0_top), Vec2::new(120.0, 20.0)),
        1,
    );
    harness.step();
    harness.step();
    let tip0 = harness
        .state()
        .tooltips
        .layer_rect(0)
        .expect("Paradox tooltip layer 0 rect");
    let tip1 = harness
        .state()
        .tooltips
        .layer_rect(1)
        .expect("Paradox tooltip layer 1 rect");
    assert!(
        !tip0.intersects(tip1),
        "Paradox tooltip layer 1 {tip1:?} must dock beside layer 0 {tip0:?} without overlapping"
    );
    let img_tip = harness.render().expect("wgpu render tooltip 1440");
    save_if_requested("04-paradox-tooltip-1440", &img_tip);
    harness.state_mut().tooltips.close_all();

    // 5. Approval gate — Breeze Dark, 1280x800 (auto-collapsed Inspector + pending shell.exec).
    harness.set_size(Vec2::new(1280.0, 800.0));
    harness.state_mut().inspector_pref = None;
    let approval_session_id = {
        let aid = SessionId::from_u128(uuid::Uuid::now_v7().as_u128());
        let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &aid);
        dir.ensure_layout().unwrap();
        let log = JsonlLog::for_session(&dir);
        log.create(&SessionHeader::new(
            aid,
            jiff::Timestamp::now(),
            env.workspace.clone(),
            "0.0.0",
        ))
        .unwrap();
        let ts = jiff::Timestamp::now();
        let tid = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 60, 0));
        let cmd =
            "cargo clippy --workspace --all-targets -- -D warnings && cargo test -p harutal-app";
        let call = HostToolCall::ShellExec(ShellExecArgs {
            command: cmd.to_owned(),
            cwd: Some("/home/vrbkam/Projects/harutal".to_owned()),
            timeout_ms: Some(300_000),
        });
        log.append_batch(&[
            EventEnvelope::new(Seq(0), ts, SessionEvent::TurnStart { turn_id: tid }),
            EventEnvelope::new(
                Seq(1),
                ts,
                SessionEvent::UserMessage {
                    turn_id: tid,
                    content: vec![UserContentPart::Text {
                        text: "Run the full clippy and app test verification gate.".to_owned(),
                    }],
                },
            ),
            EventEnvelope::new(
                Seq(2),
                ts,
                SessionEvent::ApprovalRequested {
                    approval_id: ApprovalId::new_v7(uuid::Timestamp::from_unix(
                        uuid::NoContext,
                        61,
                        0,
                    )),
                    call_id: CallId::try_new("call_shell_approval".to_owned()).unwrap(),
                    call,
                    grant_key: SessionGrantKey::shell_exec(cmd, "/home/vrbkam/Projects/harutal"),
                    reason: Some("Run workspace verification checks before committing.".to_owned()),
                },
            ),
        ])
        .unwrap();
        aid
    };
    {
        let app = harness.state_mut();
        let now = jiff::Timestamp::now();
        let ws = app.view.workspace.clone().unwrap();
        let mut sessions = app.view.sessions.clone();
        sessions.insert(
            0,
            SessionListItem {
                session_id: approval_session_id,
                workspace: ws,
                created_at: now,
                updated_at: now,
                preview: Some("Run workspace verification checks".to_owned()),
                preview_role: Some(PreviewRole::User),
                running: true,
            },
        );
        app.view.set_sessions(sessions);
        app.select_session(approval_session_id);
        app.view.top_bar.permission_mode = PermissionMode::WorkspaceWrite;
        app.view.top_bar.stateful_responses = true;
        if let Some(session) = app.view.session_mut(approval_session_id) {
            session.status = SessionUiStatus::AwaitingApproval;
        }
        app.view.top_bar.status = SessionUiStatus::AwaitingApproval;
    }
    harness.step();
    harness.step();
    let allow_once = harness
        .query_by_label("Allow once")
        .expect("approval Allow once button visible");
    let deny_btn = harness
        .query_by_label("Deny")
        .expect("approval Deny button visible");
    let stop_btn = harness
        .query_by_label("Stop")
        .expect("composer switches to Stop during approval wait");
    assert!(
        allow_once.rect().bottom() < stop_btn.rect().top()
            && deny_btn.rect().bottom() < stop_btn.rect().top(),
        "approval buttons {:?} / {:?} must render unclipped above composer Stop {:?}",
        allow_once.rect(),
        deny_btn.rect(),
        stop_btn.rect()
    );
    let stateful_pill = harness
        .query_by_label("Stateful")
        .expect("top bar Stateful pill");
    assert!(
        stateful_pill.rect().height() <= 24.0,
        "top bar Stateful pill stretched vertically: {:?}",
        stateful_pill.rect()
    );
    let img_approval = harness.render().expect("wgpu render approval 1280");
    save_if_requested("05-approval-gate-1280", &img_approval);

    // Return to rich idle session & stage a PNG in composer to verify conditional privacy strip.
    {
        let app = harness.state_mut();
        app.view
            .sessions
            .retain(|entry| entry.session_id != approval_session_id);
        app.select_session(session_id);
        app.view.top_bar.status = SessionUiStatus::Idle;
        app.view.top_bar.stateful_responses = false;
        let composer_env = app.composer_environment(session_id);
        let composer = app.composers.get_mut(&session_id).unwrap();
        composer.set_draft("Compare the sidebar border contrast against the screenshot.");
        composer
            .attach_candidates(
                vec![LocalImageCandidate::from_encoded(
                    Some("desktop-capture.png".to_owned()),
                    sample_png(),
                )],
                &composer_env,
            )
            .unwrap();
    }
    harness.step();
    harness.step();
    let img_composer = harness.render().expect("wgpu render composer images 1280");
    save_if_requested("06-composer-images-1280", &img_composer);

    // 7. Settings — Compaction tab & Data & About tab (1280x800).
    harness.state_mut().settings_open = true;
    harness.state_mut().settings.select_tab(SettingsTab::Compaction);
    harness.step();
    harness.step();
    let complete_row = harness
        .query_by_label("Complete ratio")
        .expect("Settings Compaction renders all rows unclipped");
    assert!(
        complete_row.rect().bottom() < 790.0,
        "Settings Compaction rows clipped: {:?}",
        complete_row.rect()
    );
    let img_settings_comp = harness.render().expect("wgpu render settings compaction");
    save_if_requested("07-settings-compaction-1280", &img_settings_comp);

    harness.state_mut().settings.select_tab(SettingsTab::DataAbout);
    harness.step();
    harness.step();
    let open_logs_btn = harness
        .query_by_label("Open logs")
        .expect("Settings Data & About renders all paths and Open logs button");
    assert!(
        open_logs_btn.rect().bottom() < 796.0,
        "Settings Data & About clipped: {:?}",
        open_logs_btn.rect()
    );
    let img_settings_about = harness.render().expect("wgpu render settings about");
    save_if_requested("08-settings-about-1280", &img_settings_about);
    harness.state_mut().settings_open = false;

    // 8. Portrait side-monitor minimum floor (480x800) & open overlay sidebar drawer.
    harness.set_size(Vec2::new(480.0, 800.0));
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(Pos2::new(476.0, 4.0)));
    harness.step();
    harness.step();
    let portrait_send = harness
        .query_by_label("Send")
        .expect("portrait 480px Send button visible");
    assert!(
        portrait_send.rect().right() <= 478.0 && portrait_send.rect().bottom() <= 798.0,
        "portrait 480px Send button clipped outside viewport: {:?}",
        portrait_send.rect()
    );
    let img_portrait = harness.render().expect("wgpu render portrait 480");
    assert_eq!(img_portrait.dimensions(), (480, 800), "exact 480px portrait size");
    save_if_requested("09-portrait-480", &img_portrait);

    click_button(&mut harness, "☰");
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(Pos2::new(476.0, 4.0)));
    harness.step();
    harness.step();
    let img_portrait_drawer = harness.render().expect("wgpu render portrait drawer 480");
    save_if_requested("10-portrait-drawer-480", &img_portrait_drawer);
    harness.key_press(egui::Key::Escape);
    harness.step();

    // 9. No-Workspace welcome (1280x800).
    harness.set_size(Vec2::new(1280.0, 800.0));
    harness.state_mut().view.workspace = None;
    harness.state_mut().view.active_session_id = None;
    harness.step();
    harness.step();
    let img_empty = harness.render().expect("wgpu render empty workspace");
    save_if_requested("11-empty-workspace-1280", &img_empty);

    // 10. Repairable truncated log recovery card (1280x800).
    harness.state_mut().view.workspace = Some(env.workspace.clone());
    harness.state_mut().view.session_load_error = Some(SessionLoadError::new(
        Some(session_id),
        "events.jsonl",
        "unexpected EOF while parsing trailing event record at byte offset 48,192",
        true,
    ));
    harness.step();
    harness.step();
    let img_recovery = harness.render().expect("wgpu render recovery card");
    save_if_requested("12-recovery-card-1280", &img_recovery);

    harness.state_mut().shutdown();
}
