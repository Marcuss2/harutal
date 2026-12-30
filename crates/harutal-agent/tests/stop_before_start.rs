//! Deterministic Stop-before-start regression tests for the session actor.
//!
//! These tests bind a cancellation token to each Send before admission and verify that a Stop
//! which wins before dispatch performs no provider call and leaves no orphan log events.

use std::collections::BTreeMap;
use std::error::Error;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use harutal_agent::protocol::{SessionCommand, SessionCommandHandler as _, SessionStatus, UiEvent};
use harutal_agent::tools::pipeline::{EventSink, ProgramClockPause};
use harutal_agent::{SessionActor, SessionActorConfig, SessionEventSink, SessionResetSink};
use harutal_config::credentials::CredentialRef;
use harutal_config::schema::{ConfigV1, ModelConfig, ProviderConfig, ResponseState};
use harutal_config::xdg::XdgRoots;
use harutal_core::SecretString;
use harutal_core::content::OriginIdentity;
use harutal_core::error::ToolError;
use harutal_core::events::{CompactionStatus, ResetReason, SessionEvent, TurnEndReason};
use harutal_core::ids::{ApiProtocol, BaseUrl, ModelId, ProviderId, Seq, SessionId};
use harutal_core::llm::{
    DiscoveredModel, EventStream, FinishReason, GenerateRequest, ModelCapabilities,
    ModelDiscoveryRequest, ProviderError, StreamEvent,
};
use harutal_core::traits::{BindingHost, CancelToken, CodeRuntime, LlmClient};
use harutal_llm::ProviderResolver;
use harutal_runtime::worker::PauseGuard;
use harutal_store::fs::SessionDir;
use harutal_store::jsonl::JsonlLog;
use harutal_store::projection::ProjectionEngine;
use tempfile::TempDir;
use tokio::sync::mpsc;

type TestResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

/// One-shot deterministic barrier; never uses sleeps or wall-clock deadlines.
#[derive(Default)]
struct Gate {
    state: Mutex<GateState>,
    wake: Condvar,
}

#[derive(Default)]
struct GateState {
    armed: bool,
    entered: bool,
    released: bool,
}

impl Gate {
    fn arm(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.armed = true;
        state.entered = false;
        state.released = false;
    }

    fn block_if_armed(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if !state.armed {
            return;
        }
        state.armed = false;
        state.entered = true;
        self.wake.notify_all();
        while !state.released {
            state = self.wake.wait(state).unwrap_or_else(|p| p.into_inner());
        }
    }

    fn wait_entered(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        while !state.entered {
            state = self.wake.wait(state).unwrap_or_else(|p| p.into_inner());
        }
    }

    fn release(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.released = true;
        self.wake.notify_all();
    }
}

async fn wait_entered(gate: Arc<Gate>) {
    let _joined = tokio::task::spawn_blocking(move || gate.wait_entered()).await;
}

struct GateResolver {
    gate: Arc<Gate>,
}

impl ProviderResolver for GateResolver {
    fn credential(&self, _provider: &ProviderId) -> Result<SecretString, ProviderError> {
        self.gate.block_if_armed();
        Ok(SecretString::from("offline-test-secret"))
    }

    fn capabilities(&self, _provider: &ProviderId, _model: &ModelId) -> ModelCapabilities {
        ModelCapabilities::conservative_fallback()
    }

    fn max_retries(&self, _provider: &ProviderId) -> u32 {
        0
    }

    fn timeout(&self, _provider: &ProviderId) -> Duration {
        Duration::from_secs(5)
    }
}

struct CountingLlm {
    calls: AtomicUsize,
}

impl CountingLlm {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

struct OneShotStream {
    emitted: bool,
}

impl EventStream for OneShotStream {
    fn poll_next(mut self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Option<StreamEvent>> {
        if self.emitted {
            return Poll::Ready(None);
        }
        self.emitted = true;
        Poll::Ready(Some(StreamEvent::Completed {
            finish_reason: FinishReason::Stop,
            response_id: None,
        }))
    }
}

impl LlmClient for CountingLlm {
    fn stream<'a>(
        &'a self,
        _request: GenerateRequest,
        _blobs: &'a dyn harutal_core::traits::BlobReader,
        _cancel: CancelToken,
    ) -> Pin<Box<dyn EventStream + 'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(OneShotStream { emitted: false })
    }

