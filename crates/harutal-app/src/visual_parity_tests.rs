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
    ApprovalId, BlockId, BlockRange, CallId, RequestId, Seq, SessionId, Sha256Digest, StepId,
    ToolName, TurnId,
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
use crate::os_theme::{HarutalTheme, contrast_ratio};
use crate::paradox_tooltip::{SkillFindingTone, TipId};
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

fn assert_logo_horizontally_symmetric(
    img: &RgbaImage,
    x0: u32,
    y0: u32,
    size: u32,
    bg: Color32,
    accent: Color32,
    label: &str,
) {
    let mut painted_left = 0u32;
    let mut painted_right = 0u32;
    let mut accent_pixels = 0u32;
    let mut asymmetric_pixels = 0u32;
    for dy in 0..size {
        for dx in 0..size {
            let px = pixel_at(img, x0 + dx, y0 + dy);
            if color_distance(px, bg) > 28 {
                if dx < size / 2 {
                    painted_left += 1;
                } else {
                    painted_right += 1;
                }
            }
            if color_distance(px, accent) < 42 {
                accent_pixels += 1;
            }
            if dx < size / 2 {
                let mirror = pixel_at(img, x0 + (size - 1 - dx), y0 + dy);
                if color_distance(px, mirror) > 36 {
                    asymmetric_pixels += 1;
                }
            }
        }
    }
    assert!(
        painted_left >= size * 2 && painted_right >= size * 2,
        "{label}: both Pinch H rails must render (left={painted_left}, right={painted_right})"
    );
    assert!(
        accent_pixels >= size / 3,
        "{label}: center Pinch H bridge must render in accent color (found {accent_pixels} pixels)"
    );
    let max_asym = (size * size / 2) / 16;
    assert!(
        asymmetric_pixels <= max_asym,
        "{label}: Pinch H logo must be horizontally symmetric (asymmetric={asymmetric_pixels} > {max_asym})"
    );
}

fn assert_hover_changes_widget_pixels(
    harness: &mut Harness<'_, HarutalApp>,
    label: &str,
    snapshot_name: Option<&str>,
) {
    assert_hover_changes_widget_pixels_by(
        harness,
        By::new().role(egui::accesskit::Role::Button).label(label),
        label,
        snapshot_name,
    );
}

fn assert_hover_changes_widget_pixels_containing(
    harness: &mut Harness<'_, HarutalApp>,
    label_contains: &str,
    snapshot_name: Option<&str>,
) {
    assert_hover_changes_widget_pixels_by(
        harness,
        By::new()
            .role(egui::accesskit::Role::Button)
            .label_contains(label_contains),
        label_contains,
        snapshot_name,
    );
}

fn assert_hover_changes_widget_pixels_by(
    harness: &mut Harness<'_, HarutalApp>,
    query: By<'_>,
    label: &str,
    snapshot_name: Option<&str>,
) {
    // Park pointer in neutral corner for clean rest render.
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(Pos2::new(4.0, 4.0)));
    harness.step();
    harness.step();
    let rest_img = harness.render().expect("wgpu rest render");

    let node = harness
        .query(query)
        .unwrap_or_else(|| panic!("expected interactive button '{label}'"));
    let rect = node.rect();
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(rect.center()));
    harness.step();
    harness.step();
    let hover_img = harness.render().expect("wgpu hover render");
    if let Some(name) = snapshot_name {
        save_if_requested(name, &hover_img);
    }

    let x_min = (rect.left().floor().max(0.0) as u32).min(rest_img.width().saturating_sub(1));
    let x_max = (rect.right().ceil().max(0.0) as u32).min(rest_img.width().saturating_sub(1));
    let y_min = (rect.top().floor().max(0.0) as u32).min(rest_img.height().saturating_sub(1));
    let y_max = (rect.bottom().ceil().max(0.0) as u32).min(rest_img.height().saturating_sub(1));
    let mut changed = 0u32;
    let mut total = 0u32;
    for y in y_min..=y_max {
        for x in x_min..=x_max {
            total += 1;
            if color_distance(pixel_at(&rest_img, x, y), pixel_at(&hover_img, x, y)) > 16 {
                changed += 1;
            }
        }
    }
    assert!(
        total > 0 && changed * 5 >= total,
        "hovering '{label}' ({rect:?}) must visibly highlight at least 20% of widget pixels (changed {changed}/{total})"
    );
}

fn apply_theme(harness: &mut Harness<'_, HarutalApp>, theme: HarutalTheme) {
    theme.apply_to_ctx(&harness.ctx);
    harness.state_mut().theme = theme;
}

