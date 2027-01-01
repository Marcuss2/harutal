//! Unit tests for `app`.

use std::io::{Cursor, Write as _};
use std::time::Instant;

use egui_kittest::Harness;
use egui_kittest::kittest::{By, Queryable as _};
use harutal_config::credentials::{
    CredentialName, CredentialRef, EnvSource, EnvVarName, KeychainBackend, KeychainError,
    SaveDestination,
};
use harutal_config::schema::{ModelConfig, ProviderConfig, ResponseState};
use harutal_core::content::{AssistantPart, UserContentPart};
use harutal_core::error::ToolError;
use harutal_core::events::{
    CompactionStatus, CompactionTrigger, EventEnvelope, SessionEvent, SessionHeader,
    ToolCallPayload, ToolOutcome, ToolResultPayload, TurnEndReason,
};
use harutal_core::ids::{ApiProtocol, BaseUrl};
use harutal_core::ids::{
    ApprovalId, BlockId, BlockRange, CallId, CompactionId, Seq, Sha256Digest, StepId, ToolName,
    TurnId,
};
use harutal_core::policy::SessionGrantKey;
use harutal_core::tools::{
    FsEditArgs, FsEditOutput, FsWriteArgs, FsWriteOutput, HostToolCall, HostToolOutput,
    ShellExecArgs,
};
use harutal_llm::test_support::{MockOpenAiServer, MockResponse};
use harutal_store::projection::UiTimelineItem;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;
use crate::composer::LocalImageCandidate;
use crate::view_model::{NoticeLevel, PendingApproval, PreviewRole};

struct NoKeychain;

impl KeychainBackend for NoKeychain {
    fn get(&self, _name: &CredentialName) -> Result<SecretString, KeychainError> {
        Err(KeychainError::Unavailable)
    }

    fn set(&self, _name: &CredentialName, _secret: &SecretString) -> Result<(), KeychainError> {
        Err(KeychainError::Unavailable)
    }

    fn delete(&self, _name: &CredentialName) -> Result<(), KeychainError> {
        Err(KeychainError::Unavailable)
    }
}

struct NoEnv;

impl EnvSource for NoEnv {
    fn get(&self, _variable: &EnvVarName) -> Option<SecretString> {
        None
    }
}

struct TestEnv {
    _temp: TempDir,
    xdg: XdgRoots,
    workspace: PathBuf,
    runtime: tokio::runtime::Runtime,
    server: MockOpenAiServer,
    config: ConfigV1,
    opened_logs: Arc<Mutex<Vec<PathBuf>>>,
}

impl TestEnv {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let workspace = canonicalize_or(temp.path().join("workspace"));
        fs::create_dir_all(workspace.join("src")).unwrap();
        fs::write(
            workspace.join("src/lib.rs"),
            "pub fn answer() -> i32 {\n    41\n}\n",
        )
        .unwrap();
        let xdg = XdgRoots::for_home(temp.path()).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let server = runtime.block_on(MockOpenAiServer::start(true)).unwrap();
        let provider_id = ProviderId::try_new("mock".to_owned()).unwrap();
        let model_id = ModelId::try_new("mock-model".to_owned()).unwrap();
        let model = ModelConfig {
            image_input: Some(true),
            reasoning_replay: Some(harutal_core::llm::ReasoningReplayRequirement::None),
            ..ModelConfig::default()
        };
        let provider = ProviderConfig {
            display_name: "Offline Mock".to_owned(),
            base_url: BaseUrl::parse(&server.base_url()).unwrap(),
            api: ApiProtocol::Responses,
            response_state: ResponseState::Stateless,
            credential: CredentialRef::parse("credential:offline").unwrap(),
            timeout_ms: 5_000,
            max_retries: 0,
            prompt_cache_key: false,
            models: BTreeMap::from([(model_id.clone(), model)]),
        };
        let mut config = ConfigV1::default();
        config.agent.provider = provider_id.clone();
        config.agent.model = Some(model_id);
        config.providers.insert(provider_id, provider);
        config.validate().unwrap();
        ConfigStore::from_roots(&xdg).save(&config).unwrap();
        let credentials = CredentialStore::with_env(
            xdg.credentials_file(),
            Box::new(NoKeychain),
            Box::new(NoEnv),
        );
        let name = CredentialName::parse("offline").unwrap();
        let outcome = credentials
            .save(&name, &SecretString::from("offline-test-secret"))
            .unwrap();
        assert_eq!(outcome.destination, SaveDestination::FallbackFile);
        Self {
            _temp: temp,
            xdg,
            workspace,
            runtime,
            server,
            config,
            opened_logs: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn harness(&self, open_workspace: bool) -> Harness<'static, HarutalApp> {
        let xdg = self.xdg.clone();
        let config = self.config.clone();
        let workspace = self.workspace.clone();
        let runtime = self.runtime.handle().clone();
        let opened_logs = Arc::clone(&self.opened_logs);
        let worker_binary = resolve_worker_binary().unwrap();
        Harness::builder()
            .with_size(egui::Vec2::new(1280.0, 900.0))
            .with_context_setup(install_system_fonts)
            .allow_missing_glyphs()
            .build_eframe(move |cc| {
                let settings = SettingsState::open(
                    ConfigStore::from_roots(&xdg),
                    CredentialStore::with_env(
                        xdg.credentials_file(),
                        Box::new(NoKeychain),
                        Box::new(NoEnv),
                    ),
                    &xdg,
                );
                let resolver = Arc::new(AppProviderResolver::new(
                    config.clone(),
                    CredentialStore::with_env(
                        xdg.credentials_file(),
                        Box::new(NoKeychain),
                        Box::new(NoEnv),
                    ),
                    xdg.cache_dir(),
                ));
                let resolver_trait: Arc<dyn ProviderResolver> =
                    Arc::<AppProviderResolver>::clone(&resolver);
                let llm = Arc::new(HttpLlmClient::new(resolver_trait, xdg.cache_dir()));
                let logs = Arc::clone(&opened_logs);
                let open_logs: OpenLogsHandler = Box::new(move |path: &Path| {
                    logs.lock().unwrap().push(path.to_path_buf());
                });
                let host_cfg = HostServiceConfig {
                    worker_binary: Some(worker_binary.clone()),
                    ..HostServiceConfig::new(xdg.clone())
                };
                let host_llm: Arc<dyn LlmClient> = Arc::clone(&llm) as Arc<dyn LlmClient>;
                let host_client: Option<Arc<dyn HostClient>> = HostService::with_llm(
                    host_cfg,
                    host_llm,
                    CredentialStore::with_env(
                        xdg.credentials_file(),
                        Box::new(NoKeychain),
                        Box::new(NoEnv),
                    ),
                    CredentialStore::with_env(
                        xdg.credentials_file(),
                        Box::new(NoKeychain),
                        Box::new(NoEnv),
                    ),
                )
                .ok()
                .map(|service| Arc::new(InProcessHost::new(service)) as Arc<dyn HostClient>);
                HarutalApp::from_parts(AppParts {
                    ctx: cc.egui_ctx.clone(),
                    xdg: xdg.clone(),
                    workspace: open_workspace.then(|| workspace.clone()),
                    runtime: runtime.clone(),
                    owned_runtime: None,
                    worker_binary: worker_binary.clone(),
                    settings,
                    resolver,
                    llm,
                    host_client,
                    open_logs,
                    portal_theme_rx: None,
                })
            })
    }

    fn log_events(&self, session_id: SessionId) -> Vec<EventEnvelope> {
        let dir = SessionDir::for_session(&self.xdg.sessions_dir(), &session_id);
        JsonlLog::for_session(&dir)
            .read_valid_prefix()
            .unwrap()
            .events
    }
}

fn sse_frame(event: &str, data: &Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

fn completed_frame(response_id: &str, input_tokens: u64) -> String {
    sse_frame(
        "response.completed",
        &json!({
            "type": "response.completed",
            "response": {
                "id": response_id,
                "status": "completed",
                "usage": {
                    "input_tokens": input_tokens,
                    "output_tokens": 20,
                    "total_tokens": input_tokens + 20,
                },
            },
        }),
    )
}

fn tool_call_sse(
    response_id: &str,
    call_id: &str,
    item_id: &str,
    code: &str,
    input_tokens: u64,
) -> String {
    let arguments = serde_json::to_string(&json!({"code": code})).unwrap();
    let mut sse = String::new();
    sse.push_str(&sse_frame(
        "response.output_item.done",
        &json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": item_id,
                "type": "function_call",
                "call_id": call_id,
                "name": "run_code",
                "arguments": arguments,
            },
        }),
    ));
    sse.push_str(&completed_frame(response_id, input_tokens));
    sse
}

fn final_text_sse(response_id: &str, text: &str, input_tokens: u64) -> String {
    let mut sse = String::new();
    sse.push_str(&sse_frame(
        "response.output_text.delta",
        &json!({
            "type": "response.output_text.delta",
            "item_id": "msg_final",
            "output_index": 0,
            "delta": text,
        }),
    ));
    sse.push_str(&sse_frame(
        "response.output_item.done",
        &json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "msg_final",
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": text}],
            },
        }),
    ));
    sse.push_str(&completed_frame(response_id, input_tokens));
    sse
}

fn slow_stream_sse(response_id: &str, input_tokens: u64) -> String {
    let mut sse = String::new();
    for part in ["Partial ", "stream ", "tail"] {
        sse.push_str(&sse_frame(
            "response.output_text.delta",
            &json!({
                "type": "response.output_text.delta",
                "item_id": "msg_slow",
                "output_index": 0,
                "delta": part,
            }),
        ));
    }
    sse.push_str(&completed_frame(response_id, input_tokens));
    sse
}

fn sample_png() -> Vec<u8> {
    let buffer = image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]));
    let mut cursor = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(buffer)
        .write_to(&mut cursor, image::ImageFormat::Png)
        .unwrap();
    cursor.into_inner()
}

fn click_button(harness: &mut Harness<'_, HarutalApp>, label: &str) {
    harness
        .get(By::new().role(egui::accesskit::Role::Button).label(label))
        .click_accesskit();
    harness.step();
}

fn pump_until(
    harness: &mut Harness<'_, HarutalApp>,
    timeout: Duration,
    mut condition: impl FnMut(&HarutalApp) -> bool,
) {
    let deadline = Instant::now() + timeout;
    loop {
        harness.step();
        if condition(harness.state()) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the application state"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn scroll_timeline_to_top(harness: &mut Harness<'_, HarutalApp>) {
    for _ in 0..40 {
        let pointer = egui::pos2(640.0, 450.0);
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(pointer));
        harness.input_mut().events.push(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, 400.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: egui::Modifiers::NONE,
        });
        harness.step();
    }
}

fn has_label_contains(harness: &Harness<'_, HarutalApp>, needle: &str) -> bool {
    harness.query_all_by_label_contains(needle).next().is_some()
}

fn timeline_has_text(view: &SessionViewModel, needle: &str) -> bool {
    view.timeline().iter().any(|item| match item {
        UiTimelineItem::AssistantMessage { content, .. } => content.iter().any(|part| match part {
            AssistantPart::Text { text } => text.contains(needle),
            AssistantPart::Reasoning { .. } => false,
        }),
        _ => false,
    })
}

fn write_truncated_session_log(env: &TestEnv, tail: &[u8]) -> (SessionId, PathBuf, Vec<u8>) {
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
    let turn_id = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1, 0));
    log.append_batch(&[EventEnvelope::new(
        Seq(0),
        jiff::Timestamp::now(),
        SessionEvent::TurnStart { turn_id },
    )])
    .unwrap();
    let valid_prefix = fs::read(log.path()).unwrap();
    let mut damaged = valid_prefix.clone();
    damaged.extend_from_slice(tail);
    fs::write(log.path(), &damaged).unwrap();
    (session_id, log.path().to_path_buf(), valid_prefix)
}

#[test]
fn sending_clears_the_view_model_draft_copy() {
    // The shell only copies the composer draft into the view model when it changes, so the
    // post-send clear must re-sync too: otherwise switching away and back would restore the
    // already-sent text into the composer.
    let env = TestEnv::new();
    env.server.push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_draft", "Draft cleared.", 120)),
    );
    let mut harness = env.harness(true);
    harness.step();
    harness.step();
    let session_id = harness.state().view.active_session_id.unwrap();
    let composer = harness.state_mut().composers.get_mut(&session_id).unwrap();
    composer.request_focus();
    harness.step();
    harness.step();
    harness.event(egui::Event::Text("send me".to_owned()));
    harness.step();
    assert_eq!(
        harness
            .state()
            .composers
            .get(&session_id)
            .map(ComposerState::draft),
        Some("send me"),
        "typing updates the session's composer draft"
    );
    click_button(&mut harness, "Send");
    pump_until(&mut harness, Duration::from_secs(10), |app| {
        let Some(view) = app.view.active_session() else {
            return false;
        };
        view.status == SessionUiStatus::Idle && timeline_has_text(view, "Draft cleared.")
    });
    assert!(
        harness
            .state()
            .composers
            .get(&session_id)
            .is_some_and(|composer| composer.draft().is_empty()),
        "the composer clears its draft after sending"
    );
    harness.state_mut().new_session();
    harness.state_mut().select_session(session_id);
    assert!(
        harness
            .state()
            .composers
            .get(&session_id)
            .is_some_and(|composer| composer.draft().is_empty()),
        "switching away and back never resurrects a stale draft copy"
    );
    harness.state_mut().shutdown();
}

