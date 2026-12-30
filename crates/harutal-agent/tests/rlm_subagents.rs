//! Deterministic end-to-end tests for RLM subagents Phase 1 (ADR 0049):
//! `agents.query`, `agents.spawn_rlm`, `agents.set_result`, Python data passing
//! (inline + `BlobStore`), worktree isolation + shared `CARGO_TARGET_DIR`,
//! `fork=True`, `resume`, `board=False`, limits, permission ceiling,
//! `subagents_enabled=false`, forwarded child approvals, and cascading `Stop`.

#![expect(
    clippy::unwrap_used,
    reason = "integration tests assert deterministic invariants directly"
)]

#[expect(
    dead_code,
    reason = "shared worker binary helper is reused across integration suites"
)]
mod common;

use std::collections::{BTreeMap, VecDeque};
use std::num::{NonZeroU32, NonZeroU64};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command as StdCommand;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use harutal_agent::policy::PolicyEngine;
use harutal_agent::protocol::{SessionCommand, SessionCommandHandler as _, UiEvent};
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
    UsageStats, WireToolMode,
};
use harutal_core::policy::{ApprovalDecision, ApprovalPrompt, PermissionMode, ToolContext};
use harutal_core::subagent::{
    BoardParticipation, DataPayloadRef, InlineDataPayload, SpawnSeedRequest, SubagentStatus,
    SubagentWorkspace, WorkspaceRequest, WorktreeCargoTarget,
};
use harutal_core::tools::{
    AgentsQueryArgs, AgentsSetResultArgs, AgentsSpawnRlmArgs, HostToolCall, RunCodeArgs,
};
use harutal_core::traits::{BlobReader, CancelToken, CodeRuntime, LlmClient, ToolExecutor as _};
use harutal_llm::ProviderResolver;
use harutal_store::fs::SessionDir;
use harutal_store::jsonl::JsonlLog;
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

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
    events: VecDeque<StreamEvent>,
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
            events: VecDeque::new(),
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

