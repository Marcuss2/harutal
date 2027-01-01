//! Unit tests for `timeline`.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::path::PathBuf;

use egui::{Rect, pos2, vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable as _;
use harutal_core::compaction::{CompactableAggregate, ImageAggregate, SummaryAggregate};
use harutal_core::content::{
    AssistantPart, ImageMediaType, ImageRef, ProgramValue, UserContentPart,
};
use harutal_core::error::{
    DiagnosticError, DiagnosticWarning, ImageError, ProviderItemDropDetail, ToolError,
};
use harutal_core::events::{
    ApprovalActor, CompactionStatus, EventEnvelope, OutputStream, ProgramOutcome, PruneAction,
    ReminderTier, ResetReason, SessionEvent, ToolCallPayload, ToolOutcome, ToolResultPayload,
    TurnEndReason,
};
use harutal_core::ids::{
    BlockId, BlockRange, CallId, CompactionId, ModelId, RequestId, Seq, SessionId, Sha256Digest,
    StepId, ToolName, TurnId,
};
use harutal_core::llm::{ProviderErrorKind, ProviderErrorSummary};
use harutal_core::policy::{ApprovalDecision, PermissionMode};
use harutal_core::tools::{
    FsEditArgs, FsEditOutput, HostToolCall, HostToolOutput, RunCodeArgs, ShellExecArgs,
    ShellExecOutput,
};
use harutal_store::blobs::BlobStore;
use harutal_store::fs::SessionDir;
use harutal_store::projection::UiCompactionCard;

use super::*;
use crate::view_model::{AppViewModel, SessionLoadError, SessionUiStatus, TopBarView};

fn session_id() -> SessionId {
    SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1, 0))
}

fn turn_id() -> TurnId {
    TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 2, 0))
}

fn step_id() -> StepId {
    StepId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 3, 0))
}

fn request_id() -> RequestId {
    RequestId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 4, 0))
}

fn compaction_id(seconds: u64) -> CompactionId {
    CompactionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, seconds, 0))
}

fn workspace() -> PathBuf {
    PathBuf::from("/workspace/demo")
}

fn ts() -> jiff::Timestamp {
    jiff::Timestamp::from_second(1_800_000_000).unwrap()
}

fn env(seq: u64, event: SessionEvent) -> EventEnvelope {
    EventEnvelope::new(Seq(seq), ts(), event)
}

fn ts_at(offset_seconds: i64) -> jiff::Timestamp {
    jiff::Timestamp::from_second(1_800_000_000 + offset_seconds).unwrap()
}

fn env_at(seq: u64, offset_seconds: i64, event: SessionEvent) -> EventEnvelope {
    EventEnvelope::new(Seq(seq), ts_at(offset_seconds), event)
}

/// A settled DSH turn with reasoning, a `run_code` program containing a shell command and an
/// edit, and a final assistant answer. The program is block 0 and the final answer is block 1.
fn dsh_work_turn_events(tid: TurnId, start_offset: i64, end_offset: i64) -> Vec<EventEnvelope> {
    let outer = call_id("dsh-outer");
    let shell = call_id("dsh-shell");
    let edit = call_id("dsh-edit");
    let mut tools = BTreeMap::new();
    tools.insert(tool_name("shell.exec"), 1);
    tools.insert(tool_name("fs.edit"), 1);
    vec![
        env_at(0, start_offset, SessionEvent::TurnStart { turn_id: tid }),
        env_at(
            1,
            start_offset,
            SessionEvent::UserMessage {
                turn_id: tid,
                content: vec![UserContentPart::Text {
                    text: "Show the DSH disclosure grammar.".to_owned(),
                }],
            },
        ),
        env_at(
            2,
            start_offset,
            SessionEvent::AssistantMessage {
                turn_id: tid,
                step_id: step_id(),
                content: vec![AssistantPart::Reasoning {
                    text: "hidden reasoning head\nsecond reasoning line".to_owned(),
                }],
                provider_items: Vec::new(),
                finish_reason: None,
            },
        ),
        env_at(
            3,
            start_offset,
            SessionEvent::ToolCall {
                call_id: outer.clone(),
                turn_id: tid,
                step_id: step_id(),
                payload: ToolCallPayload::RunCode(RunCodeArgs {
                    code: "await tools.shell.exec(command=\"echo hi\")\nawait tools.fs.edit(path=\"src/lib.rs\")".to_owned(),
                    timeout: Some(Duration::from_secs(30)),
                }),
            },
        ),
        env_at(
            4,
            start_offset,
            SessionEvent::ProgramStart {
                call_id: outer.clone(),
                code: "await tools.shell.exec(command=\"echo hi\")\nawait tools.fs.edit(path=\"src/lib.rs\")".to_owned(),
                timeout: Duration::from_secs(30),
            },
        ),
        env_at(
            5,
            start_offset,
            SessionEvent::ToolCall {
                call_id: shell.clone(),
                turn_id: tid,
                step_id: step_id(),
                payload: ToolCallPayload::HostTool {
                    parent_call_id: outer.clone(),
                    call: HostToolCall::ShellExec(ShellExecArgs {
                        command: "echo hi".to_owned(),
                        cwd: None,
                        timeout_ms: Some(5_000),
                    }),
                },
            },
        ),
        env_at(
            6,
            start_offset,
            SessionEvent::ToolResult {
                call_id: shell,
                outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::ShellExec(
                    ShellExecOutput {
                        exit_code: Some(0),
                        stdout: "hi\n".to_owned(),
                        stderr: String::new(),
                        timed_out: false,
                    },
                ))),
                duration: Duration::from_millis(20),
            },
        ),
        env_at(
            7,
            start_offset,
            SessionEvent::ToolCall {
                call_id: edit.clone(),
                turn_id: tid,
                step_id: step_id(),
                payload: ToolCallPayload::HostTool {
                    parent_call_id: outer.clone(),
                    call: HostToolCall::FsEdit(FsEditArgs {
                        path: "src/lib.rs".to_owned(),
                        old_string: Some("old".to_owned()),
                        new_string: Some("new".to_owned()),
                        replace_all: None,
                        edits: None,
                        expected_sha256: None,
                    }),
                },
            },
        ),
        env_at(
            8,
            start_offset,
            SessionEvent::ToolResult {
                call_id: edit,
                outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsEdit(
                    FsEditOutput {
                        replacements: 1,
                        diff: "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n"
                            .to_owned(),
                        first_changed_line: Some(1),
                        sha256: Sha256Digest::from_bytes(b"dsh-edit"),
                    },
                ))),
                duration: Duration::from_millis(30),
            },
        ),
        env_at(
            9,
            start_offset,
            SessionEvent::ProgramEnd {
                call_id: outer.clone(),
                outcome: ProgramOutcome::Ok { value: None },
                duration: Duration::from_millis(120),
            },
        ),
        env_at(
            10,
            start_offset,
            SessionEvent::ToolResult {
                call_id: outer,
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                    text: "[block 0]".to_owned(),
                }),
                duration: Duration::from_millis(120),
            },
        ),
        env_at(
            11,
            start_offset,
            SessionEvent::BlockCompleted {
                block_id: BlockId::new(0),
                first_seq: Seq(3),
                last_seq: Seq(10),
                chars: 512,
                tool_results: 1,
                tools,
                preview: "run_code shell.exec fs.edit".to_owned(),
            },
        ),
        env_at(
            12,
            start_offset,
            SessionEvent::AssistantMessage {
                turn_id: tid,
                step_id: step_id(),
                content: vec![AssistantPart::Text {
                    text: "Final DSH answer.".to_owned(),
                }],
                provider_items: Vec::new(),
                finish_reason: None,
            },
        ),
        env_at(
            13,
            start_offset,
            SessionEvent::BlockCompleted {
                block_id: BlockId::new(1),
                first_seq: Seq(12),
                last_seq: Seq(12),
                chars: 17,
                tool_results: 0,
                tools: BTreeMap::new(),
                preview: "Final DSH answer.".to_owned(),
            },
        ),
        env_at(
            14,
            end_offset,
            SessionEvent::TurnEnd {
                turn_id: tid,
                reason: TurnEndReason::Complete,
            },
        ),
    ]
}

fn call_id(value: &str) -> CallId {
    CallId::try_new(value.to_owned()).unwrap()
}

fn tool_name(value: &str) -> ToolName {
    ToolName::try_new(value.to_owned()).unwrap()
}

fn app_with(session: SessionViewModel) -> AppViewModel {
    let mut app = AppViewModel::new();
    app.workspace = Some(workspace());
    app.top_bar = TopBarView {
        workspace: Some(workspace()),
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
    };
    app.upsert_session(session);
    app
}

fn collect_shape_text(shapes: &[egui::epaint::ClippedShape]) -> String {
    let mut out = String::new();
    for clipped in shapes {
        collect_one_shape(&clipped.shape, &mut out);
    }
    out
}

fn collect_one_rect(shape: &egui::epaint::Shape, out: &mut Vec<(Rect, egui::Color32)>) {
    match shape {
        egui::epaint::Shape::Rect(rect) => out.push((rect.rect, rect.fill)),
        egui::epaint::Shape::Vec(shapes) => {
            for shape in shapes {
                collect_one_rect(shape, out);
            }
        }
        _ => {}
    }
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

fn render_text_with_size(
    app: &AppViewModel,
    session_dir: Option<&Path>,
    raw: &[EventEnvelope],
    size: egui::Vec2,
) -> String {
    let ctx = egui::Context::default();
    crate::app::install_system_fonts(&ctx);
    let input = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), size)),
        ..Default::default()
    };
    let output = ctx.run_ui(input, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = show_timeline(ui, app, session_dir, raw);
        });
    });
    let text = collect_shape_text(&output.shapes);
    output.drop_without_applying_deltas();
    text
}

fn render_text(app: &AppViewModel, session_dir: Option<&Path>, raw: &[EventEnvelope]) -> String {
    render_text_with_size(app, session_dir, raw, vec2(1100.0, 2400.0))
}

fn render_scrolled_text_with_size(
    app: &AppViewModel,
    session_dir: Option<&Path>,
    raw: &[EventEnvelope],
    size: egui::Vec2,
    wheel_frames: usize,
) -> String {
    let ctx = egui::Context::default();
    crate::app::install_system_fonts(&ctx);
    let mut input = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), size)),
        ..Default::default()
    };
    let mut text = String::new();
    for frame in 0..=wheel_frames {
        if frame > 0 {
            input.events = vec![
                egui::Event::PointerMoved(pos2(size.x * 0.5, size.y * 0.5)),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: vec2(0.0, -400.0),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Unknown,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
        }
        let output = ctx.run_ui(input.clone(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_timeline(ui, app, session_dir, raw);
            });
        });
        text = collect_shape_text(&output.shapes);
        output.drop_without_applying_deltas();
    }
    text
}

fn user_message(seq: u64, content: Vec<UserContentPart>) -> EventEnvelope {
    env(
        seq,
        SessionEvent::UserMessage {
            turn_id: turn_id(),
            content,
        },
    )
}

fn sample_png() -> Vec<u8> {
    let image = image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]));
    let mut bytes = Vec::new();
    image::DynamicImage::ImageRgba8(image)
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .unwrap();
    bytes
}

#[test]
fn empty_session_shows_hint_without_placeholder_assistant() {
    let session = SessionViewModel::from_events(session_id(), workspace(), &[]);
    assert!(session.is_empty());
    let app = app_with(session);
    let text = render_text(&app, None, &[]);
    assert!(text.contains("No messages yet"), "{text}");
    assert!(!text.contains("Assistant"), "{text}");
}

#[test]
fn damaged_session_shows_filename_diagnostic_and_open_logs_action() {
    let session = SessionViewModel::from_events(session_id(), workspace(), &[]);
    let mut app = app_with(session);
    app.session_load_error = Some(SessionLoadError {
        session_id: Some(session_id()),
        filename: "events.jsonl".to_owned(),
        diagnostic: "line 3: malformed event envelope".to_owned(),
        repairable: false,
    });
    let text = render_text(&app, None, &[]);
    assert!(text.contains("Session could not be loaded"), "{text}");
    assert!(text.contains("events.jsonl"), "{text}");
    assert!(text.contains("malformed event envelope"), "{text}");
    assert!(text.contains("The log was not modified"), "{text}");

    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .allow_missing_glyphs()
        .build_ui_state(
            |ui, actions: &mut Vec<TimelineAction>| {
                actions.extend(show_timeline(ui, &app, None, &[]));
            },
            Vec::new(),
        );
    harness.run();
    harness.get_by_label("Open logs").click();
    harness.run();
    assert_eq!(harness.state(), &vec![TimelineAction::OpenLogs]);
}

#[test]
fn repairable_load_error_shows_repair_action_and_tail_explanation() {
    let session = SessionViewModel::from_events(session_id(), workspace(), &[]);
    let mut app = app_with(session);
    app.session_load_error = Some(SessionLoadError {
        session_id: Some(session_id()),
        filename: "events.jsonl".to_owned(),
        diagnostic: "malformed trailing line 3".to_owned(),
        repairable: true,
    });
    let text = render_text(&app, None, &[]);
    assert!(text.contains("events.jsonl.truncated"), "{text}");
    assert!(text.contains("only those trailing bytes"), "{text}");

    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .allow_missing_glyphs()
        .build_ui_state(
            |ui, actions: &mut Vec<TimelineAction>| {
                actions.extend(show_timeline(ui, &app, None, &[]));
            },
            Vec::new(),
        );
    harness.run();
    assert!(harness.query_by_label("Open logs").is_some());
    harness.get_by_label("Repair truncated log").click();
    harness.run();
    assert_eq!(harness.state(), &vec![TimelineAction::RepairTruncatedLog]);
}

