//! Integration tests for the Universal Turn Notice Pipeline and permission mode notices (ADR 0055).

#![expect(
    clippy::expect_used,
    reason = "integration tests assert deterministic fixtures"
)]

use std::collections::{BTreeMap, VecDeque};
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use harutal_agent::protocol::{SessionCommand, SessionCommandHandler as _, SessionStatus, UiEvent};
use harutal_agent::tools::pipeline::{EventSink, ProgramClockPause};
use harutal_agent::{SessionActor, SessionActorConfig, SessionEventSink, SessionResetSink};
use harutal_config::credentials::CredentialRef;
use harutal_config::schema::{ConfigV1, ModelConfig, ProviderConfig, ResponseState};
use harutal_config::xdg::XdgRoots;
use harutal_core::SecretString;
use harutal_core::events::{EventEnvelope, ResetReason, SessionEvent};
use harutal_core::ids::{ApiProtocol, BaseUrl, CallId, ModelId, ProviderId, ResponseId, SessionId};
use harutal_core::llm::{
    DiscoveredModel, EventStream, FinishReason, GenerateRequest, HistoryItem, ModelCapabilities,
    ModelDiscoveryRequest, Provenance, ProviderError, RequestProtocol, Resolved,
    ResponsesRequestState, StreamEvent, UsageStats,
};
use harutal_core::policy::PermissionMode;
use harutal_core::subagent::{BoardParticipation, SpawnSeedRequest, WorkspaceRequest};
use harutal_core::tools::{
    AgentsSpawnRlmArgs, ContextStatsArgs, HostToolCall, RunCodeArgs, RunFailureKind, RunOutcome,
    RunSpec,
};
use harutal_core::traits::{BindingHost, BlobReader, CancelToken, CodeRuntime, LlmClient};
use harutal_llm::{ProviderResolver, ResponseStateCache, wire_mapper};
use harutal_runtime::worker::PauseGuard;
use harutal_store::blobs::{BlobLimits, BlobStore};
use harutal_store::fs::SessionDir;
use harutal_store::jsonl::JsonlLog;
use harutal_store::projection::{ProjectionEngine, UiTimelineItem};
use tempfile::TempDir;
use tokio::sync::mpsc;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn test_err(message: impl Into<String>) -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(std::io::Error::other(message.into()))
}

const READ_ONLY_STEADY: &str = "Active permission mode: read-only — workspace writes and shell.exec are denied; fs.read/list/glob/grep and git.{status,diff,log,show} (in git repos) are allowed.";
const WORKSPACE_WRITE_STEADY: &str = "Active permission mode: workspace-write — workspace fs.write/edit run directly; shell.exec and outside-workspace access wait for user approval; git.{status,diff,log,show} (in git repos) run without approval.";
const DANGER_FULL_ACCESS_STEADY: &str = "Active permission mode: danger-full-access — file tools, shell.exec, and git.{status,diff,log,show} (in git repos) run without approval prompts.";
const TRANSITION_WW_TO_RO: &str = "Permission mode changed: workspace-write -> read-only — workspace writes and shell.exec are denied; fs.read/list/glob/grep and git.{status,diff,log,show} (in git repos) are allowed.";

static NEXT_SESSION_TAG: AtomicU64 = AtomicU64::new(100);

fn provider_id() -> ProviderId {
    ProviderId::try_new("mock").expect("valid provider id")
}

fn model_id() -> ModelId {
    ModelId::try_new("mock-model").expect("valid model id")
}

struct Fixture {
    _temp: TempDir,
    xdg: XdgRoots,
    workspace: PathBuf,
    session_id: SessionId,
    dir: SessionDir,
    log: JsonlLog,
    config: ConfigV1,
    runtime: Arc<ScriptedRuntime>,
}