fn collect_filled_rects(shapes: &[egui::epaint::ClippedShape]) -> Vec<(Rect, Color32)> {
    fn walk(shape: &egui::epaint::Shape, out: &mut Vec<(Rect, Color32)>) {
        match shape {
            egui::epaint::Shape::Rect(rect) => out.push((rect.rect, rect.fill)),
            egui::epaint::Shape::Vec(shapes) => {
                for shape in shapes {
                    walk(shape, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for clipped in shapes {
        walk(&clipped.shape, &mut out);
    }
    out
}

fn collect_line_segments(shapes: &[egui::epaint::ClippedShape]) -> Vec<(Pos2, Pos2, Color32)> {
    fn walk(shape: &egui::epaint::Shape, out: &mut Vec<(Pos2, Pos2, Color32)>) {
        match shape {
            egui::epaint::Shape::LineSegment { points, stroke } => {
                out.push((points[0], points[1], stroke.color));
            }
            egui::epaint::Shape::Vec(shapes) => {
                for shape in shapes {
                    walk(shape, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for clipped in shapes {
        walk(&clipped.shape, &mut out);
    }
    out
}

fn assert_rect_contains_color_near(
    img: &RgbaImage,
    rect: Rect,
    expected: Color32,
    tol: u32,
    label: &str,
) {
    let x0 = rect.left().floor().max(0.0) as u32;
    let y0 = rect.top().floor().max(0.0) as u32;
    let x1 = (rect.right().ceil().max(0.0) as u32).min(img.width().saturating_sub(1));
    let y1 = (rect.bottom().ceil().max(0.0) as u32).min(img.height().saturating_sub(1));
    for y in y0..=y1 {
        for x in x0..=x1 {
            if color_distance(pixel_at(img, x, y), expected) <= tol {
                return;
            }
        }
    }
    panic!("{label}: rect {rect:?} contains no pixel near rgb({},{},{})", expected.r(), expected.g(), expected.b());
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
                    text: "Audit native Qt theme loader and tighten the sidebar & inspector spacing so it matches the HTML blueprint.".to_owned(),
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

    // Five consecutive read-only probe steps -> auto-grouped into "Explored 5 steps" + "blocks 0–4".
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
                        end_line: None,
                        force: None,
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
        title: None,
        running: false,
        lineage: None,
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
        title: None,
        running: true,
        lineage: None,
    };
    let recent_item = SessionListItem {
        session_id: recent_id,
        workspace,
        created_at: jiff::Timestamp::from_second(now.as_second() - 7_200).unwrap(),
        updated_at: jiff::Timestamp::from_second(now.as_second() - 3_600).unwrap(),
        preview: Some("Investigate JSONL compaction log growth".to_owned()),
        preview_role: Some(PreviewRole::User),
        title: None,
        running: false,
        lineage: None,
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
        300,
        220,
        dark.win_bg,
        8,
        "central canvas matches Breeze Dark win_bg",
    );
    assert_pixel_near(
        &img_dark,
        1436,
        450,
        dark.win_bg,
        8,
        "full-width canvas extends to right edge without permanent right inspector",
    );
    // Top-bar mode switch button must be compact, never stretched vertically.
    let session_btn = harness
        .query_by_label("Session")
        .expect("top bar Session mode button");
    assert!(
        session_btn.rect().height() <= 28.0,
        "top bar Session toggle stretched vertically: {:?}",
        session_btn.rect()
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
    let send_btn = harness
        .query_by_label("Send")
        .expect("composer Send button");
    if let Some(model_lbl) = harness.query_by_label_contains("mock / mock-model") {
        assert!(
            model_lbl.rect().right() <= send_btn.rect().left(),
            "composer model label {:?} overlaps Send button {:?}",
            model_lbl.rect(),
            send_btn.rect()
        );
    }
    save_if_requested("01-active-dark-1440", &img_dark);
    // Verify the enlarged 28x28 Pinch H logo in the sidebar header renders both chamfered rails symmetrically.
    assert_logo_horizontally_symmetric(
        &img_dark,
        12,
        8,
        28,
        dark.win_alt,
        dark.accent,
        "sidebar 28x28 Pinch H logo",
    );
    assert!(
        harness.query_all_by_label("workspace").count() <= 2,
        "single-workspace sidebar rows must not repeat the workspace name"
    );
    // Timeline rows share the widened session-stage column with the Context Tape.
    {
        let rects = collect_filled_rects(&harness.output().shapes);
        let track = rects
            .iter()
            .filter(|(r, fill)| *fill == dark.code_bg && (r.height() - 18.0).abs() < 0.5)
            .max_by(|a, b| {
                a.0.width()
                    .partial_cmp(&b.0.width())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|(r, _)| *r)
            .expect("context tape track painted");
        let response = rects
            .iter()
            .filter(|(_, fill)| *fill == dark.response_surface)
            .max_by(|a, b| {
                a.0.width()
                    .partial_cmp(&b.0.width())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|(r, _)| *r)
            .expect("assistant response surface painted");
        assert!(
            (response.left() - track.left()).abs() <= 1.5
                && (response.right() - track.right()).abs() <= 1.5,
            "timeline response surface {response:?} must align with tape track {track:?}"
        );
        assert!(
            track.width() >= 1050.0,
            "widened history column should fill most of the central pane: {track:?}"
        );
    }
    // Top-bar `Review +A -D` uses semantic diff colors, not flat muted gray.
    let review_mode_btn = harness
        .query_by_label_contains("Review +")
        .expect("top-bar Review +A -D mode button");
    assert_rect_contains_color_near(
        &img_dark,
        review_mode_btn.rect(),
        dark.pos,
        90,
        "Review +A uses theme.pos",
    );
    assert_rect_contains_color_near(
        &img_dark,
        review_mode_btn.rect(),
        dark.danger,
        90,
        "Review -D uses theme.danger",
    );

    // 1b. Focus/Tape/Mission/Review snapshots: prefix viewer (AGENTS.md), full-width Review, Mission Control, Context, Log.
    harness.state_mut().context_tape.open_prefix =
        Some(crate::context_tape::PrefixPromptKind::AgentsMd);
    harness.step();
    harness.step();
    save_if_requested(
        "26-session-prefix-agents-1440",
        &harness.render().expect("wgpu render prefix viewer 1440"),
    );
    harness.state_mut().context_tape.open_prefix = None;

    harness.state_mut().workspace_mode = WorkspaceMode::Review;
    harness.step();
    harness.step();
    let img_review = harness.render().expect("wgpu render review 1440");
    save_if_requested("27-review-dark-1440", &img_review);
    assert!(
        harness.query_by_label("Diff scope").is_none(),
        "Review rail drops the redundant Diff scope label"
    );
    let this_turn = harness
        .query_by_label("This turn")
        .expect("Review This turn scope button");
    let whole_session = harness
        .query_by_label("Whole session")
        .expect("Review Whole session scope button");
    let rail_left = this_turn.rect().left() - f32::from(crate::review::REVIEW_FILE_RAIL_PAD_X);
    let rail_content_right = rail_left + crate::review::REVIEW_FILE_RAIL_WIDTH
        - f32::from(crate::review::REVIEW_FILE_RAIL_PAD_X);
    assert!(
        this_turn.rect().left() >= rail_left
            && this_turn.rect().right() <= rail_content_right
            && whole_session.rect().left() >= rail_left
            && whole_session.rect().right() <= rail_content_right,
        "both scope buttons must stay fully inside the 224 px rail: turn={:?}, whole={:?}, rail_left={rail_left}",
        this_turn.rect(),
        whole_session.rect()
    );
    assert!(
        this_turn.rect().right() <= whole_session.rect().left() + 0.5
            && (this_turn.rect().center().y - whole_session.rect().center().y).abs() <= 1.0,
        "scope toggle segments must sit side by side without overlap: turn={:?}, whole={:?}",
        this_turn.rect(),
        whole_session.rect()
    );

    harness.state_mut().sidebar_expanded = true;
    harness.step();
    harness.step();
    let img_mission = harness.render().expect("wgpu render expanded sessions 1440");
    save_if_requested("28-mission-dark-1440", &img_mission);
    assert!(
        harness.query_by_label("Collapse sessions").is_some(),
        "Expanded slide-out sidebar includes the instant Collapse button"
    );
    assert!(
        harness.query_by_label("Activity").is_some(),
        "Expanded Option B tree-table renders the Activity column header"
    );
    assert!(
        harness.query_by_label("Open session").is_some(),
        "Expanded Option B Master-Detail renders the right-hand Triage Inspector footer"
    );
    let mission_lines = collect_line_segments(&harness.output().shapes);
    let longest_header_hairline = mission_lines
        .iter()
        .filter(|(a, b, color)| {
            *color == dark.hairline
                && (a.y - b.y).abs() < 0.5
                && a.y > 70.0
                && a.y < 160.0
        })
        .map(|(a, b, _)| (a.x - b.x).abs())
        .fold(0.0_f32, f32::max);
    assert!(
        longest_header_hairline >= 900.0,
        "Expanded Option B left tree-table header hairline must span the table width, got {longest_header_hairline}"
    );
    let has_inspector_divider = mission_lines.iter().any(|(a, b, color)| {
        *color == dark.hairline
            && (a.x - b.x).abs() < 0.5
            && (a.y - b.y).abs() > 500.0
            && a.x > 800.0
            && a.x < 1200.0
    });
    assert!(
        has_inspector_divider,
        "Expanded Option B Master-Detail must separate the tree-table and Triage Inspector with a 1 px hairline"
    );

    harness.state_mut().sidebar_expanded = false;
    harness.state_mut().workspace_mode = WorkspaceMode::Session;
    harness.step();

    // 2. Active session — Breeze Light, 1440x900.
    apply_theme(&mut harness, light.clone());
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
        300,
        220,
        light.win_bg,
        8,
        "central canvas matches Breeze Light win_bg",
    );
    save_if_requested("02-active-light-1440", &img_light);

    // 3. Hover highlights — Breeze Dark, 1440x900 (verify sidebar hover fill changes pixels).
    apply_theme(&mut harness, dark.clone());
    harness.step();
    let mut hovered_row_sample: Option<(u32, u32)> = None;
    if let Some(node) = harness.query_by_label_contains("Run workspace clippy") {
        let rect = node.rect();
        let c = rect.center();
        hovered_row_sample = Some((
            (rect.left() as u32).saturating_sub(2).max(16),
            rect.bottom() as u32 + 4,
        ));
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(c));
    }
    harness.step();
    harness.step();
    let img_hover = harness.render().expect("wgpu render hover 1440");
    if let Some((sx, sy)) = hovered_row_sample {
        assert_pixel_near(
            &img_hover,
            sx,
            sy,
            dark.hover_surface,
            12,
            "hovered sidebar session row paints hover_surface highlight fill",
        );
    }
    save_if_requested("03-hover-sidebar-1440", &img_hover);

    // 3b. Verify crisp hover highlights across ALL button & tab families (top-right Inspector tabs,
    // top bar toggle, sidebar secondary button, composer secondary + active primary Send button).
    {
        let app = harness.state_mut();
        if let Some(composer) = app.composers.get_mut(&session_id) {
            composer.set_draft("Ready to send");
        }
    }
    harness.step();
    assert_hover_changes_widget_pixels_containing(
        &mut harness,
        "Review",
        Some("13-hover-inspector-tab-1440"),
    );
    assert_hover_changes_widget_pixels(&mut harness, "Toggle sidebar", None);
    assert_hover_changes_widget_pixels(&mut harness, "+ New session", None);
    assert_hover_changes_widget_pixels(&mut harness, "Attach images", None);
    assert_hover_changes_widget_pixels(&mut harness, "Send", None);
    {
        let app = harness.state_mut();
        if let Some(composer) = app.composers.get_mut(&session_id) {
            composer.set_draft("");
        }
    }
    // Clear pointer off hoverable widgets so egui truncation tooltips do not bleed into later captures.
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(Pos2::new(1436.0, 4.0)));
    harness.step();

    // 4. Paradox nested tooltip stack (Layer 0 ContextMeter + Layer 1 CacheHit + Layer 2 CompactionTiers).
    harness.state_mut().tooltips.open_locked(
        TipId::ContextMeter,
        Rect::from_min_size(Pos2::new(120.0, 845.0), Vec2::new(90.0, 24.0)),
        0,
    );
    harness.step();
    let layer0_top = harness
        .state()
        .tooltips
        .layer_rect(0)
        .map_or(620.0, |r| r.top() + 56.0);
    harness.state_mut().tooltips.open_locked(
        TipId::CacheHit,
        Rect::from_min_size(Pos2::new(280.0, layer0_top), Vec2::new(120.0, 20.0)),
        1,
    );
    harness.step();
    let layer1_top = harness
        .state()
        .tooltips
        .layer_rect(1)
        .map_or(620.0, |r| r.top() + 92.0);
    harness.state_mut().tooltips.open_locked(
        TipId::CompactionTiers,
        Rect::from_min_size(Pos2::new(660.0, layer1_top), Vec2::new(120.0, 20.0)),
        2,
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
    let tip2 = harness
        .state()
        .tooltips
        .layer_rect(2)
        .expect("Paradox tooltip layer 2 rect");
    assert!(
        !tip0.intersects(tip1) && !tip1.intersects(tip2),
        "Paradox tooltip layers {tip0:?}, {tip1:?}, {tip2:?} must dock beside each other without overlapping"
    );
    let img_tip = harness.render().expect("wgpu render tooltip 1440");
    save_if_requested("04-paradox-tooltip-1440", &img_tip);
    assert!(
        harness.query_by_label_contains("Locked").is_none()
            && harness.query_by_label_contains("Hold 450ms").is_none(),
        "Paradox tooltips must omit redundant lock/wait footer copy"
    );
    harness.state_mut().tooltips.close_all();
    harness.step();

    // 4b. There is no composer telemetry bar or Context stage: context telemetry lives on the
    // top-bar Context Tape readout, whose Paradox card carries the Context rows.
    harness.state_mut().sidebar_expanded = false;
    harness.state_mut().workspace_mode = WorkspaceMode::Session;
    harness.step();
    assert!(
        harness.query_by_label_contains("Context ").is_none(),
        "composer must render no bottom context meter"
    );
    assert!(
        harness
            .query(
                By::new()
                    .role(egui::accesskit::Role::Button)
                    .label("Context")
            )
            .is_none()
            && harness
                .query(By::new().role(egui::accesskit::Role::Button).label("Log"))
                .is_none(),
        "top bar mode switch must not offer Context or Log stages"
    );
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(Pos2::new(1436.0, 4.0)));
    harness.step();
    let readout = harness
        .query_by_label_contains("cache 92.0%")
        .expect("top-bar context tape readout");
    let readout_rect = readout.rect();
    harness
        .state_mut()
        .tooltips
        .open_locked(TipId::ContextMeter, readout_rect, 0);
    harness.step();
    harness.step();
    let top_tip = harness
        .state()
        .tooltips
        .layer_rect(0)
        .expect("top-bar Context tooltip rect");
    assert!(
        top_tip.top() >= readout_rect.bottom() - 1.0,
        "top-bar Context card must open below the readout: card={top_tip:?}, readout={readout_rect:?}"
    );
    assert!(
        harness.query_by_label_contains("Instructions").is_some(),
        "top-bar Context card carries the Context view instructions row"
    );
    let img_top_tip = harness
        .render()
        .expect("wgpu render top-bar context tooltip 1440");
    save_if_requested("04b-topbar-context-tooltip-1440", &img_top_tip);
    let settings_action = harness
        .query_by_label("Compaction settings")
        .expect("Context card settings action uses a Phosphor trailing icon, not raw ↗");
    let compaction_action = harness
        .query_by_label("Run full compaction")
        .expect("Context card compaction action");
    assert!(
        (settings_action.rect().center().y - compaction_action.rect().center().y).abs() <= 1.0
            && settings_action.rect().right() <= compaction_action.rect().left() + 0.5,
        "dual Context card actions must sit side by side: settings={:?}, compaction={:?}",
        settings_action.rect(),
        compaction_action.rect()
    );
    harness.state_mut().tooltips.close_all();
    harness.step();

    // 4c. Long provider/model names in TipId::ResponseState must never overlap in header.
    {
        let app = harness.state_mut();
        app.view.top_bar.provider = Some(ProviderId::try_new("fireworks-nexus".to_owned()).unwrap());
        app.view.top_bar.model = Some(
            ModelId::try_new("accounts/fireworks/models/deepseek-v4p1-flash-1214".to_owned())
                .unwrap(),
        );
        app.view.top_bar.stateful_responses = true;
        app.tooltips.open_locked(
            TipId::ResponseState,
            Rect::from_min_size(Pos2::new(620.0, 44.0), Vec2::new(90.0, 22.0)),
            0,
        );
    }
    harness.step();
    harness.step();
    let prov_lbl = harness
        .query_by_label("fireworks-nexus")
        .expect("ResponseState provider title");
    let model_lbl = harness
        .query_by_label("accounts/fireworks/models/deepseek-v4p1-flash-1214")
        .expect("ResponseState long model subtitle");
    assert!(
        !prov_lbl.rect().intersects(model_lbl.rect()),
        "long model subtitle {:?} must not overlap provider title {:?}",
        model_lbl.rect(),
        prov_lbl.rect()
    );
    let img_long_tip = harness.render().expect("wgpu render long model tooltip");
    save_if_requested("15-paradox-long-model-tooltip-1440", &img_long_tip);
    {
        let app = harness.state_mut();
        app.tooltips.close_all();
        app.view.top_bar.provider = Some(ProviderId::try_new("mock".to_owned()).unwrap());
        app.view.top_bar.model = Some(ModelId::try_new("mock-model".to_owned()).unwrap());
        app.view.top_bar.stateful_responses = false;
    }

    // 5. Approval gate — Breeze Dark, 1280x800 (auto-collapsed Inspector + pending shell.exec).
    harness.set_size(Vec2::new(1280.0, 800.0));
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
                title: None,
                running: true,
                lineage: None,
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
    let img_approval = harness.render().expect("wgpu render approval 1280");
    save_if_requested("05-approval-gate-1280", &img_approval);
    // This session has no provider usage yet: the Context Tape must stay tightly bounded to
    // the compact prefix segments (<= 15% of the track) instead of inventing 65% usage.
    {
        let rects = collect_filled_rects(&harness.output().shapes);
        let track = rects
            .iter()
            .filter(|(r, fill)| *fill == dark.code_bg && (r.height() - 18.0).abs() < 0.5)
            .max_by(|a, b| {
                a.0.width()
                    .partial_cmp(&b.0.width())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|(r, _)| *r)
            .expect("context tape track painted");
        let filled: f32 = rects
            .iter()
            .filter(|(r, fill)| {
                fill.a() > 0
                    && *fill != dark.code_bg
                    && (r.height() - 18.0).abs() < 0.5
                    && (r.top() - track.top()).abs() < 1.0
                    && r.left() >= track.left() - 1.0
                    && r.right() <= track.right() + 1.0
            })
            .map(|(r, _)| r.width())
            .sum();
        assert!(filled > 0.0, "prefix tape segments must still paint");
        assert!(
            filled <= track.width() * 0.15 + 1.0,
            "unknown-usage tape fill must stay <= 15% of the track, got {filled} of {}",
            track.width()
        );
    }
    assert!(
        harness.query_by_label("pending").is_none(),
        "timeline pending approval box is suppressed while the pinned gate is mounted"
    );
    assert!(
        has_label_contains(&harness, "Approval required"),
        "pinned approval gate remains visible"
    );
    assert_hover_changes_widget_pixels(&mut harness, "Allow for session", None);
    assert_hover_changes_widget_pixels(&mut harness, "Deny", None);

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

    // 7. Settings — Compaction tab, typing tooltip, Provider API key tab, & Data & About tab (1280x800).
    harness.state_mut().settings_open = true;
    harness
        .state_mut()
        .settings
        .select_tab(SettingsTab::Compaction);
    harness.step();
    harness.step();
    let complete_row = harness
        .query_by_label("Complete threshold")
        .expect("Settings Compaction renders all rows unclipped");
    let complete_rect = complete_row.rect();
    assert!(
        complete_rect.bottom() < 790.0,
        "Settings Compaction rows clipped: {complete_rect:?}"
    );
    let img_settings_comp = harness.render().expect("wgpu render settings compaction");
    save_if_requested("07-settings-compaction-1280", &img_settings_comp);
    assert!(
        harness.query_by_label("Toggle sidebar").is_some(),
        "Settings utility top bar includes the desktop sidebar toggle"
    );
    let resolved = harness
        .query_by_label("Resolved thresholds")
        .expect("Compaction threshold preview renders above the fold");
    let resolved_rect = resolved.rect();
    assert!(
        resolved_rect.top() < complete_rect.top() && resolved_rect.bottom() < 790.0,
        "Compaction preview must sit above the rows and inside 1280x800: preview={resolved_rect:?}, rows={complete_rect:?}"
    );
    assert_eq!(
        harness.query_all_by_label("Reset to default").count(),
        0,
        "rows whose Effective == Default must not show bright Reset to default buttons"
    );

    // 7b. Focus a Compaction threshold input (inside the Settings pane, not the sidebar
    // `Filter sessions...` input) to capture the live typing tooltip above the field.
    let threshold_input = harness
        .query_all_by_role(egui::accesskit::Role::TextInput)
        .find(|node| node.rect().left() > SIDEBAR_DEFAULT_WIDTH)
        .expect("compaction threshold TextInput inside the Settings pane");
    let input_rect = threshold_input.rect();
    let pt = input_rect.center();
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(pt));
    harness.input_mut().events.push(egui::Event::PointerButton {
        pos: pt,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    harness.input_mut().events.push(egui::Event::PointerButton {
        pos: pt,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    harness.step();
    harness.step();
    let threshold_tip = harness
        .query_by_label_contains("Enter % (or 0.xx)")
        .expect("live threshold typing tooltip must render while the threshold input is focused");
    assert!(
        threshold_tip.rect().bottom() <= input_rect.top(),
        "threshold typing tooltip {:?} must render above the focused input {:?}",
        threshold_tip.rect(),
        input_rect
    );
    assert!(
        has_label_contains(&harness, "Examples:"),
        "threshold typing tooltip shows monospace example chips"
    );
    let img_tip_above = harness
        .render()
        .expect("wgpu render threshold typing tooltip");
    save_if_requested("18-settings-threshold-tooltip-1280", &img_tip_above);

    // 7c. Providers tab: API key input + derived env var checkbox (no raw env: text input).
    harness
        .state_mut()
        .settings
        .select_tab(SettingsTab::Providers);
    harness.step();
    harness.step();
    let img_settings_provider = harness.render().expect("wgpu render settings provider");
    save_if_requested("17-settings-provider-apikey-1280", &img_settings_provider);
    assert!(
        has_label_contains(&harness, "Saved in fallback file"),
        "provider credential row shows the effective fallback-file destination"
    );
    assert!(
        has_label_contains(&harness, "cret (19 chars)"),
        "provider credential row shows the host-generated masked preview"
    );
    assert!(
        has_label_contains(
            &harness,
            "unencrypted and protected only by user-only permissions"
        ),
        "provider credential row warns that the fallback file is unencrypted"
    );
    assert!(
        !has_label_contains(&harness, "offline-test-secret"),
        "Settings UI snapshots never contain the stored sentinel"
    );

    // 7d. Models tab: accordion model cards + Refresh models searchable picker modal.
    harness.state_mut().settings.select_tab(SettingsTab::Models);
    harness.step();
    harness.step();
    for label in [
        "Context window",
        "Max output tokens",
        "Input types",
        "Reasoning levels",
        "Capabilities",
    ] {
        assert!(
            harness.query_by_label(label).is_some(),
            "Models tab renders expanded accordion model card ({label})"
        );
    }

    env.server.push(
        "/v1/models",
        MockResponse::json(
            200,
            json!({
                "object": "list",
                "data": [
                    {
                        "id": "accounts/fireworks/models/deepseek-v4p1-flash-1214",
                        "context_length": 1_048_576,
                        "max_output_tokens": 131_072,
                        "modalities": ["text", "image"],
                        "reasoning": {
                            "supported": true,
                            "levels": ["low", "high", "max"],
                            "default": "low"
                        }
                    },
                    {
                        "id": "gpt-5.2",
                        "context_length": 1_000_000,
                        "max_output_tokens": 128_000
                    },
                    {
                        "id": "o3-mini",
                        "context_length": 200_000,
                        "max_output_tokens": 64_000,
                        "supports_images": false
                    }
                ]
            }),
        ),
    );
    click_button(&mut harness, "Refresh models");
    pump_until(&mut harness, Duration::from_secs(10), |app| {
        matches!(
            app.settings.model_refresh_status(),
            ModelRefreshStatus::Succeeded { count: 3, .. }
        )
    });
    harness.step();
    harness.step();
    let picker_title = harness
        .query_by_label("Add models")
        .expect("model picker modal title");
    let picker_search = harness
        .query_by_label("Search")
        .expect("model picker search label");
    assert!(
        picker_title.rect().bottom() < picker_search.rect().top(),
        "model picker title and search bar must not overlap"
    );
    assert!(
        harness
            .query_by_label("accounts/fireworks/models/deepseek-v4p1-flash-1214")
            .is_some(),
        "model picker lists discovered models with checkboxes"
    );
    let picker_cancel = harness
        .query_by_label("Cancel")
        .expect("model picker Cancel button");
    assert!(
        picker_title.rect().top() > 0.0
            && picker_cancel.rect().bottom() < 800.0
            && picker_cancel.rect().right() < 1280.0,
        "model picker modal must stay inside the 1280x800 viewport: title={:?} cancel={:?}",
        picker_title.rect(),
        picker_cancel.rect()
    );
    let img_picker = harness.render().expect("wgpu render model picker 1280");
    save_if_requested("22-model-picker-1280", &img_picker);
    let picker_model = harness
        .query_by_label("accounts/fireworks/models/deepseek-v4p1-flash-1214")
        .expect("long provider model id in picker");
    assert!(
        picker_model.rect().width() >= 300.0,
        "widened model picker keeps long model ids readable, got {:?}",
        picker_model.rect()
    );
    let add_selected = harness
        .query_by_label("Add selected")
        .expect("disabled Add selected button in picker");
    let add_rect = add_selected.rect();
    let add_bg = pixel_at(
        &img_picker,
        (add_rect.left() + 3.0).max(0.0) as u32,
        add_rect.center().y.max(0.0) as u32,
    );
    assert!(
        color_distance(add_bg, dark.btn_bg) <= 16
            && color_distance(add_bg, dark.accent) > 100,
        "disabled Add selected uses a clean neutral fill, got rgb({},{},{})",
        add_bg.r(),
        add_bg.g(),
        add_bg.b()
    );

    harness
        .get_by_label("accounts/fireworks/models/deepseek-v4p1-flash-1214")
        .click_accesskit();
    harness.step();
    harness.get_by_label("o3-mini").click_accesskit();
    harness.step();
    harness.step();
    click_button(&mut harness, "Add selected (2)");
    harness.step();
    harness.step();
    assert!(!harness.state().settings.model_picker_open());
    // Local display alias (ADR 0004): the Models card header and composer show the alias while
    // the expanded card keeps the exact wire model id visible.
    harness.state_mut().settings.set_text_field(
        &[
            "providers",
            "mock",
            "models",
            "accounts/fireworks/models/deepseek-v4p1-flash-1214",
            "display_name",
        ],
        "DeepSeek V4.1 Flash",
    );
    // Expand the DeepSeek model so the snapshot displays an expanded card with Reasoning levels ON
    // alongside collapsed sibling cards (`mock-model`, `o3-mini`).
    harness
        .state_mut()
        .settings
        .select_model("accounts/fireworks/models/deepseek-v4p1-flash-1214");
    harness.step();
    harness.step();
    assert!(
        harness.query_by_label("Add level").is_some(),
        "expanded reasoning-enabled model shows compact level editor with Add level"
    );
    assert!(
        harness
            .query_all_by_label("DeepSeek V4.1 Flash")
            .next()
            .is_some(),
        "model card header renders the local display alias"
    );
    assert!(
        harness.query_by_label("Wire model id").is_some(),
        "expanded aliased model card still shows the wire model id"
    );
    let img_model_params = harness.render().expect("wgpu render model parameters 1280");
    save_if_requested("23-settings-model-parameters-1280", &img_model_params);
    let ctx_label = harness
        .query_by_label("Context window")
        .expect("Context window label");
    let input_types_label = harness
        .query_by_label("Input types")
        .expect("Input types section label");
    let capabilities_label = harness
        .query_by_label("Capabilities")
        .expect("Capabilities section label");
    assert!(
        input_types_label.rect().top() - ctx_label.rect().bottom() >= 24.0,
        "model parameter sections need breathing room below the numeric inputs: ctx={:?}, input_types={:?}",
        ctx_label.rect(),
        input_types_label.rect()
    );
    assert!(
        (capabilities_label.rect().top() - input_types_label.rect().top()).abs() <= 1.0,
        "Input types and Capabilities section labels must share a baseline: {:?} vs {:?}",
        input_types_label.rect(),
        capabilities_label.rect()
    );
    let text_cb = harness
        .query_by_label("Text")
        .expect("Text input-type checkbox");
    let tool_cb = harness
        .query_by_label("Tool calling")
        .expect("Tool calling checkbox");
    assert!(
        (text_cb.rect().center().y - tool_cb.rect().center().y).abs() <= 2.0,
        "Input types and Capabilities controls must share a clean baseline: {:?} vs {:?}",
        text_cb.rect(),
        tool_cb.rect()
    );

    assert_hover_changes_widget_pixels(&mut harness, "Permissions", None);

    harness
        .state_mut()
        .settings
        .select_tab(SettingsTab::DataAbout);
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
    if let Some(ctx_btn) = harness.query_by_label_contains("Context ") {
        assert!(
            ctx_btn.rect().height() <= 32.0,
            "portrait 480px Context meter button must stay single-line without vertical text wrapping: {:?}",
            ctx_btn.rect()
        );
    }
    let img_portrait = harness.render().expect("wgpu render portrait 480");
    assert_eq!(
        img_portrait.dimensions(),
        (480, 800),
        "exact 480px portrait size"
    );
    save_if_requested("09-portrait-480", &img_portrait);

    click_button(&mut harness, "Toggle sidebar");
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(Pos2::new(476.0, 4.0)));
    harness.step();
    harness.step();
    let drawer_expand = harness
        .query_by_label("Expand sessions")
        .expect("portrait drawer keeps Expand sessions accessible beside close");
    let drawer_close = harness
        .query_by_label("Close sidebar")
        .expect("portrait drawer close control");
    assert!(
        drawer_expand.rect().right() <= drawer_close.rect().left() + 0.5
            && drawer_expand.rect().right() <= 480.0
            && drawer_close.rect().right() <= 480.0,
        "portrait drawer header must fit Expand sessions beside close inside 480 px: expand={:?}, close={:?}",
        drawer_expand.rect(),
        drawer_close.rect()
    );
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
    assert!(
        harness.query_by_label("Toggle sidebar").is_some(),
        "Workspace utility top bar includes the desktop sidebar toggle"
    );
    assert!(
        !has_label_contains(&harness, "Audit native Qt theme loader"),
        "no-workspace sidebar must not show stale sessions from the previous workspace"
    );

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
    assert!(
        harness.query_by_label("Toggle sidebar").is_some(),
        "Log recovery utility top bar includes the desktop sidebar toggle"
    );

    harness.state_mut().shutdown();
}

#[test]
fn visual_parity_kde_dark_accent_many_files_and_danger_footer() {
    // Reproduces the exact real-world Linux/KDE issues reported in dogfooding:
    // 1. Dark-accent kdeglobals with dark blue accent, dark red negative, and loud grey BackgroundAlternate.
    // 2. 45 modified files (including duplicate basenames) -> bounded scroll keeps unified diff visible.
    // 3. DangerFullAccess + 100% cached + model label + Send -> zero overlap.
    // 4. Raw Markdown heading/backticks in session title -> stripped cleanly in top bar.
    let harsh_kde = concat!(
        "[General]\n",
        "font=Noto Sans,10,-1,5,400,0,0,0,0,0,0,0,0,0,0,1\n",
        "fixed=Source Code Pro,10,-1,5,400,0,0,0,0,0,0,0,0,0,0,1\n",
        "[Colors:Window]\n",
        "BackgroundNormal=30,30,30\n",
        "BackgroundAlternate=35,35,35\n",
        "ForegroundNormal=220,220,220\n",
        "ForegroundInactive=130,130,130\n",
        "[Colors:View]\n",
        "BackgroundNormal=24,24,24\n",
        "BackgroundAlternate=78,78,78\n",
        "ForegroundNormal=225,225,225\n",
        "ForegroundLink=40,88,150\n",
        "ForegroundPositive=34,110,58\n",
        "ForegroundNeutral=160,104,26\n",
        "ForegroundNegative=138,44,44\n",
        "[Colors:Button]\n",
        "BackgroundNormal=46,46,46\n",
        "ForegroundNormal=220,220,220\n",
        "[Colors:Selection]\n",
        "BackgroundNormal=34,76,120\n",
        "ForegroundNormal=255,255,255\n",
        "[Colors:Tooltip]\n",
        "BackgroundNormal=36,36,36\n",
        "ForegroundNormal=225,225,225\n",
    );
    let theme = HarutalTheme::parse_kdeglobals(harsh_kde).expect("parse harsh dark kdeglobals");
    assert!(
        contrast_ratio(theme.accent, theme.win_bg) >= 4.2
            && contrast_ratio(theme.accent, theme.win_alt) >= 4.2,
        "dark kdeglobals accent must be lifted for crisp contrast on dark surfaces"
    );
    assert!(
        contrast_ratio(theme.danger, theme.win_bg) >= 4.5,
        "dark kdeglobals danger ink must meet AA contrast on win_bg"
    );
    assert!(
        contrast_ratio(theme.pos, theme.win_bg) >= 4.5,
        "dark kdeglobals positive ink must meet AA contrast on win_bg"
    );
    assert!(
        theme.view_alt.r() <= 45,
        "loud grey BackgroundAlternate=78 must be normalized close to view_bg, got {:?}",
        theme.view_alt
    );

    let env = TestEnv::new();
    let session_id = SessionId::from_u128(uuid::Uuid::now_v7().as_u128());
    let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &session_id);
    dir.ensure_layout().unwrap();
    let log = JsonlLog::for_session(&dir);
    log.create(&SessionHeader::new(
        session_id,
        jiff::Timestamp::now(),
        env.workspace.clone(),
        "0.0.0",
    ))
    .unwrap();

    let ts = jiff::Timestamp::now();
    let turn_id = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 90, 0));
    let mut events = Vec::new();
    let push_ev = |events: &mut Vec<EventEnvelope>, event: SessionEvent| -> Seq {
        let s = Seq(events.len() as u64);
        events.push(EventEnvelope::new(s, ts, event));
        s
    };
    push_ev(&mut events, SessionEvent::TurnStart { turn_id });
    push_ev(
        &mut events,
        SessionEvent::UserMessage {
            turn_id,
            content: vec![UserContentPart::Text {
                text: "Verify large changeset diff visibility and danger footer layout.".to_owned(),
            }],
        },
    );

    // Emit 45 distinct edited files, including duplicate basenames `crates/a/src/actor.rs` and `crates/b/src/actor.rs`.
    let step_id = StepId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 91, 0));
    let outer = CallId::try_new("call_many_edits".to_owned()).unwrap();
    let first_seq = push_ev(
        &mut events,
        SessionEvent::ToolCall {
            turn_id,
            step_id,
            call_id: outer.clone(),
            payload: ToolCallPayload::RunCode(RunCodeArgs {
                code: "await batch_edit()".to_owned(),
                timeout: None,
            }),
        },
    );
    push_ev(
        &mut events,
        SessionEvent::ProgramStart {
            call_id: outer.clone(),
            code: "await batch_edit()".to_owned(),
            timeout: Duration::from_secs(300),
        },
    );
    for idx in 0..45usize {
        let rel = match idx {
            0 => "crates/harutal-agent/src/actor.rs".to_owned(),
            1 => "crates/harutal-agent-extra/src/actor.rs".to_owned(),
            _ => format!("crates/harutal-app/src/module_{idx:02}.rs"),
        };
        let full_path = env.workspace.join(&rel).display().to_string();
        let inner = CallId::try_new(format!("call_edit_{idx}")).unwrap();
        push_ev(
            &mut events,
            SessionEvent::ToolCall {
                turn_id,
                step_id,
                call_id: inner.clone(),
                payload: ToolCallPayload::HostTool {
                    parent_call_id: outer.clone(),
                    call: HostToolCall::FsEdit(FsEditArgs {
                        path: full_path,
                        old_string: Some("old".to_owned()),
                        new_string: Some("new".to_owned()),
                        replace_all: Some(false),
                        edits: None,
                        expected_sha256: None,
                    }),
                },
            },
        );
        let diff = format!(
            "--- a/{rel}\n+++ b/{rel}\n@@ -1,3 +1,4 @@\n fn sample_{idx}() {{\n-    old();\n+    new_fixed_line_{idx}();\n+    verify_diff_visible();\n }}\n"
        );
        push_ev(
            &mut events,
            SessionEvent::ToolResult {
                call_id: inner,
                outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsEdit(
                    FsEditOutput {
                        replacements: 1,
                        diff,
                        first_changed_line: Some(2),
                        sha256: Sha256Digest::from_bytes(rel.as_bytes()),
                    },
                ))),
                duration: Duration::from_millis(3),
            },
        );
    }
    push_ev(
        &mut events,
        SessionEvent::ProgramEnd {
            call_id: outer.clone(),
            outcome: ProgramOutcome::Ok { value: None },
            duration: Duration::from_millis(120),
        },
    );
    let last_seq = push_ev(
        &mut events,
        SessionEvent::ToolResult {
            call_id: outer,
            outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                text: "[block 0]".to_owned(),
            }),
            duration: Duration::from_millis(120),
        },
    );
    let mut tools = BTreeMap::new();
    tools.insert(ToolName::try_new("fs.edit").unwrap(), 45);
    push_ev(
        &mut events,
        SessionEvent::BlockCompleted {
            block_id: BlockId::new(0),
            first_seq,
            last_seq,
            chars: 18_400,
            tool_results: 45,
            tools,
            preview: "Edited 45 files".to_owned(),
        },
    );
    push_ev(
        &mut events,
        SessionEvent::AssistantMessage {
            turn_id,
            step_id,
            content: vec![AssistantPart::Text {
                text: "Fixed and pushed (`49a91fe`, 1,021 tests green). ## What was wrong `CompleteCompactionDriver::run` returned Noop.".to_owned(),
            }],
            provider_items: Vec::new(),
            finish_reason: None,
        },
    );
    push_ev(
        &mut events,
        SessionEvent::Usage {
            request_id: RequestId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 92, 0)),
            attempt: NonZeroU32::new(1).unwrap(),
            input_tokens: 276_000,
            output_tokens: 800,
            cached_input_tokens: Some(276_000),
            reasoning_tokens: None,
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

    let mut harness = env.harness(true);
    harness.set_size(Vec2::new(1440.0, 900.0));
    apply_theme(&mut harness, theme.clone());
    {
        let app = harness.state_mut();
        let now = jiff::Timestamp::now();
        app.view.set_sessions(vec![SessionListItem {
            session_id,
            workspace: env.workspace.clone(),
            created_at: now,
            updated_at: now,
            preview: Some(
                "Fixed and pushed (`49a91fe`, 1,021 tests green). ## What was wrong `CompleteCompact"
                    .to_owned(),
            ),
            preview_role: Some(PreviewRole::Assistant),
            title: None,
            running: false,
            lineage: None,
        }]);
        app.select_session(session_id);
        app.view.top_bar.permission_mode = PermissionMode::DangerFullAccess;
        app.view.top_bar.stateful_responses = true;
        app.workspace_mode = WorkspaceMode::Review;
        if let Some(composer) = app.composers.get_mut(&session_id) {
            composer.set_draft("Follow up check");
        }
    }
    harness.step();
    harness.step();
    harness.step();

    // Top bar title must strip Markdown syntax (`##` and backticks).
    let title = harness.state().active_session_title();
    assert!(
        !title.contains("##") && !title.contains('`'),
        "top-bar session title should strip Markdown markers: {title}"
    );
    // Unified diff MUST still be visible inside the 900px viewport even with 45 modified files!
    let diff_line = harness
        .query_by_label_contains("+    verify_diff_visible();")
        .expect("unified diff must stay visible below bounded 45-file Changes list");
    assert!(
        diff_line.rect().bottom() < 890.0,
        "unified diff pushed below viewport despite bounded file list: {:?}",
        diff_line.rect()
    );
    // Duplicate basenames `actor.rs` must be disambiguated with parent directory names,
    // and the Changes list must virtualize (`show_rows`) so off-screen tail entries aren't laid out.
    assert!(
        harness
            .query_by_label("harutal-agent/src/actor.rs")
            .is_some()
            && harness
                .query_by_label("harutal-agent-extra/src/actor.rs")
                .is_some(),
        "duplicate basenames in Changes list must be disambiguated"
    );
    assert!(
        harness.query_by_label("module_44.rs").is_none(),
        "45-file Changes list must virtualize off-screen rows via show_rows"
    );
    // Composer `100% cached` and `Send` must NEVER overlap under DangerFullAccess!
    let send_btn = harness
        .query_by_label("Send")
        .expect("composer Send button");
    if let Some(cached_lbl) = harness.query_by_label_contains("100% cached") {
        assert!(
            cached_lbl.rect().right() <= send_btn.rect().left()
                || cached_lbl.rect().bottom() <= send_btn.rect().top(),
            "100% cached {:?} overlaps Send button {:?}",
            cached_lbl.rect(),
            send_btn.rect()
        );
    }

    let img_kde = harness
        .render()
        .expect("wgpu render harsh kdeglobals 45-file scenario");
    save_if_requested("14-kde-dark-accent-45files-1440", &img_kde);
    harness.state_mut().shutdown();
}

#[test]
fn scroll_frame_budget_stays_fast_with_100_files_and_1200_line_diff() {
    let env = TestEnv::new();
    let session_id = SessionId::from_u128(uuid::Uuid::now_v7().as_u128());
    let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &session_id);
    dir.ensure_layout().unwrap();
    let log = JsonlLog::for_session(&dir);
    log.create(&SessionHeader::new(
        session_id,
        jiff::Timestamp::now(),
        env.workspace.clone(),
        "0.0.0",
    ))
    .unwrap();

    let ts = jiff::Timestamp::now();
    let turn_id = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 200, 0));
    let mut events = Vec::new();
    let push_ev = |events: &mut Vec<EventEnvelope>, event: SessionEvent| -> Seq {
        let s = Seq(events.len() as u64);
        events.push(EventEnvelope::new(s, ts, event));
        s
    };
    push_ev(&mut events, SessionEvent::TurnStart { turn_id });
    push_ev(
        &mut events,
        SessionEvent::UserMessage {
            turn_id,
            content: vec![UserContentPart::Text {
                text: "Stress test scrolling with 100 modified files and a 1200-line unified diff."
                    .to_owned(),
            }],
        },
    );

    // Build a 1,200-line diff for file 0 + 99 additional modified files + 60 probe steps.
    let mut huge_diff = String::from(
        "--- a/crates/harutal-agent/src/turn_sync.rs\n+++ b/crates/harutal-agent/src/turn_sync.rs\n@@ -1,600 +1,600 @@\n",
    );
    for line_idx in 0..600usize {
        huge_diff.push_str(&format!(
            "-    let old_value_{line_idx} = compute_legacy({line_idx});\n"
        ));
        huge_diff.push_str(&format!(
            "+    let new_value_{line_idx} = compute_fast({line_idx});\n"
        ));
    }

    let step_id = StepId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 201, 0));
    let outer = CallId::try_new("call_stress_edits".to_owned()).unwrap();
    let first_seq = push_ev(
        &mut events,
        SessionEvent::ToolCall {
            turn_id,
            step_id,
            call_id: outer.clone(),
            payload: ToolCallPayload::RunCode(RunCodeArgs {
                code: "await stress_edit()".to_owned(),
                timeout: None,
            }),
        },
    );
    push_ev(
        &mut events,
        SessionEvent::ProgramStart {
            call_id: outer.clone(),
            code: "await stress_edit()".to_owned(),
            timeout: Duration::from_secs(300),
        },
    );
    for idx in 0..100usize {
        let rel = if idx == 0 {
            "crates/harutal-agent/src/turn_sync.rs".to_owned()
        } else {
            format!("crates/harutal-app/src/stress_{idx:03}.rs")
        };
        let inner = CallId::try_new(format!("call_s_{idx}")).unwrap();
        push_ev(
            &mut events,
            SessionEvent::ToolCall {
                turn_id,
                step_id,
                call_id: inner.clone(),
                payload: ToolCallPayload::HostTool {
                    parent_call_id: outer.clone(),
                    call: HostToolCall::FsEdit(FsEditArgs {
                        path: rel.clone(),
                        old_string: Some("old".to_owned()),
                        new_string: Some("new".to_owned()),
                        replace_all: Some(false),
                        edits: None,
                        expected_sha256: None,
                    }),
                },
            },
        );
        let diff = if idx == 0 {
            huge_diff.clone()
        } else {
            format!("--- a/{rel}\n+++ b/{rel}\n@@ -1,2 +1,2 @@\n-old_{idx}\n+new_{idx}\n")
        };
        push_ev(
            &mut events,
            SessionEvent::ToolResult {
                call_id: inner,
                outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsEdit(
                    FsEditOutput {
                        replacements: 1,
                        diff,
                        first_changed_line: Some(1),
                        sha256: Sha256Digest::from_bytes(rel.as_bytes()),
                    },
                ))),
                duration: Duration::from_millis(2),
            },
        );
    }
    push_ev(
        &mut events,
        SessionEvent::ProgramEnd {
            call_id: outer.clone(),
            outcome: ProgramOutcome::Ok { value: None },
            duration: Duration::from_millis(100),
        },
    );
    let last_seq = push_ev(
        &mut events,
        SessionEvent::ToolResult {
            call_id: outer,
            outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                text: "[block 0]".to_owned(),
            }),
            duration: Duration::from_millis(100),
        },
    );
    let mut tools = BTreeMap::new();
    tools.insert(ToolName::try_new("fs.edit").unwrap(), 100);
    push_ev(
        &mut events,
        SessionEvent::BlockCompleted {
            block_id: BlockId::new(0),
            first_seq,
            last_seq,
            chars: 95_000,
            tool_results: 100,
            tools,
            preview: "Edited 100 files".to_owned(),
        },
    );
    for msg_idx in 1..=60u64 {
        let a_step = StepId::new_v7(uuid::Timestamp::from_unix(
            uuid::NoContext,
            210 + msg_idx,
            0,
        ));
        let a_seq = push_ev(
            &mut events,
            SessionEvent::AssistantMessage {
                turn_id,
                step_id: a_step,
                content: vec![AssistantPart::Text {
                    text: format!(
                        "Step {msg_idx}: verified `turn_sync.rs` and checked compaction boundaries."
                    ),
                }],
                provider_items: Vec::new(),
                finish_reason: None,
            },
        );
        push_ev(
            &mut events,
            SessionEvent::BlockCompleted {
                block_id: BlockId::new(msg_idx),
                first_seq: a_seq,
                last_seq: a_seq,
                chars: 420,
                tool_results: 0,
                tools: BTreeMap::new(),
                preview: format!("Step {msg_idx}"),
            },
        );
    }
    push_ev(
        &mut events,
        SessionEvent::TurnEnd {
            turn_id,
            reason: TurnEndReason::Complete,
        },
    );
    log.append_batch(&events).unwrap();

    let mut harness = env.harness(true);
    harness.set_size(Vec2::new(1440.0, 900.0));
    apply_theme(&mut harness, HarutalTheme::breeze_dark());
    harness.state_mut().select_session(session_id);
    for _ in 0..4 {
        harness.step();
    }

    // Measure 25 consecutive scroll frames with the 100-file Changes list + 1,200-line diff open.
    let pointer = Pos2::new(640.0, 450.0);
    let started = std::time::Instant::now();
    for _ in 0..25 {
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(pointer));
        harness.input_mut().events.push(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(0.0, 90.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: egui::Modifiers::NONE,
        });
        harness.step();
    }
    let avg_ms = started.elapsed().as_secs_f64() * 1000.0 / 25.0;
    assert!(
        avg_ms < 45.0,
        "scroll frame time regressed on large session with 1200-line diff: {avg_ms:.2} ms/frame"
    );
    harness.state_mut().shutdown();
}