#[test]
fn user_message_renders_markdown_and_bounded_thumbnail_with_safe_caption() {
    let dir = tempfile::tempdir().unwrap();
    let blobs = BlobStore::new(SessionDir::new(dir.path()));
    let stored = blobs.put_atomic(&sample_png()).unwrap();
    let present = stored.image_ref(Some("evil\u{202E}shot.png".to_owned()));
    let missing = ImageRef {
        sha256: Sha256Digest::from_bytes(b"missing-image"),
        media_type: ImageMediaType::Png,
        bytes: std::num::NonZeroU64::new(10).unwrap(),
        width: std::num::NonZeroU32::new(4).unwrap(),
        height: std::num::NonZeroU32::new(3).unwrap(),
        name: Some("gone.png".to_owned()),
    };
    let events = [user_message(
        0,
        vec![
            UserContentPart::Text {
                text: "# Hello **world**".to_owned(),
            },
            UserContentPart::Image(present),
            UserContentPart::Image(missing),
        ],
    )];
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let text = render_text(&app, Some(dir.path()), &events);
    assert!(text.contains("Hello"), "{text}");
    assert!(text.contains("world"), "{text}");
    assert!(text.contains("evil shot.png"), "{text}");
    assert!(!text.contains('\u{202E}'), "{text}");
    assert!(text.contains("2×2"), "{text}");
    assert!(text.contains("png"), "{text}");
    assert!(!text.contains('·'), "no middle dots in image meta: {text}");
    assert!(text.contains("Image unavailable"), "{text}");
    assert!(
        text.contains("image blob is missing from this session"),
        "{text}"
    );
    assert!(text.contains("gone.png"), "{text}");
}

#[test]
fn corrupt_and_symlink_blobs_show_placeholders() {
    let dir = tempfile::tempdir().unwrap();
    let blobs_dir = SessionDir::new(dir.path()).blobs_dir();
    std::fs::create_dir_all(&blobs_dir).unwrap();
    let corrupt_bytes = b"not an image";
    let corrupt_digest = Sha256Digest::from_bytes(corrupt_bytes);
    std::fs::write(
        SessionDir::new(dir.path()).blob_path(&corrupt_digest),
        corrupt_bytes,
    )
    .unwrap();
    let corrupt = ImageRef {
        sha256: corrupt_digest,
        media_type: ImageMediaType::Png,
        bytes: std::num::NonZeroU64::new(12).unwrap(),
        width: std::num::NonZeroU32::new(1).unwrap(),
        height: std::num::NonZeroU32::new(1).unwrap(),
        name: None,
    };
    let symlink_digest = Sha256Digest::from_bytes(b"symlink-target");
    let target = dir.path().join("outside.png");
    std::fs::write(&target, sample_png()).unwrap();
    std::os::unix::fs::symlink(
        &target,
        SessionDir::new(dir.path()).blob_path(&symlink_digest),
    )
    .unwrap();
    let symlink = ImageRef {
        sha256: symlink_digest,
        media_type: ImageMediaType::Png,
        bytes: std::num::NonZeroU64::new(70).unwrap(),
        width: std::num::NonZeroU32::new(2).unwrap(),
        height: std::num::NonZeroU32::new(2).unwrap(),
        name: Some("link.png".to_owned()),
    };
    let events = [user_message(
        0,
        vec![
            UserContentPart::Image(corrupt),
            UserContentPart::Image(symlink),
        ],
    )];
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let text = render_text(&app, Some(dir.path()), &events);
    assert!(text.contains("not a valid PNG/JPEG/WebP image"), "{text}");
    assert!(text.contains("image blob is not a regular file"), "{text}");
    assert!(text.contains("untitled image"), "{text}");
}

#[test]
fn assistant_message_renders_markdown_code_and_collapsed_reasoning() {
    let events = [env(
        0,
        SessionEvent::AssistantMessage {
            turn_id: turn_id(),
            step_id: step_id(),
            content: vec![
                AssistantPart::Reasoning {
                    text: "private chain of thought".to_owned(),
                },
                AssistantPart::Text {
                    text: "Final **answer**\n\n```rust\nfn main() {}\n```".to_owned(),
                },
            ],
            provider_items: Vec::new(),
            finish_reason: None,
        },
    )];
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let text = render_text(&app, None, &events);
    assert!(text.contains("Final"), "{text}");
    assert!(text.contains("answer"), "{text}");
    assert!(text.contains("fn main()"), "{text}");
    assert!(text.contains(">_ Thought"), "{text}");
    assert!(
        !text.contains("private chain of thought"),
        "reasoning stays hidden inside the collapsed activity cluster: {text}"
    );
    assert!(!text.contains("Think"), "{text}");
}

#[test]
fn streaming_assistant_mutates_only_the_active_row() {
    let events = [user_message(
        0,
        vec![UserContentPart::Text {
            text: "committed message".to_owned(),
        }],
    )];
    let mut session = SessionViewModel::from_events(session_id(), workspace(), &events);
    session.set_provisional_text("partial one");
    session.set_provisional_reasoning("live thought");
    let mut app = app_with(session);
    let first = render_text(&app, None, &events);
    assert!(first.contains("committed message"), "{first}");
    assert!(first.contains("partial one"), "{first}");
    assert!(first.contains("streaming…"), "{first}");
    assert!(first.contains("Think"), "{first}");
    assert!(
        !first.contains("Thinking"),
        "once answer text starts the reasoning settles to Think: {first}"
    );
    assert_eq!(
        first.matches("live thought").count(),
        1,
        "the active streaming reasoning stays collapsed once answer text starts: {first}"
    );
    app.active_session_mut()
        .unwrap()
        .set_provisional_text("partial two");
    let second = render_text(&app, None, &events);
    assert!(second.contains("committed message"), "{second}");
    assert!(second.contains("partial two"), "{second}");
    assert!(!second.contains("partial one"), "{second}");
}

#[test]
fn program_card_renders_source_outputs_duration_result_footer_and_nested_tools() {
    let outer = call_id("outer-1");
    let edit_call = HostToolCall::FsEdit(FsEditArgs {
        path: "src/lib.rs".to_owned(),
        old_string: Some("old".to_owned()),
        new_string: Some("new".to_owned()),
        replace_all: None,
        edits: None,
        expected_sha256: None,
    });
    let shell_call = HostToolCall::ShellExec(ShellExecArgs {
        command: "echo hi".to_owned(),
        cwd: None,
        timeout_ms: Some(5_000),
    });
    let mut tools = BTreeMap::new();
    tools.insert(tool_name("fs.edit"), 1);
    tools.insert(tool_name("shell.exec"), 1);
    let events = [
        env(
            0,
            SessionEvent::ToolCall {
                call_id: outer.clone(),
                turn_id: turn_id(),
                step_id: step_id(),
                payload: ToolCallPayload::RunCode(RunCodeArgs {
                    code: "print('hi')".to_owned(),
                    timeout: Some(Duration::from_secs(30)),
                }),
            },
        ),
        env(
            1,
            SessionEvent::ProgramStart {
                call_id: outer.clone(),
                code: "print('hi')".to_owned(),
                timeout: Duration::from_secs(30),
            },
        ),
        env(
            2,
            SessionEvent::ProgramOutput {
                call_id: outer.clone(),
                stream: OutputStream::Stdout,
                text: "hi\n".to_owned(),
            },
        ),
        env(
            3,
            SessionEvent::ProgramEnd {
                call_id: outer.clone(),
                outcome: ProgramOutcome::Ok {
                    value: Some(ProgramValue::Int(7)),
                },
                duration: Duration::from_millis(1_500),
            },
        ),
        env(
            4,
            SessionEvent::ToolCall {
                call_id: call_id("nested-1"),
                turn_id: turn_id(),
                step_id: step_id(),
                payload: ToolCallPayload::HostTool {
                    parent_call_id: outer.clone(),
                    call: edit_call,
                },
            },
        ),
        env(
            5,
            SessionEvent::ToolResult {
                call_id: call_id("nested-1"),
                outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsEdit(
                    FsEditOutput {
                        replacements: 1,
                        diff: "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n"
                            .to_owned(),
                        first_changed_line: Some(1),
                        sha256: Sha256Digest::from_bytes(b"edited"),
                    },
                ))),
                duration: Duration::from_millis(20),
            },
        ),
        env(
            6,
            SessionEvent::ToolCall {
                call_id: call_id("nested-2"),
                turn_id: turn_id(),
                step_id: step_id(),
                payload: ToolCallPayload::HostTool {
                    parent_call_id: outer.clone(),
                    call: shell_call,
                },
            },
        ),
        env(
            7,
            SessionEvent::ToolResult {
                call_id: call_id("nested-2"),
                outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::ShellExec(
                    ShellExecOutput {
                        exit_code: Some(0),
                        stdout: "hi\n".to_owned(),
                        stderr: String::new(),
                        timed_out: false,
                    },
                ))),
                duration: Duration::from_millis(30),
            },
        ),
        env(
            8,
            SessionEvent::ToolResult {
                call_id: outer,
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                    text: "[truncated: 4 lines / 400 bytes omitted]\n[block 0]".to_owned(),
                }),
                duration: Duration::from_millis(2_000),
            },
        ),
        env(
            9,
            SessionEvent::BlockCompleted {
                block_id: BlockId::new(0),
                first_seq: Seq(0),
                last_seq: Seq(9),
                chars: 1_000,
                tool_results: 1,
                tools,
                preview: "run_code".to_owned(),
            },
        ),
    ];
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let text = render_text(&app, None, &events);
    assert!(
        text.contains(">_ Ran commands, ran code, edited files, etc."),
        "program, nested tools, and edits fold into one quiet activity cluster: {text}"
    );
    assert!(
        !text.contains("prompt"),
        "nested prompt step stays hidden until the cluster is clicked: {text}"
    );
    assert!(
        !text.contains("print('hi')"),
        "program details stay hidden inside the collapsed cluster: {text}"
    );
    assert!(
        !text.contains("Arguments"),
        "nested tool details start collapsed: {text}"
    );
    assert!(
        !text.contains("Edited"),
        "file edit step stays hidden inside the collapsed cluster: {text}"
    );

    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .with_size(vec2(1100.0, 2400.0))
        .allow_missing_glyphs()
        .build_ui(|ui| {
            let _ = show_timeline(ui, &app, None, &events);
        });
    harness.run();
    harness.get_by_label_contains("Ran commands").hover();
    for _ in 0..4 {
        harness.step();
    }
    let hovered = collect_shape_text(&harness.output().shapes);
    assert!(
        hovered.lines().any(|line| line == "block 0"),
        "hovering the cluster exposes its block span right-aligned: {hovered}"
    );
    harness.get_by_label_contains("Ran commands").click();
    harness.run();
    let revealed = collect_shape_text(&harness.output().shapes);
    assert!(revealed.contains("prompt"), "{revealed}");
    assert!(revealed.contains("ok"), "{revealed}");
    assert!(revealed.contains("1.5 s"), "{revealed}");
    assert!(
        revealed.contains("2 tool calls (fs.edit ×1, shell.exec ×1)"),
        "{revealed}"
    );
    assert!(revealed.contains("Edited"), "{revealed}");
    assert!(revealed.contains("src/lib.rs"), "{revealed}");
    assert!(revealed.contains("+1 -1"), "{revealed}");
    assert!(
        !revealed.contains("print('hi')"),
        "run_code body stays collapsed until its row is clicked: {revealed}"
    );
    assert!(
        !revealed.contains("Arguments"),
        "nested tool details stay collapsed until opened: {revealed}"
    );

    harness.get_by_label_contains("prompt").click();
    harness.run();
    let expanded = collect_shape_text(&harness.output().shapes);
    assert!(expanded.contains("print('hi')"), "{expanded}");
    assert!(expanded.contains("[stdout]"), "{expanded}");
    assert!(expanded.contains("Result"), "{expanded}");
    assert!(expanded.contains('7'), "{expanded}");
    assert!(expanded.contains("[block 0]"), "{expanded}");
    assert!(expanded.contains("Edit file"), "{expanded}");
    assert!(expanded.contains("Run command"), "{expanded}");
    assert!(
        !expanded.contains("Arguments"),
        "nested tool details stay collapsed until opened: {expanded}"
    );
    harness.get_by_label_contains("Edit file").click();
    harness.run();
    let nested = collect_shape_text(&harness.output().shapes);
    assert!(nested.contains("Arguments"), "{nested}");
    assert!(nested.contains("-old"), "{nested}");
    assert!(nested.contains("+new"), "{nested}");
    harness.get_by_label_contains("Run command").click();
    harness.run();
    let shell = collect_shape_text(&harness.output().shapes);
    assert!(shell.contains("Command: echo hi"), "{shell}");
    assert!(shell.contains("Cwd: (workspace default)"), "{shell}");
    assert!(shell.contains("exit code 0"), "{shell}");
    assert!(shell.contains("timeout: no"), "{shell}");
}