#[test]
fn headless_full_loop_open_attach_stream_approve_compact_stop_and_replay() {
    let env = TestEnv::new();
    let workspace = env.workspace.clone();
    let source_path = workspace.join("src/lib.rs");
    let program = concat!(
        "edit = await tools.fs.edit(path=\"src/lib.rs\", old_string=\"41\", new_string=\"42\")\n",
        "proc = await tools.shell.exec(command=\"cat src/lib.rs\")\n",
        "return {\"replacements\": edit[\"replacements\"], \"stdout\": proc[\"stdout\"]}"
    );
    env.server.push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_step_1",
            "call_run_1",
            "fc_1",
            program,
            120,
        )),
    );
    env.server.push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_step_2", "Done.", 200)),
    );
    env.server.push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_summary", "SUMMARY_MARKER", 300)),
    );
    let mut slow = MockResponse::sse(&slow_stream_sse("resp_slow", 400));
    slow.chunk_delay = Duration::from_millis(300);
    env.server.push("/v1/responses", slow);

    let mut harness = env.harness(false);
    harness.step();
    harness.state_mut().open_workspace(workspace.clone());
    harness.step();
    let session_id = harness.state().view.active_session_id.unwrap();
    assert_eq!(harness.state().view.sessions.len(), 1);
    assert_eq!(
        harness.state().view.active_session().unwrap().status,
        SessionUiStatus::Idle
    );
    assert!(
        env.server.captured_requests().is_empty(),
        "startup must not perform network calls"
    );

    let composer_env = harness.state().composer_environment(session_id);
    let composer = harness.state_mut().composers.get_mut(&session_id).unwrap();
    composer
        .attach_candidates(
            vec![LocalImageCandidate::from_encoded(
                Some("shot.png".to_owned()),
                sample_png(),
            )],
            &composer_env,
        )
        .unwrap();
    composer.set_draft("Edit the file and inspect it");
    harness.step();
    assert_eq!(
        harness.state().composers[&session_id].attachments().len(),
        1
    );
    click_button(&mut harness, "Send");
    pump_until(&mut harness, Duration::from_secs(10), |app| {
        app.active_approval_data().is_some()
    });
    harness.step();
    let approval = harness.state().active_approval_data().unwrap();
    assert_eq!(approval.prompt.tool.as_ref(), "shell.exec");
    assert!(harness.query_by_label("Approval required").is_some());
    assert!(has_label_contains(&harness, "cat src/lib.rs"));
    assert!(harness.query_by_label("Allow once").is_some());
    click_button(&mut harness, "Allow once");
    pump_until(&mut harness, Duration::from_secs(10), |app| {
        let Some(view) = app.view.active_session() else {
            return false;
        };
        view.status == SessionUiStatus::Idle && timeline_has_text(view, "Done.")
    });
    assert_eq!(
        fs::read_to_string(&source_path).unwrap(),
        "pub fn answer() -> i32 {\n    42\n}\n"
    );
    assert!(
        harness.state().observed_stream_deltas > 0,
        "stream deltas must reach the app"
    );
    assert!(harness.state().observed_stream_text.contains("Done."));

    let events = env.log_events(session_id);
    let image_ref = events
        .iter()
        .find_map(|envelope| match &envelope.event {
            SessionEvent::UserMessage { content, .. } => {
                content.iter().find_map(|part| match part {
                    UserContentPart::Image(image) => Some(image.clone()),
                    UserContentPart::Text { .. } => None,
                })
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(image_ref.name.as_deref(), Some("shot.png"));
    let blob_path =
        SessionDir::for_session(&env.xdg.sessions_dir(), &session_id).blob_path(&image_ref.sha256);
    assert!(blob_path.is_file());
    scroll_timeline_to_top(&mut harness);
    assert!(
        has_label_contains(&harness, "shot.png"),
        "timeline shows the image caption"
    );

    // Host full compaction is offered by the Context card behind the top-bar tape readout.
    harness.state_mut().tooltips.open_locked(
        crate::paradox_tooltip::TipId::ContextMeter,
        egui::Rect::from_min_size(egui::pos2(980.0, 60.0), egui::vec2(120.0, 22.0)),
        0,
    );
    harness.step();
    harness.step();
    click_button(&mut harness, "Run full compaction");
    pump_until(&mut harness, Duration::from_secs(10), |app| {
        app.full_compaction.get(&session_id).is_some_and(|track| {
            matches!(
                track.state,
                FullCompactionState::Finished(FullCompactionOutcome::Completed)
            )
        })
    });
    let events = env.log_events(session_id);
    assert!(events.iter().any(|envelope| matches!(
        &envelope.event,
        SessionEvent::CompactionEnd {
            status: CompactionStatus::Ok,
            ..
        }
    )));
    assert!(events.iter().any(|envelope| matches!(
        &envelope.event,
        SessionEvent::CompactionSummary { text, .. } if text == "SUMMARY_MARKER"
    )));
    let view = harness.state().view.active_session().unwrap();
    assert!(view.timeline().iter().any(|item| matches!(
        item,
        UiTimelineItem::Compaction(card)
            if card.summaries.iter().any(|summary| summary.text == "SUMMARY_MARKER")
    )));

    click_button(&mut harness, "Session");
    harness.step();
    let composer = harness.state_mut().composers.get_mut(&session_id).unwrap();
    composer.set_draft("Stream slowly");
    harness.step();
    click_button(&mut harness, "Send");
    pump_until(&mut harness, Duration::from_secs(10), |_| {
        env.server.captured_requests().len() >= 4
    });
    std::thread::sleep(Duration::from_millis(350));
    harness.step();
    assert!(
        harness.query_by_label("Stop").is_some(),
        "composer shows Stop while a turn is active"
    );
    harness.key_press(egui::Key::Escape);
    harness.step();
    pump_until(&mut harness, Duration::from_secs(10), |app| {
        app.view
            .active_session()
            .is_some_and(|view| view.status == SessionUiStatus::Idle)
    });
    let events = env.log_events(session_id);
    assert!(events.iter().any(|envelope| matches!(
        &envelope.event,
        SessionEvent::TurnEnd {
            reason: TurnEndReason::Cancelled,
            ..
        }
    )));
    assert!(!events.iter().any(|envelope| matches!(
        &envelope.event,
        SessionEvent::AssistantMessage { content, .. }
            if serde_json::to_string(content)
                .is_ok_and(|text| text.contains("Partial"))
    )));

    let requests_before_reopen = env.server.captured_requests().len();
    harness.state_mut().shutdown();
    drop(harness);
    let mut reopened = env.harness(true);
    reopened.step();
    reopened.step();
    assert_eq!(
        env.server.captured_requests().len(),
        requests_before_reopen,
        "reopen must not perform network calls"
    );
    let app = reopened.state();
    assert_eq!(app.view.active_session_id, Some(session_id));
    assert!(app.view.session_load_error.is_none());
    let view = app.view.active_session().unwrap();
    assert!(timeline_has_text(view, "Done."));
    assert!(view.timeline().iter().any(|item| matches!(
        item,
        UiTimelineItem::Compaction(card)
            if card.summaries.iter().any(|summary| summary.text == "SUMMARY_MARKER")
    )));
    assert_eq!(view.raw_events().len(), events.len());
    assert_eq!(view.status, SessionUiStatus::Idle);
    scroll_timeline_to_top(&mut reopened);
    assert!(has_label_contains(&reopened, "shot.png"));
    reopened.state_mut().shutdown();
}

#[test]
fn idle_settings_change_applies_to_next_turn_first_request() {
    let env = TestEnv::new();
    env.server.push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_idle_one", "first reply", 100)),
    );
    env.server.push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_idle_two", "second reply", 120)),
    );
    let mut harness = env.harness(true);
    harness.step();
    harness.step();
    let session_id = harness.state().view.active_session_id.unwrap();
    let ctx = harness.ctx.clone();
    harness.state_mut().dispatch_send(
        SendRequest {
            text: "first message".to_owned(),
            images: Vec::new(),
            reattachments: Vec::new(),
        },
        &ctx,
    );
    pump_until(&mut harness, Duration::from_secs(10), |app| {
        app.view
            .session(session_id)
            .is_some_and(|view| !view.is_active())
            && env.server.captured_requests().len() == 1
    });
    let outcome = harness
        .state_mut()
        .settings
        .set_text_field(&["agent", "system_prompt"], "APP_IDLE_SETTINGS_MARKER");
    assert_eq!(outcome, CommitOutcome::Applied);
    harness.step();
    harness.step();
    let ctx = harness.ctx.clone();
    harness.state_mut().dispatch_send(
        SendRequest {
            text: "second message".to_owned(),
            images: Vec::new(),
            reattachments: Vec::new(),
        },
        &ctx,
    );
    pump_until(&mut harness, Duration::from_secs(10), |app| {
        app.view
            .session(session_id)
            .is_some_and(|view| !view.is_active())
            && env.server.captured_requests().len() == 2
    });
    let requests = env.server.captured_requests();
    assert_eq!(requests.len(), 2);
    assert!(
        !String::from_utf8_lossy(&requests[0].body).contains("APP_IDLE_SETTINGS_MARKER"),
        "first request must use the original system prompt"
    );
    assert!(
        String::from_utf8_lossy(&requests[1].body).contains("APP_IDLE_SETTINGS_MARKER"),
        "second request must use the idle settings change"
    );
    harness.state_mut().shutdown();
}

#[test]
fn keyboard_shortcuts_settings_open_logs_and_model_refresh_stop() {
    let env = TestEnv::new();
    env.server.push(
        "/v1/models",
        MockResponse::json(
            200,
            json!({"data": [{"id": "mock-model"}, {"id": "extra-model"}]}),
        ),
    );
    let mut delayed = MockResponse::json(200, json!({"data": []}));
    delayed.chunk_delay = Duration::from_millis(600);
    env.server.push("/v1/models", delayed);

    let mut harness = env.harness(true);
    harness.step();
    harness.step();
    assert!(env.server.captured_requests().is_empty());
    assert_eq!(harness.state().view.sessions.len(), 1);
    let first_session = harness.state().view.active_session_id.unwrap();

    assert!(
        harness.query_by_label("Harutal").is_some(),
        "docked sidebar shows Harutal brand at desktop width"
    );
    harness.set_pixels_per_point(2.0);
    harness.step();
    assert_eq!(harness.output().pixels_per_point, 2.0);
    // At 2x scale on a 1280px framebuffer (640 logical px < 880 px), sidebar collapses behind toggle.
    click_button(&mut harness, "Toggle sidebar");
    harness.step();
    assert!(
        harness.query_by_label("Harutal").is_some(),
        "overlay sidebar drawer shows Harutal brand at narrow HiDPI width"
    );
    harness.key_press(egui::Key::Escape);
    harness.step();
    for _ in 0..4 {
        harness.step();
    }
    let repaint_delay = harness
        .output()
        .viewport_output
        .get(&egui::ViewportId::ROOT)
        .map_or(Duration::ZERO, |output| output.repaint_delay);
    assert!(
        repaint_delay >= Duration::from_millis(100),
        "idle frames must not request continuous repaint, got {repaint_delay:?}"
    );

    harness.key_press_modifiers(Modifiers::COMMAND, egui::Key::N);
    harness.step();
    assert_eq!(harness.state().view.sessions.len(), 2);
    let second_session = harness.state().view.active_session_id.unwrap();
    assert_ne!(first_session, second_session);

    harness.key_press_modifiers(Modifiers::COMMAND, egui::Key::K);
    harness.step();
    harness.step();
    harness.event(egui::Event::Text("hello".to_owned()));
    harness.step();
    assert_eq!(harness.state().composers[&second_session].draft(), "hello");

    harness.key_press_modifiers(Modifiers::COMMAND, egui::Key::Comma);
    harness.step();
    assert!(harness.state().settings_open);
    assert!(has_label_contains(&harness, "Settings"));
    harness.key_press_modifiers(Modifiers::COMMAND, egui::Key::Comma);
    harness.step();
    assert!(!harness.state().settings_open);

    harness.key_press_modifiers(Modifiers::COMMAND, egui::Key::Comma);
    harness.step();
    click_button(&mut harness, "Data & About");
    harness.step();
    click_button(&mut harness, "Open logs");
    harness.step();
    assert!(
        env.opened_logs
            .lock()
            .unwrap()
            .iter()
            .any(|path| *path == env.xdg.logs_dir())
    );

    click_button(&mut harness, "Models");
    harness.step();
    click_button(&mut harness, "Refresh models");
    pump_until(&mut harness, Duration::from_secs(10), |app| {
        matches!(
            app.settings.model_refresh_status(),
            ModelRefreshStatus::Succeeded { count: 2, .. }
        )
    });
    assert!(
        env.server
            .captured_requests()
            .iter()
            .any(|request| { request.path == "/v1/models" })
    );
    harness.step();
    harness.step();
    assert!(
        harness.state().settings.model_picker_open(),
        "Refresh models opens the searchable model picker"
    );
    assert!(harness.query_by_label("Add models").is_some());
    assert!(harness.query_by_label("Search").is_some());
    // mock-model is already configured; extra-model is selectable.
    assert!(harness.query_by_label("Added").is_some());
    harness.get_by_label("extra-model").click_accesskit();
    harness.step();
    harness.step();
    click_button(&mut harness, "Add selected (1)");
    harness.step();
    assert!(!harness.state().settings.model_picker_open());
    let saved = ConfigStore::from_roots(&env.xdg).load().unwrap();
    let provider = &saved.config().providers[&ProviderId::try_new("mock".to_owned()).unwrap()];
    assert!(
        provider
            .models
            .contains_key(&ModelId::try_new("extra-model".to_owned()).unwrap()),
        "picked model is added to config.toml"
    );

    click_button(&mut harness, "Refresh models");
    pump_until(&mut harness, Duration::from_secs(10), |app| {
        matches!(
            app.settings.model_refresh_status(),
            ModelRefreshStatus::Running { .. }
        )
    });
    harness.key_press(egui::Key::Escape);
    harness.step();
    assert!(matches!(
        harness.state().settings.model_refresh_status(),
        ModelRefreshStatus::Cancelled { .. }
    ));
    assert!(
        !harness.state().settings.model_picker_open(),
        "Escape closes the picker and cancels the running refresh"
    );
    harness.state_mut().shutdown();
}

#[test]
fn reload_applies_only_appended_events_and_falls_back_on_a_rewritten_log() {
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
    let turn_id = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1, 0));
    let message = |seq: u64, text: &str| {
        EventEnvelope::new(
            Seq(seq),
            jiff::Timestamp::now(),
            SessionEvent::UserMessage {
                turn_id,
                content: vec![UserContentPart::Text {
                    text: text.to_owned(),
                }],
            },
        )
    };
    log.append_batch(&[message(0, "FIRST_MARKER")]).unwrap();

    let has_user_text = |view: &SessionViewModel, needle: &str| {
        view.timeline().iter().any(|item| match item {
            UiTimelineItem::UserMessage { content, .. } => content.iter().any(|part| match part {
                UserContentPart::Text { text } => text.contains(needle),
                UserContentPart::Image(_) => false,
            }),
            _ => false,
        })
    };
    let mut harness = env.harness(true);
    harness.step();
    harness.step();
    let view = harness.state().view.active_session().unwrap();
    assert!(has_user_text(view, "FIRST_MARKER"));
    let cursor = harness
        .state()
        .session_cursors
        .get(&session_id)
        .copied()
        .expect("opening a session records a log cursor");
    assert_eq!(
        cursor.valid_bytes(),
        fs::metadata(log.path()).unwrap().len()
    );
    assert_eq!(cursor.next_seq(), Seq(1));

    log.append_batch(&[message(1, "SECOND_MARKER")]).unwrap();
    harness.state_mut().reload_session(session_id);
    let view = harness.state().view.active_session().unwrap();
    assert!(has_user_text(view, "SECOND_MARKER"));
    assert!(has_user_text(view, "FIRST_MARKER"));
    let advanced = harness
        .state()
        .session_cursors
        .get(&session_id)
        .copied()
        .unwrap();
    assert_eq!(advanced.next_seq(), Seq(2));
    assert_eq!(
        advanced.valid_bytes(),
        fs::metadata(log.path()).unwrap().len()
    );

    // A log that no longer matches the cursor falls back to a full read instead of failing.
    let valid = fs::read(log.path()).unwrap();
    let mut damaged = valid.clone();
    damaged.extend_from_slice(b"{\"partial\":12");
    fs::write(log.path(), &damaged).unwrap();
    harness.state_mut().reload_session(session_id);
    assert!(harness.state().view.session_load_error.is_some());
    assert!(
        !harness.state().session_cursors.contains_key(&session_id),
        "an unreadable tail drops the cursor"
    );
    fs::write(log.path(), &valid).unwrap();
    harness.state_mut().reload_session(session_id);
    assert!(harness.state().view.session_load_error.is_none());
    let view = harness.state().view.active_session().unwrap();
    assert!(has_user_text(view, "SECOND_MARKER"));
    harness.state_mut().shutdown();
}

#[test]
fn damaged_session_shows_load_error_and_opens_logs() {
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
    let original = fs::read(log.path()).unwrap();
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(log.path())
        .unwrap();
    file.write_all(b"{not-json\n").unwrap();
    drop(file);
    let damaged = fs::read(log.path()).unwrap();

    let mut harness = env.harness(true);
    harness.step();
    harness.step();
    assert_eq!(harness.state().view.active_session_id, Some(session_id));
    assert!(harness.state().view.session_load_error.is_some());
    assert!(
        harness
            .query_by_label("Session could not be loaded")
            .is_some()
    );
    click_button(&mut harness, "Open logs");
    harness.step();
    assert!(
        env.opened_logs
            .lock()
            .unwrap()
            .iter()
            .any(|path| *path == env.xdg.logs_dir())
    );
    assert_eq!(fs::read(log.path()).unwrap(), damaged);
    assert_ne!(original, damaged);
    harness.state_mut().shutdown();
}

#[test]
fn repairable_truncated_log_repair_preserves_tail_and_reloads_session() {
    let env = TestEnv::new();
    let tail: &[u8] = b"{\"partial\":12";
    let (session_id, path, valid_prefix) = write_truncated_session_log(&env, tail);
    let artifact = path.with_file_name("events.jsonl.truncated");
    let mut harness = env.harness(true);
    harness.step();
    harness.step();
    assert_eq!(harness.state().view.active_session_id, Some(session_id));
    let load_error = harness.state().view.session_load_error.as_ref().unwrap();
    assert!(load_error.repairable);
    assert!(harness.query_by_label("Repair truncated log").is_some());
    click_button(&mut harness, "Repair truncated log");
    harness.step();
    assert_eq!(fs::read(&path).unwrap(), valid_prefix);
    assert_eq!(fs::read(&artifact).unwrap(), tail);
    assert!(harness.state().view.session_load_error.is_none());
    assert!(harness.state().view.session(session_id).is_some());
    assert!(
        harness
            .state()
            .view
            .sessions
            .iter()
            .any(|item| item.session_id == session_id)
    );
    let success = harness
        .state()
        .view
        .notices
        .iter()
        .find(|notice| notice.level == NoticeLevel::Success)
        .unwrap();
    assert!(
        success.message.contains("events.jsonl.truncated"),
        "{}",
        success.message
    );
    harness.state_mut().shutdown();
}