impl Fixture {
    fn new(mut customize: impl FnMut(&mut ConfigV1)) -> TestResult<Self> {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace)?;
        let xdg = XdgRoots::for_home(temp.path())?;
        let tag = NEXT_SESSION_TAG.fetch_add(1, Ordering::Relaxed);
        let session_id = SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, tag, 0));
        let base_url = BaseUrl::parse("http://127.0.0.1:9/v1")?;
        let provider = ProviderConfig {
            display_name: "Mock".to_owned(),
            base_url: base_url.clone(),
            api: ApiProtocol::Responses,
            response_state: ResponseState::Stateless,
            credential: CredentialRef::parse("credential:mock")?,
            timeout_ms: 5_000,
            max_retries: 0,
            prompt_cache_key: false,
            models: BTreeMap::from([(model_id(), ModelConfig::default())]),
        };
        let mut config = ConfigV1::default();
        config.agent.provider = provider_id();
        config.agent.model = Some(model_id());
        config.agent.subagents_enabled = true;
        config.providers.insert(provider_id(), provider);
        customize(&mut config);
        config.validate()?;

        if config
            .providers
            .get(&provider_id())
            .is_some_and(|p| p.response_state == ResponseState::Stateful)
        {
            ResponseStateCache::new(xdg.cache_dir()).record_stateful_supported(
                &provider_id(),
                &model_id(),
                &base_url,
                ApiProtocol::Responses,
            )?;
        }

        let dir = SessionDir::for_session(&xdg.sessions_dir(), &session_id);
        dir.ensure_layout()?;
        let log = JsonlLog::for_session(&dir);
        Ok(Self {
            _temp: temp,
            xdg,
            workspace,
            session_id,
            dir,
            log,
            config,
            runtime: Arc::new(ScriptedRuntime {
                counter: AtomicU64::new(0),
            }),
        })
    }

    fn build_actor(
        &self,
        llm: Arc<dyn LlmClient>,
    ) -> TestResult<(SessionActor, Option<mpsc::UnboundedReceiver<()>>)> {
        let sink: Arc<dyn EventSink> = Arc::new(SessionEventSink::new(self.log.clone()));
        let reset_sink = Arc::new(SessionResetSink::new(self.session_id, Arc::clone(&sink)));
        let mut actor = SessionActor::new(SessionActorConfig {
            session_id: self.session_id,
            workspace: self.workspace.clone(),
            xdg: self.xdg.clone(),
            config: self.config.clone(),
            worker_binary: PathBuf::from("/nonexistent/harutal-test-worker"),
            resolver: Arc::new(StaticResolver),
            llm,
            runtime: Arc::clone(&self.runtime) as Arc<dyn CodeRuntime>,
            clock: Arc::new(NoopClock),
            sink,
            cancel: Arc::new(Mutex::new(CancelToken::new())),
            reset_sink,
            child_observer: None,
        })?;
        let wake_rx = actor.take_wake_receiver();
        Ok((actor, wake_rx))
    }

    fn events(&self) -> TestResult<Vec<EventEnvelope>> {
        Ok(self.log.read_active_prefix()?.events)
    }

    fn blobs(&self) -> Arc<BlobStore> {
        Arc::new(BlobStore::with_limits(
            self.dir.clone(),
            BlobLimits::default(),
        ))
    }
}

struct StaticResolver;

impl ProviderResolver for StaticResolver {
    fn credential(&self, _provider: &ProviderId) -> Result<SecretString, ProviderError> {
        Ok(SecretString::from("test-secret-token"))
    }

    fn capabilities(&self, _provider: &ProviderId, _model: &ModelId) -> ModelCapabilities {
        let mut caps = ModelCapabilities::conservative_fallback();
        caps.context_window = Resolved::new(
            NonZeroU64::new(1_000_000).expect("non-zero window"),
            Provenance::User,
        );
        caps.image_input = Resolved::new(true, Provenance::User);
        caps
    }

    fn max_retries(&self, _provider: &ProviderId) -> u32 {
        0
    }

    fn timeout(&self, _provider: &ProviderId) -> Duration {
        Duration::from_secs(10)
    }
}

struct NoopClock;

impl ProgramClockPause for NoopClock {
    fn pause_program_clock(&self, _session_id: SessionId) -> Option<PauseGuard> {
        None
    }
}

struct ScriptedRuntime {
    counter: AtomicU64,
}