#[test]
fn compaction_markers_and_raw_event_view_show_ranges_summaries_and_failures() {
    let committed = compaction_id(10);
    let failed = compaction_id(11);
    let unclosed = compaction_id(12);
    let events = [
        env(
            0,
            SessionEvent::CompactionStart {
                compaction_id: committed,
                trigger: CompactionTrigger::ManualComplete,
            },
        ),
        env(
            1,
            SessionEvent::CompactionPrune {
                compaction_id: committed,
                target_seq: Seq(0),
                action: PruneAction::ToolResultsDropped {
                    block_id: BlockId::new(0),
                    replacement_text: "[tool results dropped for b0]".to_owned(),
                },
            },
        ),
        env(
            2,
            SessionEvent::CompactionSummary {
                compaction_id: committed,
                block_range: BlockRange::new(BlockId::new(0), BlockId::new(1)).unwrap(),
                anchor_seq: Seq(2),
                shadowed_seqs: vec![Seq(0), Seq(1)],
                text: "summary text body".to_owned(),
                chars: 17,
                chars_freed: Some(420),
                model: Some(ModelId::try_new("gpt-5.2".to_owned()).unwrap()),
            },
        ),
        env(
            3,
            SessionEvent::CompactionEnd {
                compaction_id: committed,
                status: CompactionStatus::Ok,
            },
        ),
        env(
            4,
            SessionEvent::CompactionStart {
                compaction_id: failed,
                trigger: CompactionTrigger::Threshold,
            },
        ),
        env(
            5,
            SessionEvent::CompactionEnd {
                compaction_id: failed,
                status: CompactionStatus::Failed {
                    error: "summary too large".to_owned(),
                },
            },
        ),
        env(
            6,
            SessionEvent::CompactionStart {
                compaction_id: unclosed,
                trigger: CompactionTrigger::Overflow,
            },
        ),
    ];
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let collapsed = render_text(&app, None, &events);
    assert!(
        collapsed.contains("Compactionmanual completecommittedseq 0–3")
            || (collapsed.contains("Compaction")
                && collapsed.contains("manual complete")
                && collapsed.contains("committed")
                && collapsed.contains("seq 0–3")),
        "{collapsed}"
    );
    assert!(
        collapsed.contains("threshold")
            && collapsed.contains("failed")
            && collapsed.contains("seq 4–5"),
        "{collapsed}"
    );
    assert!(
        collapsed.contains("overflow")
            && collapsed.contains("unclosed (interrupted)")
            && collapsed.contains("seq 6–?"),
        "{collapsed}"
    );

    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .allow_missing_glyphs()
        .build_ui(|ui| {
            let _ = show_timeline(ui, &app, None, &events);
        });
    harness.run();
    harness.get_by_label_contains("manual complete").click();
    harness.run();
    let expanded = collect_shape_text(&harness.output().shapes);
    assert!(expanded.contains("[summary block 0–1]"), "{expanded}");
    assert!(expanded.contains("blocks 0–1"), "{expanded}");
    assert!(expanded.contains("17 chars"), "{expanded}");
    assert!(expanded.contains("freed 420 chars"), "{expanded}");
    assert!(expanded.contains("model: gpt-5.2"), "{expanded}");
    assert!(expanded.contains("summary text body"), "{expanded}");
    assert!(
        expanded.contains("[tool results dropped for b0]"),
        "{expanded}"
    );
    harness.get_by_label_contains("threshold").click();
    harness.run();
    let expanded_failed = collect_shape_text(&harness.output().shapes);
    assert!(
        expanded_failed.contains("Failure: summary too large"),
        "{expanded_failed}"
    );

    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let raw = session.raw_events();
    let ctx = egui::Context::default();
    crate::app::install_system_fonts(&ctx);
    let input = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1100.0, 900.0))),
        ..Default::default()
    };
    let output = ctx.run_ui(input, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            show_raw_events(ui, raw, &session.projection);
        });
    });
    let raw_text = collect_shape_text(&output.shapes);
    output.drop_without_applying_deltas();
    assert!(raw_text.contains("Raw events (read-only)"), "{raw_text}");
    assert!(raw_text.contains("7 events"), "{raw_text}");
    assert!(raw_text.contains("shadowed"), "{raw_text}");
    assert!(raw_text.contains("failed compaction"), "{raw_text}");
    assert!(raw_text.contains("unclosed compaction"), "{raw_text}");
}

#[test]
fn retry_failure_diagnostics_reminder_and_interrupted_render_sanitized_entries() {
    let summary = ProviderErrorSummary {
        kind: ProviderErrorKind::RateLimit { retry_after: None },
        message: "slow down".to_owned(),
        status_code: Some(429),
        provider_request_id: Some("req-1".to_owned()),
    };
    let approval_id =
        harutal_core::ids::ApprovalId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 5, 0));
    let events = [
        env(
            0,
            SessionEvent::RequestRetry {
                request_id: request_id(),
                attempt: NonZeroU32::new(2).unwrap(),
                max_attempts: NonZeroU32::new(3).unwrap(),
                delay: Duration::from_secs(4),
                error: summary.clone(),
            },
        ),
        env(
            1,
            SessionEvent::RequestFailed {
                request_id: request_id(),
                turn_id: turn_id(),
                step_id: step_id(),
                attempts: NonZeroU32::new(3).unwrap(),
                error: summary,
            },
        ),
        env(
            2,
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::ContextWindowBelowBaseline {
                    context_window: 500_000,
                    baseline: 1_000_000,
                },
            )),
        ),
        env(
            3,
            SessionEvent::Diagnostic(SessionDiagnostic::Error(DiagnosticError::Runtime {
                message: "worker crashed".to_owned(),
            })),
        ),
        env(
            4,
            SessionEvent::CompactionReminder {
                tier: ReminderTier::Soft,
                message: "reminder".to_owned(),
                input_tokens: 400_000,
                effective_input_tokens: 869_952,
                images: ImageAggregate::default(),
                compactable: CompactableAggregate::default(),
                summaries: SummaryAggregate::default(),
                memory: None,
            },
        ),
        env(
            5,
            SessionEvent::RuntimeReset {
                reason: ResetReason::AppRestart,
            },
        ),
        env(
            6,
            SessionEvent::ApprovalRequested {
                approval_id,
                call_id: call_id("nested-approval"),
                call: HostToolCall::ShellExec(ShellExecArgs {
                    command: "rm -rf build".to_owned(),
                    cwd: None,
                    timeout_ms: None,
                }),
                grant_key: harutal_core::policy::SessionGrantKey::shell_exec(
                    "rm -rf build",
                    "/workspace/demo",
                ),
                reason: Some("deletes build output".to_owned()),
            },
        ),
        env(
            7,
            SessionEvent::ApprovalDecided {
                approval_id,
                decision: ApprovalDecision::Once,
                decided_by: ApprovalActor::User,
            },
        ),
        env(
            8,
            SessionEvent::TurnEnd {
                turn_id: turn_id(),
                reason: TurnEndReason::Interrupted,
            },
        ),
    ];
    let mut session = SessionViewModel::from_events(session_id(), workspace(), &events);
    session.interrupted = true;
    let app = app_with(session);
    let text = render_text(&app, None, &events);
    assert!(text.contains("Retrying request (2/3) in 4s"), "{text}");
    assert!(text.contains("rate_limit: slow down"), "{text}");
    assert!(text.contains("Request failed after 3 attempts"), "{text}");
    assert!(text.contains("Send your message again to retry"), "{text}");
    assert!(text.contains("There is no Resume button in v1"), "{text}");
    assert!(
        text.contains("Context window 500000 is below the 1000000-token baseline"),
        "{text}"
    );
    assert!(text.contains("Runtime: worker crashed"), "{text}");
    assert!(text.contains("Context reminder"), "{text}");
    assert!(text.contains("soft"), "{text}");
    assert!(text.contains("Runtime reset"), "{text}");
    assert!(text.contains("Approval"), "{text}");
    assert!(text.contains("shell.exec"), "{text}");
    assert!(text.contains("allowed once (user)"), "{text}");
    assert!(text.contains("Stream interrupted"), "{text}");
}

#[test]
fn instructions_notice_names_loaded_files() {
    let events = [env(
        0,
        SessionEvent::InstructionsSnapshot {
            sha256: Sha256Digest::from_bytes(b"instructions"),
            files: vec![
                PathBuf::from("/workspace/demo/AGENTS.md"),
                PathBuf::from("/workspace/demo/AGENTS.local.md"),
            ],
            text: "# Rules".to_owned(),
        },
    )];
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let text = render_text(&app, None, &events);
    assert!(text.contains("Project instructions"), "{text}");
    assert!(
        text.contains("Loaded: /workspace/demo/AGENTS.md, /workspace/demo/AGENTS.local.md"),
        "{text}"
    );
    assert!(text.contains("Show instructions"), "{text}");
}

fn render_frames_with(
    app: &AppViewModel,
    session_dir: Option<&Path>,
    raw: &[EventEnvelope],
    size: egui::Vec2,
    frames: usize,
    events: impl Fn(usize) -> Vec<egui::Event>,
) -> String {
    let ctx = egui::Context::default();
    crate::app::install_system_fonts(&ctx);
    let mut text = String::new();
    for frame in 0..frames {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), size)),
            events: events(frame),
            ..Default::default()
        };
        let output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_timeline(ui, app, session_dir, raw);
            });
        });
        text = collect_shape_text(&output.shapes);
        output.drop_without_applying_deltas();
    }
    text
}

fn wheel_up() -> egui::Event {
    egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: vec2(0.0, 400.0),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
        modifiers: egui::Modifiers::NONE,
    }
}

fn many_messages(count: u64) -> (Vec<EventEnvelope>, AppViewModel) {
    let events: Vec<EventEnvelope> = (0..count)
        .map(|index| {
            user_message(
                index,
                vec![UserContentPart::Text {
                    text: format!("message {index}"),
                }],
            )
        })
        .collect();
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    (events, app)
}

#[test]
fn long_session_minimap_maps_all_turns_and_jumps_to_turn_one() {
    const TURNS: u64 = 12;
    const ASSISTANT_STEPS_PER_TURN: u64 = 25;
    let mut events = Vec::new();
    let mut seq = 0u64;
    for turn in 0..TURNS {
        events.push(user_message(
            seq,
            vec![UserContentPart::Text {
                text: format!("turn {turn} prompt"),
            }],
        ));
        seq += 1;
        for step in 0..ASSISTANT_STEPS_PER_TURN {
            events.push(env(
                seq,
                SessionEvent::AssistantMessage {
                    turn_id: turn_id(),
                    step_id: step_id(),
                    content: vec![AssistantPart::Text {
                        text: format!("turn {turn} assistant step {step}"),
                    }],
                    provider_items: Vec::new(),
                    finish_reason: None,
                },
            ));
            seq += 1;
        }
    }
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let session = app.active_session().expect("session");
    let rows = build_rows(&app, session);
    assert!(
        rows.len() >= 300,
        "fixture must exceed 300 rows: {}",
        rows.len()
    );
    let row_tops: Vec<f32> = (0..rows.len()).map(|index| index as f32 * 80.0).collect();
    let total = rows.len() as f32 * 80.0;
    let markers = turn_markers(session, &rows, &row_tops, total);
    assert_eq!(
        markers.len(),
        TURNS as usize,
        "every user turn in the long session maps to a minimap marker"
    );
    assert_eq!(markers[0].2, "turn 0 prompt");
    assert_eq!(markers[TURNS as usize - 1].2, "turn 11 prompt");
    for pair in markers.windows(2) {
        assert!(
            pair[0].1 < pair[1].1,
            "minimap markers stay proportionally ordered: {markers:?}"
        );
    }
    assert!(markers.iter().all(|(_, y, _)| (0.0..=1.0).contains(y)));

    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .with_size(vec2(900.0, 400.0))
        .allow_missing_glyphs()
        .build_ui(|ui| {
            let _ = show_timeline(ui, &app, None, &events);
        });
    harness.run();
    let initial = collect_shape_text(&harness.output().shapes);
    assert!(
        !initial.contains("Load earlier messages"),
        "long sessions no longer slice the timeline behind a manual load button: {initial}"
    );
    assert!(initial.contains("turn 11 assistant step 24"), "{initial}");

    let rail = harness.get_by_label("Session minimap").rect();
    let metrics = MinimapMetrics::for_viewport(rail.height(), 13.0);
    let latest_y = rail.bottom() - metrics.teardrop_radius * 2.1 - 2.0 * metrics.scale;
    let latest_rect_top = latest_y - metrics.teardrop_radius * 1.6;
    let track_top = rail.top() + metrics.max_pill_height * 0.5 + 2.0;
    let track_bottom =
        (latest_rect_top - metrics.max_pill_height * 0.5 - 4.0 * metrics.scale).max(track_top);
    let turn_one_y = track_top + markers[0].1 * (track_bottom - track_top);
    let point = pos2(rail.center().x, turn_one_y);

    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(point));
    harness.step();
    harness.step();
    let hovered = collect_shape_text(&harness.output().shapes);
    assert!(
        hovered.contains("Turn 1") && hovered.contains("turn 0 prompt"),
        "hovering the Turn 1 marker shows its user-message preview: {hovered}"
    );

    harness.input_mut().events.push(egui::Event::PointerButton {
        pos: point,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    harness.step();
    harness.input_mut().events.push(egui::Event::PointerButton {
        pos: point,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    for _ in 0..20 {
        harness.step();
    }
    let jumped = collect_shape_text(&harness.output().shapes);
    assert!(
        jumped.contains("turn 0 prompt"),
        "clicking Turn 1 jumps to the top of a 300+ row session: {jumped}"
    );
    assert!(
        !jumped.contains("turn 11 assistant step 24"),
        "the Turn 1 jump leaves the newest rows behind: {jumped}"
    );
}

#[test]
fn timeline_loads_progressively_from_the_newest_rows() {
    let (events, app) = many_messages(60);
    let text = render_text_with_size(&app, None, &events, vec2(900.0, 400.0));
    assert!(text.contains("message 59"), "{text}");
    assert!(
        !text.contains("message 0"),
        "older history starts unloaded: {text}"
    );
}

#[test]
fn scrolling_up_loads_earlier_rows() {
    let (events, app) = many_messages(60);
    let text = render_frames_with(&app, None, &events, vec2(900.0, 400.0), 40, |_| {
        vec![egui::Event::PointerMoved(pos2(450.0, 200.0)), wheel_up()]
    });
    let rendered: Vec<usize> = text
        .lines()
        .filter_map(|line| line.strip_prefix("message "))
        .filter_map(|index| index.parse::<usize>().ok())
        .collect();
    assert!(
        rendered.contains(&0),
        "scrolling up loads and reaches the first message: {rendered:?}"
    );
}

#[test]
fn scrolling_up_through_unmeasured_variable_height_rows_does_not_jitter() {
    // Alternate short 1-line rows and tall 14-line Markdown rows so unmeasured rows above
    // the viewport have large height deltas (`> 180 px`) when first measured.
    let mut events = Vec::new();
    for index in 0..60_u64 {
        let text = if index.is_multiple_of(3) {
            let mut body = format!("anchor-row-{index:02}\n\n");
            for line in 0..14 {
                body.push_str(&format!(
                        "- Detailed verification bullet {line} for turn {index} ensuring large row height.\n"
                    ));
            }
            body
        } else {
            format!("anchor-row-{index:02}")
        };
        events.push(user_message(index, vec![UserContentPart::Text { text }]));
    }
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);

    let ctx = egui::Context::default();
    crate::app::install_system_fonts(&ctx);
    let size = vec2(900.0, 500.0);

    let anchor_positions = |shapes: &[egui::epaint::ClippedShape]| -> BTreeMap<usize, f32> {
        let mut map = BTreeMap::new();
        for clipped in shapes {
            if let egui::Shape::Text(text_shape) = &clipped.shape {
                let s = text_shape.galley.text();
                if let Some(rest) = s.strip_prefix("anchor-row-")
                    && let Some(num) = rest.get(..2).and_then(|d| d.parse::<usize>().ok())
                {
                    map.entry(num).or_insert(text_shape.pos.y);
                }
            }
        }
        map
    };

    // Settle at bottom first.
    let mut prev_pos = BTreeMap::new();
    for _ in 0..3 {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), size)),
            ..Default::default()
        };
        let out = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_timeline(ui, &app, None, &events);
            });
        });
        prev_pos = anchor_positions(&out.shapes);
        out.drop_without_applying_deltas();
    }

    // Scroll up 35 times with 120 px ticks; every shared visible anchor must move smoothly
    // downward on screen (never jumping upward/backward or teleporting by uncompensated deltas).
    let wheel_tick = 120.0_f32;
    for step in 0..35 {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), size)),
            events: vec![
                egui::Event::PointerMoved(pos2(450.0, 250.0)),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: vec2(0.0, wheel_tick),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Unknown,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        };
        let out = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_timeline(ui, &app, None, &events);
            });
        });
        let curr_pos = anchor_positions(&out.shapes);
        for (row_idx, &prev_y) in &prev_pos {
            if let Some(&curr_y) = curr_pos.get(row_idx)
                && prev_y >= 20.0
                && prev_y <= size.y - 20.0
            {
                let dy = curr_y - prev_y;
                assert!(
                    dy >= -2.0 && dy <= wheel_tick + 8.0,
                    "step {step} row {row_idx} jittered on upward scroll: prev_y={prev_y:.1}, curr_y={curr_y:.1}, dy={dy:.1}"
                );
            }
        }
        prev_pos = curr_pos;
        out.drop_without_applying_deltas();
    }
}

