//! Unit tests for `composer`.

use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use egui_kittest::Harness;
use egui_kittest::kittest::Queryable as _;

use super::*;

fn encoded_png(width: u32, height: u32) -> Vec<u8> {
    let buffer = image::RgbaImage::from_pixel(width, height, image::Rgba([255, 0, 0, 255]));
    let mut cursor = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(buffer)
        .write_to(&mut cursor, image::ImageFormat::Png)
        .unwrap();
    cursor.into_inner()
}

fn png_header(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    bytes.extend_from_slice(&13u32.to_be_bytes());
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
    bytes.extend_from_slice(&[0, 0, 0, 0]);
    bytes.extend_from_slice(b"IDAT-PAYLOAD");
    bytes
}

fn jpeg_header(width: u16, height: u16) -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08];
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.push(0x03);
    bytes.extend_from_slice(&[0x01, 0x22, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01]);
    bytes.extend_from_slice(&[0xFF, 0xD9]);
    bytes
}

fn webp_header(width: u16, height: u16) -> Vec<u8> {
    let mut data = vec![0x00, 0x00, 0x00, 0x9D, 0x01, 0x2A];
    data.extend_from_slice(&width.to_le_bytes());
    data.extend_from_slice(&height.to_le_bytes());
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    let riff_size = 4 + 8 + u32::try_from(data.len()).unwrap();
    bytes.extend_from_slice(&riff_size.to_le_bytes());
    bytes.extend_from_slice(b"WEBP");
    bytes.extend_from_slice(b"VP8 ");
    bytes.extend_from_slice(&u32::try_from(data.len()).unwrap().to_le_bytes());
    bytes.extend_from_slice(&data);
    bytes
}

fn default_limits() -> ComposerImageLimits {
    ComposerImageLimits::from(&LimitsConfig::default())
}

fn env() -> ComposerEnvironment {
    ComposerEnvironment {
        provider_model_configured: true,
        image_input: true,
        effective_input_tokens: 869_952,
        limits: default_limits(),
        work: WorkState::Idle,
    }
}

fn env_with(limits: ComposerImageLimits) -> ComposerEnvironment {
    ComposerEnvironment { limits, ..env() }
}

fn temp_file(bytes: &[u8], name: &str) -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join(name);
    std::fs::write(&path, bytes).unwrap();
    (temp, path)
}

fn candidate(bytes: Vec<u8>, name: &str) -> LocalImageCandidate {
    LocalImageCandidate::from_encoded(Some(name.to_owned()), bytes)
}

struct FakePicker {
    paths: Vec<PathBuf>,
    calls: Rc<Cell<usize>>,
}

impl ImagePicker for FakePicker {
    fn pick_images(&mut self) -> Vec<PathBuf> {
        self.calls.set(self.calls.get() + 1);
        std::mem::take(&mut self.paths)
    }
}

#[derive(Debug)]
struct FakeDroppedFile {
    path: PathBuf,
    bytes_called: Arc<AtomicBool>,
}

impl egui::DroppedFile for FakeDroppedFile {
    fn path(&self) -> &Path {
        &self.path
    }

    fn bytes(&self) -> Result<Vec<u8>, String> {
        self.bytes_called.store(true, Ordering::SeqCst);
        Err("dropped file bytes() must not be called".to_owned())
    }
}

fn test_services() -> ComposerServices {
    ComposerServices::new(Box::new(FakePicker {
        paths: Vec::new(),
        calls: Rc::new(Cell::new(0)),
    }))
}

fn harness(app: TestApp) -> Harness<'static, TestApp> {
    let harness = Harness::builder().allow_missing_glyphs().build_ui_state(
        |ui, state: &mut TestApp| {
            let output = show(ui, &mut state.composer, &state.env, &mut state.services);
            state.outputs.push(output);
        },
        app,
    );
    crate::app::install_system_fonts(&harness.ctx);
    harness
}

fn last_send(state: &TestApp) -> Option<SendRequest> {
    state
        .outputs
        .iter()
        .rev()
        .find_map(|output| output.send.clone())
}

fn last_stop(state: &TestApp) -> bool {
    state.outputs.iter().any(|output| output.stop)
}

fn last_open_settings(state: &TestApp) -> bool {
    state.outputs.iter().any(|output| output.open_settings)
}

fn last_open_budget_settings(state: &TestApp) -> bool {
    state
        .outputs
        .iter()
        .any(|output| output.open_budget_settings)
}

struct TestApp {
    composer: ComposerState,
    env: ComposerEnvironment,
    services: ComposerServices,
    outputs: Vec<ComposerOutput>,
}

impl TestApp {
    fn new(composer: ComposerState, env: ComposerEnvironment) -> Self {
        Self {
            composer,
            env,
            services: test_services(),
            outputs: Vec::new(),
        }
    }
}

#[test]
fn limits_map_from_config_with_fixed_pixel_cap() {
    let config = LimitsConfig {
        max_image_bytes: 123,
        max_images_per_message: 2,
        max_message_image_bytes: 456,
        ..LimitsConfig::default()
    };
    let limits = ComposerImageLimits::from(&config);
    assert_eq!(limits.max_image_bytes, 123);
    assert_eq!(limits.max_images_per_message, 2);
    assert_eq!(limits.max_message_image_bytes, 456);
    assert_eq!(limits.max_pixels, DEFAULT_MAX_PIXELS);
    assert_eq!(limits.max_images(), 2);
    let blob_limits = limits.blob_limits();
    assert_eq!(blob_limits.max_image_bytes, 123);
    assert_eq!(blob_limits.max_pixels, DEFAULT_MAX_PIXELS);
}

#[test]
fn byte_size_labels_are_human_readable() {
    assert_eq!(format_byte_size(0), "0 B");
    assert_eq!(format_byte_size(512), "512 B");
    assert_eq!(format_byte_size(1024), "1.0 KiB");
    assert_eq!(format_byte_size(1536), "1.5 KiB");
    assert_eq!(format_byte_size(1_048_576), "1.0 MiB");
    assert_eq!(format_byte_size(10_485_760), "10.0 MiB");
    assert_eq!(format_byte_size(1_073_741_824), "1.0 GiB");
}

#[test]
fn preview_caption_sanitizes_and_formats_metadata() {
    let bytes = png_header(640, 480);
    let env = env();
    let mut composer = ComposerState::new();
    composer
        .attach_candidates(vec![candidate(bytes, "shot\n\tname.png")], &env)
        .unwrap();
    let image = &composer.attachments()[0];
    assert_eq!(image.display_name(), "shot  name.png");
    assert_eq!(image.dimensions_label(), "640×480");
    assert_eq!(image.format_label(), "PNG");
    assert!(image.size_label().ends_with(" B"), "small fixture is bytes");
    assert_eq!(
        image.preview_caption(),
        format!("shot  name.png ({}, 640×480, PNG)", image.size_label())
    );
    assert_eq!(image.byte_len().get(), image.bytes().len() as u64);
    assert_eq!(image.width().get(), 640);
    assert_eq!(image.height().get(), 480);
    assert_eq!(image.media_type(), ImageMediaType::Png);
}

#[test]
fn long_untrusted_names_are_truncated() {
    let long = format!("{}.png", "a".repeat(200));
    let mut composer = ComposerState::new();
    composer
        .attach_candidates(vec![candidate(encoded_png(2, 1), &long)], &env())
        .unwrap();
    let name = composer.attachments()[0].display_name();
    assert_eq!(name.chars().count(), MAX_DISPLAY_NAME_CHARS + 1);
    assert!(name.ends_with('…'), "truncated name ends with ellipsis");
}