#[test]
fn repair_failure_keeps_log_and_existing_artifact_untouched() {
    let env = TestEnv::new();
    let tail: &[u8] = b"{torn trailing line\n";
    let (session_id, path, _valid_prefix) = write_truncated_session_log(&env, tail);
    let artifact = path.with_file_name("events.jsonl.truncated");
    let existing: &[u8] = b"older preserved bytes";
    fs::write(&artifact, existing).unwrap();
    let damaged = fs::read(&path).unwrap();
    let mut harness = env.harness(true);
    harness.step();
    harness.step();
    assert_eq!(harness.state().view.active_session_id, Some(session_id));
    assert!(
        harness
            .state()
            .view
            .session_load_error
            .as_ref()
            .is_some_and(|error| error.repairable)
    );
    click_button(&mut harness, "Repair truncated log");
    harness.step();
    assert_eq!(fs::read(&path).unwrap(), damaged);
    assert_eq!(fs::read(&artifact).unwrap(), existing);
    assert!(
        harness
            .state()
            .view
            .session_load_error
            .as_ref()
            .is_some_and(|error| error.repairable)
    );
    assert!(harness.state().view.session(session_id).is_none());
    assert!(harness.state().view.notices.iter().any(|notice| {
        notice.level == NoticeLevel::Error && notice.message.contains("Could not repair")
    }));
    harness.state_mut().shutdown();
}

#[test]
fn repair_refuses_while_another_writer_holds_the_session_lock() {
    let env = TestEnv::new();
    let tail: &[u8] = b"{torn trailing line\n";
    let (session_id, path, _valid_prefix) = write_truncated_session_log(&env, tail);
    let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &session_id);
    let _held = SessionLock::acquire_writer(&dir).unwrap();
    let damaged = fs::read(&path).unwrap();
    let mut harness = env.harness(true);
    harness.step();
    harness.step();
    assert_eq!(harness.state().view.active_session_id, Some(session_id));
    assert!(
        harness
            .state()
            .view
            .session_load_error
            .as_ref()
            .is_some_and(|error| error.repairable)
    );
    click_button(&mut harness, "Repair truncated log");
    harness.step();
    assert_eq!(fs::read(&path).unwrap(), damaged);
    assert!(
        harness
            .state()
            .view
            .session_load_error
            .as_ref()
            .is_some_and(|error| error.repairable)
    );
    assert!(harness.state().view.notices.iter().any(|notice| {
        notice.level == NoticeLevel::Error && notice.message.contains("Could not lock the session")
    }));
    harness.state_mut().shutdown();
}

#[test]
fn mid_log_corruption_is_not_repairable_and_offers_no_repair_button() {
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
    let turn_id = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1, 0));
    log.append_batch(&[
        EventEnvelope::new(
            Seq(0),
            jiff::Timestamp::now(),
            SessionEvent::TurnStart { turn_id },
        ),
        EventEnvelope::new(
            Seq(1),
            jiff::Timestamp::now(),
            SessionEvent::TurnEnd {
                turn_id,
                reason: TurnEndReason::Complete,
            },
        ),
    ])
    .unwrap();
    let valid = String::from_utf8(fs::read(log.path()).unwrap()).unwrap();
    let lines: Vec<&str> = valid.lines().collect();
    assert_eq!(lines.len(), 3);
    let corrupted = format!("{}\n{}\n{{not json}}\n{}\n", lines[0], lines[1], lines[2]);
    fs::write(log.path(), corrupted.as_bytes()).unwrap();
    let damaged = fs::read(log.path()).unwrap();
    let mut harness = env.harness(true);
    harness.step();
    harness.step();
    assert_eq!(harness.state().view.active_session_id, Some(session_id));
    let load_error = harness.state().view.session_load_error.as_ref().unwrap();
    assert!(!load_error.repairable);
    assert!(harness.query_by_label("Repair truncated log").is_none());
    assert!(harness.query_by_label("Open logs").is_some());
    assert_eq!(fs::read(log.path()).unwrap(), damaged);
    harness.state_mut().shutdown();
}

#[test]
fn approval_card_keyboard_enter_allows_and_escape_denies() {
    let env = TestEnv::new();
    env.server.push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a1",
            "call_a1",
            "fc_a1",
            "proc = await tools.shell.exec(command=\"echo allowed\")\nreturn proc[\"stdout\"]",
            100,
        )),
    );
    env.server.push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_a2", "Allowed done.", 110)),
    );
    env.server.push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_b1",
            "call_b1",
            "fc_b1",
            "proc = await tools.shell.exec(command=\"echo denied\")\nreturn proc[\"stdout\"]",
            120,
        )),
    );
    env.server.push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_b2", "Denied done.", 130)),
    );
    let mut harness = env.harness(true);
    harness.step();
    harness.step();
    let session_id = harness.state().view.active_session_id.unwrap();

    let composer = harness.state_mut().composers.get_mut(&session_id).unwrap();
    composer.set_draft("Run the allowed shell command");
    harness.step();
    click_button(&mut harness, "Send");
    pump_until(&mut harness, Duration::from_secs(10), |app| {
        app.active_approval_data().is_some()
    });
    harness.step();
    assert!(harness.state().approval_state.has_focus(&harness.ctx));
    harness.key_press(egui::Key::Enter);
    harness.step();
    pump_until(&mut harness, Duration::from_secs(10), |app| {
        let Some(view) = app.view.active_session() else {
            return false;
        };
        view.status == SessionUiStatus::Idle && timeline_has_text(view, "Allowed done.")
    });
    let events = env.log_events(session_id);
    assert!(events.iter().any(|envelope| matches!(
        &envelope.event,
        SessionEvent::ApprovalDecided {
            decision: ApprovalDecision::Once,
            ..
        }
    )));

    let composer = harness.state_mut().composers.get_mut(&session_id).unwrap();
    composer.set_draft("Run the denied shell command");
    harness.step();
    click_button(&mut harness, "Send");
    pump_until(&mut harness, Duration::from_secs(10), |app| {
        app.active_approval_data().is_some()
    });
    harness.step();
    assert!(harness.state().approval_state.has_focus(&harness.ctx));
    harness.key_press(egui::Key::Escape);
    harness.step();
    pump_until(&mut harness, Duration::from_secs(10), |app| {
        let Some(view) = app.view.active_session() else {
            return false;
        };
        view.status == SessionUiStatus::Idle && timeline_has_text(view, "Denied done.")
    });
    let events = env.log_events(session_id);
    assert!(events.iter().any(|envelope| matches!(
        &envelope.event,
        SessionEvent::ApprovalDecided {
            decision: ApprovalDecision::Deny,
            ..
        }
    )));
    harness.state_mut().shutdown();
}

#[test]
fn idle_full_compaction_reports_typed_noop_once() {
    let env = TestEnv::new();
    let workspace = env.workspace.clone();
    let mut harness = env.harness(false);
    harness.step();
    harness.state_mut().open_workspace(workspace);
    harness.step();
    let session_id = harness.state().view.active_session_id.unwrap();
    let context = harness.state().ctx.clone();
    harness.state_mut().request_full_compaction(&context);
    pump_until(&mut harness, Duration::from_secs(10), |app| {
        app.full_compaction.get(&session_id).is_some_and(|track| {
            matches!(
                track.state,
                FullCompactionState::Finished(FullCompactionOutcome::Noop { .. })
            )
        })
    });
    let notices = &harness.state().view.active_session().unwrap().notices;
    assert_eq!(
        notices
            .iter()
            .filter(|notice| notice.message.contains("compaction has no effect"))
            .count(),
        1,
        "no-op is reported once without a duplicate generic error"
    );
}

#[test]
fn sessions_run_concurrently_and_stop_only_settles_the_active_session() {
    let env = TestEnv::new();
    let mut slow_first = MockResponse::sse(&slow_stream_sse("resp_first", 400));
    slow_first.chunk_delay = Duration::from_millis(700);
    env.server.push("/v1/responses", slow_first);
    let mut slow_second = MockResponse::sse(&slow_stream_sse("resp_second", 400));
    slow_second.chunk_delay = Duration::from_millis(700);
    env.server.push("/v1/responses", slow_second);
    let mut harness = env.harness(true);
    harness.step();
    let first = harness.state().view.active_session_id.unwrap();
    let composer = harness.state_mut().composers.get_mut(&first).unwrap();
    composer.set_draft("start background work");
    harness.step();
    click_button(&mut harness, "Send");
    pump_until(&mut harness, Duration::from_secs(5), |app| {
        app.view.session(first).is_some_and(|view| view.is_active())
    });

    harness.state_mut().new_session();
    harness.step();
    harness.step();
    let second = harness.state().view.active_session_id.unwrap();
    assert_ne!(first, second);
    assert_eq!(
        harness.state().composer_environment(second).work,
        WorkState::Idle,
        "an idle session keeps its Send composer while another session runs"
    );
    assert!(
        harness.query_by_label("Stop").is_none(),
        "the idle session shows Send, not Stop, while another session runs"
    );
    assert!(
        harness.query_by_label("Send").is_some(),
        "the idle session offers Send while another session runs"
    );

    // The second session runs concurrently with the first one.
    let composer = harness.state_mut().composers.get_mut(&second).unwrap();
    composer.set_draft("second session work");
    harness.step();
    click_button(&mut harness, "Send");
    pump_until(&mut harness, Duration::from_secs(5), |app| {
        app.view
            .session(second)
            .is_some_and(|view| view.is_active())
    });
    assert!(
        harness
            .state()
            .view
            .session(first)
            .is_some_and(|view| view.is_active()),
        "both sessions run at the same time"
    );

    // Stop in the second session settles only that session.
    let context = harness.state().ctx.clone();
    harness.state_mut().request_stop(&context);
    pump_until(&mut harness, Duration::from_secs(5), |app| {
        app.view
            .session(second)
            .is_some_and(|view| view.status == SessionUiStatus::Idle)
    });
    assert!(
        harness
            .state()
            .view
            .session(first)
            .is_some_and(|view| view.is_active()),
        "stopping the second session leaves the first session running"
    );

    // Switching back and stopping the first session settles it too.
    harness.state_mut().select_session(first);
    harness.step();
    harness.state_mut().request_stop(&context);
    pump_until(&mut harness, Duration::from_secs(5), |app| {
        app.view
            .session(first)
            .is_some_and(|view| view.status == SessionUiStatus::Idle)
    });
}

#[test]
fn blueprint_layout_geometry_keeps_composer_inside_central_pane_and_docks_inspector() {
    let env = TestEnv::new();
    let mut harness = env.harness(true);
    harness.set_size(egui::Vec2::new(1440.0, 900.0));
    harness.step();
    harness.step();

    let brand_rect = harness.get_by_label("Harutal").rect();
    let settings_rect = harness.get_by_label("Settings").rect();
    let attach_rect = harness.get_by_label("Attach images").rect();
    let send_rect = harness.get_by_label("Send").rect();
    let session_mode_rect = harness.get_by_label("Session").rect();

    assert!(
        brand_rect.top() < 42.0 && settings_rect.bottom() > 820.0,
        "sidebar spans full window height: brand={brand_rect:?}, settings={settings_rect:?}"
    );
    assert!(
        attach_rect.left() > settings_rect.right(),
        "composer must stay inside CentralPanel to the right of sidebar: attach={attach_rect:?}, sidebar_settings={settings_rect:?}"
    );
    assert!(
        send_rect.right() <= 1440.0 && send_rect.left() > settings_rect.right(),
        "composer must stay inside the central pane: send={send_rect:?}, mode={session_mode_rect:?}"
    );

    // The Context card owns the workspace instructions readout (there is no Context stage).
    harness.state_mut().tooltips.open_locked(
        crate::paradox_tooltip::TipId::ContextMeter,
        egui::Rect::from_min_size(egui::pos2(980.0, 60.0), egui::vec2(120.0, 22.0)),
        0,
    );
    harness.step();
    harness.step();
    assert!(
        harness.query_by_label_contains("Instructions").is_some(),
        "the Context card shows the Instructions row"
    );
    harness.state_mut().shutdown();
}

#[test]
fn blueprint_responsive_breakpoints_work_down_to_480px_portrait_floor() {
    let env = TestEnv::new();
    let mut harness = env.harness(true);

    // 1280x800: sidebar docked, top-bar mode switch stays visible (no permanent right column).
    harness.set_size(egui::Vec2::new(1280.0, 800.0));
    harness.step();
    harness.step();
    assert!(
        harness.query_by_label("Harutal").is_some(),
        "sidebar stays docked at 1280px"
    );
    assert!(
        harness.query_by_label("Context").is_none() && harness.query_by_label("Log").is_none(),
        "context telemetry lives in the top-bar Context card, so no Context/Log stage buttons exist"
    );
    assert!(
        harness.query_by_label("Review").is_some()
            || harness.query_by_label_contains("Review ").is_some(),
        "the mode switch keeps Session and Review"
    );
    click_button(&mut harness, "Review");
    harness.step();
    assert_eq!(harness.state().workspace_mode, WorkspaceMode::Review);
    click_button(&mut harness, "Session");
    harness.step();
    assert_eq!(harness.state().workspace_mode, WorkspaceMode::Session);

    // 768x900 and 480x800 (portrait side-monitor minimum floor): sidebar collapses behind toggle.
    for width in [768.0_f32, 480.0_f32] {
        harness.set_size(egui::Vec2::new(width, 800.0));
        harness.step();
        harness.step();
        assert!(
            harness.query_by_label("Harutal").is_none(),
            "sidebar collapses behind drawer toggle at {width}px"
        );
        assert!(
            harness.query_by_label("Send").is_some(),
            "composer remains usable at {width}px"
        );
        click_button(&mut harness, "Toggle sidebar");
        harness.step();
        assert!(
            harness.query_by_label("Harutal").is_some(),
            "drawer toggle reveals sidebar at {width}px"
        );
        harness.key_press(egui::Key::Escape);
        harness.step();
    }
    harness.state_mut().shutdown();
}

#[test]
fn blueprint_inspector_hides_on_no_workspace_and_settings_views() {
    let env = TestEnv::new();
    let mut harness = env.harness(false);
    harness.set_size(egui::Vec2::new(1440.0, 900.0));
    harness.step();
    harness.step();

    assert!(
        harness.query_by_label("Open a workspace").is_some(),
        "no-workspace view renders clean centered heading"
    );
    assert!(
        harness.query_by_label("Log").is_none(),
        "Inspector must be hidden on no-workspace view"
    );

    // Open Settings: Inspector stays hidden and Desktop appearance section is visible.
    harness.key_press_modifiers(Modifiers::COMMAND, egui::Key::Comma);
    harness.step();
    assert!(
        harness.query_by_label("Log").is_none(),
        "Inspector must be hidden on Settings view"
    );
    click_button(&mut harness, "Data & About");
    harness.step();
    assert!(
        harness
            .query_by_label("Desktop appearance (OS / Qt)")
            .is_some(),
        "Data & About exposes native OS/Qt theme section"
    );
    assert!(
        harness.query_by_label("Reload OS theme").is_some(),
        "Data & About exposes Reload OS theme action"
    );
    harness.state_mut().shutdown();
}

fn write_turn_session(env: &TestEnv, seconds: i64) -> SessionId {
    let session_id = SessionId::from_u128(uuid::Uuid::now_v7().as_u128());
    let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &session_id);
    dir.ensure_layout().unwrap();
    let log = JsonlLog::for_session(&dir);
    let ts = jiff::Timestamp::from_second(1_800_000_000 + seconds).unwrap();
    log.create(&SessionHeader::new(
        session_id,
        ts,
        env.workspace.clone(),
        "0.0.0",
    ))
    .unwrap();
    let turn_id = TurnId::new_v7(uuid::Timestamp::from_unix(
        uuid::NoContext,
        (seconds + 1).max(1) as u64,
        0,
    ));
    log.append_batch(&[EventEnvelope::new(
        Seq(0),
        ts,
        SessionEvent::TurnStart { turn_id },
    )])
    .unwrap();
    session_id
}

#[test]
fn deleting_sessions_removes_directories_and_moves_selection() {
    let env = TestEnv::new();
    let older = write_turn_session(&env, 10);
    let newer = write_turn_session(&env, 20);
    let mut harness = env.harness(true);
    harness.run();
    harness.state_mut().refresh_session_list();
    harness.state_mut().select_session(newer);
    harness.step();
    assert_eq!(harness.state().view.sessions.len(), 2);

    let newer_dir = SessionDir::for_session(&env.xdg.sessions_dir(), &newer);
    assert!(newer_dir.root().is_dir());
    harness
        .state_mut()
        .handle_sidebar_action(&SidebarAction::DeleteSession(newer));
    assert!(!newer_dir.root().exists());
    assert!(
        harness
            .state()
            .view
            .sessions
            .iter()
            .all(|item| item.session_id != newer)
    );
    assert_eq!(harness.state().view.active_session_id, Some(older));

    let older_dir = SessionDir::for_session(&env.xdg.sessions_dir(), &older);
    harness
        .state_mut()
        .handle_sidebar_action(&SidebarAction::DeleteSession(older));
    assert!(!older_dir.root().exists());
    assert!(
        harness
            .state()
            .view
            .sessions
            .iter()
            .all(|item| item.session_id != older)
    );
    assert_eq!(
        harness.state().view.sessions.len(),
        1,
        "deleting the last session leaves a fresh empty session"
    );
    assert!(harness.state().view.active_session_id.is_some());
    harness.state_mut().shutdown();
}

