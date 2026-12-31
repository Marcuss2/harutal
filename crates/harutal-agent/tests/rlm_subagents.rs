//! Deterministic end-to-end tests for reactive RLM subagents and the Swarm Board
//! (ADR 0049 amended 2026-12-30).

#![expect(
    clippy::unwrap_used,
    reason = "integration tests assert deterministic invariants directly"
)]
#![expect(
    clippy::too_many_lines,
    reason = "end-to-end reactive subagent scenarios are easier to read as one scripted flow"
)]

#[expect(
    dead_code,
    reason = "shared worker binary helper is reused across integration suites"
)]
mod common;

use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use harutal_agent::protocol::{SessionCommand, SessionCommandHandler as _, SessionStatus, UiEvent};
use harutal_agent::tools::pipeline::EventSink;
use harutal_agent::{
    MontyRuntime, MontyRuntimeConfig, SessionActor, SessionActorConfig, SessionEventSink,
    SessionResetSink,
};
use harutal_config::credentials::CredentialRef;
use harutal_config::schema::{ConfigV1, ModelConfig, ProviderConfig, ResponseState};
use harutal_config::xdg::XdgRoots;
use harutal_core::SecretString;
use harutal_core::content::UserContentPart;
use harutal_core::events::{EventEnvelope, SessionEvent, ToolOutcome, ToolResultPayload};
use harutal_core::ids::{ApiProtocol, BaseUrl, CallId, ModelId, ProviderId, SessionId};
use harutal_core::llm::{
    DiscoveredModel, EventStream, FinishReason, GenerateRequest, HistoryItem, ModelCapabilities,
    ModelDiscoveryRequest, Provenance, ProviderError, Resolved, StreamEvent, UsageStats,
};
use harutal_core::subagent::SubagentStatus;
use harutal_core::tools::RunCodeArgs;
use harutal_core::traits::{BlobReader, CancelToken, CodeRuntime, LlmClient};
use harutal_llm::{ConcurrencyLimitedLlmClient, ModelConcurrencyGate, ProviderResolver};
use harutal_store::fs::SessionDir;
use harutal_store::jsonl::JsonlLog;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::{Notify, mpsc};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn test_err(message: impl Into<String>) -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(std::io::Error::other(message.into()))
}

type ScriptFn = Arc<
    dyn Fn(
            GenerateRequest,
            CancelToken,
        ) -> Pin<Box<dyn std::future::Future<Output = Vec<StreamEvent>> + Send>>
        + Send
        + Sync,
>;

struct ScriptedLlm {
    handler: ScriptFn,
}

impl ScriptedLlm {
    fn new<F, Fut>(f: F) -> Arc<Self>
    where
        F: Fn(GenerateRequest, CancelToken) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Vec<StreamEvent>> + Send + 'static,
    {
        Arc::new(Self {
            handler: Arc::new(move |req, cancel| Box::pin(f(req, cancel))),
        })
    }
}

struct VecEventStream {
    fut: Option<Pin<Box<dyn std::future::Future<Output = Vec<StreamEvent>> + Send>>>,
    events: std::collections::VecDeque<StreamEvent>,
}

impl EventStream for VecEventStream {
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<StreamEvent>> {
        if let Some(event) = self.events.pop_front() {
            return Poll::Ready(Some(event));
        }
        if let Some(fut) = self.fut.as_mut() {
            match fut.as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(items) => {
                    self.fut = None;
                    self.events = items.into();
                }
            }
        }
        Poll::Ready(self.events.pop_front())
    }
}

impl LlmClient for ScriptedLlm {
    fn stream(
        &self,
        request: GenerateRequest,
        _blobs: &dyn BlobReader,
        cancel: CancelToken,
    ) -> Pin<Box<dyn EventStream>> {
        let fut = (self.handler)(request, cancel);
        Box::pin(VecEventStream {
            fut: Some(fut),
            events: std::collections::VecDeque::new(),
        })
    }

    fn discover_models(
        &self,
        _request: &ModelDiscoveryRequest,
        _cancel: CancelToken,
    ) -> Pin<
        Box<dyn std::future::Future<Output = Result<Vec<DiscoveredModel>, ProviderError>> + Send>,
    > {
        Box::pin(async { Ok(Vec::new()) })
    }
}

struct StaticResolver {
    config: ConfigV1,
}

impl ProviderResolver for StaticResolver {
    fn credential(&self, _provider: &ProviderId) -> Result<SecretString, ProviderError> {
        Ok(SecretString::from("test-secret-token"))
    }

    fn capabilities(&self, provider: &ProviderId, model: &ModelId) -> ModelCapabilities {
        if let Some(provider_cfg) = self.config.providers.get(provider)
            && let Ok(caps) = harutal_config::schema::resolve_model_capabilities(
                provider,
                provider_cfg,
                model,
                None,
            )
        {
            return caps;
        }
        let mut caps = ModelCapabilities::conservative_fallback();
        caps.context_window = Resolved::new(
            NonZeroU64::new(1_000_000).unwrap_or(NonZeroU64::MIN),
            Provenance::User,
        );
        caps
    }

    fn max_retries(&self, _provider: &ProviderId) -> u32 {
        0
    }

    fn timeout(&self, _provider: &ProviderId) -> Duration {
        Duration::from_secs(10)
    }
}

fn code_step_events(call_id: &str, code: &str, input_tokens: u64) -> Vec<StreamEvent> {
    let id = CallId::try_new(call_id).unwrap();
    vec![
        StreamEvent::ToolCallDone {
            id,
            args: RunCodeArgs {
                code: code.to_owned(),
                timeout: None,
            },
        },
        StreamEvent::Usage(UsageStats {
            input_tokens,
            output_tokens: 15,
            reasoning_tokens: None,
            cached_input_tokens: None,
        }),
        StreamEvent::Completed {
            finish_reason: FinishReason::ToolCalls,
            response_id: None,
        },
    ]
}

fn text_step_events(text: &str, input_tokens: u64) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta(text.to_owned()),
        StreamEvent::Usage(UsageStats {
            input_tokens,
            output_tokens: 10,
            reasoning_tokens: None,
            cached_input_tokens: None,
        }),
        StreamEvent::Completed {
            finish_reason: FinishReason::Stop,
            response_id: None,
        },
    ]
}

fn last_user_text(req: &GenerateRequest) -> String {
    req.history
        .iter()
        .rev()
        .find_map(|item| match item {
            HistoryItem::User { content } => {
                let mut out = String::new();
                for part in content {
                    if let UserContentPart::Text { text } = part {
                        out.push_str(text);
                    }
                }
                Some(out)
            }
            _ => None,
        })
        .unwrap_or_default()
}

fn count_tool_results(req: &GenerateRequest) -> usize {
    req.history
        .iter()
        .filter(|item| matches!(item, HistoryItem::ToolResult { .. }))
        .count()
}