#[test]
fn markdown_table_keeps_columns_unwrapped_and_aligned() {
    let env = TestEnv::new();
    let session_id = SessionId::from_u128(uuid::Uuid::now_v7().as_u128());
    let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &session_id);
    dir.ensure_layout().unwrap();
    let log = JsonlLog::for_session(&dir);
    log.create(&SessionHeader::new(
        session_id,
        jiff::Timestamp::now(),
        env.workspace.clone(),
        "0.0.0",
    ))
    .unwrap();

    let ts = jiff::Timestamp::now();
    let turn_id = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 300, 0));
    let md_table = "\
### What already existed

| Test | Covers |
| --- | --- |
| `turn_sync.rs::stop_during_complete_compaction_settles_cancelled` | semantics: `CompactionProgress{Cancelled}`, gap-free log, one `ManualComplete`, plus long trailing notes that push the table well past the 800 px reading column |
| `fault_injection.rs::stop_latency_complete_compaction_unblocks_promptly` | latency: < 5 s against a 30 s chunk delay, same log assertions, plus sequence order and additional wide-column detail text |

Following paragraph text should still wrap cleanly inside the 800 px reading column without forcing narrow table columns.";
    let events = vec![
        EventEnvelope::new(Seq(0), ts, SessionEvent::TurnStart { turn_id }),
        EventEnvelope::new(
            Seq(1),
            ts,
            SessionEvent::UserMessage {
                turn_id,
                content: vec![UserContentPart::Text {
                    text: "Summarize the cancellation test coverage in a table.".to_owned(),
                }],
            },
        ),
        EventEnvelope::new(
            Seq(2),
            ts,
            SessionEvent::AssistantMessage {
                turn_id,
                step_id: StepId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 301, 0)),
                content: vec![AssistantPart::Text {
                    text: md_table.to_owned(),
                }],
                finish_reason: Some(harutal_core::llm::FinishReason::Stop),
                provider_items: Vec::new(),
            },
        ),
        EventEnvelope::new(
            Seq(3),
            ts,
            SessionEvent::TurnEnd {
                turn_id,
                reason: TurnEndReason::Complete,
            },
        ),
    ];
    log.append_batch(&events).unwrap();

    let mut harness = env.harness(true);
    harness.set_size(Vec2::new(1440.0, 900.0));
    apply_theme(&mut harness, HarutalTheme::breeze_dark());
    harness.state_mut().select_session(session_id);
    for _ in 0..4 {
        harness.step();
    }

    let first_cell = harness
        .query_by_label_contains("turn_sync.rs::stop_during_complete_compaction_settles_cancelled")
        .expect("table first column cell must render");
    assert!(
        first_cell.rect().height() < 32.0 && first_cell.rect().width() > 240.0,
        "table column 0 must stay single-line inside horizontal scroll instead of squishing vertically: {:?}",
        first_cell.rect()
    );
    let second_cell = harness
        .query_by_label_contains(
            "fault_injection.rs::stop_latency_complete_compaction_unblocks_promptly",
        )
        .expect("table second row cell must render");
    assert!(
        (second_cell.rect().top() - first_cell.rect().bottom()).abs() < 40.0,
        "table rows must sit tightly aligned without a huge empty gap: row1={:?}, row2={:?}",
        first_cell.rect(),
        second_cell.rect()
    );
    let table_bottom = second_cell.rect().bottom();

    let img = harness.render().expect("wgpu render markdown table");
    save_if_requested("16-markdown-table-1440", &img);
    let dark = HarutalTheme::breeze_dark();
    let rects = collect_filled_rects(&harness.output().shapes);
    let scrollbar_handle = rects.iter().any(|(r, fill)| {
        r.height() > 0.5
            && r.height() <= 4.0
            && r.width() >= 120.0
            && r.top() >= table_bottom
            && r.top() <= table_bottom + 40.0
            && fill.a() > 0
            && *fill != dark.win_bg
            && *fill != dark.response_surface
    });
    assert!(
        scrollbar_handle,
        "overflowing Markdown tables must paint a visible horizontal scrollbar handle below the cells"
    );
    harness.state_mut().shutdown();
}