#[test]
fn deleting_a_locked_session_keeps_it_and_reports_an_error() {
    let env = TestEnv::new();
    let id = write_turn_session(&env, 5);
    let mut harness = env.harness(true);
    harness.run();
    harness.state_mut().refresh_session_list();
    harness.state_mut().select_session(id);
    harness.step();
    let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &id);
    let _held = SessionLock::acquire_writer(&dir).unwrap();
    harness
        .state_mut()
        .handle_sidebar_action(&SidebarAction::DeleteSession(id));
    assert!(dir.root().is_dir());
    assert!(
        harness
            .state()
            .view
            .sessions
            .iter()
            .any(|item| item.session_id == id)
    );
    let session = harness
        .state()
        .view
        .session(id)
        .expect("session stays loaded");
    assert!(
        session
            .notices
            .iter()
            .any(|notice| notice.message.contains("Could not delete the session")),
        "{:?}",
        session.notices
    );
    harness.state_mut().shutdown();
}

#[test]
fn renaming_a_session_appends_event_updates_title_and_survives_refresh() {
    let env = TestEnv::new();
    let id = write_turn_session(&env, 7);
    let mut harness = env.harness(true);
    harness.run();
    harness.state_mut().refresh_session_list();
    harness.state_mut().select_session(id);
    harness.step();
    harness
        .state_mut()
        .handle_sidebar_action(&SidebarAction::RenameSession(
            id,
            "Release checklist".to_owned(),
        ));
    let item = harness
        .state()
        .view
        .sessions
        .iter()
        .find(|item| item.session_id == id)
        .expect("renamed session stays listed");
    assert_eq!(item.title.as_deref(), Some("Release checklist"));
    assert!(
        env.log_events(id).iter().any(|envelope| matches!(
            &envelope.event,
            SessionEvent::SessionRenamed { title } if title == "Release checklist"
        )),
        "rename is appended to the session log"
    );
    let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &id);
    let summary = read_session_summary(&JsonlLog::for_session(&dir)).unwrap();
    assert_eq!(summary.title.as_deref(), Some("Release checklist"));

    harness
        .state_mut()
        .handle_sidebar_action(&SidebarAction::RenameSession(id, String::new()));
    let item = harness
        .state()
        .view
        .sessions
        .iter()
        .find(|item| item.session_id == id)
        .expect("session stays listed after clearing title");
    assert_eq!(item.title, None);
    let summary = read_session_summary(&JsonlLog::for_session(&dir)).unwrap();
    assert_eq!(summary.title, None);
    harness.state_mut().shutdown();
}

#[test]
fn renaming_an_in_memory_session_persists_header_and_rename_event() {
    let env = TestEnv::new();
    let mut harness = env.harness(true);
    harness.run();
    let id = harness
        .state()
        .view
        .active_session_id
        .expect("fresh workspace opens an in-memory session");
    let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &id);
    assert!(!dir.root().exists());
    harness
        .state_mut()
        .handle_sidebar_action(&SidebarAction::RenameSession(id, "Fresh name".to_owned()));
    assert!(dir.events_path().is_file());
    assert!(env.log_events(id).iter().any(|envelope| matches!(
        &envelope.event,
        SessionEvent::SessionRenamed { title } if title == "Fresh name"
    )));
    let summary = read_session_summary(&JsonlLog::for_session(&dir)).unwrap();
    assert_eq!(summary.title.as_deref(), Some("Fresh name"));
    let item = harness
        .state()
        .view
        .sessions
        .iter()
        .find(|item| item.session_id == id)
        .expect("renamed in-memory session becomes a listed session");
    assert_eq!(item.title.as_deref(), Some("Fresh name"));
    harness.state_mut().shutdown();
}

#[test]
fn renaming_an_open_bridge_session_appends_through_the_actor() {
    let env = TestEnv::new();
    let id = write_turn_session(&env, 8);
    let mut harness = env.harness(true);
    harness.run();
    harness.state_mut().refresh_session_list();
    harness.state_mut().select_session(id);
    harness.state_mut().ensure_bridge(id).unwrap();
    harness
        .state_mut()
        .handle_sidebar_action(&SidebarAction::RenameSession(id, "Actor title".to_owned()));
    pump_until(&mut harness, Duration::from_secs(5), |app| {
        app.view
            .sessions
            .iter()
            .find(|item| item.session_id == id)
            .and_then(|item| item.title.as_deref())
            == Some("Actor title")
    });
    assert!(env.log_events(id).iter().any(|envelope| matches!(
        &envelope.event,
        SessionEvent::SessionRenamed { title } if title == "Actor title"
    )));
    let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &id);
    assert_eq!(dir.read_title().unwrap().as_deref(), Some("Actor title"));
    harness.state_mut().shutdown();
}

#[test]
fn mid_session_model_switch_confirms_on_the_session_screen_without_opening_settings() {
    let env = TestEnv::new();
    let store = ConfigStore::from_roots(&env.xdg);
    let mut config = store.load().unwrap().config().clone();
    let provider = ProviderId::try_new("mock".to_owned()).unwrap();
    config.providers.get_mut(&provider).unwrap().models.insert(
        ModelId::try_new("extra-model".to_owned()).unwrap(),
        ModelConfig::default(),
    );
    config.validate().unwrap();
    store.save(&config).unwrap();
    env.server.push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_mid_one", "first reply", 100)),
    );

    let mut harness = env.harness(true);
    harness.step();
    harness.step();
    let session_id = harness.state().view.active_session_id.unwrap();
    let ctx = harness.ctx.clone();
    harness.state_mut().dispatch_send(
        SendRequest {
            text: "first message".to_owned(),
            images: Vec::new(),
            reattachments: Vec::new(),
        },
        &ctx,
    );
    pump_until(&mut harness, Duration::from_secs(10), |app| {
        app.view
            .session(session_id)
            .is_some_and(|view| !view.is_active())
            && env.server.captured_requests().len() == 1
    });
    harness.step();
    assert!(harness.state().mid_session_active());
    assert!(harness.state().settings.mid_session());

    let current_model = harness.state().settings.config().agent.model.clone();
    harness
        .state_mut()
        .change_agent_model("mock", "extra-model");
    harness.step();
    harness.step();
    assert!(
        !harness.state().settings_open,
        "a mid-session model switch must keep the user on the session screen"
    );
    assert_eq!(
        harness.state().settings.pending_confirmation(),
        Some(crate::settings::ConfirmationKind::MidSessionSwitch)
    );
    assert_eq!(
        harness.state().settings.config().agent.model,
        current_model,
        "the configuration only changes after confirmation"
    );
    assert!(
        has_label_contains(&harness, "Confirm mid-session settings change"),
        "the confirmation warning renders over the session screen"
    );
    assert!(
        has_label_contains(&harness, "Changing model mid-session"),
        "the warning still names the model switch"
    );

    click_button(&mut harness, "Switch anyway");
    harness.step();
    assert!(
        !harness.state().settings_open,
        "confirming stays on the session screen"
    );
    assert!(harness.state().settings.pending_confirmation().is_none());
    assert_eq!(
        harness.state().settings.config().agent.model,
        Some(ModelId::try_new("extra-model".to_owned()).unwrap())
    );
    harness.step();
    assert_eq!(
        harness
            .state()
            .view
            .top_bar
            .model
            .as_ref()
            .map(AsRef::as_ref),
        Some("extra-model"),
        "the confirmed model applies to the session UI without leaving the screen"
    );
    harness.state_mut().shutdown();
}

#[test]
fn mid_session_cross_provider_model_switch_applies_provider_and_model_together() {
    let mut env = TestEnv::new();
    let other_provider = ProviderId::try_new("other".to_owned()).unwrap();
    let other_model = ModelId::try_new("vision-model".to_owned()).unwrap();
    let provider = ProviderConfig {
        display_name: "Other".to_owned(),
        base_url: BaseUrl::parse(&env.server.base_url()).unwrap(),
        api: ApiProtocol::Responses,
        response_state: ResponseState::Stateless,
        credential: CredentialRef::parse("credential:offline").unwrap(),
        timeout_ms: 5_000,
        max_retries: 0,
        prompt_cache_key: false,
        models: BTreeMap::from([(
            other_model.clone(),
            ModelConfig {
                image_input: Some(true),
                ..ModelConfig::default()
            },
        )]),
    };
    env.config
        .providers
        .insert(other_provider.clone(), provider);
    env.config.validate().unwrap();
    ConfigStore::from_roots(&env.xdg).save(&env.config).unwrap();
    env.server.push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_mid_one", "first reply", 100)),
    );

    let mut harness = env.harness(true);
    harness.step();
    harness.step();
    let session_id = harness.state().view.active_session_id.unwrap();
    let ctx = harness.ctx.clone();
    harness.state_mut().dispatch_send(
        SendRequest {
            text: "first message".to_owned(),
            images: Vec::new(),
            reattachments: Vec::new(),
        },
        &ctx,
    );
    pump_until(&mut harness, Duration::from_secs(10), |app| {
        app.view
            .session(session_id)
            .is_some_and(|view| !view.is_active())
            && env.server.captured_requests().len() == 1
    });
    harness.step();
    assert!(harness.state().mid_session_active());

    harness
        .state_mut()
        .change_agent_model("other", "vision-model");
    harness.step();
    harness.step();
    assert_eq!(
        harness.state().settings.pending_confirmation(),
        Some(crate::settings::ConfirmationKind::MidSessionSwitch)
    );
    assert_eq!(
        harness.state().settings.config().agent.provider,
        ProviderId::try_new("mock".to_owned()).unwrap(),
        "neither field changes before confirmation"
    );

    click_button(&mut harness, "Switch anyway");
    harness.step();
    harness.step();
    let config = harness.state().settings.config();
    assert_eq!(
        config.agent.provider, other_provider,
        "the provider switch applies with the model switch"
    );
    assert_eq!(
        config.agent.model,
        Some(other_model.clone()),
        "the requested model is selected, not the previous provider's model id"
    );
    harness.step();
    assert_eq!(
        harness
            .state()
            .view
            .top_bar
            .provider
            .as_ref()
            .map(AsRef::as_ref),
        Some("other")
    );
    assert_eq!(
        harness
            .state()
            .view
            .top_bar
            .model
            .as_ref()
            .map(AsRef::as_ref),
        Some("vision-model")
    );
    assert!(
        harness.state().view.config_summary().image_input,
        "the switched model keeps its configured image capability"
    );
    assert!(
        harness.state().composer_environment(session_id).image_input,
        "the composer does not report image input disabled after the switch"
    );
    harness.state_mut().shutdown();
}

#[test]
fn clicking_the_attached_composer_image_opens_the_lightbox_preview() {
    let env = TestEnv::new();
    let mut harness = env.harness(true);
    harness.step();
    harness.step();
    let session_id = harness.state().view.active_session_id.unwrap();
    let composer_env = harness.state().composer_environment(session_id);
    let composer = harness.state_mut().composers.get_mut(&session_id).unwrap();
    composer
        .attach_candidates(
            vec![LocalImageCandidate::from_encoded(
                Some("shot.png".to_owned()),
                sample_png(),
            )],
            &composer_env,
        )
        .unwrap();
    harness.step();
    harness.step();
    assert!(harness.state().lightbox_image().is_none());

    harness.get_by_label("Inspect attached image").click();
    harness.step();
    harness.step();
    assert!(
        harness.state().lightbox_image().is_some(),
        "clicking the attached image thumbnail opens the lightbox"
    );
    assert!(
        has_label_contains(&harness, "Close preview"),
        "the lightbox modal renders over the session screen"
    );

    harness.key_press(egui::Key::Escape);
    harness.step();
    assert!(
        harness.state().lightbox_image().is_none(),
        "Escape closes the lightbox preview"
    );
    harness.state_mut().shutdown();
}

#[derive(Clone, Default)]
struct CommandLog(Arc<Mutex<Vec<SessionCommand>>>);

struct RecordingActor {
    log: CommandLog,
}

impl harutal_agent::protocol::SessionCommandHandler for RecordingActor {
    fn handle<'a>(
        &'a mut self,
        command: SessionCommand,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<Vec<UiEvent>, harutal_agent::protocol::AgentError>,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            self.log.0.lock().unwrap().push(command);
            Ok(Vec::new())
        })
    }

    fn close<'a>(
        &'a mut self,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<(), harutal_agent::protocol::AgentError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async { Ok(()) })
    }
}

fn synthetic_pending_session(
    workspace: &Path,
    title: &str,
    command: &str,
    resolved_cwd: &str,
    approval_id: ApprovalId,
    updated_at: jiff::Timestamp,
) -> (SessionId, SessionListItem, SessionViewModel) {
    let session_id = SessionId::from_u128(uuid::Uuid::now_v7().as_u128());
    let turn_id = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 301, 0));
    let call = HostToolCall::ShellExec(ShellExecArgs {
        command: command.to_owned(),
        cwd: Some("./relative".to_owned()),
        timeout_ms: Some(5_000),
    });
    let events = vec![
        EventEnvelope::new(Seq(0), updated_at, SessionEvent::TurnStart { turn_id }),
        EventEnvelope::new(
            Seq(1),
            updated_at,
            SessionEvent::UserMessage {
                turn_id,
                content: vec![UserContentPart::Text {
                    text: title.to_owned(),
                }],
            },
        ),
        EventEnvelope::new(
            Seq(2),
            updated_at,
            SessionEvent::ApprovalRequested {
                approval_id,
                call_id: CallId::try_new(format!("call_{}", title.replace(' ', "_"))).unwrap(),
                call,
                grant_key: SessionGrantKey::shell_exec(command, resolved_cwd),
                reason: Some(format!("Run {title}")),
            },
        ),
    ];
    let item = SessionListItem {
        session_id,
        workspace: workspace.to_path_buf(),
        created_at: updated_at,
        updated_at,
        preview: Some(title.to_owned()),
        preview_role: Some(PreviewRole::User),
        title: Some(title.to_owned()),
        running: true,
        lineage: None,
    };
    let view = SessionViewModel::from_events(session_id, workspace.to_path_buf(), &events);
    (session_id, item, view)
}

fn mission_pending_approval(_session_id: SessionId, approval_id: ApprovalId) -> PendingApproval {
    PendingApproval {
        approval_id: Some(approval_id),
        call_id: Some(CallId::try_new("call_replacement".to_owned()).unwrap()),
        tool: ToolName::try_new("shell.exec").unwrap(),
        call: HostToolCall::ShellExec(ShellExecArgs {
            command: "echo replaced".to_owned(),
            cwd: Some("./relative".to_owned()),
            timeout_ms: Some(5_000),
        }),
        grant_key: Some(SessionGrantKey::shell_exec(
            "echo replaced",
            "/tmp/mission-workspace/replaced",
        )),
        reason: Some("Replacement".to_owned()),
        requested_seq: Some(Seq(10)),
    }
}