#[test]
fn turn_minimap_markers_cover_every_user_message() {
    let (events, app) = many_messages(12);
    let session = app.active_session().expect("session");
    let rows = build_rows(&app, session);
    let row_tops: Vec<f32> = (0..rows.len()).map(|index| index as f32 * 100.0).collect();
    let total = rows.len() as f32 * 100.0;
    let markers = turn_markers(session, &rows, &row_tops, total);
    assert_eq!(markers.len(), 12, "one marker per user message");
    assert_eq!(markers[0].2, "message 0");
    assert_eq!(markers[11].2, "message 11");
    for pair in markers.windows(2) {
        assert!(pair[0].1 < pair[1].1, "markers are ordered top to bottom");
    }
    assert!(markers.iter().all(|(_, y, _)| (0.0..=1.0).contains(y)));
    let _ = (events, &app);
}

#[test]
fn turn_minimap_click_jumps_to_an_earlier_turn() {
    let (events, app) = many_messages(60);
    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .with_size(vec2(900.0, 400.0))
        .allow_missing_glyphs()
        .build_ui(|ui| {
            let _ = show_timeline(ui, &app, None, &events);
        });
    harness.run();
    let at_bottom = collect_shape_text(&harness.output().shapes);
    assert!(at_bottom.contains("message 59"), "{at_bottom}");
    let point = pos2(8.0, 45.0);
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(point));
    harness.input_mut().events.push(egui::Event::PointerButton {
        pos: point,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    harness.step();
    harness.input_mut().events.push(egui::Event::PointerButton {
        pos: point,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    for _ in 0..20 {
        harness.step();
    }
    let jumped = collect_shape_text(&harness.output().shapes);
    let rendered: Vec<usize> = jumped
        .lines()
        .filter_map(|line| line.strip_prefix("message "))
        .filter_map(|index| index.parse::<usize>().ok())
        .collect();
    assert!(
        rendered.iter().any(|index| *index <= 5),
        "clicking the top minimap marker jumps to an early turn: {rendered:?}"
    );
}

#[test]
fn turn_minimap_bottom_bar_jumps_to_the_latest_message() {
    let (events, app) = many_messages(60);
    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .with_size(vec2(900.0, 400.0))
        .allow_missing_glyphs()
        .build_ui(|ui| {
            let _ = show_timeline(ui, &app, None, &events);
        });
    harness.run();
    let click = |harness: &mut Harness<'_, ()>, point: egui::Pos2| {
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(point));
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: point,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        harness.step();
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: point,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        // The jump settles the scroll area over several frames.
        for _ in 0..20 {
            harness.step();
        }
    };
    click(&mut harness, pos2(8.0, 45.0));
    let early = collect_shape_text(&harness.output().shapes);
    assert!(
        !early.contains("message 59"),
        "the early jump leaves the newest rows: {early}"
    );
    click(&mut harness, pos2(8.0, 394.0));
    let latest = collect_shape_text(&harness.output().shapes);
    assert!(
        latest.contains("message 59"),
        "the bottom minimap bar jumps to the latest message: {latest}"
    );
}

#[test]
fn expanding_a_row_while_following_keeps_the_view_stable() {
    let mut events: Vec<EventEnvelope> = (0..6)
        .map(|index| {
            user_message(
                index,
                vec![UserContentPart::Text {
                    text: format!("message {index}"),
                }],
            )
        })
        .collect();
    let reasoning = (0..40)
        .map(|line| format!("reasoning line {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    events.push(env(
        6,
        SessionEvent::AssistantMessage {
            turn_id: turn_id(),
            step_id: step_id(),
            content: vec![
                AssistantPart::Reasoning { text: reasoning },
                AssistantPart::Text {
                    text: "final answer".to_owned(),
                },
            ],
            provider_items: Vec::new(),
            finish_reason: None,
        },
    ));
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .with_size(vec2(900.0, 300.0))
        .allow_missing_glyphs()
        .build_ui(|ui| {
            let _ = show_timeline(ui, &app, None, &events);
        });
    harness.run();
    let before = collect_shape_text(&harness.output().shapes);
    let first_before = before
        .lines()
        .find(|line| line.starts_with("message "))
        .map(str::to_owned);
    assert!(
        first_before.is_some(),
        "the timeline shows the newest rows at the bottom: {before}"
    );
    harness.get_by_label_contains("Thought").click();
    for _ in 0..10 {
        harness.step();
    }
    let after = collect_shape_text(&harness.output().shapes);
    assert!(
        after.contains("Think"),
        "clicking the cluster reveals its nested Think step: {after}"
    );
    let first_after = after
        .lines()
        .find(|line| line.starts_with("message "))
        .map(str::to_owned);
    assert_eq!(
        first_before, first_after,
        "expanding keeps the clicked row in place and pushes the rest down: {after}"
    );
    harness.get_by_label_contains("Think").click();
    for _ in 0..10 {
        harness.step();
    }
    let expanded = collect_shape_text(&harness.output().shapes);
    assert!(
        expanded.contains("reasoning line 0"),
        "clicking the nested Think step reveals its reasoning body: {expanded}"
    );
    // The expanded body sits below the header, so scrolling down reveals it.
    for _ in 0..20 {
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(pos2(450.0, 150.0)));
        harness.input_mut().events.push(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: vec2(0.0, -400.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: egui::Modifiers::NONE,
        });
        harness.step();
    }
    let scrolled = collect_shape_text(&harness.output().shapes);
    assert!(
        scrolled.contains("reasoning line 39"),
        "the expanded reasoning body is below the header: {scrolled}"
    );
}

#[test]
fn streaming_reasoning_stays_collapsed_with_live_tail_preview() {
    assert_eq!(
        latest_line_tail_preview("first\n  alpha   beta  \n\n", 20),
        "alpha beta"
    );
    assert_eq!(latest_line_tail_preview("abcdef", 4), "…cdef");
    let long_tail = format!("{}   TAIL-MARKER", "segment ".repeat(30));
    let reasoning = format!("first hidden line\n{long_tail}\n\n");
    let expected = latest_line_tail_preview(&long_tail, 120);
    assert!(
        expected.starts_with('…'),
        "a clipped live tail starts with a leading ellipsis: {expected}"
    );
    let events = [user_message(
        0,
        vec![UserContentPart::Text {
            text: "prompt".to_owned(),
        }],
    )];
    let mut session = SessionViewModel::from_events(session_id(), workspace(), &events);
    session.set_provisional_reasoning(reasoning);
    let app = app_with(session);
    let text = render_text(&app, None, &events);
    assert!(text.contains("Thinking"), "{text}");
    assert!(
        text.contains(&expected),
        "live streaming reasoning shows the tail of the latest non-blank line: {text}"
    );
    assert!(
        !text.contains("first hidden line"),
        "live streaming reasoning stays collapsed by default: {text}"
    );
}

#[test]
fn reasoning_settles_to_think_without_auto_open_or_close() {
    let tid = turn_id();
    let base_events = [
        env(0, SessionEvent::TurnStart { turn_id: tid }),
        env(
            1,
            SessionEvent::UserMessage {
                turn_id: tid,
                content: vec![UserContentPart::Text {
                    text: "prompt".to_owned(),
                }],
            },
        ),
    ];
    let reasoning = "first line of thought\nsecond line hidden\n\n".to_owned();
    let sid = session_id();
    let mut session = SessionViewModel::from_events(sid, workspace(), &base_events);
    session.set_provisional_reasoning(reasoning.clone());
    let app = std::cell::RefCell::new(app_with(session));
    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .with_size(vec2(900.0, 800.0))
        .allow_missing_glyphs()
        .build_ui(|ui| {
            let app = app.borrow();
            let _ = show_timeline(ui, &app, None, &[]);
        });
    harness.run();
    let live = collect_shape_text(&harness.output().shapes);
    assert!(live.contains("Thinking"), "{live}");
    assert!(live.contains("second line hidden"), "{live}");
    assert!(
        !live.contains("first line of thought"),
        "live streaming reasoning starts collapsed: {live}"
    );

    app.borrow_mut()
        .active_session_mut()
        .unwrap()
        .set_provisional_text("partial answer");
    for _ in 0..3 {
        harness.step();
    }
    let settled = collect_shape_text(&harness.output().shapes);
    assert!(settled.contains("Think"), "{settled}");
    assert!(!settled.contains("Thinking"), "{settled}");
    assert!(
        settled.contains("first line of thought"),
        "settled reasoning previews the first non-blank line: {settled}"
    );
    assert!(
        !settled.contains("second line hidden"),
        "settling does not auto-open the reasoning body: {settled}"
    );
    assert!(settled.contains("partial answer"), "{settled}");

    let program_call = call_id("step-2");
    let committed_events = [
        env(0, SessionEvent::TurnStart { turn_id: tid }),
        env(
            1,
            SessionEvent::UserMessage {
                turn_id: tid,
                content: vec![UserContentPart::Text {
                    text: "prompt".to_owned(),
                }],
            },
        ),
        env(
            2,
            SessionEvent::AssistantMessage {
                turn_id: tid,
                step_id: step_id(),
                content: vec![
                    AssistantPart::Reasoning {
                        text: reasoning.clone(),
                    },
                    AssistantPart::Text {
                        text: "final answer".to_owned(),
                    },
                ],
                provider_items: Vec::new(),
                finish_reason: None,
            },
        ),
        env(
            3,
            SessionEvent::ToolCall {
                call_id: program_call.clone(),
                turn_id: tid,
                step_id: step_id(),
                payload: ToolCallPayload::RunCode(RunCodeArgs {
                    code: "print('next step')".to_owned(),
                    timeout: Some(Duration::from_secs(30)),
                }),
            },
        ),
        env(
            4,
            SessionEvent::ProgramStart {
                call_id: program_call,
                code: "print('next step')".to_owned(),
                timeout: Duration::from_secs(30),
            },
        ),
    ];
    let committed = SessionViewModel::from_events(sid, workspace(), &committed_events);
    app.borrow_mut().upsert_session(committed);
    for _ in 0..4 {
        harness.step();
    }
    let text = collect_shape_text(&harness.output().shapes);
    assert!(text.contains("Think"), "{text}");
    assert!(!text.contains("Thinking"), "{text}");
    assert!(text.contains("first line of thought"), "{text}");
    assert!(text.contains("final answer"), "{text}");
    assert!(
        text.contains("Running prompt"),
        "the next running step is a quiet >_ Running row: {text}"
    );
    assert!(
        !text.contains("second line hidden"),
        "committing does not auto-open the reasoning body: {text}"
    );
}