/// Renders a live streaming `Thinking` tail row beneath a settled collapsed DSH cluster.
#[test]
fn visual_reasoning_rows_show_settled_think_and_live_streaming_tail() {
    let env = TestEnv::new();
    let session_id = SessionId::from_u128(uuid::Uuid::now_v7().as_u128());
    let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &session_id);
    dir.ensure_layout().unwrap();
    let log = JsonlLog::for_session(&dir);
    log.create(&SessionHeader::new(
        session_id,
        jiff::Timestamp::now(),
        env.workspace.clone(),
        "0.0.0",
    ))
    .unwrap();

    let ts = jiff::Timestamp::now();
    let turn_id = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 320, 0));
    let settled_head = "Settled reasoning head marker";
    let settled_reasoning = format!("{settled_head}\nSecond settled line stays collapsed.");
    let events = vec![
        EventEnvelope::new(Seq(0), ts, SessionEvent::TurnStart { turn_id }),
        EventEnvelope::new(
            Seq(1),
            ts,
            SessionEvent::UserMessage {
                turn_id,
                content: vec![UserContentPart::Text {
                    text: "Show both reasoning row states.".to_owned(),
                }],
            },
        ),
        EventEnvelope::new(
            Seq(2),
            ts,
            SessionEvent::AssistantMessage {
                turn_id,
                step_id: StepId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 321, 0)),
                content: vec![
                    AssistantPart::Reasoning {
                        text: settled_reasoning,
                    },
                    AssistantPart::Text {
                        text: "Reasoning row verified.".to_owned(),
                    },
                ],
                finish_reason: Some(harutal_core::llm::FinishReason::Stop),
                provider_items: Vec::new(),
            },
        ),
        EventEnvelope::new(
            Seq(3),
            ts,
            SessionEvent::TurnEnd {
                turn_id,
                reason: TurnEndReason::Complete,
            },
        ),
    ];
    log.append_batch(&events).unwrap();

    let dark = HarutalTheme::breeze_dark();
    let mut harness = env.harness(true);
    harness.set_size(Vec2::new(1440.0, 900.0));
    apply_theme(&mut harness, dark.clone());
    harness.state_mut().select_session(session_id);
    for _ in 0..4 {
        harness.step();
    }
    let live_tail = format!("{} live tail marker", "streaming segment ".repeat(12));
    harness
        .state_mut()
        .view
        .active_session_mut()
        .expect("selected session")
        .set_provisional_reasoning(format!("First live line hidden in body.\n{live_tail}\n"));
    for _ in 0..4 {
        harness.step();
    }

    let cluster_rect = harness
        .query_all_by_label_contains(">_ Thought")
        .next()
        .expect("settled reasoning folds into a quiet >_ cluster")
        .rect();
    assert!(
        harness
            .query_all_by_label_contains(settled_head)
            .next()
            .is_none(),
        "settled reasoning stays hidden inside the collapsed cluster"
    );
    assert!(
        harness
            .query_all_by_label_contains("Reasoning row verified.")
            .next()
            .is_some(),
        "final assistant prose stays visible"
    );
    let live_rect = harness
        .query_all_by_label_contains("live tail marker")
        .next()
        .expect("live streaming Thinking row renders")
        .rect();
    assert!(
        cluster_rect.top() < live_rect.top(),
        "settled cluster sits above the live streaming Thinking row: cluster={cluster_rect:?}, live={live_rect:?}"
    );
    assert!(
        harness
            .query_all_by_label_contains("Thinking")
            .next()
            .is_some(),
        "live streaming row shows the Thinking label"
    );
    assert!(
        !harness
            .query_all_by_label_contains("First live line hidden in body.")
            .next()
            .is_some(),
        "live streaming body stays collapsed by default"
    );

    let img = harness.render().expect("wgpu render reasoning rows");
    assert_eq!(img.dimensions(), (1440, 900));
    let x_min = (live_rect.left().floor().max(0.0) as u32).min(img.width() - 1);
    let x_max = (live_rect.right().ceil().max(0.0) as u32).min(img.width() - 1);
    let y_min = (live_rect.top().floor().max(0.0) as u32).min(img.height() - 1);
    let y_max = (live_rect.bottom().ceil().max(0.0) as u32).min(img.height() - 1);
    let mut accent_pixels = 0u32;
    for y in y_min..=y_max {
        for x in x_min..=x_max {
            if color_distance(pixel_at(&img, x, y), dark.accent) < 80 {
                accent_pixels += 1;
            }
        }
    }
    assert!(
        accent_pixels > 0,
        "live Thinking label renders with accent tint: {live_rect:?}"
    );
    save_if_requested("24-reasoning-rows-live-tail-1440", &img);
    harness.state_mut().shutdown();
}