    fn discover_models<'a>(
        &'a self,
        _request: &ModelDiscoveryRequest,
        _cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<DiscoveredModel>, ProviderError>> + Send + 'a>>
    {
        Box::pin(async { Ok(Vec::new()) })
    }
}

struct DummyRuntime;

impl CodeRuntime for DummyRuntime {
    fn run<'a>(
        &'a self,
        _spec: harutal_core::tools::RunSpec,
        _bindings: &'a dyn BindingHost,
        _cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = harutal_core::tools::RunOutcome> + Send + 'a>> {
        Box::pin(async {
            harutal_core::tools::RunOutcome::Success {
                value: None,
                logs: String::new(),
            }
        })
    }

    fn reset(&self, _session_id: SessionId, _reason: ResetReason) {}
}

struct DummyClock;

impl ProgramClockPause for DummyClock {
    fn pause_program_clock(&self, _session_id: SessionId) -> Option<PauseGuard> {
        None
    }
}

#[derive(Clone, Copy)]
enum SinkTrigger {
    TurnStart,
    SessionRenamed,
}

impl SinkTrigger {
    fn matches(self, event: &SessionEvent) -> bool {
        match self {
            Self::TurnStart => matches!(event, SessionEvent::TurnStart { .. }),
            Self::SessionRenamed => matches!(event, SessionEvent::SessionRenamed { .. }),
        }
    }
}

struct GateSink {
    inner: SessionEventSink,
    trigger: SinkTrigger,
    gate: Arc<Gate>,
}

impl EventSink for GateSink {
    fn append_batch(&self, events: &[SessionEvent]) -> Result<Vec<Seq>, ToolError> {
        if events.iter().any(|event| self.trigger.matches(event)) {
            self.gate.block_if_armed();
        }
        self.inner.append_batch(events)
    }
}

struct TestEnv {
    _temp: TempDir,
    xdg: XdgRoots,
    workspace: PathBuf,
    session_id: SessionId,
    session_dir: SessionDir,
    config: ConfigV1,
    cancel: Arc<Mutex<CancelToken>>,
    resolver: Arc<GateResolver>,
    resolver_gate: Arc<Gate>,
    llm: Arc<CountingLlm>,
    sink: Arc<GateSink>,
    sink_gate: Arc<Gate>,
    reset_sink: Arc<SessionResetSink>,
}

impl TestEnv {
    fn new(trigger: SinkTrigger) -> TestResult<Self> {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace)?;
        let xdg = XdgRoots::for_home(temp.path())?;
        let session_id = SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1, 0));
        let session_dir = SessionDir::for_session(&xdg.sessions_dir(), &session_id);
        session_dir.ensure_layout()?;
        let provider_id = ProviderId::try_new("mock")?;
        let model_id = ModelId::try_new("mock-model")?;
        let model = ModelConfig {
            image_input: Some(true),
            reasoning_replay: Some(harutal_core::llm::ReasoningReplayRequirement::None),
            ..ModelConfig::default()
        };
        let base_url = BaseUrl::parse("http://127.0.0.1:1/v1")?;
        let provider = ProviderConfig {
            display_name: "Offline Mock".to_owned(),
            base_url,
            api: ApiProtocol::Responses,
            response_state: ResponseState::Stateless,
            credential: CredentialRef::parse("credential:offline")?,
            timeout_ms: 5_000,
            max_retries: 0,
            prompt_cache_key: false,
            models: BTreeMap::from([(model_id, model)]),
        };
        let mut config = ConfigV1::default();
        config.agent.provider = provider_id;
        config.agent.model = Some(ModelId::try_new("mock-model")?);
        config
            .providers
            .insert(ProviderId::try_new("mock")?, provider);
        config.validate()?;
        let resolver_gate = Arc::new(Gate::default());
        let resolver = Arc::new(GateResolver {
            gate: Arc::clone(&resolver_gate),
        });
        let llm = Arc::new(CountingLlm {
            calls: AtomicUsize::new(0),
        });
        let sink_gate = Arc::new(Gate::default());
        let sink = Arc::new(GateSink {
            inner: SessionEventSink::new(JsonlLog::for_session(&session_dir)),
            trigger,
            gate: Arc::clone(&sink_gate),
        });
        let sink_trait: Arc<dyn EventSink> = Arc::clone(&sink) as Arc<dyn EventSink>;
        let reset_sink = Arc::new(SessionResetSink::new(session_id, Arc::clone(&sink_trait)));
        let cancel = Arc::new(Mutex::new(CancelToken::new()));
        Ok(Self {
            _temp: temp,
            xdg,
            workspace,
            session_id,
            session_dir,
            config,
            cancel,
            resolver,
            resolver_gate,
            llm,
            sink,
            sink_gate,
            reset_sink,
        })
    }

    fn actor_config(&self) -> SessionActorConfig {
        let resolver: Arc<dyn ProviderResolver> =
            Arc::clone(&self.resolver) as Arc<dyn ProviderResolver>;
        let llm: Arc<dyn LlmClient> = Arc::clone(&self.llm) as Arc<dyn LlmClient>;
        let runtime: Arc<dyn CodeRuntime> = Arc::new(DummyRuntime);
        let clock: Arc<dyn ProgramClockPause> = Arc::new(DummyClock);
        let sink: Arc<dyn EventSink> = Arc::clone(&self.sink) as Arc<dyn EventSink>;
        SessionActorConfig {
            session_id: self.session_id,
            workspace: self.workspace.clone(),
            xdg: self.xdg.clone(),
            config: self.config.clone(),
            worker_binary: PathBuf::from("unused-worker"),
            resolver,
            llm,
            runtime,
            clock,
            sink,
            cancel: Arc::clone(&self.cancel),
            reset_sink: Arc::clone(&self.reset_sink),
            child_observer: None,
        }
    }

    fn actor(&self) -> TestResult<SessionActor> {
        Ok(SessionActor::new(self.actor_config())?)
    }

    fn events(&self) -> TestResult<Vec<harutal_core::events::EventEnvelope>> {
        Ok(JsonlLog::for_session(&self.session_dir)
            .read_valid_prefix()?
            .events)
    }

    fn assert_gap_free(&self) -> TestResult<()> {
        for (index, envelope) in self.events()?.iter().enumerate() {
            assert_eq!(
                envelope.seq,
                Seq(u64::try_from(index)?),
                "event sequence must be gap-free"
            );
        }
        Ok(())
    }
}

