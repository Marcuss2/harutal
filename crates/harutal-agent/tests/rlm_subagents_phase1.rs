//! Deterministic end-to-end regression tests for RLM subagent Phase 1 behaviors kept green
//! through the ADR 0049 reactive amendment: Python `context`/`data` (inline + `BlobStore`),
//! worktree isolation + shared `CARGO_TARGET_DIR`, `fork=True` + `resume`, tree limits and
//! permission ceiling, `subagents_enabled=false`, forwarded child approvals, cascading `Stop`,
//! and redacted blob handoff.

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
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command as StdCommand;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use harutal_agent::policy::PolicyEngine;
use harutal_agent::protocol::{SessionCommand, SessionCommandHandler as _, SessionStatus, UiEvent};
use harutal_agent::redactor::SecretRedactor;
use harutal_agent::tools::context_read::ContextBudget;
use harutal_agent::tools::fs::FsExecutor;
use harutal_agent::tools::pipeline::{
    ApprovalChannel, ApprovalOutcome, EventSink, ToolPipeline, ToolPipelineConfig,
};
use harutal_agent::{
    MontyRuntime, MontyRuntimeConfig, SessionActor, SessionActorConfig, SessionEventSink,
    SessionResetSink,
};
use harutal_config::credentials::CredentialRef;
use harutal_config::schema::{ConfigV1, ModelConfig, ProviderConfig, ResponseState, ShellPriority};
use harutal_config::xdg::XdgRoots;
use harutal_core::SecretString;
use harutal_core::compaction::CompactionPolicy;
use harutal_core::content::UserContentPart;
use harutal_core::error::ToolError;
use harutal_core::events::{EventEnvelope, SessionEvent, ToolOutcome, ToolResultPayload};
use harutal_core::ids::{
    ApiProtocol, ApprovalId, BaseUrl, CallId, ModelId, ProviderId, Seq, SessionId,
};
use harutal_core::llm::{
    DiscoveredModel, EventStream, FinishReason, GenerateRequest, HistoryItem, ModelCapabilities,
    ModelDiscoveryRequest, Provenance, ProviderError, ProviderErrorKind, Resolved, StreamEvent,
    UsageStats,
};
use harutal_core::policy::{ApprovalDecision, ApprovalPrompt, PermissionMode, ToolContext};
use harutal_core::subagent::{
    BoardParticipation, DataPayloadRef, InlineDataPayload, SpawnSeedRequest, SubagentStatus,
    SubagentWorkspace, WorkspaceRequest, WorktreeCargoTarget,
};
use harutal_core::tools::{
    AgentsSetResultArgs, AgentsSpawnRlmArgs, HostToolCall, RunCodeArgs, SwarmPostArgs,
};
use harutal_core::traits::{BlobReader, CancelToken, CodeRuntime, LlmClient, ToolExecutor as _};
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