/// Renders a settled DSH turn with a collapsed activity cluster and a hovered block showing the
/// subtle whole-block highlight plus the right-aligned copyable block number.
#[test]
fn visual_settled_dsh_turn_collapsed_clusters_and_hovered_block() {
    let env = TestEnv::new();
    let session_id = build_rich_session(&env);
    let dark = HarutalTheme::breeze_dark();
    let mut harness = env.harness(true);
    harness.set_size(Vec2::new(1440.0, 900.0));
    apply_theme(&mut harness, dark.clone());
    harness.state_mut().select_session(session_id);
    for _ in 0..4 {
        harness.step();
    }

    let cluster = harness
        .query_all_by_label_contains("Read files, ran code, edited files")
        .next()
        .expect("rich settled turn collapses intermediate work into one >_ cluster");
    let cluster_rect = cluster.rect();
    assert!(
        harness
            .query_all_by_label_contains("Checking kdeglobals RGB mapping")
            .next()
            .is_none(),
        "reasoning stays hidden inside the collapsed cluster"
    );
    assert!(
        harness
            .query_all_by_label_contains("Updated")
            .next()
            .is_some(),
        "final assistant prose stays visible"
    );

    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(cluster_rect.center()));
    for _ in 0..4 {
        harness.step();
    }
    let label = harness
        .query_all_by_label_contains("blocks 0–6")
        .next()
        .expect("hovering the cluster exposes its right-aligned block span");
    let label_rect = label.rect();
    assert!(
        label_rect.left() > cluster_rect.left() + 200.0,
        "block label is right-aligned on the header row: cluster={cluster_rect:?}, label={label_rect:?}"
    );

    let img = harness.render().expect("wgpu render settled DSH turn");
    assert_eq!(img.dimensions(), (1440, 900));
    let sample_x = (cluster_rect.left() + 320.0).clamp(0.0, img.width() as f32 - 1.0) as u32;
    let sample_y = cluster_rect
        .center()
        .y
        .clamp(0.0, img.height() as f32 - 1.0) as u32;
    let hover_pixel = pixel_at(&img, sample_x, sample_y);
    assert!(
        color_distance(hover_pixel, dark.block_hover_surface) <= 18,
        "hovered cluster paints the recessed whole-block highlight at ({sample_x},{sample_y}): got {hover_pixel:?}, block hover={:?}, bg={:?}",
        dark.block_hover_surface,
        dark.win_bg
    );
    assert!(
        color_distance(hover_pixel, dark.win_bg) >= 24,
        "the hovered block band must be visibly distinct from the canvas at ({sample_x},{sample_y}): got {hover_pixel:?}, bg={:?}",
        dark.win_bg
    );
    save_if_requested("25-dsh-settled-turn-hovered-block-1440", &img);
    harness.state_mut().shutdown();
}

/// Captures hovering a dot on the session minimap so the floating user-message preview card is
/// visually verified beside the scaled rail, and verifies 4K-tall viewport minimap scaling.
#[test]
fn visual_minimap_hover_preview_and_4k_scaling() {
    let env = TestEnv::new();
    let session_id = build_rich_session(&env);
    let mut harness = env.harness(true);
    harness.set_size(Vec2::new(1440.0, 900.0));
    apply_theme(&mut harness, HarutalTheme::breeze_dark());
    harness.state_mut().select_session(session_id);
    for _ in 0..4 {
        harness.step();
    }

    let rail_1440 = harness
        .query_by_label("Session minimap")
        .expect("minimap rail must render in rich session")
        .rect();
    // Hover near the first turn dot at the top of the rail.
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(egui::pos2(
            rail_1440.center().x,
            rail_1440.top() + 20.0,
        )));
    for _ in 0..3 {
        harness.step();
    }

    let preview_heading = harness
        .query_by_label_contains("Turn 1")
        .expect("hovering minimap dot must show Turn 1 preview card");
    assert!(
        preview_heading.rect().left() >= rail_1440.right(),
        "preview card must open to the right of the minimap rail: heading={:?}, rail={:?}",
        preview_heading.rect(),
        rail_1440
    );
    let preview_body = harness
        .query_by_label_contains("HTML blueprint. [image]")
        .expect("minimap hover preview must display the user message sent at Turn 1");
    assert!(
        preview_body.rect().left() >= rail_1440.right(),
        "preview body must sit inside the floating hover card to the right of the minimap rail: {:?} vs {:?}",
        preview_body.rect(),
        rail_1440
    );

    let img = harness.render().expect("wgpu render minimap hover preview");
    save_if_requested("19-minimap-hover-preview-1440", &img);

    // Resize to a 4K-tall viewport and confirm the minimap rail scales up noticeably.
    harness.set_size(Vec2::new(1920.0, 1800.0));
    for _ in 0..3 {
        harness.step();
    }
    let rail_4k = harness
        .query_by_label("Session minimap")
        .expect("minimap rail must render at 4K height")
        .rect();
    assert!(
        rail_4k.width() > rail_1440.width() + 10.0,
        "minimap rail must scale wider on 4K-tall viewports: 1440={rail_1440:?}, 4k={rail_4k:?}"
    );
    harness.state_mut().shutdown();
}