#[test]
fn manually_expanded_streaming_reasoning_stays_open_across_commit_and_next_step() {
    let tid = turn_id();
    let base_events = [
        env(0, SessionEvent::TurnStart { turn_id: tid }),
        env(
            1,
            SessionEvent::UserMessage {
                turn_id: tid,
                content: vec![UserContentPart::Text {
                    text: "prompt".to_owned(),
                }],
            },
        ),
    ];
    let reasoning = "streaming hidden body line\nstreaming tail marker".to_owned();
    let sid = session_id();
    let mut session = SessionViewModel::from_events(sid, workspace(), &base_events);
    session.set_provisional_reasoning(reasoning.clone());
    let app = std::cell::RefCell::new(app_with(session));
    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .with_size(vec2(900.0, 800.0))
        .allow_missing_glyphs()
        .build_ui(|ui| {
            let app = app.borrow();
            let _ = show_timeline(ui, &app, None, &[]);
        });
    harness.run();
    let collapsed = collect_shape_text(&harness.output().shapes);
    assert!(collapsed.contains("Thinking"), "{collapsed}");
    assert!(
        !collapsed.contains("streaming hidden body line"),
        "streaming reasoning starts collapsed: {collapsed}"
    );

    harness.get_by_label_contains("Thinking").click();
    for _ in 0..5 {
        harness.step();
    }
    let expanded = collect_shape_text(&harness.output().shapes);
    assert!(
        expanded.contains("streaming hidden body line"),
        "clicking the reasoning header expands its body: {expanded}"
    );

    let program_call = call_id("step-2");
    let committed_events = [
        env(0, SessionEvent::TurnStart { turn_id: tid }),
        env(
            1,
            SessionEvent::UserMessage {
                turn_id: tid,
                content: vec![UserContentPart::Text {
                    text: "prompt".to_owned(),
                }],
            },
        ),
        env(
            2,
            SessionEvent::AssistantMessage {
                turn_id: tid,
                step_id: step_id(),
                content: vec![AssistantPart::Reasoning {
                    text: reasoning.clone(),
                }],
                provider_items: Vec::new(),
                finish_reason: None,
            },
        ),
        env(
            3,
            SessionEvent::ToolCall {
                call_id: program_call.clone(),
                turn_id: tid,
                step_id: step_id(),
                payload: ToolCallPayload::RunCode(RunCodeArgs {
                    code: "print('next step')".to_owned(),
                    timeout: Some(Duration::from_secs(30)),
                }),
            },
        ),
        env(
            4,
            SessionEvent::ProgramStart {
                call_id: program_call,
                code: "print('next step')".to_owned(),
                timeout: Duration::from_secs(30),
            },
        ),
    ];
    let committed = SessionViewModel::from_events(sid, workspace(), &committed_events);
    app.borrow_mut().upsert_session(committed);
    for _ in 0..5 {
        harness.step();
    }
    let committed_text = collect_shape_text(&harness.output().shapes);
    assert!(
        committed_text.contains("streaming hidden body line"),
        "the expanded streaming reasoning stays open after it commits: {committed_text}"
    );
    assert!(
        committed_text.contains("Running prompt"),
        "the next step's running run_code row is present: {committed_text}"
    );

    app.borrow_mut()
        .active_session_mut()
        .unwrap()
        .set_provisional_reasoning("next hidden body line\nnext tail marker");
    for _ in 0..5 {
        harness.step();
    }
    let next = collect_shape_text(&harness.output().shapes);
    assert!(next.contains("Thinking"), "{next}");
    assert!(
        next.contains("next tail marker"),
        "the next step streams its own live tail preview: {next}"
    );
    assert!(
        !next.contains("next hidden body line"),
        "the next step's streaming reasoning starts collapsed: {next}"
    );
    assert!(
        next.contains("streaming hidden body line"),
        "the committed reasoning stays expanded while the next step streams: {next}"
    );
}

#[test]
fn details_start_collapsed_when_not_following_live_output() {
    let events = [env(
        0,
        SessionEvent::AssistantMessage {
            turn_id: turn_id(),
            step_id: step_id(),
            content: vec![AssistantPart::Reasoning {
                text: "settled thought".to_owned(),
            }],
            provider_items: Vec::new(),
            finish_reason: None,
        },
    )];
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let text = render_text(&app, None, &events);
    assert!(text.contains(">_ Thought"), "{text}");
    assert!(
        !text.contains("settled thought"),
        "committed reasoning stays hidden inside the collapsed cluster: {text}"
    );
}

#[test]
fn scrolled_timeline_renders_multiple_visible_rows() {
    let events: Vec<EventEnvelope> = (0..60)
        .map(|index| {
            user_message(
                index,
                vec![UserContentPart::Text {
                    text: format!("message {index}"),
                }],
            )
        })
        .collect();
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let text = render_scrolled_text_with_size(&app, None, &events, vec2(900.0, 400.0), 8);
    let rendered: Vec<usize> = text
        .lines()
        .filter_map(|line| line.strip_prefix("message "))
        .filter_map(|index| index.parse::<usize>().ok())
        .collect();
    assert!(
        !rendered.contains(&0),
        "timeline should have scrolled away from the first message: {rendered:?}"
    );
    assert!(
        rendered.len() >= 2,
        "scrolled timeline should render multiple visible rows, not only the first: {rendered:?}"
    );
}

fn two_block_events() -> Vec<EventEnvelope> {
    let block = |seq: u64, block_id: u64, first: u64, last: u64, preview: &str| {
        env(
            seq,
            SessionEvent::BlockCompleted {
                block_id: BlockId::new(block_id),
                first_seq: Seq(first),
                last_seq: Seq(last),
                chars: 100,
                tool_results: 0,
                tools: BTreeMap::new(),
                preview: preview.to_owned(),
            },
        )
    };
    vec![
        user_message(
            0,
            vec![UserContentPart::Text {
                text: "first prompt".to_owned(),
            }],
        ),
        env(
            1,
            SessionEvent::AssistantMessage {
                turn_id: turn_id(),
                step_id: step_id(),
                content: vec![AssistantPart::Text {
                    text: "first answer".to_owned(),
                }],
                provider_items: Vec::new(),
                finish_reason: None,
            },
        ),
        block(2, 0, 1, 1, "first answer"),
        user_message(
            3,
            vec![UserContentPart::Text {
                text: "second prompt".to_owned(),
            }],
        ),
        env(
            4,
            SessionEvent::AssistantMessage {
                turn_id: turn_id(),
                step_id: step_id(),
                content: vec![AssistantPart::Text {
                    text: "second answer".to_owned(),
                }],
                provider_items: Vec::new(),
                finish_reason: None,
            },
        ),
        block(5, 1, 4, 4, "second answer"),
    ]
}

#[test]
fn row_block_maps_messages_to_blocks_and_the_pre_b0_header() {
    let events = two_block_events();
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let session = app.active_session().unwrap();
    let rows = build_rows(&app, session);
    let labels: Vec<Option<String>> = rows
        .iter()
        .map(|row| row_block(row, session).map(RowBlock::label))
        .collect();
    assert_eq!(
        labels,
        vec![
            Some("before block 0".to_owned()),
            Some("block 0".to_owned()),
            Some("block 1".to_owned()),
            Some("block 1".to_owned()),
        ],
        "leading messages are the pre-block-0 header, assistant messages carry their own block"
    );
}

fn find_text_pos(shape: &egui::epaint::Shape, text: &str) -> Option<egui::Pos2> {
    match shape {
        egui::epaint::Shape::Text(shape) if shape.galley.text() == text => {
            Some(shape.pos + egui::vec2(4.0, 4.0))
        }
        egui::epaint::Shape::Vec(shapes) => shapes.iter().find_map(|s| find_text_pos(s, text)),
        _ => None,
    }
}

fn badge_text_position(shapes: &[egui::epaint::ClippedShape], text: &str) -> Option<egui::Pos2> {
    shapes
        .iter()
        .find_map(|clipped| find_text_pos(&clipped.shape, text))
}

#[test]
fn clicking_the_hover_block_badge_copies_the_block_id() {
    let events = two_block_events();
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .with_size(vec2(900.0, 800.0))
        .allow_missing_glyphs()
        .build_ui(|ui| {
            let _ = show_timeline(ui, &app, None, &events);
        });
    harness.run();
    harness.get_by_label_contains("second answer").hover();
    for _ in 0..4 {
        harness.step();
    }
    let badge = badge_text_position(&harness.output().shapes, "block 1").expect("b1 badge");
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(badge));
    harness.step();
    for pressed in [true, false] {
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: badge,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        });
        harness.step();
    }
    assert!(
        harness
            .output()
            .platform_output
            .commands
            .iter()
            .any(|command| {
                matches!(command, egui::OutputCommand::CopyText(text) if text == "block 1")
            }),
        "clicking the badge copies the block id"
    );
}

#[test]
fn timeline_uses_the_reading_column_width_with_message_and_response_surfaces() {
    let events = vec![
        user_message(
            0,
            vec![UserContentPart::Text {
                text: "first prompt".to_owned(),
            }],
        ),
        env(
            1,
            SessionEvent::AssistantMessage {
                turn_id: turn_id(),
                step_id: step_id(),
                content: vec![AssistantPart::Text {
                    text: "assistant response text".to_owned(),
                }],
                provider_items: Vec::new(),
                finish_reason: None,
            },
        ),
    ];
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let ctx = egui::Context::default();
    crate::app::install_system_fonts(&ctx);
    let input = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1400.0, 600.0))),
        ..Default::default()
    };
    let output = ctx.run_ui(input, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = show_timeline(ui, &app, None, &events);
        });
    });
    let mut rects = Vec::new();
    for clipped in &output.shapes {
        collect_one_rect(&clipped.shape, &mut rects);
    }
    output.drop_without_applying_deltas();
    let theme = HarutalTheme::breeze_dark();
    let response = rects
        .iter()
        .filter(|(_, fill)| *fill == theme.response_surface)
        .max_by(|a, b| {
            a.0.width()
                .partial_cmp(&b.0.width())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .unwrap_or_else(|| panic!("assistant response surface missing: {rects:?}"));
    let theme_for_width = HarutalTheme::breeze_dark();
    let min_pad = session_stage_min_pad(1400.0, 600.0, theme_for_width.body_px());
    let expected_width = (1400.0_f32 - min_pad * 2.0).min(READING_MAX_WIDTH) - 16.0;
    assert!(
        (response.0.width() - expected_width).abs() <= 1.0,
        "timeline content should fill the widened session stage column ({expected_width} px), got {}",
        response.0.width()
    );
    assert!(
        rects.iter().any(|(_, fill)| *fill == theme.view_alt),
        "user message bubble surface missing: {rects:?}"
    );
    assert_ne!(theme.response_surface, theme.win_bg);
    assert_ne!(
        theme.response_surface, theme.view_bg,
        "the assistant response surface must stay a calmer step than full `view_bg`"
    );
}

#[test]
fn user_message_has_top_margin_and_no_copy_button() {
    let events = vec![user_message(
        0,
        vec![UserContentPart::Text {
            text: "first prompt".to_owned(),
        }],
    )];
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let ctx = egui::Context::default();
    crate::app::install_system_fonts(&ctx);
    let input = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(900.0, 300.0))),
        ..Default::default()
    };
    let output = ctx.run_ui(input, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = show_timeline(ui, &app, None, &events);
        });
    });
    let text = collect_shape_text(&output.shapes);
    let mut rects = Vec::new();
    for clipped in &output.shapes {
        collect_one_rect(&clipped.shape, &mut rects);
    }
    output.drop_without_applying_deltas();
    let theme = HarutalTheme::breeze_dark();
    let bubble = rects
        .iter()
        .find(|(_, fill)| *fill == theme.view_alt)
        .unwrap_or_else(|| panic!("user bubble missing: {rects:?}"));
    assert!(
        bubble.0.top() >= 8.0,
        "user message needs top margin, bubble top was {}",
        bubble.0.top()
    );
    assert!(
        !text.contains("Copy"),
        "user message copy button should be gone: {text}"
    );
}

#[test]
fn hovering_a_message_paints_its_block_badge() {
    let events = two_block_events();
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .with_size(vec2(900.0, 800.0))
        .allow_missing_glyphs()
        .build_ui(|ui| {
            let _ = show_timeline(ui, &app, None, &events);
        });
    harness.run();
    let idle = collect_shape_text(&harness.output().shapes);
    assert!(
        !idle.lines().any(|line| line == "block 0"),
        "no block badge before hovering: {idle}"
    );
    harness.get_by_label_contains("second answer").hover();
    for _ in 0..4 {
        harness.step();
    }
    let hovered = collect_shape_text(&harness.output().shapes);
    assert!(
        hovered.lines().any(|line| line == "block 1"),
        "hovering the response message shows its block: {hovered}"
    );
    harness.get_by_label_contains("first prompt").hover();
    for _ in 0..4 {
        harness.step();
    }
    let header = collect_shape_text(&harness.output().shapes);
    assert!(
        header.lines().any(|line| line == "before block 0"),
        "hovering pre-block-0 content shows the header exception: {header}"
    );
}