#[test]
fn mission_review_decision_stays_bound_to_displayed_session_and_approval() {
    let env = TestEnv::new();
    let mut harness = env.harness(true);
    harness.step();
    harness.step();
    let now = jiff::Timestamp::now();
    let later = jiff::Timestamp::from_second(now.as_second() - 10).unwrap();
    let alpha_approval = ApprovalId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 401, 0));
    let beta_approval = ApprovalId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 402, 0));
    let (alpha_id, alpha_item, alpha_view) = synthetic_pending_session(
        &env.workspace,
        "Alpha session",
        "echo alpha\npwd",
        "/tmp/mission-workspace/alpha",
        alpha_approval,
        now,
    );
    let (beta_id, beta_item, beta_view) = synthetic_pending_session(
        &env.workspace,
        "Beta session",
        "echo beta\npwd",
        "/tmp/mission-workspace/beta",
        beta_approval,
        later,
    );
    let alpha_log = CommandLog::default();
    let beta_log = CommandLog::default();
    {
        let app = harness.state_mut();
        let runtime = app.runtime.clone();
        let ctx = app.ctx.clone();
        app.bridges.insert(
            alpha_id,
            SessionBridge::spawn(
                RecordingActor {
                    log: alpha_log.clone(),
                },
                &runtime,
                ctx.clone(),
                Arc::new(Mutex::new(CancelToken::new())),
            ),
        );
        app.bridges.insert(
            beta_id,
            SessionBridge::spawn(
                RecordingActor {
                    log: beta_log.clone(),
                },
                &runtime,
                ctx,
                Arc::new(Mutex::new(CancelToken::new())),
            ),
        );
        app.view.set_sessions(vec![alpha_item, beta_item]);
        app.view.upsert_session(alpha_view);
        app.view.upsert_session(beta_view);
        app.view.select_session(alpha_id);
        app.sidebar_expanded = true;
    }
    harness.step();
    harness.step();

    harness
        .get_all_by_label("Review request…")
        .next()
        .expect("alpha tile review button")
        .click_accesskit();
    harness.step();
    harness.step();
    assert_eq!(
        harness.state().mission_review.target(),
        Some(crate::mission::MissionApprovalTarget {
            session_id: alpha_id,
            approval_id: alpha_approval,
        })
    );

    // Switching the active session must not retarget the open review.
    harness.state_mut().view.select_session(beta_id);
    harness.step();
    harness.step();
    assert_eq!(harness.state().view.active_session_id, Some(beta_id));

    click_button(&mut harness, "Allow once");
    pump_until(&mut harness, Duration::from_secs(2), |_| {
        !alpha_log.0.lock().unwrap().is_empty()
    });
    for _ in 0..3 {
        harness.step();
    }
    let alpha_commands = alpha_log.0.lock().unwrap().clone();
    assert_eq!(
        alpha_commands,
        vec![SessionCommand::DecideApproval {
            approval_id: alpha_approval,
            decision: ApprovalDecision::Once,
        }],
        "the displayed session received exactly one bound decision"
    );
    assert!(
        beta_log.0.lock().unwrap().is_empty(),
        "the newly active session never receives the decision"
    );
    assert!(
        harness
            .state()
            .view
            .session(beta_id)
            .unwrap()
            .pending_approval()
            .is_some(),
        "the other session's pending approval stays untouched"
    );
    assert!(
        harness
            .state()
            .view
            .session(alpha_id)
            .unwrap()
            .pending_approval()
            .is_none(),
        "only the displayed approval is resolved"
    );
    assert!(!harness.state().mission_review.is_open());
    harness.state_mut().shutdown();
}

#[test]
fn mission_review_escape_cancel_and_replacement_never_approve_a_different_call() {
    let env = TestEnv::new();
    let mut harness = env.harness(true);
    harness.step();
    harness.step();
    let now = jiff::Timestamp::now();
    let alpha_approval = ApprovalId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 501, 0));
    let replacement_approval =
        ApprovalId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 502, 0));
    let (alpha_id, alpha_item, alpha_view) = synthetic_pending_session(
        &env.workspace,
        "Alpha session",
        "echo alpha\npwd",
        "/tmp/mission-workspace/alpha",
        alpha_approval,
        now,
    );
    let alpha_log = CommandLog::default();
    {
        let app = harness.state_mut();
        let runtime = app.runtime.clone();
        let ctx = app.ctx.clone();
        app.bridges.insert(
            alpha_id,
            SessionBridge::spawn(
                RecordingActor {
                    log: alpha_log.clone(),
                },
                &runtime,
                ctx,
                Arc::new(Mutex::new(CancelToken::new())),
            ),
        );
        app.view.set_sessions(vec![alpha_item]);
        app.view.upsert_session(alpha_view);
        app.view.select_session(alpha_id);
        app.sidebar_expanded = true;
    }
    harness.step();
    harness.step();

    harness
        .get_all_by_label("Review request…")
        .next()
        .unwrap()
        .click_accesskit();
    harness.step();
    harness.step();
    assert!(harness.state().mission_review.is_open());

    harness.key_press(egui::Key::Escape);
    harness.step();
    harness.step();
    assert!(!harness.state().mission_review.is_open());
    assert!(
        harness.state().sidebar_expanded,
        "Escape closes the review without collapsing the expanded sidebar overview"
    );
    assert!(alpha_log.0.lock().unwrap().is_empty());

    // Reopen, then cancel the displayed request while the review is open.
    harness
        .get_all_by_label("Review request…")
        .next()
        .unwrap()
        .click_accesskit();
    harness.step();
    harness.step();
    harness
        .state_mut()
        .view
        .session_mut(alpha_id)
        .unwrap()
        .pending_approvals
        .clear();
    harness.step();
    harness.step();
    assert!(!harness.state().mission_review.is_open());
    assert!(alpha_log.0.lock().unwrap().is_empty());

    // Replace the pending request with a new approval id, open its review, then replace again
    // while it is displayed: the stale review must close and dispatch nothing.
    harness
        .state_mut()
        .view
        .session_mut(alpha_id)
        .unwrap()
        .pending_approvals = vec![mission_pending_approval(alpha_id, replacement_approval)];
    harness.step();
    harness.step();
    harness
        .get_all_by_label("Review request…")
        .next()
        .unwrap()
        .click_accesskit();
    harness.step();
    harness.step();
    assert_eq!(
        harness.state().mission_review.target().unwrap().approval_id,
        replacement_approval
    );
    let newest_approval = ApprovalId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 503, 0));
    harness
        .state_mut()
        .view
        .session_mut(alpha_id)
        .unwrap()
        .pending_approvals = vec![mission_pending_approval(alpha_id, newest_approval)];
    harness.step();
    harness.step();
    assert!(!harness.state().mission_review.is_open());
    assert!(alpha_log.0.lock().unwrap().is_empty());

    // The fresh review binds the newest id only.
    harness
        .get_all_by_label("Review request…")
        .next()
        .unwrap()
        .click_accesskit();
    harness.step();
    harness.step();
    click_button(&mut harness, "Allow once");
    pump_until(&mut harness, Duration::from_secs(2), |_| {
        !alpha_log.0.lock().unwrap().is_empty()
    });
    assert_eq!(
        alpha_log.0.lock().unwrap().clone(),
        vec![SessionCommand::DecideApproval {
            approval_id: newest_approval,
            decision: ApprovalDecision::Once,
        }]
    );
    harness.state_mut().shutdown();
}

fn write_review_outcome_fixture(env: &TestEnv) -> (SessionId, JsonlLog) {
    let session_id = SessionId::from_u128(uuid::Uuid::now_v7().as_u128());
    let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &session_id);
    dir.ensure_layout().unwrap();
    let log = JsonlLog::for_session(&dir);
    let ts = jiff::Timestamp::from_second(1_800_000_000).unwrap();
    log.create(&SessionHeader::new(
        session_id,
        ts,
        env.workspace.clone(),
        "0.0.0",
    ))
    .unwrap();
    let turn1 = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 21, 0));
    let turn2 = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 22, 0));
    let step_id = StepId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 23, 0));
    let parent = CallId::try_new("call_prog".to_owned()).unwrap();
    let edit_tool = ToolName::try_new("fs.edit".to_owned()).unwrap();
    let call = |seq: u64, turn_id: TurnId, call_id: &str, call: HostToolCall| {
        EventEnvelope::new(
            Seq(seq),
            ts,
            SessionEvent::ToolCall {
                turn_id,
                step_id,
                call_id: CallId::try_new(call_id.to_owned()).unwrap(),
                payload: ToolCallPayload::HostTool {
                    parent_call_id: parent.clone(),
                    call,
                },
            },
        )
    };
    let result = |seq: u64, call_id: &str, outcome: ToolOutcome| {
        EventEnvelope::new(
            Seq(seq),
            ts,
            SessionEvent::ToolResult {
                call_id: CallId::try_new(call_id.to_owned()).unwrap(),
                duration: Duration::from_millis(4),
                outcome,
            },
        )
    };
    let edit_args = |path: &str| FsEditArgs {
        path: path.to_owned(),
        old_string: Some("old".to_owned()),
        new_string: Some("new".to_owned()),
        replace_all: Some(false),
        edits: None,
        expected_sha256: None,
    };
    let write_args = |path: &str| FsWriteArgs {
        path: path.to_owned(),
        content: "content".to_owned(),
        expected_sha256: None,
    };
    let edit_ok = |diff: &str| {
        ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsEdit(
            FsEditOutput {
                replacements: 1,
                diff: diff.to_owned(),
                first_changed_line: Some(1),
                sha256: Sha256Digest::from_bytes(diff.as_bytes()),
            },
        )))
    };
    let block = |seq: u64, block: u64, first: u64, last: u64| {
        EventEnvelope::new(
            Seq(seq),
            ts,
            SessionEvent::BlockCompleted {
                block_id: BlockId(block),
                first_seq: Seq(first),
                last_seq: Seq(last),
                chars: 10,
                tool_results: 1,
                tools: BTreeMap::new(),
                preview: "file tool".to_owned(),
            },
        )
    };
    let events = vec![
        EventEnvelope::new(Seq(0), ts, SessionEvent::TurnStart { turn_id: turn1 }),
        call(
            1,
            turn1,
            "call_denied",
            HostToolCall::FsEdit(edit_args("src/denied.rs")),
        ),
        result(
            2,
            "call_denied",
            ToolOutcome::Err(ToolError::ApprovalDenied { tool: edit_tool }),
        ),
        call(
            3,
            turn1,
            "call_failed",
            HostToolCall::FsEdit(edit_args("src/failed.rs")),
        ),
        result(
            4,
            "call_failed",
            ToolOutcome::Err(ToolError::Io {
                message: "disk full".to_owned(),
            }),
        ),
        call(
            5,
            turn1,
            "call_write_ok",
            HostToolCall::FsWrite(write_args("docs/notes.md")),
        ),
        result(
            6,
            "call_write_ok",
            ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsWrite(
                FsWriteOutput {
                    bytes: 7,
                    lines: 1,
                    created: false,
                    diff: None,
                    sha256: Sha256Digest::from_bytes(b"content"),
                },
            ))),
        ),
        call(
            7,
            turn1,
            "call_alpha",
            HostToolCall::FsEdit(edit_args("crates/a/src/shared.rs")),
        ),
        result(8, "call_alpha", edit_ok("@@ -1 +1 @@\n-old\n+alpha\n")),
        block(9, 0, 1, 8),
        EventEnvelope::new(
            Seq(10),
            ts,
            SessionEvent::TurnEnd {
                turn_id: turn1,
                reason: TurnEndReason::Complete,
            },
        ),
        EventEnvelope::new(Seq(11), ts, SessionEvent::TurnStart { turn_id: turn2 }),
        call(
            12,
            turn2,
            "call_beta",
            HostToolCall::FsEdit(edit_args("crates/b/src/shared.rs")),
        ),
        result(
            13,
            "call_beta",
            edit_ok("@@ -1 +1 @@\n-old\n+beta1\n+beta2\n"),
        ),
        call(
            14,
            turn2,
            "call_alpha_retry",
            HostToolCall::FsEdit(edit_args("crates/a/src/shared.rs")),
        ),
        result(
            15,
            "call_alpha_retry",
            ToolOutcome::Err(ToolError::Io {
                message: "retry failed".to_owned(),
            }),
        ),
        block(16, 1, 12, 15),
        call(
            17,
            turn2,
            "call_pending",
            HostToolCall::FsWrite(write_args("docs/pending.md")),
        ),
    ];
    log.append_batch(&events).unwrap();
    (session_id, log)
}

#[test]
fn review_outcomes_scopes_and_pending_settlement_match_recorded_successes() {
    let env = TestEnv::new();
    let (session_id, log) = write_review_outcome_fixture(&env);
    let mut harness = env.harness(true);
    harness.set_size(egui::Vec2::new(1440.0, 900.0));
    harness.step();
    harness.step();
    harness.state_mut().refresh_session_list();
    harness.state_mut().select_session(session_id);
    harness.step();
    harness.state_mut().workspace_mode = WorkspaceMode::Review;
    harness.step();
    harness.step();

    // Latest turn (turn 2) has one successful edit; failed retry and turn-1 changes stay out.
    assert_eq!(
        harness.state().review.selected_file.as_deref(),
        Some("crates/b/src/shared.rs")
    );
    assert!(
        harness.query_by_label("Changed files (1)").is_some(),
        "turn view counts only turn-2 successful files"
    );
    assert!(harness.query_by_label("b/src/shared.rs").is_some());
    assert!(harness.query_by_label("a/src/shared.rs").is_none());
    assert!(harness.query_by_label("notes.md").is_none());
    assert!(harness.query_by_label_contains("+beta2").is_some());
    assert!(
        harness.query_by_label_contains("denied.rs").is_none()
            && harness.query_by_label_contains("failed.rs").is_none()
            && harness.query_by_label_contains("pending.md").is_none(),
        "denied, failed, and pending attempts are not changed files"
    );

    // Whole session includes every successful file, including a successful write without a diff.
    click_button(&mut harness, "Whole session");
    harness.step();
    harness.step();
    assert!(
        harness.query_by_label("Changed files (3)").is_some(),
        "session view counts all successful files"
    );
    assert!(harness.query_by_label("a/src/shared.rs").is_some());
    assert!(harness.query_by_label("b/src/shared.rs").is_some());
    assert!(harness.query_by_label("notes.md").is_some());
    assert_eq!(
        harness.state().review.selected_file.as_deref(),
        Some("crates/b/src/shared.rs")
    );

    // A successful write without diff keeps a file entry and explains the missing preview.
    harness.state_mut().review.selected_file = Some("docs/notes.md".to_owned());
    harness.step();
    harness.step();
    assert!(
        harness
            .query_by_label_contains("This change succeeded, but no diff preview was recorded.")
            .is_some(),
        "successful changes without a diff preview explain that condition"
    );

    // Switching back to the turn view drops a selection absent from that scope.
    click_button(&mut harness, "This turn");
    harness.step();
    harness.step();
    assert_eq!(
        harness.state().review.selected_file.as_deref(),
        Some("crates/b/src/shared.rs")
    );
    assert!(harness.query_by_label("Changed files (1)").is_some());

    // The pending write settles: the cached view refreshes to include it with its diff.
    log.append_batch(&[
        EventEnvelope::new(
            Seq(18),
            jiff::Timestamp::from_second(1_800_000_001).unwrap(),
            SessionEvent::ToolResult {
                call_id: CallId::try_new("call_pending".to_owned()).unwrap(),
                duration: Duration::from_millis(4),
                outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsWrite(
                    FsWriteOutput {
                        bytes: 6,
                        lines: 1,
                        created: true,
                        diff: Some("@@ -0,0 +1 @@\n+hello\n".to_owned()),
                        sha256: Sha256Digest::from_bytes(b"hello\n"),
                    },
                ))),
            },
        ),
        EventEnvelope::new(
            Seq(19),
            jiff::Timestamp::from_second(1_800_000_001).unwrap(),
            SessionEvent::BlockCompleted {
                block_id: BlockId(2),
                first_seq: Seq(17),
                last_seq: Seq(18),
                chars: 10,
                tool_results: 1,
                tools: BTreeMap::new(),
                preview: "wrote pending.md".to_owned(),
            },
        ),
    ])
    .unwrap();
    harness.state_mut().reload_session(session_id);
    harness.step();
    harness.step();
    assert_eq!(
        harness.state_mut().cached_active_file_changes().len(),
        4,
        "cached changes refresh after a pending result settles"
    );
    assert!(
        harness.query_by_label("Changed files (2)").is_some(),
        "turn view now includes the settled turn-2 write"
    );
    click_button(&mut harness, "Whole session");
    harness.step();
    harness.step();
    assert!(harness.query_by_label("Changed files (4)").is_some());
    assert!(harness.query_by_label("pending.md").is_some());
    harness.state_mut().shutdown();
    drop(harness);

    // Reopening the session from disk derives the same successful change set.
    let mut reopened = env.harness(true);
    reopened.set_size(egui::Vec2::new(1440.0, 900.0));
    reopened.step();
    reopened.step();
    reopened.state_mut().refresh_session_list();
    reopened.state_mut().select_session(session_id);
    reopened.step();
    reopened.state_mut().workspace_mode = WorkspaceMode::Review;
    reopened.step();
    click_button(&mut reopened, "Whole session");
    reopened.step();
    reopened.step();
    assert!(reopened.query_by_label("Changed files (4)").is_some());
    assert!(reopened.query_by_label("pending.md").is_some());
    assert!(reopened.query_by_label("notes.md").is_some());
    reopened.state_mut().shutdown();
}

