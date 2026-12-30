//! Deterministic end-to-end tests for ADR 0049 Phase 2b roles, swarm filters, tree usage, and budgets.

#![expect(
    clippy::unwrap_used,
    reason = "integration tests assert deterministic invariants directly"
)]

#[expect(
    dead_code,
    reason = "shared worker binary helper is reused across integration suites"
)]
mod common;

use std::collections::BTreeMap;
use std::num::NonZeroU64;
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
use harutal_core::tools::RunCodeArgs;
use harutal_core::traits::{BlobReader, CancelToken, CodeRuntime, LlmClient};
use harutal_llm::ProviderResolver;
use harutal_store::fs::SessionDir;
use harutal_store::jsonl::JsonlLog;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc;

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

fn code_step_usage(
    call_id: &str,
    code: &str,
    input_tokens: u64,
    output_tokens: u64,
) -> Vec<StreamEvent> {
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
            output_tokens,
            reasoning_tokens: None,
            cached_input_tokens: None,
        }),
        StreamEvent::Completed {
            finish_reason: FinishReason::ToolCalls,
            response_id: None,
        },
    ]
}

fn text_step_usage(text: &str, input_tokens: u64, output_tokens: u64) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta(text.to_owned()),
        StreamEvent::Usage(UsageStats {
            input_tokens,
            output_tokens,
            reasoning_tokens: None,
            cached_input_tokens: None,
        }),
        StreamEvent::Completed {
            finish_reason: FinishReason::Stop,
            response_id: None,
        },
    ]
}

fn child_session_ids_by_name(events: &[EventEnvelope]) -> BTreeMap<String, SessionId> {
    let mut map = BTreeMap::new();
    for env in events {
        if let SessionEvent::SubagentSpawned {
            child_session_id,
            lineage,
            ..
        } = &env.event
        {
            map.insert(lineage.name.to_string(), *child_session_id);
        }
    }
    map
}