#[test]
fn accepts_png_jpeg_and_webp_by_magic_bytes_not_extension() {
    let env = env();
    let mut composer = ComposerState::new();
    composer
        .attach_candidates(
            vec![
                candidate(png_header(2, 1), "a.txt"),
                candidate(jpeg_header(3, 2), "b.bin"),
                candidate(webp_header(4, 5), "c.svg"),
            ],
            &env,
        )
        .unwrap();
    assert_eq!(composer.attachments().len(), 3);
    assert_eq!(composer.attachments()[0].media_type(), ImageMediaType::Png);
    assert_eq!(composer.attachments()[1].media_type(), ImageMediaType::Jpeg);
    assert_eq!(composer.attachments()[2].media_type(), ImageMediaType::Webp);
    assert_eq!(composer.attachments()[2].format_label(), "WebP");
    assert!(composer.inline_error().is_none(), "no inline error");
}

#[test]
fn rejects_svg_gif_and_corrupt_images_inline_without_attaching() {
    let env = env();
    let mut composer = ComposerState::new();
    composer.set_draft("keep me");
    for bad in [
        b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>".to_vec(),
        b"GIF89a\x01\x00\x01\x00\x00\x00\x00;".to_vec(),
    ] {
        let error = composer
            .attach_candidates(vec![candidate(bad, "bad")], &env)
            .unwrap_err();
        assert_eq!(error, ComposerError::Image(ImageError::UnsupportedFormat));
        assert_eq!(composer.inline_error(), Some(&error));
        assert!(
            composer.attachments().is_empty(),
            "rejected image not attached"
        );
        assert_eq!(composer.draft(), "keep me");
    }
    let error = composer
        .attach_candidates(
            vec![candidate(b"\x89PNG\r\n\x1a\n".to_vec(), "bad.png")],
            &env,
        )
        .unwrap_err();
    assert!(matches!(
        error,
        ComposerError::Image(ImageError::Invalid { .. })
    ));
    assert!(error.is_inline(), "invalid image is inline");
    assert_eq!(error.code(), "IMAGE_INVALID");
    assert!(
        composer.attachments().is_empty(),
        "invalid image not attached"
    );
}

#[test]
fn enforces_per_image_byte_limit() {
    let bytes = encoded_png(2, 1);
    let limits = ComposerImageLimits {
        max_image_bytes: u64::try_from(bytes.len() - 1).unwrap(),
        ..default_limits()
    };
    let env = env_with(limits);
    let mut composer = ComposerState::new();
    let error = composer
        .attach_candidates(vec![candidate(bytes, "big.png")], &env)
        .unwrap_err();
    assert_eq!(
        error,
        ComposerError::Image(ImageError::TooLarge {
            bytes: error_bytes(&error),
            max_bytes: limits.max_image_bytes,
        })
    );
    assert_eq!(error.code(), "IMAGE_TOO_LARGE");
    assert!(
        composer.attachments().is_empty(),
        "oversized image not attached"
    );
    assert_eq!(composer.inline_error(), Some(&error));
}

fn error_bytes(error: &ComposerError) -> u64 {
    match error {
        ComposerError::Image(ImageError::TooLarge { bytes, .. }) => *bytes,
        other => panic!("expected TooLarge, got {other}"),
    }
}

#[test]
fn enforces_max_images_per_message() {
    let limits = ComposerImageLimits {
        max_images_per_message: 1,
        ..default_limits()
    };
    let env = env_with(limits);
    let mut composer = ComposerState::new();
    composer
        .attach_candidates(vec![candidate(encoded_png(2, 1), "one.png")], &env)
        .unwrap();
    let error = composer
        .attach_candidates(vec![candidate(encoded_png(2, 1), "two.png")], &env)
        .unwrap_err();
    assert_eq!(
        error,
        ComposerError::Image(ImageError::TooMany {
            count: 2,
            max_count: 1,
        })
    );
    assert_eq!(error.code(), "IMAGE_TOO_MANY");
    assert_eq!(composer.attachments().len(), 1);
    assert_eq!(composer.inline_error(), Some(&error));
}

#[test]
fn enforces_max_message_image_bytes() {
    let one = encoded_png(2, 1);
    let two = encoded_png(3, 1);
    let one_len = u64::try_from(one.len()).unwrap();
    let two_len = u64::try_from(two.len()).unwrap();
    let limits = ComposerImageLimits {
        max_message_image_bytes: one_len.max(two_len),
        ..default_limits()
    };
    let env = env_with(limits);
    let mut composer = ComposerState::new();
    composer
        .attach_candidates(vec![candidate(one, "one.png")], &env)
        .unwrap();
    let error = composer
        .attach_candidates(vec![candidate(two, "two.png")], &env)
        .unwrap_err();
    assert_eq!(
        error,
        ComposerError::Image(ImageError::MessageTooLarge {
            bytes: one_len + two_len,
            max_bytes: limits.max_message_image_bytes,
        })
    );
    assert_eq!(error.code(), "IMAGE_MESSAGE_TOO_LARGE");
    assert_eq!(composer.attachments().len(), 1);
}

#[test]
fn batch_attach_keeps_valid_and_reports_first_error() {
    let env = env();
    let mut composer = ComposerState::new();
    let error = composer
        .attach_candidates(
            vec![
                candidate(encoded_png(2, 1), "good.png"),
                candidate(b"GIF89a".to_vec(), "bad.gif"),
                candidate(encoded_png(3, 1), "good2.png"),
            ],
            &env,
        )
        .unwrap_err();
    assert_eq!(error, ComposerError::Image(ImageError::UnsupportedFormat));
    assert_eq!(composer.attachments().len(), 2);
    assert_eq!(composer.inline_error(), Some(&error));
    composer
        .attach_candidates(vec![candidate(encoded_png(4, 1), "good3.png")], &env)
        .unwrap();
    assert!(
        composer.inline_error().is_none(),
        "success clears prior error"
    );
}

#[test]
fn image_input_false_gates_attach_and_send() {
    let env = ComposerEnvironment {
        image_input: false,
        ..env()
    };
    assert_eq!(env.image_attach_gate(), ImageAttachGate::CapabilityDisabled);
    assert_eq!(
        env.image_attach_gate().reason(),
        Some(IMAGE_INPUT_DISABLED_REASON)
    );
    let mut composer = ComposerState::new();
    let error = composer
        .attach_candidates(vec![candidate(encoded_png(2, 1), "a.png")], &env)
        .unwrap_err();
    assert_eq!(error, ComposerError::CapabilityUnsupported);
    assert_eq!(error.code(), "CAPABILITY_UNSUPPORTED");
    assert!(error.is_inline(), "capability error is inline");
    assert_eq!(composer.inline_error(), Some(&error));
    assert!(composer.attachments().is_empty(), "no image attached");
    composer.set_draft("hello");
    let sent = composer.submit(&env).unwrap();
    assert_eq!(sent.text, "hello");
    assert!(sent.images.is_empty(), "text-only send stays allowed");
}

#[test]
fn send_revalidates_limits_and_capability_after_attach() {
    let attach_env = env();
    let mut composer = ComposerState::new();
    composer.set_draft("look at this");
    composer
        .attach_candidates(vec![candidate(encoded_png(2, 1), "shot.png")], &attach_env)
        .unwrap();
    let strict_env = ComposerEnvironment {
        limits: ComposerImageLimits {
            max_image_bytes: 8,
            ..default_limits()
        },
        ..attach_env
    };
    let error = composer.submit(&strict_env).unwrap_err();
    assert_eq!(error.code(), "IMAGE_TOO_LARGE");
    assert_eq!(composer.inline_error(), Some(&error));
    assert_eq!(composer.draft(), "look at this");
    assert_eq!(composer.attachments().len(), 1);
    let no_capability = ComposerEnvironment {
        image_input: false,
        ..attach_env
    };
    let error = composer.submit(&no_capability).unwrap_err();
    assert_eq!(error, ComposerError::CapabilityUnsupported);
    assert_eq!(composer.draft(), "look at this");
    assert_eq!(composer.attachments().len(), 1);
    let sent = composer.submit(&attach_env).unwrap();
    assert_eq!(sent.text, "look at this");
    assert_eq!(sent.images.len(), 1);
    assert_eq!(sent.images[0].name.as_deref(), Some("shot.png"));
    assert!(composer.draft().is_empty(), "draft cleared after send");
    assert!(
        composer.attachments().is_empty(),
        "attachments cleared after send"
    );
    assert!(composer.inline_error().is_none(), "no inline error");
}