fn write_source_viewer_session(env: &TestEnv, text: &str) -> (SessionId, Seq) {
    let session_id = SessionId::from_u128(uuid::Uuid::now_v7().as_u128());
    let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &session_id);
    dir.ensure_layout().unwrap();
    let log = JsonlLog::for_session(&dir);
    let ts = jiff::Timestamp::from_second(1_800_000_100).unwrap();
    log.create(&SessionHeader::new(
        session_id,
        ts,
        env.workspace.clone(),
        "0.0.0",
    ))
    .unwrap();
    let turn1 = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 41, 0));
    let turn2 = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 42, 0));
    let step_id = StepId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 43, 0));
    let compaction_id: CompactionId = "0190f3a0-7c1e-7b2a-9d55-000000000041".parse().unwrap();
    let events = vec![
        EventEnvelope::new(Seq(0), ts, SessionEvent::TurnStart { turn_id: turn1 }),
        EventEnvelope::new(
            Seq(1),
            ts,
            SessionEvent::UserMessage {
                turn_id: turn1,
                content: vec![UserContentPart::Text {
                    text: text.to_owned(),
                }],
            },
        ),
        EventEnvelope::new(
            Seq(2),
            ts,
            SessionEvent::AssistantMessage {
                turn_id: turn1,
                step_id,
                content: vec![AssistantPart::Text {
                    text: "ok".to_owned(),
                }],
                provider_items: vec![],
                finish_reason: None,
            },
        ),
        EventEnvelope::new(
            Seq(3),
            ts,
            SessionEvent::BlockCompleted {
                block_id: BlockId::new(0),
                first_seq: Seq(2),
                last_seq: Seq(2),
                chars: 2,
                tool_results: 0,
                tools: BTreeMap::new(),
                preview: "ok".to_owned(),
            },
        ),
        EventEnvelope::new(
            Seq(4),
            ts,
            SessionEvent::TurnEnd {
                turn_id: turn1,
                reason: TurnEndReason::Complete,
            },
        ),
        EventEnvelope::new(
            Seq(5),
            ts,
            SessionEvent::CompactionStart {
                compaction_id,
                trigger: CompactionTrigger::ModelBlocks,
            },
        ),
        EventEnvelope::new(
            Seq(6),
            ts,
            SessionEvent::CompactionSummary {
                compaction_id,
                block_range: BlockRange::new(BlockId::new(0), BlockId::new(0)).unwrap(),
                anchor_seq: Seq(1),
                shadowed_seqs: vec![Seq(1), Seq(2)],
                text: "summary".to_owned(),
                chars: 7,
                chars_freed: None,
                model: None,
            },
        ),
        EventEnvelope::new(
            Seq(7),
            ts,
            SessionEvent::CompactionEnd {
                compaction_id,
                status: CompactionStatus::Ok,
            },
        ),
        EventEnvelope::new(Seq(8), ts, SessionEvent::TurnStart { turn_id: turn2 }),
        EventEnvelope::new(
            Seq(9),
            ts,
            SessionEvent::UserMessage {
                turn_id: turn2,
                content: vec![UserContentPart::Text {
                    text: "Current request".to_owned(),
                }],
            },
        ),
    ];
    log.append_batch(&events).unwrap();
    (session_id, Seq(1))
}

fn write_review_source_session(env: &TestEnv, text: &str) -> SessionId {
    let session_id = SessionId::from_u128(uuid::Uuid::now_v7().as_u128());
    let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &session_id);
    dir.ensure_layout().unwrap();
    let log = JsonlLog::for_session(&dir);
    let ts = jiff::Timestamp::from_second(1_800_000_150).unwrap();
    log.create(&SessionHeader::new(
        session_id,
        ts,
        env.workspace.clone(),
        "0.0.0",
    ))
    .unwrap();
    let turn1 = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 44, 0));
    let turn2 = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 45, 0));
    let step_id = StepId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 46, 0));
    let compaction_id: CompactionId = "0190f3a0-7c1e-7b2a-9d55-000000000044".parse().unwrap();
    let edit_args = FsEditArgs {
        path: "src/lib.rs".to_owned(),
        old_string: Some("old".to_owned()),
        new_string: Some("new".to_owned()),
        replace_all: Some(false),
        edits: None,
        expected_sha256: None,
    };
    let events = vec![
        EventEnvelope::new(Seq(0), ts, SessionEvent::TurnStart { turn_id: turn1 }),
        EventEnvelope::new(
            Seq(1),
            ts,
            SessionEvent::UserMessage {
                turn_id: turn1,
                content: vec![UserContentPart::Text {
                    text: text.to_owned(),
                }],
            },
        ),
        EventEnvelope::new(
            Seq(2),
            ts,
            SessionEvent::ToolCall {
                turn_id: turn1,
                step_id,
                call_id: CallId::try_new("call_edit".to_owned()).unwrap(),
                payload: ToolCallPayload::HostTool {
                    parent_call_id: CallId::try_new("call_prog".to_owned()).unwrap(),
                    call: HostToolCall::FsEdit(edit_args),
                },
            },
        ),
        EventEnvelope::new(
            Seq(3),
            ts,
            SessionEvent::ToolResult {
                call_id: CallId::try_new("call_edit".to_owned()).unwrap(),
                duration: Duration::from_millis(4),
                outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsEdit(
                    FsEditOutput {
                        replacements: 1,
                        diff: "@@ -1 +1 @@\n-old\n+new\n".to_owned(),
                        first_changed_line: Some(1),
                        sha256: Sha256Digest::from_bytes(b"new"),
                    },
                ))),
            },
        ),
        EventEnvelope::new(
            Seq(4),
            ts,
            SessionEvent::BlockCompleted {
                block_id: BlockId::new(0),
                first_seq: Seq(2),
                last_seq: Seq(3),
                chars: 10,
                tool_results: 1,
                tools: BTreeMap::new(),
                preview: "fs.edit src/lib.rs".to_owned(),
            },
        ),
        EventEnvelope::new(
            Seq(5),
            ts,
            SessionEvent::TurnEnd {
                turn_id: turn1,
                reason: TurnEndReason::Complete,
            },
        ),
        EventEnvelope::new(
            Seq(6),
            ts,
            SessionEvent::CompactionStart {
                compaction_id,
                trigger: CompactionTrigger::ModelBlocks,
            },
        ),
        EventEnvelope::new(
            Seq(7),
            ts,
            SessionEvent::CompactionSummary {
                compaction_id,
                block_range: BlockRange::new(BlockId::new(0), BlockId::new(0)).unwrap(),
                anchor_seq: Seq(1),
                shadowed_seqs: vec![Seq(1), Seq(2), Seq(3)],
                text: "summary".to_owned(),
                chars: 7,
                chars_freed: None,
                model: None,
            },
        ),
        EventEnvelope::new(
            Seq(8),
            ts,
            SessionEvent::CompactionEnd {
                compaction_id,
                status: CompactionStatus::Ok,
            },
        ),
        EventEnvelope::new(Seq(9), ts, SessionEvent::TurnStart { turn_id: turn2 }),
        EventEnvelope::new(
            Seq(10),
            ts,
            SessionEvent::UserMessage {
                turn_id: turn2,
                content: vec![UserContentPart::Text {
                    text: "Current request".to_owned(),
                }],
            },
        ),
    ];
    log.append_batch(&events).unwrap();
    session_id
}

#[test]
fn review_source_navigation_opens_the_verbatim_viewer() {
    let env = TestEnv::new();
    let session_id = write_review_source_session(&env, "Use CRLF for the export.");
    let mut harness = env.harness(true);
    harness.set_size(egui::Vec2::new(1440.0, 900.0));
    harness.step();
    harness.step();
    harness.state_mut().refresh_session_list();
    harness.state_mut().select_session(session_id);
    harness.step();
    harness.state_mut().workspace_mode = WorkspaceMode::Review;
    harness.step();
    harness.step();
    click_button(&mut harness, "Whole session");
    harness.step();
    harness.step();
    assert!(harness.query_by_label("source 1 (summarized)").is_some());
    click_button(&mut harness, "source 1 (summarized)");
    harness.step();
    harness.step();
    let viewer = harness
        .state()
        .source_viewer()
        .expect("review source button opens the viewer");
    assert_eq!(viewer.seq, Seq(1));
    assert_eq!(
        viewer.output.as_ref().map(|output| output.text.as_str()),
        Some("Use CRLF for the export.")
    );
    assert!(
        harness
            .state()
            .composers
            .get(&session_id)
            .is_none_or(|composer| composer.staged_refs.is_empty()),
        "review source selection does not stage before confirmation"
    );
    harness.state_mut().shutdown();
}

#[test]
fn source_navigation_opens_redacted_verbatim_viewer_and_stages_only_on_confirm() {
    let env = TestEnv::new();
    let (session_id, seq) =
        write_source_viewer_session(&env, "Use CRLF with offline-test-secret for the export.");
    let mut harness = env.harness(true);
    harness.set_size(egui::Vec2::new(1440.0, 900.0));
    harness.step();
    harness.step();
    harness.state_mut().refresh_session_list();
    harness.state_mut().select_session(session_id);
    harness.step();
    harness.step();
    scroll_timeline_to_top(&mut harness);

    let reattach = harness
        .get_all_by_label("Reattach")
        .next()
        .expect("shadowed user message offers source navigation");
    reattach.click_accesskit();
    harness.step();
    harness.step();
    assert!(
        harness.state().source_viewer().is_some(),
        "selecting a source opens the verbatim viewer"
    );
    assert!(
        harness
            .state()
            .composers
            .get(&session_id)
            .is_none_or(|composer| composer.staged_refs.is_empty()),
        "selecting a source must not stage or send anything before explicit confirmation"
    );
    let viewer = harness.state().source_viewer().unwrap();
    let output = viewer.output.as_ref().expect("source page loaded");
    assert_eq!(viewer.seq, seq);
    assert_eq!(output.text, "Use CRLF with [REDACTED] for the export.");
    assert!(output.redacted);
    assert!(has_label_contains(&harness, "User source seq 1"));
    assert!(has_label_contains(&harness, "State: summarized"));
    assert!(has_label_contains(&harness, "[REDACTED]"));

    click_button(&mut harness, "Stage reattach");
    harness.step();
    assert!(harness.state().source_viewer().is_none());
    let composer = harness
        .state()
        .composers
        .get(&session_id)
        .expect("composer for the active session");
    assert_eq!(composer.staged_refs.len(), 1);
    let staged = &composer.staged_refs[0];
    assert!(
        !staged.prompt_text.contains("offline-test-secret"),
        "resolved secrets are redacted before staging"
    );
    assert!(staged.prompt_text.contains("[REDACTED]"));
    assert!(staged.prompt_text.contains("Reattached user source (seq 1"));
    let reattachment = staged.source.as_ref().expect("source provenance");
    assert!(!reattachment.quote.contains("offline-test-secret"));
    assert!(reattachment.redacted);
    assert!(composer.draft().is_empty(), "staging does not send");
    harness.state_mut().shutdown();
}

#[test]
fn source_viewer_paginates_multibyte_text_and_stages_the_displayed_page() {
    let env = TestEnv::new();
    let long_text = "é中".repeat(4_100);
    let (session_id, seq) = write_source_viewer_session(&env, &long_text);
    let mut harness = env.harness(true);
    harness.set_size(egui::Vec2::new(1440.0, 900.0));
    harness.step();
    harness.step();
    harness.state_mut().refresh_session_list();
    harness.state_mut().select_session(session_id);
    harness.step();
    let ctx = harness.ctx.clone();
    harness
        .state_mut()
        .open_source_viewer(session_id, seq, &ctx);
    harness.step();
    harness.step();
    let first = harness
        .state()
        .source_viewer()
        .and_then(|viewer| viewer.output.clone())
        .expect("first page loaded");
    assert_eq!(first.offset, 0);
    assert_eq!(first.text.chars().count(), 8_000);
    assert!(first.truncated);
    assert_eq!(
        first.total_chars,
        u64::try_from(long_text.chars().count()).unwrap()
    );
    click_button(&mut harness, "Next page");
    harness.step();
    let second = harness
        .state()
        .source_viewer()
        .and_then(|viewer| viewer.output.clone())
        .expect("second page loaded");
    assert_eq!(second.offset, 8_000);
    assert_eq!(second.text.chars().count(), 200);
    assert!(!second.truncated);
    assert_eq!(format!("{}{}", first.text, second.text), long_text);
    click_button(&mut harness, "Previous page");
    harness.step();
    let back = harness
        .state()
        .source_viewer()
        .and_then(|viewer| viewer.output.clone())
        .expect("first page reloaded");
    assert_eq!(back.offset, 0);
    click_button(&mut harness, "Stage reattach");
    harness.step();
    let composer = harness
        .state()
        .composers
        .get(&session_id)
        .expect("composer for the active session");
    let staged = &composer.staged_refs[0];
    assert!(staged.prompt_text.contains("truncated to first page"));
    assert!(
        staged
            .source
            .as_ref()
            .is_some_and(|reattachment| reattachment.truncated)
    );
    harness.state_mut().shutdown();
}

fn write_archived_unavailable_session(env: &TestEnv) -> SessionId {
    let session_id = SessionId::from_u128(uuid::Uuid::now_v7().as_u128());
    let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &session_id);
    dir.ensure_layout().unwrap();
    let log = JsonlLog::for_session(&dir);
    let ts = jiff::Timestamp::from_second(1_800_000_200).unwrap();
    log.create(&SessionHeader::new(
        session_id,
        ts,
        env.workspace.clone(),
        "0.0.0",
    ))
    .unwrap();
    let turn_id = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 51, 0));
    let compaction_id: CompactionId = "0190f3a0-7c1e-7b2a-9d55-000000000051".parse().unwrap();
    log.append_batch(&[
        EventEnvelope::new(Seq(0), ts, SessionEvent::TurnStart { turn_id }),
        EventEnvelope::new(
            Seq(1),
            ts,
            SessionEvent::UserMessage {
                turn_id,
                content: vec![UserContentPart::Text {
                    text: "archived correction".to_owned(),
                }],
            },
        ),
        EventEnvelope::new(
            Seq(2),
            ts,
            SessionEvent::AssistantMessage {
                turn_id,
                step_id: StepId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 52, 0)),
                content: vec![AssistantPart::Text {
                    text: "old answer".to_owned(),
                }],
                provider_items: vec![],
                finish_reason: None,
            },
        ),
        EventEnvelope::new(
            Seq(3),
            ts,
            SessionEvent::BlockCompleted {
                block_id: BlockId::new(0),
                first_seq: Seq(2),
                last_seq: Seq(2),
                chars: 9,
                tool_results: 0,
                tools: BTreeMap::new(),
                preview: "old answer".to_owned(),
            },
        ),
        EventEnvelope::new(
            Seq(4),
            ts,
            SessionEvent::CompactionStart {
                compaction_id,
                trigger: CompactionTrigger::ModelBlocks,
            },
        ),
        EventEnvelope::new(
            Seq(5),
            ts,
            SessionEvent::CompactionSummary {
                compaction_id,
                block_range: BlockRange::new(BlockId::new(0), BlockId::new(0)).unwrap(),
                anchor_seq: Seq(1),
                shadowed_seqs: vec![Seq(1), Seq(2)],
                text: "old summary".to_owned(),
                chars: 11,
                chars_freed: None,
                model: None,
            },
        ),
        EventEnvelope::new(
            Seq(6),
            ts,
            SessionEvent::CompactionEnd {
                compaction_id,
                status: CompactionStatus::Ok,
            },
        ),
    ])
    .unwrap();
    let report = log
        .split_after_compaction(6, ts)
        .unwrap()
        .expect("session splits into sealed history");
    let segment_file = dir
        .events_path()
        .parent()
        .unwrap()
        .join(&report.segment_path);
    fs::remove_file(&segment_file).unwrap();
    session_id
}

#[test]
fn archived_unavailable_source_disables_reattach_with_a_clear_reason() {
    let env = TestEnv::new();
    let session_id = write_archived_unavailable_session(&env);

    let mut harness = env.harness(true);
    harness.set_size(egui::Vec2::new(1440.0, 900.0));
    harness.step();
    harness.step();
    harness.state_mut().refresh_session_list();
    harness.state_mut().select_session(session_id);
    harness.step();
    harness.step();
    assert!(
        harness.state().view.session(session_id).is_some(),
        "active checkpoint still loads without the sealed segment"
    );
    assert!(harness.state().view.session_load_error.is_none());
    let ctx = harness.ctx.clone();
    harness
        .state_mut()
        .open_source_viewer(session_id, Seq(1), &ctx);
    harness.step();
    harness.step();
    let viewer = harness.state().source_viewer().unwrap();
    assert!(viewer.output.is_none());
    assert!(viewer.unavailable.is_some());
    assert!(has_label_contains(&harness, "Archived source unavailable"));
    assert!(has_label_contains(&harness, "Reattach disabled:"));
    let stage = harness
        .query_by_label("Stage reattach")
        .expect("stage control remains visible but disabled");
    stage.click_accesskit();
    harness.step();
    assert!(
        harness
            .state()
            .composers
            .get(&session_id)
            .is_none_or(|composer| composer.staged_refs.is_empty()),
        "unavailable archived history never stages or substitutes summary text"
    );
    assert!(harness.state().source_viewer().is_some());
    harness.state_mut().shutdown();
}