#[test]
fn visual_delete_hold_fills_from_bottom_and_cancels_on_release() {
    let env = TestEnv::new();
    let session_id = build_rich_session(&env);
    let mut harness = env.harness(true);
    let dark = HarutalTheme::breeze_dark();
    harness.set_size(Vec2::new(1440.0, 900.0));
    apply_theme(&mut harness, dark.clone());
    seed_sidebar_triage_sessions(&mut harness, session_id);
    harness.state_mut().select_session(session_id);
    harness.step();
    harness.step();

    let row_rect = harness
        .query_all_by_label_contains("Audit native")
        .map(|node| node.rect())
        .find(|rect| rect.left() < 240.0)
        .expect("active sidebar row renders");
    let rect = harness
        .query_all_by_label_contains("Delete session")
        .map(|node| node.rect())
        .find(|rect| rect.center().y >= row_rect.top() && rect.center().y <= row_rect.bottom())
        .expect("active session row exposes a red delete button");
    let center = rect.center();
    let sample_x = (rect.left() + 5.0) as u32;
    let top_y = (rect.top() + 4.0) as u32;
    let bottom_y = (rect.bottom() - 4.0) as u32;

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
    harness.step();
    harness.step();
    let held = harness.render().expect("wgpu render held delete button");
    save_if_requested("20-delete-hold-fill-1440", &held);
    assert_pixel_near(
        &held,
        sample_x,
        bottom_y,
        dark.danger,
        28,
        "held delete button fills from the bottom with danger red",
    );
    assert!(
        color_distance(pixel_at(&held, sample_x, top_y), dark.danger) > 80,
        "unfilled top of the held delete button must stay unfilled at partial progress"
    );

    harness.input_mut().events.push(egui::Event::PointerButton {
        pos: center,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    harness.step();
    harness.step();
    let released = harness
        .render()
        .expect("wgpu render released delete button");
    assert!(
        color_distance(pixel_at(&released, sample_x, bottom_y), dark.danger) > 80,
        "releasing early cancels the red fill"
    );
    assert!(
        harness
            .state()
            .view
            .sessions
            .iter()
            .any(|item| item.session_id == session_id),
        "early release must not delete the session"
    );
    harness.state_mut().shutdown();
}

#[test]
fn visual_double_click_session_title_opens_inline_editor_and_renames() {
    let env = TestEnv::new();
    let session_id = build_rich_session(&env);
    let mut harness = env.harness(true);
    let dark = HarutalTheme::breeze_dark();
    harness.set_size(Vec2::new(1440.0, 900.0));
    apply_theme(&mut harness, dark);
    seed_sidebar_triage_sessions(&mut harness, session_id);
    harness.state_mut().select_session(session_id);
    harness.step();
    harness.step();

    let center = harness
        .query_all_by_label_contains("Audit native")
        .find(|node| node.rect().left() < 240.0)
        .expect("active session title renders")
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
    let editor_rect = harness
        .query(
            By::new()
                .role(egui::accesskit::Role::TextInput)
                .value("Audit native Qt theme loader & spacing"),
        )
        .expect("double-clicking the session title opens the inline editor")
        .rect();
    assert!(
        editor_rect.left() >= 0.0 && editor_rect.right() <= 252.0,
        "inline title editor stays inside the sidebar: {editor_rect:?}"
    );
    let img = harness.render().expect("wgpu render inline session rename");
    save_if_requested("21-session-rename-inline-1440", &img);

    let editor = harness
        .query(
            By::new()
                .role(egui::accesskit::Role::TextInput)
                .value("Audit native Qt theme loader & spacing"),
        )
        .expect("inline editor remains mounted");
    editor.set_text_value_accesskit("Release checklist");
    harness.step();
    harness.key_press(egui::Key::Enter);
    harness.step();
    harness.step();
    assert!(
        harness
            .query_all_by_label_contains("Release checklist")
            .next()
            .is_some(),
        "committed rename replaces the sidebar title"
    );
    assert_eq!(
        harness
            .state()
            .view
            .sessions
            .iter()
            .find(|item| item.session_id == session_id)
            .and_then(|item| item.title.as_deref()),
        Some("Release checklist")
    );
    assert!(
        harness
            .query_by_role(egui::accesskit::Role::TextInput)
            .is_none(),
        "inline editor closes after commit"
    );
    harness.state_mut().shutdown();
}

#[test]
fn large_pasted_draft_scrolls_inside_a_capped_composer() {
    // A pasted document must never size the composer: the card lives in a bottom panel, so an
    // unbounded draft used to grow the panel to the full document height, push the composer
    // thousands of pixels below the viewport, and squeeze the timeline out of the pane.
    let env = TestEnv::new();
    let session_id = build_rich_session(&env);
    let mut harness = env.harness(true);
    harness.set_size(Vec2::new(1440.0, 900.0));
    harness.state_mut().select_session(session_id);
    harness.step();
    harness.step();
    let idle_send = harness
        .query_by_label("Send")
        .expect("composer Send button")
        .rect();

    let pasted = (0..400)
        .map(|index| {
            format!(
                "{index}. Pasted prompt line with enough words to wrap once inside the composer column.\n"
            )
        })
        .collect::<String>();
    harness
        .state_mut()
        .composers
        .get_mut(&session_id)
        .expect("composer for the active session")
        .set_draft(&pasted);
    for _ in 0..4 {
        harness.step();
    }

    let send = harness
        .query_by_label("Send")
        .expect("composer Send button")
        .rect();
    assert!(
        send.bottom() <= 900.0,
        "a large pasted draft pushed the composer out of the viewport: {send:?}"
    );
    assert!(
        (send.top() - idle_send.top()).abs() <= 1.0,
        "the capped composer must not grow with the draft: idle={idle_send:?}, pasted={send:?}"
    );
    // The timeline still has the rest of the pane: its first visible user message is laid out.
    let timeline_message = harness
        .query_all_by_label_contains("Audit native Qt theme loader")
        .next()
        .expect("timeline still renders beside the capped composer")
        .rect();
    assert!(
        timeline_message.bottom() <= idle_send.top(),
        "timeline row {timeline_message:?} must stay above the composer panel {idle_send:?}"
    );
    harness.state_mut().shutdown();
}

#[test]
fn visual_parity_mission_control_approval_review_wide_and_portrait() {
    let env = TestEnv::new();
    let now = jiff::Timestamp::now();
    let earlier = jiff::Timestamp::from_second(now.as_second() - 10).unwrap();
    let alpha_approval = ApprovalId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 601, 0));
    let beta_approval = ApprovalId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 602, 0));
    let alpha_command = "printf 'alpha one\\nalpha two\\nalpha three'\npwd".to_owned();
    let beta_command = "printf 'beta one\\nbeta two\\nbeta three'\npwd".to_owned();
    let (alpha_id, alpha_item, alpha_view) = synthetic_pending_session(
        &env.workspace,
        "Alpha multiline command",
        &alpha_command,
        "/tmp/mission-workspace/alpha",
        alpha_approval,
        now,
    );
    let (_, beta_item, beta_view) = synthetic_pending_session(
        &env.workspace,
        "Beta multiline command",
        &beta_command,
        "/tmp/mission-workspace/beta",
        beta_approval,
        earlier,
    );
    let mut harness = env.harness(true);
    apply_theme(&mut harness, HarutalTheme::breeze_dark());
    {
        let app = harness.state_mut();
        app.view.set_sessions(vec![alpha_item, beta_item]);
        app.view.upsert_session(alpha_view);
        app.view.upsert_session(beta_view);
        app.view.select_session(alpha_id);
        app.sidebar_expanded = true;
    }

    harness.set_size(Vec2::new(1440.0, 900.0));
    harness.step();
    harness.step();
    assert_eq!(harness.query_all_by_label("Review request…").count(), 2);
    assert!(harness.query_by_label("Allow once").is_none());
    let tile_img = harness
        .render()
        .expect("wgpu render mission approvals 1440");
    assert_eq!(tile_img.dimensions(), (1440, 900));
    save_if_requested("29-mission-approvals-1440", &tile_img);

    harness
        .get_all_by_label("Review request…")
        .next()
        .expect("first mission tile review button")
        .click_accesskit();
    harness.step();
    harness.step();
    assert!(harness.query_all_by_label("Allow once").next().is_some());
    assert!(harness.query_by_label("Allow for session").is_none());
    assert!(
        harness
            .query_all_by_label(alpha_command.as_str())
            .next()
            .is_some()
    );
    let review_wide = harness
        .render()
        .expect("wgpu render mission approval review 1440");
    assert_eq!(review_wide.dimensions(), (1440, 900));
    save_if_requested("30-mission-approval-review-1440", &review_wide);

    harness.set_size(Vec2::new(480.0, 800.0));
    harness.step();
    harness.step();
    let allow = harness
        .query_all_by_label("Allow once")
        .next()
        .expect("portrait review Allow once")
        .rect();
    assert!(
        allow.right() <= 478.0 && allow.bottom() <= 798.0,
        "portrait mission review action clipped: {allow:?}"
    );
    let review_portrait = harness
        .render()
        .expect("wgpu render mission approval review 480");
    assert_eq!(review_portrait.dimensions(), (480, 800));
    save_if_requested("31-mission-approval-review-480", &review_portrait);
    harness.key_press(egui::Key::Escape);
    harness.step();
    harness.step();
    assert!(!harness.state().mission_review.is_open());
    let tile_portrait = harness.render().expect("wgpu render mission approvals 480");
    assert_eq!(tile_portrait.dimensions(), (480, 800));
    save_if_requested("32-mission-approvals-480", &tile_portrait);
    harness.state_mut().shutdown();
}