impl CodeRuntime for ScriptedRuntime {
    fn run<'a>(
        &'a self,
        spec: RunSpec,
        bindings: &'a dyn BindingHost,
        cancel: CancelToken,
    ) -> Pin<Box<dyn std::future::Future<Output = RunOutcome> + Send + 'a>> {
        Box::pin(async move {
            let id = self.counter.fetch_add(1, Ordering::Relaxed);
            let call_id =
                CallId::try_new(format!("call_nested_{id}")).expect("nested call id is non-empty");
            let call = if spec.program.contains("spawn_readonly_child") {
                HostToolCall::AgentsSpawnRlm(AgentsSpawnRlmArgs {
                    prompt: "child task".to_owned(),
                    name: None,
                    role: None,
                    context: None,
                    model: None,
                    reasoning: None,
                    workspace: WorkspaceRequest::Inherit,
                    seed: SpawnSeedRequest::Fresh,
                    board: BoardParticipation::Isolated,
                    permissions: Some(PermissionMode::ReadOnly),
                    compact_handoff: false,
                    max_steps: Some(std::num::NonZeroU32::MIN),
                    timeout: None,
                })
            } else {
                HostToolCall::ContextStats(ContextStatsArgs::default())
            };
            match bindings.invoke(call_id, call, cancel).await {
                Ok(_) => RunOutcome::Success {
                    value: None,
                    logs: String::new(),
                },
                Err(error) => RunOutcome::Failure {
                    kind: RunFailureKind::Exception,
                    message: format!("scripted tool error: {error}"),
                    logs: String::new(),
                },
            }
        })
    }

    fn reset(&self, _session_id: SessionId, _reason: ResetReason) {}
}

type ScriptFn = dyn Fn(&GenerateRequest) -> Vec<StreamEvent> + Send + Sync;

struct ScriptedLlm {
    requests: Mutex<Vec<GenerateRequest>>,
    handler: Box<ScriptFn>,
}

impl ScriptedLlm {
    fn new<F>(handler: F) -> Arc<Self>
    where
        F: Fn(&GenerateRequest) -> Vec<StreamEvent> + Send + Sync + 'static,
    {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            handler: Box::new(handler),
        })
    }

    fn captured(&self) -> Vec<GenerateRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

struct VecEventStream {
    events: VecDeque<StreamEvent>,
}

impl EventStream for VecEventStream {
    fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<StreamEvent>> {
        Poll::Ready(self.events.pop_front())
    }
}

impl LlmClient for ScriptedLlm {
    fn stream(
        &self,
        request: GenerateRequest,
        _blobs: &dyn BlobReader,
        _cancel: CancelToken,
    ) -> Pin<Box<dyn EventStream>> {
        let events = (self.handler)(&request);
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(request);
        Box::pin(VecEventStream {
            events: events.into(),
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

fn code_step_events(
    call_id: &str,
    code: &str,
    input_tokens: u64,
    response_id: Option<&str>,
) -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolCallDone {
            id: CallId::try_new(call_id).expect("valid call id"),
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
            response_id: response_id.map(|id| ResponseId::try_new(id).expect("valid response id")),
        },
    ]
}

fn text_step_events(text: &str, input_tokens: u64, response_id: Option<&str>) -> Vec<StreamEvent> {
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
            response_id: response_id.map(|id| ResponseId::try_new(id).expect("valid response id")),
        },
    ]
}

fn final_status(events: &[UiEvent]) -> Option<SessionStatus> {
    events.iter().rev().find_map(|event| match event {
        UiEvent::StatusChanged(status) => Some(*status),
        _ => None,
    })
}