fn drain_ui(receiver: &mut mpsc::UnboundedReceiver<UiEvent>) -> Vec<UiEvent> {
    let mut events = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        events.push(event);
    }
    events
}

fn send_command(text: &str) -> SessionCommand {
    SessionCommand::SendMessage {
        text: text.to_owned(),
        images: Vec::new(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_before_admission_logs_no_events_and_repeated_stop_is_harmless() -> TestResult<()>
{
    let env = TestEnv::new(SinkTrigger::TurnStart)?;
    let mut actor = env.actor()?;
    let before = env.events()?.len();

    let cancelled = CancelToken::new();
    cancelled.cancel();
    let (sender, mut receiver) = mpsc::unbounded_channel();
    actor
        .handle_with_cancel(send_command("never starts"), Some(cancelled), sender, None)
        .await?;
    let ui = drain_ui(&mut receiver);
    assert!(
        ui.iter()
            .any(|event| matches!(event, UiEvent::StatusChanged(SessionStatus::Idle))),
        "pre-admission cancellation returns the UI to Idle"
    );
    assert_eq!(
        env.llm.calls(),
        0,
        "cancelled Send performs no provider call"
    );
    assert_eq!(
        env.events()?.len(),
        before,
        "a command cancelled before admission leaves no orphan events"
    );

    // Repeated Stop and a Stop queued after the cancelled Send must not cancel the next turn.
    assert!(actor.handle(SessionCommand::Stop).await?.is_empty());
    assert!(actor.handle(SessionCommand::Stop).await?.is_empty());

    let fresh = CancelToken::new();
    let (sender, mut receiver) = mpsc::unbounded_channel();
    actor
        .handle_with_cancel(send_command("runs now"), Some(fresh), sender, None)
        .await?;
    let ui = drain_ui(&mut receiver);
    assert!(
        ui.iter()
            .any(|event| matches!(event, UiEvent::StatusChanged(SessionStatus::Idle))),
        "the fresh turn settles back to Idle"
    );
    assert_eq!(
        env.llm.calls(),
        1,
        "the fresh turn makes exactly one request"
    );
    let events = env.events()?;
    assert_eq!(
        events
            .iter()
            .filter(|envelope| matches!(envelope.event, SessionEvent::TurnStart { .. }))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|envelope| matches!(envelope.event, SessionEvent::TurnEnd { .. }))
            .count(),
        1
    );
    assert!(events.iter().any(|envelope| matches!(
        envelope.event,
        SessionEvent::TurnEnd {
            reason: TurnEndReason::Complete,
            ..
        }
    )));
    env.assert_gap_free()?;
    actor.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancellation_during_message_preparation_is_not_admitted() -> TestResult<()> {
    let env = TestEnv::new(SinkTrigger::TurnStart)?;
    let actor = env.actor()?;
    let before = env.events()?.len();
    let (settings_sender, settings_receiver) = mpsc::unbounded_channel();
    settings_sender
        .send(env.config.clone())
        .map_err(|_error| std::io::Error::other("settings receiver is open"))?;
    let settings = Arc::new(Mutex::new(settings_receiver));
    env.resolver_gate.arm();
    let token = CancelToken::new();
    let (sender, mut receiver) = mpsc::unbounded_channel();
    let token_for_task = token.clone();
    let send = tokio::spawn(async move {
        let mut actor = actor;
        let result = actor
            .handle_with_cancel(
                send_command("cancelled while preparing"),
                Some(token_for_task),
                sender,
                Some(settings),
            )
            .await;
        (actor, result)
    });
    wait_entered(Arc::clone(&env.resolver_gate)).await;
    token.cancel();
    env.resolver_gate.release();
    let (mut actor, result) = send.await.expect("send task joins");
    result?;
    let ui = drain_ui(&mut receiver);
    assert!(
        ui.iter()
            .any(|event| matches!(event, UiEvent::StatusChanged(SessionStatus::Idle)))
    );
    assert_eq!(
        env.llm.calls(),
        0,
        "preparation cancellation performs no provider call"
    );
    let events = env.events()?;
    assert!(
        !events[before..].iter().any(|envelope| matches!(
            envelope.event,
            SessionEvent::TurnStart { .. }
                | SessionEvent::UserMessage { .. }
                | SessionEvent::TurnEnd { .. }
        )),
        "preparation cancellation leaves no orphan turn events"
    );
    actor.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancellation_after_token_installation_emits_one_terminal_event_and_reopens_cleanly()
-> TestResult<()> {
    let env = TestEnv::new(SinkTrigger::TurnStart)?;
    let actor = env.actor()?;
    let before = env.events()?.len();
    env.sink_gate.arm();
    let token = CancelToken::new();
    let (sender, mut receiver) = mpsc::unbounded_channel();
    let token_for_task = token.clone();
    let send = tokio::spawn(async move {
        let mut actor = actor;
        let result = actor
            .handle_with_cancel(
                send_command("cancelled at admission"),
                Some(token_for_task),
                sender,
                None,
            )
            .await;
        (actor, result)
    });
    wait_entered(Arc::clone(&env.sink_gate)).await;
    token.cancel();
    env.sink_gate.release();
    let (mut actor, result) = send.await.expect("send task joins");
    result?;
    let ui = drain_ui(&mut receiver);
    assert!(
        ui.iter()
            .any(|event| matches!(event, UiEvent::StatusChanged(SessionStatus::Idle)))
    );
    assert_eq!(
        env.llm.calls(),
        0,
        "cancellation after token installation wins before provider dispatch"
    );
    let events = env.events()?;
    let admitted = &events[before..];
    assert_eq!(
        admitted
            .iter()
            .filter(|envelope| matches!(envelope.event, SessionEvent::TurnStart { .. }))
            .count(),
        1
    );
    assert_eq!(
        admitted
            .iter()
            .filter(|envelope| matches!(envelope.event, SessionEvent::UserMessage { .. }))
            .count(),
        1
    );
    assert_eq!(
        admitted
            .iter()
            .filter(|envelope| matches!(envelope.event, SessionEvent::TurnEnd { .. }))
            .count(),
        1,
        "a logged turn has exactly one terminal event"
    );
    assert!(admitted.iter().any(|envelope| matches!(
        envelope.event,
        SessionEvent::TurnEnd {
            reason: TurnEndReason::Cancelled,
            ..
        }
    )));
    env.assert_gap_free()?;

    // The actor is not stranded: a follow-up Send starts a fresh turn normally.
    let fresh = CancelToken::new();
    let (sender, mut receiver) = mpsc::unbounded_channel();
    actor
        .handle_with_cancel(send_command("after cancel"), Some(fresh), sender, None)
        .await?;
    let ui = drain_ui(&mut receiver);
    assert!(
        ui.iter()
            .any(|event| matches!(event, UiEvent::StatusChanged(SessionStatus::Idle)))
    );
    assert_eq!(env.llm.calls(), 1);

    let events_pre = env.events()?;
    let origin: OriginIdentity = events_pre
        .iter()
        .find_map(|envelope| match &envelope.event {
            SessionEvent::RequestHeader { origin, .. } => Some(origin.clone()),
            _ => None,
        })
        .ok_or_else(|| std::io::Error::other("request header origin present"))?;
    let projected_pre = ProjectionEngine::derive_model_history(&events_pre, &origin, None);
    let ui_pre = ProjectionEngine::derive_ui_state(&events_pre);

    actor.close().await?;
    let calls_before_reopen = env.llm.calls();
    let mut reopened = env.actor()?;
    let events_post = env.events()?;
    assert_eq!(
        env.llm.calls(),
        calls_before_reopen,
        "reopen makes no provider call"
    );
    assert_eq!(
        events_post, events_pre,
        "reopen preserves every event without appending orphan state"
    );
    let projected_post = ProjectionEngine::derive_model_history(&events_post, &origin, None);
    assert_eq!(
        projected_post, projected_pre,
        "projected model history is identical after reopen"
    );
    assert_eq!(
        ProjectionEngine::derive_ui_state(&events_post),
        ui_pre,
        "UI projection parity holds after reopen"
    );
    env.assert_gap_free()?;
    reopened.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queued_send_stopped_before_dequeue_never_dispatches() -> TestResult<()> {
    let env = TestEnv::new(SinkTrigger::SessionRenamed)?;
    let actor = env.actor()?;
    let before = env.events()?.len();
    let actor = Arc::new(tokio::sync::Mutex::new(actor));

    // Hold the actor inside a synchronous append so the next Send is still queued.
    env.sink_gate.arm();
    let blocked_actor = Arc::clone(&actor);
    let rename = tokio::spawn(async move {
        let mut guard = blocked_actor.lock().await;
        guard
            .handle(SessionCommand::RenameSession {
                title: "blocked".to_owned(),
            })
            .await
    });
    wait_entered(Arc::clone(&env.sink_gate)).await;

    let queued_token = CancelToken::new();
    let cancelled_token = queued_token.clone();
    let queued_actor = Arc::clone(&actor);
    let (sender, mut receiver) = mpsc::unbounded_channel();
    let queued = tokio::spawn(async move {
        let mut guard = queued_actor.lock().await;
        guard
            .handle_with_cancel(
                send_command("queued before stop"),
                Some(cancelled_token),
                sender,
                None,
            )
            .await
    });
    // Wait until the queued Send is actually waiting on the actor lock.
    tokio::task::yield_now().await;
    queued_token.cancel();
    env.sink_gate.release();
    rename.await.expect("rename joins")?;
    queued.await.expect("queued send joins")?;
    let ui = drain_ui(&mut receiver);
    assert!(
        ui.iter()
            .any(|event| matches!(event, UiEvent::StatusChanged(SessionStatus::Idle)))
    );
    assert_eq!(
        env.llm.calls(),
        0,
        "a Send cancelled before dequeue makes no provider call"
    );
    let events = env.events()?;
    assert!(
        !events[before..].iter().any(|envelope| matches!(
            envelope.event,
            SessionEvent::TurnStart { .. } | SessionEvent::UserMessage { .. }
        )),
        "a command cancelled before admission leaves no turn events"
    );
    actor.lock().await.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_full_compaction_before_dispatch_reports_cancelled_without_events()
-> TestResult<()> {
    let env = TestEnv::new(SinkTrigger::TurnStart)?;
    let mut actor = env.actor()?;
    let before = env.events()?.len();
    let cancelled = CancelToken::new();
    cancelled.cancel();
    let (sender, mut receiver) = mpsc::unbounded_channel();
    actor
        .handle_with_cancel(
            SessionCommand::FullCompaction,
            Some(cancelled),
            sender,
            None,
        )
        .await?;
    let ui = drain_ui(&mut receiver);
    assert!(ui.iter().any(|event| matches!(
        event,
        UiEvent::CompactionProgress {
            status: CompactionStatus::Cancelled
        }
    )));
    assert!(
        ui.iter()
            .any(|event| matches!(event, UiEvent::StatusChanged(SessionStatus::Idle)))
    );
    assert_eq!(env.llm.calls(), 0);
    assert_eq!(env.events()?.len(), before);
    actor.close().await?;
    Ok(())
}
