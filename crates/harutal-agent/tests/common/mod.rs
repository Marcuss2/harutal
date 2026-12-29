//! Shared behavioral environment and crash barriers for M4 tests.

pub mod worker;

use std::collections::BTreeMap;
use std::error::Error;
use std::io;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use harutal_agent::protocol::{
    AgentError, SessionCommand, SessionCommandHandler, SourceReattachment, UiEvent,
    UserImageAttachment,
};
use harutal_agent::tools::pipeline::EventSink;
use harutal_agent::{SessionActor, SessionActorConfig, SessionEventSink, SessionResetSink};
use harutal_config::credentials::CredentialRef;
use harutal_config::schema::{ConfigV1, ModelConfig, ProviderConfig, ResponseState};
use harutal_config::xdg::XdgRoots;
use harutal_core::SecretString;
use harutal_core::events::{EventEnvelope, SessionEvent};
use harutal_core::ids::{ApiProtocol, ApprovalId, BaseUrl, ModelId, ProviderId, Seq, SessionId};
use harutal_core::llm::{ModelCapabilities, Provenance, ProviderError, Resolved};
use harutal_core::policy::ApprovalDecision;
use harutal_core::traits::CancelToken;
use harutal_core::traits::{CodeRuntime, LlmClient};
use harutal_llm::test_support::{CapturedRequest, MockOpenAiServer};
use harutal_llm::{HttpLlmClient, ProviderResolver, ResponseStateCache};
use harutal_runtime::{MontyRuntime, MontyRuntimeConfig};
use harutal_store::fs::SessionDir;
use harutal_store::jsonl::JsonlLog;
use serde_json::Value;
use tempfile::TempDir;

/// Result returned by behavioral harness helpers.
pub type HarnessResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

/// Options for one isolated behavioral environment.
#[derive(Debug, Clone)]
pub struct HarnessOptions {
    /// Wire protocol.
    pub protocol: ApiProtocol,
    /// Responses state mode.
    pub response_state: ResponseState,
    /// Whether the mock validates native wire history strictly.
    pub strict: bool,
    /// Transient retry count.
    pub max_retries: u32,
    /// Whether image input is enabled.
    pub image_input: bool,
    /// Exact model context window.
    pub context_window: NonZeroU64,
}

impl Default for HarnessOptions {
    fn default() -> Self {
        Self {
            protocol: ApiProtocol::Responses,
            response_state: ResponseState::Stateless,
            strict: true,
            max_retries: 0,
            image_input: true,
            context_window: NonZeroU64::new(1_000_000).unwrap_or(NonZeroU64::MIN),
        }
    }
}

/// Deterministic provider resolver used by the concrete HTTP client.
pub struct TestProviderResolver {
    capabilities: ModelCapabilities,
    max_retries: u32,
    timeout: Duration,
}

impl TestProviderResolver {
    fn new(options: &HarnessOptions) -> Self {
        let mut capabilities = ModelCapabilities::conservative_fallback();
        capabilities.image_input = Resolved::new(options.image_input, Provenance::User);
        capabilities.context_window = Resolved::new(options.context_window, Provenance::User);
        Self {
            capabilities,
            max_retries: options.max_retries,
            timeout: Duration::from_secs(5),
        }
    }
}

impl ProviderResolver for TestProviderResolver {
    fn credential(&self, _provider: &ProviderId) -> Result<SecretString, ProviderError> {
        Ok(SecretString::from("offline-test-secret"))
    }

    fn capabilities(&self, _provider: &ProviderId, _model: &ModelId) -> ModelCapabilities {
        self.capabilities.clone()
    }

    fn max_retries(&self, _provider: &ProviderId) -> u32 {
        self.max_retries
    }

    fn timeout(&self, _provider: &ProviderId) -> Duration {
        self.timeout
    }
}

/// Isolated XDG roots, workspace, strict provider, real runtime, and crash sink.
pub struct HarnessEnvironment {
    _temp: TempDir,
    /// Explicit XDG roots.
    pub xdg: XdgRoots,
    /// Temporary workspace.
    pub workspace: PathBuf,
    /// Session `UUIDv7`.
    pub session_id: SessionId,
    /// Session directory.
    pub session_dir: SessionDir,
    /// Typed actor settings.
    pub config: ConfigV1,
    /// Owned Monty worker path.
    pub worker_binary: PathBuf,
    /// Provider resolver.
    pub resolver: Arc<TestProviderResolver>,
    /// Concrete canonical LLM client.
    pub llm: Arc<HttpLlmClient>,
    /// Real persistent Monty runtime.
    pub runtime: Arc<MontyRuntime>,
    /// Crash-barrier event sink.
    pub sink: Arc<CrashEventSink>,
    /// Shared current-turn cancellation token.
    pub cancel: Arc<Mutex<CancelToken>>,
    /// Runtime reset notification sink.
    pub reset_sink: Arc<SessionResetSink>,
    server: MockOpenAiServer,
}