fn log_usage_sum(log: &JsonlLog) -> UsageStats {
    let mut total = UsageStats::default();
    for env in log
        .read_full_history_context_prefix()
        .unwrap()
        .prefix
        .events
    {
        if let SessionEvent::Usage {
            input_tokens,
            output_tokens,
            reasoning_tokens,
            cached_input_tokens,
            ..
        } = env.event
        {
            total = total.saturating_add(UsageStats {
                input_tokens,
                output_tokens,
                reasoning_tokens,
                cached_input_tokens,
            });
        }
    }
    total
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn python_role_validation_roster_and_headers() -> TestResult {
    let fixture = RlmTestFixture::new(|_| {}).await?;
    let root_id = fixture.root_session_id;
    let first_prompts: Arc<Mutex<BTreeMap<SessionId, String>>> =
        Arc::new(Mutex::new(BTreeMap::new()));
    let prompts_clone = Arc::clone(&first_prompts);

    let root_code = r#"
alpha = await tools.agents.spawn_rlm(name="alpha", role="core runtime", prompt="task-marker-alpha")
beta = await tools.agents.spawn_rlm(name="beta", role="ui panels", prompt="task-marker-beta")
gamma = await tools.agents.spawn_rlm(name="gamma", role="blind reviewer", board=False, prompt="task-marker-gamma")
u = await tools.agents.spawn_rlm(name="ui", role="  ui-shell  ", prompt="task-marker-ui")
norole = await tools.agents.spawn_rlm(name="norole", prompt="task-marker-norole")

codes = []
for bad in ["", "a\nb", "a\x01b", "x" * 121]:
    try:
        await tools.agents.spawn_rlm(prompt="bad role", role=bad)
    except Exception as err:
        rec = tools.parse_tool_error(str(err))
        codes.append(rec["code"] if rec else "NONE")

la = await tools.agents.list_agents()
by_name = {a["name"]: a for a in la["agents"]}
{
    "alpha_role": alpha.get("role"),
    "u_role": u.get("role"),
    "norole_role": norole.get("role"),
    "listed": {k: by_name[k].get("role") for k in ("alpha", "beta", "gamma", "ui", "norole")},
    "codes": codes,
    "count": len(la["agents"]),
    "has_tree_usage": "tree_usage" in la,
}
"#;

    let llm = ScriptedLlm::new(move |req, _cancel| {
        let prompts = Arc::clone(&prompts_clone);
        let code = root_code.to_owned();
        async move {
            if req.session_id == Some(root_id) {
                if count_tool_results(&req) == 0 {
                    code_step_events("root_roles", &code, 100)
                } else {
                    text_step_events("root-roles-done", 120)
                }
            } else {
                let sid = req.session_id.unwrap();
                let mut map = prompts.lock().unwrap();
                map.entry(sid).or_insert_with(|| last_user_text(&req));
                drop(map);
                text_step_events("child-ready", 40)
            }
        }
    });

    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let _ = driver.send_text("roles phase2b").await?;
    driver.close().await?;

    let root_events = log.read_active_prefix()?.events;
    let outputs = parsed_tool_outputs(&root_events);
    let summary = outputs
        .first()
        .ok_or_else(|| test_err("missing root roles run_code output"))?;
    assert_eq!(summary["alpha_role"], "core runtime");
    assert_eq!(summary["u_role"], "ui-shell");
    assert!(summary["norole_role"].is_null());
    assert_eq!(summary["listed"]["alpha"], "core runtime");
    assert_eq!(summary["listed"]["beta"], "ui panels");
    assert_eq!(summary["listed"]["gamma"], "blind reviewer");
    assert_eq!(summary["listed"]["ui"], "ui-shell");
    assert!(summary["listed"]["norole"].is_null());
    assert_eq!(
        summary["codes"],
        json!(["VALIDATION", "VALIDATION", "VALIDATION", "VALIDATION"])
    );
    assert_eq!(
        summary["count"], 5,
        "only the five valid spawns became children"
    );
    assert_eq!(summary["has_tree_usage"], true);

    let by_name = child_session_ids_by_name(&root_events);
    for (name, expected_role) in [
        ("alpha", Some("core runtime")),
        ("ui", Some("ui-shell")),
        ("gamma", Some("blind reviewer")),
        ("norole", None),
    ] {
        let child_id = by_name
            .get(name)
            .copied()
            .ok_or_else(|| test_err(format!("missing spawned child {name}")))?;
        let child_log = JsonlLog::for_session(&SessionDir::for_session(
            &fixture.xdg.sessions_dir(),
            &child_id,
        ));
        let header = child_log.read_header()?;
        assert_eq!(
            header
                .lineage()
                .and_then(|l| l.role.as_ref())
                .map(|r| r.as_ref()),
            expected_role,
            "child header lineage.role for {name}"
        );

        let prompts = first_prompts.lock().unwrap();
        let prompt_text = prompts
            .get(&child_id)
            .ok_or_else(|| test_err(format!("missing LLM first prompt for {name}")))?;
        match name {
            "alpha" => {
                assert!(
                    prompt_text.contains("Active Swarm Board peers: none currently joined"),
                    "{prompt_text}"
                );
                assert!(
                    prompt_text.contains("Your roster role: core runtime."),
                    "{prompt_text}"
                );
                assert!(prompt_text.ends_with("task-marker-alpha"));
            }
            "gamma" => {
                assert_eq!(
                    prompt_text.trim(),
                    "task-marker-gamma",
                    "isolated child must receive no roster block"
                );
            }
            "ui" => {
                assert!(
                    prompt_text.contains("Your roster role: ui-shell."),
                    "{prompt_text}"
                );
                assert!(
                    prompt_text.contains("- alpha (role: core runtime)"),
                    "{prompt_text}"
                );
                assert!(
                    prompt_text.contains("- beta (role: ui panels)"),
                    "{prompt_text}"
                );
                assert!(
                    !prompt_text.contains("- ui ("),
                    "own name not listed in peer lines: {prompt_text}"
                );
                assert!(
                    !prompt_text.contains("gamma"),
                    "isolated gamma excluded from ui roster: {prompt_text}"
                );
            }
            "norole" => {
                assert!(
                    prompt_text.contains("Swarm Board peer roster"),
                    "{prompt_text}"
                );
                assert!(!prompt_text.contains("Your roster role:"), "{prompt_text}");
                assert!(prompt_text.contains("- alpha (role: core runtime)"));
                assert!(
                    !prompt_text.contains("gamma"),
                    "isolated peer excluded from norole roster"
                );
            }
            _ => {}
        }
    }

    // Separate lookup for beta's prompt (not in the loop above).
    let beta_id = by_name
        .get("beta")
        .copied()
        .ok_or_else(|| test_err("missing beta"))?;
    let beta_prompt = first_prompts
        .lock()
        .unwrap()
        .get(&beta_id)
        .cloned()
        .ok_or_else(|| test_err("missing beta first prompt"))?;
    assert!(
        beta_prompt.contains("- alpha (role: core runtime)"),
        "{beta_prompt}"
    );
    assert!(
        beta_prompt.contains("Your roster role: ui panels."),
        "{beta_prompt}"
    );
    assert!(beta_prompt.ends_with("task-marker-beta"));
    let roster_section = beta_prompt
        .split("Your roster role:")
        .next()
        .unwrap_or_default();
    assert!(
        !roster_section.contains("- beta ("),
        "beta must not be its own peer: {roster_section}"
    );
    assert!(
        !roster_section.contains("gamma"),
        "gamma was spawned after beta and isolated: {roster_section}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn python_swarm_reply_to_for_me_and_isolated_permissions() -> TestResult {
    let fixture = RlmTestFixture::new(|_| {}).await?;
    let root_id = fixture.root_session_id;

    let root_code = r#"
root_a = await tools.swarm.post(body="root board root")
root_reply = await tools.swarm.post(body="root board reply", reply_to=root_a["post_id"])
bad_code = None
try:
    await tools.swarm.post(body="bad reply", reply_to="0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c99")
except Exception as err:
    rec = tools.parse_tool_error(str(err))
    bad_code = rec["code"] if rec else "NONE"

thread_before = await tools.swarm.read(reply_to=root_a["post_id"], for_me=False)
h_alpha = await tools.agents.spawn_rlm(
    name="alpha",
    role="poster",
    prompt="alpha board turn",
    context={"thread_root": root_a["post_id"], "root_seq": root_a["seq"]},
)
h_iso = await tools.agents.spawn_rlm(name="iso", prompt="iso probe", board=False)
{
    "root_id": root_a["post_id"],
    "reply_id": root_reply["post_id"],
    "bad_code": bad_code,
    "thread_ids_before": [p["post_id"] for p in thread_before["posts"]],
}
"#;

    let alpha_code = r#"
t_root = context["thread_root"]
mine = await tools.swarm.post(body="alpha authored post")
mention_all = await tools.swarm.post(body="@all alpha broadcast")
alpha_reply = await tools.swarm.post(body="alpha nested reply", reply_to=t_root)
for_me = await tools.swarm.read(for_me=True)
for_me_none = await tools.swarm.read(for_me=None, reply_to=None)
thread = await tools.swarm.read(reply_to=t_root)
thread_for_me = await tools.swarm.read(reply_to=t_root, for_me=True)
since_thread = await tools.swarm.read(reply_to=t_root, since_seq=context["root_seq"])
unknown_thread = await tools.swarm.read(reply_to="0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c98")
{
    "mine_id": mine["post_id"],
    "alpha_reply_id": alpha_reply["post_id"],
    "mention_all_id": mention_all["post_id"],
    "for_me_bodies": [p["body"] for p in for_me["posts"]],
    "for_me_none_count_ge": len(for_me_none["posts"]) >= len(for_me["posts"]),
    "thread_ids": [p["post_id"] for p in thread["posts"]],
    "thread_reply_tos": [p.get("reply_to") for p in thread["posts"]],
    "thread_for_me_ids": [p["post_id"] for p in thread_for_me["posts"]],
    "since_ids": [p["post_id"] for p in since_thread["posts"]],
    "unknown_len": len(unknown_thread["posts"]),
}
"#;

    let iso_code = r#"
codes = []
for thunk in (
    lambda: tools.swarm.read(for_me=True),
    lambda: tools.swarm.read(for_me=None, reply_to=None),
    lambda: tools.swarm.read(reply_to="0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11"),
    lambda: tools.swarm.post(body="@lead hello", reply_to=None),
):
    try:
        await thunk()
        codes.append("NO_ERROR")
    except Exception as err:
        rec = tools.parse_tool_error(str(err))
        codes.append(rec["code"] if rec else "NONE")
{"codes": codes}
"#;

    let alpha_code_owned = alpha_code.to_owned();
    let iso_code_owned = iso_code.to_owned();
    let llm = ScriptedLlm::new(move |req, _cancel| {
        let alpha_code = alpha_code_owned.clone();
        let iso_code = iso_code_owned.clone();
        let root_code = root_code.to_owned();
        async move {
            if req.session_id == Some(root_id) {
                if count_tool_results(&req) == 0 {
                    code_step_events("root_board", &root_code, 100)
                } else {
                    text_step_events("root-board-done", 120)
                }
            } else if last_user_text(&req).contains("iso probe") {
                if count_tool_results(&req) == 0 {
                    code_step_events("iso_board", &iso_code, 50)
                } else {
                    text_step_events("iso-done", 60)
                }
            } else if count_tool_results(&req) == 0 {
                code_step_events("alpha_board", &alpha_code, 50)
            } else {
                text_step_events("alpha-board-done", 60)
            }
        }
    });

    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let _ = driver.send_text("swarm phase2b").await?;
    driver.close().await?;

    let root_events = log.read_active_prefix()?.events;
    let root_outputs = parsed_tool_outputs(&root_events);
    let root_summary = &root_outputs[0];
    let root_post_id = root_summary["root_id"].as_str().unwrap().to_owned();
    assert_eq!(root_summary["bad_code"], "VALIDATION");
    assert_eq!(
        root_summary["thread_ids_before"],
        json!([root_post_id.clone(), root_summary["reply_id"].clone()])
    );

    let by_name = child_session_ids_by_name(&root_events);
    let alpha_id = by_name.get("alpha").copied().unwrap();
    let iso_id = by_name.get("iso").copied().unwrap();

    let alpha_log = JsonlLog::for_session(&SessionDir::for_session(
        &fixture.xdg.sessions_dir(),
        &alpha_id,
    ));
    let alpha_out = parsed_tool_outputs(&alpha_log.read_active_prefix()?.events);
    let a = &alpha_out[0];
    assert_eq!(
        a["for_me_bodies"],
        json!([
            "alpha authored post",
            "@all alpha broadcast",
            "alpha nested reply"
        ]),
        "alpha for_me has own posts and @all, excludes root non-mentioned posts"
    );
    assert_eq!(
        a["for_me_none_count_ge"], true,
        "for_me=None normalizes to false (all board posts)"
    );
    assert_eq!(
        a["thread_ids"],
        json!([
            root_post_id.clone(),
            root_summary["reply_id"].clone(),
            a["alpha_reply_id"].clone()
        ])
    );
    assert_eq!(
        a["thread_reply_tos"],
        json!([Value::Null, root_post_id.clone(), root_post_id.clone()])
    );
    assert_eq!(a["thread_for_me_ids"], json!([a["alpha_reply_id"].clone()]));
    assert_eq!(
        a["since_ids"],
        json!([
            root_summary["reply_id"].clone(),
            a["alpha_reply_id"].clone()
        ]),
        "since_seq composes with reply_to (excludes root post at seq <= since_seq)"
    );
    assert_eq!(a["unknown_len"], 0);

    let iso_log = JsonlLog::for_session(&SessionDir::for_session(
        &fixture.xdg.sessions_dir(),
        &iso_id,
    ));
    let iso_out = parsed_tool_outputs(&iso_log.read_active_prefix()?.events);
    assert_eq!(
        iso_out[0]["codes"],
        json!([
            "PERMISSION_DENIED",
            "PERMISSION_DENIED",
            "PERMISSION_DENIED",
            "PERMISSION_DENIED"
        ])
    );

    // Confirm unknown reply_to appended no extra SwarmPost beyond the legitimate ones.
    let board_post_count = root_events
        .iter()
        .filter(|env| matches!(env.event, SessionEvent::SwarmPost { .. }))
        .count();
    // root_a, root_reply, alpha mine, alpha @all, alpha_reply = 5 (bad reply rejected).
    assert_eq!(board_post_count, 5);
    let persisted_replies = root_events
        .iter()
        .filter(|env| {
            matches!(
                &env.event,
                SessionEvent::SwarmPost { reply_to, .. } if reply_to.is_some()
            )
        })
        .count();
    assert_eq!(
        persisted_replies, 2,
        "root_reply and alpha_reply persisted SessionEvent::SwarmPost.reply_to"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn python_list_agents_live_usage_and_tree_usage() -> TestResult {
    let fixture = RlmTestFixture::new(|_| {}).await?;
    let root_id = fixture.root_session_id;

    let root_code = r#"
import asyncio
h = await tools.agents.spawn_rlm(name="alpha", role="core runtime", prompt="usage child")
status = "running"
for _ in range(500):
    r = await tools.agents.get_result(agent_id=h["agent_id"])
    status = r["status"]
    if status != "running":
        break
    await asyncio.sleep(0.02)
la = await tools.agents.list_agents()
entry = [a for a in la["agents"] if a["name"] == "alpha"][0]
{
    "settled": status,
    "alpha_usage": entry["usage"],
    "alpha_role": entry.get("role"),
    "active": entry["active"],
    "tree_usage": la["tree_usage"],
}
"#;

    let llm = ScriptedLlm::new(move |req, _cancel| {
        let code = root_code.to_owned();
        async move {
            if req.session_id == Some(root_id) {
                if count_tool_results(&req) == 0 {
                    code_step_usage("root_usage_step", &code, 100, 15)
                } else {
                    text_step_usage("root-usage-done", 170, 10)
                }
            } else if count_tool_results(&req) == 0 {
                code_step_usage("child_u1", "'alpha-work'", 40, 15)
            } else {
                text_step_usage("alpha-usage-done", 60, 10)
            }
        }
    });

    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let _ = driver.send_text("usage check").await?;
    driver.close().await?;

    let root_events = log.read_active_prefix()?.events;
    let out = &parsed_tool_outputs(&root_events)[0];
    assert_eq!(out["settled"], "completed");
    assert_eq!(out["alpha_role"], "core runtime");
    assert_eq!(out["active"], false);
    assert_eq!(out["alpha_usage"]["input_tokens"], 100);
    assert_eq!(out["alpha_usage"]["output_tokens"], 25);
    assert_eq!(
        out["tree_usage"]["input_tokens"], 200,
        "root 100 + child (40+60) = 200"
    );
    assert_eq!(
        out["tree_usage"]["output_tokens"], 40,
        "root 15 + child (15+10) = 40"
    );

    // Cross-check totals against raw session logs.
    let by_name = child_session_ids_by_name(&root_events);
    let alpha_id = by_name.get("alpha").copied().unwrap();
    let alpha_log = JsonlLog::for_session(&SessionDir::for_session(
        &fixture.xdg.sessions_dir(),
        &alpha_id,
    ));
    let child_total = log_usage_sum(&alpha_log);
    assert_eq!(child_total.input_tokens, 100);
    assert_eq!(child_total.output_tokens, 25);
    let root_total = log_usage_sum(&log);
    assert_eq!(
        root_total.input_tokens, 270,
        "100 + 170 final root text step"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn python_tree_budget_blocks_spawn_resume_and_board_wake() -> TestResult {
    let fixture = RlmTestFixture::new(|config| {
        config.limits.subagent_tree_max_tokens = NonZeroU64::new(300);
    })
    .await?;
    let root_id = fixture.root_session_id;
    let root_requests = Arc::new(AtomicUsize::new(0));
    let root_req_clone = Arc::clone(&root_requests);

    let root_py1 = r#"
import asyncio
h = await tools.agents.spawn_rlm(name="alpha", prompt="budget child")
for _ in range(500):
    r = await tools.agents.get_result(agent_id=h["agent_id"])
    if r["status"] != "running":
        break
    await asyncio.sleep(0.02)
r["status"]
"#;

    let root_py2 = r#"
la = await tools.agents.list_agents()
alpha_entry = [a for a in la["agents"] if a["name"] == "alpha"][0]
codes = []
msg_ok = True
try:
    await tools.agents.spawn_rlm(name="second", prompt="blocked fresh")
except Exception as err:
    rec = tools.parse_tool_error(str(err))
    codes.append(rec["code"] if rec else "NONE")
    msg_ok = msg_ok and rec is not None and "budget exhausted" in rec["message"]
try:
    await tools.agents.spawn_rlm(prompt="blocked resume", resume=alpha_entry["agent_id"])
except Exception as err:
    rec = tools.parse_tool_error(str(err))
    codes.append(rec["code"] if rec else "NONE")
    msg_ok = msg_ok and rec is not None and "budget exhausted" in rec["message"]
ack = await tools.swarm.post(body="@lead budget board post")
page = await tools.swarm.read()
board_found = any(p["post_id"] == ack["post_id"] for p in page["posts"])
{
    "codes": codes,
    "msg_ok": msg_ok,
    "tree_usage": la["tree_usage"],
    "board_found": board_found,
}
"#;

    let py1 = root_py1.to_owned();
    let py2 = root_py2.to_owned();
    let llm = ScriptedLlm::new(move |req, _cancel| {
        let py1 = py1.clone();
        let py2 = py2.clone();
        let root_reqs = Arc::clone(&root_req_clone);
        async move {
            if req.session_id == Some(root_id) {
                let idx = root_reqs.fetch_add(1, Ordering::SeqCst);
                match idx {
                    0 => code_step_usage("root_budget_1", &py1, 100, 15),
                    1 => code_step_usage("root_budget_2", &py2, 200, 20),
                    _ => text_step_usage("root-budget-done", 50, 10),
                }
            } else {
                text_step_usage("alpha-budget-child", 60, 10)
            }
        }
    });

    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let _ = driver.send_text("budget cap check").await?;
    // Give a short window for any erroneous autonomous wake signals to fire (none should).
    let _ = driver.settle_remaining(Duration::from_millis(300)).await?;
    driver.close().await?;

    assert_eq!(
        root_requests.load(Ordering::SeqCst),
        3,
        "exactly three root LLM requests: no settlement or board-post autonomous wake turns once budget exhausted"
    );

    let root_events = log.read_active_prefix()?.events;
    let outputs = parsed_tool_outputs(&root_events);
    assert!(
        outputs.len() >= 2,
        "expected two root run_code outputs, got {outputs:?}"
    );
    let summary = &outputs[1];
    assert_eq!(
        summary["codes"],
        json!(["BUDGET_EXCEEDED", "BUDGET_EXCEEDED"])
    );
    assert_eq!(summary["msg_ok"], true);
    assert_eq!(
        summary["board_found"], true,
        "swarm.post still appends durably under budget exhaustion"
    );
    // Root step1 (100+15), child (60+10), root step2 LLM usage (200+20) -> input 360, output 45.
    assert_eq!(summary["tree_usage"]["input_tokens"], 360);
    assert_eq!(summary["tree_usage"]["output_tokens"], 45);

    let spawns = root_events
        .iter()
        .filter(|env| matches!(env.event, SessionEvent::SubagentSpawned { .. }))
        .count();
    assert_eq!(
        spawns, 1,
        "neither fresh nor resume spawn succeeded after budget exhaustion"
    );
    let board_posts = root_events
        .iter()
        .filter(|env| matches!(env.event, SessionEvent::SwarmPost { .. }))
        .count();
    assert_eq!(board_posts, 1, "board post persisted once");
    let settled_budget = root_events
        .iter()
        .any(|env| matches!(env.event, SessionEvent::SubagentSettled { .. }));
    assert!(
        settled_budget,
        "initial child settled normally before cap reached"
    );
    Ok(())
}