fn run_git(dir: &Path, args: &[&str]) -> TestResult<String> {
    let output = StdCommand::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spawn_rlm_python_context_and_structured_data_inline_and_blob() -> TestResult {
    let fixture = RlmTestFixture::new(|_| {}).await?;
    let root_id = fixture.root_session_id;
    let child_prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let child_prompts_clone = Arc::clone(&child_prompts);

    let llm = ScriptedLlm::new(move |req, _cancel| {
        let child_prompts = Arc::clone(&child_prompts_clone);
        async move {
            let is_root = req.session_id == Some(root_id);
            if is_root {
                if count_tool_results(&req) == 0 {
                    let code = r#"
import asyncio
small = await tools.agents.spawn_rlm(
    name="small-worker",
    prompt="transform inline context",
    context={"items": [1, 2, 3], "tag": "inline-check"},
)
big_payload = {"rows": [{"i": i, "pad": "x" * 120} for i in range(600)]}
big = await tools.agents.spawn_rlm(
    name="big-worker",
    prompt="transform blob context",
    context=big_payload,
)
for _ in range(400):
    s = await tools.agents.get_result(agent_id=small["agent_id"])
    b = await tools.agents.get_result(agent_id=big["agent_id"])
    if s["status"] != "running" and b["status"] != "running":
        break
    await asyncio.sleep(0.05)
{
    "small_status": s["status"],
    "small_data": s["data"],
    "big_status": b["status"],
    "big_count": len(b["data"]["doubled"]),
    "big_last": b["data"]["doubled"][-1],
}
"#;
                    code_step_events("root_1", code, 100)
                } else {
                    text_step_events("root-complete", 120)
                }
            } else if count_tool_results(&req) == 0 {
                let user_text = last_user_text(&req);
                child_prompts.lock().unwrap().push(user_text.clone());
                if user_text.contains("transform inline context") {
                    let code = r#"
assert context["tag"] == "inline-check"
out = {"sum": sum(context["items"]), "nested": [True, None, 3.5]}
await tools.agents.set_result(value=out)
"ok-small"
"#;
                    code_step_events("child_small_1", code, 50)
                } else {
                    let code = r#"
rows = context["rows"]
assert len(rows) == 600
big_out = {"doubled": [{"i": r["i"] * 2, "pad": r["pad"]} for r in rows]}
await tools.agents.set_result(value=big_out)
"ok-big"
"#;
                    code_step_events("child_big_1", code, 60)
                }
            } else {
                text_step_events("child-done", 80)
            }
        }
    });

    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let _ = driver
        .send_text("test inline and blob context/data")
        .await?;
    driver.close().await?;

    let prompts = child_prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 2);
    for prompt in &prompts {
        assert!(prompt.contains("top-level variable `context`"));
        assert!(!prompt.contains(&"x".repeat(120)));
    }

    let events = log.read_active_prefix()?.events;
    let outputs = parsed_tool_outputs(&events);
    let parsed = outputs
        .first()
        .ok_or_else(|| test_err("root run_code output"))?;
    assert_eq!(parsed["small_status"], "completed");
    assert_eq!(parsed["small_data"]["sum"], 6);
    assert_eq!(parsed["small_data"]["nested"], json!([true, null, 3.5]));
    assert_eq!(parsed["big_status"], "completed");
    assert_eq!(parsed["big_count"], 600);
    assert_eq!(parsed["big_last"]["i"], 1198);

    let mut saw_inline_ctx = false;
    let mut saw_blob_ctx = false;
    let mut saw_inline_data = false;
    let mut saw_blob_data = false;
    for env in &events {
        match &env.event {
            SessionEvent::SubagentSpawned {
                lineage,
                context_ref,
                child_session_id,
                ..
            } => {
                assert_eq!(lineage.depth.get(), 1);
                assert_eq!(lineage.board, BoardParticipation::Joined);
                let child_dir =
                    SessionDir::for_session(&fixture.xdg.sessions_dir(), child_session_id);
                let child_header = JsonlLog::for_session(&child_dir).read_header()?;
                assert_eq!(child_header.lineage(), Some(lineage));
                match context_ref {
                    Some(DataPayloadRef::Inline(_)) => saw_inline_ctx = true,
                    Some(DataPayloadRef::Blob { .. }) => saw_blob_ctx = true,
                    None => {}
                }
            }
            SessionEvent::SubagentSettled {
                status, data_ref, ..
            } => {
                assert_eq!(*status, SubagentStatus::Completed);
                match data_ref {
                    Some(DataPayloadRef::Inline(_)) => saw_inline_data = true,
                    Some(DataPayloadRef::Blob { .. }) => saw_blob_data = true,
                    None => {}
                }
            }
            _ => {}
        }
    }
    assert!(saw_inline_ctx, "expected inline context ref");
    assert!(
        saw_blob_ctx,
        "expected blob-backed context ref for >64 KiB payload"
    );
    assert!(saw_inline_data, "expected inline data ref");
    assert!(
        saw_blob_data,
        "expected blob-backed data ref for >64 KiB result"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spawn_rlm_worktree_isolation_shared_cargo_target_and_diff_summary() -> TestResult {
    let fixture = RlmTestFixture::new(|config| {
        config.permissions.mode = PermissionMode::DangerFullAccess;
        config.limits.worktree_cargo_target = WorktreeCargoTarget::Shared;
    })
    .await?;

    run_git(&fixture.workspace, &["init"])?;
    run_git(
        &fixture.workspace,
        &["config", "user.email", "test@harutal.local"],
    )?;
    run_git(&fixture.workspace, &["config", "user.name", "Harutal Test"])?;
    std::fs::write(
        fixture.workspace.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )?;
    std::fs::write(fixture.workspace.join("README.md"), "initial\n")?;
    run_git(&fixture.workspace, &["add", "."])?;
    run_git(&fixture.workspace, &["commit", "-m", "init"])?;

    let root_id = fixture.root_session_id;
    let llm = ScriptedLlm::new(move |req, _cancel| async move {
        if req.session_id == Some(root_id) {
            if count_tool_results(&req) == 0 {
                let code = r#"
import asyncio
res = await tools.agents.spawn_rlm(
    name="impl-1",
    prompt="edit in worktree",
    workspace="worktree",
    board=False,
)
for _ in range(400):
    r = await tools.agents.get_result(agent_id=res["agent_id"])
    if r["status"] != "running":
        break
    await asyncio.sleep(0.05)
r["status"]
"#;
                code_step_events("root_wt", code, 100)
            } else {
                text_step_events("wt-done", 120)
            }
        } else if count_tool_results(&req) == 0 {
            let code = r#"
await tools.fs.write(path="README.md", content="initial\nupdated in worktree\n")
await tools.fs.write(path="added.txt", content="line1\nline2\n")
sh = await tools.shell.exec(command="printf '%s' \"$CARGO_TARGET_DIR\"")
await tools.agents.set_result(value={"cargo_target_dir": sh["stdout"]})
"edited"
"#;
            code_step_events("child_wt", code, 60)
        } else {
            text_step_events("child-wt-done", 80)
        }
    });

    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let _ = driver.send_text("worktree test").await?;
    driver.close().await?;

    assert_eq!(
        std::fs::read_to_string(fixture.workspace.join("README.md"))?,
        "initial\n"
    );
    assert!(!fixture.workspace.join("added.txt").exists());

    let expected_target = std::fs::canonicalize(&fixture.workspace)?.join("target");
    let events = log.read_active_prefix()?.events;
    let settled = events
        .iter()
        .find_map(|e| match &e.event {
            SessionEvent::SubagentSettled {
                status,
                diff_summary,
                data_ref,
                ..
            } => Some((*status, diff_summary.clone(), data_ref.clone())),
            _ => None,
        })
        .expect("subagent/settled event");
    assert_eq!(settled.0, SubagentStatus::Completed);
    let diff = settled.1.expect("worktree diff_summary");
    assert_eq!(diff.files_changed, 2);
    assert!(diff.insertions >= 3);
    assert!(diff.paths.contains(&PathBuf::from("README.md")));
    assert!(diff.paths.contains(&PathBuf::from("added.txt")));

    if let Some(DataPayloadRef::Inline(inline)) = settled.2 {
        let value = inline.value();
        assert_eq!(
            value["cargo_target_dir"],
            Value::String(expected_target.display().to_string())
        );
    } else {
        panic!("expected inline cargo_target_dir data");
    }

    let spawned_lineage = events
        .iter()
        .find_map(|e| match &e.event {
            SessionEvent::SubagentSpawned { lineage, .. } => Some(lineage.clone()),
            _ => None,
        })
        .expect("subagent/spawned");
    assert_eq!(spawned_lineage.board, BoardParticipation::Isolated);
    assert!(matches!(
        spawned_lineage.workspace,
        SubagentWorkspace::Worktree { .. }
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spawn_rlm_worktree_default_isolated_cargo_target() -> TestResult {
    let fixture = RlmTestFixture::new(|config| {
        config.permissions.mode = PermissionMode::DangerFullAccess;
    })
    .await?;
    assert_eq!(
        fixture.config.limits.worktree_cargo_target,
        WorktreeCargoTarget::Isolated
    );

    run_git(&fixture.workspace, &["init"])?;
    run_git(
        &fixture.workspace,
        &["config", "user.email", "test@harutal.local"],
    )?;
    run_git(&fixture.workspace, &["config", "user.name", "Harutal Test"])?;
    std::fs::write(
        fixture.workspace.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )?;
    std::fs::write(fixture.workspace.join("README.md"), "initial\n")?;
    run_git(&fixture.workspace, &["add", "."])?;
    run_git(&fixture.workspace, &["commit", "-m", "init"])?;

    let root_id = fixture.root_session_id;
    let llm = ScriptedLlm::new(move |req, _cancel| async move {
        if req.session_id == Some(root_id) {
            if count_tool_results(&req) == 0 {
                let code = r#"
import asyncio
res = await tools.agents.spawn_rlm(
    name="iso-1",
    prompt="check cargo target dir",
    workspace="worktree",
    board=False,
)
for _ in range(400):
    r = await tools.agents.get_result(agent_id=res["agent_id"])
    if r["status"] != "running":
        break
    await asyncio.sleep(0.05)
r["status"]
"#;
                code_step_events("root_wt_iso", code, 100)
            } else {
                text_step_events("wt-iso-done", 120)
            }
        } else if count_tool_results(&req) == 0 {
            let code = r#"
sh = await tools.shell.exec(command="printf '%s' \"$CARGO_TARGET_DIR\"")
await tools.agents.set_result(value={"cargo_target_dir": sh["stdout"]})
"checked"
"#;
            code_step_events("child_wt_iso", code, 60)
        } else {
            text_step_events("child-wt-iso-done", 80)
        }
    });

    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let _ = driver.send_text("isolated worktree test").await?;
    driver.close().await?;

    let events = log.read_active_prefix()?.events;
    let (child_session_id, status, data_ref) = events
        .iter()
        .find_map(|e| match &e.event {
            SessionEvent::SubagentSettled {
                child_session_id,
                status,
                data_ref,
                ..
            } => Some((*child_session_id, *status, data_ref.clone())),
            _ => None,
        })
        .expect("subagent/settled event");
    assert_eq!(status, SubagentStatus::Completed);
    let expected_worktree_target = fixture
        .xdg
        .state_dir()
        .join("worktrees")
        .join(child_session_id.to_string())
        .join("target");
    let root_target = std::fs::canonicalize(&fixture.workspace)?.join("target");
    assert_ne!(expected_worktree_target, root_target);
    if let Some(DataPayloadRef::Inline(inline)) = data_ref {
        assert_eq!(
            inline.value()["cargo_target_dir"],
            Value::String(expected_worktree_target.display().to_string())
        );
    } else {
        panic!("expected inline cargo_target_dir data");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spawn_rlm_fork_resume_and_mutual_exclusion() -> TestResult {
    let fixture = RlmTestFixture::new(|_| {}).await?;
    let root_id = fixture.root_session_id;
    let child_seen_histories: Arc<Mutex<Vec<usize>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&child_seen_histories);

    let llm = ScriptedLlm::new(move |req, _cancel| {
        let seen = Arc::clone(&seen_clone);
        async move {
            if req.session_id == Some(root_id) {
                let user = last_user_text(&req);
                if user.contains("seed parent") {
                    return text_step_events("Parent remembered ALPHA-42", 40);
                }
                let notices = runtime_notices(&req);
                if count_tool_results(&req) == 0 {
                    let code = r#"
import asyncio
first = await tools.agents.spawn_rlm(
    name="forked-1",
    prompt="what code did parent remember?",
    fork=True,
)
for _ in range(400):
    r = await tools.agents.get_result(agent_id=first["agent_id"])
    if r["status"] != "running":
        break
    await asyncio.sleep(0.05)
memory.session["fork_id"] = first["agent_id"]
second = await tools.agents.spawn_rlm(
    prompt="follow up on same child",
    resume=first["agent_id"],
)
conflict_err = None
try:
    await tools.agents.spawn_rlm(prompt="bad", fork=True, resume=first["agent_id"])
except Exception as err:
    conflict_err = str(err)
{
    "same_id": first["agent_id"] == second["agent_id"],
    "first_text": r["text"],
    "conflict": conflict_err is not None and "mutually exclusive" in conflict_err,
}
"#;
                    return code_step_events("root_fork", code, 80);
                }
                if count_tool_results(&req) >= 2 {
                    return text_step_events("done-fork-resume", 100);
                }
                if notices
                    .iter()
                    .filter(|notice| notice.contains("subagent settled"))
                    .count()
                    >= 2
                {
                    let code = r#"
r = await tools.agents.get_result(agent_id=memory.session["fork_id"])
{"second_text": r["text"]}
"#;
                    return code_step_events("root_resume_result", code, 90);
                }
                return text_step_events("waiting-resume", 85);
            }
            let has_alpha = req.history.iter().any(|item| match item {
                HistoryItem::Assistant { content, .. } => content.iter().any(|p| match p {
                    harutal_core::content::AssistantPart::Text { text } => {
                        text.contains("ALPHA-42")
                    }
                    harutal_core::content::AssistantPart::Reasoning { .. } => false,
                }),
                _ => false,
            });
            seen.lock().unwrap().push(req.history.len());
            let prompt = last_user_text(&req);
            if prompt.contains("follow up") {
                text_step_events(&format!("resumed:has_alpha={has_alpha}"), 60)
            } else {
                text_step_events(&format!("forked:has_alpha={has_alpha}"), 50)
            }
        }
    });

    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let _ = driver.send_text("seed parent with ALPHA-42").await?;
    let _ = driver.send_text("fork and resume").await?;
    driver.close().await?;

    let events = log.read_active_prefix()?.events;
    let outputs = parsed_tool_outputs(&events);
    let first = outputs
        .first()
        .ok_or_else(|| test_err("missing fork run_code output"))?;
    let second = outputs
        .get(1)
        .ok_or_else(|| test_err("missing resume run_code output"))?;
    assert_eq!(
        first["same_id"], true,
        "expected resume to keep agent_id: {first}"
    );
    assert_eq!(first["first_text"], "forked:has_alpha=true");
    assert_eq!(first["conflict"], true);
    assert_eq!(second["second_text"], "resumed:has_alpha=true");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spawn_rlm_depth_active_limits_and_permission_ceiling() -> TestResult {
    let fixture = RlmTestFixture::new(|config| {
        config.permissions.mode = PermissionMode::ReadOnly;
        config.limits.subagent_max_depth = NonZeroU32::new(1).unwrap();
        config.limits.subagent_max_active = NonZeroU32::new(1).unwrap();
    })
    .await?;
    let root_id = fixture.root_session_id;

    let llm = ScriptedLlm::new(move |req, _cancel| async move {
        if req.session_id == Some(root_id) {
            if count_tool_results(&req) == 0 {
                let code = r#"
import asyncio
async def try_spawn(name):
    try:
        return ("ok", await tools.agents.spawn_rlm(name=name, prompt="test limits"))
    except Exception as err:
        return ("err", str(err))

a, b = await asyncio.gather(try_spawn("c1"), try_spawn("c2"))
results = {}
for kind, val in (a, b):
    if kind == "ok":
        for _ in range(400):
            r = await tools.agents.get_result(agent_id=val["agent_id"])
            if r["status"] != "running":
                results[val["agent_id"]] = r["data"]
                break
            await asyncio.sleep(0.05)
{"a_kind": a[0], "b_kind": b[0], "a_val": a[1] if a[0] == "err" else "spawned", "b_val": b[1] if b[0] == "err" else "spawned", "results": results}
"#;
                code_step_events("root_lim", code, 100)
            } else {
                text_step_events("limits-checked", 120)
            }
        } else if count_tool_results(&req) == 0 {
            tokio::time::sleep(Duration::from_millis(80)).await;
            let code = r#"
depth_err = None
try:
    await tools.agents.spawn_rlm(prompt="depth 2 should fail")
except Exception as err:
    depth_err = str(err)

write_err = None
try:
    await tools.fs.write(path="nope.txt", content="denied")
except Exception as err:
    write_err = str(err)

await tools.agents.set_result(value={"depth_err": depth_err, "write_err": write_err})
"checked"
"#;
            code_step_events("child_lim", code, 60)
        } else {
            text_step_events("child-lim-done", 70)
        }
    });

    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let _ = driver.send_text("check limits").await?;
    driver.close().await?;

    let events = log.read_active_prefix()?.events;
    let outputs = parsed_tool_outputs(&events);
    let out = outputs
        .first()
        .ok_or_else(|| test_err("run_code output"))?
        .to_string();
    assert!(
        out.contains("active subagent limit reached"),
        "expected max_active rejection: {out}"
    );
    assert!(
        out.contains("subagent depth limit reached"),
        "expected max_depth rejection: {out}"
    );
    assert!(
        out.contains("read-only mode denies writes"),
        "expected permission ceiling: {out}"
    );
    assert!(!fixture.workspace.join("nope.txt").exists());
    Ok(())
}

struct NoopSink;
impl EventSink for NoopSink {
    fn append_batch(&self, _events: &[SessionEvent]) -> Result<Vec<Seq>, ToolError> {
        Ok(Vec::new())
    }
}

struct DenyApprovals;
impl ApprovalChannel for DenyApprovals {
    fn request<'a>(
        &'a self,
        _prompt: ApprovalPrompt,
        _cancel: CancelToken,
    ) -> Pin<Box<dyn std::future::Future<Output = ApprovalOutcome> + Send + 'a>> {
        Box::pin(async { ApprovalOutcome::Decided(ApprovalDecision::Deny) })
    }
}

#[tokio::test]
async fn subagents_disabled_omits_sdk_prompt_and_fails_closed() -> TestResult {
    let fixture = RlmTestFixture::new(|config| {
        config.agent.subagents_enabled = false;
    })
    .await?;

    let llm = ScriptedLlm::new(|_req, _cancel| async { text_step_events("ok", 10) });
    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let driver = ActorDriver::new(actor, wake_rx);
    driver.close().await?;

    let events = log.read_active_prefix()?.events;
    let system_text = events
        .iter()
        .find_map(|e| match &e.event {
            SessionEvent::SystemMessage { text, .. } => Some(text.clone()),
            _ => None,
        })
        .expect("system/message");
    assert!(!system_text.contains("## RLM subagents"));
    assert!(!system_text.contains("agents.spawn_rlm"));
    assert!(!system_text.contains("swarm.post"));

    let policy = PolicyEngine::with_xdg_roots(&fixture.workspace, &fixture.xdg)?;
    let pipeline = ToolPipeline::new(ToolPipelineConfig {
        session_id: fixture.root_session_id,
        policy: policy.clone(),
        redactor: SecretRedactor::empty(),
        sessions_root: fixture.xdg.sessions_dir(),
        budget: ContextBudget {
            context_window: NonZeroU64::new(1_000_000).unwrap(),
            output_limit_tokens: NonZeroU64::new(16_384).unwrap(),
            policy: CompactionPolicy::default(),
        },
        fs: Arc::new(FsExecutor::new(policy)),
        sink: Arc::new(NoopSink),
        approvals: Arc::new(DenyApprovals),
        permission_mode: PermissionMode::DangerFullAccess,
        shell_priority: ShellPriority::Low,
    })
    .with_subagents_enabled(false);

    assert!(
        pipeline
            .descriptors()
            .iter()
            .all(|d| !d.name.as_ref().starts_with("agents.")
                && !d.name.as_ref().starts_with("swarm."))
    );

    let ctx = ToolContext {
        session_id: fixture.root_session_id,
        workspace_root: fixture.workspace.clone(),
        permission_mode: PermissionMode::DangerFullAccess,
    };
    let err_spawn = pipeline
        .execute(
            &ctx,
            HostToolCall::AgentsSpawnRlm(AgentsSpawnRlmArgs {
                prompt: "hi".to_owned(),
                name: None,
                role: None,
                context: None,
                model: None,
                reasoning: None,
                workspace: WorkspaceRequest::Inherit,
                seed: SpawnSeedRequest::Fresh,
                board: BoardParticipation::Joined,
                permissions: None,
                compact_handoff: false,
                max_steps: None,
                timeout: None,
            }),
            CancelToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err_spawn, ToolError::PermissionDenied { .. }));

    let err_set = pipeline
        .execute(
            &ctx,
            HostToolCall::AgentsSetResult(AgentsSetResultArgs {
                value: DataPayloadRef::Inline(InlineDataPayload::new_bounded(json!(1)).unwrap()),
            }),
            CancelToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err_set, ToolError::PermissionDenied { .. }));

    let err_swarm = pipeline
        .execute(
            &ctx,
            HostToolCall::SwarmPost(SwarmPostArgs {
                body: "@lead hi".to_owned(),
                reply_to: None,
            }),
            CancelToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err_swarm, ToolError::PermissionDenied { .. }));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forwarded_child_approval_and_cascading_stop() -> TestResult {
    let fixture = RlmTestFixture::new(|config| {
        config.permissions.mode = PermissionMode::WorkspaceWrite;
    })
    .await?;
    let root_id = fixture.root_session_id;

    let llm = ScriptedLlm::new(move |req, _cancel| async move {
        if req.session_id == Some(root_id) {
            let notices = runtime_notices(&req);
            if count_tool_results(&req) == 0 {
                code_step_events(
                    "root_appr",
                    r#"
h = await tools.agents.spawn_rlm(name="shell-child", prompt="run echo")
memory.session["child_id"] = h["agent_id"]
h["name"]
"#,
                    80,
                )
            } else if count_tool_results(&req) == 1
                && notices
                    .iter()
                    .any(|notice| notice.contains("subagent settled"))
            {
                code_step_events(
                    "root_appr_result",
                    r#"
r = await tools.agents.get_result(agent_id=memory.session["child_id"])
r["data"]
"#,
                    90,
                )
            } else if count_tool_results(&req) >= 2 {
                text_step_events("approval-flow-complete", 100)
            } else {
                text_step_events("root-waiting-approval", 85)
            }
        } else if count_tool_results(&req) == 0 {
            code_step_events(
                "child_sh",
                r#"sh = await tools.shell.exec(command="echo child-approved")
await tools.agents.set_result(value={"out": sh["stdout"].strip()})
"ran""#,
                50,
            )
        } else {
            text_step_events("child-approved-done", 60)
        }
    });

    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let paused_events = driver
        .send_text("spawn child needing shell approval")
        .await?;
    let mut approval_id: Option<ApprovalId> = None;
    let mut saw_tagged_reason = false;
    for event in &paused_events {
        if let UiEvent::ApprovalRequired {
            approval_id: id,
            prompt,
            child_session_id,
        } = event
        {
            assert!(
                child_session_id.is_some(),
                "expected forwarded child_session_id"
            );
            approval_id = Some(*id);
            if prompt.reason.contains("[subagent:shell-child]") {
                saw_tagged_reason = true;
            }
        }
    }
    let approval_id = approval_id.expect("forwarded child approval_id");
    assert!(
        saw_tagged_reason,
        "expected [subagent:shell-child] tag in approval prompt"
    );

    let _decided = driver
        .actor
        .handle(SessionCommand::DecideApproval {
            approval_id,
            decision: ApprovalDecision::Once,
        })
        .await?;
    let _ = driver.wait_wake_and_settle(Duration::from_secs(10)).await?;
    driver.close().await?;

    let events = log.read_active_prefix()?.events;
    let outputs = parsed_tool_outputs(&events);
    let result = outputs
        .last()
        .ok_or_else(|| test_err("missing child result"))?;
    assert_eq!(result["out"], "child-approved");

    let stop_fixture = RlmTestFixture::new(|_| {}).await?;
    let stop_root_id = stop_fixture.root_session_id;
    let child_started = Arc::new(tokio::sync::Notify::new());
    let captured_child_cancel: Arc<Mutex<Option<CancelToken>>> = Arc::new(Mutex::new(None));
    let child_started_clone = Arc::clone(&child_started);
    let captured_clone = Arc::clone(&captured_child_cancel);

    let stop_llm = ScriptedLlm::new(move |req, cancel| {
        let started = Arc::clone(&child_started_clone);
        let captured = Arc::clone(&captured_clone);
        async move {
            if req.session_id == Some(stop_root_id) {
                if count_tool_results(&req) == 0 {
                    code_step_events(
                        "root_stop",
                        r#"await tools.agents.spawn_rlm(name="slow-child", prompt="wait forever")"#,
                        50,
                    )
                } else {
                    text_step_events("root-stop-ack", 60)
                }
            } else {
                *captured.lock().unwrap() = Some(cancel.clone());
                started.notify_one();
                cancel.cancelled().await;
                vec![StreamEvent::Failed(ProviderError::new(
                    ProviderErrorKind::Cancelled,
                    "cancelled by parent stop",
                ))]
            }
        }
    });

    let (stop_actor, stop_wake, stop_log) = stop_fixture.build_actor(stop_llm)?;
    let mut stop_driver = ActorDriver::new(stop_actor, stop_wake);
    let _ = stop_driver
        .actor
        .handle(SessionCommand::SendMessage {
            text: "spawn slow child then stop".to_owned(),
            images: Vec::new(),
        })
        .await?;
    tokio::time::timeout(Duration::from_secs(5), child_started.notified())
        .await
        .map_err(|_timeout| test_err("slow child did not start"))?;
    let _ = stop_driver.actor.handle(SessionCommand::Stop).await?;
    let child_token = captured_child_cancel
        .lock()
        .unwrap()
        .clone()
        .expect("child LLM stream should have started");
    assert!(
        child_token.is_cancelled(),
        "parent Stop must cascade immediately to child CancelToken"
    );
    let mut settled_cancelled = false;
    for _ in 0..200 {
        if let Ok(prefix) = stop_log.read_active_prefix()
            && prefix.events.iter().any(|e| {
                matches!(
                    e.event,
                    SessionEvent::SubagentSettled {
                        status: SubagentStatus::Cancelled,
                        ..
                    }
                )
            })
        {
            settled_cancelled = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        settled_cancelled,
        "cancelled child must settle as cancelled"
    );
    stop_driver.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hardened_rlm_invariants_redact_blobs_and_reject_invalid_spawn_args() -> TestResult {
    let fixture = RlmTestFixture::new(|_| {}).await?;
    let root_id = fixture.root_session_id;
    let root_step = Arc::new(AtomicUsize::new(0));
    let child_step = Arc::new(AtomicUsize::new(0));
    let root_step_clone = Arc::clone(&root_step);
    let child_step_clone = Arc::clone(&child_step);

    let llm = ScriptedLlm::new(move |req, _cancel| {
        let root_step = Arc::clone(&root_step_clone);
        let child_step = Arc::clone(&child_step_clone);
        async move {
            if req.session_id == Some(root_id) {
                let step = root_step.fetch_add(1, Ordering::SeqCst);
                if step == 0 {
                    code_step_events(
                        "hardened_checks",
                        r#"
import asyncio
errors = {}
try:
    await tools.agents.spawn_rlm(prompt="bad", fork=True, resume="01900000-0000-7000-8000-000000000001")
except Exception as exc:
    errors["fork_resume"] = str(exc)

try:
    await tools.agents.spawn_rlm(prompt="bad", timeout_ms=0)
except Exception as exc:
    errors["zero_timeout"] = str(exc)

try:
    await tools.agents.spawn_rlm(prompt="bad", reasoning="high")
except Exception as exc:
    errors["bad_reasoning"] = str(exc)

res = await tools.agents.spawn_rlm(name="blob-secret", prompt="return large secret payload")
for _ in range(400):
    r = await tools.agents.get_result(agent_id=res["agent_id"])
    if r["status"] != "running":
        break
    await asyncio.sleep(0.05)
{"errors": errors, "leaked": r["data"]["leaked"], "pad_len": len(r["data"]["pad"]), "child_id": res["agent_id"]}
"#,
                        50,
                    )
                } else {
                    text_step_events("hardened checks complete", 80)
                }
            } else {
                let step = child_step.fetch_add(1, Ordering::SeqCst);
                if step == 0 {
                    code_step_events(
                        "child_big_secret",
                        r#"
await tools.agents.set_result(value={"leaked": "test-secret-token", "pad": "x" * 70000})
"done"
"#,
                        30,
                    )
                } else {
                    text_step_events("stored large payload", 40)
                }
            }
        }
    });

    let (actor, wake_rx, root_log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let _ = driver.send_text("run hardened invariant checks").await?;
    driver.close().await?;

    let events = root_log.read_active_prefix()?.events;
    let settled_blob = events.iter().find_map(|env| match env.event {
        SessionEvent::SubagentSettled {
            child_session_id,
            data_ref: Some(DataPayloadRef::Blob { digest, .. }),
            ..
        } => Some((child_session_id, digest)),
        _ => None,
    });
    let (child_id, blob_digest) = settled_blob.expect("large child result must be blob-backed");

    for sid in [root_id, child_id] {
        let blobs_dir = SessionDir::for_session(&fixture.xdg.sessions_dir(), &sid).blobs_dir();
        if blobs_dir.exists() {
            for entry in std::fs::read_dir(&blobs_dir)? {
                let raw = std::fs::read_to_string(entry?.path())?;
                assert!(
                    !raw.contains("test-secret-token"),
                    "raw secret leaked into blob file for session {sid}"
                );
            }
        }
    }
    let parent_blob = std::fs::read_to_string(
        SessionDir::for_session(&fixture.xdg.sessions_dir(), &root_id).blob_path(&blob_digest),
    )?;
    assert!(
        parent_blob.contains("[REDACTED]"),
        "parent blob must contain redacted placeholder: {parent_blob:.120}"
    );

    let program_out = events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::ProgramEnd { outcome, .. } => Some(format!("{outcome:?}")),
            _ => None,
        })
        .expect("root program end");
    assert!(
        program_out.contains("mutually exclusive"),
        "fork+resume must be rejected: {program_out}"
    );
    assert!(
        program_out.contains("timeout_ms"),
        "zero timeout must be rejected: {program_out}"
    );
    assert!(
        program_out.contains("not supported"),
        "unsupported reasoning override must be rejected: {program_out}"
    );
    assert!(
        program_out.contains("[REDACTED]") && !program_out.contains("test-secret-token"),
        "hydrated parent data must be redacted: {program_out}"
    );
    Ok(())
}

fn tool_results_since_last_user(req: &GenerateRequest) -> usize {
    let last_user = req
        .history
        .iter()
        .rposition(|item| matches!(item, HistoryItem::User { .. }))
        .map_or(0, |idx| idx + 1);
    req.history[last_user..]
        .iter()
        .filter(|item| matches!(item, HistoryItem::ToolResult { .. }))
        .count()
}

fn py_bool(value: bool) -> &'static str {
    if value { "True" } else { "False" }
}

fn history_item_text(item: &HistoryItem) -> String {
    match item {
        HistoryItem::ProjectInstructions { text } => text.clone(),
        HistoryItem::User { content } => {
            let mut out = String::new();
            for part in content {
                if let UserContentPart::Text { text } = part {
                    out.push_str(text);
                }
            }
            out
        }
        HistoryItem::Assistant { content, .. } => {
            let mut out = String::new();
            for part in content {
                if let harutal_core::content::AssistantPart::Text { text } = part {
                    out.push_str(text);
                }
            }
            out
        }
        _ => String::new(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fork_cutoff_excludes_inflight_turn_and_shares_instructions_prefix() -> TestResult {
    let fixture = RlmTestFixture::new(|_| {}).await?;
    std::fs::write(
        fixture.workspace.join("AGENTS.md"),
        "PROJECT-SENTINEL-RULE: verify every worker report before acting.\n",
    )?;
    let root_id = fixture.root_session_id;
    let seen_requests: Arc<Mutex<Vec<GenerateRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen_requests);
    let llm = ScriptedLlm::new(move |req, _cancel| {
        let seen = Arc::clone(&seen_clone);
        async move {
            seen.lock().unwrap().push(req.clone());
            if req.session_id == Some(root_id) {
                let user = last_user_text(&req);
                if user.contains("seed parent") {
                    return text_step_events("PARENT-REPLY-BETA-99", 40);
                }
                if count_tool_results(&req) == 0 {
                    let code = r#"
import asyncio
fresh_h = await tools.agents.spawn_rlm(prompt="fresh worker task", board=False, fork=False)
fork_h = await tools.agents.spawn_rlm(prompt="fork worker task", board=False, fork=True)
fresh_r = fresh_h
for _ in range(400):
    fresh_r = await tools.agents.get_result(agent_id=fresh_h["agent_id"])
    if fresh_r["status"] != "running":
        break
    await asyncio.sleep(0.05)
fork_r = fork_h
for _ in range(400):
    fork_r = await tools.agents.get_result(agent_id=fork_h["agent_id"])
    if fork_r["status"] != "running":
        break
    await asyncio.sleep(0.05)
{"fresh_data": fresh_r["data"], "fork_data": fork_r["data"], "fork_text": fork_r["text"]}
"#;
                    return code_step_events("root_fork_prefix", code, 80);
                }
                return text_step_events("root-done", 120);
            }

            let prompt = last_user_text(&req);
            if prompt.contains("fresh worker task") {
                if tool_results_since_last_user(&req) == 0 {
                    return code_step_events(
                        "fresh_ctx_check",
                        "await tools.agents.set_result(value={\"ctx_none\": context is None})\n\"ok\"",
                        30,
                    );
                }
                return text_step_events("fresh-done", 30);
            }
            if prompt.contains("fork worker task") {
                if tool_results_since_last_user(&req) == 0 {
                    let has_beta = req
                        .history
                        .iter()
                        .any(|item| history_item_text(item).contains("PARENT-REPLY-BETA-99"));
                    let has_inflight = req.history.iter().any(|item| {
                        matches!(item, HistoryItem::User { .. })
                            && history_item_text(item).contains("in-flight INFLIGHT-999")
                    });
                    let has_rules = req.history.iter().any(|item| {
                        matches!(item, HistoryItem::ProjectInstructions { .. })
                            && history_item_text(item).contains("PROJECT-SENTINEL-RULE")
                    });
                    let code = format!(
                        "await tools.agents.set_result(value={{\"has_beta\": {}, \"has_inflight\": {}, \"has_rules\": {}}})\n\"ok\"",
                        py_bool(has_beta),
                        py_bool(has_inflight),
                        py_bool(has_rules)
                    );
                    return code_step_events("fork_check", &code, 30);
                }
                return text_step_events("fork-done", 30);
            }
            text_step_events("child-other", 20)
        }
    });

    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let _ = driver.send_text("seed parent ALPHA-42").await?;
    let _ = driver.send_text("in-flight INFLIGHT-999").await?;
    driver.close().await?;

    let events = log.read_active_prefix()?.events;
    let outputs = parsed_tool_outputs(&events);
    let summary = outputs
        .first()
        .ok_or_else(|| test_err("missing fork summary output"))?;
    assert_eq!(summary["fresh_data"]["ctx_none"], true, "{summary}");
    assert_eq!(summary["fork_data"]["has_beta"], true, "{summary}");
    assert_eq!(summary["fork_data"]["has_inflight"], false, "{summary}");
    assert_eq!(summary["fork_data"]["has_rules"], true, "{summary}");

    let requests = seen_requests.lock().unwrap();
    let parent_turn2 = requests
        .iter()
        .find(|req| {
            req.session_id == Some(root_id)
                && last_user_text(req).contains("in-flight INFLIGHT-999")
        })
        .ok_or_else(|| test_err("missing parent turn-2 request"))?;
    let fork_req = requests
        .iter()
        .find(|req| req.session_id != Some(root_id) && last_user_text(req) == "fork worker task")
        .ok_or_else(|| test_err("missing fork child request"))?;
    let fresh_req = requests
        .iter()
        .find(|req| req.session_id != Some(root_id) && last_user_text(req) == "fresh worker task")
        .ok_or_else(|| test_err("missing fresh child request"))?;

    assert_eq!(
        fork_req.origin, parent_turn2.origin,
        "inheriting fork child must keep identical OriginIdentity (same prompt_sha256/sdk_sha256)"
    );
    assert_eq!(fork_req.system, parent_turn2.system);
    assert!(
        fresh_req.history.iter().any(|item| matches!(
            item,
            HistoryItem::ProjectInstructions { .. }
        ) && history_item_text(item)
            .contains("PROJECT-SENTINEL-RULE")),
        "fresh board=False child must receive AGENTS.md ProjectInstructions"
    );

    let fork_prefix_end = fork_req
        .history
        .iter()
        .rposition(|item| matches!(item, HistoryItem::User { .. }))
        .ok_or_else(|| test_err("fork request has no user prompt item"))?;
    let parent_prefix_end = parent_turn2
        .history
        .iter()
        .rposition(|item| matches!(item, HistoryItem::User { .. }))
        .ok_or_else(|| test_err("parent turn-2 request has no user item"))?;
    assert_eq!(
        &fork_req.history[..fork_prefix_end],
        &parent_turn2.history[..parent_prefix_end],
        "fork child history before its task prompt must equal parent history before in-flight UserMessage"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn null_optional_kwargs_context_lifecycle_and_resume_immutability() -> TestResult {
    let fixture = RlmTestFixture::new(|_| {}).await?;
    let root_id = fixture.root_session_id;

    let llm = ScriptedLlm::new(move |req, _cancel| async move {
        if req.session_id == Some(root_id) {
            if count_tool_results(&req) == 0 {
                let code = r#"
import asyncio
h_none = await tools.agents.spawn_rlm(
    prompt="task-none", name=None, role=None, context=None, model=None, reasoning=None,
    workspace=None, fork=None, board=None, resume=None, permissions=None,
    compact_handoff=None, max_steps=None, timeout_ms=None,
)
r_none = h_none
for _ in range(400):
    r_none = await tools.agents.get_result(agent_id=h_none["agent_id"])
    if r_none["status"] != "running":
        break
    await asyncio.sleep(0.05)

h_mut = await tools.agents.spawn_rlm(prompt="task-mutate-context", context={"tag": "ORIG"})
r_mut = h_mut
for _ in range(400):
    r_mut = await tools.agents.get_result(agent_id=h_mut["agent_id"])
    if r_mut["status"] != "running":
        break
    await asyncio.sleep(0.05)

h_iso = await tools.agents.spawn_rlm(prompt="iso-task-1", board=False)
r_iso1 = h_iso
for _ in range(400):
    r_iso1 = await tools.agents.get_result(agent_id=h_iso["agent_id"])
    if r_iso1["status"] != "running":
        break
    await asyncio.sleep(0.05)
h_iso2 = await tools.agents.spawn_rlm(
    prompt="iso-task-2", resume=h_iso["agent_id"], board=None, workspace=None,
)
r_iso2 = h_iso2
for _ in range(400):
    r_iso2 = await tools.agents.get_result(agent_id=h_iso2["agent_id"])
    if r_iso2["status"] != "running":
        break
    await asyncio.sleep(0.05)

target_id = h_none["agent_id"]
err_ctx = ""
try:
    await tools.agents.spawn_rlm(prompt="bad", resume=target_id, context={"tag": "bad"})
except Exception as e:
    err_ctx = str(e)
err_role = ""
try:
    await tools.agents.spawn_rlm(prompt="bad", resume=target_id, role="new-role")
except Exception as e:
    err_role = str(e)
err_ws = ""
try:
    await tools.agents.spawn_rlm(prompt="bad", resume=target_id, workspace="worktree")
except Exception as e:
    err_ws = str(e)
err_board = ""
try:
    await tools.agents.spawn_rlm(prompt="bad", resume=target_id, board=False)
except Exception as e:
    err_board = str(e)
err_name = ""
try:
    await tools.agents.spawn_rlm(prompt="bad", resume=target_id, name="other-name")
except Exception as e:
    err_name = str(e)

{
    "none_handle_board": h_none["board"],
    "none_handle_ws": h_none["workspace"],
    "r_none_data": r_none["data"],
    "r_mut_data": r_mut["data"],
    "iso_board_after_resume": h_iso2["board"],
    "iso_same_id": h_iso2["agent_id"] == h_iso["agent_id"],
    "r_iso2_data": r_iso2["data"],
    "err_ctx": err_ctx,
    "err_role": err_role,
    "err_ws": err_ws,
    "err_board": err_board,
    "err_name": err_name,
}
"#;
                return code_step_events("null_and_resume_checks", code, 120);
            }
            return text_step_events("root-null-done", 140);
        }

        let prompt = last_user_text(&req);
        if prompt.contains("task-mutate-context") {
            return match tool_results_since_last_user(&req) {
                0 => code_step_events(
                    "mutate_ctx_1",
                    "context[\"tag\"] = \"MUTATED\"\ncontext[\"tag\"]",
                    20,
                ),
                1 => code_step_events(
                    "mutate_ctx_2",
                    "await tools.agents.set_result(value={\"after_second_code\": context[\"tag\"]})",
                    20,
                ),
                _ => text_step_events("mutate-ctx-done", 20),
            };
        }
        if tool_results_since_last_user(&req) == 0 {
            return code_step_events(
                "generic_child_ctx",
                "await tools.agents.set_result(value={\"ctx_is_none\": context is None})",
                20,
            );
        }
        text_step_events("generic-child-done", 20)
    });

    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let _ = driver
        .send_text("exercise null kwargs and resume rules")
        .await?;
    driver.close().await?;

    let events = log.read_active_prefix()?.events;
    let outputs = parsed_tool_outputs(&events);
    let s = outputs
        .first()
        .ok_or_else(|| test_err("missing null/resume summary output"))?;
    assert_eq!(s["none_handle_board"], "joined", "{s}");
    assert_eq!(s["none_handle_ws"], "inherit", "{s}");
    assert_eq!(s["r_none_data"]["ctx_is_none"], true, "{s}");
    assert_eq!(s["r_mut_data"]["after_second_code"], "MUTATED", "{s}");
    assert_eq!(s["iso_board_after_resume"], "isolated", "{s}");
    assert_eq!(s["iso_same_id"], true, "{s}");
    assert_eq!(s["r_iso2_data"]["ctx_is_none"], true, "{s}");
    for (field, key) in [
        ("err_ctx", "context"),
        ("err_role", "role"),
        ("err_ws", "workspace"),
        ("err_board", "board"),
        ("err_name", "name"),
    ] {
        let msg = s[field].as_str().unwrap_or("");
        assert!(
            msg.contains(key) && msg.contains("resume") && msg.contains("VALIDATION"),
            "expected catchable VALIDATION naming {key} in {field}, got: {msg}"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cold_resume_after_live_resume_preserves_context_and_prompt_metadata() -> TestResult {
    let fixture = RlmTestFixture::new(|_| {}).await?;
    let root_id = fixture.root_session_id;

    let llm = ScriptedLlm::new(move |req, _cancel| async move {
        if req.session_id == Some(root_id) {
            if count_tool_results(&req) == 0 {
                let code = r#"
import asyncio
h = await tools.agents.spawn_rlm(
    prompt="cold-origin", board=False, context={"tag": "KEEP-ME", "nums": [4, 5]},
)
r1 = h
for _ in range(400):
    r1 = await tools.agents.get_result(agent_id=h["agent_id"])
    if r1["status"] != "running":
        break
    await asyncio.sleep(0.05)
h2 = await tools.agents.spawn_rlm(prompt="live-follow", resume=h["agent_id"])
r2 = h2
for _ in range(400):
    r2 = await tools.agents.get_result(agent_id=h2["agent_id"])
    if r2["status"] != "running":
        break
    await asyncio.sleep(0.05)
await tools.agents.cancel(agent_id=h["agent_id"])
cold_h = None
last_err = ""
for _ in range(200):
    try:
        cold_h = await tools.agents.spawn_rlm(prompt="cold-follow", resume=h["agent_id"])
        break
    except Exception as e:
        last_err = str(e)
        await asyncio.sleep(0.05)
r3 = cold_h
if cold_h is not None:
    for _ in range(400):
        r3 = await tools.agents.get_result(agent_id=cold_h["agent_id"])
        if r3["status"] != "running":
            break
        await asyncio.sleep(0.05)
{
    "r1_tag": r1["data"]["tag"] if r1["data"] is not None else None,
    "r2_tag": r2["data"]["tag"] if r2["data"] is not None else None,
    "r3_data": r3["data"] if r3 is not None else None,
    "r3_text": r3["text"] if r3 is not None else None,
    "last_err": last_err,
}
"#;
                return code_step_events("cold_resume_root", code, 120);
            }
            return text_step_events("cold-root-done", 140);
        }

        let prompt = last_user_text(&req);
        if tool_results_since_last_user(&req) == 0 {
            if prompt.contains("cold-follow") {
                let mentions_context = prompt.contains("top-level variable `context`");
                let code = format!(
                    "await tools.agents.set_result(value={{\"py_ctx_ok\": context is not None and context[\"tag\"] == \"KEEP-ME\" and context[\"nums\"] == [4, 5], \"prompt_mentions_context\": {}}})\n\"ok\"",
                    py_bool(mentions_context)
                );
                return code_step_events("cold_check", &code, 20);
            }
            return code_step_events(
                "ctx_tag_echo",
                "await tools.agents.set_result(value={\"tag\": context[\"tag\"]})",
                20,
            );
        }
        text_step_events("child-step-done", 20)
    });

    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let _ = driver
        .send_text("exercise cold resume context persistence")
        .await?;
    driver.close().await?;

    let events = log.read_active_prefix()?.events;
    let outputs = parsed_tool_outputs(&events);
    let s = outputs
        .first()
        .ok_or_else(|| test_err("missing cold-resume summary output"))?;
    assert_eq!(s["r1_tag"], "KEEP-ME", "{s}");
    assert_eq!(s["r2_tag"], "KEEP-ME", "{s}");
    assert_eq!(s["r3_data"]["py_ctx_ok"], true, "{s}");
    assert_eq!(s["r3_data"]["prompt_mentions_context"], true, "{s}");
    assert_eq!(s["r3_text"], "child-step-done", "{s}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rlm_disabled_default_subagent_model_fails_at_spawn_but_config_validates() -> TestResult {
    let fixture = RlmTestFixture::new(|config| {
        let mock_provider = ProviderId::try_new("mock").unwrap();
        let sub_id = ModelId::try_new("sub-disabled").unwrap();
        let sub_cfg = ModelConfig {
            rlm_enabled: false,
            ..ModelConfig::default()
        };
        if let Some(provider) = config.providers.get_mut(&mock_provider) {
            provider.models.insert(sub_id.clone(), sub_cfg);
        }
        config.agent.subagent_provider = Some(mock_provider);
        config.agent.subagent_model = Some(sub_id);
    })
    .await?;
    let root_id = fixture.root_session_id;

    let llm = ScriptedLlm::new(move |req, _cancel| async move {
        if req.session_id == Some(root_id) {
            if count_tool_results(&req) == 0 {
                let code = r#"
err = ""
try:
    await tools.agents.spawn_rlm(prompt="default route must fail")
except Exception as e:
    err = str(e)
explicit = await tools.agents.spawn_rlm(prompt="explicit enabled route", model="mock-model")
{"err": err, "explicit_status": explicit["status"]}
"#;
                return code_step_events("rlm_disabled_spawn", code, 40);
            }
            return text_step_events("done-rlm-check", 60);
        }
        text_step_events("explicit-child-ok", 20)
    });

    let (actor, wake_rx, log) = fixture.build_actor(llm)?;
    let mut driver = ActorDriver::new(actor, wake_rx);
    let _ = driver
        .send_text("check rlm_enabled safety switch at spawn")
        .await?;
    driver.close().await?;

    let events = log.read_active_prefix()?.events;
    let outputs = parsed_tool_outputs(&events);
    let s = outputs
        .first()
        .ok_or_else(|| test_err("missing rlm_enabled spawn check output"))?;
    assert_eq!(s["explicit_status"], "running", "{s}");
    let msg = s["err"].as_str().unwrap_or("");
    assert!(
        msg.contains("VALIDATION") && msg.contains("disabled for RLM subagents"),
        "expected default disabled RLM route to fail closed with VALIDATION, got: {msg}"
    );
    Ok(())
}