#[test]
fn visual_parity_source_viewer_reattach_and_unavailable_states() {
    let env = TestEnv::new();
    let (session_id, _source_seq) =
        write_source_viewer_session(&env, "Use CRLF with offline-test-secret for the export.");
    let mut harness = env.harness(true);
    harness.set_size(Vec2::new(1440.0, 900.0));
    harness.step();
    harness.step();
    harness.state_mut().refresh_session_list();
    harness.state_mut().select_session(session_id);
    harness.step();
    harness.step();
    scroll_timeline_to_top(&mut harness);
    assert!(
        harness.query_by_label("source live").is_none(),
        "unshadowed live user messages must hide the source button"
    );
    let summarized_badge = harness
        .query_by_label("source summarized")
        .expect("summarized source badge renders on shadowed user messages")
        .rect();
    let navigation = harness
        .render()
        .expect("wgpu render source navigation 1440");
    assert_eq!(navigation.dimensions(), (1440, 900));
    assert!(
        harness.query_all_by_label("Reattach").next().is_some(),
        "timeline source navigation control is visible"
    );
    save_if_requested("33-source-navigation-1440", &navigation);

    harness.state_mut().tooltips.open_locked(
        TipId::SourceSummarized(Some(
            BlockRange::new(BlockId::new(0), BlockId::new(0)).unwrap(),
        )),
        summarized_badge,
        0,
    );
    harness.step();
    harness.step();
    assert!(
        harness
            .query_all_by_label_contains("Summarized user source")
            .next()
            .is_some(),
        "summarized badge renders a Paradox tooltip"
    );
    let summarized_tip = harness
        .render()
        .expect("wgpu render summarized source tooltip 1440");
    assert_eq!(summarized_tip.dimensions(), (1440, 900));
    save_if_requested("33b-source-summarized-tooltip-1440", &summarized_tip);
    harness.state_mut().tooltips.close_all();
    harness.step();

    harness.state_mut().tooltips.open_locked(
        TipId::SourceArchived,
        summarized_badge,
        0,
    );
    harness.step();
    harness.step();
    assert!(
        harness
            .query_all_by_label_contains("Archived user source")
            .next()
            .is_some(),
        "archived badge renders a Paradox tooltip"
    );
    let archived_tip = harness
        .render()
        .expect("wgpu render archived source tooltip 1440");
    assert_eq!(archived_tip.dimensions(), (1440, 900));
    save_if_requested("33c-source-archived-tooltip-1440", &archived_tip);
    harness.state_mut().tooltips.close_all();
    harness.step();

    harness
        .get_all_by_label("Reattach")
        .next()
        .expect("timeline Reattach opens the viewer")
        .click_accesskit();
    harness.step();
    harness.step();
    assert!(harness.state().source_viewer().is_some());
    assert!(
        harness
            .query_all_by_label_contains("User source seq 1")
            .next()
            .is_some()
    );
    assert!(
        harness
            .query_all_by_label_contains("[REDACTED]")
            .next()
            .is_some()
    );
    let viewer = harness.render().expect("wgpu render source viewer 1440");
    assert_eq!(viewer.dimensions(), (1440, 900));
    save_if_requested("34-source-viewer-1440", &viewer);

    harness
        .get_all_by_label("Stage reattach")
        .next()
        .expect("explicit stage control")
        .click_accesskit();
    harness.step();
    harness.step();
    assert!(harness.state().source_viewer().is_none());
    assert!(
        harness
            .state()
            .composers
            .get(&session_id)
            .is_some_and(|composer| !composer.staged_refs.is_empty()),
        "confirming stages a removable reattach chip"
    );
    let staged = harness
        .render()
        .expect("wgpu render staged reattach chip 1440");
    assert_eq!(staged.dimensions(), (1440, 900));
    save_if_requested("35-source-reattach-chip-1440", &staged);
    harness.state_mut().shutdown();

    let unavailable_env = TestEnv::new();
    let unavailable_session = write_archived_unavailable_session(&unavailable_env);
    let mut unavailable = unavailable_env.harness(true);
    unavailable.set_size(Vec2::new(1440.0, 900.0));
    unavailable.step();
    unavailable.step();
    unavailable.state_mut().refresh_session_list();
    unavailable.state_mut().select_session(unavailable_session);
    unavailable.step();
    unavailable.step();
    let ctx = unavailable.ctx.clone();
    unavailable
        .state_mut()
        .open_source_viewer(unavailable_session, Seq(1), &ctx);
    unavailable.step();
    unavailable.step();
    assert!(
        unavailable
            .query_all_by_label_contains("Archived source unavailable")
            .next()
            .is_some()
    );
    assert!(
        unavailable
            .query_all_by_label_contains("Reattach disabled:")
            .next()
            .is_some()
    );
    assert!(unavailable.query_by_label("Stage reattach").is_some());
    let disabled = unavailable
        .render()
        .expect("wgpu render unavailable source 1440");
    assert_eq!(disabled.dimensions(), (1440, 900));
    save_if_requested("36-source-unavailable-1440", &disabled);
    unavailable.state_mut().shutdown();
}
#[test]
fn visual_parity_portrait_480x840_keeps_history_tape_and_composer_aligned() {
    let env = TestEnv::new();
    let session_id = build_rich_session(&env);
    let mut harness = env.harness(true);
    harness.set_size(Vec2::new(480.0, 840.0));
    let dark = HarutalTheme::breeze_dark();
    apply_theme(&mut harness, dark.clone());
    harness.state_mut().select_session(session_id);
    harness.step();
    harness.step();
    harness.step();
    let img = harness.render().expect("wgpu render portrait 480x840");
    assert_eq!(img.dimensions(), (480, 840));
    let rects = collect_filled_rects(&harness.output().shapes);
    let track = rects
        .iter()
        .filter(|(rect, fill)| *fill == dark.code_bg && (rect.height() - 18.0).abs() < 0.5)
        .max_by(|a, b| {
            a.0.width()
                .partial_cmp(&b.0.width())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|(rect, _)| *rect)
        .expect("context tape track painted");
    let response = rects
        .iter()
        .filter(|(_, fill)| *fill == dark.response_surface)
        .max_by(|a, b| {
            a.0.width()
                .partial_cmp(&b.0.width())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|(rect, _)| *rect)
        .expect("assistant response surface painted");
    assert!(
        (response.left() - track.left()).abs() <= 1.5
            && (response.right() - track.right()).abs() <= 1.5,
        "portrait response surface {response:?} must align with tape track {track:?}"
    );
    assert!(
        track.width() >= 440.0,
        "portrait history column should fill most of the 480 px pane: {track:?}"
    );
    let attach = harness.get_by_label("Attach images").rect();
    let send = harness.get_by_label("Send").rect();
    assert!(
        attach.left() >= 8.0 && send.right() <= 472.0,
        "portrait composer controls must stay inside the pane: attach={attach:?}, send={send:?}"
    );
    save_if_requested("37-portrait-480x840-aligned", &img);
    harness.state_mut().shutdown();
}

#[test]
fn visual_parity_rlm_subagents_sidebar_timeline_and_mission_control() {
    use harutal_core::ids::{ModelId, ProviderId, SwarmPostId};
    use harutal_core::llm::{FinishReason, UsageStats};
    use harutal_core::policy::SessionGrantKey;
    use harutal_core::subagent::{
        BoardParticipation, DataPayloadRef, GitBranchName, GitCommitOid, InlineDataPayload,
        SubagentDepth, SubagentLineage, SubagentName, SubagentSeed, SubagentStatus,
        SubagentWorkspace, SwarmAuthor, SwarmMention, WorktreeDiffSummary,
    };
    use harutal_core::tools::ShellExecArgs;

    let env = TestEnv::new();
    let root_id = SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 200, 0));
    let child_wt_id = SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 201, 0));
    let grandchild_audit_id =
        SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 202, 0));
    let grandchild_test_id =
        SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 203, 0));
    let child_rev_id = SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 204, 0));
    let now = jiff::Timestamp::now();
    let t1 = jiff::Timestamp::from_second(now.as_second() - 90).unwrap();
    let t2 = jiff::Timestamp::from_second(now.as_second() - 60).unwrap();
    let t3 = jiff::Timestamp::from_second(now.as_second() - 30).unwrap();
    let t4 = jiff::Timestamp::from_second(now.as_second() - 10).unwrap();
    let base_commit = GitCommitOid::from_hex(&"a".repeat(40)).unwrap();
    let wt_lineage = SubagentLineage {
        root_session_id: root_id,
        parent_session_id: root_id,
        depth: SubagentDepth::new(std::num::NonZeroU32::new(1).unwrap()),
        name: SubagentName::try_new("impl-1").unwrap(),
        role: None,
        workspace: SubagentWorkspace::Worktree {
            branch: GitBranchName::try_new("harutal/0190root/impl-1").unwrap(),
            base_commit,
        },
        board: BoardParticipation::Joined,
    };
    let audit_lineage = SubagentLineage {
        root_session_id: root_id,
        parent_session_id: child_wt_id,
        depth: SubagentDepth::new(std::num::NonZeroU32::new(2).unwrap()),
        name: SubagentName::try_new("type-audit").unwrap(),
        role: None,
        workspace: SubagentWorkspace::Inherit,
        board: BoardParticipation::Joined,
    };
    let test_runner_lineage = SubagentLineage {
        root_session_id: root_id,
        parent_session_id: child_wt_id,
        depth: SubagentDepth::new(std::num::NonZeroU32::new(2).unwrap()),
        name: SubagentName::try_new("test-runner").unwrap(),
        role: None,
        workspace: SubagentWorkspace::Inherit,
        board: BoardParticipation::Joined,
    };
    let rev_lineage = SubagentLineage {
        root_session_id: root_id,
        parent_session_id: root_id,
        depth: SubagentDepth::new(std::num::NonZeroU32::new(1).unwrap()),
        name: SubagentName::try_new("reviewer").unwrap(),
        role: None,
        workspace: SubagentWorkspace::Inherit,
        board: BoardParticipation::Isolated,
    };

    let turn_id = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 205, 0));
    let step_id = StepId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 206, 0));
    let provider = ProviderId::try_new("fireworks").unwrap();
    let model = ModelId::try_new("deepseek-v4-flash").unwrap();
    let swarm_post_id = SwarmPostId::from_u128(uuid::Uuid::now_v7().as_u128());
    let data_value = serde_json::json!({"files": 2, "passed": true});
    let data_ref =
        DataPayloadRef::Inline(InlineDataPayload::new_bounded(data_value).unwrap());
    let audit_data_val = serde_json::json!({"newtypes": 6, "issues": 0});
    let audit_data_ref =
        DataPayloadRef::Inline(InlineDataPayload::new_bounded(audit_data_val).unwrap());

    let root_events = vec![
        EventEnvelope::new(Seq(0), now, SessionEvent::TurnStart { turn_id }),
        EventEnvelope::new(
            Seq(1),
            now,
            SessionEvent::UserMessage {
                turn_id,
                content: vec![UserContentPart::Text {
                    text: "Implement RLM subagents in a worktree and review it.".to_owned(),
                }],
            },
        ),
        EventEnvelope::new(
            Seq(2),
            now,
            SessionEvent::SwarmPost {
                post_id: swarm_post_id,
                author_session_id: root_id,
                author: SwarmAuthor::Lead,
                body: "@impl-1 please report status".to_owned(),
                mentions: vec![SwarmMention::Agent {
                    name: wt_lineage.name.clone(),
                }],
                reply_to: None,
            },
        ),
        EventEnvelope::new(
            Seq(3),
            now,
            SessionEvent::SubagentSpawned {
                child_session_id: child_wt_id,
                lineage: wt_lineage.clone(),
                provider: provider.clone(),
                model: model.clone(),
                reasoning: None,
                seed: SubagentSeed::Fresh,
                context_ref: None,
                permission_mode: None,
            },
        ),
        EventEnvelope::new(
            Seq(4),
            now,
            SessionEvent::SubagentSettled {
                child_session_id: child_wt_id,
                name: wt_lineage.name.clone(),
                status: SubagentStatus::Completed,
                usage: UsageStats {
                    input_tokens: 8_420,
                    output_tokens: 1_310,
                    reasoning_tokens: None,
                    cached_input_tokens: Some(6_100),
                },
                duration: Duration::from_secs(14),
                diff_summary: Some(WorktreeDiffSummary {
                    files_changed: 3,
                    insertions: 42,
                    deletions: 7,
                    paths: vec![PathBuf::from("crates/harutal-agent/src/tools/agents.rs")],
                }),
                data_ref: Some(data_ref),
            },
        ),
        EventEnvelope::new(
            Seq(5),
            now,
            SessionEvent::SubagentSpawned {
                child_session_id: child_rev_id,
                lineage: rev_lineage.clone(),
                provider: provider.clone(),
                model: model.clone(),
                reasoning: None,
                seed: SubagentSeed::Fresh,
                context_ref: None,
                permission_mode: None,
            },
        ),
        EventEnvelope::new(
            Seq(6),
            now,
            SessionEvent::AssistantMessage {
                turn_id,
                step_id,
                content: vec![AssistantPart::Text {
                    text: "Worktree subagent `impl-1` completed (spawning `type-audit` and `test-runner`); `reviewer` is checking the diff."
                        .to_owned(),
                }],
                provider_items: Vec::new(),
                finish_reason: Some(FinishReason::Stop),
            },
        ),
        EventEnvelope::new(
            Seq(7),
            now,
            SessionEvent::TurnEnd {
                turn_id,
                reason: TurnEndReason::Complete,
            },
        ),
    ];

    let wt_child_events = vec![
        EventEnvelope::new(Seq(0), t1, SessionEvent::TurnStart { turn_id }),
        EventEnvelope::new(
            Seq(1),
            t1,
            SessionEvent::UserMessage {
                turn_id,
                content: vec![UserContentPart::Text {
                    text: "Implement worktree changes and spawn depth-2 verification subagents."
                        .to_owned(),
                }],
            },
        ),
        EventEnvelope::new(
            Seq(2),
            t2,
            SessionEvent::SubagentSpawned {
                child_session_id: grandchild_audit_id,
                lineage: audit_lineage.clone(),
                provider: provider.clone(),
                model: model.clone(),
                reasoning: None,
                seed: SubagentSeed::Fresh,
                context_ref: None,
                permission_mode: None,
            },
        ),
        EventEnvelope::new(
            Seq(3),
            t2,
            SessionEvent::SubagentSettled {
                child_session_id: grandchild_audit_id,
                name: audit_lineage.name.clone(),
                status: SubagentStatus::Completed,
                usage: UsageStats {
                    input_tokens: 2_180,
                    output_tokens: 340,
                    reasoning_tokens: None,
                    cached_input_tokens: Some(1_500),
                },
                duration: Duration::from_secs(4),
                diff_summary: None,
                data_ref: Some(audit_data_ref),
            },
        ),
        EventEnvelope::new(
            Seq(4),
            t3,
            SessionEvent::SubagentSpawned {
                child_session_id: grandchild_test_id,
                lineage: test_runner_lineage.clone(),
                provider,
                model,
                reasoning: None,
                seed: SubagentSeed::Fresh,
                context_ref: None,
                permission_mode: None,
            },
        ),
        EventEnvelope::new(
            Seq(5),
            t3,
            SessionEvent::AssistantMessage {
                turn_id,
                step_id,
                content: vec![AssistantPart::Text {
                    text: "`type-audit` passed (6 strong domain types, 0 issues); waiting for `test-runner` shell approval."
                        .to_owned(),
                }],
                provider_items: Vec::new(),
                finish_reason: Some(FinishReason::Stop),
            },
        ),
        EventEnvelope::new(
            Seq(6),
            t3,
            SessionEvent::TurnEnd {
                turn_id,
                reason: TurnEndReason::Complete,
            },
        ),
    ];

    let approval_id = ApprovalId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 209, 0));
    let call = HostToolCall::ShellExec(ShellExecArgs {
        command: "cargo test -p harutal-agent".to_owned(),
        cwd: None,
        timeout_ms: None,
    });
    let test_runner_events = vec![
        EventEnvelope::new(Seq(0), t3, SessionEvent::TurnStart { turn_id }),
        EventEnvelope::new(
            Seq(1),
            t3,
            SessionEvent::UserMessage {
                turn_id,
                content: vec![UserContentPart::Text {
                    text: "Run harutal-agent tests inside the impl-1 worktree.".to_owned(),
                }],
            },
        ),
        EventEnvelope::new(
            Seq(2),
            t3,
            SessionEvent::ApprovalRequested {
                approval_id,
                call_id: CallId::try_new("call_test_runner_shell").unwrap(),
                call,
                grant_key: SessionGrantKey::shell_exec(
                    "cargo test -p harutal-agent".to_owned(),
                    env.workspace.clone(),
                ),
                reason: Some(
                    "[subagent:test-runner] run a shell command in the workspace".to_owned(),
                ),
            },
        ),
    ];

    let mut harness = env.harness(true);
    harness.set_size(Vec2::new(1280.0, 800.0));
    apply_theme(&mut harness, HarutalTheme::breeze_dark());
    {
        let app = harness.state_mut();
        let ws = env.workspace.clone();
        app.view.upsert_session(SessionViewModel::from_events(
            root_id,
            ws.clone(),
            &root_events,
        ));
        app.view.upsert_session(SessionViewModel::from_events(
            child_wt_id,
            ws.join(".worktrees/impl-1"),
            &wt_child_events,
        ));
        app.view.upsert_session(SessionViewModel::from_events(
            grandchild_audit_id,
            ws.join(".worktrees/impl-1"),
            &[],
        ));
        app.view.upsert_session(SessionViewModel::from_events(
            grandchild_test_id,
            ws.join(".worktrees/impl-1"),
            &test_runner_events,
        ));
        app.view.upsert_session(SessionViewModel::from_events(
            child_rev_id,
            ws.clone(),
            &[],
        ));
        app.view.set_sessions(vec![
            SessionListItem {
                session_id: root_id,
                workspace: ws.clone(),
                created_at: now,
                updated_at: now,
                preview: Some("Implement RLM subagents in a worktree".to_owned()),
                preview_role: Some(PreviewRole::User),
                title: Some("RLM Phase 1 Rollout".to_owned()),
                running: true,
                lineage: None,
            },
            SessionListItem {
                session_id: child_wt_id,
                workspace: ws.join(".worktrees/impl-1"),
                created_at: t1,
                updated_at: t1,
                preview: Some("Worktree edits complete".to_owned()),
                preview_role: Some(PreviewRole::Assistant),
                title: None,
                running: false,
                lineage: Some(wt_lineage),
            },
            SessionListItem {
                session_id: grandchild_audit_id,
                workspace: ws.join(".worktrees/impl-1"),
                created_at: t2,
                updated_at: t2,
                preview: Some("Domain type audit complete".to_owned()),
                preview_role: Some(PreviewRole::Assistant),
                title: None,
                running: false,
                lineage: Some(audit_lineage),
            },
            SessionListItem {
                session_id: grandchild_test_id,
                workspace: ws.join(".worktrees/impl-1"),
                created_at: t3,
                updated_at: t3,
                preview: Some("Running cargo test".to_owned()),
                preview_role: Some(PreviewRole::Assistant),
                title: None,
                running: true,
                lineage: Some(test_runner_lineage),
            },
            SessionListItem {
                session_id: child_rev_id,
                workspace: ws,
                created_at: t4,
                updated_at: t4,
                preview: Some("Reviewing worktree diff".to_owned()),
                preview_role: Some(PreviewRole::Assistant),
                title: None,
                running: true,
                lineage: Some(rev_lineage),
            },
        ]);
        // Verify true DFS pre-order tree ordering: impl-1 -> type-audit -> test-runner -> reviewer.
        let ordered_names: Vec<String> = app
            .view
            .child_sessions(root_id)
            .into_iter()
            .filter_map(|item| item.lineage.as_ref().map(|l| l.name.to_string()))
            .collect();
        assert_eq!(
            ordered_names,
            vec!["impl-1", "type-audit", "test-runner", "reviewer"]
        );
        app.view.select_session(root_id);
        app.view.top_bar.permission_mode = PermissionMode::WorkspaceWrite;
        app.workspace_mode = WorkspaceMode::Session;
    }
    harness.step();
    harness.step();
    assert!(
        harness
            .query_all_by_label_contains("@impl-1 please report status")
            .next()
            .is_some(),
        "timeline renders the durable Swarm Board post card"
    );
    assert!(harness.query_all_by_label_contains("Subagent impl-1").next().is_some());
    assert!(harness.query_all_by_label_contains("Subagent reviewer").next().is_some());
    assert!(harness.query_all_by_label_contains("3 file(s) +42 -7").next().is_some());
    let session_img = harness
        .render()
        .expect("wgpu render RLM 2-level subagents session view");
    assert_eq!(session_img.dimensions(), (1280, 800));
    save_if_requested("38-rlm-subagents-session-1280", &session_img);

    // 2. Slide sidebar out to medium side-by-side width (520 px): progressive Context + Updated columns
    //    appear while the active session canvas remains readable beside it.
    harness.state_mut().sidebar_width = 520.0;
    harness.step();
    harness.step();
    assert!(harness.query_by_label("Context").is_some());
    assert!(harness.query_by_label("Updated").is_some());
    let medium_img = harness
        .render()
        .expect("wgpu render RLM 2-level subagents medium side-by-side sidebar");
    assert_eq!(medium_img.dimensions(), (1280, 800));
    save_if_requested("39-rlm-subagents-medium-1280", &medium_img);

    // 3. Snap full-width expanded (1280 px): Option B flat hairline tree-table + right-hand Triage Inspector.
    harness.state_mut().sidebar_expanded = true;
    harness.step();
    harness.step();
    assert!(harness.query_by_label("Collapse sessions").is_some());
    assert!(harness.query_by_label("Activity").is_some());
    assert!(harness.query_by_label("Open session").is_some());
    assert!(
        harness.query_by_label("Swarm Board").is_some(),
        "expanded Triage Inspector includes the Swarm Board feed"
    );
    assert!(
        harness
            .query_all_by_label_contains("@impl-1 please report status")
            .next()
            .is_some()
    );
    assert!(harness.query_all_by_label_contains("type-audit").next().is_some());
    assert!(harness.query_all_by_label_contains("test-runner").next().is_some());
    assert!(
        harness.query_all_by_label("Review request…").next().is_some(),
        "depth-2 subagent pending approval exposes inline Review request… action in expanded view"
    );
    let expanded_img = harness
        .render()
        .expect("wgpu render RLM 2-level subagents expanded slide-out canvas");
    assert_eq!(expanded_img.dimensions(), (1280, 800));
    save_if_requested("40-rlm-subagents-expanded-1280", &expanded_img);

    // 4. Zoom into depth-1 `impl-1` (collapsing sidebar back to default) and verify clickable breadcrumb.
    harness.state_mut().sidebar_expanded = false;
    harness.state_mut().sidebar_width = crate::os_theme::SIDEBAR_DEFAULT_WIDTH;
    harness.state_mut().view.select_session(child_wt_id);
    harness.step();
    harness.step();
    assert!(harness.query_all_by_label_contains("RLM Phase 1 Rollout").next().is_some());
    assert!(harness.query_all_by_label_contains("Subagent type-audit").next().is_some());
    assert!(harness.query_all_by_label_contains("Subagent test-runner").next().is_some());
    let depth1_img = harness
        .render()
        .expect("wgpu render RLM depth-1 child with clickable lineage breadcrumb");
    assert_eq!(depth1_img.dimensions(), (1280, 800));
    save_if_requested("41-rlm-subagents-depth1-child-1280", &depth1_img);

    // 5. Verify depth-2 `test-runner` breadcrumb includes both root and depth-1 parent.
    harness.state_mut().view.select_session(grandchild_test_id);
    harness.step();
    harness.step();
    assert_eq!(
        harness.state().active_lineage_trail(),
        vec![
            (root_id, "RLM Phase 1 Rollout".to_owned()),
            (child_wt_id, "impl-1".to_owned()),
        ]
    );
    harness.state_mut().shutdown();
}