#[test]
fn block_hover_surface_recesses_below_the_canvas_instead_of_lifting_toward_the_ink() {
    // Hovering a message must read as a quiet *and visible* band. On dark schemes it steps down
    // from the canvas, never up toward the foreground where it competes with a user bubble —
    // and it must stay far enough from both the canvas and the resting response surface that
    // the band is actually perceptible.
    fn luminance(color: egui::Color32) -> f64 {
        let channel = |value: u8| {
            let c = f64::from(value) / 255.0;
            if c <= 0.039_28 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(color.r()) + 0.7152 * channel(color.g()) + 0.0722 * channel(color.b())
    }
    fn channel_distance(a: egui::Color32, b: egui::Color32) -> u32 {
        u32::from(a.r().abs_diff(b.r()))
            + u32::from(a.g().abs_diff(b.g()))
            + u32::from(a.b().abs_diff(b.b()))
    }
    let dark = HarutalTheme::breeze_dark();
    assert!(
        luminance(dark.block_hover_surface) < luminance(dark.win_bg),
        "dark block hover must recess below the canvas: hover={:?} canvas={:?}",
        dark.block_hover_surface,
        dark.win_bg
    );
    assert_ne!(
        dark.block_hover_surface, dark.hover_surface,
        "the whole-block hover must not reuse the control hover surface"
    );
    assert!(
        channel_distance(dark.block_hover_surface, dark.win_bg) >= 24,
        "the block hover must be visibly distinct from the canvas: hover={:?} canvas={:?}",
        dark.block_hover_surface,
        dark.win_bg
    );
    assert!(
        channel_distance(dark.block_hover_surface, dark.response_surface) >= 24,
        "the block hover must be visibly distinct from the resting response surface: hover={:?} response={:?}",
        dark.block_hover_surface,
        dark.response_surface
    );
    let light = HarutalTheme::breeze_light();
    assert!(
        luminance(light.block_hover_surface) < luminance(light.win_bg),
        "light block hover must also recess below the canvas"
    );
    assert!(
        channel_distance(light.block_hover_surface, light.win_bg) >= 24,
        "light block hover must be visibly distinct from the canvas: hover={:?} canvas={:?}",
        light.block_hover_surface,
        light.win_bg
    );
    assert!(
        channel_distance(light.block_hover_surface, light.response_surface) >= 24,
        "light block hover must be visibly distinct from the resting response surface"
    );
}

#[test]
fn hovering_a_response_block_paints_the_recessed_block_surface() {
    let events = two_block_events();
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .with_size(vec2(900.0, 800.0))
        .allow_missing_glyphs()
        .build_ui(|ui| {
            let _ = show_timeline(ui, &app, None, &events);
        });
    harness.run();
    harness.get_by_label_contains("second answer").hover();
    for _ in 0..4 {
        harness.step();
    }
    let mut rects = Vec::new();
    for clipped in &harness.output().shapes {
        collect_one_rect(&clipped.shape, &mut rects);
    }
    let theme = HarutalTheme::breeze_dark();
    assert!(
        rects
            .iter()
            .any(|(_, fill)| *fill == theme.block_hover_surface),
        "hovering an assistant response must paint the recessed block surface: {rects:?}"
    );
    assert!(
        !rects
            .iter()
            .any(|(rect, fill)| *fill == theme.hover_surface && rect.width() > 800.0),
        "the old full-width control hover surface must not paint behind a message block"
    );
}

#[test]
fn assistant_response_surface_keeps_a_top_margin_below_the_previous_row() {
    let events = two_block_events();
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let ctx = egui::Context::default();
    crate::app::install_system_fonts(&ctx);
    let input = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(900.0, 800.0))),
        ..Default::default()
    };
    let output = ctx.run_ui(input, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = show_timeline(ui, &app, None, &events);
        });
    });
    let mut rects = Vec::new();
    for clipped in &output.shapes {
        collect_one_rect(&clipped.shape, &mut rects);
    }
    output.drop_without_applying_deltas();
    let theme = HarutalTheme::breeze_dark();
    let bubble = rects
        .iter()
        .find(|(_, fill)| *fill == theme.view_alt)
        .unwrap_or_else(|| panic!("user bubble missing: {rects:?}"));
    let response = rects
        .iter()
        .filter(|(_, fill)| *fill == theme.response_surface)
        .min_by(|a, b| {
            a.0.top()
                .partial_cmp(&b.0.top())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .unwrap_or_else(|| panic!("assistant response surface missing: {rects:?}"));
    assert!(
        response.0.top() - bubble.0.bottom() >= MESSAGE_BLOCK_TOP_MARGIN,
        "the response block needs a top margin so its hover highlight never merges with the row above: bubble={:?} response={:?}",
        bubble.0,
        response.0
    );
}

#[test]
fn diff_stats_counts_added_and_removed_lines() {
    let diff = "--- a/x.rs\n+++ b/x.rs\n@@ -1,2 +1,2 @@\n-old\n+new\n context\n-gone\n+added\n";
    assert_eq!(diff_stats(diff), (2, 2));
    assert_eq!(diff_stats(""), (0, 0));
}

#[test]
fn retry_delay_and_duration_formatting_is_deterministic() {
    assert_eq!(format_retry_delay(Duration::from_millis(0)), "0ms");
    assert_eq!(format_retry_delay(Duration::from_millis(999)), "999ms");
    assert_eq!(format_retry_delay(Duration::from_millis(1_000)), "1s");
    assert_eq!(format_retry_delay(Duration::from_millis(1_500)), "1.5s");
    assert_eq!(format_retry_delay(Duration::from_millis(2_000)), "2s");
    assert_eq!(format_retry_delay(Duration::from_secs(4)), "4s");
    assert_eq!(format_retry_delay(Duration::from_millis(2_500)), "2.5s");
    assert_eq!(format_retry_delay(Duration::from_millis(250)), "250ms");
    assert_eq!(format_duration(Duration::from_millis(350)), "350 ms");
    assert_eq!(format_duration(Duration::from_millis(1_500)), "1.5 s");
    assert_eq!(format_bytes(512), "512 bytes");
    assert_eq!(format_bytes(2_048), "2.0 KiB");
    assert_eq!(format_bytes(3 * 1024 * 1024), "3.0 MiB");
}

#[test]
fn consecutive_provider_drop_warnings_render_one_summary() {
    let warning = |count, reason: &str| {
        SessionEvent::Diagnostic(harutal_core::error::SessionDiagnostic::Warning(
            DiagnosticWarning::ProviderItemsDropped {
                count,
                reason: reason.to_owned(),
                details: Vec::new(),
            },
        ))
    };
    let events = vec![
        env(0, warning(2, "shadowed")),
        env(1, warning(1, "origin_mismatch")),
        env(2, warning(1, "origin_mismatch")),
    ];
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let text = render_text_with_size(&app, None, &events, vec2(900.0, 400.0));
    assert_eq!(text.matches("Warning").count(), 1, "{text}");
    assert!(
        text.contains(
            "4 provider replay items were omitted across 3 warnings (origin_mismatch: 2, shadowed: 2)."
        ),
        "{text}"
    );
}

#[test]
fn provider_drop_warning_expands_to_show_dropped_records() {
    let events = vec![env(
        0,
        SessionEvent::Diagnostic(harutal_core::error::SessionDiagnostic::Warning(
            DiagnosticWarning::ProviderItemsDropped {
                count: 3,
                reason: "shadowed".to_owned(),
                details: vec![
                    ProviderItemDropDetail {
                        seq: Seq(7),
                        block_id: Some(BlockId(12)),
                        count: 2,
                        kinds: BTreeMap::from([("reasoning".to_owned(), 2)]),
                    },
                    ProviderItemDropDetail {
                        seq: Seq(9),
                        block_id: Some(BlockId(14)),
                        count: 1,
                        kinds: BTreeMap::from([("message".to_owned(), 1)]),
                    },
                ],
            },
        )),
    )];
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .with_size(vec2(900.0, 600.0))
        .allow_missing_glyphs()
        .build_ui(|ui| {
            let _ = show_timeline(ui, &app, None, &events);
        });
    harness.run();
    let collapsed = collect_shape_text(&harness.output().shapes);
    assert!(
        collapsed.contains(
            "3 provider replay items were omitted from the request because the containing block was replaced by a compaction summary."
        ),
        "warning explains the drop in plain language: {collapsed}"
    );
    assert!(!collapsed.contains("block 12 (seq 7)"), "{collapsed}");
    harness.get_by_label_contains("Warning").click();
    harness.run();
    let expanded = collect_shape_text(&harness.output().shapes);
    assert!(
        expanded.contains("block 12 (seq 7), 2 reasoning, shadowed"),
        "expanded warning lists each dropped record: {expanded}"
    );
    assert!(
        expanded.contains("block 14 (seq 9), 1 message, shadowed"),
        "expanded warning lists every dropped kind: {expanded}"
    );
    harness.get_by_label_contains("Warning").click();
    harness.run();
    let recollapsed = collect_shape_text(&harness.output().shapes);
    assert!(!recollapsed.contains("block 12 (seq 7)"), "{recollapsed}");
}

#[test]
fn compaction_card_helper_renders_failed_status() {
    let card = UiCompactionCard {
        compaction_id: compaction_id(20),
        trigger: CompactionTrigger::Overflow,
        status: UiCompactionStatus::Failed {
            error: "boom".to_owned(),
        },
        start_seq: Seq(0),
        end_seq: Some(Seq(1)),
        prunes: Vec::new(),
        summaries: Vec::new(),
    };
    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .allow_missing_glyphs()
        .build_ui(|ui| render_compaction_card(ui, &card));
    harness.run();
    let text = collect_shape_text(&harness.output().shapes);
    assert!(
        text.contains("Compaction")
            && text.contains("overflow")
            && text.contains("failed")
            && text.contains("seq 0–1"),
        "{text}"
    );
}

#[test]
fn compaction_card_with_two_summaries_and_prunes_has_no_id_clash() {
    let summary = |seq: u64, from: u64, to: u64, active: bool| UiCompactionSummary {
        seq: Seq(seq),
        block_range: BlockRange {
            from: BlockId::new(from),
            to: BlockId::new(to),
        },
        anchor_seq: Seq(0),
        shadowed_seqs: Vec::new(),
        text: format!("summary {seq} text"),
        chars: 16,
        chars_freed: Some(100),
        model: None,
        active,
        tag: format!("[summary block {from}–{to}]"),
    };
    let prune = |seq: u64, block: u64| harutal_store::projection::UiCompactionPrune {
        seq: Seq(seq),
        target_seq: Seq(0),
        action: PruneAction::ToolResultsDropped {
            block_id: BlockId::new(block),
            replacement_text: format!("[block {block} · tool result dropped]"),
        },
    };
    let card = UiCompactionCard {
        compaction_id: compaction_id(21),
        trigger: CompactionTrigger::ManualComplete,
        status: UiCompactionStatus::Committed,
        start_seq: Seq(0),
        end_seq: Some(Seq(3)),
        prunes: vec![prune(1, 3), prune(2, 4)],
        summaries: vec![summary(4, 0, 2, false), summary(5, 3, 4, true)],
    };
    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .allow_missing_glyphs()
        .build_ui(|ui| render_compaction_card(ui, &card));
    harness.run();
    harness.get_by_label_contains("manual complete").click();
    harness.run();
    let text = collect_shape_text(&harness.output().shapes);
    assert!(text.contains("summary 4 text"), "{text}");
    assert!(text.contains("summary 5 text"), "{text}");
    assert!(text.contains("[block 3 · tool result dropped]"), "{text}");
    assert!(text.contains("[block 4 · tool result dropped]"), "{text}");
    for clash in ["First use of", "Second use of", "Double use of"] {
        assert!(!text.contains(clash), "id clash ({clash}) in: {text}");
    }
}

#[test]
fn raw_events_toggle_reveals_verbatim_event_rows() {
    let events = [user_message(
        0,
        vec![UserContentPart::Text {
            text: "hello".to_owned(),
        }],
    )];
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .allow_missing_glyphs()
        .build_ui(|ui| {
            let _ = show_timeline(ui, &app, None, &events);
        });
    harness.run();
    let before = collect_shape_text(&harness.output().shapes);
    assert!(!before.contains("user/message"), "{before}");
    harness
        .get_by_label_contains("Raw events (read-only)")
        .click();
    harness.run();
    let after = collect_shape_text(&harness.output().shapes);
    assert!(
        after.contains("seq 0") && after.contains("user/message"),
        "{after}"
    );
}

#[test]
fn tool_error_and_image_errors_render_typed_codes() {
    let dir = tempfile::tempdir().unwrap();
    let missing = ImageError::MissingBlob {
        digest: Sha256Digest::from_bytes(b"absent"),
    };
    let events = [
        env(
            0,
            SessionEvent::ToolResult {
                call_id: call_id("nested"),
                outcome: ToolOutcome::Err(ToolError::PermissionDenied {
                    tool: tool_name("shell.exec"),
                    reason: "read-only mode".to_owned(),
                }),
                duration: Duration::from_millis(5),
            },
        ),
        env(
            1,
            SessionEvent::Diagnostic(SessionDiagnostic::Error(DiagnosticError::Image {
                error: missing,
            })),
        ),
    ];
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let text = render_text(&app, Some(dir.path()), &events);
    assert!(text.contains("Image:"), "{text}");
    assert!(text.contains("is missing"), "{text}");
}

#[test]
fn consecutive_read_only_probe_steps_group_with_pagination_and_hide_null_result() {
    let mut events = Vec::new();
    let mut seq = 0u64;
    for step in 0..10u64 {
        let outer = call_id(&format!("prog-{step}"));
        let nested = call_id(&format!("read-{step}"));
        let code = format!("await tools.fs.read(path=\"file_{step}.rs\")");
        events.push(env(
            seq,
            SessionEvent::ToolCall {
                turn_id: turn_id(),
                step_id: step_id(),
                call_id: outer.clone(),
                payload: ToolCallPayload::RunCode(RunCodeArgs {
                    code: code.clone(),
                    timeout: None,
                }),
            },
        ));
        seq += 1;
        events.push(env(
            seq,
            SessionEvent::ProgramStart {
                call_id: outer.clone(),
                code,
                timeout: Duration::from_secs(300),
            },
        ));
        seq += 1;
        events.push(env(
            seq,
            SessionEvent::ToolCall {
                turn_id: turn_id(),
                step_id: step_id(),
                call_id: nested.clone(),
                payload: ToolCallPayload::HostTool {
                    parent_call_id: outer.clone(),
                    call: HostToolCall::FsRead(harutal_core::tools::FsReadArgs {
                        end_line: None,
                        force: None,
                        path: format!("file_{step}.rs"),
                        offset: None,
                        limit: None,
                    }),
                },
            },
        ));
        seq += 1;
        events.push(env(
            seq,
            SessionEvent::ToolResult {
                call_id: nested,
                outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsRead(
                    FsReadOutput {
                        content: "fn main() {}\n".to_owned(),
                        start_line: 1,
                        end_line: 1,
                        total_lines: 1,
                        truncated: false,
                        sha256: Sha256Digest::from_bytes(b"fn main() {}\n"),
                    },
                ))),
                duration: Duration::from_millis(8),
            },
        ));
        seq += 1;
        events.push(env(
            seq,
            SessionEvent::ProgramEnd {
                call_id: outer.clone(),
                outcome: ProgramOutcome::Ok { value: None },
                duration: Duration::from_millis(12),
            },
        ));
        seq += 1;
        events.push(env(
            seq,
            SessionEvent::ToolResult {
                call_id: outer,
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                    text: format!("[block {step}]"),
                }),
                duration: Duration::from_millis(12),
            },
        ));
        seq += 1;
        let mut tools = BTreeMap::new();
        tools.insert(tool_name("fs.read"), 1);
        events.push(env(
            seq,
            SessionEvent::BlockCompleted {
                block_id: BlockId::new(step),
                first_seq: Seq(seq - 6),
                last_seq: Seq(seq),
                chars: 80,
                tool_results: 1,
                tools,
                preview: format!("fs.read file_{step}.rs"),
            },
        ));
        seq += 1;
    }

    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .with_size(vec2(1000.0, 800.0))
        .allow_missing_glyphs()
        .build_ui(|ui| {
            let _ = show_timeline_with_options(
                ui,
                &app,
                None,
                &events,
                TimelineOptions::blueprint(),
                None,
            );
        });
    harness.run();
    let collapsed = collect_shape_text(&harness.output().shapes);
    assert!(
        collapsed.contains(">_ Read files and ran code"),
        "10 consecutive probe steps collapse into one quiet activity row: {collapsed}"
    );
    assert!(
        !collapsed.contains("Show 2 more steps"),
        "pagination button hidden while collapsed: {collapsed}"
    );
    assert!(
        !collapsed.contains("prompt"),
        "nested prompt steps stay hidden until clicked: {collapsed}"
    );
    harness
        .get_by_label_contains("Read files and ran code")
        .hover();
    for _ in 0..4 {
        harness.step();
    }
    let hovered = collect_shape_text(&harness.output().shapes);
    assert!(
        hovered.lines().any(|line| line == "blocks 0–9"),
        "hovering the cluster reveals its block span right-aligned: {hovered}"
    );

    harness
        .get_by_label_contains("Read files and ran code")
        .click();
    harness.run();
    let expanded_eight = collect_shape_text(&harness.output().shapes);
    assert!(
        expanded_eight.contains("Show 2 more steps"),
        "expanding >8 steps initially reveals 8 + pagination control: {expanded_eight}"
    );
    assert_eq!(
        expanded_eight.matches("prompt").count(),
        8,
        "first 8 nested steps render: {expanded_eight}"
    );
    assert!(
        expanded_eight.contains("1 tool call (fs.read ×1)"),
        "singular tool call grammar fixed: {expanded_eight}"
    );
    assert!(
        !expanded_eight.contains("timeout 300.0 s"),
        "default timeout noise suppressed for fast steps: {expanded_eight}"
    );
    assert!(
        !expanded_eight.contains("Result"),
        "null program results render no Result label: {expanded_eight}"
    );

    harness.get_by_label("Show 2 more steps").click();
    harness.run();
    let expanded_all = collect_shape_text(&harness.output().shapes);
    assert_eq!(
        expanded_all.matches("prompt").count(),
        10,
        "clicking pagination reveals remaining steps: {expanded_all}"
    );
}