#[test]
fn image_only_send_is_allowed() {
    let env = env();
    let mut composer = ComposerState::new();
    let bytes = encoded_png(2, 1);
    composer
        .attach_candidates(vec![candidate(bytes.clone(), "only.png")], &env)
        .unwrap();
    let sent = composer.submit(&env).unwrap();
    assert!(sent.text.is_empty(), "image-only text is empty");
    assert_eq!(sent.images.len(), 1);
    assert_eq!(sent.images[0].bytes, bytes);
    assert_eq!(sent.images[0].name.as_deref(), Some("only.png"));
}

#[test]
fn empty_message_is_rejected_without_inline_error() {
    let env = env();
    let mut composer = ComposerState::new();
    composer.set_draft("   \n");
    let error = composer.submit(&env).unwrap_err();
    assert_eq!(error, ComposerError::Empty);
    assert!(
        composer.inline_error().is_none(),
        "empty is not inline error"
    );
    assert_eq!(composer.draft(), "   \n", "draft preserved");
}

#[test]
fn active_work_turns_send_into_stop_for_every_state() {
    let active = [
        WorkState::Streaming,
        WorkState::RetryWait,
        WorkState::ProgramRunning,
        WorkState::ShellRunning,
        WorkState::AwaitingApproval,
        WorkState::Compacting,
        WorkState::ModelDiscovery,
    ];
    for work in active {
        assert!(work.is_active(), "{work:?} is active");
        let env = ComposerEnvironment { work, ..env() };
        assert_eq!(env.primary_mode(), ComposerMode::Stop);
        assert_eq!(env.image_attach_gate(), ImageAttachGate::WorkActive);
        let mut composer = ComposerState::new();
        composer.set_draft("later");
        assert_eq!(composer.submit(&env).unwrap_err(), ComposerError::Busy);
        assert_eq!(composer.draft(), "later", "draft kept while active");
    }
    assert!(!WorkState::Idle.is_active(), "idle is not active");
    assert_eq!(env().primary_mode(), ComposerMode::Send);
    let closed = ComposerEnvironment {
        work: WorkState::Closed,
        ..env()
    };
    assert_eq!(
        closed.primary_mode(),
        ComposerMode::Disabled(DisabledReason::SessionClosed)
    );
    assert!(!WorkState::Closed.is_active(), "closed is not active work");
}

#[test]
fn waiting_for_children_shows_stop_and_allows_steering_send() {
    assert_eq!(
        WorkState::from_session_status(SessionStatus::WaitingForChildren { running: 2 }),
        WorkState::WaitingForChildren
    );
    assert_eq!(
        WorkState::WaitingForChildren.status_label(),
        "waiting on subagents"
    );
    let waiting = ComposerEnvironment {
        work: WorkState::WaitingForChildren,
        ..env()
    };
    assert_eq!(waiting.primary_mode(), ComposerMode::Stop);
    assert!(waiting.can_submit(), "steering remains available");
    let mut app = TestApp::new(ComposerState::new(), waiting);
    app.composer.request_focus();
    let mut harness = harness(app);
    harness.run();
    assert!(
        harness.query_by_label("Stop").is_some(),
        "WaitingForChildren exposes the active Stop control"
    );
    harness.event(Event::Text("steer now".to_owned()));
    harness.run();
    harness.key_press(Key::Enter);
    harness.run();
    let sent = last_send(harness.state()).expect("steering message sends");
    assert_eq!(sent.text, "steer now");
    assert!(
        !last_stop(harness.state()),
        "Enter sends a steering message instead of stopping"
    );
}

#[test]
fn missing_provider_model_disables_composer_with_settings_reason() {
    let env = ComposerEnvironment {
        provider_model_configured: false,
        ..env()
    };
    assert_eq!(
        env.primary_mode(),
        ComposerMode::Disabled(DisabledReason::NoProviderModel)
    );
    assert_eq!(env.image_attach_gate(), ImageAttachGate::NoProviderModel);
    assert_eq!(
        env.image_attach_gate().reason(),
        Some(NO_PROVIDER_MODEL_REASON)
    );
    let mut composer = ComposerState::new();
    composer.set_draft("hello");
    assert_eq!(
        composer.submit(&env).unwrap_err(),
        ComposerError::NoProviderModel
    );
    assert_eq!(composer.draft(), "hello");
    let active_without_config = ComposerEnvironment {
        work: WorkState::ModelDiscovery,
        ..env
    };
    assert_eq!(active_without_config.primary_mode(), ComposerMode::Stop);
}

#[test]
fn session_status_maps_to_work_state_and_labels() {
    assert_eq!(
        WorkState::from_session_status(SessionStatus::Idle),
        WorkState::Idle
    );
    assert_eq!(
        WorkState::from_session_status(SessionStatus::RunningTurn),
        WorkState::Streaming
    );
    assert_eq!(
        WorkState::from_session_status(SessionStatus::AwaitingApproval),
        WorkState::AwaitingApproval
    );
    assert_eq!(
        WorkState::from_session_status(SessionStatus::Compacting),
        WorkState::Compacting
    );
    assert_eq!(
        WorkState::from_session_status(SessionStatus::Closed),
        WorkState::Closed
    );
    assert_eq!(WorkState::Idle.status_label(), "idle");
    assert_eq!(WorkState::Streaming.status_label(), "streaming");
    assert_eq!(WorkState::RetryWait.status_label(), "retrying");
    assert_eq!(WorkState::ProgramRunning.status_label(), "running");
    assert_eq!(WorkState::ShellRunning.status_label(), "running");
    assert_eq!(
        WorkState::AwaitingApproval.status_label(),
        "awaiting approval"
    );
    assert_eq!(WorkState::Compacting.status_label(), "compacting");
    assert_eq!(
        WorkState::ModelDiscovery.status_label(),
        "discovering models"
    );
    assert_eq!(WorkState::Closed.status_label(), "closed");
}

#[test]
fn keyboard_shortcut_mapping_covers_send_newline_and_stop() {
    let idle = env();
    let composer = ComposerState::new();
    assert_eq!(
        composer.shortcut_action(ComposerKey::Enter, &idle),
        ComposerKeyAction::Send
    );
    assert_eq!(
        composer.shortcut_action(ComposerKey::ShiftEnter, &idle),
        ComposerKeyAction::InsertNewline
    );
    assert_eq!(
        composer.shortcut_action(ComposerKey::Escape, &idle),
        ComposerKeyAction::None
    );
    let active = ComposerEnvironment {
        work: WorkState::Streaming,
        ..idle
    };
    assert_eq!(
        composer.shortcut_action(ComposerKey::Enter, &active),
        ComposerKeyAction::None
    );
    assert_eq!(
        composer.shortcut_action(ComposerKey::ShiftEnter, &active),
        ComposerKeyAction::None
    );
    assert_eq!(
        composer.shortcut_action(ComposerKey::Escape, &active),
        ComposerKeyAction::Stop
    );
    let disabled = ComposerEnvironment {
        provider_model_configured: false,
        ..idle
    };
    assert_eq!(
        composer.shortcut_action(ComposerKey::Enter, &disabled),
        ComposerKeyAction::None
    );
}