impl HarnessEnvironment {
    /// Builds an isolated environment without creating an actor.
    pub async fn new(options: HarnessOptions) -> HarnessResult<Self> {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace)?;
        let xdg = XdgRoots::for_home(temp.path())?;
        let session_id = SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1, 0));
        let session_dir = SessionDir::for_session(&xdg.sessions_dir(), &session_id);
        session_dir.ensure_layout()?;
        let server = MockOpenAiServer::start(options.strict).await?;
        let provider_id = ProviderId::try_new("mock")?;
        let model_id = ModelId::try_new("mock-model")?;
        let model = ModelConfig {
            image_input: Some(options.image_input),
            reasoning_replay: Some(harutal_core::llm::ReasoningReplayRequirement::None),
            ..ModelConfig::default()
        };
        let base_url = BaseUrl::parse(&server.base_url())?;
        let provider = ProviderConfig {
            display_name: "Offline Mock".to_owned(),
            base_url: base_url.clone(),
            api: options.protocol,
            response_state: options.response_state,
            credential: CredentialRef::parse("credential:offline")?,
            timeout_ms: 5_000,
            max_retries: options.max_retries,
            prompt_cache_key: false,
            models: BTreeMap::from([(model_id.clone(), model)]),
        };
        let mut config = ConfigV1::default();
        config.agent.provider = provider_id.clone();
        config.agent.model = Some(model_id.clone());
        config.providers.insert(provider_id.clone(), provider);
        config.validate()?;
        if options.response_state == ResponseState::Stateful {
            // Most explicit-stateful behavioral tests exercise continuation behavior, not the
            // preflight probe. Seed the positive detection so they keep their original request
            // counts; probe-specific tests remove this cache entry before starting the actor.
            ResponseStateCache::new(xdg.cache_dir()).record_stateful_supported(
                &provider_id,
                &model_id,
                &base_url,
                options.protocol,
            )?;
        }
        let worker_binary = worker::resolve_worker_binary()?;
        let mut tools = harutal_agent::tools::fs::descriptors();
        tools.push(harutal_agent::tools::shell::shell_descriptor());
        tools.extend(harutal_agent::tools::context_read::descriptors());
        if config.agent.subagents_enabled {
            tools.extend(harutal_agent::tools::agents::descriptors());
        }
        let cancel = Arc::new(Mutex::new(CancelToken::new()));
        let sink = Arc::new(CrashEventSink::new(JsonlLog::for_session(&session_dir)));
        let reset_sink = Arc::new(SessionResetSink::new(
            session_id,
            Arc::<CrashEventSink>::clone(&sink),
        ));
        let runtime = Arc::new(
            MontyRuntime::new(
                MontyRuntimeConfig::new(worker_binary.clone())
                    .with_tools(tools)
                    .with_reset_sink(Arc::<SessionResetSink>::clone(&reset_sink)),
            )
            .await?,
        );
        let resolver = Arc::new(TestProviderResolver::new(&options));
        let resolver_for_client: Arc<dyn ProviderResolver> =
            Arc::<TestProviderResolver>::clone(&resolver);
        let llm = Arc::new(HttpLlmClient::new(resolver_for_client, xdg.cache_dir()));
        Ok(Self {
            _temp: temp,
            xdg,
            workspace,
            session_id,
            session_dir,
            config,
            worker_binary,
            resolver,
            llm,
            runtime,
            sink,
            cancel,
            reset_sink,
            server,
        })
    }

    /// Returns the strict loopback provider.
    #[must_use]
    pub fn server(&self) -> &MockOpenAiServer {
        &self.server
    }

    /// Builds the actor configuration with all real dependencies injected.
    #[must_use]
    pub fn actor_config(&self) -> SessionActorConfig {
        let resolver: Arc<dyn ProviderResolver> =
            Arc::<TestProviderResolver>::clone(&self.resolver);
        let llm: Arc<dyn LlmClient> = Arc::<HttpLlmClient>::clone(&self.llm);
        let runtime: Arc<dyn CodeRuntime> = Arc::<MontyRuntime>::clone(&self.runtime);
        let clock: Arc<dyn harutal_agent::tools::pipeline::ProgramClockPause> =
            Arc::<MontyRuntime>::clone(&self.runtime);
        let sink: Arc<dyn EventSink> = Arc::<CrashEventSink>::clone(&self.sink);
        SessionActorConfig {
            session_id: self.session_id,
            workspace: self.workspace.clone(),
            xdg: self.xdg.clone(),
            config: self.config.clone(),
            worker_binary: self.worker_binary.clone(),
            resolver,
            llm,
            runtime,
            clock,
            sink,
            cancel: Arc::clone(&self.cancel),
            reset_sink: Arc::clone(&self.reset_sink),
        }
    }

    /// Wraps a Wave 1 actor with GUI-equivalent command helpers.
    #[must_use]
    pub fn into_actor_harness<A: SessionCommandHandler>(self, actor: A) -> ActorHarness<A> {
        ActorHarness {
            environment: self,
            actor: tokio::sync::Mutex::new(actor),
        }
    }
}