fn last_tool_result_text(req: &GenerateRequest) -> Option<String> {
    req.history.iter().rev().find_map(|item| match item {
        HistoryItem::ToolResult { content, .. } => Some(content.clone()),
        _ => None,
    })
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

    fn build_actor(&self, llm: Arc<dyn LlmClient>) -> TestResult<(SessionActor, JsonlLog)> {
        let dir = SessionDir::for_session(&self.xdg.sessions_dir(), &self.root_session_id);
        dir.ensure_layout()?;
        let log = JsonlLog::for_session(&dir);
        let sink: Arc<dyn EventSink> = Arc::new(SessionEventSink::new(log.clone()));
        let reset_sink = Arc::new(SessionResetSink::new(
            self.root_session_id,
            Arc::clone(&sink),
        ));
        let actor = SessionActor::new(SessionActorConfig {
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
        })?;
        Ok((actor, log))
    }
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
async fn agents_query_single_and_parallel_gather_with_concurrency_cap() -> TestResult {
    let fixture = RlmTestFixture::new(|config| {
        config.limits.subagent_max_parallel_queries = NonZeroU32::new(2).unwrap();
    })
    .await?;

    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak_in_flight = Arc::new(AtomicUsize::new(0));
    let in_flight_clone = Arc::clone(&in_flight);
    let peak_clone = Arc::clone(&peak_in_flight);

    let llm = ScriptedLlm::new(move |req, _cancel| {
        let in_flight = Arc::clone(&in_flight_clone);
        let peak = Arc::clone(&peak_clone);
        async move {
            if req.tool_mode == WireToolMode::None {
                let current = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(current, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(60)).await;
                in_flight.fetch_sub(1, Ordering::SeqCst);
                let prompt = last_user_text(&req);
                let tag = prompt.lines().next().unwrap_or("unknown");
                return text_step_events(&format!("leaf:{tag}"), 25);
            }
            if count_tool_results(&req) == 0 {
                let code = r#"
import asyncio
results = await asyncio.gather(
    tools.agents.query(prompt="chunk-0", context={"idx": 0}),
    tools.agents.query(prompt="chunk-1", context={"idx": 1}),
    tools.agents.query(prompt="chunk-2", context={"idx": 2}),
    tools.agents.query(prompt="chunk-3", context={"idx": 3}),
)
[r["text"] for r in results]
"#;
                return code_step_events("call_gather", code, 100);
            }
            let tool_out = last_tool_result_text(&req).unwrap_or_default();
            text_step_events(&format!("done:{tool_out}"), 120)
        }
    });

    let (mut actor, log) = fixture.build_actor(llm)?;
    let _ui = actor
        .handle(SessionCommand::SendMessage {
            text: "fan out 4 queries".to_owned(),
            images: Vec::new(),
        })
        .await?;
    actor.close().await?;

    assert!(
        peak_in_flight.load(Ordering::SeqCst) <= 2,
        "peak concurrent queries must respect subagent_max_parallel_queries=2, got {}",
        peak_in_flight.load(Ordering::SeqCst)
    );
    assert_eq!(
        peak_in_flight.load(Ordering::SeqCst),
        2,
        "asyncio.gather should execute 2 leaf queries concurrently"
    );

    let events = log.read_active_prefix()?.events;
    let query_events: Vec<&EventEnvelope> = events
        .iter()
        .filter(|e| matches!(e.event, SessionEvent::AgentQuery { .. }))
        .collect();
    assert_eq!(query_events.len(), 4);

    let run_code_out = events.iter().find_map(|e| match &e.event {
        SessionEvent::ToolResult {
            outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { text }),
            ..
        } => Some(text.clone()),
        _ => None,
    });
    let text = run_code_out.expect("run_code output");
    assert!(text.contains("leaf:chunk-0"));
    assert!(text.contains("leaf:chunk-1"));
    assert!(text.contains("leaf:chunk-2"));
    assert!(text.contains("leaf:chunk-3"));
    Ok(())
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
                match count_tool_results(&req) {
                    0 => {
                        let code = r#"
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
{
    "small_status": small["status"],
    "small_data": small["data"],
    "big_status": big["status"],
    "big_count": len(big["data"]["doubled"]),
    "big_last": big["data"]["doubled"][-1],
}
"#;
                        code_step_events("root_1", code, 100)
                    }
                    _ => text_step_events("root-complete", 120),
                }
            } else {
                // Child session!
                if count_tool_results(&req) == 0 {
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
        }
    });

    let (mut actor, log) = fixture.build_actor(llm)?;
    let _ui = actor
        .handle(SessionCommand::SendMessage {
            text: "test inline and blob context/data".to_owned(),
            images: Vec::new(),
        })
        .await?;
    actor.close().await?;

    // Verify child prompts never received dumped blob payload body.
    let prompts = child_prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 2);
    for prompt in &prompts {
        assert!(prompt.contains("top-level variable `context`"));
        assert!(!prompt.contains(&"x".repeat(120)));
    }

    let events = log.read_active_prefix()?.events;
    let run_code_out = events
        .iter()
        .find_map(|e| match &e.event {
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { text }),
                ..
            } => Some(text.clone()),
            _ => None,
        })
        .expect("root run_code output");
    let parsed: Value = serde_json::from_str(&run_code_out)?;
    assert_eq!(parsed["small_status"], "completed");
    assert_eq!(parsed["small_data"]["sum"], 6);
    assert_eq!(parsed["small_data"]["nested"], json!([true, null, 3.5]));
    assert_eq!(parsed["big_status"], "completed");
    assert_eq!(parsed["big_count"], 600);
    assert_eq!(parsed["big_last"]["i"], 1198);

    // Verify inline vs BlobStore storage on parent's logged events.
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
async fn spawn_rlm_context_survives_worker_restart_and_invalid_values_rejected() -> TestResult {
    let fixture = RlmTestFixture::new(|config| {
        config.limits.subagent_max_data_bytes = NonZeroU64::new(4096).unwrap();
    })
    .await?;
    let root_id = fixture.root_session_id;

    let llm = ScriptedLlm::new(move |req, _cancel| async move {
        let session_id = req.session_id.unwrap();
        if session_id == root_id {
            if count_tool_results(&req) == 0 {
                let code = r#"
errors = []
for label, fn_call in [
    ("nan", lambda: tools.agents.query(prompt="p", context=float("nan"))),
    ("int_key", lambda: tools.agents.query(prompt="p", context={1: "a"})),
    ("oversize", lambda: tools.agents.query(prompt="p", context="z" * 5000)),
]:
    try:
        await fn_call()
    except Exception as err:
        errors.append((label, str(err)))

res = await tools.agents.spawn_rlm(
    name="restart-check",
    prompt="verify context after worker reset",
    context={"token": "survives-reset"},
)
{"errors": [e[0] for e in errors], "child_data": res["data"]}
"#;
                code_step_events("root_1", code, 100)
            } else {
                text_step_events("done", 120)
            }
        } else {
            match count_tool_results(&req) {
                0 => {
                    // Step 1: verify context and set an ephemeral Python variable `ephemeral = 123`.
                    code_step_events(
                        "c1",
                        "assert context['token'] == 'survives-reset'\nephemeral = 123\n'step1'",
                        50,
                    )
                }
                1 => {
                    // Step 2: trigger a real Monty worker timeout reset!
                    let id = CallId::try_new("c2_timeout").unwrap();
                    vec![
                        StreamEvent::ToolCallDone {
                            id,
                            args: RunCodeArgs {
                                code: "while True:\n    pass".to_owned(),
                                timeout: Some(Duration::from_millis(50)),
                            },
                        },
                        StreamEvent::Usage(UsageStats {
                            input_tokens: 55,
                            output_tokens: 10,
                            reasoning_tokens: None,
                            cached_input_tokens: None,
                        }),
                        StreamEvent::Completed {
                            finish_reason: FinishReason::ToolCalls,
                            response_id: None,
                        },
                    ]
                }
                2 => {
                    // Step 3: after timeout worker restart, `ephemeral` is gone, yet `context` is restored!
                    code_step_events(
                        "c3",
                        "try:\n    _ = ephemeral\n    ephemeral_gone = False\nexcept NameError:\n    ephemeral_gone = True\nawait tools.agents.set_result(value={'after_reset': context['token'], 'ephemeral_gone': ephemeral_gone})\n'step3'",
                        60,
                    )
                }
                _ => text_step_events("child-ok", 70),
            }
        }
    });

    let (mut actor, log) = fixture.build_actor(llm)?;
    let _ui = actor
        .handle(SessionCommand::SendMessage {
            text: "check validation and reset".to_owned(),
            images: Vec::new(),
        })
        .await?;
    actor.close().await?;

    let events = log.read_active_prefix()?.events;
    let out = events
        .iter()
        .find_map(|e| match &e.event {
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { text }),
                ..
            } => Some(text.clone()),
            _ => None,
        })
        .expect("run_code output");
    let parsed: Value = serde_json::from_str(&out)?;
    assert_eq!(parsed["errors"], json!(["nan", "int_key", "oversize"]));
    assert_eq!(parsed["child_data"]["after_reset"], "survives-reset");
    assert_eq!(parsed["child_data"]["ephemeral_gone"], true);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spawn_rlm_worktree_isolation_shared_cargo_target_and_diff_summary() -> TestResult {
    let fixture = RlmTestFixture::new(|config| {
        config.permissions.mode = PermissionMode::DangerFullAccess;
        config.limits.worktree_cargo_target = WorktreeCargoTarget::Shared;
    })
    .await?;

    // Initialize a real git repo with Cargo.toml so shared CARGO_TARGET_DIR activates.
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
res = await tools.agents.spawn_rlm(
    name="impl-1",
    prompt="edit in worktree",
    workspace="worktree",
    board=False,
)
res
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

    let (mut actor, log) = fixture.build_actor(llm)?;
    let _ui = actor
        .handle(SessionCommand::SendMessage {
            text: "worktree test".to_owned(),
            images: Vec::new(),
        })
        .await?;
    actor.close().await?;

    // Root checkout must be completely untouched.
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
                if count_tool_results(&req) == 0 {
                    let code = r#"
first = await tools.agents.spawn_rlm(
    name="forked-1",
    prompt="what code did parent remember?",
    fork=True,
)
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
    "first_text": first["text"],
    "second_text": second["text"],
    "conflict": conflict_err is not None and "mutually exclusive" in conflict_err,
}
"#;
                    return code_step_events("root_fork", code, 80);
                }
                return text_step_events("done-fork-resume", 100);
            }
            // Child session: verify ALPHA-42 appears in forked history!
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

    let (mut actor, log) = fixture.build_actor(llm)?;
    actor
        .handle(SessionCommand::SendMessage {
            text: "seed parent with ALPHA-42".to_owned(),
            images: Vec::new(),
        })
        .await?;
    actor
        .handle(SessionCommand::SendMessage {
            text: "fork and resume".to_owned(),
            images: Vec::new(),
        })
        .await?;
    actor.close().await?;

    let events = log.read_active_prefix()?.events;
    let out = events
        .iter()
        .find_map(|e| match &e.event {
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { text }),
                ..
            } => Some(text.clone()),
            _ => None,
        })
        .expect("run_code output");
    let parsed: Value = serde_json::from_str(&out)?;
    assert_eq!(
        parsed["same_id"], true,
        "expected resume to keep agent_id: {out}"
    );
    assert_eq!(parsed["first_text"], "forked:has_alpha=true");
    assert_eq!(parsed["second_text"], "resumed:has_alpha=true");
    assert_eq!(parsed["conflict"], true);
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
{"a_kind": a[0], "b_kind": b[0], "a_val": a[1], "b_val": b[1]}
"#;
                code_step_events("root_lim", code, 100)
            } else {
                text_step_events("limits-checked", 120)
            }
        } else if count_tool_results(&req) == 0 {
            // Delay slightly so the sibling concurrent spawn hits max_active=1.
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

    let (mut actor, log) = fixture.build_actor(llm)?;
    actor
        .handle(SessionCommand::SendMessage {
            text: "check limits".to_owned(),
            images: Vec::new(),
        })
        .await?;
    actor.close().await?;

    let events = log.read_active_prefix()?.events;
    let out = events
        .iter()
        .find_map(|e| match &e.event {
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { text }),
                ..
            } => Some(text.clone()),
            _ => None,
        })
        .expect("run_code output");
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
    let (mut actor, log) = fixture.build_actor(llm)?;
    actor.close().await?;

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
    assert!(!system_text.contains("agents.query"));

    // Direct ToolPipeline::execute must fail closed with PermissionDenied when disabled.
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
            .all(|d| !d.name.as_ref().starts_with("agents."))
    );

    let ctx = ToolContext {
        session_id: fixture.root_session_id,
        workspace_root: fixture.workspace.clone(),
        permission_mode: PermissionMode::DangerFullAccess,
    };
    let err = pipeline
        .execute(
            &ctx,
            HostToolCall::AgentsQuery(AgentsQueryArgs {
                prompt: "hi".to_owned(),
                context: None,
                model: None,
                reasoning: None,
                max_output_tokens: None,
            }),
            CancelToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::PermissionDenied { .. }));

    let err_spawn = pipeline
        .execute(
            &ctx,
            HostToolCall::AgentsSpawnRlm(AgentsSpawnRlmArgs {
                prompt: "hi".to_owned(),
                name: None,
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
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forwarded_child_approval_and_cascading_stop() -> TestResult {
    // 1. Forwarded child approval in WorkspaceWrite mode.
    let fixture = RlmTestFixture::new(|config| {
        config.permissions.mode = PermissionMode::WorkspaceWrite;
    })
    .await?;
    let root_id = fixture.root_session_id;

    let llm = ScriptedLlm::new(move |req, _cancel| async move {
        if req.session_id == Some(root_id) {
            if count_tool_results(&req) == 0 {
                code_step_events(
                    "root_appr",
                    r#"await tools.agents.spawn_rlm(name="shell-child", prompt="run echo")"#,
                    80,
                )
            } else {
                text_step_events("approval-flow-complete", 100)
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

    let (mut actor, log) = fixture.build_actor(llm)?;
    let paused_events = actor
        .handle(SessionCommand::SendMessage {
            text: "spawn child needing shell approval".to_owned(),
            images: Vec::new(),
        })
        .await?;
    let mut approval_id: Option<ApprovalId> = None;
    let mut saw_tagged_reason = false;
    for event in &paused_events {
        match event {
            UiEvent::EventAppended(SessionEvent::ApprovalRequested {
                approval_id: id,
                reason,
                ..
            }) => {
                approval_id = Some(*id);
                if reason
                    .as_deref()
                    .is_some_and(|r| r.contains("[subagent:shell-child]"))
                {
                    saw_tagged_reason = true;
                }
            }
            UiEvent::ApprovalRequired(prompt)
                if prompt.reason.contains("[subagent:shell-child]") =>
            {
                saw_tagged_reason = true;
            }
            _ => {}
        }
    }
    let approval_id = approval_id.expect("forwarded child approval_id");
    assert!(
        saw_tagged_reason,
        "expected [subagent:shell-child] tag in approval prompt"
    );

    let _resumed = actor
        .handle(SessionCommand::DecideApproval {
            approval_id,
            decision: ApprovalDecision::Once,
        })
        .await?;
    actor.close().await?;

    let events = log.read_active_prefix()?.events;
    let out = events
        .iter()
        .find_map(|e| match &e.event {
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { text }),
                ..
            } => Some(text.clone()),
            _ => None,
        })
        .expect("run_code output");
    assert!(
        out.contains("child-approved"),
        "expected approved child output: {out}"
    );

    // 2. Cascading Stop cancels an active child immediately.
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
                code_step_events(
                    "root_stop",
                    r#"await tools.agents.spawn_rlm(name="slow-child", prompt="wait forever")"#,
                    50,
                )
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

    let (mut stop_actor, stop_log) = stop_fixture.build_actor(stop_llm)?;
    let parent_cancel = CancelToken::new();
    let cancel_trigger = parent_cancel.clone();
    let wait_for_child = Arc::clone(&child_started);
    let canceller = tokio::spawn(async move {
        wait_for_child.notified().await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        cancel_trigger.cancel();
    });

    let (ui_tx, _ui_rx) = tokio::sync::mpsc::unbounded_channel();
    stop_actor
        .handle_with_cancel(
            SessionCommand::SendMessage {
                text: "spawn slow child then stop".to_owned(),
                images: Vec::new(),
            },
            Some(parent_cancel),
            ui_tx,
            None,
        )
        .await?;
    canceller.await?;
    stop_actor.close().await?;

    let child_token = captured_child_cancel
        .lock()
        .unwrap()
        .clone()
        .expect("child LLM stream should have started");
    assert!(
        child_token.is_cancelled(),
        "parent Stop must cascade immediately to child CancelToken"
    );
    let stop_events = stop_log.read_active_prefix()?.events;
    assert!(stop_events.iter().any(|e| matches!(
        e.event,
        SessionEvent::SubagentSettled {
            status: SubagentStatus::Cancelled,
            ..
        }
    )));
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
{"errors": errors, "leaked": res["data"]["leaked"], "pad_len": len(res["data"]["pad"]), "child_id": res["agent_id"]}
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

    let (mut actor, root_log) = fixture.build_actor(llm)?;
    let (ui_tx, _ui_rx) = tokio::sync::mpsc::unbounded_channel();
    actor
        .handle_with_cancel(
            SessionCommand::SendMessage {
                text: "run hardened invariant checks".to_owned(),
                images: Vec::new(),
            },
            None,
            ui_tx,
            None,
        )
        .await?;
    actor.close().await?;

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

    // Verify the parent's and child's blob files on disk NEVER contain the raw secret.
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

    // Verify Python observed all three validation rejections + redacted hydrated payload.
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rlm_list_models_display_names_permissions_log_route_and_model_swap() -> TestResult {
    let main_provider = ProviderId::try_new("mock").unwrap();
    let alt_provider = ProviderId::try_new("alt").unwrap();
    let main_model = ModelId::try_new("mock-model").unwrap();
    let reviewer_model = ModelId::try_new("accounts/alt/models/reviewer-v2").unwrap();
    let disabled_model = ModelId::try_new("accounts/alt/models/expensive-v9").unwrap();
    let replay_model = ModelId::try_new("accounts/alt/models/strict-thinker").unwrap();

    let mut fixture = RlmTestFixture::new(|config| {
        let mut alt_models = std::collections::BTreeMap::new();
        alt_models.insert(
            reviewer_model.clone(),
            harutal_config::schema::ModelConfig {
                display_name: "Fast Reviewer".to_owned(),
                rlm_enabled: true,
                ..Default::default()
            },
        );
        alt_models.insert(
            disabled_model.clone(),
            harutal_config::schema::ModelConfig {
                display_name: "Expensive".to_owned(),
                rlm_enabled: false,
                ..Default::default()
            },
        );
        alt_models.insert(
            replay_model.clone(),
            harutal_config::schema::ModelConfig {
                display_name: "Strict Thinker".to_owned(),
                rlm_enabled: true,
                reasoning_replay: Some(
                    harutal_core::llm::ReasoningReplayRequirement::ReasoningContent,
                ),
                ..Default::default()
            },
        );
        config
            .providers
            .get_mut(&main_provider)
            .unwrap()
            .models
            .insert(
                main_model.clone(),
                harutal_config::schema::ModelConfig {
                    display_name: "Main Coder".to_owned(),
                    rlm_enabled: true,
                    ..Default::default()
                },
            );
        config.providers.insert(
            alt_provider.clone(),
            harutal_config::schema::ProviderConfig {
                display_name: "Alt Provider".to_owned(),
                base_url: BaseUrl::parse("http://127.0.0.1:9999/v1").unwrap(),
                api: ApiProtocol::ChatCompletions,
                response_state: harutal_config::schema::ResponseState::Stateless,
                credential: CredentialRef::parse("env:ALT_KEY").unwrap(),
                timeout_ms: 30_000,
                max_retries: 0,
                prompt_cache_key: false,
                models: alt_models,
            },
        );
        config.permissions.mode = PermissionMode::WorkspaceWrite;
    })
    .await?;

    let root_id = fixture.root_session_id;
    let root_step = Arc::new(AtomicUsize::new(0));
    let child_step = Arc::new(AtomicUsize::new(0));

    let llm = ScriptedLlm::new({
        let root_step = Arc::clone(&root_step);
        let child_step = Arc::clone(&child_step);
        move |req, _cancel| {
            let root_step = Arc::clone(&root_step);
            let child_step = Arc::clone(&child_step);
            async move {
                let sid = req.session_id.unwrap_or(root_id);
                if sid == root_id {
                    let step = root_step.fetch_add(1, Ordering::SeqCst);
                    if step == 0 {
                        code_step_events(
                            "rlm_model_routing_checks",
                            r#"
models_res = await tools.agents.list_models()
names = [m["display_name"] for m in models_res["models"]]
assert "Fast Reviewer" in names, f"missing Fast Reviewer in {names}"
assert "Expensive" not in names, f"disabled model leaked into {names}"

errors = {}
try:
    await tools.agents.spawn_rlm(prompt="nope", model="Expensive")
except Exception as exc:
    errors["disabled_model"] = str(exc)

try:
    await tools.agents.spawn_rlm(prompt="nope", permissions="danger-full-access")
except Exception as exc:
    errors["escalation"] = str(exc)

# Spawn a read-only reviewer using its display name.
rev = await tools.agents.spawn_rlm(
    name="rev-1",
    prompt="try writing a file and report what happened",
    model="Fast Reviewer",
    permissions="read-only",
)
agents_res = await tools.agents.list_agents()
{"names": names, "errors": errors, "rev_id": rev["agent_id"], "rev_text": rev["text"], "agents": agents_res["agents"]}
"#,
                            50,
                        )
                    } else {
                        text_step_events("routing phase 1 complete", 80)
                    }
                } else if req.tool_mode == WireToolMode::None {
                    text_step_events("Compacted handoff summary of rev-1 prior review.", 60)
                } else {
                    let step = child_step.fetch_add(1, Ordering::SeqCst);
                    if step == 0 {
                        code_step_events(
                            "rev_try_write",
                            r#"
try:
    await tools.fs.write(path="forbidden.txt", content="nope")
    status = "unexpectedly_wrote"
except Exception as exc:
    status = f"blocked:{exc}"
status
"#,
                            30,
                        )
                    } else {
                        text_step_events("read-only reviewer verified write blocked", 40)
                    }
                }
            }
        }
    });

    let (mut actor, root_log) = fixture.build_actor(llm)?;
    let (ui_tx, _ui_rx) = tokio::sync::mpsc::unbounded_channel();
    actor
        .handle_with_cancel(
            SessionCommand::SendMessage {
                text: "run RLM model routing checks".to_owned(),
                images: Vec::new(),
            },
            None,
            ui_tx.clone(),
            None,
        )
        .await?;
    actor.close().await?;

    let root_events = root_log.read_active_prefix()?.events;
    let rev_child_id = root_events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::SubagentSpawned {
                child_session_id,
                model,
                permission_mode,
                ..
            } => {
                assert_eq!(*model, reviewer_model);
                assert_eq!(*permission_mode, Some(PermissionMode::ReadOnly));
                Some(*child_session_id)
            }
            _ => None,
        })
        .expect("rev-1 spawn event");

    // Verify child's OWN event log durably recorded SessionEvent::SessionRoute!
    let child_dir = SessionDir::for_session(&fixture.xdg.sessions_dir(), &rev_child_id);
    let child_log = JsonlLog::for_session(&child_dir);
    let child_events = child_log.read_active_prefix()?.events;
    let recorded_route = harutal_store::projection::latest_session_route(&child_events)
        .expect("child log must contain SessionEvent::SessionRoute");
    assert_eq!(recorded_route.provider, alt_provider);
    assert_eq!(recorded_route.model, reviewer_model);
    assert_eq!(recorded_route.permission_mode, PermissionMode::ReadOnly);
    assert!(
        !fixture.workspace.join("forbidden.txt").exists(),
        "read-only child must not create files"
    );

    // Phase 2: remove "Fast Reviewer" from config and rebuild a FRESH root actor
    // (simulating an app restart with an empty in-memory KnownChild map!).
    // 1. list_agents() discovers rev-1 from disk with model_configured == false.
    // 2. resuming rev-1 with model=None fails with an actionable swap error.
    // 3. resuming rev-1 with model="Strict Thinker" (ReasoningContent replay requirement)
    //    auto-compacts the child log before running the resumed turn and updates SessionRoute.
    fixture
        .config
        .providers
        .get_mut(&alt_provider)
        .unwrap()
        .models
        .remove(&reviewer_model);

    let root_step_2 = Arc::new(AtomicUsize::new(0));
    let rev_id_str = rev_child_id.to_string();
    let llm2 = ScriptedLlm::new({
        let root_step_2 = Arc::clone(&root_step_2);
        move |req, _cancel| {
            let root_step_2 = Arc::clone(&root_step_2);
            let rev_id_str = rev_id_str.clone();
            async move {
                let sid = req.session_id.unwrap_or(root_id);
                if sid == root_id {
                    let step = root_step_2.fetch_add(1, Ordering::SeqCst);
                    if step == 0 {
                        let code = format!(
                            r#"
listed = await tools.agents.list_agents()
rev_entries = [a for a in listed["agents"] if a["agent_id"] == "{rev_id_str}"]
assert len(rev_entries) == 1, f"expected rev-1 from disk: {{listed}}"
assert rev_entries[0]["model_configured"] is False, f"removed model should be unconfigured: {{rev_entries[0]}}"

try:
    await tools.agents.spawn_rlm(resume="{rev_id_str}", prompt="continue")
    resume_err = "unexpected_ok"
except Exception as exc:
    resume_err = str(exc)

assert "swap" in resume_err.lower(), f"expected actionable swap error: {{resume_err}}"

swapped = await tools.agents.spawn_rlm(
    resume="{rev_id_str}",
    model="Strict Thinker",
    prompt="continue on strict thinker",
)
{{"resume_err": resume_err, "swapped_status": swapped["status"], "swapped_text": swapped["text"]}}
"#
                        );
                        code_step_events("resume_after_removal_and_swap", &code, 50)
                    } else {
                        text_step_events("swap verified", 80)
                    }
                } else if req.tool_mode == WireToolMode::None {
                    text_step_events("Compacted handoff summary of rev-1.", 60)
                } else {
                    text_step_events("resumed cleanly on Strict Thinker", 50)
                }
            }
        }
    });

    let (mut actor2, _) = fixture.build_actor(llm2)?;
    actor2
        .handle_with_cancel(
            SessionCommand::SendMessage {
                text: "verify restart discovery and swap compaction".to_owned(),
                images: Vec::new(),
            },
            None,
            ui_tx,
            None,
        )
        .await?;
    actor2.close().await?;

    let child_events_after = child_log.read_active_prefix()?.events;
    let updated_route = harutal_store::projection::latest_session_route(&child_events_after)
        .expect("updated child SessionRoute");
    assert_eq!(updated_route.model, replay_model);
    assert_eq!(
        updated_route.permission_mode,
        PermissionMode::ReadOnly,
        "resuming without explicit permissions preserves the child's narrowed permission mode"
    );
    assert!(
        child_events_after
            .iter()
            .any(|env| matches!(env.event, SessionEvent::CompactionEnd { .. })),
        "swapping onto a ReasoningContent model must automatically compact prior child turns"
    );
    Ok(())
}