#[test]
fn ime_composition_blocks_enter_until_commit() {
    let env = env();
    let mut composer = ComposerState::new();
    composer.observe_ime(&Event::Ime(ImeEvent::Preedit {
        text: "ni".to_owned(),
        active_range_chars: None,
    }));
    assert!(composer.is_ime_composing(), "preedit activates composition");
    assert_eq!(
        composer.shortcut_action(ComposerKey::Enter, &env),
        ComposerKeyAction::None
    );
    composer.observe_ime(&Event::Ime(ImeEvent::Commit("你好".to_owned())));
    assert!(!composer.is_ime_composing(), "commit ends composition");
    assert_eq!(
        composer.shortcut_action(ComposerKey::Enter, &env),
        ComposerKeyAction::Send
    );
    composer.observe_ime(&Event::Ime(ImeEvent::Preedit {
        text: String::new(),
        active_range_chars: None,
    }));
    assert!(!composer.is_ime_composing(), "empty preedit dismisses");
}

#[test]
fn picker_reads_temp_file_and_uses_injected_service() {
    let bytes = encoded_png(2, 1);
    let (_temp, path) = temp_file(&bytes, "picked.png");
    let calls = Rc::new(Cell::new(0));
    let mut picker = FakePicker {
        paths: vec![path.clone()],
        calls: Rc::clone(&calls),
    };
    let env = env();
    let mut composer = ComposerState::new();
    composer.attach_from_picker(&mut picker, &env).unwrap();
    assert_eq!(calls.get(), 1);
    assert_eq!(composer.attachments().len(), 1);
    assert_eq!(composer.attachments()[0].name(), Some("picked.png"));
    assert_eq!(composer.attachments()[0].bytes(), bytes.as_slice());
    let disabled = ComposerEnvironment {
        image_input: false,
        ..env
    };
    let error = composer
        .attach_from_picker(&mut picker, &disabled)
        .unwrap_err();
    assert_eq!(error, ComposerError::CapabilityUnsupported);
    assert_eq!(calls.get(), 1, "disabled gate never opens the picker");
}

#[test]
fn picker_cancelled_is_not_an_error() {
    let calls = Rc::new(Cell::new(0));
    let mut picker = FakePicker {
        paths: Vec::new(),
        calls,
    };
    let mut composer = ComposerState::new();
    composer.attach_from_picker(&mut picker, &env()).unwrap();
    assert!(composer.attachments().is_empty(), "no image attached");
    assert!(composer.inline_error().is_none(), "no inline error");
}

#[test]
fn dropped_file_transform_reads_path_bounded_and_never_calls_bytes() {
    let bytes = encoded_png(2, 1);
    let (_temp, path) = temp_file(&bytes, "dropped.png");
    let bytes_called = Arc::new(AtomicBool::new(false));
    let handle: egui::DroppedFileHandle = Arc::new(FakeDroppedFile {
        path: path.clone(),
        bytes_called: Arc::clone(&bytes_called),
    });
    let candidates = dropped_file_candidates(std::slice::from_ref(&handle));
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].name(), Some("dropped.png"));
    assert_eq!(candidates[0].path(), Some(path.as_path()));
    let env = env();
    let mut composer = ComposerState::new();
    composer
        .attach_dropped_files(std::slice::from_ref(&handle), &env)
        .unwrap();
    assert!(
        !bytes_called.load(Ordering::SeqCst),
        "bytes() is never used"
    );
    assert_eq!(composer.attachments().len(), 1);
    assert_eq!(composer.attachments()[0].bytes(), bytes.as_slice());
}

#[test]
fn dropped_file_missing_path_reports_unreadable_inline() {
    let bytes_called = Arc::new(AtomicBool::new(false));
    let handle: egui::DroppedFileHandle = Arc::new(FakeDroppedFile {
        path: PathBuf::from("/definitely/missing/image.png"),
        bytes_called,
    });
    let mut composer = ComposerState::new();
    let error = composer
        .attach_dropped_files(&[handle], &env())
        .unwrap_err();
    assert_eq!(error.code(), "IMAGE_UNREADABLE");
    assert!(error.is_inline(), "unreadable is inline");
    assert_eq!(composer.inline_error(), Some(&error));
    assert!(composer.attachments().is_empty(), "no image attached");
}

#[test]
fn rgba_png_encoding_rejects_mismatched_lengths() {
    let mismatch = encode_rgba_to_png(2, 1, &[0; 4]).unwrap_err();
    assert_eq!(mismatch.code(), "IMAGE_INVALID");
}

#[test]
fn color_image_paste_event_encodes_to_png() {
    let env = env();
    let color = ColorImage::from_rgba_unmultiplied([2, 1], &[255, 0, 0, 255, 0, 255, 0, 128]);
    let png = encode_color_image_png(&color, &env.limits).unwrap();
    let metadata = validate_image(&png, &BlobLimits::default()).unwrap();
    assert_eq!(metadata.media_type, ImageMediaType::Png);
    assert_eq!(metadata.width.get(), 2);
    assert_eq!(metadata.height.get(), 1);
    let mut composer = ComposerState::new();
    composer.attach_paste_image(&color, &env).unwrap();
    assert_eq!(composer.attachments().len(), 1);
    assert_eq!(composer.attachments()[0].display_name(), "pasted image");
}

#[test]
fn preview_decode_bounds_thumbnail_and_rejects_garbage() {
    let small = encoded_png(2, 1);
    let preview = decode_preview(&small).unwrap();
    assert_eq!(preview.resolution(), [2, 1]);
    let large = encoded_png(300, 180);
    let preview = decode_preview(&large).unwrap();
    let [width, height] = preview.resolution();
    assert_eq!(width, 256);
    assert!(
        height <= usize::try_from(PREVIEW_MAX_EDGE).unwrap(),
        "thumbnail fits within the preview edge"
    );
    assert!((153..=154).contains(&height), "aspect ratio preserved");
    assert!(
        decode_preview(b"not an image").is_none(),
        "garbage has no preview"
    );
    assert!(
        decode_preview(&png_header(10, 10)).is_none(),
        "header-only fails decode"
    );
}

#[test]
fn preview_from_color_image_bounds_and_preserves_aspect() {
    let small = ColorImage::from_rgba_unmultiplied([2, 1], &[255, 0, 0, 255, 0, 255, 0, 255]);
    let preview = preview_from_color_image(&small);
    assert_eq!(preview.resolution(), [2, 1]);

    let large = ColorImage::from_rgba_unmultiplied([600, 360], &vec![128; 600 * 360 * 4]);
    let preview = preview_from_color_image(&large);
    let [width, height] = preview.resolution();
    assert_eq!(width, 256);
    assert!(
        (153..=154).contains(&height),
        "aspect ratio preserved: {height}"
    );
}

#[test]
fn pasted_attachment_carries_its_content_digest() {
    let env = env();
    let color = ColorImage::from_rgba_unmultiplied([2, 1], &[255, 0, 0, 255, 0, 255, 0, 255]);
    let mut composer = ComposerState::new();
    composer.attach_paste_image(&color, &env).unwrap();
    let attachment = &composer.attachments()[0];
    assert_eq!(
        attachment.digest(),
        Sha256Digest::from_bytes(attachment.bytes()),
        "the staged digest matches the encoded bytes"
    );
}