/// Behavioral driver owning an actor and its isolated environment.
pub struct ActorHarness<A: SessionCommandHandler> {
    environment: HarnessEnvironment,
    actor: tokio::sync::Mutex<A>,
}

impl<A: SessionCommandHandler> ActorHarness<A> {
    /// Returns the environment for scripting provider responses and inspecting paths.
    #[must_use]
    pub fn environment(&self) -> &HarnessEnvironment {
        &self.environment
    }

    /// Returns the strict provider.
    #[must_use]
    pub fn server(&self) -> &MockOpenAiServer {
        self.environment.server()
    }

    /// Returns the test crash barrier.
    #[must_use]
    pub fn crash_barrier(&self) -> Arc<CrashBarrier> {
        self.environment.sink.barrier()
    }

    /// Sends a user message through the GUI-equivalent command seam.
    pub async fn send_message(
        &self,
        text: impl Into<String>,
        images: Vec<UserImageAttachment>,
    ) -> Result<Vec<UiEvent>, AgentError> {
        self.actor
            .lock()
            .await
            .handle(SessionCommand::SendMessage {
                text: text.into(),
                images,
            })
            .await
    }

    /// Sends a user message with explicit source reattachments through the command seam.
    pub async fn send_message_with_sources(
        &self,
        text: impl Into<String>,
        images: Vec<UserImageAttachment>,
        reattachments: Vec<SourceReattachment>,
    ) -> Result<Vec<UiEvent>, AgentError> {
        self.actor
            .lock()
            .await
            .handle(SessionCommand::SendMessageWithSources {
                text: text.into(),
                images,
                reattachments,
            })
            .await
    }

    /// Sends Stop through the GUI-equivalent command seam.
    pub async fn stop(&self) -> Result<Vec<UiEvent>, AgentError> {
        self.environment
            .cancel
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .cancel();
        tokio::task::yield_now().await;
        Ok(Vec::new())
    }

    /// Decides one approval through the GUI-equivalent command seam.
    pub async fn decide_approval(
        &self,
        approval_id: ApprovalId,
        decision: ApprovalDecision,
    ) -> Result<Vec<UiEvent>, AgentError> {
        self.actor
            .lock()
            .await
            .handle(SessionCommand::DecideApproval {
                approval_id,
                decision,
            })
            .await
    }

    /// Runs GUI Full compaction through the command seam.
    ///
    /// The first command starts the operation and returns with `Compacting`; the second drives
    /// it to completion and returns its events.
    pub async fn full_compaction(&self) -> Result<Vec<UiEvent>, AgentError> {
        let mut actor = self.actor.lock().await;
        let mut events = actor.handle(SessionCommand::FullCompaction).await?;
        events.extend(actor.handle(SessionCommand::FullCompaction).await?);
        Ok(events)
    }

    /// Sends Stop through the GUI-equivalent command seam.
    ///
    /// The shared token is cancelled first so a concurrent driver holding the actor lock still
    /// observes Stop promptly; the command then settles whatever active operation remains.
    pub async fn stop_command(&self) -> Result<Vec<UiEvent>, AgentError> {
        self.environment
            .cancel
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .cancel();
        self.actor.lock().await.handle(SessionCommand::Stop).await
    }

    /// Updates settings through the command seam.
    pub async fn update_settings(&self, config: ConfigV1) -> Result<Vec<UiEvent>, AgentError> {
        self.actor
            .lock()
            .await
            .handle(SessionCommand::UpdateSettings(Box::new(config)))
            .await
    }

    /// Closes the actor and real runtime.
    pub async fn close(&self) -> Result<(), AgentError> {
        self.actor.lock().await.close().await?;
        self.environment.runtime.close().await;
        Ok(())
    }

    /// Reads and validates the real `events.jsonl` prefix.
    pub fn events(&self) -> HarnessResult<Vec<EventEnvelope>> {
        Ok(JsonlLog::for_session(&self.environment.session_dir)
            .read_valid_prefix()?
            .events)
    }