fn seed_skills_snapshot_env() -> (TestEnv, SessionId, harutal_core::ids::SkillSuggestionId) {
    let env = TestEnv::new();
    let (session_id, suggestion_id) = write_warning_and_suggestion_session(&env);
    (env, session_id, suggestion_id)
}

#[test]
fn render_warnings_drawer_and_suggestion_popover_and_skills_browser_snapshots() {
    let (env, session_id, _suggestion_id) = seed_skills_snapshot_env();
    let mut harness = env.harness(true);
    harness.set_size(Vec2::new(1280.0, 800.0));
    pump_host_frames(&mut harness);
    harness.state_mut().refresh_session_list();
    harness.state_mut().select_session(session_id);
    pump_host_frames(&mut harness);

    // 42: Warnings Drawer open over active session.
    harness.get_by_label("Warnings").click();
    pump_host_frames(&mut harness);
    let img_42 = harness.render().expect("wgpu render 42 warnings drawer");
    assert_eq!(img_42.dimensions(), (1280, 800));
    save_if_requested("42-warnings-drawer-1280", &img_42);
    harness.state_mut().warnings_drawer.open = false;

    // 43: Composer Skill Suggestion pill + anchored popover with collision + block preview.
    harness.get_by_label("Skill suggestions").click();
    pump_host_frames(&mut harness);
    harness.get_by_label("block 0").click();
    pump_host_frames(&mut harness);
    let img_43 = harness
        .render()
        .expect("wgpu render 43 skill suggestion popover");
    assert_eq!(img_43.dimensions(), (1280, 800));
    save_if_requested("43-skill-suggestion-popover-1280", &img_43);
    harness.state_mut().suggestion_popover.open = false;

    // 44: Skills Browser — Global skills tab.
    harness.get_by_label("Skills").click();
    pump_host_frames(&mut harness);
    let img_44 = harness
        .render()
        .expect("wgpu render 44 skills browser global");
    assert_eq!(img_44.dimensions(), (1280, 800));
    save_if_requested("44-skills-browser-global-1280", &img_44);

    // 44b: Skills Browser — expanded issue with its Paradox explanation tooltip.
    {
        let browser = &mut harness.state_mut().skills_browser;
        if let Some(catalog) = browser.catalog.as_mut()
            && let Some(skill) = catalog.skills.iter_mut().find(|skill| skill.name.as_ref() == "release-check")
        {
            skill.lint_findings = vec![harutal_core::skills::SkillLintFinding {
                code: "oversized_body".to_owned(),
                severity: harutal_core::skills::SkillLintSeverity::Warning,
                message: "SKILL.md is 730 lines long — keeping it under 180 lines works best."
                    .to_owned(),
                path: Some("SKILL.md".to_owned()),
            }];
            browser
                .expanded_findings
                .insert(format!("{}:release-check", skill.origin.as_str()));
        }
        let anchor = egui::Rect::from_min_size(
            egui::pos2(320.0, 430.0),
            egui::vec2(220.0, 18.0),
        );
        harness.state_mut().tooltips.open_locked(
            TipId::SkillFinding("oversized_body", SkillFindingTone::Advisory),
            anchor,
            0,
        );
        harness.step();
        harness.step();
        let img_44b = harness
            .render()
            .expect("wgpu render 44b skills browser issue tooltip");
        assert_eq!(img_44b.dimensions(), (1280, 800));
        save_if_requested("44b-skills-browser-issue-tooltip-1280", &img_44b);
        harness.state_mut().tooltips.close_all();
        harness.state_mut().skills_browser.expanded_findings.clear();
    }

    // 45: Skills Browser — Project skills tab (untrusted ADR 0005 banner).
    harness.get_by_label("Project skills").click();
    pump_host_frames(&mut harness);
    let img_45 = harness
        .render()
        .expect("wgpu render 45 skills browser project untrusted");
    assert_eq!(img_45.dimensions(), (1280, 800));
    save_if_requested("45-skills-browser-project-untrusted-1280", &img_45);

    // 46: Skills Browser — Discover Skills -> Git Repos tab with expanded repo card.
    harness.state_mut().skills_browser.repos = vec![harutal_core::skills::GitSkillRepoView {
        id: harutal_core::skills::GitSkillRepoId::try_new("blader/humanizer".to_owned()).unwrap(),
        url: harutal_core::skills::GitSkillRepoUrl::try_new(
            "https://github.com/blader/humanizer.git".to_owned(),
        )
        .unwrap(),
        label: None,
        pinned_sha: Some(
            harutal_core::subagent::GitCommitOid::from_hex(
                "2e5809a0123456789abcdef0123456789abcdef0",
            )
            .unwrap(),
        ),
        upstream_sha: None,
        update_available: true,
        skills: vec![harutal_core::skills::DiscoverableSkill {
            name: harutal_core::skills::SkillName::try_new("humanizer".to_owned()).unwrap(),
            description: harutal_core::skills::SkillDescription::try_new(
                "Rewrite stiff AI prose into concise, natural writing.".to_owned(),
            )
            .unwrap(),
            path: "SKILL.md".to_owned(),
            status: harutal_core::skills::DiscoverSkillStatus::Available,
            commit_sha: None,
        }],
        last_checked_at: None,
    }];
    harness
        .state_mut()
        .skills_browser
        .expanded_repos
        .insert("blader/humanizer".to_owned());
    harness.get_by_label("Discover Skills").click();
    pump_host_frames(&mut harness);
    let img_46 = harness
        .render()
        .expect("wgpu render 46 skills browser discover repos");
    assert_eq!(img_46.dimensions(), (1280, 800));
    save_if_requested("46-skills-browser-discover-repos-1280", &img_46);

    // 50: Skill Preview modal open over Discover Skills.
    harness.state_mut().skills_browser.preview =
        Some(crate::skills_browser::SkillPreviewModalState {
            request_id: 1,
            title: "humanizer".to_owned(),
            loading: false,
            document: Some(harutal_core::skills::SkillPreviewDocument {
                name: harutal_core::skills::SkillName::try_new("humanizer".to_owned()).unwrap(),
                description: harutal_core::skills::SkillDescription::try_new(
                    "Rewrite stiff AI prose into concise, natural writing.".to_owned(),
                )
                .unwrap(),
                source_label: "Git repo · blader/humanizer @ abc1234".to_owned(),
                location: "skills/humanizer/SKILL.md".to_owned(),
                raw_markdown: "---\nname: humanizer\ndescription: Rewrite stiff AI prose into concise, natural writing.\n---\n\n# Humanizer\n\nRewrite draft text so it reads directly and naturally:\n\n1. Cut filler phrases and throat-clearing intros.\n2. Prefer concrete nouns and active verbs.\n3. Vary sentence rhythm without changing factual claims.\n\n## Rules\n\n- Keep technical terms, identifiers, and numbers verbatim.\n- Never invent facts or smooth over real uncertainty.\n".to_owned(),
                body: "# Humanizer\n\nRewrite draft text so it reads directly and naturally:\n\n1. Cut filler phrases and throat-clearing intros.\n2. Prefer concrete nouns and active verbs.\n3. Vary sentence rhythm without changing factual claims.\n\n## Rules\n\n- Keep technical terms, identifiers, and numbers verbatim.\n- Never invent facts or smooth over real uncertainty.\n".to_owned(),
                files: vec!["SKILL.md".to_owned(), "references/examples.md".to_owned()],
            }),
            error: None,
            show_rendered: false,
        });
    pump_host_frames(&mut harness);
    let img_50 = harness
        .render()
        .expect("wgpu render 50 skills preview modal");
    assert_eq!(img_50.dimensions(), (1280, 800));
    save_if_requested("50-skills-preview-modal-1280", &img_50);
    harness.state_mut().skills_browser.preview = None;

    // 47: Portrait 480x800 session view with Warnings badge & composer suggestion pill.
    harness.state_mut().skills_open = false;
    harness.set_size(Vec2::new(480.0, 800.0));
    pump_host_frames(&mut harness);
    let img_47 = harness
        .render()
        .expect("wgpu render 47 portrait skills warnings");
    assert_eq!(img_47.dimensions(), (480, 800));
    save_if_requested("47-portrait-skills-warnings-480", &img_47);

    harness.state_mut().shutdown();
}

#[test]
fn render_composer_slash_palette_snapshot() {
    use harutal_core::skills::{
        SkillDescription, SkillName, SkillOrigin, SkillScope, SkillStatus, SkillSummary,
        SkillsCatalogView,
    };

    let (env, session_id, _suggestion_id) = seed_skills_snapshot_env();
    let mut harness = env.harness(true);
    harness.set_size(Vec2::new(1280.0, 800.0));
    pump_host_frames(&mut harness);
    harness.state_mut().refresh_session_list();
    harness.state_mut().select_session(session_id);
    pump_host_frames(&mut harness);

    let make_skill = |name: &str, desc: &str, model_invocable: bool| SkillSummary {
        name: SkillName::try_new(name.to_owned()).unwrap(),
        description: SkillDescription::try_new(desc.to_owned()).unwrap(),
        scope: SkillScope::Global,
        origin: SkillOrigin::NativeGlobal,
        status: SkillStatus::Enabled,
        rank: 300,
        path: PathBuf::from(format!("/skills/{name}")),
        read_only: false,
        model_invocable,
        user_invocable: true,
        lint_findings: Vec::new(),
        scan_findings: Vec::new(),
    };
    harness.state_mut().skills_browser.catalog = Some(SkillsCatalogView {
        workspace: Some(env.workspace.clone()),
        workspace_trusted: true,
        skills: vec![
            make_skill(
                "writing-for-agents",
                "Writing documents for agents. Use when creating or editing skills, or modifying AGENTS.md.",
                true,
            ),
            make_skill(
                "migrate-workflows",
                "Automatically migrate legacy workflows to modern skills across global and workspace folders.",
                true,
            ),
            make_skill(
                "wayfinder",
                "Plan a large chunk of work as a shared map of decision tickets and resolve them one at a time.",
                false,
            ),
            make_skill(
                "automation",
                "Design and troubleshoot scheduled automations when a reminder missed a delivery window.",
                true,
            ),
        ],
        collisions: Vec::new(),
    });

    // 48: Search `/mi` showing name prefix match + centered description match highlighting.
    if let Some(composer) = harness.state_mut().composers.get_mut(&session_id) {
        composer.set_draft("Please check this using /mi");
        composer.request_focus();
    }
    harness.step();
    harness.step();
    let img_48 = harness
        .render()
        .expect("wgpu render 48 slash palette search");
    assert_eq!(img_48.dimensions(), (1280, 800));
    save_if_requested("48-slash-palette-search-1280", &img_48);

    // 49: Empty `/` at draft start showing Skills + Commands sections and `user-only · ` marker.
    if let Some(composer) = harness.state_mut().composers.get_mut(&session_id) {
        composer.set_draft("/");
        composer.request_focus();
    }
    harness.step();
    harness.step();
    let img_49 = harness
        .render()
        .expect("wgpu render 49 slash palette browse");
    assert_eq!(img_49.dimensions(), (1280, 800));
    save_if_requested("49-slash-palette-browse-1280", &img_49);

    harness.state_mut().shutdown();
}