#[test]
fn remove_attachment_by_index() {
    let env = env();
    let mut composer = ComposerState::new();
    composer
        .attach_candidates(
            vec![
                candidate(encoded_png(2, 1), "one.png"),
                candidate(encoded_png(3, 1), "two.png"),
            ],
            &env,
        )
        .unwrap();
    let removed = composer.remove_attachment(0).unwrap();
    assert_eq!(removed.name(), Some("one.png"));
    assert_eq!(composer.attachments().len(), 1);
    assert_eq!(composer.attachments()[0].name(), Some("two.png"));
    assert!(
        composer.remove_attachment(5).is_none(),
        "out of range is None"
    );
}

#[test]
fn bounded_file_read_rejects_oversized_without_full_read() {
    let bytes = encoded_png(2, 1);
    let (_temp, path) = temp_file(&bytes, "big.png");
    let error = read_image_file_bounded(&path, 4).unwrap_err();
    assert!(matches!(
        error,
        ComposerError::Image(ImageError::TooLarge { .. })
    ));
    assert_eq!(error.code(), "IMAGE_TOO_LARGE");
    let read = read_image_file_bounded(&path, 1024).unwrap();
    assert_eq!(read, bytes);
}

#[test]
fn middle_click_paste_inserts_the_primary_selection_at_the_click() {
    // X11/Wayland middle-click paste arrives as `Event::MiddleClickPaste` from the platform
    // integration; the draft `TextEdit` must accept it at the click position like any paste.
    let mut app = TestApp::new(ComposerState::new(), env());
    app.composer.request_focus();
    let mut harness = harness(app);
    harness.run();
    harness.event(Event::Text("hello world".to_owned()));
    harness.run();
    let click_pos = harness
        .get_by_role(egui::accesskit::Role::MultilineTextInput)
        .rect()
        .center();
    harness.hover_at(click_pos);
    harness.run();
    harness.event(Event::MiddleClickPaste {
        pos: click_pos,
        text: "PRIMARY".to_owned(),
    });
    harness.run();
    let draft = harness.state().composer.draft();
    assert!(
        draft.contains("PRIMARY"),
        "middle-click paste must insert the primary selection: {draft:?}"
    );
    assert!(
        draft.contains("hello world") || (draft.contains("hello") && draft.contains("world")),
        "middle-click paste must keep the existing draft: {draft:?}"
    );
}

#[test]
fn large_draft_scrolls_inside_a_capped_composer_area() {
    let mut app = TestApp::new(ComposerState::new(), env());
    app.composer.set_draft(
        (0..400)
            .map(|index| format!("{index}. pasted prompt line\n"))
            .collect::<String>(),
    );
    let mut harness = Harness::builder()
        .with_size(egui::vec2(900.0, 700.0))
        .allow_missing_glyphs()
        .build_ui_state(
            |ui, state: &mut TestApp| {
                let output = show(ui, &mut state.composer, &state.env, &mut state.services);
                state.outputs.push(output);
            },
            app,
        );
    crate::app::install_system_fonts(&harness.ctx);
    harness.run();
    let send = harness.get_by_label("Send").rect();
    assert!(
        send.bottom() <= 700.0,
        "a large draft must not grow the composer past the viewport: {send:?}"
    );
}

#[test]
fn enter_key_sends_and_shift_enter_inserts_newline() {
    let mut app = TestApp::new(ComposerState::new(), env());
    app.composer.request_focus();
    let mut harness = harness(app);
    harness.run();
    harness.event(Event::Text("line1".to_owned()));
    harness.run();
    harness.key_press_modifiers(Modifiers::SHIFT, Key::Enter);
    harness.run();
    assert_eq!(harness.state().composer.draft(), "line1\n");
    assert!(
        last_send(harness.state()).is_none(),
        "shift+enter does not send"
    );
    harness.event(Event::Text("line2".to_owned()));
    harness.run();
    harness.key_press(Key::Enter);
    harness.run();
    let sent = last_send(harness.state()).expect("enter sends");
    assert_eq!(sent.text, "line1\nline2");
    assert!(sent.images.is_empty(), "text-only send has no images");
    assert!(
        harness.state().composer.draft().is_empty(),
        "draft cleared after send"
    );
}

#[test]
fn ime_commit_then_enter_sends_cjk_and_preedit_blocks_send() {
    let mut app = TestApp::new(ComposerState::new(), env());
    app.composer.request_focus();
    let mut harness = harness(app);
    harness.run();
    harness.event(Event::Ime(ImeEvent::Preedit {
        text: "ni".to_owned(),
        active_range_chars: None,
    }));
    harness.run();
    harness.key_press(Key::Enter);
    harness.run();
    assert!(
        last_send(harness.state()).is_none(),
        "enter during preedit does not send"
    );
    harness.event(Event::Ime(ImeEvent::Commit("你好".to_owned())));
    harness.run();
    harness.key_press(Key::Enter);
    harness.run();
    let sent = last_send(harness.state()).expect("enter after commit sends");
    assert_eq!(sent.text, "你好");
}

#[test]
fn escape_stops_active_work_without_confirmation_and_is_inert_when_idle() {
    let idle_app = TestApp::new(ComposerState::new(), env());
    let mut idle = harness(idle_app);
    idle.run();
    idle.key_press(Key::Escape);
    idle.run();
    assert!(!last_stop(idle.state()), "escape does nothing while idle");

    let active_env = ComposerEnvironment {
        work: WorkState::AwaitingApproval,
        ..env()
    };
    let active_app = TestApp::new(ComposerState::new(), active_env);
    let mut active = harness(active_app);
    active.run();
    active.key_press(Key::Escape);
    active.run();
    assert!(last_stop(active.state()), "escape stops immediately");
}

#[test]
fn stop_button_replaces_send_for_active_work() {
    let active_env = ComposerEnvironment {
        work: WorkState::Compacting,
        ..env()
    };
    let app = TestApp::new(ComposerState::new(), active_env);
    let mut harness = harness(app);
    harness.run();
    harness.get_by_label("Stop").click();
    harness.run();
    assert!(last_stop(harness.state()), "stop button stops");
    assert!(
        harness.query_by_label("Send").is_none(),
        "no Send button while active"
    );
}

#[test]
fn disabled_composer_without_provider_model_links_to_settings() {
    let disabled_env = ComposerEnvironment {
        provider_model_configured: false,
        ..env()
    };
    let mut app = TestApp::new(ComposerState::new(), disabled_env);
    app.composer.set_draft("cannot send");
    app.composer.request_focus();
    let mut harness = harness(app);
    harness.run();
    assert!(
        harness
            .query_by_label_contains(NO_PROVIDER_MODEL_REASON)
            .is_some(),
        "disabled composer explains the Settings reason"
    );
    assert!(
        harness.query_by_label("Open Settings").is_some(),
        "disabled composer links to Settings"
    );
    harness.key_press(Key::Enter);
    harness.run();
    assert!(
        last_send(harness.state()).is_none(),
        "disabled composer never sends"
    );
    assert_eq!(harness.state().composer.draft(), "cannot send");
}

#[test]
fn disabled_composer_settings_button_requests_open_settings() {
    let disabled_env = ComposerEnvironment {
        provider_model_configured: false,
        ..env()
    };
    let app = TestApp::new(ComposerState::new(), disabled_env);
    let mut harness = harness(app);
    harness.run();
    harness.get_by_label("Open Settings").click();
    harness.run();
    assert!(
        last_open_settings(harness.state()),
        "settings link opens Settings"
    );
}