#[test]
fn minimap_metrics_scale_for_4k_and_hidpi_viewports() {
    let laptop = MinimapMetrics::for_viewport(800.0, 13.0);
    let qhd = MinimapMetrics::for_viewport(1280.0, 14.0);
    let four_k = MinimapMetrics::for_viewport(2000.0, 16.0);

    assert!(
        (laptop.scale - 1.0).abs() < 0.01,
        "laptop scale: {laptop:?}"
    );
    assert!(
        qhd.scale > laptop.scale + 0.4,
        "QHD viewport must enlarge minimap: laptop={laptop:?}, qhd={qhd:?}"
    );
    assert!(
        (four_k.scale - 2.0).abs() < 0.01,
        "4K viewport scales to 2x cap: {four_k:?}"
    );
    assert!(
        four_k.strip_width >= 40.0 && four_k.pill_width >= 11.0,
        "4K minimap must stay easy to see and click: {four_k:?}"
    );
}

#[test]
fn minimap_hover_shows_user_message_preview_beside_dot() {
    let turn1 = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 500, 0));
    let turn2 = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 600, 0));
    let first_prompt = "Audit the sidebar layout and remove all middle dot separators.";
    let second_prompt = "Scale the session minimap for 4K displays and show hover previews.";
    let events = [
        env(0, SessionEvent::TurnStart { turn_id: turn1 }),
        env(
            1,
            SessionEvent::UserMessage {
                turn_id: turn1,
                content: vec![UserContentPart::Text {
                    text: first_prompt.to_owned(),
                }],
            },
        ),
        env(
            2,
            SessionEvent::AssistantMessage {
                turn_id: turn1,
                step_id: StepId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 501, 0)),
                content: vec![AssistantPart::Text {
                    text: "Done auditing the sidebar layout.".to_owned(),
                }],
                finish_reason: Some(harutal_core::llm::FinishReason::Stop),
                provider_items: Vec::new(),
            },
        ),
        env(
            3,
            SessionEvent::TurnEnd {
                turn_id: turn1,
                reason: TurnEndReason::Complete,
            },
        ),
        env(4, SessionEvent::TurnStart { turn_id: turn2 }),
        env(
            5,
            SessionEvent::UserMessage {
                turn_id: turn2,
                content: vec![UserContentPart::Text {
                    text: second_prompt.to_owned(),
                }],
            },
        ),
        env(
            6,
            SessionEvent::AssistantMessage {
                turn_id: turn2,
                step_id: StepId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 601, 0)),
                content: vec![AssistantPart::Text {
                    text: "Scaled the minimap and added hover previews.".to_owned(),
                }],
                finish_reason: Some(harutal_core::llm::FinishReason::Stop),
                provider_items: Vec::new(),
            },
        ),
        env(
            7,
            SessionEvent::TurnEnd {
                turn_id: turn2,
                reason: TurnEndReason::Complete,
            },
        ),
    ];

    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .with_size(vec2(1000.0, 800.0))
        .allow_missing_glyphs()
        .build_ui(|ui| {
            let _ = show_timeline_with_options(
                ui,
                &app,
                None,
                &events,
                TimelineOptions::blueprint(),
                None,
            );
        });
    harness.run();
    let rail = harness.get_by_label("Session minimap").rect();
    // Hover over the top (Turn 1) marker on the minimap rail.
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(pos2(
            rail.center().x,
            rail.top() + 18.0,
        )));
    harness.step();
    harness.step();
    let text = collect_shape_text(&harness.output().shapes);
    assert!(text.contains("Turn 1"), "expected Turn 1 heading: {text}");
    assert!(
        text.contains("Audit the sidebar layout"),
        "expected Turn 1 user prompt in minimap preview card: {text}"
    );
}

#[test]
fn timeline_disclosure_rows_render_without_expand_carets() {
    let tid = turn_id();
    let events = dsh_work_turn_events(tid, 0, 258);
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .with_size(vec2(1000.0, 2000.0))
        .allow_missing_glyphs()
        .build_ui(|ui| {
            let _ = show_timeline(ui, &app, None, &events);
        });
    harness.run();
    let collapsed = collect_shape_text(&harness.output().shapes);
    assert!(
        !collapsed.contains('▸') && !collapsed.contains('▾'),
        "{collapsed}"
    );
    for label in ["Ran commands", "Think", "prompt", "Edited"] {
        harness.get_by_label_contains(label).click();
        for _ in 0..4 {
            harness.step();
        }
        let text = collect_shape_text(&harness.output().shapes);
        assert!(
            !text.contains('▸') && !text.contains('▾'),
            "no expand carets on timeline disclosure rows after opening {label}: {text}"
        );
    }
}

#[test]
fn consecutive_reasoning_tool_and_edit_steps_collapse_into_one_cluster() {
    let tid = turn_id();
    let events = dsh_work_turn_events(tid, 0, 258);
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .with_size(vec2(1000.0, 2000.0))
        .allow_missing_glyphs()
        .build_ui(|ui| {
            let _ = show_timeline(ui, &app, None, &events);
        });
    harness.run();
    let collapsed = collect_shape_text(&harness.output().shapes);
    assert_eq!(
        collapsed.matches(">_").count(),
        1,
        "reasoning + run_code + edit collapse into one >_ cluster: {collapsed}"
    );
    assert!(
        collapsed.contains(">_ Ran commands, ran code, edited files, etc."),
        "{collapsed}"
    );
    assert!(!collapsed.contains("hidden reasoning head"), "{collapsed}");
    assert!(!collapsed.contains("prompt"), "{collapsed}");
    assert!(!collapsed.contains("Edited"), "{collapsed}");
    assert!(collapsed.contains("Final DSH answer."), "{collapsed}");

    harness
        .get_by_label_contains("Ran commands, ran code")
        .click();
    harness.run();
    let revealed = collect_shape_text(&harness.output().shapes);
    assert!(revealed.contains("Think"), "{revealed}");
    assert!(revealed.contains("hidden reasoning head"), "{revealed}");
    assert!(revealed.contains("prompt"), "{revealed}");
    assert!(revealed.contains("Edited"), "{revealed}");
    assert!(revealed.contains("src/lib.rs"), "{revealed}");
    assert!(revealed.contains("+1 -1"), "{revealed}");
    assert!(
        !revealed.contains("second reasoning line"),
        "nested Think body stays collapsed until clicked: {revealed}"
    );
    assert!(
        !revealed.contains("await tools.shell.exec"),
        "nested run_code body stays collapsed until clicked: {revealed}"
    );
    assert!(
        !revealed.contains("--- a/src/lib.rs"),
        "nested edit diff stays hidden until clicked: {revealed}"
    );

    harness.get_by_label_contains("Think").click();
    harness.run();
    let think = collect_shape_text(&harness.output().shapes);
    assert!(think.contains("second reasoning line"), "{think}");

    harness.get_by_label_contains("prompt").click();
    harness.run();
    let program = collect_shape_text(&harness.output().shapes);
    assert!(program.contains("await tools.shell.exec"), "{program}");
    assert!(program.contains("Edit file"), "{program}");
    assert!(program.contains("Run command"), "{program}");

    harness.get_by_label_contains("Edited").click();
    harness.run();
    let edits = collect_shape_text(&harness.output().shapes);
    assert!(edits.contains("-old"), "{edits}");
    assert!(edits.contains("+new"), "{edits}");
    assert!(edits.contains("Inspector"), "{edits}");
}

#[test]
fn turn_activity_header_hides_intermediate_clusters_but_keeps_final_answer() {
    let tid = turn_id();
    let events = dsh_work_turn_events(tid, 0, 258);
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .with_size(vec2(1000.0, 2000.0))
        .allow_missing_glyphs()
        .build_ui(|ui| {
            let _ = show_timeline(ui, &app, None, &events);
        });
    harness.run();
    let visible = collect_shape_text(&harness.output().shapes);
    assert!(visible.contains("Completed in 4m 18s"), "{visible}");
    assert!(
        visible.contains(">_ Ran commands, ran code, edited files, etc."),
        "{visible}"
    );
    assert!(visible.contains("Final DSH answer."), "{visible}");

    harness.get_by_label_contains("Completed in 4m 18s").click();
    for _ in 0..5 {
        harness.step();
    }
    let hidden = collect_shape_text(&harness.output().shapes);
    assert!(
        !hidden.contains(">_"),
        "intermediate cluster hidden: {hidden}"
    );
    assert!(!hidden.contains("Ran commands, ran code"), "{hidden}");
    assert!(
        hidden.contains("Final DSH answer."),
        "final assistant answer always stays visible: {hidden}"
    );
    assert!(hidden.contains("Completed in 4m 18s"), "{hidden}");

    harness.get_by_label_contains("Completed in 4m 18s").click();
    for _ in 0..5 {
        harness.step();
    }
    let shown = collect_shape_text(&harness.output().shapes);
    assert!(
        shown.contains(">_ Ran commands, ran code, edited files, etc."),
        "{shown}"
    );
}

#[test]
fn hovering_a_cluster_exposes_right_aligned_block_label_and_clicking_copies_without_toggling() {
    let tid = turn_id();
    let events = dsh_work_turn_events(tid, 0, 258);
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .with_size(vec2(1000.0, 2000.0))
        .allow_missing_glyphs()
        .build_ui(|ui| {
            let _ = show_timeline(ui, &app, None, &events);
        });
    harness.run();
    harness.get_by_label_contains("Ran commands").hover();
    for _ in 0..4 {
        harness.step();
    }
    let hovered = collect_shape_text(&harness.output().shapes);
    assert!(
        hovered.lines().any(|line| line == "block 0"),
        "hovering the cluster exposes its block label: {hovered}"
    );
    let summary_pos = badge_text_position(
        &harness.output().shapes,
        ">_ Ran commands, ran code, edited files, etc.",
    )
    .expect("cluster summary shape");
    let label_pos =
        badge_text_position(&harness.output().shapes, "block 0").expect("block label shape");
    assert!(
        label_pos.x > summary_pos.x + 200.0,
        "block label is right-aligned on the header row: summary={summary_pos:?}, label={label_pos:?}"
    );

    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(label_pos));
    harness.step();
    for pressed in [true, false] {
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: label_pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        });
        harness.step();
    }
    assert!(
        harness
            .output()
            .platform_output
            .commands
            .iter()
            .any(|command| {
                matches!(command, egui::OutputCommand::CopyText(text) if text == "block 0")
            }),
        "clicking the right-aligned block label copies the block id"
    );
    let after = collect_shape_text(&harness.output().shapes);
    assert!(
        !after.contains("Think") && !after.contains("prompt"),
        "clicking the block label must not toggle the cluster open: {after}"
    );
}

/// One settled turn with reasoning (so the turn header renders), warnings recorded inside the
/// turn, and a completed duration.
fn warning_turn_events(warnings: &[&str], end_offset: i64) -> Vec<EventEnvelope> {
    let tid = turn_id();
    let mut events = vec![
        env_at(0, 0, SessionEvent::TurnStart { turn_id: tid }),
        env_at(
            1,
            0,
            SessionEvent::UserMessage {
                turn_id: tid,
                content: vec![UserContentPart::Text {
                    text: "go".to_owned(),
                }],
            },
        ),
        env_at(
            2,
            0,
            SessionEvent::AssistantMessage {
                turn_id: tid,
                step_id: step_id(),
                content: vec![AssistantPart::Reasoning {
                    text: "thinking".to_owned(),
                }],
                provider_items: Vec::new(),
                finish_reason: None,
            },
        ),
    ];
    let mut seq = 3;
    for message in warnings {
        events.push(env_at(
            seq,
            0,
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::RuntimeNotice {
                    message: (*message).to_owned(),
                },
            )),
        ));
        seq += 1;
    }
    events.push(env_at(
        seq,
        end_offset,
        SessionEvent::TurnEnd {
            turn_id: tid,
            reason: TurnEndReason::Complete,
        },
    ));
    events
}