#[test]
fn slide_out_sidebar_snap_toggle_and_width_guardrail() {
    let env = TestEnv::new();
    let mut harness = env.harness(true);
    harness.set_size(egui::Vec2::new(1280.0, 800.0));
    harness.step();
    harness.step();

    // Verify readability floor guardrail keeps >= 420 px for the stage and <= 65% for sidebar.
    let max_1280 = HarutalApp::sidebar_max_side_by_side(1280.0);
    assert!(
        (max_1280 - 832.0).abs() < 1.0,
        "at 1280 px, 65% (832) < 1280 - 420 (860); got {max_1280}"
    );
    let max_960 = HarutalApp::sidebar_max_side_by_side(960.0);
    assert!(
        (max_960 - 540.0).abs() < 1.0,
        "at 960 px, readability floor 960 - 420 (540) < 65% (624); got {max_960}"
    );

    // Widen to a custom side-by-side width (480 px), then click `→` Expand sessions.
    harness.state_mut().sidebar_width = 480.0;
    harness.state_mut().sidebar_saved_width = 480.0;
    harness.step();
    harness.step();
    click_button(&mut harness, "Expand sessions");
    harness.step();
    harness.step();
    assert!(harness.state().sidebar_expanded);
    assert!(harness.query_by_label("Collapse sessions").is_some());

    // Collapse back via `← Collapse` and confirm remembered side-by-side width is restored.
    click_button(&mut harness, "Collapse sessions");
    harness.step();
    harness.step();
    assert!(!harness.state().sidebar_expanded);
    assert!((harness.state().sidebar_width - 480.0).abs() < 1.0);

    // Ctrl+0 toggles expanded mode on and Escape collapses it cleanly.
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Num0);
    harness.step();
    harness.step();
    assert!(harness.state().sidebar_expanded);
    harness.key_press(egui::Key::Escape);
    harness.step();
    harness.step();
    assert!(!harness.state().sidebar_expanded);
    assert!((harness.state().sidebar_width - 480.0).abs() < 1.0);
    harness.state_mut().shutdown();
}

#[test]
fn top_bar_lineage_breadcrumb_navigates_to_parent_and_root_sessions() {
    let env = TestEnv::new();
    let mut harness = env.harness(true);
    harness.set_size(egui::Vec2::new(1280.0, 800.0));
    harness.step();
    harness.step();

    let now = jiff::Timestamp::now();
    let root_id = SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 950, 0));
    let child_id = SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 951, 0));
    let grandchild_id = SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 952, 0));
    let child_lineage = harutal_core::subagent::SubagentLineage {
        root_session_id: root_id,
        parent_session_id: root_id,
        depth: harutal_core::subagent::SubagentDepth::new(std::num::NonZeroU32::new(1).unwrap()),
        name: harutal_core::subagent::SubagentName::try_new("impl-1").unwrap(),
        role: None,
        workspace: harutal_core::subagent::SubagentWorkspace::Inherit,
        board: harutal_core::subagent::BoardParticipation::Isolated,
    };
    let grandchild_lineage = harutal_core::subagent::SubagentLineage {
        root_session_id: root_id,
        parent_session_id: child_id,
        depth: harutal_core::subagent::SubagentDepth::new(std::num::NonZeroU32::new(2).unwrap()),
        name: harutal_core::subagent::SubagentName::try_new("test-runner").unwrap(),
        role: None,
        workspace: harutal_core::subagent::SubagentWorkspace::Inherit,
        board: harutal_core::subagent::BoardParticipation::Isolated,
    };
    {
        let app = harness.state_mut();
        app.view.set_sessions(vec![
            SessionListItem {
                session_id: root_id,
                workspace: env.workspace.clone(),
                created_at: now,
                updated_at: now,
                title: Some("Root Feature".to_owned()),
                preview: None,
                preview_role: None,
                running: false,
                lineage: None,
            },
            SessionListItem {
                session_id: child_id,
                workspace: env.workspace.clone(),
                created_at: now,
                updated_at: now,
                title: None,
                preview: None,
                preview_role: None,
                running: false,
                lineage: Some(child_lineage),
            },
            SessionListItem {
                session_id: grandchild_id,
                workspace: env.workspace.clone(),
                created_at: now,
                updated_at: now,
                title: None,
                preview: None,
                preview_role: None,
                running: false,
                lineage: Some(grandchild_lineage),
            },
        ]);
        app.view.upsert_session(SessionViewModel::from_events(
            root_id,
            env.workspace.clone(),
            &[],
        ));
        app.view.upsert_session(SessionViewModel::from_events(
            child_id,
            env.workspace.clone(),
            &[],
        ));
        app.view.upsert_session(SessionViewModel::from_events(
            grandchild_id,
            env.workspace.clone(),
            &[],
        ));
        app.view.select_session(grandchild_id);
    }
    harness.step();
    harness.step();

    assert_eq!(
        harness.state().active_lineage_trail(),
        vec![
            (root_id, "Root Feature".to_owned()),
            (child_id, "impl-1".to_owned()),
        ]
    );
    // Click depth-1 parent in breadcrumb -> switches to child_id.
    harness
        .query_all_by_label("impl-1")
        .find(|node| node.rect().top() < 56.0)
        .expect("top bar impl-1 breadcrumb")
        .click_accesskit();
    harness.step();
    harness.step();
    assert_eq!(harness.state().view.active_session_id, Some(child_id));

    // Click root in breadcrumb -> switches to root_id.
    harness
        .query_all_by_label("Root Feature")
        .find(|node| node.rect().top() < 56.0)
        .expect("top bar Root Feature breadcrumb")
        .click_accesskit();
    harness.step();
    harness.step();
    assert_eq!(harness.state().view.active_session_id, Some(root_id));
    assert!(harness.state().active_lineage_trail().is_empty());
    harness.state_mut().shutdown();
}

fn child_lineage(
    root_id: SessionId,
    child_id_name: &str,
) -> harutal_core::subagent::SubagentLineage {
    harutal_core::subagent::SubagentLineage {
        root_session_id: root_id,
        parent_session_id: root_id,
        depth: harutal_core::subagent::SubagentDepth::new(std::num::NonZeroU32::new(1).unwrap()),
        name: harutal_core::subagent::SubagentName::try_new(child_id_name).unwrap(),
        role: None,
        workspace: harutal_core::subagent::SubagentWorkspace::Inherit,
        board: harutal_core::subagent::BoardParticipation::Isolated,
    }
}

fn write_session_log_with_lineage(
    env: &TestEnv,
    session_id: SessionId,
    lineage: Option<harutal_core::subagent::SubagentLineage>,
    events: &[EventEnvelope],
) -> JsonlLog {
    let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &session_id);
    dir.ensure_layout().unwrap();
    let log = JsonlLog::for_session(&dir);
    let ts = jiff::Timestamp::from_second(1_800_100_000).unwrap();
    log.create(
        &SessionHeader::new(session_id, ts, env.workspace.clone(), "0.0.0").with_lineage(lineage),
    )
    .unwrap();
    if !events.is_empty() {
        log.append_batch(events).unwrap();
    }
    log
}

#[test]
fn child_observer_forwarding_updates_child_view_live_state_and_refreshes_session_list() {
    let env = TestEnv::new();
    let mut harness = env.harness(true);
    harness.step();
    harness.step();
    let root_id = harness.state().view.active_session_id.unwrap();
    let child_id = SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1101, 0));
    let lineage = child_lineage(root_id, "child-live");
    let ts = jiff::Timestamp::from_second(1_800_100_010).unwrap();
    let turn_id = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1102, 0));
    let child_log =
        write_session_log_with_lineage(
            &env,
            child_id,
            Some(lineage.clone()),
            &[
                EventEnvelope::new(Seq(0), ts, SessionEvent::TurnStart { turn_id }),
                EventEnvelope::new(
                    Seq(1),
                    ts,
                    SessionEvent::Usage {
                        request_id: harutal_core::ids::RequestId::new_v7(
                            uuid::Timestamp::from_unix(uuid::NoContext, 1104, 0),
                        ),
                        attempt: std::num::NonZeroU32::new(1).unwrap(),
                        input_tokens: 2_400,
                        cached_input_tokens: Some(800),
                        output_tokens: 30,
                        reasoning_tokens: None,
                    },
                ),
            ],
        );
    harness.state_mut().refresh_session_list();
    assert!(
        harness
            .state()
            .view
            .sessions
            .iter()
            .any(|item| item.session_id == child_id),
        "child session must appear in the refreshed session list"
    );

    // Forward live child events through the real observer channel, then pump the UI loop.
    let observer = Arc::clone(&harness.state().child_observer);
    observer.on_child_event(child_id, UiEvent::StatusChanged(SessionStatus::RunningTurn));
    observer.on_child_event(
        child_id,
        UiEvent::EventAppended(EventEnvelope::new(
            Seq(0),
            ts,
            SessionEvent::TurnStart { turn_id },
        )),
    );
    observer.on_child_event(
        child_id,
        UiEvent::EventAppended(EventEnvelope::new(
            Seq(1),
            ts,
            SessionEvent::Usage {
                request_id: harutal_core::ids::RequestId::new_v7(uuid::Timestamp::from_unix(
                    uuid::NoContext,
                    1106,
                    0,
                )),
                attempt: std::num::NonZeroU32::new(1).unwrap(),
                input_tokens: 2_400,
                cached_input_tokens: Some(800),
                output_tokens: 40,
                reasoning_tokens: None,
            },
        )),
    );
    harness.step();
    harness.step();
    let app = harness.state();
    let child_view = app.view.session(child_id).expect("child view created");
    assert_eq!(child_view.status, SessionUiStatus::Running);
    assert_eq!(
        child_view.projection.context.last_input_tokens,
        Some(2_400),
        "forwarded usage updates the child context readout live"
    );
    let child_item = app
        .view
        .sessions
        .iter()
        .find(|item| item.session_id == child_id)
        .expect("child sidebar item");
    assert!(
        child_item.running,
        "sidebar running marker follows TurnStart"
    );
    assert_eq!(
        child_item.updated_at, ts,
        "sidebar updated_at follows events"
    );

    // Appending TurnEnd on disk and forwarding it must refresh the session list (a brand new
    // session log appears) and settle the child view back to Idle.
    let other_id = SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1107, 0));
    let other_lineage = child_lineage(root_id, "child-new");
    write_session_log_with_lineage(&env, other_id, Some(other_lineage), &[]);
    child_log
        .append_batch(&[EventEnvelope::new(
            Seq(2),
            ts,
            SessionEvent::TurnEnd {
                turn_id,
                reason: TurnEndReason::Complete,
            },
        )])
        .unwrap();
    observer.on_child_event(
        child_id,
        UiEvent::EventAppended(EventEnvelope::new(
            Seq(2),
            ts,
            SessionEvent::TurnEnd {
                turn_id,
                reason: TurnEndReason::Complete,
            },
        )),
    );
    harness.step();
    harness.step();
    let app = harness.state();
    assert_eq!(
        app.view.session(child_id).unwrap().status,
        SessionUiStatus::Idle,
        "forwarded TurnEnd + durable reload settles the child view"
    );
    assert!(
        app.view
            .sessions
            .iter()
            .any(|item| item.session_id == other_id),
        "turn-end event triggers a session list refresh"
    );
    assert!(
        !app.view
            .sessions
            .iter()
            .find(|item| item.session_id == child_id)
            .unwrap()
            .running,
        "settled child sidebar row is no longer running"
    );
    harness.state_mut().shutdown();
}

#[test]
fn cached_child_view_reloads_to_idle_on_settlement_and_reselection() {
    let env = TestEnv::new();
    let mut harness = env.harness(true);
    harness.step();
    harness.step();
    let root_id = harness.state().view.active_session_id.unwrap();
    let child_id = SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1111, 0));
    let lineage = child_lineage(root_id, "child-settle");
    let ts = jiff::Timestamp::from_second(1_800_100_100).unwrap();
    let turn_id = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1112, 0));
    write_session_log_with_lineage(
        &env,
        child_id,
        Some(lineage.clone()),
        &[
            EventEnvelope::new(Seq(0), ts, SessionEvent::TurnStart { turn_id }),
            EventEnvelope::new(
                Seq(1),
                ts,
                SessionEvent::TurnEnd {
                    turn_id,
                    reason: TurnEndReason::Complete,
                },
            ),
        ],
    );
    harness.state_mut().refresh_session_list();
    // Simulate a cached child view stuck in live `Running` state (for example after forwarded
    // live events that predate the durable TurnEnd).
    harness
        .state_mut()
        .view
        .upsert_session(SessionViewModel::from_events(
            child_id,
            env.workspace.clone(),
            &[],
        ));
    harness.state_mut().view.apply_ui_event(
        child_id,
        &UiEvent::StatusChanged(SessionStatus::RunningTurn),
    );
    harness.state_mut().view.set_session_running(child_id, true);
    assert_eq!(
        harness.state().view.session(child_id).unwrap().status,
        SessionUiStatus::Running
    );

    // Root `SubagentSettled` must mark the cached child for an immediate durable reload.
    let settled = UiEvent::EventAppended(EventEnvelope::new(
        Seq(10),
        ts,
        SessionEvent::SubagentSettled {
            child_session_id: child_id,
            name: lineage.name.clone(),
            status: harutal_core::subagent::SubagentStatus::Completed,
            usage: harutal_core::llm::UsageStats::default(),
            duration: Duration::from_secs(1),
            diff_summary: None,
            data_ref: None,
        },
    ));
    let mut durable = BTreeMap::new();
    let mut refresh_list = false;
    harness
        .state_mut()
        .handle_ui_event(root_id, &settled, &mut durable, &mut refresh_list);
    assert!(refresh_list, "settlement refreshes the session list");
    assert_eq!(
        durable.get(&child_id),
        Some(&true),
        "settled cached child must be force-reloaded"
    );
    for (session_id, force) in durable {
        harness
            .state_mut()
            .pending_reloads
            .entry(session_id)
            .and_modify(|pending| *pending |= force)
            .or_insert(force);
    }
    let ctx = harness.state().ctx.clone();
    harness.state_mut().flush_pending_reloads(&ctx);
    harness.state_mut().refresh_session_list();
    assert_eq!(
        harness.state().view.session(child_id).unwrap().status,
        SessionUiStatus::Idle,
        "settled child view transitions Running -> Idle after durable reload"
    );
    assert!(
        !harness
            .state()
            .view
            .sessions
            .iter()
            .find(|item| item.session_id == child_id)
            .unwrap()
            .running,
        "settled child sidebar row is cleared"
    );

    // Re-selecting an unbridged cached child also reloads its log instead of trusting stale live
    // status.
    harness.state_mut().view.apply_ui_event(
        child_id,
        &UiEvent::StatusChanged(SessionStatus::RunningTurn),
    );
    assert_eq!(
        harness.state().view.session(child_id).unwrap().status,
        SessionUiStatus::Running
    );
    harness.state_mut().select_session(child_id);
    assert_eq!(
        harness.state().view.session(child_id).unwrap().status,
        SessionUiStatus::Idle,
        "selecting an unbridged cached child refreshes its settled state from the log"
    );
    harness.state_mut().shutdown();
}

#[test]
fn source_badge_hides_live_and_renders_paradox_tooltips_for_shadowed_states() {
    let env = TestEnv::new();
    let (session_id, _seq) = write_source_viewer_session(&env, "Use CRLF for the export.");
    let mut harness = env.harness(true);
    harness.set_size(egui::Vec2::new(1440.0, 900.0));
    harness.step();
    harness.step();
    harness.state_mut().refresh_session_list();
    harness.state_mut().select_session(session_id);
    harness.step();
    harness.step();
    scroll_timeline_to_top(&mut harness);

    assert!(
        harness.query_by_label("source live").is_none(),
        "unshadowed live user messages hide the source button"
    );
    let summarized = harness
        .query_by_label("source summarized")
        .expect("shadowed user message keeps its source badge");
    let anchor = summarized.rect();
    assert!(
        harness.query_by_label("source archived").is_none(),
        "no archived badge in this fixture"
    );

    harness.state_mut().tooltips.open_locked(
        crate::paradox_tooltip::TipId::SourceSummarized(Some(
            BlockRange::new(BlockId::new(0), BlockId::new(0)).unwrap(),
        )),
        anchor,
        0,
    );
    harness.step();
    harness.step();
    assert!(has_label_contains(&harness, "Summarized user source"));
    assert!(has_label_contains(&harness, "summary block 0–0"));
    assert!(has_label_contains(&harness, "Stage reattach"));
    harness.state_mut().tooltips.close_all();
    harness.step();

    harness.state_mut().tooltips.open_locked(
        crate::paradox_tooltip::TipId::SourceArchived,
        anchor,
        0,
    );
    harness.step();
    harness.step();
    assert!(has_label_contains(&harness, "Archived user source"));
    assert!(has_label_contains(&harness, "older sealed log segment"));
    assert!(has_label_contains(&harness, "Stage reattach"));
    harness.state_mut().tooltips.close_all();
    harness.state_mut().shutdown();
}