#[test]
fn zero_input_budget_warns_before_send_and_links_to_budget_settings() {
    let zero_env = ComposerEnvironment {
        effective_input_tokens: 0,
        ..env()
    };
    let mut app = TestApp::new(ComposerState::new(), zero_env);
    app.composer.set_draft("send me");
    let mut harness = harness(app);
    harness.run();
    assert!(
        harness
            .query_by_label_contains(NO_INPUT_BUDGET_REASON)
            .is_some(),
        "zero input budget is surfaced in the composer before sending"
    );
    harness.get_by_label("Open budget settings").click();
    harness.run();
    assert!(
        last_open_budget_settings(harness.state()),
        "recovery button opens the budget preview"
    );
    assert!(
        harness.query_by_label("Send").is_some(),
        "deliberate zero-budget settings are not blocked automatically"
    );
}

#[test]
fn capability_disabled_shows_settings_reason_and_disables_attach() {
    let picker_calls = Rc::new(Cell::new(0));
    let services = ComposerServices::new(Box::new(FakePicker {
        paths: Vec::new(),
        calls: Rc::clone(&picker_calls),
    }));
    let disabled_env = ComposerEnvironment {
        image_input: false,
        ..env()
    };
    let mut app = TestApp::new(ComposerState::new(), disabled_env);
    app.services = services;
    let mut harness = harness(app);
    harness.run();
    assert!(
        harness
            .query_by_label_contains("Enable image_input")
            .is_some(),
        "capability reason points to Settings"
    );
    harness.get_by_label("Attach images").click();
    harness.get_by_label("Open Settings").click();
    harness.run();
    assert_eq!(picker_calls.get(), 0, "disabled attach never opens picker");
    assert!(
        harness.state().composer.attachments().is_empty(),
        "no image attached"
    );
    assert!(
        last_open_settings(harness.state()),
        "capability reason links to Settings"
    );
}

#[test]
fn danger_mode_tooltip_opens_only_while_picking_a_mode() {
    use crate::paradox_tooltip::{ParadoxTooltipState, TooltipData};
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;

    struct TipApp {
        composer: ComposerState,
        env: ComposerEnvironment,
        services: ComposerServices,
        tips: ParadoxTooltipState,
    }

    let app = TipApp {
        composer: ComposerState::new(),
        env: env(),
        services: test_services(),
        tips: ParadoxTooltipState::default(),
    };
    let mut harness = Harness::builder().allow_missing_glyphs().build_ui_state(
        |ui, state: &mut TipApp| {
            let theme = crate::os_theme::HarutalTheme::from_ctx_arc(ui.ctx());
            let _ = show_with_footer(
                ui,
                &mut state.composer,
                &state.env,
                None,
                &mut state.services,
                Some(ComposerFooterControls {
                    permission_mode: PermissionMode::DangerFullAccess,
                    active_provider: None,
                    active_model: None,
                    model_options: &[],
                    active_reasoning: None,
                    reasoning_levels: &[],
                    tooltips: Some(&mut state.tips),
                    skill_suggestions_count: 0,
                    skill_suggestions_open: false,
                    skills_catalog: None,
                    can_compact_session: false,
                }),
            );
            let data = TooltipData {
                last_input_tokens: None,
                last_cached_input_tokens: None,
                session_cache: harutal_core::compaction::CacheUsage::default(),
                since_compaction_cache: harutal_core::compaction::CacheUsage::default(),
                effective_input_tokens: 0,
                context_window: 1_000_000,
                output_limit_tokens: 128_000,
                policy: harutal_core::compaction::CompactionPolicy::default(),
                idle: true,
                full_compaction: crate::context_meter::FullCompactionState::Idle,
                summaries_count: 0,
                summaries_chars: 0,
                provider: None,
                model: None,
                model_display: None,
                reasoning: None,
                stateful_responses: false,
                response_state_mode: "stateless",
                detected_response_state: None,
                agents_md_files: Vec::new(),
                agents_md_chars: 0,
                workspace_path: None,
                session_count: 0,
                max_image_bytes: 0,
                max_images_per_message: 0,
                max_message_image_bytes: 0,
            };
            let _ = state.tips.show(ui.ctx(), &theme, &data);
        },
        app,
    );
    crate::app::install_system_fonts(&harness.ctx);
    harness.step();

    let hover_dwell = |harness: &mut Harness<'static, TipApp>| {
        for _ in 0..25 {
            harness.step();
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        harness.step();
    };

    harness
        .get_by_label("Permission: danger-full-access")
        .hover();
    hover_dwell(&mut harness);
    assert!(
        !harness.state().tips.is_open(),
        "the closed permission selector only states the mode; no card pops up while working"
    );

    harness
        .get_by_label("Permission: danger-full-access")
        .click();
    harness.step();
    harness.step();
    let option = harness
        .query_all_by_label("danger-full-access")
        .last()
        .expect("danger-full-access option in the open dropdown");
    option.hover();
    hover_dwell(&mut harness);
    assert!(
        harness.state().tips.is_open(),
        "picking danger-full-access explains the mode"
    );
    assert!(
        harness.query_by_label_contains("Still denied").is_some(),
        "the card names what the mode still denies"
    );
}

#[test]
fn model_picker_has_no_hover_card_and_option_cards_open_beside_the_menu() {
    use crate::paradox_tooltip::{ParadoxTooltipState, TooltipData};
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;

    struct TipApp {
        composer: ComposerState,
        env: ComposerEnvironment,
        services: ComposerServices,
        tips: ParadoxTooltipState,
    }

    let app = TipApp {
        composer: ComposerState::new(),
        env: env(),
        services: test_services(),
        tips: ParadoxTooltipState::default(),
    };
    let mut harness = Harness::builder().allow_missing_glyphs().build_ui_state(
        |ui, state: &mut TipApp| {
            let theme = crate::os_theme::HarutalTheme::from_ctx_arc(ui.ctx());
            let mock_provider = ProviderId::try_new("mock".to_owned()).unwrap();
            let model_a = ModelId::try_new("model-a".to_owned()).unwrap();
            let model_b = ModelId::try_new("model-b".to_owned()).unwrap();
            let options = [
                ComposerModelOption {
                    provider: mock_provider.clone(),
                    provider_name: "Mock".to_owned(),
                    model: model_a.clone(),
                    display_name: "model-a".to_owned(),
                },
                ComposerModelOption {
                    provider: mock_provider.clone(),
                    provider_name: "Mock".to_owned(),
                    model: model_b,
                    display_name: "model-b".to_owned(),
                },
            ];
            let _ = show_with_footer(
                ui,
                &mut state.composer,
                &state.env,
                None,
                &mut state.services,
                Some(ComposerFooterControls {
                    permission_mode: PermissionMode::WorkspaceWrite,
                    active_provider: Some(&mock_provider),
                    active_model: Some(&model_a),
                    model_options: &options,
                    active_reasoning: None,
                    reasoning_levels: &[],
                    tooltips: Some(&mut state.tips),
                    skill_suggestions_count: 0,
                    skill_suggestions_open: false,
                    skills_catalog: None,
                    can_compact_session: false,
                }),
            );
            let data = TooltipData {
                last_input_tokens: None,
                last_cached_input_tokens: None,
                session_cache: harutal_core::compaction::CacheUsage::default(),
                since_compaction_cache: harutal_core::compaction::CacheUsage::default(),
                effective_input_tokens: 0,
                context_window: 1_000_000,
                output_limit_tokens: 128_000,
                policy: harutal_core::compaction::CompactionPolicy::default(),
                idle: true,
                full_compaction: crate::context_meter::FullCompactionState::Idle,
                summaries_count: 0,
                summaries_chars: 0,
                provider: Some("mock"),
                model: Some("model-a"),
                model_display: Some("model-a".to_owned()),
                reasoning: None,
                stateful_responses: false,
                response_state_mode: "stateless",
                detected_response_state: None,
                agents_md_files: Vec::new(),
                agents_md_chars: 0,
                workspace_path: None,
                session_count: 0,
                max_image_bytes: 0,
                max_images_per_message: 0,
                max_message_image_bytes: 0,
            };
            let _ = state.tips.show(ui.ctx(), &theme, &data);
        },
        app,
    );
    crate::app::install_system_fonts(&harness.ctx);
    harness.step();

    let hover_dwell = |harness: &mut Harness<'static, TipApp>| {
        for _ in 0..25 {
            harness.step();
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        harness.step();
    };

    harness.get_by_label("Model: mock / model-a").hover();
    hover_dwell(&mut harness);
    assert!(
        !harness.state().tips.is_open(),
        "the closed model picker shows no hover card"
    );

    harness.get_by_label("Model: mock / model-a").click();
    harness.step();
    harness.step();
    harness.get_by_label("Model: mock / model-a").hover();
    hover_dwell(&mut harness);
    assert!(
        !harness.state().tips.is_open(),
        "the open model picker itself shows no hover card over its options"
    );

    let option = harness.get_by_label("model-b");
    let option_rect = option.rect();
    option.hover();
    hover_dwell(&mut harness);
    assert!(
        harness.state().tips.is_open(),
        "hovering a model option explains the response state"
    );
    assert!(
        harness.query_by_label_contains("Responses state").is_some(),
        "the option card names the Responses state"
    );
    let card = harness.state().tips.layer_rect(0).expect("hover card rect");
    assert!(
        card.right() <= option_rect.left() || card.left() >= option_rect.right(),
        "the hover card must sit to the left or right of the option so picking is never blocked: card={card:?}, option={option_rect:?}"
    );
}