fn runtime_notices(req: &GenerateRequest) -> Vec<String> {
    req.history
        .iter()
        .filter_map(|item| match item {
            HistoryItem::RuntimeNotice { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

struct RlmTestFixture {
    _temp: TempDir,
    xdg: XdgRoots,
    workspace: PathBuf,
    root_session_id: SessionId,
    config: ConfigV1,
    runtime: Arc<MontyRuntime>,
    worker_binary: PathBuf,
}

impl RlmTestFixture {
    async fn new(mut customize: impl FnMut(&mut ConfigV1)) -> TestResult<Self> {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace)?;
        let xdg = XdgRoots::for_home(temp.path())?;
        let root_session_id = SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 10, 0));
        let provider_id = ProviderId::try_new("mock")?;
        let model_id = ModelId::try_new("mock-model")?;
        let provider = ProviderConfig {
            display_name: "Mock".to_owned(),
            base_url: BaseUrl::parse("http://127.0.0.1:9")?,
            api: ApiProtocol::Responses,
            response_state: ResponseState::Stateless,
            credential: CredentialRef::parse("credential:mock")?,
            timeout_ms: 5_000,
            max_retries: 0,
            prompt_cache_key: false,
            models: BTreeMap::from([(model_id.clone(), ModelConfig::default())]),
        };
        let mut config = ConfigV1::default();
        config.agent.provider = provider_id.clone();
        config.agent.model = Some(model_id);
        config.providers.insert(provider_id, provider);
        customize(&mut config);
        config.validate()?;

        let worker_binary = common::worker::resolve_worker_binary()?;
        let mut tools = harutal_agent::tools::fs::descriptors();
        tools.push(harutal_agent::tools::shell::shell_descriptor());
        tools.extend(harutal_agent::tools::context_read::descriptors());
        if config.agent.subagents_enabled {
            tools.extend(harutal_agent::tools::agents::descriptors());
        }
        let runtime = Arc::new(
            MontyRuntime::new(MontyRuntimeConfig::new(worker_binary.clone()).with_tools(tools))
                .await?,
        );
        Ok(Self {
            _temp: temp,
            xdg,
            workspace,
            root_session_id,
            config,
            runtime,
            worker_binary,
        })
    }

    fn build_actor(
        &self,
        llm: Arc<dyn LlmClient>,
    ) -> TestResult<(SessionActor, Option<mpsc::UnboundedReceiver<()>>, JsonlLog)> {
        let dir = SessionDir::for_session(&self.xdg.sessions_dir(), &self.root_session_id);
        dir.ensure_layout()?;
        let log = JsonlLog::for_session(&dir);
        let sink: Arc<dyn EventSink> = Arc::new(SessionEventSink::new(log.clone()));
        let reset_sink = Arc::new(SessionResetSink::new(
            self.root_session_id,
            Arc::clone(&sink),
        ));
        let mut actor = SessionActor::new(SessionActorConfig {
            session_id: self.root_session_id,
            workspace: self.workspace.clone(),
            xdg: self.xdg.clone(),
            config: self.config.clone(),
            worker_binary: self.worker_binary.clone(),
            resolver: Arc::new(StaticResolver {
                config: self.config.clone(),
            }),
            llm,
            runtime: Arc::clone(&self.runtime) as Arc<dyn CodeRuntime>,
            clock: Arc::clone(&self.runtime) as Arc<dyn harutal_agent::ProgramClockPause>,
            sink,
            cancel: Arc::new(Mutex::new(CancelToken::new())),
            reset_sink,
            child_observer: None,
        })?;
        let wake_rx = actor.take_wake_receiver();
        Ok((actor, wake_rx, log))
    }
}

struct ActorDriver {
    actor: SessionActor,
    wake_rx: Option<mpsc::UnboundedReceiver<()>>,
}

impl ActorDriver {
    fn new(actor: SessionActor, wake_rx: Option<mpsc::UnboundedReceiver<()>>) -> Self {
        Self { actor, wake_rx }
    }

    fn final_status(events: &[UiEvent]) -> Option<SessionStatus> {
        events.iter().rev().find_map(|event| match event {
            UiEvent::StatusChanged(status) => Some(*status),
            _ => None,
        })
    }

    async fn send_and_settle(&mut self, command: SessionCommand) -> TestResult<Vec<UiEvent>> {
        let mut all = self.actor.handle(command).await?;
        let mut transitions = 0;
        loop {
            transitions += 1;
            if transitions > 40 {
                return Err(test_err("root did not settle after 40 reactive turns"));
            }
            match Self::final_status(&all) {
                Some(SessionStatus::Idle) => {
                    let wake_ready = self
                        .wake_rx
                        .as_mut()
                        .is_some_and(|rx| rx.try_recv().is_ok());
                    if wake_ready {
                        let events = self.actor.handle(SessionCommand::DeliverInbound).await?;
                        all.extend(events);
                        continue;
                    }
                    break;
                }
                Some(SessionStatus::WaitingForChildren { .. }) => {
                    let Some(rx) = self.wake_rx.as_mut() else {
                        return Err(test_err("actor has no wake receiver"));
                    };
                    let _ = tokio::time::timeout(Duration::from_secs(20), rx.recv())
                        .await
                        .map_err(|_timeout| test_err("timed out waiting for reactive wakeup"))?;
                    let events = self.actor.handle(SessionCommand::DeliverInbound).await?;
                    if events.is_empty() {
                        continue;
                    }
                    all.extend(events);
                }
                Some(
                    SessionStatus::Closed
                    | SessionStatus::RunningTurn
                    | SessionStatus::AwaitingApproval
                    | SessionStatus::Compacting,
                )
                | None => break,
            }
        }
        Ok(all)
    }

    async fn send_text(&mut self, text: &str) -> TestResult<Vec<UiEvent>> {
        self.send_and_settle(SessionCommand::SendMessage {
            text: text.to_owned(),
            images: Vec::new(),
        })
        .await
    }

    async fn send_turn(&mut self, text: &str) -> TestResult<Vec<UiEvent>> {
        Ok(self
            .actor
            .handle(SessionCommand::SendMessage {
                text: text.to_owned(),
                images: Vec::new(),
            })
            .await?)
    }

    async fn wait_wake_and_settle(&mut self, timeout: Duration) -> TestResult<Vec<UiEvent>> {
        let Some(rx) = self.wake_rx.as_mut() else {
            return Err(test_err("actor has no wake receiver"));
        };
        let _ = tokio::time::timeout(timeout, rx.recv())
            .await
            .map_err(|_timeout| test_err("timed out waiting for wakeup"))?;
        let mut all = self.actor.handle(SessionCommand::DeliverInbound).await?;
        let mut transitions = 0;
        loop {
            transitions += 1;
            if transitions > 40 {
                return Err(test_err("wake turn did not settle"));
            }
            match Self::final_status(&all) {
                Some(SessionStatus::WaitingForChildren { .. }) => {
                    let Some(rx) = self.wake_rx.as_mut() else {
                        return Err(test_err("actor has no wake receiver"));
                    };
                    let _ = tokio::time::timeout(timeout, rx.recv())
                        .await
                        .map_err(|_timeout| test_err("timed out waiting for wakeup"))?;
                    let events = self.actor.handle(SessionCommand::DeliverInbound).await?;
                    all.extend(events);
                }
                _ => break,
            }
        }
        Ok(all)
    }

    async fn settle_remaining(&mut self, idle_gap: Duration) -> TestResult<Vec<UiEvent>> {
        let mut all = Vec::new();
        while let Some(rx) = self.wake_rx.as_mut() {
            match tokio::time::timeout(idle_gap, rx.recv()).await {
                Ok(Some(())) => {
                    let events = self.actor.handle(SessionCommand::DeliverInbound).await?;
                    if events.is_empty() {
                        continue;
                    }
                    let mut transitions = 0;
                    let mut current = events;
                    loop {
                        transitions += 1;
                        if transitions > 40 {
                            return Err(test_err("wake turn did not settle"));
                        }
                        if let Some(SessionStatus::WaitingForChildren { .. }) =
                            Self::final_status(&current)
                        {
                            let Some(rx) = self.wake_rx.as_mut() else {
                                return Err(test_err("actor has no wake receiver"));
                            };
                            let _ = tokio::time::timeout(idle_gap, rx.recv())
                                .await
                                .map_err(|_timeout| test_err("timed out settling wake turn"))?;
                            current = self.actor.handle(SessionCommand::DeliverInbound).await?;
                            all.extend(current.iter().cloned());
                        } else {
                            all.extend(current);
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
        Ok(all)
    }

    async fn close(mut self) -> TestResult<()> {
        self.actor.close().await?;
        Ok(())
    }
}

fn parsed_tool_outputs(events: &[EventEnvelope]) -> Vec<Value> {
    events
        .iter()
        .filter_map(|event| match &event.event {
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { text }),
                ..
            } => serde_json::from_str::<Value>(text).ok(),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn non_blocking_spawn_waits_for_children_then_hydrates_get_result() -> TestResult {
    let fixture = RlmTestFixture::new(|_| {}).await?;
    let root_id = fixture.root_session_id;
    let llm = ScriptedLlm::new(move |req, _cancel| async move {
        let is_root = req.session_id == Some(root_id);
        if is_root {
            match count_tool_results(&req) {
                0 => code_step_events(
                    "root_spawn",
                    r#"
h = await tools.agents.spawn_rlm(name="worker", prompt="compute answer", context={"seed": 2})
{"agent_id": h["agent_id"], "status": h["status"], "name": h["name"], "has_text": "text" in h}
"#,
                    100,
                ),
                1 if runtime_notices(&req)
                    .iter()
                    .any(|notice| notice.contains("subagent settled")) =>
                {
                    code_step_events(
                        "root_get",
                        r#"
r = await tools.agents.get_result(agent_id=h["agent_id"])
{"status": r["status"], "text": r["text"], "data": r["data"]}
"#,
                        120,
                    )
                }
                1 => text_step_events("root-waiting", 120),
                _ => text_step_events("root-final", 140),
            }
        } else if count_tool_results(&req) == 0 {
            code_step_events(
                "child_work",
                r#"
await tools.agents.set_result(value={"answer": context["seed"] * 21, "items": [1, 2]})
"child-done"
"#,
                50,
            )
        } else {
            text_step_events("child-complete", 80)
        }
    });
    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let events = driver.send_text("start worker").await?;
    let statuses: Vec<SessionStatus> = events
        .iter()
        .filter_map(|event| match event {
            UiEvent::StatusChanged(status) => Some(*status),
            _ => None,
        })
        .collect();
    assert!(
        statuses
            .iter()
            .any(|status| matches!(status, SessionStatus::WaitingForChildren { .. })),
        "root must enter WaitingForChildren while the child runs: {statuses:?}"
    );
    assert_eq!(statuses.last(), Some(&SessionStatus::Idle));
    driver.close().await?;

    let events = log.read_active_prefix()?.events;
    let outputs = parsed_tool_outputs(&events);
    assert_eq!(outputs[0]["status"], "running");
    assert_eq!(outputs[0]["name"], "worker");
    assert_eq!(outputs[0]["has_text"], false);
    assert_eq!(outputs[1]["status"], "completed");
    assert_eq!(outputs[1]["text"], "child-complete");
    assert_eq!(outputs[1]["data"]["answer"], 42);
    assert_eq!(outputs[1]["data"]["items"], json!([1, 2]));
    assert!(events.iter().any(|event| matches!(
        &event.event,
        SessionEvent::RuntimeNotice { text } if text.contains("subagent settled")
    )));
    assert!(events.iter().any(|event| matches!(
        &event.event,
        SessionEvent::SubagentSettled {
            status: SubagentStatus::Completed,
            ..
        }
    )));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sleeping_waiting_child_does_not_hold_root_in_waiting_for_children() -> TestResult {
    let fixture = RlmTestFixture::new(|_| {}).await?;
    let root_id = fixture.root_session_id;
    let llm = ScriptedLlm::new(move |req, _cancel| async move {
        if req.session_id == Some(root_id) {
            if count_tool_results(&req) == 0 {
                code_step_events(
                    "root_sleep_check",
                    r#"
import asyncio
h = await tools.agents.spawn_rlm(name="sleeper", prompt="finish immediately")
for _ in range(200):
    r = await tools.agents.get_result(agent_id=h["agent_id"])
    if r["status"] != "running":
        break
    await asyncio.sleep(0.05)
r["status"]
"#,
                    100,
                )
            } else {
                text_step_events("root-done", 120)
            }
        } else {
            text_step_events("child-done", 50)
        }
    });
    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let events = driver.send_text("sleep check").await?;
    let statuses: Vec<SessionStatus> = events
        .iter()
        .filter_map(|event| match event {
            UiEvent::StatusChanged(status) => Some(*status),
            _ => None,
        })
        .collect();
    assert!(
        !statuses
            .iter()
            .any(|status| matches!(status, SessionStatus::WaitingForChildren { .. })),
        "a sleeping waiting child must not hold the root in WaitingForChildren: {statuses:?}"
    );
    assert_eq!(statuses.last(), Some(&SessionStatus::Idle));
    driver.close().await?;
    let events = log.read_active_prefix()?.events;
    let outputs = parsed_tool_outputs(&events);
    assert_eq!(outputs[0], "completed");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn busy_recipient_batches_posts_and_settlements_after_run_code() -> TestResult {
    let fixture = RlmTestFixture::new(|config| {
        config.permissions.mode = harutal_core::policy::PermissionMode::DangerFullAccess;
    })
    .await?;
    let root_id = fixture.root_session_id;
    let root_second_request_notices: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let notices_clone = Arc::clone(&root_second_request_notices);
    let llm = ScriptedLlm::new(move |req, _cancel| {
        let notices_clone = Arc::clone(&notices_clone);
        async move {
            let is_root = req.session_id == Some(root_id);
            if is_root {
                match count_tool_results(&req) {
                    0 => code_step_events(
                        "root_busy",
                        r#"
h = await tools.agents.spawn_rlm(name="poster", prompt="post while parent is busy")
await tools.shell.exec(command="sleep 0.5")
"root-program-done"
"#,
                        100,
                    ),
                    1 => {
                        notices_clone.lock().unwrap().extend(runtime_notices(&req));
                        text_step_events("root-turn-complete", 120)
                    }
                    _ => text_step_events("root-done", 140),
                }
            } else if count_tool_results(&req) == 0 {
                code_step_events(
                    "child_post",
                    r#"
await tools.swarm.post(body="@lead mid-program report")
await tools.agents.set_result(value={"ok": True})
"child-step-done"
"#,
                    50,
                )
            } else {
                text_step_events("child-settled", 80)
            }
        }
    });
    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let _ = driver.send_text("busy test").await?;
    driver.close().await?;

    let notices = root_second_request_notices.lock().unwrap().clone();
    assert!(
        notices
            .iter()
            .any(|notice| notice.contains("swarm board post")),
        "busy root must receive the board post before its next LLM step: {notices:?}"
    );
    assert!(
        notices
            .iter()
            .any(|notice| notice.contains("subagent settled")),
        "busy root must receive the settlement notice before its next LLM step: {notices:?}"
    );

    let events = log.read_active_prefix()?.events;
    let tool_result_seq = events
        .iter()
        .find_map(|event| match &event.event {
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { .. }),
                ..
            } => Some(event.seq),
            _ => None,
        })
        .ok_or_else(|| test_err("missing root run_code tool result"))?;
    let notice_seq = events
        .iter()
        .find_map(|event| match &event.event {
            SessionEvent::RuntimeNotice { text } if text.contains("swarm board post") => {
                Some(event.seq)
            }
            _ => None,
        })
        .ok_or_else(|| test_err("missing runtime notice event"))?;
    assert!(
        notice_seq > tool_result_seq,
        "inbound batch must be appended after run_code completes ({notice_seq:?} vs {tool_result_seq:?})"
    );
    let outputs = parsed_tool_outputs(&events);
    assert_eq!(outputs[0], json!("root-program-done"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_wakeup_evicts_worker_and_respawns_with_context_and_memory() -> TestResult {
    let fixture = RlmTestFixture::new(|_| {}).await?;
    let root_id = fixture.root_session_id;
    let llm = ScriptedLlm::new(move |req, _cancel| async move {
        let is_root = req.session_id == Some(root_id);
        if is_root {
            let user = last_user_text(&req);
            if user.contains("ping alpha") {
                let notices = runtime_notices(&req);
                let alpha_woken = notices.iter().any(|notice| {
                    notice.contains("subagent settled")
                        && notice.contains("name=alpha")
                        && notice.contains("alpha-woken")
                });
                match count_tool_results(&req) {
                    1 => code_step_events(
                        "root_ping",
                        r#"await tools.swarm.post(body="@alpha ping")"#,
                        120,
                    ),
                    2 if alpha_woken => code_step_events(
                        "root_result",
                        r#"
r = await tools.agents.get_result(agent_id=h["agent_id"])
{"status": r["status"], "data": r["data"]}
"#,
                        140,
                    ),
                    3 => text_step_events("root-final", 160),
                    _ => text_step_events("root-waiting", 130),
                }
            } else if count_tool_results(&req) == 0 {
                code_step_events(
                    "root_spawn",
                    r#"
h = await tools.agents.spawn_rlm(name="alpha", prompt="alpha init", context={"token": "ctx-alpha"})
h["name"]
"#,
                    100,
                )
            } else {
                text_step_events("root-ack", 110)
            }
        } else if runtime_notices(&req)
            .iter()
            .any(|notice| notice.contains("swarm board post"))
        {
            if count_tool_results(&req) <= 1 {
                code_step_events(
                    "alpha_wake",
                    r#"
assert context["token"] == "ctx-alpha"
assert memory.session["persist"]["n"] == 7
await tools.agents.set_result(value={"respawned": True})
"alpha-after-wake"
"#,
                    50,
                )
            } else {
                text_step_events("alpha-woken", 70)
            }
        } else if count_tool_results(&req) == 0 {
            code_step_events(
                "alpha_init",
                r#"
assert context["token"] == "ctx-alpha"
memory.session["persist"] = {"n": 7}
"alpha-init"
"#,
                50,
            )
        } else {
            text_step_events("alpha-initial-done", 70)
        }
    });
    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let _ = driver.send_text("start alpha").await?;

    let events = log.read_active_prefix()?.events;
    let alpha_id = events
        .iter()
        .find_map(|event| match &event.event {
            SessionEvent::SubagentSpawned {
                child_session_id,
                lineage,
                ..
            } if lineage.name.as_ref() == "alpha" => Some(*child_session_id),
            _ => None,
        })
        .ok_or_else(|| test_err("missing alpha spawn"))?;

    // Wait for the idle worker eviction task to discard alpha's Monty process.
    let mut evicted = false;
    for _ in 0..100 {
        if fixture.runtime.worker_pid(alpha_id).is_none() {
            evicted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        evicted,
        "idle board child worker must be evicted while waiting"
    );

    let _ = driver.send_turn("ping alpha").await?;
    let _ = driver.wait_wake_and_settle(Duration::from_secs(10)).await?;
    driver.close().await?;

    let root_events = log.read_active_prefix()?.events;
    let outputs = parsed_tool_outputs(&root_events);
    let final_output = outputs
        .last()
        .ok_or_else(|| test_err("missing root get_result output"))?;
    assert_eq!(final_output["status"], "completed");
    assert_eq!(final_output["data"]["respawned"], true);

    let child_dir = SessionDir::for_session(&fixture.xdg.sessions_dir(), &alpha_id);
    let child_events = JsonlLog::for_session(&child_dir)
        .read_active_prefix()?
        .events;
    let child_turn_starts = child_events
        .iter()
        .filter(|event| matches!(event.event, SessionEvent::TurnStart { .. }))
        .count();
    assert!(
        child_turn_starts >= 2,
        "alpha must respawn and run a second wake turn"
    );
    assert!(child_events.iter().any(|event| matches!(
        &event.event,
        SessionEvent::AssistantMessage { content, .. }
            if content.iter().any(|part| matches!(part, harutal_core::content::AssistantPart::Text { text } if text == "alpha-woken"))
    )));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn autonomous_board_ping_pong_stops_at_hop_limit() -> TestResult {
    let fixture = RlmTestFixture::new(|config| {
        config.limits.swarm_max_autonomous_hops = NonZeroU32::new(2).unwrap();
    })
    .await?;
    let root_id = fixture.root_session_id;
    let child_posts: Arc<Mutex<BTreeMap<SessionId, usize>>> = Arc::new(Mutex::new(BTreeMap::new()));
    let posts_clone = Arc::clone(&child_posts);
    let llm = ScriptedLlm::new(move |req, _cancel| {
        let posts_clone = Arc::clone(&posts_clone);
        async move {
            let is_root = req.session_id == Some(root_id);
            if is_root {
                let user = last_user_text(&req);
                if user.contains("kick") && count_tool_results(&req) == 2 {
                    return code_step_events(
                        "root_kick",
                        r#"await tools.swarm.post(body="@alpha go")"#,
                        120,
                    );
                }
                match count_tool_results(&req) {
                    0 => code_step_events(
                        "root_spawn",
                        r#"
a = await tools.agents.spawn_rlm(name="alpha", prompt="you are alpha")
b = await tools.agents.spawn_rlm(name="beta", prompt="you are beta")
[a["name"], b["name"]]
"#,
                        100,
                    ),
                    _ => text_step_events("root-ack", 130),
                }
            } else {
                let sid = req.session_id.unwrap();
                let identity = if last_user_text(&req).contains("alpha") {
                    "alpha"
                } else {
                    "beta"
                };
                let other = if identity == "alpha" { "beta" } else { "alpha" };
                let notices = runtime_notices(&req)
                    .iter()
                    .filter(|notice| notice.contains("swarm board post"))
                    .count();
                let posted = posts_clone.lock().unwrap().get(&sid).copied().unwrap_or(0);
                if notices > posted {
                    posts_clone.lock().unwrap().insert(sid, posted + 1);
                    code_step_events(
                        &format!("{identity}_post_{posted}"),
                        &format!("await tools.swarm.post(body=\"@{other} ping\")"),
                        50,
                    )
                } else if matches!(
                    req.history
                        .iter()
                        .rev()
                        .find(|item| !matches!(item, HistoryItem::RuntimeNotice { .. })),
                    Some(HistoryItem::ToolResult { .. })
                ) {
                    text_step_events(&format!("{identity}-posted"), 70)
                } else {
                    text_step_events("ready", 40)
                }
            }
        }
    });
    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let _ = driver.send_text("start ping pong").await?;
    let _ = driver.send_text("kick").await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    driver.close().await?;

    let events = log.read_active_prefix()?.events;
    let board_posts: Vec<&SessionEvent> = events
        .iter()
        .filter_map(|event| match &event.event {
            SessionEvent::SwarmPost { .. } => Some(&event.event),
            _ => None,
        })
        .collect();
    // root kick + alpha->beta + beta->alpha + alpha->beta (blocked dispatch) = 4 posts.
    assert!(
        board_posts.len() <= 4,
        "hop cutoff must bound autonomous board posts, got {}",
        board_posts.len()
    );
    let alpha_id = events
        .iter()
        .find_map(|event| match &event.event {
            SessionEvent::SubagentSpawned {
                child_session_id,
                lineage,
                ..
            } if lineage.name.as_ref() == "alpha" => Some(*child_session_id),
            _ => None,
        })
        .ok_or_else(|| test_err("missing alpha spawn"))?;
    let beta_id = events
        .iter()
        .find_map(|event| match &event.event {
            SessionEvent::SubagentSpawned {
                child_session_id,
                lineage,
                ..
            } if lineage.name.as_ref() == "beta" => Some(*child_session_id),
            _ => None,
        })
        .ok_or_else(|| test_err("missing beta spawn"))?;
    let turn_starts = |session_id: SessionId| -> TestResult<usize> {
        let dir = SessionDir::for_session(&fixture.xdg.sessions_dir(), &session_id);
        let events = JsonlLog::for_session(&dir).read_active_prefix()?.events;
        Ok(events
            .iter()
            .filter(|event| matches!(event.event, SessionEvent::TurnStart { .. }))
            .count())
    };
    let alpha_turns = turn_starts(alpha_id)?;
    let beta_turns = turn_starts(beta_id)?;
    assert!(
        alpha_turns <= 3,
        "alpha must stop after the hop limit, ran {alpha_turns} turns"
    );
    assert!(
        beta_turns <= 2,
        "beta must stop after the hop limit, ran {beta_turns} turns"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn isolated_child_cannot_use_board_but_still_notifies_parent() -> TestResult {
    let fixture = RlmTestFixture::new(|_| {}).await?;
    let root_id = fixture.root_session_id;
    let llm = ScriptedLlm::new(move |req, _cancel| async move {
        let is_root = req.session_id == Some(root_id);
        if is_root {
            match count_tool_results(&req) {
                0 => code_step_events(
                    "root_spawn",
                    r#"
h = await tools.agents.spawn_rlm(name="blind", prompt="isolated reviewer", board=False)
h["board"]
"#,
                    100,
                ),
                1 if runtime_notices(&req)
                    .iter()
                    .any(|notice| notice.contains("subagent settled")) =>
                {
                    code_step_events(
                        "root_get",
                        r#"
r = await tools.agents.get_result(agent_id=h["agent_id"])
{"status": r["status"], "data": r["data"]}
"#,
                        120,
                    )
                }
                1 => text_step_events("root-waiting", 120),
                _ => text_step_events("root-done", 140),
            }
        } else if count_tool_results(&req) == 0 {
            code_step_events(
                "blind_work",
                r#"
errors = []
for call in (
    lambda: tools.swarm.read(),
    lambda: tools.swarm.post(body="@lead hello"),
):
    try:
        await call()
    except Exception as err:
        errors.append(str(err))
await tools.agents.set_result(value={"isolated": True, "errors": len(errors)})
{"errors": errors}
"#,
                50,
            )
        } else {
            text_step_events("blind-done", 70)
        }
    });
    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let _ = driver.send_text("isolate").await?;
    driver.close().await?;

    let events = log.read_active_prefix()?.events;
    let outputs = parsed_tool_outputs(&events);
    assert_eq!(outputs[0], json!("isolated"));
    assert_eq!(outputs[1]["status"], "completed");
    assert_eq!(outputs[1]["data"]["isolated"], true);
    assert_eq!(outputs[1]["data"]["errors"], 2);
    assert!(events.iter().any(|event| matches!(
        &event.event,
        SessionEvent::RuntimeNotice { text } if text.contains("subagent settled")
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.event, SessionEvent::SwarmPost { .. })),
        "isolated child must not append board posts"
    );
    let child_id = events
        .iter()
        .find_map(|event| match &event.event {
            SessionEvent::SubagentSpawned {
                child_session_id, ..
            } => Some(*child_session_id),
            _ => None,
        })
        .unwrap();
    let child_dir = SessionDir::for_session(&fixture.xdg.sessions_dir(), &child_id);
    let child_events = JsonlLog::for_session(&child_dir)
        .read_active_prefix()?
        .events;
    let errors: Vec<String> = child_events
        .iter()
        .filter_map(|event| match &event.event {
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Err(error),
                ..
            } => Some(error.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(errors.len(), 2);
    assert!(
        errors.iter().all(|message| message.contains("isolated")),
        "isolated board calls must fail with the isolation reason: {errors:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scoped_cancel_stops_child_subtree_without_touching_siblings() -> TestResult {
    let fixture = RlmTestFixture::new(|config| {
        config.permissions.mode = harutal_core::policy::PermissionMode::DangerFullAccess;
    })
    .await?;
    let root_id = fixture.root_session_id;
    let grandchild_spawned = Arc::new(Notify::new());
    let grandchild_spawned_c = Arc::clone(&grandchild_spawned);
    let llm = ScriptedLlm::new(move |req, cancel| {
        let grandchild_spawned_c = Arc::clone(&grandchild_spawned_c);
        async move {
            let is_root = req.session_id == Some(root_id);
            if is_root {
                let notices = runtime_notices(&req);
                let blocker_settled = notices.iter().any(|notice| {
                    notice.contains("name=blocker") && notice.contains("status=cancelled")
                });
                let user = last_user_text(&req);
                if user.contains("cancel now") {
                    match count_tool_results(&req) {
                        1 => code_step_events(
                            "root_cancel",
                            r#"
r = await tools.agents.cancel(agent_id=ha["agent_id"])
{"cancelled": r["cancelled"]}
"#,
                            110,
                        ),
                        2 if blocker_settled => code_step_events(
                            "root_results",
                            r#"
ra = await tools.agents.get_result(agent_id=ha["agent_id"])
rb = await tools.agents.get_result(agent_id=hb["agent_id"])
{"a": ra["status"], "b": rb["status"]}
"#,
                            130,
                        ),
                        _ => text_step_events("root-waiting", 140),
                    }
                } else if count_tool_results(&req) == 0 {
                    code_step_events(
                        "root_spawn",
                        r#"
ha = await tools.agents.spawn_rlm(name="blocker", prompt="block until cancelled")
hb = await tools.agents.spawn_rlm(name="quick", prompt="finish quickly")
[ha["agent_id"], hb["agent_id"]]
"#,
                        100,
                    )
                } else {
                    text_step_events("root-ack", 140)
                }
            } else {
                let prompt = last_user_text(&req);
                if prompt.contains("block until cancelled") {
                    if count_tool_results(&req) == 0 {
                        code_step_events(
                            "blocker_spawn_grandchild",
                            r#"g = await tools.agents.spawn_rlm(name="grandchild", prompt="grandchild blocks")"#,
                            50,
                        )
                    } else {
                        grandchild_spawned_c.notify_one();
                        let _ = cancel.cancelled().await;
                        vec![StreamEvent::Failed(ProviderError::new(
                            harutal_core::llm::ProviderErrorKind::Cancelled,
                            "cancelled",
                        ))]
                    }
                } else if prompt.contains("grandchild blocks") {
                    let _ = cancel.cancelled().await;
                    vec![StreamEvent::Failed(ProviderError::new(
                        harutal_core::llm::ProviderErrorKind::Cancelled,
                        "cancelled",
                    ))]
                } else if count_tool_results(&req) == 0 {
                    code_step_events(
                        "quick_work",
                        r#"await tools.agents.set_result(value={"quick": True})"#,
                        50,
                    )
                } else {
                    text_step_events("quick-done", 60)
                }
            }
        }
    });
    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let _ = driver.send_turn("cancel test").await?;
    let spawned =
        tokio::time::timeout(Duration::from_secs(10), grandchild_spawned.notified()).await;
    assert!(spawned.is_ok(), "blocker did not spawn its grandchild");
    let _ = driver.send_turn("cancel now").await?;
    let _ = driver.settle_remaining(Duration::from_millis(500)).await?;
    driver.close().await?;

    let events = log.read_active_prefix()?.events;
    let outputs = parsed_tool_outputs(&events);
    let cancel_out = outputs
        .iter()
        .find(|value| value.get("cancelled").is_some())
        .ok_or_else(|| test_err("missing cancel output"))?;
    assert_eq!(cancel_out["cancelled"], true);
    let result_out = outputs
        .iter()
        .find(|value| value.get("a").is_some())
        .ok_or_else(|| test_err("missing get_result output"))?;
    assert_eq!(result_out["a"], "cancelled");
    assert_eq!(result_out["b"], "completed");

    let spawns: BTreeMap<SessionId, (String, SessionId)> = events
        .iter()
        .filter_map(|event| match &event.event {
            SessionEvent::SubagentSpawned {
                child_session_id,
                lineage,
                ..
            } => Some((
                *child_session_id,
                (lineage.name.to_string(), lineage.parent_session_id),
            )),
            _ => None,
        })
        .collect();
    let blocker_id = spawns
        .iter()
        .find_map(|(id, (name, _))| (name == "blocker").then_some(*id))
        .ok_or_else(|| test_err("missing blocker spawn"))?;
    let quick_id = spawns
        .iter()
        .find_map(|(id, (name, _))| (name == "quick").then_some(*id))
        .ok_or_else(|| test_err("missing quick spawn"))?;
    let blocker_dir = SessionDir::for_session(&fixture.xdg.sessions_dir(), &blocker_id);
    let blocker_events = JsonlLog::for_session(&blocker_dir)
        .read_active_prefix()?
        .events;
    let grandchild_id = blocker_events
        .iter()
        .find_map(|event| match &event.event {
            SessionEvent::SubagentSpawned {
                child_session_id,
                lineage,
                ..
            } if lineage.name.as_ref() == "grandchild"
                && lineage.parent_session_id == blocker_id =>
            {
                Some(*child_session_id)
            }
            _ => None,
        })
        .ok_or_else(|| test_err("missing grandchild spawn"))?;
    let settled_in = |source: &[EventEnvelope], id: SessionId| -> Option<SubagentStatus> {
        source.iter().rev().find_map(|event| match &event.event {
            SessionEvent::SubagentSettled {
                child_session_id,
                status,
                ..
            } if *child_session_id == id => Some(*status),
            _ => None,
        })
    };
    assert_eq!(
        settled_in(&events, blocker_id),
        Some(SubagentStatus::Cancelled)
    );
    assert_eq!(
        settled_in(&blocker_events, grandchild_id),
        Some(SubagentStatus::Cancelled)
    );
    assert_eq!(
        settled_in(&events, quick_id),
        Some(SubagentStatus::Completed)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_names_deduplicate_and_reserve_lead_all() -> TestResult {
    let fixture = RlmTestFixture::new(|_| {}).await?;
    let root_id = fixture.root_session_id;
    let llm = ScriptedLlm::new(move |req, _cancel| async move {
        let is_root = req.session_id == Some(root_id);
        if is_root {
            match count_tool_results(&req) {
                0 => code_step_events(
                    "root_names",
                    r#"
errors = []
for reserved in ("lead", "all"):
    try:
        await tools.agents.spawn_rlm(name=reserved, prompt="bad")
    except Exception as err:
        errors.append(str(err))
r1 = await tools.agents.spawn_rlm(name="reviewer", prompt="one")
r2 = await tools.agents.spawn_rlm(name="reviewer", prompt="two")
{"names": [r1["name"], r2["name"]], "errors": errors}
"#,
                    100,
                ),
                _ => text_step_events("root-done", 120),
            }
        } else {
            text_step_events("child-ok", 40)
        }
    });
    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let _ = driver.send_text("names").await?;
    driver.close().await?;
    let events = log.read_active_prefix()?.events;
    let outputs = parsed_tool_outputs(&events);
    assert_eq!(outputs[0]["names"], json!(["reviewer", "reviewer-2"]));
    let errors = outputs[0]["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 2);
    assert!(errors.iter().all(|error| {
        error
            .as_str()
            .is_some_and(|text| text.contains("TOOL_ERROR"))
    }));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn json_validation_errors_include_path_and_python_type() -> TestResult {
    let fixture = RlmTestFixture::new(|_| {}).await?;
    let root_id = fixture.root_session_id;
    let llm = ScriptedLlm::new(move |req, _cancel| async move {
        if req.session_id == Some(root_id) {
            if count_tool_results(&req) == 0 {
                code_step_events(
                    "root_validation",
                    r#"
errors = {}
try:
    await tools.agents.spawn_rlm(prompt="x", context={"rows": [1, {"data": b"x"}]})
except Exception as err:
    errors["context"] = str(err)
try:
    await tools.agents.set_result(value={"ok": 1, "bad": {1, 2}})
except Exception as err:
    errors["set_result"] = str(err)
errors
"#,
                    100,
                )
            } else {
                text_step_events("done", 120)
            }
        } else {
            text_step_events("child", 20)
        }
    });
    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let _ = driver.send_text("validation").await?;
    driver.close().await?;
    let events = log.read_active_prefix()?.events;
    let outputs = parsed_tool_outputs(&events);
    let errors = &outputs[0];
    let context_error = errors["context"].as_str().unwrap();
    let set_error = errors["set_result"].as_str().unwrap();
    assert!(
        context_error.contains("context.rows[1].data is bytes, expected a JSON type"),
        "unexpected context error: {context_error}"
    );
    assert!(
        set_error.contains("value.bad is set, expected a JSON type"),
        "unexpected set_result error: {set_error}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn per_model_concurrency_limit_serializes_requests_and_cancels_queued() -> TestResult {
    let fixture = RlmTestFixture::new(|config| {
        let provider = config
            .providers
            .get_mut(&ProviderId::try_new("mock").unwrap())
            .unwrap();
        provider.models.insert(
            ModelId::try_new("root-model").unwrap(),
            ModelConfig::default(),
        );
        provider.models.insert(
            ModelId::try_new("limited-model").unwrap(),
            ModelConfig {
                max_concurrent_requests: Some(NonZeroU32::new(1).unwrap()),
                ..ModelConfig::default()
            },
        );
        config.agent.model = Some(ModelId::try_new("root-model").unwrap());
        config.agent.subagent_provider = Some(ProviderId::try_new("mock").unwrap());
        config.agent.subagent_model = Some(ModelId::try_new("limited-model").unwrap());
    })
    .await?;
    let root_id = fixture.root_session_id;
    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let release_first = Arc::new(Notify::new());
    let first_entered = Arc::new(Notify::new());
    let in_flight_c = Arc::clone(&in_flight);
    let peak_c = Arc::clone(&peak);
    let release_c = Arc::clone(&release_first);
    let entered_c = Arc::clone(&first_entered);
    let llm = ScriptedLlm::new(move |req, cancel| {
        let in_flight_c = Arc::clone(&in_flight_c);
        let peak_c = Arc::clone(&peak_c);
        let release_c = Arc::clone(&release_c);
        let entered_c = Arc::clone(&entered_c);
        async move {
            let is_root = req.session_id == Some(root_id);
            if is_root {
                let user = last_user_text(&req);
                if user.contains("cancel queued") && count_tool_results(&req) == 1 {
                    return code_step_events(
                        "root_cancel",
                        r#"r = await tools.agents.cancel(agent_id=hc["agent_id"]); {"cancelled": r["cancelled"]}"#,
                        120,
                    );
                }
                match count_tool_results(&req) {
                    0 => code_step_events(
                        "root_spawn",
                        r#"
ha = await tools.agents.spawn_rlm(name="holder", prompt="hold permit")
hc = await tools.agents.spawn_rlm(name="queued", prompt="queue behind holder")
[ha["agent_id"], hc["agent_id"]]
"#,
                        100,
                    ),
                    _ => text_step_events("root-ack", 130),
                }
            } else {
                let prompt = last_user_text(&req);
                if prompt.contains("hold permit") {
                    let active = in_flight_c.fetch_add(1, Ordering::SeqCst) + 1;
                    peak_c.fetch_max(active, Ordering::SeqCst);
                    entered_c.notify_one();
                    let cancelled = cancel.cancelled();
                    tokio::pin!(cancelled);
                    tokio::select! {
                        () = &mut cancelled => {
                            in_flight_c.fetch_sub(1, Ordering::SeqCst);
                            return vec![StreamEvent::Failed(ProviderError::new(
                                harutal_core::llm::ProviderErrorKind::Cancelled,
                                "cancelled",
                            ))];
                        }
                        () = release_c.notified() => {}
                    }
                    in_flight_c.fetch_sub(1, Ordering::SeqCst);
                    text_step_events("holder-done", 60)
                } else if prompt.contains("queue behind holder") {
                    if cancel.is_cancelled() {
                        return vec![StreamEvent::Failed(ProviderError::new(
                            harutal_core::llm::ProviderErrorKind::Cancelled,
                            "cancelled",
                        ))];
                    }
                    let active = in_flight_c.fetch_add(1, Ordering::SeqCst) + 1;
                    peak_c.fetch_max(active, Ordering::SeqCst);
                    in_flight_c.fetch_sub(1, Ordering::SeqCst);
                    text_step_events("queued-done", 60)
                } else {
                    text_step_events("child-other", 40)
                }
            }
        }
    });
    let gate = Arc::new(ModelConcurrencyGate::new());
    let provider = ProviderId::try_new("mock")?;
    let model = ModelId::try_new("limited-model")?;
    gate.set_limit(&provider, &model, NonZeroU32::new(1));
    let base: Arc<dyn LlmClient> = llm;
    let gated: Arc<dyn LlmClient> =
        Arc::new(ConcurrencyLimitedLlmClient::new(base, Arc::clone(&gate)));
    let (actor, wake_rx, log) = fixture.build_actor(gated)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let _ = driver.send_turn("spawn holder and queued").await?;

    // Holder should now be inside its first LLM request holding the only permit.
    let entered = tokio::time::timeout(Duration::from_secs(5), first_entered.notified()).await;
    assert!(entered.is_ok(), "holder did not start");
    // Cancel the queued child while it waits for a permit without waiting for root to settle.
    let _ = driver
        .actor
        .handle(SessionCommand::SendMessage {
            text: "cancel queued".to_owned(),
            images: Vec::new(),
        })
        .await?;
    release_first.notify_one();
    let _ = driver.send_text("finish").await?;
    driver.close().await?;

    assert_eq!(
        peak.load(Ordering::SeqCst),
        1,
        "max_concurrent_requests=1 must serialize provider requests"
    );
    let events = log.read_active_prefix()?.events;
    let settled = |name: &str| -> Option<SubagentStatus> {
        let id = events.iter().find_map(|event| match &event.event {
            SessionEvent::SubagentSpawned {
                child_session_id,
                lineage,
                ..
            } if lineage.name.as_ref() == name => Some(*child_session_id),
            _ => None,
        })?;
        events.iter().rev().find_map(|event| match &event.event {
            SessionEvent::SubagentSettled {
                child_session_id,
                status,
                ..
            } if *child_session_id == id => Some(*status),
            _ => None,
        })
    };
    assert_eq!(settled("queued"), Some(SubagentStatus::Cancelled));
    assert_eq!(settled("holder"), Some(SubagentStatus::Completed));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queued_request_waits_for_permit_before_entering_provider_client() -> TestResult {
    let fixture = RlmTestFixture::new(|config| {
        let provider = config
            .providers
            .get_mut(&ProviderId::try_new("mock").unwrap())
            .unwrap();
        provider.models.insert(
            ModelId::try_new("root-model").unwrap(),
            ModelConfig::default(),
        );
        provider.models.insert(
            ModelId::try_new("limited-model").unwrap(),
            ModelConfig {
                max_concurrent_requests: Some(NonZeroU32::new(1).unwrap()),
                ..ModelConfig::default()
            },
        );
        config.agent.model = Some(ModelId::try_new("root-model").unwrap());
        config.agent.subagent_provider = Some(ProviderId::try_new("mock").unwrap());
        config.agent.subagent_model = Some(ModelId::try_new("limited-model").unwrap());
    })
    .await?;
    let root_id = fixture.root_session_id;
    let entered: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let holder_entered = Arc::new(Notify::new());
    let release_holder = Arc::new(Notify::new());
    let entered_c = Arc::clone(&entered);
    let in_flight_c = Arc::clone(&in_flight);
    let peak_c = Arc::clone(&peak);
    let holder_entered_c = Arc::clone(&holder_entered);
    let release_c = Arc::clone(&release_holder);
    let llm = ScriptedLlm::new(move |req, cancel| {
        let entered_c = Arc::clone(&entered_c);
        let in_flight_c = Arc::clone(&in_flight_c);
        let peak_c = Arc::clone(&peak_c);
        let holder_entered_c = Arc::clone(&holder_entered_c);
        let release_c = Arc::clone(&release_c);
        async move {
            if req.session_id == Some(root_id) {
                return match count_tool_results(&req) {
                    0 => code_step_events(
                        "root_spawn_two",
                        r#"
ha = await tools.agents.spawn_rlm(name="holder", prompt="hold permit")
hc = await tools.agents.spawn_rlm(name="queued", prompt="wait for permit")
[ha["agent_id"], hc["agent_id"]]
"#,
                        100,
                    ),
                    _ => text_step_events("root-ack", 120),
                };
            }
            let prompt = last_user_text(&req);
            let active = in_flight_c.fetch_add(1, Ordering::SeqCst) + 1;
            peak_c.fetch_max(active, Ordering::SeqCst);
            if prompt.contains("hold permit") {
                entered_c.lock().unwrap().push("holder".to_owned());
                holder_entered_c.notify_one();
                let cancelled = cancel.cancelled();
                tokio::pin!(cancelled);
                tokio::select! {
                    () = &mut cancelled => {
                        in_flight_c.fetch_sub(1, Ordering::SeqCst);
                        return vec![StreamEvent::Failed(ProviderError::new(
                            harutal_core::llm::ProviderErrorKind::Cancelled,
                            "cancelled",
                        ))];
                    }
                    () = release_c.notified() => {}
                }
                in_flight_c.fetch_sub(1, Ordering::SeqCst);
                text_step_events("holder-done", 60)
            } else {
                entered_c.lock().unwrap().push("queued".to_owned());
                in_flight_c.fetch_sub(1, Ordering::SeqCst);
                text_step_events("queued-done", 60)
            }
        }
    });
    let gate = Arc::new(ModelConcurrencyGate::new());
    let provider = ProviderId::try_new("mock")?;
    let model = ModelId::try_new("limited-model")?;
    gate.set_limit(&provider, &model, NonZeroU32::new(1));
    let base: Arc<dyn LlmClient> = llm;
    let gated: Arc<dyn LlmClient> =
        Arc::new(ConcurrencyLimitedLlmClient::new(base, Arc::clone(&gate)));
    let (actor, wake_rx, log) = fixture.build_actor(gated)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let _ = driver.send_turn("spawn holder and queued").await?;

    let entered_holder =
        tokio::time::timeout(Duration::from_secs(5), holder_entered.notified()).await;
    assert!(
        entered_holder.is_ok(),
        "holder did not enter the provider client"
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        entered.lock().unwrap().clone(),
        vec!["holder".to_owned()],
        "the queued request must not enter the provider client before acquiring a permit"
    );
    release_holder.notify_one();
    let mut queued_entered = false;
    for _ in 0..100 {
        if entered
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry == "queued")
        {
            queued_entered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        queued_entered,
        "the queued request must enter the provider client after the permit is released"
    );
    assert_eq!(
        entered.lock().unwrap().clone(),
        vec!["holder".to_owned(), "queued".to_owned()],
        "the queued request must only start its provider call after the holder released the permit"
    );
    let mut both_settled = false;
    for _ in 0..250 {
        if let Ok(prefix) = log.read_active_prefix() {
            let holder_ok = prefix.events.iter().any(|event| {
                matches!(
                    &event.event,
                    SessionEvent::SubagentSettled { name, status, .. }
                        if name.as_ref() == "holder" && *status == SubagentStatus::Completed
                )
            });
            let queued_ok = prefix.events.iter().any(|event| {
                matches!(
                    &event.event,
                    SessionEvent::SubagentSettled { name, status, .. }
                        if name.as_ref() == "queued" && *status == SubagentStatus::Completed
                )
            });
            if holder_ok && queued_ok {
                both_settled = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(both_settled, "both children must settle completed");
    let _ = driver.settle_remaining(Duration::from_millis(300)).await?;
    driver.close().await?;

    assert_eq!(
        peak.load(Ordering::SeqCst),
        1,
        "max_concurrent_requests=1 must serialize provider requests"
    );
    let events = log.read_active_prefix()?.events;
    let settled = |name: &str| -> Option<SubagentStatus> {
        let id = events.iter().find_map(|event| match &event.event {
            SessionEvent::SubagentSpawned {
                child_session_id,
                lineage,
                ..
            } if lineage.name.as_ref() == name => Some(*child_session_id),
            _ => None,
        })?;
        events.iter().rev().find_map(|event| match &event.event {
            SessionEvent::SubagentSettled {
                child_session_id,
                status,
                ..
            } if *child_session_id == id => Some(*status),
            _ => None,
        })
    };
    assert_eq!(settled("holder"), Some(SubagentStatus::Completed));
    assert_eq!(settled("queued"), Some(SubagentStatus::Completed));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn list_models_selectors_and_live_list_agents_heartbeat() -> TestResult {
    let fixture = RlmTestFixture::new(|config| {
        config.permissions.mode = harutal_core::policy::PermissionMode::DangerFullAccess;
        let mock = config
            .providers
            .get_mut(&ProviderId::try_new("mock").unwrap())
            .unwrap();
        mock.models
            .get_mut(&ModelId::try_new("mock-model").unwrap())
            .unwrap()
            .display_name = "shared".to_owned();
        mock.models.insert(
            ModelId::try_new("solo").unwrap(),
            ModelConfig {
                display_name: "solo".to_owned(),
                max_concurrent_requests: Some(NonZeroU32::new(3).unwrap()),
                ..ModelConfig::default()
            },
        );
        config.providers.insert(
            ProviderId::try_new("mock2").unwrap(),
            ProviderConfig {
                display_name: "Mock Two".to_owned(),
                base_url: BaseUrl::parse("http://127.0.0.1:9").unwrap(),
                api: ApiProtocol::Responses,
                response_state: ResponseState::Stateless,
                credential: CredentialRef::parse("credential:mock2").unwrap(),
                timeout_ms: 5_000,
                max_retries: 0,
                prompt_cache_key: false,
                models: BTreeMap::from([(
                    ModelId::try_new("other").unwrap(),
                    ModelConfig {
                        display_name: "shared".to_owned(),
                        ..ModelConfig::default()
                    },
                )]),
            },
        );
    })
    .await?;
    let root_id = fixture.root_session_id;
    let llm = ScriptedLlm::new(move |req, _cancel| async move {
        let is_root = req.session_id == Some(root_id);
        if is_root {
            if count_tool_results(&req) == 0 {
                code_step_events(
                    "root_observe",
                    r#"
h = await tools.agents.spawn_rlm(name="probe", prompt="slow shell")
await tools.shell.exec(command="sleep 0.15")
agents = await tools.agents.list_agents()
models = await tools.agents.list_models()
{"models": models["models"], "agents": agents["agents"], "agent_id": h["agent_id"]}
"#,
                    100,
                )
            } else {
                text_step_events("root-done", 120)
            }
        } else if count_tool_results(&req) == 0 {
            code_step_events(
                "probe_shell",
                r#"await tools.shell.exec(command="sleep 0.6")"#,
                50,
            )
        } else {
            text_step_events("probe-done", 70)
        }
    });
    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let _ = driver.send_text("observe").await?;
    driver.close().await?;
    let events = log.read_active_prefix()?.events;
    let outputs = parsed_tool_outputs(&events);
    let observed = &outputs[0];
    let models = observed["models"].as_array().unwrap();
    assert!(
        models
            .iter()
            .all(|model| model.get("display_name").is_none())
    );
    let selectors: Vec<String> = models
        .iter()
        .map(|model| model["selector"].as_str().unwrap().to_owned())
        .collect();
    assert!(selectors.contains(&"solo".to_owned()), "{selectors:?}");
    assert!(
        selectors.contains(&"mock/shared".to_owned()),
        "{selectors:?}"
    );
    assert!(
        selectors.contains(&"mock2/shared".to_owned()),
        "{selectors:?}"
    );
    let solo = models
        .iter()
        .find(|model| model["selector"] == "solo")
        .unwrap();
    assert_eq!(solo["max_concurrent_requests"], 3);
    let agent_id = observed["agent_id"].as_str().unwrap();
    let agents = observed["agents"].as_array().unwrap();
    let probe = agents
        .iter()
        .find(|agent| agent["agent_id"] == agent_id)
        .ok_or_else(|| test_err("probe child missing from list_agents"))?;
    assert_eq!(probe["active"], true);
    assert_eq!(probe["board"], "joined");
    assert!(probe["steps"].as_u64().unwrap_or(0) >= 1);
    assert!(probe["elapsed_ms"].is_u64());
    assert_eq!(probe["last_tool"], "shell.exec");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn isolated_board_false_child_evicts_worker_on_settlement() -> TestResult {
    let fixture = RlmTestFixture::new(|_| {}).await?;
    let root_id = fixture.root_session_id;
    let llm = ScriptedLlm::new(move |req, _cancel| async move {
        let is_root = req.session_id == Some(root_id);
        if is_root {
            if count_tool_results(&req) == 0 {
                code_step_events(
                    "root_spawn_solo",
                    r#"
h = await tools.agents.spawn_rlm(name="solo", prompt="work", board=False)
{"name": h["name"], "board": h["board"]}
"#,
                    100,
                )
            } else if runtime_notices(&req)
                .iter()
                .any(|notice| notice.contains("subagent settled"))
            {
                text_step_events("root-final", 130)
            } else {
                text_step_events("root-waiting", 110)
            }
        } else if count_tool_results(&req) == 0 {
            code_step_events("solo_work", r#""solo-done""#, 50)
        } else {
            text_step_events("solo-final", 70)
        }
    });
    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let _ = driver.send_text("start solo").await?;
    driver.close().await?;

    let events = log.read_active_prefix()?.events;
    let child_id = events
        .iter()
        .find_map(|event| match &event.event {
            SessionEvent::SubagentSpawned {
                child_session_id,
                lineage,
                ..
            } if lineage.name.as_ref() == "solo" => Some(*child_session_id),
            _ => None,
        })
        .ok_or_else(|| test_err("missing solo spawn"))?;
    let lineage = events
        .iter()
        .find_map(|event| match &event.event {
            SessionEvent::SubagentSpawned {
                lineage,
                child_session_id,
                ..
            } if *child_session_id == child_id => Some(lineage.clone()),
            _ => None,
        })
        .ok_or_else(|| test_err("missing solo lineage"))?;
    assert_eq!(
        lineage.board,
        harutal_core::subagent::BoardParticipation::Isolated
    );

    // The child must actually have spawned a Monty worker to run its code step.
    let child_dir = SessionDir::for_session(&fixture.xdg.sessions_dir(), &child_id);
    let child_events = JsonlLog::for_session(&child_dir)
        .read_active_prefix()?
        .events;
    assert!(
        child_events.iter().any(|event| matches!(
            event.event,
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { .. }),
                ..
            }
        )),
        "isolated child must have executed a run_code step in a Monty worker"
    );

    let mut evicted = false;
    for _ in 0..100 {
        if fixture.runtime.worker_pid(child_id).is_none() {
            evicted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        evicted,
        "isolated board=false child must evict its Monty worker upon settlement"
    );
    Ok(())
}