fn write_warning_and_suggestion_session(
    env: &TestEnv,
) -> (SessionId, harutal_core::ids::SkillSuggestionId) {
    let ts = |sec: i64| jiff::Timestamp::from_second(1_700_000_000 + sec).unwrap();
    let session_id = SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 2_000, 0));
    let turn_id = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 2_001, 0));
    let suggestion_id = harutal_core::ids::SkillSuggestionId::from_u128(0x5555_6666);
    let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &session_id);
    dir.ensure_layout().unwrap();
    let log = JsonlLog::for_session(&dir);
    let header = SessionHeader::new(session_id, ts(2_000), env.workspace.clone(), "0.0.1");
    log.create(&header).unwrap();

    let events = vec![
        EventEnvelope::new(Seq(0), ts(2_001), SessionEvent::TurnStart { turn_id }),
        EventEnvelope::new(
            Seq(1),
            ts(2_002),
            SessionEvent::UserMessage {
                turn_id,
                content: vec![UserContentPart::Text {
                    text: "Run release check workflow".to_owned(),
                }],
            },
        ),
        EventEnvelope::new(
            Seq(2),
            ts(2_003),
            SessionEvent::AssistantMessage {
                turn_id,
                step_id: StepId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 2_003, 0)),
                content: vec![AssistantPart::Text {
                    text: "Checked release artifacts and tests.".to_owned(),
                }],
                finish_reason: Some(harutal_core::llm::FinishReason::Stop),
                provider_items: Vec::new(),
            },
        ),
        EventEnvelope::new(
            Seq(3),
            ts(2_004),
            SessionEvent::BlockCompleted {
                block_id: BlockId::new(0),
                first_seq: Seq(2),
                last_seq: Seq(2),
                chars: 36,
                tool_results: 0,
                tools: BTreeMap::new(),
                preview: "release check summary".to_owned(),
            },
        ),
        EventEnvelope::new(
            Seq(4),
            ts(2_005),
            SessionEvent::Diagnostic(harutal_core::error::SessionDiagnostic::Warning(
                harutal_core::error::DiagnosticWarning::RuntimeNotice {
                    message: "Turn 1 runtime diagnostic notice".to_owned(),
                },
            )),
        ),
        EventEnvelope::new(
            Seq(5),
            ts(2_006),
            SessionEvent::TurnEnd {
                turn_id,
                reason: TurnEndReason::Complete,
            },
        ),
    ];
    log.append_batch(&events).unwrap();

    // Persist a pending suggestion in Data `pending/skills/<id>/suggestion.json`.
    let suggestion_dir = env.xdg.pending_skills_dir().join(suggestion_id.to_string());
    fs::create_dir_all(&suggestion_dir).unwrap();
    let suggestion = harutal_core::skills::PendingSkillSuggestion {
        id: suggestion_id,
        source_session_id: session_id,
        snapshot_seq: Seq(5),
        name: harutal_core::skills::SkillName::try_new("release-check".to_owned()).unwrap(),
        description: harutal_core::skills::SkillDescription::try_new(
            "Use when running release checks before tagging.".to_owned(),
        )
        .unwrap(),
        blocks: vec![BlockRange::new(BlockId::new(0), BlockId::new(0)).unwrap()],
        created_at: harutal_core::ids::MillisTimestamp::new(ts(2_006)),
        updated_at: harutal_core::ids::MillisTimestamp::new(ts(2_006)),
        collision_note: None,
    };
    fs::write(
        suggestion_dir.join("suggestion.json"),
        serde_json::to_string_pretty(&suggestion).unwrap(),
    )
    .unwrap();

    // Seed one global native skill colliding with the suggestion + one project skill under .agents/skills.
    let global_skill = env.xdg.skills_dir().join("release-check");
    fs::create_dir_all(&global_skill).unwrap();
    fs::write(
        global_skill.join("SKILL.md"),
        "---\nname: release-check\ndescription: Existing global release checklist.\n---\nRun checks.\n",
    )
    .unwrap();
    let project_skill = env
        .workspace
        .join(".agents")
        .join("skills")
        .join("repo-lint");
    fs::create_dir_all(&project_skill).unwrap();
    fs::write(
        project_skill.join("SKILL.md"),
        "---\nname: repo-lint\ndescription: Workspace lint rules.\n---\nRun lint.\n",
    )
    .unwrap();
    fs::write(env.workspace.join("CLAUDE.md"), "# legacy\n").unwrap();

    (session_id, suggestion_id)
}

fn pump_host_frames(harness: &mut Harness<'_, HarutalApp>) {
    for _ in 0..8 {
        std::thread::sleep(Duration::from_millis(15));
        harness.step();
    }
}

#[test]
fn warnings_drawer_displays_diagnostics_marks_read_and_jumps_to_turn() {
    let env = TestEnv::new();
    let (session_id, _) = write_warning_and_suggestion_session(&env);
    let mut harness = env.harness(true);
    harness.set_size(egui::Vec2::new(1280.0, 800.0));
    pump_host_frames(&mut harness);
    harness.state_mut().refresh_session_list();
    harness.state_mut().select_session(session_id);
    pump_host_frames(&mut harness);

    assert!(harness.query_by_label("Warnings").is_some());
    harness.get_by_label("Warnings").click();
    pump_host_frames(&mut harness);

    assert!(has_label_contains(&harness, "App & Workspace"));
    assert!(has_label_contains(&harness, "CLAUDE.md"));
    assert!(has_label_contains(
        &harness,
        "Turn 1 runtime diagnostic notice"
    ));

    harness.get_by_label("Jump to Turn 1").click();
    harness.step();
    harness.step();
    assert!(has_label_contains(
        &harness,
        "Turn 1 runtime diagnostic notice"
    ));

    harness.get_by_label("Mark all read").click();
    harness.step();
    harness.step();
    assert_eq!(
        harness
            .state()
            .warnings_drawer
            .unread_count(harness.state().view.active_session()),
        0
    );
    harness.state_mut().shutdown();
}

#[test]
fn skills_browser_trust_toggle_and_trash_roundtrip_via_host_client() {
    let env = TestEnv::new();
    let (session_id, _) = write_warning_and_suggestion_session(&env);
    let mut harness = env.harness(true);
    harness.set_size(egui::Vec2::new(1280.0, 800.0));
    pump_host_frames(&mut harness);
    harness.state_mut().refresh_session_list();
    harness.state_mut().select_session(session_id);
    pump_host_frames(&mut harness);

    harness.get_by_label("Skills").click();
    pump_host_frames(&mut harness);
    assert!(has_label_contains(&harness, "writing-for-agents"));
    assert!(has_label_contains(&harness, "release-check"));

    // Disable then Trash then Restore the global native skill.
    harness.get_by_label("Disable").click();
    pump_host_frames(&mut harness);
    assert!(has_label_contains(&harness, "Enable"));
    harness.get_by_label("Move to Trash").click();
    pump_host_frames(&mut harness);
    harness.get_by_label_contains("Trash (1)").click();
    pump_host_frames(&mut harness);
    harness.get_by_label("Restore").click();
    pump_host_frames(&mut harness);
    harness.get_by_label("Global skills").click();
    pump_host_frames(&mut harness);
    assert!(has_label_contains(&harness, "release-check"));

    // Project skills starts untrusted; clicking Trust this workspace loads repo-lint.
    harness.get_by_label("Project skills").click();
    pump_host_frames(&mut harness);
    assert!(has_label_contains(&harness, "Workspace not trusted yet"));
    harness.get_by_label("Trust this workspace").click();
    pump_host_frames(&mut harness);
    assert!(has_label_contains(&harness, "Trusted workspace"));
    assert!(has_label_contains(&harness, "repo-lint"));
    harness.state_mut().shutdown();
}

#[test]
fn composer_suggestion_pill_previews_block_shows_collision_and_rejects() {
    let env = TestEnv::new();
    let (session_id, _) = write_warning_and_suggestion_session(&env);
    let mut harness = env.harness(true);
    harness.set_size(egui::Vec2::new(1280.0, 800.0));
    pump_host_frames(&mut harness);
    harness.state_mut().refresh_session_list();
    harness.state_mut().select_session(session_id);
    pump_host_frames(&mut harness);

    harness.get_by_label("Skill suggestions").click();
    pump_host_frames(&mut harness);
    assert!(has_label_contains(&harness, "Similar skill name"));
    harness.get_by_label("block 0").click();
    pump_host_frames(&mut harness);
    assert!(has_label_contains(&harness, "Checked release artifacts"));

    harness.get_by_label("Reject").click();
    pump_host_frames(&mut harness);
    assert!(!harness.state().suggestion_popover.open);
    assert!(
        harness
            .state()
            .skills_browser
            .pending_suggestions
            .is_empty()
    );
    harness.state_mut().shutdown();
}

#[test]
fn host_managed_session_sends_images_and_source_reattachments() {
    let env = TestEnv::new();
    env.server.push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_host_img", "got image and quote", 100)),
    );
    let mut harness = env.harness(true);
    harness.set_size(egui::Vec2::new(1280.0, 800.0));
    pump_host_frames(&mut harness);

    let (session_id, workspace, rx) = {
        let app = harness.state();
        let client = Arc::clone(app.host_client.as_ref().expect("host_client initialized"));
        let ws = env.workspace.clone();
        app.runtime.block_on(async move {
            let item = client.create_session(ws).await.unwrap();
            let (_ack, rx) = client
                .subscribe_session(harutal_host_proto::SubscribeRequest {
                    session_id: item.session_id,
                    since_seq: None,
                    generation: 1,
                    subscribe_tree: false,
                })
                .await
                .unwrap();
            (item.session_id, item.workspace, rx)
        })
    };

    {
        let app = harness.state_mut();
        app.host_subscriptions.insert(session_id, rx);
        assert!(!app.bridges.contains_key(&session_id));
        app.view
            .upsert_session(SessionViewModel::from_events(session_id, workspace, &[]));
        app.select_session(session_id);
    }

    let png_bytes = sample_png();
    let expected_digest = Sha256Digest::from_bytes(&png_bytes);
    let quote = "prior context".to_owned();
    let expected_quote_sha = Sha256Digest::from_bytes(quote.as_bytes());
    let source_state = harutal_core::source::SourceState::Summarized {
        summary_seq: Seq(1),
        block_range: BlockRange::new(BlockId::new(0), BlockId::new(0)).unwrap(),
    };
    let ctx = harness.ctx.clone();
    harness.state_mut().dispatch_send(
        SendRequest {
            text: "Look at this screenshot and note.".to_owned(),
            images: vec![harutal_agent::protocol::UserImageAttachment {
                name: Some("shot.png".to_owned()),
                bytes: png_bytes,
            }],
            reattachments: vec![harutal_agent::protocol::SourceReattachment {
                source: harutal_core::ids::UserMessageRef::new(Seq(0)),
                state: source_state,
                quote,
                truncated: false,
                redacted: false,
            }],
        },
        &ctx,
    );

    pump_until(&mut harness, Duration::from_secs(10), |app| {
        let dir = SessionDir::for_session(&env.xdg.sessions_dir(), &session_id);
        let log = JsonlLog::for_session(&dir);
        let has_turn_end = log.read_active_prefix().is_ok_and(|prefix| {
            prefix
                .events
                .iter()
                .any(|ev| matches!(ev.event, SessionEvent::TurnEnd { .. }))
        });
        let _ = app;
        has_turn_end
    });

    let session = harness.state().view.session(session_id).unwrap();
    assert!(
        !session
            .notices
            .iter()
            .any(|notice| matches!(notice.level, crate::view_model::NoticeLevel::Error)),
        "unexpected error notices: {:?}",
        session.notices
    );

    let events = env.log_events(session_id);
    let has_text_and_image = events.iter().any(|ev| match &ev.event {
        SessionEvent::UserMessage { content, .. } => {
            let has_text = content
                .iter()
                .any(|part| matches!(part, UserContentPart::Text { .. }));
            let has_image = content.iter().any(|part| match part {
                UserContentPart::Image(img) => img.sha256 == expected_digest,
                UserContentPart::Text { .. } => false,
            });
            has_text && has_image
        }
        _ => false,
    });
    assert!(
        has_text_and_image,
        "expected UserMessage with text and image digest {expected_digest}"
    );
    let has_reattach = events.iter().any(|ev| match &ev.event {
        SessionEvent::SourceReattach {
            sha256,
            chars,
            state,
            ..
        } => *sha256 == expected_quote_sha && *chars == 13 && *state == source_state,
        _ => false,
    });
    assert!(
        has_reattach,
        "expected SourceReattach event matching quote sha256"
    );
    let blob_path =
        SessionDir::for_session(&env.xdg.sessions_dir(), &session_id).blob_path(&expected_digest);
    assert!(blob_path.is_file(), "expected stored blob at {blob_path:?}");
    harness.state_mut().shutdown();
}

#[test]
fn slash_palette_inserts_inline_skill_and_expands_on_send_and_runs_builtin_commands() {
    let env = TestEnv::new();
    env.server.push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_slash_skill", "skill received", 100)),
    );
    let mut harness = env.harness(true);
    harness.set_size(egui::Vec2::new(1280.0, 800.0));
    pump_host_frames(&mut harness);

    pump_until(&mut harness, Duration::from_secs(5), |app| {
        app.skills_browser.catalog.is_some()
    });

    let session_id = harness.state().view.active_session_id.unwrap();
    if let Some(composer) = harness.state_mut().composers.get_mut(&session_id) {
        composer.request_focus();
    }
    harness.step();
    harness
        .input_mut()
        .events
        .push(egui::Event::Text("Please review with /wr".to_owned()));
    harness.step();
    harness.step();
    assert!(
        has_label_contains(&harness, "/writing-for-agents"),
        "slash palette must show matching bundled skill (catalog={:?}, draft={:?})",
        harness
            .state()
            .skills_browser
            .catalog
            .as_ref()
            .map(|c| c.skills.len()),
        harness
            .state()
            .composers
            .get(&session_id)
            .map(|c| c.draft())
    );

    // First Enter accepts the palette row without sending the message.
    harness.key_press(egui::Key::Enter);
    harness.step();
    harness.step();
    assert_eq!(
        harness.state().composers[&session_id].draft(),
        "Please review with /writing-for-agents "
    );
    assert!(
        env.server.captured_requests().is_empty(),
        "accepting a slash palette skill must not prematurely send the message"
    );

    // Second Enter sends the message, and the actor expands <skill name="writing-for-agents">.
    harness.key_press(egui::Key::Enter);
    pump_until(&mut harness, Duration::from_secs(10), |app| {
        let _ = app;
        env.log_events(session_id)
            .iter()
            .any(|ev| matches!(ev.event, SessionEvent::TurnEnd { .. }))
    });
    let user_text = env
        .log_events(session_id)
        .iter()
        .find_map(|ev| match &ev.event {
            SessionEvent::UserMessage { content, .. } => {
                content.iter().find_map(|part| match part {
                    UserContentPart::Text { text } => Some(text.clone()),
                    UserContentPart::Image(_) => None,
                })
            }
            _ => None,
        })
        .expect("UserMessage logged");
    assert!(
        user_text.contains("<skill name=\"writing-for-agents\">"),
        "expected inline skill body expansion, got: {user_text}"
    );

    // Leading `/sk` -> `/skills` command clears the draft and opens the Skills browser.
    if let Some(composer) = harness.state_mut().composers.get_mut(&session_id) {
        composer.set_draft("");
        composer.request_focus();
    }
    harness.step();
    harness
        .input_mut()
        .events
        .push(egui::Event::Text("/sk".to_owned()));
    harness.step();
    harness.step();
    harness.key_press(egui::Key::Enter);
    harness.step();
    harness.step();
    assert!(
        harness.state().skills_open,
        "accepting /skills must open the Skills browser"
    );
    assert!(
        harness.state().composers[&session_id].draft().is_empty(),
        "built-in command token must be cleared from draft"
    );
    harness.state_mut().shutdown();
}

mod visual_parity {
    include!("../visual_parity_tests.rs");
}