#[test]
fn staged_image_preview_renders_without_a_privacy_notice() {
    let env = env();
    let mut composer = ComposerState::new();
    composer.set_draft("see this");
    composer
        .attach_candidates(vec![candidate(encoded_png(2, 1), "shot.png")], &env)
        .unwrap();
    let app = TestApp::new(composer, env);
    let mut harness = harness(app);
    harness.run();
    assert!(
        harness
            .query_by_label_contains("leave this device")
            .is_none(),
        "sending images to the configured provider is presumed, not warned about"
    );
    assert!(
        harness.query_by_label_contains("shot.png").is_some(),
        "preview shows name"
    );
    assert!(
        harness.query_by_label_contains("2×1").is_some(),
        "preview shows dimensions"
    );
    assert!(
        harness.query_by_label_contains("PNG").is_some(),
        "preview shows format"
    );
    assert!(
        harness.query_by_label("Remove").is_some(),
        "preview has remove control"
    );
}

#[test]
fn clicking_staged_image_thumbnail_requests_full_size_preview() {
    let env = env();
    let mut composer = ComposerState::new();
    composer
        .attach_candidates(vec![candidate(encoded_png(2, 1), "shot.png")], &env)
        .unwrap();
    let app = TestApp::new(composer, env);
    let mut harness = harness(app);
    harness.run();
    harness.get_by_label("Inspect attached image").click();
    harness.run();
    let preview = harness
        .state()
        .outputs
        .iter()
        .rev()
        .find_map(|output| output.preview_attachment.clone())
        .expect("clicking the attached image requests a full-size preview");
    assert_eq!(preview.name(), Some("shot.png"));
    assert_eq!(preview.media_type(), ImageMediaType::Png);
    assert_eq!(preview.width().get(), 2);
    assert_eq!(preview.height().get(), 1);
}

#[test]
fn rejected_image_renders_inline_error_and_never_sends() {
    let env = env();
    let mut composer = ComposerState::new();
    composer.request_focus();
    let error = composer
        .attach_candidates(vec![candidate(b"GIF89a".to_vec(), "bad.gif")], &env)
        .unwrap_err();
    assert_eq!(error.code(), "IMAGE_UNSUPPORTED_FORMAT");
    let app = TestApp::new(composer, env);
    let mut harness = harness(app);
    harness.run();
    assert!(
        harness
            .query_by_label_contains("IMAGE_UNSUPPORTED_FORMAT")
            .is_some()
    );
    harness.key_press(Key::Enter);
    harness.run();
    assert!(
        last_send(harness.state()).is_none(),
        "rejected input never sends"
    );
    assert!(
        harness.state().composer.attachments().is_empty(),
        "no image attached"
    );
}

#[test]
fn paste_image_event_attaches_when_text_edit_focused() {
    let mut app = TestApp::new(ComposerState::new(), env());
    app.composer.request_focus();
    let mut harness = harness(app);
    harness.run();
    let image = ColorImage::from_rgba_unmultiplied([2, 1], &[255, 0, 0, 255, 0, 255, 0, 255]);
    harness.event(Event::PasteImage(Arc::new(image)));
    harness.run();
    assert_eq!(harness.state().composer.attachments().len(), 1);
    assert_eq!(
        harness.state().composer.attachments()[0].media_type(),
        ImageMediaType::Png
    );
}