#[test]
fn turn_header_summarizes_warnings_and_expands_on_click() {
    let message = "Response state autodetect: provider `opencode-go-teams` explicitly rejected stateful Responses parameters (`previous_response_id`/`store`).";
    let events = warning_turn_events(&[message], 65);
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .with_size(vec2(1000.0, 1200.0))
        .allow_missing_glyphs()
        .build_ui(|ui| {
            let _ = show_timeline(ui, &app, None, &events);
        });
    harness.run();
    let collapsed = collect_shape_text(&harness.output().shapes);
    assert!(collapsed.contains("Completed in 1m 5s"), "{collapsed}");
    assert!(collapsed.contains("1 warning"), "{collapsed}");
    assert!(
        !collapsed.contains("Response state autodetect"),
        "the warning stays collapsed until the user expands it: {collapsed}"
    );
    assert!(
        !collapsed.contains("\nWarning\n"),
        "warnings no longer occupy their own timeline card: {collapsed}"
    );
    let header = badge_text_position(&harness.output().shapes, "Completed in 1m 5s")
        .expect("turn header text");
    let warning =
        badge_text_position(&harness.output().shapes, "1 warning").expect("warning count text");
    assert!(
        warning.x > header.x + 200.0,
        "the warning count is right-aligned on the header line: header={header:?} warning={warning:?}"
    );
    assert!(
        (warning.y - header.y).abs() < 4.0,
        "the warning count sits on the same line as the turn duration: header={header:?} warning={warning:?}"
    );

    harness.get_by_label_contains("1 warning").click();
    harness.run();
    let expanded = collect_shape_text(&harness.output().shapes);
    assert!(expanded.contains(message), "{expanded}");
    assert!(expanded.contains("Warning"), "{expanded}");
    assert!(
        expanded.contains("Thought"),
        "expanding warnings must not collapse the turn activity: {expanded}"
    );

    harness.get_by_label_contains("Completed in 1m 5s").click();
    harness.run();
    let activity_hidden = collect_shape_text(&harness.output().shapes);
    assert!(
        !activity_hidden.contains("Thought"),
        "clicking the header still collapses turn activity: {activity_hidden}"
    );
    assert!(
        activity_hidden.contains(message),
        "the expanded warnings stay visible while activity is collapsed: {activity_hidden}"
    );
    harness.get_by_label_contains("Completed in 1m 5s").click();
    harness.run();

    harness.get_by_label_contains("1 warning").click();
    harness.run();
    let recollapsed = collect_shape_text(&harness.output().shapes);
    assert!(
        !recollapsed.contains("Response state autodetect"),
        "clicking the count again collapses the warnings: {recollapsed}"
    );
}

#[test]
fn turn_header_warning_count_pluralizes_and_includes_provider_drops() {
    let events = vec![
        env_at(0, 0, SessionEvent::TurnStart { turn_id: turn_id() }),
        env_at(
            1,
            0,
            SessionEvent::UserMessage {
                turn_id: turn_id(),
                content: vec![UserContentPart::Text {
                    text: "go".to_owned(),
                }],
            },
        ),
        env_at(
            2,
            0,
            SessionEvent::AssistantMessage {
                turn_id: turn_id(),
                step_id: step_id(),
                content: vec![AssistantPart::Reasoning {
                    text: "thinking".to_owned(),
                }],
                provider_items: Vec::new(),
                finish_reason: None,
            },
        ),
        env_at(
            3,
            0,
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::RuntimeNotice {
                    message: "Settings updated; changes apply to the next request.".to_owned(),
                },
            )),
        ),
        env_at(
            4,
            0,
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::ProviderItemsDropped {
                    count: 3,
                    reason: "shadowed".to_owned(),
                    details: vec![ProviderItemDropDetail {
                        seq: Seq(2),
                        block_id: Some(BlockId(12)),
                        count: 2,
                        kinds: BTreeMap::from([("reasoning".to_owned(), 2)]),
                    }],
                },
            )),
        ),
        env_at(
            5,
            65,
            SessionEvent::TurnEnd {
                turn_id: turn_id(),
                reason: TurnEndReason::Complete,
            },
        ),
    ];
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .with_size(vec2(1000.0, 1400.0))
        .allow_missing_glyphs()
        .build_ui(|ui| {
            let _ = show_timeline(ui, &app, None, &events);
        });
    harness.run();
    let collapsed = collect_shape_text(&harness.output().shapes);
    assert!(collapsed.contains("2 warnings"), "{collapsed}");
    assert!(
        !collapsed.contains("provider replay items were omitted"),
        "dropped-item warnings stay collapsed until expanded: {collapsed}"
    );

    harness.get_by_label_contains("2 warnings").click();
    harness.run();
    let expanded = collect_shape_text(&harness.output().shapes);
    assert!(expanded.contains("Settings updated"), "{expanded}");
    assert!(
        expanded.contains("provider replay items were omitted"),
        "{expanded}"
    );
    harness
        .get_by_label_contains("provider replay items were omitted")
        .click();
    harness.run();
    let details = collect_shape_text(&harness.output().shapes);
    assert!(
        details.contains("block 12 (seq 2), 2 reasoning, shadowed"),
        "expanding the grouped drop warning lists its records: {details}"
    );
}

#[test]
fn summary_jump_opens_the_compaction_card_holding_the_chosen_summary() {
    let first = compaction_id(30);
    let second = compaction_id(31);
    let events = [
        env(
            0,
            SessionEvent::CompactionStart {
                compaction_id: first,
                trigger: CompactionTrigger::Threshold,
            },
        ),
        env(
            1,
            SessionEvent::CompactionSummary {
                compaction_id: first,
                block_range: BlockRange::new(BlockId::new(0), BlockId::new(1)).unwrap(),
                anchor_seq: Seq(1),
                shadowed_seqs: vec![Seq(0)],
                text: "first summary body".to_owned(),
                chars: 18,
                chars_freed: Some(100),
                model: None,
            },
        ),
        env(
            2,
            SessionEvent::CompactionEnd {
                compaction_id: first,
                status: CompactionStatus::Ok,
            },
        ),
        env(
            3,
            SessionEvent::CompactionStart {
                compaction_id: second,
                trigger: CompactionTrigger::ManualComplete,
            },
        ),
        env(
            4,
            SessionEvent::CompactionSummary {
                compaction_id: second,
                block_range: BlockRange::new(BlockId::new(2), BlockId::new(3)).unwrap(),
                anchor_seq: Seq(4),
                shadowed_seqs: vec![Seq(3)],
                text: "second summary body".to_owned(),
                chars: 19,
                chars_freed: Some(200),
                model: None,
            },
        ),
        env(
            5,
            SessionEvent::CompactionEnd {
                compaction_id: second,
                status: CompactionStatus::Ok,
            },
        ),
    ];
    let session_id = session_id();
    let session = SessionViewModel::from_events(session_id, workspace(), &events);
    let app = app_with(session);
    let mut harness = Harness::builder()
        .with_context_setup(crate::app::install_system_fonts)
        .with_size(vec2(1000.0, 1400.0))
        .allow_missing_glyphs()
        .build_ui(|ui| {
            let _ = show_timeline(ui, &app, None, &events);
        });
    harness.run();
    let collapsed = collect_shape_text(&harness.output().shapes);
    assert!(
        !collapsed.contains("second summary body"),
        "compaction cards stay collapsed by default: {collapsed}"
    );

    // The Context Tape's summary segment requests a jump to the chosen summary's card.
    request_summary_jump(&harness.ctx, session_id, Seq(4));
    harness.run();
    harness.run();
    let expanded = collect_shape_text(&harness.output().shapes);
    assert!(
        expanded.contains("second summary body"),
        "jumping to a summary expands its compaction card: {expanded}"
    );
    assert!(
        expanded.contains("[summary block 2–3]"),
        "the expanded card shows the chosen summary tag: {expanded}"
    );
    assert!(
        !expanded.contains("first summary body"),
        "only the chosen summary's card opens: {expanded}"
    );
}
#[test]
fn long_session_with_runtime_resets_caches_heights_and_renders_only_the_viewport_slice() {
    const MESSAGES: u64 = 1020;
    let mut events = Vec::new();
    let mut seq = 0_u64;
    for index in 0..MESSAGES {
        events.push(user_message(
            seq,
            vec![UserContentPart::Text {
                text: format!("message {index}"),
            }],
        ));
        seq += 1;
        if index > 0 && index % 97 == 0 {
            events.push(env(
                seq,
                SessionEvent::RuntimeReset {
                    reason: ResetReason::AppRestart,
                },
            ));
            seq += 1;
        }
    }
    // Keep a reset card at the newest edge so the initial bottom-anchored viewport measures one.
    events.push(env(
        seq,
        SessionEvent::RuntimeReset {
            reason: ResetReason::IdleEviction,
        },
    ));
    let session = SessionViewModel::from_events(session_id(), workspace(), &events);
    let app = app_with(session);
    let session = app.active_session().expect("session");
    let ctx = egui::Context::default();
    crate::app::install_system_fonts(&ctx);
    let cached = cached_timeline_rows(&ctx, &app, session, TimelineOptions::standalone());
    assert!(
        cached.rows.len() >= 1_000,
        "fixture must exceed 1,000 rows: {}",
        cached.rows.len()
    );
    assert_eq!(cached.estimated_heights.len(), cached.rows.len());
    let reset_indices: Vec<usize> = cached
        .rows
        .iter()
        .enumerate()
        .filter_map(|(row_index, row)| {
            let RowKind::Item(item) = row else {
                return None;
            };
            matches!(
                session.timeline().get(*item),
                Some(UiTimelineItem::RuntimeReset { .. })
            )
            .then_some(row_index)
        })
        .collect();
    assert!(
        reset_indices.len() >= 2,
        "fixture needs multiple RuntimeReset cards"
    );
    for &index in &reset_indices {
        assert!(
            cached.estimated_heights[index] >= 80.0,
            "RuntimeReset estimate must cover the bordered card, got {}",
            cached.estimated_heights[index]
        );
    }
    assert!(
        estimated_display_row_height(&cached.rows[0], session) > 0.0
            && estimated_row_height(&cached.rows[0], session) > 0.0,
        "default-width row estimate stays positive"
    );
    let cached_again = cached_timeline_rows(&ctx, &app, session, TimelineOptions::standalone());
    assert!(
        std::sync::Arc::ptr_eq(&cached, &cached_again),
        "estimated heights are cached once per revision"
    );

    let size = vec2(1000.0, 500.0);
    let input = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), size)),
        ..Default::default()
    };
    let output = ctx.run_ui(input, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = show_timeline(ui, &app, None, &events);
        });
    });
    let text = collect_shape_text(&output.shapes);
    output.drop_without_applying_deltas();
    let rendered_messages: Vec<usize> = text
        .lines()
        .filter_map(|line| line.strip_prefix("message "))
        .filter_map(|index| index.parse().ok())
        .collect();
    assert!(!rendered_messages.is_empty(), "visible rows render: {text}");
    assert!(
        rendered_messages.len() <= 40,
        "only the viewport slice renders, got {} rows",
        rendered_messages.len()
    );
    assert!(
        rendered_messages.contains(&(MESSAGES as usize - 1)),
        "newest message is visible at the bottom: {rendered_messages:?}"
    );
    assert!(
        !rendered_messages.contains(&0),
        "oldest message stays off-screen"
    );

    let heights_id = egui::Id::unique(("harutal_timeline_row_heights_arc", session.session_id));
    let heights_arc = ctx
        .data(|data| {
            data.get_temp::<std::sync::Arc<std::sync::Mutex<std::collections::HashMap<usize, f32>>>>(
                heights_id,
            )
        })
        .expect("measured row heights stored");
    let measured = heights_arc.lock().unwrap().clone();
    let (reset_index, rendered_height) = reset_indices
        .iter()
        .find_map(|index| measured.get(index).map(|height| (*index, *height)))
        .expect("newest RuntimeReset card is visible and measured");
    let estimated_height = cached.estimated_heights[reset_index];
    assert!(
        (estimated_height - rendered_height).abs() <= 20.0,
        "RuntimeReset estimate {estimated_height} px must stay within 20 px of rendered {rendered_height} px"
    );

    let scroll_input = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), size)),
        events: vec![
            egui::Event::PointerMoved(pos2(size.x * 0.5, size.y * 0.5)),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: vec2(0.0, 800.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        ..Default::default()
    };
    let mut scrolled_text = String::new();
    let mut scrolled_messages: Vec<usize> = Vec::new();
    for _ in 0..5 {
        let scrolled = ctx.run_ui(scroll_input.clone(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_timeline(ui, &app, None, &events);
            });
        });
        scrolled_text = collect_shape_text(&scrolled.shapes);
        scrolled.drop_without_applying_deltas();
        scrolled_messages = scrolled_text
            .lines()
            .filter_map(|line| line.strip_prefix("message "))
            .filter_map(|index| index.parse().ok())
            .collect();
    }
    assert!(
        !scrolled_messages.is_empty(),
        "scrolling reveals earlier rows: {scrolled_text}"
    );
    assert!(
        scrolled_messages.len() <= 40,
        "scrolling still renders only the viewport slice, got {} rows",
        scrolled_messages.len()
    );
    assert!(
        scrolled_messages != rendered_messages,
        "a 2400 px scroll moves the viewport"
    );
    assert!(
        !scrolled_messages.contains(&0),
        "a 2400 px scroll does not reach the first message"
    );
}