async fn run_command_to_idle(
    actor: &mut SessionActor,
    wake_rx: &mut Option<mpsc::UnboundedReceiver<()>>,
    command: SessionCommand,
) -> TestResult<Vec<UiEvent>> {
    let mut all = actor.handle(command).await?;
    let mut transitions = 0;
    loop {
        transitions += 1;
        if transitions > 60 {
            return Err(test_err("actor did not settle within 60 transitions"));
        }
        match final_status(&all) {
            Some(SessionStatus::Idle) => {
                let wake_ready = wake_rx.as_mut().is_some_and(|rx| rx.try_recv().is_ok());
                if wake_ready {
                    let events = actor.handle(SessionCommand::DeliverInbound).await?;
                    all.extend(events);
                    continue;
                }
                break;
            }
            Some(SessionStatus::WaitingForChildren { .. }) => {
                let Some(rx) = wake_rx.as_mut() else {
                    return Err(test_err("actor has no wake receiver"));
                };
                let _ = tokio::time::timeout(Duration::from_secs(20), rx.recv())
                    .await
                    .map_err(|_timeout| test_err("timed out waiting for child wakeup"))?;
                let events = actor.handle(SessionCommand::DeliverInbound).await?;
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

async fn send_text_to_idle(
    actor: &mut SessionActor,
    wake_rx: &mut Option<mpsc::UnboundedReceiver<()>>,
    text: &str,
) -> TestResult<()> {
    let events = run_command_to_idle(
        actor,
        wake_rx,
        SessionCommand::SendMessage {
            text: text.to_owned(),
            images: Vec::new(),
        },
    )
    .await?;
    if final_status(&events) != Some(SessionStatus::Idle) {
        return Err(test_err(format!(
            "expected Idle after send, got {:?}",
            final_status(&events)
        )));
    }
    Ok(())
}

fn permission_mode_notices(history: &[HistoryItem]) -> Vec<&str> {
    history
        .iter()
        .filter_map(|item| match item {
            HistoryItem::RuntimeNotice { text }
                if text.starts_with("Active permission mode:")
                    || text.starts_with("Permission mode changed:") =>
            {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect()
}

fn previous_response_id_of(request: &GenerateRequest) -> Option<&ResponseId> {
    match &request.protocol {
        RequestProtocol::Responses {
            state:
                ResponsesRequestState::Stateful {
                    previous_response_id,
                },
        } => previous_response_id.as_ref(),
        _ => None,
    }
}

fn update_mode(config: &ConfigV1, mode: PermissionMode) -> ConfigV1 {
    let mut next = config.clone();
    next.permissions.mode = mode;
    next
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_actor_delivers_active_mode_at_tail_for_all_modes() -> TestResult {
    for (mode, expected) in [
        (PermissionMode::ReadOnly, READ_ONLY_STEADY),
        (PermissionMode::WorkspaceWrite, WORKSPACE_WRITE_STEADY),
        (PermissionMode::DangerFullAccess, DANGER_FULL_ACCESS_STEADY),
    ] {
        let fixture = Fixture::new(|config| config.permissions.mode = mode)?;
        let llm = ScriptedLlm::new(|req| {
            let tool_results = req
                .history
                .iter()
                .filter(|item| matches!(item, HistoryItem::ToolResult { .. }))
                .count();
            if tool_results == 0 {
                code_step_events("call_0", "inspect", 100, None)
            } else {
                text_step_events("done", 120, None)
            }
        });
        let (mut actor, mut wake_rx) =
            fixture.build_actor(Arc::clone(&llm) as Arc<dyn LlmClient>)?;
        send_text_to_idle(&mut actor, &mut wake_rx, "hello").await?;
        actor.close().await?;

        let requests = llm.captured();
        assert_eq!(requests.len(), 2, "expected two requests for {mode:?}");
        for request in &requests {
            let notices = permission_mode_notices(&request.history);
            assert_eq!(
                notices,
                vec![expected],
                "mode {mode:?} tail notice mismatch"
            );
            assert!(
                matches!(request.history.last(), Some(HistoryItem::RuntimeNotice { text }) if text == expected),
                "expected permission notice at request tail for {mode:?}"
            );
        }

        // Replay parity: ephemeral tail notices never become historical model items or UI cards,
        // and are never logged as durable `runtime/notice` events.
        let events = fixture.events()?;
        let origin = &requests[0].origin;
        let projected = ProjectionEngine::derive_model_history(&events, origin, None);
        assert!(
            !projected
                .items
                .iter()
                .any(|item| matches!(item, HistoryItem::RuntimeNotice { text } if text.contains("permission mode"))),
            "permission notice leaked into historical model projection"
        );
        let ui = ProjectionEngine::derive_ui_state(&events);
        assert!(
            !ui.timeline
                .iter()
                .any(|item| matches!(item, UiTimelineItem::RuntimeNotice { text, .. } if text.contains("permission mode"))),
            "permission notice leaked into UI timeline"
        );
        assert!(
            !events
                .iter()
                .any(|env| matches!(env.event, SessionEvent::RuntimeNotice { .. })),
            "permission notice must not append SessionEvent::RuntimeNotice"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mid_session_update_settings_preserves_prompt_hash_and_stateful_chain() -> TestResult {
    let fixture = Fixture::new(|config| {
        config.permissions.mode = PermissionMode::WorkspaceWrite;
        if let Some(provider) = config.providers.get_mut(&provider_id()) {
            provider.response_state = ResponseState::Stateful;
        }
    })?;
    let counter = AtomicUsize::new(0);
    let llm = ScriptedLlm::new(move |_req| {
        let n = counter.fetch_add(1, Ordering::SeqCst);
        match n {
            0 => code_step_events("call_0", "step1", 100, Some("resp_0")),
            1 => text_step_events("turn1 done", 200, Some("resp_1")),
            2 => code_step_events("call_2", "step1", 300, Some("resp_2")),
            _ => text_step_events("turn2 done", 400, Some("resp_3")),
        }
    });
    let (mut actor, mut wake_rx) = fixture.build_actor(Arc::clone(&llm) as Arc<dyn LlmClient>)?;

    send_text_to_idle(&mut actor, &mut wake_rx, "first turn").await?;
    // Mid-session mode change through UpdateSettings.
    let updated = update_mode(&fixture.config, PermissionMode::ReadOnly);
    actor
        .handle(SessionCommand::UpdateSettings(Box::new(updated)))
        .await?;
    send_text_to_idle(&mut actor, &mut wake_rx, "second turn").await?;
    actor.close().await?;

    let requests = llm.captured();
    assert_eq!(requests.len(), 4, "expected 4 sequential model requests");

    // Turn 1: chain starts -> initial steady notice once; unchanged step 1 has no notice.
    assert_eq!(
        permission_mode_notices(&requests[0].history),
        vec![WORKSPACE_WRITE_STEADY]
    );
    assert_eq!(
        previous_response_id_of(&requests[0]),
        None,
        "turn 1 request 0 starts chain"
    );
    assert_eq!(
        previous_response_id_of(&requests[1]),
        Some(&ResponseId::try_new("resp_0").expect("resp_0"))
    );
    assert!(
        permission_mode_notices(&requests[1].history).is_empty(),
        "stateful unchanged chain step must not repeat permission notice"
    );

    // Turn 2: mode changed -> transition notice at tail WITHOUT resetting chain or prompt hash.
    assert_eq!(
        previous_response_id_of(&requests[2]),
        Some(&ResponseId::try_new("resp_1").expect("resp_1")),
        "mode change must preserve previous_response_id chain continuation"
    );
    assert!(
        matches!(requests[2].history.last(), Some(HistoryItem::RuntimeNotice { text }) if text == TRANSITION_WW_TO_RO),
        "expected transition notice at request tail after UpdateSettings, got {:?}",
        permission_mode_notices(&requests[2].history)
    );
    assert_eq!(
        requests[2].origin.prompt_sha256, requests[0].origin.prompt_sha256,
        "permission_mode must not change prompt_sha256"
    );
    assert_eq!(
        requests[2].origin, requests[0].origin,
        "origin identity must remain identical across permission mode toggle"
    );
    assert_eq!(
        requests[2].system, requests[0].system,
        "system prompt must not change on permission mode toggle"
    );

    // Subsequent step in same chain after transition: notice suppressed, chain still continues.
    assert_eq!(
        previous_response_id_of(&requests[3]),
        Some(&ResponseId::try_new("resp_2").expect("resp_2"))
    );
    assert!(permission_mode_notices(&requests[3].history).is_empty());

    // No chain reset and only one ChainId across all four responses.
    let events = fixture.events()?;
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::ResponseChainReset { .. })),
        "permission mode toggle must never emit ResponseChainReset"
    );
    let chain_ids: Vec<_> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::ResponseChain { chain_id, .. } => Some(*chain_id),
            _ => None,
        })
        .collect();
    assert_eq!(chain_ids.len(), 4);
    assert!(
        chain_ids.windows(2).all(|w| w[0] == w[1]),
        "single chain id kept"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn root_session_logs_session_route_on_start_and_change_without_duplicates() -> TestResult {
    let fixture = Fixture::new(|config| {
        config.permissions.mode = PermissionMode::WorkspaceWrite;
    })?;
    let llm = ScriptedLlm::new(|req| {
        let user_messages = req
            .history
            .iter()
            .filter(|item| matches!(item, HistoryItem::User { .. }))
            .count();
        let tool_results = req
            .history
            .iter()
            .filter(|item| matches!(item, HistoryItem::ToolResult { .. }))
            .count();
        // Two steps in each turn to verify unchanged steps within a turn log no extra route.
        if tool_results < user_messages {
            code_step_events("call_work", "work", 100, None)
        } else {
            text_step_events("done", 120, None)
        }
    });
    let (mut actor, mut wake_rx) = fixture.build_actor(Arc::clone(&llm) as Arc<dyn LlmClient>)?;
    send_text_to_idle(&mut actor, &mut wake_rx, "t1").await?;
    send_text_to_idle(&mut actor, &mut wake_rx, "t2 unchanged").await?;

    let routes_before = fixture
        .events()?
        .iter()
        .filter(|env| matches!(env.event, SessionEvent::SessionRoute { .. }))
        .count();
    assert_eq!(
        routes_before, 1,
        "root route recorded once on start and never duplicated when unchanged"
    );

    let updated = update_mode(&fixture.config, PermissionMode::ReadOnly);
    actor
        .handle(SessionCommand::UpdateSettings(Box::new(updated)))
        .await?;
    send_text_to_idle(&mut actor, &mut wake_rx, "t3 mode changed").await?;
    actor.close().await?;

    let events = fixture.events()?;
    let routes: Vec<(u64, PermissionMode)> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::SessionRoute {
                permission_mode, ..
            } => Some((env.seq.0, *permission_mode)),
            _ => None,
        })
        .collect();
    assert_eq!(routes.len(), 2, "expected exactly two SessionRoute records");
    assert_eq!(routes[0].1, PermissionMode::WorkspaceWrite);
    assert_eq!(routes[1].1, PermissionMode::ReadOnly);
    assert!(routes[0].0 < routes[1].0);

    // SessionRoute always precedes the RequestHeader it applies to.
    let mut current_mode = None;
    for env in &events {
        match &env.event {
            SessionEvent::SessionRoute {
                permission_mode, ..
            } => current_mode = Some(*permission_mode),
            SessionEvent::RequestHeader { .. } => {
                assert!(
                    current_mode.is_some(),
                    "SessionRoute precedes RequestHeader"
                );
            }
            _ => {}
        }
    }

    let ui = ProjectionEngine::derive_ui_state(&events);
    assert_eq!(
        ui.route.as_ref().map(|route| route.permission_mode),
        Some(PermissionMode::ReadOnly),
        "UiProjection.route reflects root durable SessionRoute"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_mode_and_compaction_reminder_coalesce_into_one_wire_suffix() -> TestResult {
    let fixture = Fixture::new(|config| {
        config.permissions.mode = PermissionMode::WorkspaceWrite;
    })?;
    // Soft tier threshold on W=1,000,000 and default policy is ~348k tokens.
    let llm = ScriptedLlm::new(|req| {
        let has_tool_result = req
            .history
            .iter()
            .any(|item| matches!(item, HistoryItem::ToolResult { .. }));
        if !has_tool_result {
            code_step_events("call_soft", "inspect", 400_000, None)
        } else {
            text_step_events("done", 410_000, None)
        }
    });
    let (mut actor, mut wake_rx) = fixture.build_actor(Arc::clone(&llm) as Arc<dyn LlmClient>)?;
    send_text_to_idle(&mut actor, &mut wake_rx, "trigger soft reminder").await?;
    actor.close().await?;

    let requests = llm.captured();
    assert_eq!(requests.len(), 2);
    let second_history = &requests[1].history;

    // Exactly one coalesced HistoryItem::RuntimeNotice, sitting at the tail after the footered result.
    let notice_items: Vec<&String> = second_history
        .iter()
        .filter_map(|item| match item {
            HistoryItem::RuntimeNotice { text } => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(
        notice_items.len(),
        1,
        "permission mode and compaction reminder must coalesce into one RuntimeNotice"
    );
    let notice_text = notice_items[0];
    assert!(
        matches!(second_history.last(), Some(HistoryItem::RuntimeNotice { text }) if text == notice_text),
        "coalesced notice is last in history"
    );
    assert!(
        notice_text.starts_with(WORKSPACE_WRITE_STEADY),
        "permission notice comes first: {notice_text}"
    );
    let compaction_part = notice_text
        .strip_prefix(WORKSPACE_WRITE_STEADY)
        .and_then(|rest| rest.strip_prefix("\n\n"))
        .expect("coalesced text separates sources with one blank line");
    assert!(
        compaction_part.contains("SelfCompact") || compaction_part.contains("context.compact"),
        "second part is the compaction reminder text: {compaction_part}"
    );

    // Typed durable audit events remain intact; no RuntimeNotice event was logged.
    let events = fixture.events()?;
    assert!(
        events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::CompactionReminder { .. })),
        "typed CompactionReminder event preserved in log"
    );
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::RuntimeNotice { .. })),
        "no RuntimeNotice event appended for tail nudges"
    );

    // Passing through wire_mapper::prepare_history produces ONE <harutal-runtime> suffix
    // right after the tool output and [block N] footer.
    let prepared = wire_mapper::prepare_history(second_history, true, fixture.blobs().as_ref())
        .map_err(|err| test_err(format!("prepare_history failed: {err}")))?;
    assert!(
        !prepared
            .iter()
            .any(|item| matches!(item, HistoryItem::RuntimeNotice { .. })),
        "RuntimeNotice is attached as a ToolResult suffix, not a standalone item"
    );
    let Some(HistoryItem::ToolResult {
        content,
        suffix_notices,
        ..
    }) = prepared.last()
    else {
        return Err(test_err(format!(
            "expected trailing ToolResult after prepare_history, got {:?}",
            prepared.last()
        )));
    };
    assert!(
        content.ends_with("[block 0]"),
        "tool result content keeps [block 0] footer before suffix: {content}"
    );
    assert!(!content.contains("<harutal-runtime>"));
    assert_eq!(
        suffix_notices.len(),
        1,
        "exactly one <harutal-runtime> suffix entry on ToolResult"
    );
    assert_eq!(
        suffix_notices[0],
        format!("<harutal-runtime>\n{notice_text}\n</harutal-runtime>"),
        "single wrapped block containing both notices"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rlm_child_narrowed_to_read_only_receives_read_only_notice_first_request() -> TestResult {
    let fixture = Fixture::new(|config| {
        config.permissions.mode = PermissionMode::WorkspaceWrite;
        config.agent.subagents_enabled = true;
    })?;
    let root_id = fixture.session_id;
    let llm = ScriptedLlm::new(move |req| {
        if req.session_id == Some(root_id) {
            let has_spawn_result = req
                .history
                .iter()
                .any(|item| matches!(item, HistoryItem::ToolResult { .. }));
            if !has_spawn_result {
                return code_step_events("root_spawn", "spawn_readonly_child", 100, None);
            }
            return text_step_events("root done", 150, None);
        }
        text_step_events("child done", 80, None)
    });
    let (mut actor, mut wake_rx) = fixture.build_actor(Arc::clone(&llm) as Arc<dyn LlmClient>)?;
    send_text_to_idle(&mut actor, &mut wake_rx, "spawn a read-only reviewer").await?;

    // Ensure any trailing wake/inbound settlement turn settles cleanly too.
    run_command_to_idle(&mut actor, &mut wake_rx, SessionCommand::DeliverInbound).await?;
    actor.close().await?;

    let requests = llm.captured();
    let child_first = requests
        .iter()
        .find(|req| req.session_id != Some(root_id))
        .ok_or_else(|| test_err("expected at least one child session model request"))?;
    assert_eq!(
        permission_mode_notices(&child_first.history),
        vec![READ_ONLY_STEADY],
        "child narrowed to read-only receives exact read-only notice on its first request"
    );
    assert!(
        matches!(child_first.history.last(), Some(HistoryItem::RuntimeNotice { text }) if text == READ_ONLY_STEADY),
        "child permission notice is at the tail of its first request"
    );

    // Child session log records its narrowed permission ceiling in typed SessionRoute.
    let spawned_child_id = fixture
        .events()?
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::SubagentSpawned {
                child_session_id, ..
            } => Some(*child_session_id),
            _ => None,
        })
        .ok_or_else(|| test_err("expected SubagentSpawned event"))?;
    let child_dir = SessionDir::for_session(&fixture.xdg.sessions_dir(), &spawned_child_id);
    let child_log = JsonlLog::for_session(&child_dir);
    let child_events = child_log.read_active_prefix()?.events;
    assert!(
        child_events.iter().any(|env| matches!(
            &env.event,
            SessionEvent::SessionRoute {
                permission_mode: PermissionMode::ReadOnly,
                ..
            }
        )),
        "child log retains typed SessionRoute with read-only ceiling"
    );
    let child_ui = ProjectionEngine::derive_ui_state(&child_events);
    assert!(
        !child_ui
            .timeline
            .iter()
            .any(|item| matches!(item, UiTimelineItem::RuntimeNotice { text, .. } if text.contains("permission mode"))),
        "child permission notice never becomes a UI timeline card"
    );
    Ok(())
}