#[test]
fn large_paste_is_encoded_off_thread_and_stages_when_ready() {
    let env = env();
    let mut state = ComposerState::new();
    let mut services = test_services();
    let ctx = egui::Context::default();
    // Above the inline-encode threshold, so the encode runs on a worker thread.
    let image = Arc::new(ColorImage::from_rgba_unmultiplied(
        [1200, 1200],
        &vec![90; 1200 * 1200 * 4],
    ));
    services.start_paste_encode(&ctx, None, Arc::clone(&image), env.limits);
    assert!(services.has_pending_paste(), "the encode is in flight");
    assert!(
        state.attachments().is_empty(),
        "nothing is staged until the worker finishes"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while services.has_pending_paste() && std::time::Instant::now() < deadline {
        services.poll_paste_results(None, &mut state, &env);
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!services.has_pending_paste(), "the worker finished");
    assert_eq!(state.attachments().len(), 1);
    assert_eq!(state.attachments()[0].width().get(), 1200);
    assert_eq!(state.attachments()[0].height().get(), 1200);
    assert_eq!(state.attachments()[0].media_type(), ImageMediaType::Png);
    assert_eq!(state.attachments()[0].display_name(), "pasted image");
    assert!(
        services
            .primed_previews
            .contains_key(&state.attachments()[0].digest()),
        "the worker's thumbnail is primed so the chip never decodes the PNG"
    );
}

#[test]
fn large_attachment_decodes_its_preview_off_the_ui_thread() {
    let env = env();
    let mut composer = ComposerState::new();
    composer
        .attach_candidates(vec![candidate(encoded_png(1200, 1200), "shot.png")], &env)
        .unwrap();
    let mut services = test_services();
    let ctx = egui::Context::default();
    let first = services.preview_state(&ctx, &composer.attachments()[0]);
    assert!(
        matches!(first, PreviewState::Pending),
        "a large attachment decodes its thumbnail on a worker thread"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut ready = false;
    while std::time::Instant::now() < deadline {
        if matches!(
            services.preview_state(&ctx, &composer.attachments()[0]),
            PreviewState::Ready(_)
        ) {
            ready = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(ready, "the worker finishes and the thumbnail uploads");

    // Small attachments keep decoding inline so the chip is complete on the first frame.
    let mut small = ComposerState::new();
    small
        .attach_candidates(vec![candidate(encoded_png(2, 1), "tiny.png")], &env)
        .unwrap();
    assert!(matches!(
        services.preview_state(&ctx, &small.attachments()[0]),
        PreviewState::Ready(_)
    ));
}

#[test]
fn large_paste_event_attaches_after_the_background_encode() {
    let mut app = TestApp::new(ComposerState::new(), env());
    app.composer.request_focus();
    let mut harness = harness(app);
    harness.run();
    let image = ColorImage::from_rgba_unmultiplied([1200, 1200], &vec![10; 1200 * 1200 * 4]);
    harness.event(Event::PasteImage(Arc::new(image)));
    harness.step();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while harness.state().composer.attachments().is_empty() && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(5));
        harness.step();
    }
    assert_eq!(harness.state().composer.attachments().len(), 1);
    assert_eq!(
        harness.state().composer.attachments()[0].width().get(),
        1200
    );
    assert_eq!(
        harness.state().composer.attachments()[0].media_type(),
        ImageMediaType::Png
    );
}

#[test]
fn pending_paste_shows_encoding_chip_and_blocks_send() {
    let mut app = TestApp::new(ComposerState::new(), env());
    app.composer.set_draft("look at this screenshot");
    app.services.push_pending_for_test(None);
    let mut harness = harness(app);
    harness.run();
    assert!(
        harness.query_by_label_contains("Encoding image").is_some(),
        "a paste that is still encoding shows a chip"
    );
    harness.get_by_label("Send").click();
    harness.run();
    assert!(
        last_send(harness.state()).is_none(),
        "Send waits for the encoding image instead of dropping it"
    );
    assert_eq!(
        harness.state().composer.draft(),
        "look at this screenshot",
        "the draft stays intact while the paste encodes"
    );
}

#[test]
fn dropped_files_in_raw_input_attach_once_without_bytes_call() {
    let bytes = encoded_png(2, 1);
    let (_temp, path) = temp_file(&bytes, "dropped.png");
    let bytes_called = Arc::new(AtomicBool::new(false));
    let handle: egui::DroppedFileHandle = Arc::new(FakeDroppedFile {
        path,
        bytes_called: Arc::clone(&bytes_called),
    });
    let app = TestApp::new(ComposerState::new(), env());
    let mut harness = harness(app);
    harness.input_mut().dropped_files.push(handle);
    harness.run();
    assert_eq!(harness.state().composer.attachments().len(), 1);
    assert_eq!(
        harness.state().composer.attachments()[0].name(),
        Some("dropped.png")
    );
    assert!(
        !bytes_called.load(Ordering::SeqCst),
        "bytes() is never used"
    );
}

#[test]
fn remove_button_removes_attachment_and_clears_preview_cache() {
    let env = env();
    let mut composer = ComposerState::new();
    composer
        .attach_candidates(
            vec![
                candidate(encoded_png(2, 1), "one.png"),
                candidate(encoded_png(3, 1), "two.png"),
            ],
            &env,
        )
        .unwrap();
    let app = TestApp::new(composer, env);
    let mut harness = harness(app);
    harness.run();
    harness.get_all_by_label("Remove").next().unwrap().click();
    harness.run();
    assert_eq!(harness.state().composer.attachments().len(), 1);
    assert_eq!(
        harness.state().composer.attachments()[0].name(),
        Some("two.png")
    );
}

#[test]
fn composer_keeps_inline_controls_inside_the_box_without_a_bottom_telemetry_bar() {
    use harutal_core::compaction::CompactionPolicy;

    struct LayoutApp {
        composer: ComposerState,
        env: ComposerEnvironment,
        services: ComposerServices,
        options: Vec<ComposerModelOption>,
        reasoning_levels: Vec<ReasoningLevel>,
        active_provider: ProviderId,
        active_model: ModelId,
        active_reasoning: ReasoningLevel,
        last_output: ComposerOutput,
    }

    let fw_provider = ProviderId::try_new("fireworks-nexus".to_owned()).unwrap();
    let ds_model =
        ModelId::try_new("accounts/fireworks/models/deepseek-v4p1-flash-1214".to_owned()).unwrap();
    let kimi_model =
        ModelId::try_new("accounts/fireworks/models/kimi-k3p1-pro".to_owned()).unwrap();
    let high_reasoning = ReasoningLevel::try_new("high".to_owned()).unwrap();
    let app = LayoutApp {
        composer: ComposerState::new(),
        env: env(),
        services: test_services(),
        options: vec![
            ComposerModelOption {
                provider: fw_provider.clone(),
                provider_name: "Fireworks Nexus".to_owned(),
                model: ds_model.clone(),
                display_name: "deepseek-v4p1-flash-1214".to_owned(),
            },
            ComposerModelOption {
                provider: fw_provider.clone(),
                provider_name: "Fireworks Nexus".to_owned(),
                model: kimi_model,
                display_name: "kimi-k3p1-pro".to_owned(),
            },
        ],
        reasoning_levels: vec![
            ReasoningLevel::try_new("low".to_owned()).unwrap(),
            high_reasoning.clone(),
            ReasoningLevel::try_new("max".to_owned()).unwrap(),
        ],
        active_provider: fw_provider,
        active_model: ds_model,
        active_reasoning: high_reasoning,
        last_output: ComposerOutput::default(),
    };
    let _ = CompactionPolicy::default();

    let mut harness = Harness::builder()
        .with_size(egui::vec2(820.0, 260.0))
        .allow_missing_glyphs()
        .build_ui_state(
            |ui, state: &mut LayoutApp| {
                let out = show_with_footer(
                    ui,
                    &mut state.composer,
                    &state.env,
                    None,
                    &mut state.services,
                    Some(ComposerFooterControls {
                        permission_mode: PermissionMode::WorkspaceWrite,
                        active_provider: Some(&state.active_provider),
                        active_model: Some(&state.active_model),
                        model_options: &state.options,
                        active_reasoning: Some(&state.active_reasoning),
                        reasoning_levels: &state.reasoning_levels,
                        tooltips: None,
                        skill_suggestions_count: 0,
                        skill_suggestions_open: false,
                        skills_catalog: None,
                        can_compact_session: false,
                    }),
                );
                state.last_output = out;
            },
            app,
        );
    harness.step();
    harness.step();

    let send_rect = harness.get_by_label("Send").rect();
    let model_rect = harness
        .get_by_label("Model: fireworks-nexus / accounts/fireworks/models/deepseek-v4p1-flash-1214")
        .rect();
    let reasoning_rect = harness.get_by_label("Reasoning: high").rect();

    assert!(
        model_rect.right() <= reasoning_rect.left() + 1.0
            && reasoning_rect.right() <= send_rect.left() + 1.0,
        "model and reasoning selectors must sit cleanly to the left of Send: model={model_rect:?}, reasoning={reasoning_rect:?}, send={send_rect:?}"
    );
    assert!(
        harness.query_by_label_contains("Context ").is_none()
            && harness.query_by_label_contains("turns").is_none(),
        "the composer renders no bottom telemetry bar: context telemetry lives on the top Context Tape"
    );
}

#[test]
fn staged_source_reattachment_carries_provenance_and_exact_prompt_text() {
    let env = env();
    let mut composer = ComposerState::new();
    let reattachment = SourceReattachment {
        source: harutal_core::ids::UserMessageRef::new(harutal_core::ids::Seq(3)),
        state: harutal_core::source::SourceState::Summarized {
            summary_seq: harutal_core::ids::Seq(7),
            block_range: harutal_core::ids::BlockRange::new(
                harutal_core::ids::BlockId::new(0),
                harutal_core::ids::BlockId::new(1),
            )
            .unwrap(),
        },
        quote: "use CRLF".to_owned(),
        truncated: false,
        redacted: false,
    };
    let prompt_text =
        "Reattached user source (seq 3, summarized; exact text):\n> use CRLF\n\nPlease reapply.";
    composer.push_staged_source(
        "reattach user seq 3 · summarized",
        prompt_text,
        reattachment.clone(),
    );
    let sent = composer.submit(&env).unwrap();
    assert_eq!(sent.reattachments, vec![reattachment]);
    assert!(sent.text.starts_with(prompt_text));
    assert!(sent.text.contains("Please reapply."));
    assert!(
        composer.staged_refs.is_empty(),
        "staged source cleared on send"
    );
}