    /// Asserts that event sequence numbers are exactly 0-based and gap-free.
    pub fn assert_gap_free(&self) -> HarnessResult<()> {
        for (index, event) in self.events()?.iter().enumerate() {
            if event.seq.0 != index as u64 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("sequence gap at {index}: {}", event.seq.0),
                )
                .into());
            }
        }
        Ok(())
    }

    /// Returns captured provider requests with redacted headers.
    #[must_use]
    pub fn captured_requests(&self) -> Vec<CapturedRequest> {
        self.server().captured_requests()
    }

    /// Parses captured provider request bodies as JSON.
    pub fn request_json(&self) -> HarnessResult<Vec<Value>> {
        Ok(self
            .captured_requests()
            .iter()
            .map(CapturedRequest::json)
            .collect::<Result<_, _>>()?)
    }
}

impl ActorHarness<SessionActor> {
    /// Closes the current actor and reopens a fresh actor over the same session environment.
    pub async fn reopen(&self) -> HarnessResult<()> {
        let mut actor = self.actor.lock().await;
        actor.close().await?;
        *actor = SessionActor::new(self.environment.actor_config())?;
        Ok(())
    }
}

/// Deterministic crash windows used by the test-only sink barrier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashWindow {
    /// After an assistant message is durable.
    AfterAssistantCommit,
    /// After any outer tool result is durable.
    AfterOuterResult,
    /// After a compaction start is durable.
    AfterCompactionStart,
    /// After a compaction summary is durable.
    AfterCompactionSummary,
    /// Before a block completion is appended.
    BeforeBlockCompleted,
    /// Before a turn end is appended.
    BeforeTurnEnd,
}

#[derive(Debug, Default)]
struct CrashState {
    window: Option<CrashWindow>,
    armed: bool,
    released: bool,
}

/// One-shot controllable crash barrier; no production fault hooks are used.
#[derive(Debug, Default)]
pub struct CrashBarrier {
    state: Mutex<CrashState>,
    wake: Condvar,
}

impl CrashBarrier {
    /// Arms one crash window.
    pub fn arm(&self, window: CrashWindow) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.window = Some(window);
        state.armed = false;
        state.released = false;
    }

    /// Waits until the sink reaches the armed window.
    pub fn wait_armed(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while !state.armed {
            state = self
                .wake
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    /// Releases the sink from the crash window.
    pub fn release(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.released = true;
        self.wake.notify_all();
    }

    fn current(&self) -> Option<CrashWindow> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .window
    }

    fn block(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.window = None;
        state.armed = true;
        self.wake.notify_all();
        while !state.released {
            state = self
                .wake
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

/// Test-only event sink that pauses at deterministic crash windows.
pub struct CrashEventSink {
    inner: SessionEventSink,
    barrier: Arc<CrashBarrier>,
}

impl CrashEventSink {
    /// Creates a crash sink over the real lazy JSONL writer.
    #[must_use]
    pub fn new(log: JsonlLog) -> Self {
        Self {
            inner: SessionEventSink::new(log),
            barrier: Arc::new(CrashBarrier::default()),
        }
    }

    /// Returns the shared crash barrier.
    #[must_use]
    pub fn barrier(&self) -> Arc<CrashBarrier> {
        Arc::clone(&self.barrier)
    }
}

impl EventSink for CrashEventSink {
    fn append_batch(
        &self,
        events: &[SessionEvent],
    ) -> Result<Vec<Seq>, harutal_core::error::ToolError> {
        let Some(window) = self.barrier.current() else {
            return self.inner.append_batch(events);
        };
        if !events.iter().any(|event| matches_window(window, event)) {
            return self.inner.append_batch(events);
        }
        let before = matches!(
            window,
            CrashWindow::BeforeBlockCompleted | CrashWindow::BeforeTurnEnd
        );
        if before {
            self.barrier.block();
        }
        let result = self.inner.append_batch(events);
        if result.is_ok() && !before {
            self.barrier.block();
        }
        result
    }
}

fn matches_window(window: CrashWindow, event: &SessionEvent) -> bool {
    match window {
        CrashWindow::AfterAssistantCommit => matches!(event, SessionEvent::AssistantMessage { .. }),
        CrashWindow::AfterOuterResult => matches!(event, SessionEvent::ToolResult { .. }),
        CrashWindow::AfterCompactionStart => matches!(event, SessionEvent::CompactionStart { .. }),
        CrashWindow::AfterCompactionSummary => {
            matches!(event, SessionEvent::CompactionSummary { .. })
        }
        CrashWindow::BeforeBlockCompleted => matches!(event, SessionEvent::BlockCompleted { .. }),
        CrashWindow::BeforeTurnEnd => matches!(event, SessionEvent::TurnEnd { .. }),
    }
}
