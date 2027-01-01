//! Serialized turn/step lifecycle, Stop settlement, reminders, and complete compaction.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use harutal_config::schema::{ConfigV1, ProviderConfig, ResponseState};
use harutal_core::compaction::CompactionPolicy;
use harutal_core::content::{
    AssistantPart, OriginIdentity, ProgramValue, ProviderItem, UserContentPart,
};
use harutal_core::error::{
    CompactionError, DiagnosticError, DiagnosticWarning, ProviderItemDropDetail, SessionDiagnostic,
    ToolError, provider_items_dropped_text,
};
use harutal_core::events::{
    ChainResetReason, CompactionStatus, CompactionTrigger, EventEnvelope, OutputStream,
    ProgramOutcome, SessionEvent, ToolCallPayload, ToolOutcome, ToolResultPayload, TurnEndReason,
};
use harutal_core::ids::{
    ApiProtocol, BaseUrl, BlockId, CallId, ChainId, ModelId, PromptCacheKey, ProviderId, RequestId,
    ResponseId, Seq, SessionId, Sha256Digest, StepId, ToolName, TurnId,
};
use harutal_core::llm::{
    FinishReason, GenerateRequest, HistoryItem, ProviderError, ProviderErrorKind, RequestProtocol,
    ResponsesRequestState, StreamEvent, UsageStats, WireToolMode,
};
use harutal_core::memory::{
    MemoryCapture, MemoryRunInput, MemorySessionCommit, MemorySessionRejected, MemoryState,
};
use harutal_core::tools::{HostToolCall, RunCodeArgs, RunFailureKind, RunOutcome, RunSpec};
use harutal_core::traits::{
    AttemptObserver, BlobReader, CancelToken, CodeRuntime, LlmClient, ProgramOutputSink,
};
use harutal_llm::{ProviderResolver, ResponseStateCache};
use harutal_store::blobs::BlobStore;
use harutal_store::fs::StoreError;
use harutal_store::jsonl::{JsonlLog, LogCursor};
use harutal_store::lock::SessionLock;
use harutal_store::projection::{
    ProjectedHistory, ProjectionEngine, ProviderItemDrop, compute_block_chars,
};

use crate::compaction::complete::{CompleteCompactionConfig, CompleteCompactionDriver};
use crate::compaction::pending::rebase_taken;
use crate::compaction::reminders::{
    AfterStepContext, ReminderDecision, ReminderState, StepCompactionOutcome, evaluate_after_step,
};
use crate::memory::{
    MemoryCommitDecision, MemoryReminderState, append_notice, decide_commit, failed_program_notice,
    failed_program_notice_for_code, redaction_notice, rejection_notice,
};
use crate::notices::{
    PermissionNoticeState, TurnNoticeInputs, TurnNoticePipeline, TurnNoticeStates,
};
use crate::prompt::PromptManager;
use crate::protocol::{AgentError, StreamChannel, UiEvent};
use crate::redact::{SharedRedactor, redact_ui_event};
use crate::swarm::{SharedEndpoint, format_inbound_batch};
use crate::tools::pipeline::{EventSink, StepContext, ToolPipeline};

/// Maximum bytes retained in a logged outer `run_code` tool result.
const MAX_LOGGED_TOOL_RESULT_BYTES: usize = 1024 * 1024;
/// Maximum bytes of one live `program/output` chunk event.
const MAX_PROGRAM_OUTPUT_CHUNK_BYTES: usize = 64 * 1024;
/// Maximum Unicode characters kept in a block one-line preview.
const PREVIEW_CHARS: usize = 120;
/// Syntactically valid, nonexistent `previous_response_id` sent by the stateful preflight probe.
const STATEFUL_PROBE_PREVIOUS_RESPONSE_ID: &str =
    "resp_harutal_stateful_probe_00000000000000000000000000000000";
/// Minimal instruction sent by the stateful preflight probe.
const STATEFUL_PROBE_SYSTEM: &str = "Reply with one period.";
/// Minimal user input sent by the stateful preflight probe.
const STATEFUL_PROBE_INPUT: &str = "ping";

/// Shared per-session runtime snapshot rebuilt by settings changes.
pub(crate) struct SessionRuntime {
    pub(crate) pipeline: Arc<ToolPipeline>,
    pub(crate) prompt: Arc<Mutex<PromptManager>>,
    pub(crate) settings: ConfigV1,
    pub(crate) blobs: Arc<BlobStore>,
    pub(crate) warnings: Vec<DiagnosticWarning>,
    pub(crate) redactor: SharedRedactor,
    pub(crate) state_cache: Arc<ResponseStateCache>,
}

/// Cached view of the session log that reads only the events appended since the last call.
///
/// Every step asks for the full event list several times (system-message check, projection,
/// request history, after-step decision, block completion). Re-reading and re-parsing the whole
/// `events.jsonl` at each of those sites is quadratic in the session length, so the cache keeps
/// the parsed events and continues from a [`LogCursor`] instead.
#[derive(Debug)]
pub(crate) struct EventCache {
    inner: Mutex<EventCacheState>,
}

#[derive(Debug)]
struct EventCacheState {
    cursor: Option<LogCursor>,
    events: Arc<Vec<EventEnvelope>>,
}

impl EventCache {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(EventCacheState {
                cursor: None,
                events: Arc::new(Vec::new()),
            }),
        }
    }

    /// Returns every event currently in `log`, reading only what was appended since the last call.
    ///
    /// A cursor that no longer describes the file, or a log whose tail is truncated, falls back to
    /// a full strict read so callers see exactly the errors a direct
    /// [`JsonlLog::read_valid_prefix`] would return.
    pub(crate) fn events(&self, log: &JsonlLog) -> Result<Arc<Vec<EventEnvelope>>, StoreError> {
        let mut state = lock(&self.inner);
        if let Some(mut cursor) = state.cursor
            && let Ok(suffix) = log.read_suffix(cursor)
            && suffix.trailing.is_none()
        {
            if !suffix.events.is_empty() {
                cursor.advance(&suffix);
                state.cursor = Some(cursor);
                Arc::make_mut(&mut state.events).extend(suffix.events);
            }
            return Ok(Arc::clone(&state.events));
        }
        let prefix = log.read_active_prefix()?;
        state.cursor = Some(LogCursor::after_prefix(&prefix));
        state.events = Arc::new(prefix.events);
        Ok(Arc::clone(&state.events))
    }
}

/// Shared state one turn future owns while it runs steps.
pub(crate) struct TurnContext {
    pub(crate) session_id: SessionId,
    pub(crate) workspace: PathBuf,
    pub(crate) turn_id: TurnId,
    pub(crate) log: JsonlLog,
    pub(crate) log_events: EventCache,
    pub(crate) sink: Arc<dyn EventSink>,
    pub(crate) events: Arc<Mutex<Vec<UiEvent>>>,
    pub(crate) session: Arc<Mutex<SessionRuntime>>,
    pub(crate) redactor: SharedRedactor,
    pub(crate) code_runtime: Arc<dyn CodeRuntime>,
    pub(crate) llm: Arc<dyn LlmClient>,
    pub(crate) resolver: Arc<dyn ProviderResolver>,
    pub(crate) reminders: Arc<Mutex<ReminderState>>,
    pub(crate) memory_reminders: Arc<Mutex<MemoryReminderState>>,
    pub(crate) permission_notices: Arc<Mutex<PermissionNoticeState>>,
    pub(crate) diagnosed_provider_drops: Arc<Mutex<BTreeSet<Seq>>>,
    pub(crate) warning_watchdog: Arc<Mutex<WarningWatchdog>>,
    pub(crate) _writer_lock: Arc<SessionLock>,
    pub(crate) cancel: CancelToken,
    pub(crate) subagent_context: Option<serde_json::Value>,
    pub(crate) endpoint: SharedEndpoint,
}

impl TurnContext {
    /// Returns every event currently in the session log, reading only appended events.
    fn events(&self) -> Result<Arc<Vec<EventEnvelope>>, AgentError> {
        Ok(self.log_events.events(&self.log)?)
    }
}

/// Locks a mutex, recovering the guard after a panic in a previous holder.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Pushes one UI event into the active command event buffer.
pub(crate) fn push_ui(buffer: &Arc<Mutex<Vec<UiEvent>>>, event: UiEvent) {
    lock(buffer).push(event);
}

/// Emits durable events through the injected sink and provisional UI events to the buffer.
#[derive(Clone)]
pub(crate) struct UiEmitter {
    sink: Arc<dyn EventSink>,
    events: Arc<Mutex<Vec<UiEvent>>>,
    redactor: SharedRedactor,
}

impl UiEmitter {
    pub(crate) fn new(
        sink: Arc<dyn EventSink>,
        events: Arc<Mutex<Vec<UiEvent>>>,
        redactor: SharedRedactor,
    ) -> Self {
        Self {
            sink,
            events,
            redactor,
        }
    }

    pub(crate) fn append(&self, events: &[SessionEvent]) -> Result<Vec<Seq>, AgentError> {
        self.sink.append_batch(events).map_err(AgentError::from)
    }

    pub(crate) fn emit(&self, event: UiEvent) {
        push_ui(&self.events, redact_ui_event(&self.redactor, event));
    }

    /// Returns the shared redactor used for provisional UI events.
    pub(crate) fn redactor(&self) -> &SharedRedactor {
        &self.redactor
    }
}

/// Buffers streamed deltas so a secret split across chunks is redacted before display.
struct StreamRedactor {
    shared: SharedRedactor,
    pending: String,
}

impl StreamRedactor {
    fn new(shared: SharedRedactor) -> Self {
        Self {
            shared,
            pending: String::new(),
        }
    }

    fn push(&mut self, delta: &str) -> String {
        self.pending.push_str(delta);
        let guard = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let held = guard.partial_match_suffix_len(&self.pending);
        let cut = self.pending.len() - held;
        if cut == 0 {
            return String::new();
        }
        let ready = self.pending[..cut].to_owned();
        self.pending.drain(..cut);
        guard.redact(&ready)
    }

    fn flush(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let pending = std::mem::take(&mut self.pending);
        let guard = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.redact(&pending)
    }
}

/// Streams redacted, bounded `program/output` events to the durable log and live UI.
///
/// Each stream keeps a streaming redactor so a secret split across print fragments is never
/// emitted even transiently. Output chunks are bounded per event and the runtime already limits
/// total program output; `finish` flushes held-back suffixes before `program/end` is appended and
/// ignores any late callback after settlement.
struct ProgramOutputRecorder {
    emitter: UiEmitter,
    call_id: CallId,
    state: Mutex<ProgramOutputState>,
}

struct ProgramOutputState {
    stdout: StreamRedactor,
    stderr: StreamRedactor,
    error: Option<AgentError>,
    finished: bool,
}

impl ProgramOutputRecorder {
    fn new(emitter: UiEmitter, call_id: CallId) -> Self {
        let shared = Arc::clone(emitter.redactor());
        Self {
            emitter,
            call_id,
            state: Mutex::new(ProgramOutputState {
                stdout: StreamRedactor::new(Arc::clone(&shared)),
                stderr: StreamRedactor::new(shared),
                error: None,
                finished: false,
            }),
        }
    }

    fn append_chunk(&self, state: &mut ProgramOutputState, stream: OutputStream, text: &str) {
        if text.is_empty() {
            return;
        }
        for chunk in program_output_chunks(text) {
            let event = SessionEvent::ProgramOutput {
                call_id: self.call_id.clone(),
                stream,
                text: chunk.to_owned(),
            };
            if let Err(error) = self.emitter.append(&[event]) {
                state.error = Some(error);
                return;
            }
        }
    }

    fn finish(&self) -> Result<(), AgentError> {
        let mut state = lock(&self.state);
        if state.finished || state.error.is_some() {
            state.finished = true;
            return take_output_error(&mut state);
        }
        state.finished = true;
        let stdout = state.stdout.flush();
        self.append_chunk(&mut state, OutputStream::Stdout, &stdout);
        if state.error.is_some() {
            return take_output_error(&mut state);
        }
        let stderr = state.stderr.flush();
        self.append_chunk(&mut state, OutputStream::Stderr, &stderr);
        if state.error.is_some() {
            return take_output_error(&mut state);
        }
        Ok(())
    }
}

fn take_output_error(state: &mut ProgramOutputState) -> Result<(), AgentError> {
    match state.error.take() {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

impl ProgramOutputSink for ProgramOutputRecorder {
    fn program_output(&self, stream: OutputStream, text: &str) {
        let mut state = lock(&self.state);
        if state.finished || state.error.is_some() {
            return;
        }
        let ready = match stream {
            OutputStream::Stdout => state.stdout.push(text),
            OutputStream::Stderr => state.stderr.push(text),
        };
        if !ready.is_empty() {
            self.append_chunk(&mut state, stream, &ready);
        }
    }
}

fn program_output_chunks(mut text: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if text.is_empty() {
            return None;
        }
        if text.len() <= MAX_PROGRAM_OUTPUT_CHUNK_BYTES {
            let chunk = text;
            text = "";
            return Some(chunk);
        }
        let mut end = MAX_PROGRAM_OUTPUT_CHUNK_BYTES;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        if end == 0 {
            end = text
                .chars()
                .next()
                .map_or(text.len(), char::len_utf8)
                .min(text.len());
        }
        let (chunk, rest) = text.split_at(end);
        text = rest;
        Some(chunk)
    })
}

static ID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Generates a `UUIDv7` 128-bit value without requiring a direct `uuid` dependency.
fn next_uuid_v7_bits() -> u128 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let millis = u64::try_from(now.as_millis()).unwrap_or(u64::MAX);
    let counter = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = u64::from(now.subsec_nanos());
    let pid = u64::from(std::process::id());
    let rand_a = (counter ^ pid) & 0x0fff;
    let seed =
        millis ^ nanos.rotate_left(17) ^ (pid << 32) ^ counter.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mut state = seed;
    let mut next = || {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut value = state;
        value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        value ^ (value >> 31)
    };
    let rand_b = next() & ((1u64 << 62) - 1);
    let mut bytes = [0u8; 16];
    bytes[..6].copy_from_slice(&millis.to_be_bytes()[2..8]);
    bytes[6] = 0x70 | (((rand_a >> 8) as u8) & 0x0f);
    bytes[7] = (rand_a & 0xff) as u8;
    let rand_b_bytes = rand_b.to_be_bytes();
    bytes[8] = 0x80 | (rand_b_bytes[0] & 0x3f);
    bytes[9..].copy_from_slice(&rand_b_bytes[1..]);
    u128::from_be_bytes(bytes)
}

pub(crate) fn next_turn_id() -> TurnId {
    TurnId::from_u128(next_uuid_v7_bits())
}

fn next_step_id() -> StepId {
    StepId::from_u128(next_uuid_v7_bits())
}

fn next_request_id() -> RequestId {
    RequestId::from_u128(next_uuid_v7_bits())
}

fn next_chain_id() -> ChainId {
    ChainId::from_u128(next_uuid_v7_bits())
}

/// Returns the prompt-cache routing key for one provider, when the provider opts in.
///
/// The key is the session id, so every request in one conversation shares it while separate
/// sessions never collide (ADR 0033).
pub(crate) fn provider_prompt_cache_key(
    provider: &ProviderConfig,
    session_id: SessionId,
) -> Option<PromptCacheKey> {
    if provider.prompt_cache_key {
        PromptCacheKey::try_new(session_id.to_string()).ok()
    } else {
        None
    }
}

/// Returns the request protocol for one provider.
///
/// `stateless` forces stateless Responses; it is set when `response_state = "autodetect"` has
/// either already detected that the provider rejects chain continuation or has just detected it
/// in this turn.
fn resolve_base_protocol(provider: &ProviderConfig, stateless: bool) -> RequestProtocol {
    if stateless {
        return RequestProtocol::Responses {
            state: ResponsesRequestState::Stateless,
        };
    }
    provider.request_protocol()
}

/// Counts logged chain-expiry recoveries in one session.
///
/// The current recovery is already logged when this is called, so `>= 2` means the provider has
/// now failed to continue a stored response twice.
fn expiry_recoveries(events: &[EventEnvelope]) -> u32 {
    events
        .iter()
        .filter(|envelope| {
            matches!(
                &envelope.event,
                SessionEvent::ResponseChainReset {
                    reason: ChainResetReason::ExpiryRecovery,
                    ..
                }
            )
        })
        .count()
        .try_into()
        .unwrap_or(u32::MAX)
}

/// Returns whether any stored response was continued successfully in this session.
///
/// A successful continuation appends another `response/chain` event for the same chain id, so a
/// repeated chain id is the durable evidence that the provider really keeps stored responses.
fn chain_ever_continued(events: &[EventEnvelope]) -> bool {
    let mut seen: BTreeSet<ChainId> = BTreeSet::new();
    for envelope in events {
        if let SessionEvent::ResponseChain { chain_id, .. } = &envelope.event
            && !seen.insert(*chain_id)
        {
            return true;
        }
    }
    false
}

/// Returns whether a request protocol keeps provider-side Responses state.
fn is_stateful(protocol: &RequestProtocol) -> bool {
    matches!(
        protocol,
        RequestProtocol::Responses {
            state: ResponsesRequestState::Stateful { .. }
        }
    )
}

/// Why autodetect resolved a provider to stateless Responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetectionCause {
    /// Two expiry recoveries with no successful continuation.
    Expiry,
    /// The provider explicitly rejected `store`/`previous_response_id`.
    ExplicitUnsupported,
    /// The preflight probe was accepted, so the provider ignores `previous_response_id`.
    ProbeIgnored,
}

/// Outcome of one stateful preflight probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatefulProbeOutcome {
    /// The provider completed or streamed a response despite the nonexistent previous id.
    Ignored,
    /// The provider rejected the nonexistent previous id as unknown/expired, proving it checks it.
    Validated,
    /// The provider explicitly rejected stateful Responses parameters as unsupported.
    Unsupported,
    /// The probe failed for another reason, such as auth, rate limit, or a network error.
    Inconclusive,
    /// Stop cancelled the probe.
    Cancelled,
}

/// Sends a minimal stateful continuation with a nonexistent previous id to see how the provider
/// reacts.
///
/// A provider that validates `previous_response_id` rejects the probe as unknown/expired. A
/// provider that silently ignores the parameter returns a normal stream event. The probe is not
/// logged as a session request and never appends usage or attempt events.
async fn probe_stateful_support(
    ctx: &TurnContext,
    origin: &OriginIdentity,
    blobs: &Arc<BlobStore>,
) -> StatefulProbeOutcome {
    let Ok(previous_response_id) =
        ResponseId::try_new(STATEFUL_PROBE_PREVIOUS_RESPONSE_ID.to_owned())
    else {
        return StatefulProbeOutcome::Inconclusive;
    };
    let request = GenerateRequest {
        origin: origin.clone(),
        protocol: RequestProtocol::Responses {
            state: ResponsesRequestState::Stateful {
                previous_response_id: Some(previous_response_id),
            },
        },
        system: STATEFUL_PROBE_SYSTEM.to_owned(),
        history: vec![HistoryItem::User {
            content: vec![UserContentPart::Text {
                text: STATEFUL_PROBE_INPUT.to_owned(),
            }],
        }],
        tool_mode: WireToolMode::None,
        reasoning: None,
        output_limit: NonZeroU64::MIN,
        prompt_cache_key: None,
        session_id: Some(ctx.session_id),
    };
    let mut stream = ctx.llm.stream(request, blobs.as_ref(), ctx.cancel.clone());
    if ctx.cancel.is_cancelled() {
        return StatefulProbeOutcome::Cancelled;
    }
    let next = {
        let cancelled_future = ctx.cancel.cancelled();
        tokio::pin!(cancelled_future);
        tokio::select! {
            biased;
            () = &mut cancelled_future => None,
            event = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)) => event,
        }
    };
    if ctx.cancel.is_cancelled() {
        return StatefulProbeOutcome::Cancelled;
    }
    match next {
        None => StatefulProbeOutcome::Inconclusive,
        Some(StreamEvent::Failed(error)) => match error.kind {
            ProviderErrorKind::ExpiredPreviousResponseId => StatefulProbeOutcome::Validated,
            ProviderErrorKind::StatefulUnsupported => StatefulProbeOutcome::Unsupported,
            ProviderErrorKind::Cancelled => StatefulProbeOutcome::Cancelled,
            _ => StatefulProbeOutcome::Inconclusive,
        },
        Some(_) => StatefulProbeOutcome::Ignored,
    }
}

/// Persists one confirmed autodetect downgrade and records a durable runtime warning.
///
/// This runs only after a provider has failed two continuations without ever continuing one, so a
/// provider that keeps stored responses but evicts old ones is not downgraded permanently. A
/// failed cache write is non-fatal: the running session already uses stateless Responses and only
/// the next session would pay one extra detection.
fn record_response_state_detection(
    emitter: &UiEmitter,
    state_cache: &ResponseStateCache,
    provider_id: &ProviderId,
    model_id: &ModelId,
    provider: &ProviderConfig,
    cause: DetectionCause,
) -> Result<(), AgentError> {
    if let Err(error) = state_cache.record_stateful_unsupported(
        provider_id,
        model_id,
        &provider.base_url,
        provider.api,
    ) {
        let message = format!(
            "could not cache the detected Responses state for provider `{}`: {error}",
            provider_id.as_ref()
        );
        emitter.append(&[SessionEvent::Diagnostic(SessionDiagnostic::Warning(
            DiagnosticWarning::RuntimeNotice {
                message: message.clone(),
            },
        ))])?;
        emitter.emit(UiEvent::Warning(message));
    }
    let cache_hint = if provider.prompt_cache_key {
        String::new()
    } else {
        format!(
            " Stateless requests resend the full history, so enabling `providers.{}.prompt_cache_key` lets the provider serve the stable prefix from its prompt cache.",
            provider_id.as_ref()
        )
    };
    let reason = match cause {
        DetectionCause::Expiry => {
            "repeatedly failed stateful Responses continuation (`previous_response_id`)"
        }
        DetectionCause::ExplicitUnsupported => {
            "explicitly rejected stateful Responses parameters (`previous_response_id`/`store`)"
        }
        DetectionCause::ProbeIgnored => {
            "ignored a stateful preflight probe with an invalid `previous_response_id`"
        }
    };
    let message = format!(
        "Response state autodetect: provider `{}` {reason}, so this session now uses stateless Responses and the detection is remembered for the provider.{cache_hint}",
        provider_id.as_ref()
    );
    emitter.append(&[SessionEvent::Diagnostic(SessionDiagnostic::Warning(
        DiagnosticWarning::RuntimeNotice {
            message: message.clone(),
        },
    ))])?;
    emitter.emit(UiEvent::Warning(message));
    Ok(())
}

/// Logs a chain reset when a probe resolves the session away from an existing stateful chain.
fn reset_existing_chain_for_probe(
    emitter: &UiEmitter,
    ctx: &TurnContext,
    origin: &OriginIdentity,
    reason: ChainResetReason,
) -> Result<(), AgentError> {
    let events = ctx.events()?;
    let current = ProjectionEngine::derive_model_history(&events, origin, Some(ctx.turn_id));
    if let Some(tip) = current.chain_tip.as_ref() {
        emitter.append(&[SessionEvent::ResponseChainReset {
            reason,
            previous_response_id: Some(tip.response_id.clone()),
        }])?;
    }
    Ok(())
}

/// Ends the turn when an explicit stateful preflight probe proves the provider cannot continue a
/// chain.
fn fail_stateful_probe(
    emitter: &UiEmitter,
    ctx: &TurnContext,
    provider_id: &ProviderId,
    reason: &str,
) -> Result<(), AgentError> {
    let message = format!(
        "provider `{}` {reason} in the stateful preflight probe; explicit response_state = \"stateful\" cannot continue safely. Set response_state to \"stateless\" or \"autodetect\" in Settings.",
        provider_id.as_ref()
    );
    emitter.emit(UiEvent::Error(message.clone()));
    emitter.append(&[SessionEvent::Diagnostic(SessionDiagnostic::Error(
        DiagnosticError::Runtime { message },
    ))])?;
    emitter.append(&[SessionEvent::TurnEnd {
        turn_id: ctx.turn_id,
        reason: TurnEndReason::Error,
    }])?;
    Ok(())
}

/// Per-step policy and capability snapshot shared by request and compaction decisions.
#[derive(Clone)]
struct StepConfig {
    origin: OriginIdentity,
    policy: CompactionPolicy,
    context_window: u64,
    effective_input_tokens: u64,
    stateful: bool,
    output_limit: NonZeroU64,
    max_output_tokens: NonZeroU64,
    blobs: Arc<BlobStore>,
    prompt_cache_key: Option<PromptCacheKey>,
}

struct CompletedAttempt {
    finish_reason: FinishReason,
    response_id: Option<ResponseId>,
    text: String,
    reasoning_text: String,
    tool_calls: Vec<(CallId, RunCodeArgs)>,
    provider_items: Vec<ProviderItem>,
    usage: Option<UsageStats>,
}

enum AttemptOutcome {
    Completed(CompletedAttempt),
    Cancelled,
    Incomplete(String),
    Failed(ProviderError),
}

/// Observer that records durable provider attempts and live-only transient retry status.
///
/// Transient retries are low-information warnings: they are emitted as live [`UiEvent`]s so the
/// UI can show the wait, but they are never appended to the session log. Only the final
/// `request/failed` entry is recorded once the retry budget is exhausted.
struct ActorAttemptObserver {
    sink: Arc<dyn EventSink>,
    emitter: UiEmitter,
    request_id: RequestId,
    current: Mutex<NonZeroU32>,
    error: Mutex<Option<ToolError>>,
}

impl ActorAttemptObserver {
    fn new(sink: Arc<dyn EventSink>, emitter: UiEmitter, request_id: RequestId) -> Self {
        Self {
            sink,
            emitter,
            request_id,
            current: Mutex::new(NonZeroU32::MIN),
            error: Mutex::new(None),
        }
    }

    fn take_error(&self) -> Option<ToolError> {
        lock(&self.error).take()
    }

    fn record(&self, event: SessionEvent) {
        if let Err(error) = self.sink.append_batch(&[event]) {
            let mut slot = lock(&self.error);
            if slot.is_none() {
                *slot = Some(error);
            }
        }
    }
}

impl AttemptObserver for ActorAttemptObserver {
    fn on_attempt(&self, request: &GenerateRequest, attempt: NonZeroU32, max_attempts: NonZeroU32) {
        *lock(&self.current) = attempt;
        self.record(SessionEvent::RequestAttempt {
            request_id: self.request_id,
            attempt,
            max_attempts,
            provider: request.origin.provider.clone(),
            model: request.origin.model.clone(),
            api: request.origin.api,
            reasoning: request.reasoning.clone(),
        });
    }

    fn on_retry(
        &self,
        _request: &GenerateRequest,
        attempt: NonZeroU32,
        max_attempts: NonZeroU32,
        delay: Duration,
        error: &ProviderError,
    ) {
        self.emitter.emit(UiEvent::RetryScheduled {
            request_id: self.request_id,
            attempt,
            max_attempts,
            delay,
            error: error.summary(),
        });
    }

    fn current_attempt(&self) -> NonZeroU32 {
        *lock(&self.current)
    }
}

/// Human-readable text for a typed diagnostic warning.
pub(crate) fn diagnostic_warning_text(warning: &DiagnosticWarning) -> String {
    match warning {
        DiagnosticWarning::ContextWindowBelowBaseline {
            context_window,
            baseline,
        } => format!("context window {context_window} is below the {baseline}-token baseline"),
        DiagnosticWarning::OutputLimitExceedsBudget {
            output_limit_tokens,
            context_window,
            safety_margin_tokens,
        } => format!(
            "output limit {output_limit_tokens} leaves no effective input budget in context window {context_window} (safety margin {safety_margin_tokens}); lower agent.output_limit_tokens or raise the model context_window / max_output_tokens in Settings before sending"
        ),
        DiagnosticWarning::AgentsMdTruncated {
            file,
            kept_bytes,
            original_bytes,
        } => format!(
            "AGENTS.md file {} truncated to {kept_bytes} of {original_bytes} bytes",
            file.display()
        ),
        DiagnosticWarning::AgentsMdInvalidUtf8 { file } => {
            format!("AGENTS.md file {} skipped: invalid UTF-8", file.display())
        }
        DiagnosticWarning::ProviderItemsDropped { count, reason, .. } => {
            provider_items_dropped_text(*count, reason)
        }
        DiagnosticWarning::CrashRecoveredBlock { block_id } => {
            format!("{block_id} was synthesized by crash recovery")
        }
        DiagnosticWarning::CredentialFallback { name, message }
        | DiagnosticWarning::CredentialCleanupFailed { name, message } => {
            format!("credential {name}: {message}")
        }
        DiagnosticWarning::RuntimeNotice { message } => message.clone(),
    }
}

/// Maximum durable diagnostic warnings accepted within one turn before the watchdog stops it.
pub(crate) const WARNING_STORM_LIMIT: usize = 8;

/// Counts durable diagnostic warnings in the current turn and suppresses a warning storm.
///
/// When a batch would push the turn past [`WARNING_STORM_LIMIT`], the batch's warning events are
/// replaced by one `runtime_notice` warning explaining the storm and the active turn's cancel
/// token is tripped. Later warning events in the same turn are dropped so the append-only log
/// stays readable.
pub(crate) struct WarningWatchdog {
    turn_warnings: usize,
    tripped: bool,
    summary: Option<String>,
    cancel: CancelToken,
}

impl WarningWatchdog {
    pub(crate) fn new() -> Self {
        Self {
            turn_warnings: 0,
            tripped: false,
            summary: None,
            cancel: CancelToken::new(),
        }
    }

    /// Starts a fresh warning budget for one turn or full compaction.
    pub(crate) fn reset(&mut self, cancel: CancelToken) {
        self.turn_warnings = 0;
        self.tripped = false;
        self.summary = None;
        self.cancel = cancel;
    }

    pub(crate) fn is_tripped(&self) -> bool {
        self.tripped
    }

    /// Returns the one-line summary appended when the watchdog tripped in this turn.
    pub(crate) fn summary_message(&self) -> Option<&str> {
        self.summary.as_deref()
    }

    /// Filters durable warning events out of one batch when the turn's warning budget is exceeded.
    pub(crate) fn filter_batch(&mut self, events: Vec<SessionEvent>) -> Vec<SessionEvent> {
        let warning_count = events
            .iter()
            .filter(|event| is_diagnostic_warning(event))
            .count();
        if warning_count == 0 {
            return events;
        }
        if self.tripped {
            return events
                .into_iter()
                .filter(|event| !is_diagnostic_warning(event))
                .collect();
        }
        if self.turn_warnings.saturating_add(warning_count) <= WARNING_STORM_LIMIT {
            self.turn_warnings = self.turn_warnings.saturating_add(warning_count);
            return events;
        }
        self.tripped = true;
        self.cancel.cancel();
        let total = self.turn_warnings.saturating_add(warning_count);
        let first_warning = events
            .iter()
            .find_map(|event| match event {
                SessionEvent::Diagnostic(SessionDiagnostic::Warning(warning)) => {
                    Some(diagnostic_warning_text(warning))
                }
                _ => None,
            })
            .unwrap_or_else(|| "unknown warning".to_owned());
        let summary = format!(
            "Warning storm: {total} warnings were produced in one turn (limit {WARNING_STORM_LIMIT}); the active operation was stopped and further warnings were suppressed to protect the session log. First warning: {first_warning}"
        );
        self.summary = Some(summary.clone());
        let mut filtered =
            Vec::with_capacity(events.len().saturating_sub(warning_count).saturating_add(1));
        let mut summary_inserted = false;
        for event in events {
            if is_diagnostic_warning(&event) {
                if !summary_inserted {
                    filtered.push(SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                        DiagnosticWarning::RuntimeNotice {
                            message: summary.clone(),
                        },
                    )));
                    summary_inserted = true;
                }
            } else {
                filtered.push(event);
            }
        }
        self.turn_warnings = total;
        filtered
    }
}

fn is_diagnostic_warning(event: &SessionEvent) -> bool {
    matches!(
        event,
        SessionEvent::Diagnostic(SessionDiagnostic::Warning(_))
    )
}

/// Returns whether the warning-storm watchdog has stopped the current turn.
fn warning_watchdog_tripped(ctx: &TurnContext) -> bool {
    lock(&ctx.warning_watchdog).is_tripped()
}

/// Chooses the turn-end reason for a cancelled operation: a warning-storm stop is an error,
/// while a user Stop remains a cancellation.
fn cancel_end_reason(ctx: &TurnContext) -> TurnEndReason {
    if warning_watchdog_tripped(ctx) {
        TurnEndReason::Error
    } else {
        TurnEndReason::Cancelled
    }
}

/// Appends aggregated `diagnostic/warning { ProviderItemsDropped }` records for newly dropped
/// opaque provider items, one warning per drop reason.
pub(crate) fn consume_provider_item_drops(
    emitter: &UiEmitter,
    diagnosed: &Arc<Mutex<BTreeSet<Seq>>>,
    watchdog: &Arc<Mutex<WarningWatchdog>>,
    drops: &[ProviderItemDrop],
) -> Result<(), AgentError> {
    let mut totals: BTreeMap<String, (usize, Vec<ProviderItemDropDetail>)> = BTreeMap::new();
    {
        let mut seen = lock(diagnosed);
        for drop in drops {
            if !seen.insert(drop.seq) {
                continue;
            }
            let entry = totals.entry(drop.reason.clone()).or_default();
            entry.0 = entry.0.saturating_add(drop.count);
            entry.1.push(ProviderItemDropDetail {
                seq: drop.seq,
                block_id: drop.block_id,
                count: drop.count,
                kinds: drop.kinds.clone(),
            });
        }
    }
    if totals.is_empty() {
        return Ok(());
    }
    let warnings: Vec<DiagnosticWarning> = totals
        .into_iter()
        .map(
            |(reason, (count, details))| DiagnosticWarning::ProviderItemsDropped {
                count,
                reason,
                details,
            },
        )
        .collect();
    let events: Vec<SessionEvent> = warnings
        .iter()
        .cloned()
        .map(|warning| SessionEvent::Diagnostic(SessionDiagnostic::Warning(warning)))
        .collect();
    emitter.append(&events)?;
    if !lock(watchdog).is_tripped() {
        for warning in &warnings {
            emitter.emit(UiEvent::Warning(diagnostic_warning_text(warning)));
        }
    }
    Ok(())
}

/// Runs one serialized turn until a final-text step, Stop, step limit, or error.
pub(crate) async fn run_turn(ctx: TurnContext) -> Result<(), AgentError> {
    let emitter = UiEmitter::new(
        Arc::clone(&ctx.sink),
        Arc::clone(&ctx.events),
        Arc::clone(&ctx.redactor),
    );
    let mut step_count: u32 = 0;
    let mut first_request_of_turn = true;
    let mut pending_tail: Option<HistoryItem> = None;
    let mut probed_stateful: HashSet<(ProviderId, ModelId, BaseUrl, ApiProtocol, ResponseState)> =
        HashSet::new();
    loop {
        if ctx.cancel.is_cancelled() {
            let reason = cancel_end_reason(&ctx);
            emitter.append(&[SessionEvent::TurnEnd {
                turn_id: ctx.turn_id,
                reason,
            }])?;
            return Ok(());
        }
        deliver_pending_inbound(&ctx, &emitter)?;
        ctx.endpoint.heartbeat_note_step();
        let (pipeline, prompt, settings, blobs, state_cache) = {
            let session = lock(&ctx.session);
            (
                Arc::clone(&session.pipeline),
                Arc::clone(&session.prompt),
                session.settings.clone(),
                Arc::clone(&session.blobs),
                Arc::clone(&session.state_cache),
            )
        };
        let (system_prompt, prompt_sha256, origin) = {
            let prompt = lock(&prompt);
            (
                prompt.system_prompt().to_owned(),
                prompt.prompt_sha256(),
                prompt.origin().clone(),
            )
        };
        let step_id = next_step_id();
        ensure_system_message(&ctx, &emitter, &system_prompt, prompt_sha256)?;
        let pending_warnings = lock(&prompt).take_pending_warnings();
        if !pending_warnings.is_empty() {
            let events: Vec<SessionEvent> = pending_warnings
                .iter()
                .cloned()
                .map(|warning| SessionEvent::Diagnostic(SessionDiagnostic::Warning(warning)))
                .collect();
            emitter.append(&events)?;
            if warning_watchdog_tripped(&ctx) {
                emitter.append(&[SessionEvent::TurnEnd {
                    turn_id: ctx.turn_id,
                    reason: TurnEndReason::Error,
                }])?;
                return Ok(());
            }
            for warning in &pending_warnings {
                emitter.emit(UiEvent::Warning(diagnostic_warning_text(warning)));
            }
        }
        let Some(provider) = settings.providers.get(&settings.agent.provider) else {
            emitter.emit(UiEvent::Error(format!(
                "provider `{}` is not configured",
                settings.agent.provider.as_ref()
            )));
            emitter.append(&[SessionEvent::TurnEnd {
                turn_id: ctx.turn_id,
                reason: TurnEndReason::Error,
            }])?;
            return Ok(());
        };
        let Some(model_id) = settings.agent.model.as_ref() else {
            emitter.emit(UiEvent::Error(
                "no model is selected; choose a model in Settings".to_owned(),
            ));
            emitter.append(&[SessionEvent::TurnEnd {
                turn_id: ctx.turn_id,
                reason: TurnEndReason::Error,
            }])?;
            return Ok(());
        };
        let capabilities = ctx
            .resolver
            .capabilities(&settings.agent.provider, model_id);
        let output_limit = capabilities.effective_output_limit(settings.agent.output_limit_tokens);
        let policy = settings.compaction.policy()?;
        let effective_input_tokens =
            policy.effective_input_budget(capabilities.context_window.value, output_limit);
        let autodetect = provider.response_state == ResponseState::Autodetect;
        let detected_stateless = autodetect
            && state_cache.stateful_unsupported(
                &settings.agent.provider,
                model_id,
                &provider.base_url,
                provider.api,
            );
        let mut base_protocol = resolve_base_protocol(provider, detected_stateless);
        let detection_persisted = detected_stateless;
        let reasoning = settings.agent.reasoning.clone();
        let prompt_cache_key = provider_prompt_cache_key(provider, ctx.session_id);
        let mut step_config = StepConfig {
            origin: origin.clone(),
            policy,
            context_window: capabilities.context_window.value.get(),
            effective_input_tokens,
            stateful: is_stateful(&base_protocol),
            output_limit,
            max_output_tokens: capabilities.max_output_tokens.value,
            blobs: Arc::clone(&blobs),
            prompt_cache_key: prompt_cache_key.clone(),
        };
        if effective_input_tokens == 0 {
            let warning = DiagnosticWarning::OutputLimitExceedsBudget {
                output_limit_tokens: output_limit.get(),
                context_window: step_config.context_window,
                safety_margin_tokens: policy.safety_margin_tokens,
            };
            let already_logged = ctx.events()?.iter().rev().any(|envelope| {
                matches!(
                    &envelope.event,
                    SessionEvent::Diagnostic(SessionDiagnostic::Warning(existing))
                        if *existing == warning
                )
            });
            if !already_logged {
                emitter.append(&[SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                    warning.clone(),
                ))])?;
                if warning_watchdog_tripped(&ctx) {
                    emitter.append(&[SessionEvent::TurnEnd {
                        turn_id: ctx.turn_id,
                        reason: TurnEndReason::Error,
                    }])?;
                    return Ok(());
                }
                emitter.emit(UiEvent::Warning(diagnostic_warning_text(&warning)));
            }
        }
        let mut step_start_seq: Option<Seq> = None;
        let mut overflow_retried = false;
        let mut expiry_retried = false;
        let mut force_full_history = false;
        let mut detection_eligible = false;
        let mut detection_cause: Option<DetectionCause> = None;

        let probe_key = (
            settings.agent.provider.clone(),
            model_id.clone(),
            provider.base_url.clone(),
            provider.api,
            provider.response_state,
        );
        let should_probe = provider.api == ApiProtocol::Responses
            && is_stateful(&base_protocol)
            && !state_cache.stateful_supported(
                &settings.agent.provider,
                model_id,
                &provider.base_url,
                provider.api,
            )
            && probed_stateful.insert(probe_key);
        if should_probe {
            match probe_stateful_support(&ctx, &origin, &blobs).await {
                StatefulProbeOutcome::Validated => {
                    if let Err(error) = state_cache.record_stateful_supported(
                        &settings.agent.provider,
                        model_id,
                        &provider.base_url,
                        provider.api,
                    ) {
                        let message = format!(
                            "could not cache the detected Responses state for provider `{}`: {error}",
                            settings.agent.provider.as_ref()
                        );
                        emitter.append(&[SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                            DiagnosticWarning::RuntimeNotice {
                                message: message.clone(),
                            },
                        ))])?;
                        emitter.emit(UiEvent::Warning(message));
                    }
                }
                StatefulProbeOutcome::Ignored => {
                    reset_existing_chain_for_probe(
                        &emitter,
                        &ctx,
                        &origin,
                        ChainResetReason::StatefulProbeIgnored,
                    )?;
                    if autodetect {
                        base_protocol = resolve_base_protocol(provider, true);
                        step_config.stateful = false;
                        detection_eligible = true;
                        detection_cause = Some(DetectionCause::ProbeIgnored);
                    } else {
                        fail_stateful_probe(
                            &emitter,
                            &ctx,
                            &settings.agent.provider,
                            "ignored `previous_response_id`",
                        )?;
                        return Ok(());
                    }
                }
                StatefulProbeOutcome::Unsupported => {
                    reset_existing_chain_for_probe(
                        &emitter,
                        &ctx,
                        &origin,
                        ChainResetReason::StatefulUnsupported,
                    )?;
                    if autodetect {
                        base_protocol = resolve_base_protocol(provider, true);
                        step_config.stateful = false;
                        detection_eligible = true;
                        detection_cause = Some(DetectionCause::ExplicitUnsupported);
                    } else {
                        fail_stateful_probe(
                            &emitter,
                            &ctx,
                            &settings.agent.provider,
                            "explicitly rejected stateful Responses parameters (`previous_response_id`/`store`)",
                        )?;
                        return Ok(());
                    }
                }
                StatefulProbeOutcome::Inconclusive => {}
                StatefulProbeOutcome::Cancelled => {
                    let reason = cancel_end_reason(&ctx);
                    emitter.append(&[SessionEvent::TurnEnd {
                        turn_id: ctx.turn_id,
                        reason,
                    }])?;
                    return Ok(());
                }
            }
        }

        let (completed, protocol, projected, request_id, attempts) = loop {
            let events = ctx.events()?;
            let mut projected =
                ProjectionEngine::derive_model_history(&events, &origin, Some(ctx.turn_id));
            let has_first_block = events.iter().any(|envelope| {
                matches!(
                    &envelope.event,
                    SessionEvent::BlockCompleted { block_id, .. } if *block_id == BlockId::new(0)
                )
            });
            if !has_first_block {
                let refreshed = lock(&prompt).refresh_instructions_if_changed()?;
                let snapshot_changed = refreshed.is_some();
                if let Some(snapshot) = refreshed {
                    emitter.append(&[snapshot])?;
                }
                let pending_warnings = lock(&prompt).take_pending_warnings();
                let warnings_changed = !pending_warnings.is_empty();
                if warnings_changed {
                    let warning_events: Vec<SessionEvent> = pending_warnings
                        .iter()
                        .cloned()
                        .map(|warning| {
                            SessionEvent::Diagnostic(SessionDiagnostic::Warning(warning))
                        })
                        .collect();
                    emitter.append(&warning_events)?;
                    if warning_watchdog_tripped(&ctx) {
                        emitter.append(&[SessionEvent::TurnEnd {
                            turn_id: ctx.turn_id,
                            reason: TurnEndReason::Error,
                        }])?;
                        return Ok(());
                    }
                    for warning in &pending_warnings {
                        emitter.emit(UiEvent::Warning(diagnostic_warning_text(warning)));
                    }
                }
                if snapshot_changed || warnings_changed {
                    let refreshed_events = ctx.events()?;
                    projected = ProjectionEngine::derive_model_history(
                        &refreshed_events,
                        &origin,
                        Some(ctx.turn_id),
                    );
                }
            }
            if let Some(reason) = projected.chain_reset_needed {
                let previous_response_id = projected
                    .chain_tip
                    .as_ref()
                    .map(|tip| tip.response_id.clone());
                emitter.append(&[SessionEvent::ResponseChainReset {
                    reason,
                    previous_response_id,
                }])?;
                let refreshed = ctx.events()?;
                projected =
                    ProjectionEngine::derive_model_history(&refreshed, &origin, Some(ctx.turn_id));
            }
            consume_provider_item_drops(
                &emitter,
                &ctx.diagnosed_provider_drops,
                &ctx.warning_watchdog,
                &projected.provider_item_drops,
            )?;
            if warning_watchdog_tripped(&ctx) {
                emitter.append(&[SessionEvent::TurnEnd {
                    turn_id: ctx.turn_id,
                    reason: TurnEndReason::Error,
                }])?;
                return Ok(());
            }
            let events = ctx.events()?;
            let stateful = is_stateful(&base_protocol);
            let (protocol, mut history) = build_request_history(
                &events,
                &projected,
                &origin,
                &base_protocol,
                stateful,
                ctx.turn_id,
                force_full_history,
            );
            let starts_new_chain = stateful
                && matches!(
                    &protocol,
                    RequestProtocol::Responses {
                        state: ResponsesRequestState::Stateful {
                            previous_response_id: None
                        }
                    }
                );
            let memory_limits = settings.session_memory.limits()?;
            let current_usage_seq = events.iter().rev().find_map(|envelope| {
                if matches!(envelope.event, SessionEvent::Usage { .. }) {
                    Some(envelope.seq)
                } else {
                    None
                }
            });
            let batch = TurnNoticePipeline::collect(
                &TurnNoticeInputs {
                    events: events.as_slice(),
                    provider: &origin.provider,
                    model: &origin.model,
                    reasoning: reasoning.clone(),
                    permission_mode: settings.permission_mode(),
                    projected: &projected,
                    policy: &step_config.policy,
                    memory_limits: &memory_limits,
                    current_usage_seq,
                    context_window: step_config.context_window,
                    effective_input_tokens: step_config.effective_input_tokens,
                    stateful,
                    first_request_of_turn,
                    starts_new_chain,
                    agent_authoring: settings.skills.agent_authoring,
                },
                &TurnNoticeStates {
                    permission_notices: &ctx.permission_notices,
                    reminders: &ctx.reminders,
                    memory_reminders: &ctx.memory_reminders,
                },
                &mut pending_tail,
            );
            first_request_of_turn = false;
            if !batch.events.is_empty() {
                emitter.append(&batch.events)?;
            }
            if let Some(tail) = batch.into_history_item() {
                history.push(tail);
            }
            let request_id = next_request_id();
            let previous_request_origin = events.iter().rev().find_map(|envelope| {
                if let SessionEvent::RequestHeader { origin, .. } = &envelope.event {
                    Some(origin)
                } else {
                    None
                }
            });
            if let Some(previous) = previous_request_origin
                && (previous.provider != origin.provider || previous.model != origin.model)
            {
                emitter.append(&[SessionEvent::ModelSwitch {
                    request_id,
                    turn_id: ctx.turn_id,
                    step_id,
                    from_provider: previous.provider.clone(),
                    from_model: previous.model.clone(),
                    to_provider: origin.provider.clone(),
                    to_model: origin.model.clone(),
                }])?;
            }
            let header_seqs = emitter.append(&[SessionEvent::RequestHeader {
                request_id,
                turn_id: ctx.turn_id,
                step_id,
                origin: origin.clone(),
                protocol: protocol.clone(),
                reasoning: reasoning.clone(),
                prompt_cache_key: prompt_cache_key.clone(),
            }])?;
            if step_start_seq.is_none() {
                step_start_seq = header_seqs.first().copied();
            }
            let request = GenerateRequest {
                origin: origin.clone(),
                protocol: protocol.clone(),
                system: system_prompt.clone(),
                history,
                tool_mode: WireToolMode::CodeMode,
                reasoning: reasoning.clone(),
                output_limit,
                prompt_cache_key: prompt_cache_key.clone(),
                session_id: Some(ctx.session_id),
            };
            let observer =
                ActorAttemptObserver::new(Arc::clone(&ctx.sink), emitter.clone(), request_id);
            let outcome = stream_attempt(
                &ctx,
                &emitter,
                request,
                step_id,
                &observer,
                &step_config.blobs,
            )
            .await;
            if let Some(error) = observer.take_error() {
                return Err(AgentError::Tool(error));
            }
            let attempts = observer.current_attempt();
            match outcome {
                AttemptOutcome::Cancelled => {
                    let reason = cancel_end_reason(&ctx);
                    emitter.append(&[SessionEvent::TurnEnd {
                        turn_id: ctx.turn_id,
                        reason,
                    }])?;
                    return Ok(());
                }
                AttemptOutcome::Incomplete(reason) => {
                    let error = ProviderError::new(
                        ProviderErrorKind::StreamInterrupted,
                        format!("provider response incomplete: {reason}"),
                    );
                    return fail_provider_request(
                        &emitter, &ctx, request_id, attempts, step_id, &error,
                    );
                }
                AttemptOutcome::Failed(error) => {
                    if error.kind == ProviderErrorKind::Cancelled {
                        let reason = cancel_end_reason(&ctx);
                        emitter.append(&[SessionEvent::TurnEnd {
                            turn_id: ctx.turn_id,
                            reason,
                        }])?;
                        return Ok(());
                    }
                    if error.kind == ProviderErrorKind::ContextOverflow {
                        append_request_failed(
                            &emitter, &ctx, request_id, attempts, step_id, &error,
                        )?;
                        if overflow_retried {
                            emitter.append(&[SessionEvent::TurnEnd {
                                turn_id: ctx.turn_id,
                                reason: TurnEndReason::Error,
                            }])?;
                            return Ok(());
                        }
                        match run_complete_driver(
                            &ctx,
                            &step_config,
                            &protocol,
                            &prompt,
                            CompactionTrigger::Overflow,
                            Some(ctx.turn_id),
                        )
                        .await
                        {
                            Ok(()) => {
                                lock(&ctx.reminders).reset();
                                lock(&ctx.permission_notices).reset();
                                pending_tail = None;
                                overflow_retried = true;
                                force_full_history = true;
                                continue;
                            }
                            Err(AgentError::Tool(ToolError::Cancelled)) => {
                                let reason = cancel_end_reason(&ctx);
                                emitter.append(&[SessionEvent::TurnEnd {
                                    turn_id: ctx.turn_id,
                                    reason,
                                }])?;
                                return Ok(());
                            }
                            Err(error) => {
                                emitter.emit(UiEvent::Error(error.to_string()));
                                emitter.append(&[SessionEvent::TurnEnd {
                                    turn_id: ctx.turn_id,
                                    reason: TurnEndReason::Error,
                                }])?;
                                return Ok(());
                            }
                        }
                    }
                    if error.kind == ProviderErrorKind::ExpiredPreviousResponseId {
                        append_request_failed(
                            &emitter, &ctx, request_id, attempts, step_id, &error,
                        )?;
                        if expiry_retried {
                            emitter.append(&[SessionEvent::TurnEnd {
                                turn_id: ctx.turn_id,
                                reason: TurnEndReason::Error,
                            }])?;
                            return Ok(());
                        }
                        let events = ctx.events()?;
                        let current = ProjectionEngine::derive_model_history(
                            &events,
                            &origin,
                            Some(ctx.turn_id),
                        );
                        let previous_response_id = current
                            .chain_tip
                            .as_ref()
                            .map(|tip| tip.response_id.clone());
                        emitter.append(&[SessionEvent::ResponseChainReset {
                            reason: ChainResetReason::ExpiryRecovery,
                            previous_response_id,
                        }])?;
                        expiry_retried = true;
                        force_full_history = true;
                        // A single aged-out stored response is ordinary expiry recovery: log the
                        // reset and retry with a new stateful chain. A provider that never keeps
                        // stored responses fails every continuation it is asked for, so autodetect
                        // falls back to stateless only after a second expiry with no successful
                        // continuation anywhere in this session.
                        if autodetect && is_stateful(&protocol) {
                            let events = ctx.events()?;
                            detection_eligible =
                                expiry_recoveries(&events) >= 2 && !chain_ever_continued(&events);
                            if detection_eligible {
                                base_protocol = resolve_base_protocol(provider, true);
                                step_config.stateful = false;
                                detection_cause = Some(DetectionCause::Expiry);
                            }
                        }
                        continue;
                    }
                    if error.kind == ProviderErrorKind::StatefulUnsupported {
                        append_request_failed(
                            &emitter, &ctx, request_id, attempts, step_id, &error,
                        )?;
                        let events = ctx.events()?;
                        let current = ProjectionEngine::derive_model_history(
                            &events,
                            &origin,
                            Some(ctx.turn_id),
                        );
                        let previous_response_id = current
                            .chain_tip
                            .as_ref()
                            .map(|tip| tip.response_id.clone());
                        emitter.append(&[SessionEvent::ResponseChainReset {
                            reason: ChainResetReason::StatefulUnsupported,
                            previous_response_id,
                        }])?;
                        if autodetect && is_stateful(&protocol) {
                            base_protocol = resolve_base_protocol(provider, true);
                            step_config.stateful = false;
                            force_full_history = true;
                            detection_eligible = true;
                            detection_cause = Some(DetectionCause::ExplicitUnsupported);
                            continue;
                        }
                        emitter.emit(UiEvent::Error(error.message.clone()));
                        emitter.append(&[SessionEvent::TurnEnd {
                            turn_id: ctx.turn_id,
                            reason: TurnEndReason::Error,
                        }])?;
                        return Ok(());
                    }
                    return fail_provider_request(
                        &emitter, &ctx, request_id, attempts, step_id, &error,
                    );
                }
                AttemptOutcome::Completed(completed) => {
                    if detection_eligible
                        && !detection_persisted
                        && let Some(cause) = detection_cause
                    {
                        record_response_state_detection(
                            &emitter,
                            &state_cache,
                            &settings.agent.provider,
                            model_id,
                            provider,
                            cause,
                        )?;
                    }
                    break (completed, protocol, projected, request_id, attempts);
                }
            }
        };

        if let Some(stats) = completed.usage {
            emitter.append(&[SessionEvent::Usage {
                request_id,
                attempt: attempts,
                input_tokens: stats.input_tokens,
                output_tokens: stats.output_tokens,
                reasoning_tokens: stats.reasoning_tokens,
                cached_input_tokens: stats.cached_input_tokens,
            }])?;
        }
        let mut content = Vec::new();
        if !completed.reasoning_text.is_empty() {
            content.push(AssistantPart::Reasoning {
                text: completed.reasoning_text.clone(),
            });
        }
        if !completed.text.is_empty() {
            content.push(AssistantPart::Text {
                text: completed.text.clone(),
            });
        }
        let mut commit = Vec::with_capacity(1 + completed.tool_calls.len());
        commit.push(SessionEvent::AssistantMessage {
            turn_id: ctx.turn_id,
            step_id,
            content,
            provider_items: completed.provider_items,
            finish_reason: Some(completed.finish_reason),
        });
        for (call_id, args) in &completed.tool_calls {
            commit.push(SessionEvent::ToolCall {
                call_id: call_id.clone(),
                turn_id: ctx.turn_id,
                step_id,
                payload: ToolCallPayload::RunCode(args.clone()),
            });
        }
        let commit_seqs = emitter.append(&commit)?;
        let first_seq = commit_seqs.first().copied().ok_or_else(|| {
            AgentError::InvalidState("event sink did not return committed sequences".to_owned())
        })?;
        let mut last_seq = commit_seqs.last().copied().unwrap_or(first_seq);
        if matches!(
            protocol,
            RequestProtocol::Responses {
                state: ResponsesRequestState::Stateful { .. }
            }
        ) && let Some(response_id) = completed.response_id
        {
            let continuing = matches!(
                protocol,
                RequestProtocol::Responses {
                    state: ResponsesRequestState::Stateful {
                        previous_response_id: Some(_)
                    }
                }
            );
            let chain_id = if continuing {
                projected
                    .chain_tip
                    .as_ref()
                    .map_or_else(next_chain_id, |tip| tip.chain_id)
            } else {
                next_chain_id()
            };
            let chain_seqs = emitter.append(&[SessionEvent::ResponseChain {
                chain_id,
                response_id,
                provider: origin.provider.clone(),
                model: origin.model.clone(),
                api: origin.api,
                request_id,
            }])?;
            if let Some(seq) = chain_seqs.last() {
                last_seq = *seq;
            }
        }
        if completed.tool_calls.is_empty() {
            append_block_completed(
                &ctx,
                &emitter,
                first_seq,
                last_seq,
                0,
                &completed.text,
                false,
            )?;
            if ctx.cancel.is_cancelled() {
                settle_cancelled_step(&ctx, step_start_seq)?;
                let reason = cancel_end_reason(&ctx);
                emitter.append(&[SessionEvent::TurnEnd {
                    turn_id: ctx.turn_id,
                    reason,
                }])?;
                return Ok(());
            }
            let _decision = evaluate_after_step_decision(
                &ctx,
                &emitter,
                &step_config,
                step_id,
                step_start_seq,
                true,
            )?;
            if warning_watchdog_tripped(&ctx) {
                emitter.append(&[SessionEvent::TurnEnd {
                    turn_id: ctx.turn_id,
                    reason: TurnEndReason::Error,
                }])?;
                return Ok(());
            }
            emitter.append(&[SessionEvent::TurnEnd {
                turn_id: ctx.turn_id,
                reason: TurnEndReason::Complete,
            }])?;
            return Ok(());
        }
        let mut all_cancelled = false;
        for (call_id, args) in &completed.tool_calls {
            if ctx.cancel.is_cancelled() || all_cancelled {
                let seqs = emitter.append(&[SessionEvent::ToolResult {
                    call_id: call_id.clone(),
                    outcome: ToolOutcome::Err(ToolError::Cancelled),
                    duration: Duration::ZERO,
                }])?;
                if let Some(seq) = seqs.last() {
                    last_seq = *seq;
                }
                continue;
            }
            let timeout = resolve_program_timeout(args.timeout, &settings);
            if let Ok(tool) = ToolName::try_new("run_code") {
                ctx.endpoint.heartbeat_note_tool(tool);
            }
            let started = Instant::now();
            let start_seqs = emitter.append(&[SessionEvent::ProgramStart {
                call_id: call_id.clone(),
                code: args.code.clone(),
                timeout,
            }])?;
            if let Some(seq) = start_seqs.last() {
                last_seq = *seq;
            }
            pipeline.set_step_context(StepContext {
                turn_id: ctx.turn_id,
                step_id,
                parent_call_id: call_id.clone(),
            });
            pipeline.clear_pending_compaction();
            let events_before = ctx.events()?;
            let memory_state = MemoryState::from_events(&events_before);
            let memory_limits = settings.session_memory.limits()?;
            let spec = RunSpec {
                program: args.code.clone(),
                cwd: ctx.workspace.clone(),
                timeout,
                limits: settings.run_limits(),
                state_owner: ctx.session_id,
                memory: MemoryRunInput {
                    entries: memory_state.entries().to_vec(),
                    max_depth: memory_limits.max_depth.get(),
                    subagent_context: ctx.subagent_context.clone(),
                },
            };
            let output_recorder = ProgramOutputRecorder::new(emitter.clone(), call_id.clone());
            let (outcome, memory_capture) = ctx
                .code_runtime
                .run_with_output_and_memory(
                    spec,
                    pipeline.as_ref(),
                    Some(&output_recorder),
                    ctx.cancel.clone(),
                )
                .await;
            output_recorder.finish()?;
            pipeline.clear_step_context();
            let duration = started.elapsed();
            let (program_outcome, mut tool_outcome) = map_run_outcome(outcome);
            let redactor = lock(&ctx.redactor).clone();
            let events_after = ctx.events()?;
            if let ToolOutcome::Err(ToolError::Io { message }) = &mut tool_outcome
                && let Some(delta) = events_after.get(events_before.len()..)
                && let Some(summary) = summarize_program_host_calls(delta, call_id, &redactor)
            {
                let combined = format!("{message}\n{summary}");
                *message = bound_result_text(combined);
            }
            let next_seq = events_after
                .last()
                .map_or(0, |envelope| envelope.seq.0.saturating_add(1));
            let commit_block = next_block_id(&events_after);
            let mut memory_events: Vec<SessionEvent> = Vec::new();
            let mut memory_notices: Vec<String> = Vec::new();
            if let ProgramOutcome::Ok { .. } = &program_outcome {
                match decide_commit(&memory_state, memory_capture, &memory_limits, &redactor) {
                    MemoryCommitDecision::NoCapture => {}
                    MemoryCommitDecision::Rejected { reason } => {
                        memory_events.push(SessionEvent::MemorySessionRejected(
                            MemorySessionRejected {
                                call_id: call_id.clone(),
                                reason: reason.clone(),
                            },
                        ));
                        memory_notices.push(rejection_notice(&reason));
                    }
                    MemoryCommitDecision::Unchanged { affected } => {
                        if let Some(notice) = redaction_notice(&affected) {
                            memory_notices.push(notice);
                        }
                    }
                    MemoryCommitDecision::Committed {
                        ops,
                        keys,
                        bytes,
                        affected,
                    } => {
                        let commit = MemorySessionCommit {
                            call_id: call_id.clone(),
                            step_id,
                            ops,
                            keys,
                            bytes,
                        };
                        let commit_seq = Seq(next_seq.saturating_add(1));
                        let mut new_state = memory_state.clone();
                        new_state.apply_commit(commit_seq, Some(commit_block), &commit.ops);
                        memory_events.push(SessionEvent::MemorySessionCommit(commit));
                        if new_state.snapshot_due() {
                            memory_events
                                .push(SessionEvent::MemorySessionSnapshot(new_state.snapshot()));
                        }
                        if let Some(notice) = redaction_notice(&affected) {
                            memory_notices.push(notice);
                        }
                    }
                }
            } else {
                let changed = match memory_capture {
                    Some(MemoryCapture::Entries(entries)) => {
                        entries.as_slice() != memory_state.entries()
                    }
                    Some(_) => true,
                    None => false,
                };
                if changed {
                    memory_notices.push(failed_program_notice());
                } else if let Some(notice) = failed_program_notice_for_code(&args.code) {
                    memory_notices.push(notice);
                }
            }
            for notice in &memory_notices {
                append_memory_notice(&mut tool_outcome, notice);
            }
            let pending_compaction = if matches!(program_outcome, ProgramOutcome::Ok { .. }) {
                pipeline.take_pending_compaction()
            } else {
                pipeline.clear_pending_compaction();
                Vec::new()
            };

            let replaced_head = pending_compaction.iter().any(|envelope| {
                matches!(
                    &envelope.event,
                    SessionEvent::CompactionSummary { block_range, .. }
                        if block_range.from == BlockId::new(0)
                )
            });
            let compaction_base = Seq(next_seq
                .saturating_add(1)
                .saturating_add(u64::try_from(memory_events.len()).unwrap_or(u64::MAX)));
            let compaction_events = rebase_taken(pending_compaction, compaction_base);
            let mut program_batch = Vec::with_capacity(2 + memory_events.len());
            program_batch.push(SessionEvent::ProgramEnd {
                call_id: call_id.clone(),
                outcome: program_outcome,
                duration,
            });
            program_batch.extend(memory_events);
            let program_seqs = emitter.append(&program_batch)?;
            if let Some(seq) = program_seqs.last() {
                last_seq = *seq;
            }
            let mut group: Vec<SessionEvent> = Vec::new();
            for event in compaction_events {
                let is_end = matches!(event, SessionEvent::CompactionEnd { .. });
                group.push(event);
                if is_end {
                    let last = group.len().saturating_sub(1);
                    if last > 1 {
                        emitter.append(&group[..1])?;
                        emitter.append(&group[1..last])?;
                        emitter.append(&group[last..])?;
                    } else {
                        emitter.append(&group)?;
                    }
                    group.clear();
                }
            }
            if !group.is_empty() {
                emitter.append(&group)?;
            }
            if replaced_head {
                let (snapshot, warnings) = {
                    let mut prompt = lock(&prompt);
                    let snapshot = prompt.refresh_instructions_if_changed()?;
                    let warnings = prompt.take_pending_warnings();
                    (snapshot, warnings)
                };
                let mut extra = Vec::with_capacity(1 + warnings.len());
                if let Some(snapshot) = snapshot {
                    extra.push(snapshot);
                }
                extra.extend(
                    warnings.into_iter().map(|warning| {
                        SessionEvent::Diagnostic(SessionDiagnostic::Warning(warning))
                    }),
                );
                if !extra.is_empty() {
                    emitter.append(&extra)?;
                }
            }
            let end_seqs = emitter.append(&[SessionEvent::ToolResult {
                call_id: call_id.clone(),
                outcome: tool_outcome,
                duration,
            }])?;
            if let Some(seq) = end_seqs.last() {
                last_seq = *seq;
            }
            if ctx.cancel.is_cancelled() {
                all_cancelled = true;
            }
        }
        let tool_results = u32::try_from(completed.tool_calls.len()).unwrap_or(u32::MAX);
        append_block_completed(
            &ctx,
            &emitter,
            first_seq,
            last_seq,
            tool_results,
            &completed.text,
            true,
        )?;
        if ctx.cancel.is_cancelled() {
            settle_cancelled_step(&ctx, step_start_seq)?;
            let reason = cancel_end_reason(&ctx);
            emitter.append(&[SessionEvent::TurnEnd {
                turn_id: ctx.turn_id,
                reason,
            }])?;
            return Ok(());
        }
        let decision = evaluate_after_step_decision(
            &ctx,
            &emitter,
            &step_config,
            step_id,
            step_start_seq,
            false,
        )?;
        if warning_watchdog_tripped(&ctx) {
            emitter.append(&[SessionEvent::TurnEnd {
                turn_id: ctx.turn_id,
                reason: TurnEndReason::Error,
            }])?;
            return Ok(());
        }
        pending_tail = decision.tail;
        if let Some(trigger) = decision.complete {
            match run_complete_driver(
                &ctx,
                &step_config,
                &protocol,
                &prompt,
                trigger,
                Some(ctx.turn_id),
            )
            .await
            {
                Ok(()) => {
                    lock(&ctx.reminders).reset();
                    lock(&ctx.permission_notices).reset();
                }
                // A threshold trigger that finds nothing eligible to summarize (only the newest
                // block exists, and it is always retained) is not a turn failure: the host records
                // the failed transaction, keeps the reminder state, and lets the turn continue so
                // the next completed block makes a prefix eligible.
                Err(AgentError::Tool(ToolError::Compaction(CompactionError::Noop { reason })))
                    if trigger == CompactionTrigger::Threshold =>
                {
                    let message = format!(
                        "Complete compaction had nothing eligible to summarize ({reason}); continuing without compacting."
                    );
                    emitter.append(&[SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                        DiagnosticWarning::RuntimeNotice {
                            message: message.clone(),
                        },
                    ))])?;
                    emitter.emit(UiEvent::Warning(message));
                }
                Err(AgentError::Tool(ToolError::Cancelled)) => {
                    let reason = cancel_end_reason(&ctx);
                    emitter.append(&[SessionEvent::TurnEnd {
                        turn_id: ctx.turn_id,
                        reason,
                    }])?;
                    return Ok(());
                }
                Err(error) => {
                    emitter.emit(UiEvent::Error(error.to_string()));
                    emitter.append(&[SessionEvent::TurnEnd {
                        turn_id: ctx.turn_id,
                        reason: TurnEndReason::Error,
                    }])?;
                    return Ok(());
                }
            }
        } else if ctx.cancel.is_cancelled() {
            let reason = cancel_end_reason(&ctx);
            emitter.append(&[SessionEvent::TurnEnd {
                turn_id: ctx.turn_id,
                reason,
            }])?;
            return Ok(());
        }
        step_count = step_count.saturating_add(1);
        if step_count >= settings.agent.max_steps_per_turn.get() {
            emitter.append(&[SessionEvent::TurnEnd {
                turn_id: ctx.turn_id,
                reason: TurnEndReason::Limit,
            }])?;
            return Ok(());
        }
    }
}

/// Drains queued inbound `@mention`/settlement notices into one runtime notice event.
///
/// Called at the top of each step so a busy session receives the coalesced batch right after the
/// current `run_code` completes and before the next LLM request, never mid-program.
fn deliver_pending_inbound(ctx: &TurnContext, emitter: &UiEmitter) -> Result<(), AgentError> {
    let items = ctx.endpoint.take_pending();
    if items.is_empty() {
        return Ok(());
    }
    let text = format_inbound_batch(&items);
    if text.is_empty() {
        return Ok(());
    }
    emitter.append(&[SessionEvent::RuntimeNotice { text }])?;
    Ok(())
}

async fn stream_attempt(
    ctx: &TurnContext,
    emitter: &UiEmitter,
    request: GenerateRequest,
    step_id: StepId,
    observer: &ActorAttemptObserver,
    blobs: &Arc<BlobStore>,
) -> AttemptOutcome {
    let mut stream =
        ctx.llm
            .stream_with_observer(request, blobs.as_ref(), ctx.cancel.clone(), Some(observer));
    let mut text = String::new();
    let mut reasoning_text = String::new();
    let mut text_stream = StreamRedactor::new(Arc::clone(emitter.redactor()));
    let mut reasoning_stream = StreamRedactor::new(Arc::clone(emitter.redactor()));
    let flush = |stream: &mut StreamRedactor, channel: StreamChannel| {
        let ready = stream.flush();
        if !ready.is_empty() {
            emitter.emit(UiEvent::StreamDelta {
                turn_id: ctx.turn_id,
                step_id,
                channel,
                text: ready,
            });
        }
    };
    let mut tool_calls: Vec<(CallId, RunCodeArgs)> = Vec::new();
    let mut provider_items: Vec<ProviderItem> = Vec::new();
    let mut usage: Option<UsageStats> = None;
    loop {
        if ctx.cancel.is_cancelled() {
            flush(&mut text_stream, StreamChannel::Text);
            flush(&mut reasoning_stream, StreamChannel::Reasoning);
            return AttemptOutcome::Cancelled;
        }
        let next = {
            let cancelled_future = ctx.cancel.cancelled();
            tokio::pin!(cancelled_future);
            tokio::select! {
                biased;
                () = &mut cancelled_future => None,
                event = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)) => event,
            }
        };
        if ctx.cancel.is_cancelled() {
            flush(&mut text_stream, StreamChannel::Text);
            flush(&mut reasoning_stream, StreamChannel::Reasoning);
            return AttemptOutcome::Cancelled;
        }
        let Some(event) = next else {
            flush(&mut text_stream, StreamChannel::Text);
            flush(&mut reasoning_stream, StreamChannel::Reasoning);
            return AttemptOutcome::Failed(ProviderError::new(
                ProviderErrorKind::StreamInterrupted,
                "provider stream ended before a terminal event",
            ));
        };
        match event {
            StreamEvent::TextDelta(delta) => {
                text.push_str(&delta);
                let ready = text_stream.push(&delta);
                if !ready.is_empty() {
                    emitter.emit(UiEvent::StreamDelta {
                        turn_id: ctx.turn_id,
                        step_id,
                        channel: StreamChannel::Text,
                        text: ready,
                    });
                }
            }
            StreamEvent::ReasoningDelta(delta) => {
                reasoning_text.push_str(&delta);
                let ready = reasoning_stream.push(&delta);
                if !ready.is_empty() {
                    emitter.emit(UiEvent::StreamDelta {
                        turn_id: ctx.turn_id,
                        step_id,
                        channel: StreamChannel::Reasoning,
                        text: ready,
                    });
                }
            }
            StreamEvent::ToolCallStart { .. } | StreamEvent::ToolCallArgsDelta { .. } => {}
            StreamEvent::ToolCallDone { id, args } => tool_calls.push((id, args)),
            StreamEvent::ItemDone(item) => provider_items.push(item),
            StreamEvent::Usage(stats) => usage = Some(stats),
            StreamEvent::Completed {
                finish_reason,
                response_id,
            } => {
                flush(&mut text_stream, StreamChannel::Text);
                flush(&mut reasoning_stream, StreamChannel::Reasoning);
                return AttemptOutcome::Completed(CompletedAttempt {
                    finish_reason,
                    response_id,
                    text,
                    reasoning_text,
                    tool_calls,
                    provider_items,
                    usage,
                });
            }
            StreamEvent::Incomplete { reason } => {
                flush(&mut text_stream, StreamChannel::Text);
                flush(&mut reasoning_stream, StreamChannel::Reasoning);
                return AttemptOutcome::Incomplete(reason);
            }
            StreamEvent::Failed(error) => {
                flush(&mut text_stream, StreamChannel::Text);
                flush(&mut reasoning_stream, StreamChannel::Reasoning);
                return AttemptOutcome::Failed(error);
            }
        }
    }
}

fn build_request_history(
    events: &[EventEnvelope],
    projected: &ProjectedHistory,
    origin: &OriginIdentity,
    base_protocol: &RequestProtocol,
    stateful: bool,
    turn_id: TurnId,
    force_full: bool,
) -> (RequestProtocol, Vec<HistoryItem>) {
    if !stateful {
        return (base_protocol.clone(), projected.items.clone());
    }
    if !force_full
        && projected.chain_reset_needed.is_none()
        && let Some(tip) = projected.chain_tip.as_ref()
        && let Some(chain_seq) = last_response_chain_seq(events)
    {
        let delta =
            ProjectionEngine::derive_model_history_delta(events, origin, Some(turn_id), chain_seq);
        if !delta.items.is_empty() {
            return (
                RequestProtocol::Responses {
                    state: ResponsesRequestState::Stateful {
                        previous_response_id: Some(tip.response_id.clone()),
                    },
                },
                delta.items,
            );
        }
    }
    (
        RequestProtocol::Responses {
            state: ResponsesRequestState::Stateful {
                previous_response_id: None,
            },
        },
        projected.items.clone(),
    )
}

fn last_response_chain_seq(events: &[EventEnvelope]) -> Option<Seq> {
    events.iter().rev().find_map(|envelope| {
        if matches!(envelope.event, SessionEvent::ResponseChain { .. }) {
            Some(envelope.seq)
        } else {
            None
        }
    })
}

fn evaluate_after_step_decision(
    ctx: &TurnContext,
    emitter: &UiEmitter,
    step_config: &StepConfig,
    step_id: StepId,
    step_start_seq: Option<Seq>,
    final_text: bool,
) -> Result<ReminderDecision, AgentError> {
    let events = ctx.events()?;
    let outcome = step_compaction_outcome(&events, step_start_seq);
    let projected =
        ProjectionEngine::derive_model_history(&events, &step_config.origin, Some(ctx.turn_id));
    consume_provider_item_drops(
        emitter,
        &ctx.diagnosed_provider_drops,
        &ctx.warning_watchdog,
        &projected.provider_item_drops,
    )?;
    let decision = {
        let mut state = lock(&ctx.reminders);
        evaluate_after_step(
            AfterStepContext {
                projected: &projected,
                policy: &step_config.policy,
                context_window: step_config.context_window,
                effective_input_tokens: step_config.effective_input_tokens,
                stateful: step_config.stateful,
                step_id,
                final_text,
                outcome,
            },
            &mut state,
        )
    };
    if !decision.events.is_empty() {
        emitter.append(&decision.events)?;
    }
    Ok(decision)
}

/// Resets reminder/enforcement state when a cancelled step still committed an effective
/// compaction, without evaluating reminders, violations, or complete triggers.
fn settle_cancelled_step(ctx: &TurnContext, step_start_seq: Option<Seq>) -> Result<(), AgentError> {
    let events = ctx.events()?;
    if step_compaction_outcome(&events, step_start_seq) == StepCompactionOutcome::Committed {
        lock(&ctx.reminders).reset();
    }
    Ok(())
}

fn step_compaction_outcome(
    events: &[EventEnvelope],
    step_start_seq: Option<Seq>,
) -> StepCompactionOutcome {
    let Some(step_start) = step_start_seq else {
        return StepCompactionOutcome::NoAttempt;
    };
    let mut started = false;
    let mut committed = false;
    let mut rejected = false;
    for envelope in events
        .iter()
        .filter(|envelope| envelope.seq.0 >= step_start.0)
    {
        match &envelope.event {
            SessionEvent::CompactionStart { .. } => started = true,
            SessionEvent::CompactionEnd {
                status: CompactionStatus::Ok,
                ..
            } => committed = true,
            SessionEvent::CompactionEnd {
                status: CompactionStatus::Failed { .. } | CompactionStatus::Cancelled,
                ..
            }
            | SessionEvent::ToolResult {
                outcome: ToolOutcome::Err(ToolError::Compaction(_)),
                ..
            } => rejected = true,
            _ => {}
        }
    }
    if committed {
        StepCompactionOutcome::Committed
    } else if started || rejected {
        StepCompactionOutcome::Rejected
    } else {
        StepCompactionOutcome::NoAttempt
    }
}

async fn run_complete_driver(
    ctx: &TurnContext,
    step_config: &StepConfig,
    protocol: &RequestProtocol,
    prompt: &Arc<Mutex<PromptManager>>,
    trigger: CompactionTrigger,
    active_turn: Option<TurnId>,
) -> Result<(), AgentError> {
    let blobs_ref: Arc<BlobStore> = Arc::clone(&step_config.blobs);
    let blobs: Arc<dyn BlobReader> = blobs_ref;
    let driver = CompleteCompactionDriver::new(CompleteCompactionConfig {
        log: ctx.log.clone(),
        origin: step_config.origin.clone(),
        protocol: protocol.clone(),
        llm: Arc::clone(&ctx.llm),
        blobs,
        policy: step_config.policy,
        output_limit: step_config.output_limit,
        max_output_tokens: step_config.max_output_tokens,
        sink: Arc::clone(&ctx.sink),
        prompt: Arc::clone(prompt),
        cancel: ctx.cancel.clone(),
        prompt_cache_key: step_config.prompt_cache_key.clone(),
        session_id: Some(ctx.session_id),
    });
    driver.run(trigger, active_turn).await.map(|_plan| ())
}

fn append_request_failed(
    emitter: &UiEmitter,
    ctx: &TurnContext,
    request_id: RequestId,
    attempts: NonZeroU32,
    step_id: StepId,
    error: &ProviderError,
) -> Result<(), AgentError> {
    emitter.append(&[SessionEvent::RequestFailed {
        request_id,
        turn_id: ctx.turn_id,
        step_id,
        attempts,
        error: error.summary(),
    }])?;
    Ok(())
}

fn fail_provider_request(
    emitter: &UiEmitter,
    ctx: &TurnContext,
    request_id: RequestId,
    attempts: NonZeroU32,
    step_id: StepId,
    error: &ProviderError,
) -> Result<(), AgentError> {
    emitter.emit(UiEvent::Error(error.message.clone()));
    append_request_failed(emitter, ctx, request_id, attempts, step_id, error)?;
    emitter.append(&[SessionEvent::TurnEnd {
        turn_id: ctx.turn_id,
        reason: TurnEndReason::Error,
    }])?;
    Ok(())
}

/// Appends `system/message` when the rendered prompt differs from the newest logged one.
fn ensure_system_message(
    ctx: &TurnContext,
    emitter: &UiEmitter,
    system_prompt: &str,
    prompt_sha256: Sha256Digest,
) -> Result<(), AgentError> {
    let events = ctx.events()?;
    let latest_sha = events.iter().rev().find_map(|env| match &env.event {
        SessionEvent::SystemMessage { sha256, .. } => Some(*sha256),
        _ => None,
    });
    if latest_sha != Some(prompt_sha256) {
        emitter.append(&[SessionEvent::SystemMessage {
            text: system_prompt.to_owned(),
            sha256: prompt_sha256,
        }])?;
    }
    Ok(())
}

/// Computes and appends one `block/completed` event from the current log.
fn append_block_completed(
    ctx: &TurnContext,
    emitter: &UiEmitter,
    first_seq: Seq,
    last_seq: Seq,
    tool_results: u32,
    text: &str,
    has_tools: bool,
) -> Result<(), AgentError> {
    let events = ctx.events()?;
    let block_id = next_block_id(&events);
    let tools = collect_tools(&events, first_seq, last_seq);
    let chars = compute_block_chars(&events, first_seq, last_seq, block_id);
    let preview_source = if text.trim().is_empty() {
        preview_from_tools(&events, first_seq, last_seq).unwrap_or_default()
    } else {
        text.to_owned()
    };
    let preview = build_preview(&preview_source, has_tools);
    emitter.append(&[SessionEvent::BlockCompleted {
        block_id,
        first_seq,
        last_seq,
        chars,
        tool_results,
        tools,
        preview,
    }])?;
    Ok(())
}

fn next_block_id(events: &[EventEnvelope]) -> BlockId {
    let count = events
        .iter()
        .filter(|env| matches!(env.event, SessionEvent::BlockCompleted { .. }))
        .count();
    BlockId::new(u64::try_from(count).unwrap_or(u64::MAX))
}

fn collect_tools(
    events: &[EventEnvelope],
    first_seq: Seq,
    last_seq: Seq,
) -> BTreeMap<ToolName, u32> {
    let mut tools = BTreeMap::new();
    for env in events {
        if env.seq.0 < first_seq.0 || env.seq.0 > last_seq.0 {
            continue;
        }
        if let SessionEvent::ToolCall {
            payload: ToolCallPayload::HostTool { call, .. },
            ..
        } = &env.event
        {
            let entry = tools.entry(call.tool_name()).or_insert(0u32);
            *entry = entry.saturating_add(1);
        }
    }
    tools
}

/// Summarizes one nested host tool call as `tool_name first_argument`.
fn host_tool_summary(call: &HostToolCall) -> String {
    let detail = match call {
        HostToolCall::FsRead(args) => args.path.clone(),
        HostToolCall::FsList(args) => args.path.clone().unwrap_or_else(|| ".".to_owned()),
        HostToolCall::FsGlob(args) => args.pattern.clone(),
        HostToolCall::FsGrep(args) => args.pattern.clone(),
        HostToolCall::FsWrite(args) => args.path.clone(),
        HostToolCall::FsEdit(args) => args.path.clone(),
        HostToolCall::ShellExec(args) => args.command.clone(),
        HostToolCall::GitStatus(_) => "status".to_owned(),
        HostToolCall::GitDiff(args) => match (&args.base, &args.target) {
            (Some(base), Some(target)) => format!("{base}..{target}"),
            (Some(base), None) => format!("{base} worktree"),
            (None, _) if args.staged.unwrap_or(false) => "staged".to_owned(),
            _ => "worktree".to_owned(),
        },
        HostToolCall::GitLog(args) => args
            .rev
            .clone()
            .or_else(|| args.path.clone())
            .unwrap_or_else(|| "HEAD".to_owned()),
        HostToolCall::GitShow(args) => args.rev.clone().unwrap_or_else(|| "HEAD".to_owned()),
        HostToolCall::AstSearch(args) => args.pattern.clone(),
        HostToolCall::AstReplace(args) => format!("{} -> {}", args.pattern, args.rewrite),
        HostToolCall::ContextStats(args) => match &args.range {
            Some(range) => format!("{}..{}", range.from, range.to),
            None => "all".to_owned(),
        },
        HostToolCall::ContextCompact(args) => {
            format!("{} range(s)", args.ranges.as_ref().map_or(0, Vec::len))
        }
        HostToolCall::ContextRecall(args) => args.block_id.to_string(),
        HostToolCall::ContextSource(args) => format!("seq {}", args.seq.0),
        HostToolCall::AgentsSpawnRlm(args) => args
            .name
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| args.prompt.clone()),
        HostToolCall::AgentsGetResult(args) => args.agent_id.to_string(),
        HostToolCall::AgentsCancel(args) => args.agent_id.to_string(),
        HostToolCall::AgentsSetResult(args) => args.value.prompt_metadata_summary(),
        HostToolCall::AgentsListModels(_) => "list models".to_owned(),
        HostToolCall::AgentsListAgents(_) => "list agents".to_owned(),
        HostToolCall::SwarmPost(args) => args.body.clone(),
        HostToolCall::SwarmRead(args) => args
            .since_seq
            .map_or_else(|| "all".to_owned(), |seq| format!("since {}", seq.0)),
        HostToolCall::SkillsLoad(args) => args.name.to_string(),
        HostToolCall::SkillsSuggest(args) => args.name.to_string(),
    };
    let detail = detail.trim();
    if detail.is_empty() {
        call.tool_name().to_string()
    } else {
        format!("{} {detail}", call.tool_name())
    }
}

/// Returns the first non-empty line of a program's source, trimmed.
fn first_code_line(code: &str) -> Option<String> {
    code.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
}

/// Builds a preview source for a block whose assistant text is empty: the first nested host
/// tool call, or failing that the first line of the outer `run_code` source.
fn preview_from_tools(events: &[EventEnvelope], first_seq: Seq, last_seq: Seq) -> Option<String> {
    let mut tool: Option<String> = None;
    let mut code_line: Option<String> = None;
    for env in events {
        if env.seq.0 < first_seq.0 || env.seq.0 > last_seq.0 {
            continue;
        }
        match &env.event {
            SessionEvent::ToolCall {
                payload: ToolCallPayload::HostTool { call, .. },
                ..
            } => {
                tool = tool.or_else(|| Some(host_tool_summary(call)));
            }
            SessionEvent::ToolCall {
                payload: ToolCallPayload::RunCode(args),
                ..
            } => {
                code_line = code_line.or_else(|| first_code_line(&args.code));
            }
            _ => {}
        }
    }
    tool.or(code_line)
}

fn build_preview(text: &str, has_tools: bool) -> String {
    let source = if text.trim().is_empty() {
        if has_tools { "run_code" } else { "" }
    } else {
        text
    };
    let mut out = String::new();
    let mut count = 0usize;
    let mut pending_space = false;
    for ch in source.chars() {
        if count >= PREVIEW_CHARS {
            break;
        }
        if ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            out.push(' ');
            count = count.saturating_add(1);
            pending_space = false;
            if count >= PREVIEW_CHARS {
                break;
            }
        }
        out.push(ch);
        count = count.saturating_add(1);
    }
    out
}

fn resolve_program_timeout(requested: Option<Duration>, settings: &ConfigV1) -> Duration {
    let default_timeout = Duration::from_millis(settings.limits.program_timeout_ms);
    let max_timeout = Duration::from_millis(settings.limits.max_timeout_ms);
    let timeout = requested
        .filter(|duration| !duration.is_zero())
        .unwrap_or(default_timeout);
    timeout.min(max_timeout)
}

fn append_memory_notice(outcome: &mut ToolOutcome, notice: &str) {
    match outcome {
        ToolOutcome::Ok(ToolResultPayload::RunCode { text }) => append_notice(text, notice),
        ToolOutcome::Err(ToolError::Io { message }) => append_notice(message, notice),
        _ => {}
    }
}

fn map_run_outcome(outcome: RunOutcome) -> (ProgramOutcome, ToolOutcome) {
    match outcome {
        RunOutcome::Success { value, logs } => {
            let text = success_result_text(&logs, value.as_ref());
            (
                ProgramOutcome::Ok { value },
                ToolOutcome::Ok(ToolResultPayload::RunCode { text }),
            )
        }
        RunOutcome::Failure {
            kind,
            message,
            logs,
        } => {
            let program_outcome = match kind {
                RunFailureKind::Exception => ProgramOutcome::Error {
                    message: message.clone(),
                },
                RunFailureKind::InvalidOutput => ProgramOutcome::Error {
                    message: format!("invalid program output: {message}"),
                },
                RunFailureKind::Protocol => ProgramOutcome::Error {
                    message: format!("runtime protocol error: {message}"),
                },
                RunFailureKind::Timeout => ProgramOutcome::Timeout,
                RunFailureKind::Abort => ProgramOutcome::Abort,
                RunFailureKind::OutputLimit => ProgramOutcome::OutputLimit,
                RunFailureKind::WorkerExit => ProgramOutcome::WorkerExit { exit_code: None },
            };
            let tool_outcome = match kind {
                RunFailureKind::Abort => ToolOutcome::Err(ToolError::Cancelled),
                _ => ToolOutcome::Err(ToolError::Io {
                    message: failure_result_text(kind, &message, &logs),
                }),
            };
            (program_outcome, tool_outcome)
        }
    }
}

fn failure_result_text(kind: RunFailureKind, message: &str, logs: &str) -> String {
    let header = format!("program failed ({}): {message}", failure_label(kind));
    if logs.is_empty() {
        return header;
    }
    let combined = format!("{header}\nprogram output:\n{logs}");
    bound_result_text(combined)
}

/// Maximum number of succeeded nested host calls listed in a failure summary.
const MAX_SUMMARY_OK_CALLS: usize = 12;
/// Maximum number of failed nested host calls listed in a failure summary.
const MAX_SUMMARY_ERR_CALLS: usize = 6;
/// Maximum Unicode characters retained per nested host-call summary entry.
const MAX_SUMMARY_ENTRY_CHARS: usize = 80;

fn truncate_summary_entry(text: &str) -> String {
    let mut single_line = String::new();
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !single_line.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            single_line.push(' ');
            pending_space = false;
        }
        single_line.push(ch);
    }
    let mut chars = single_line.chars();
    let truncated: String = chars.by_ref().take(MAX_SUMMARY_ENTRY_CHARS).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

/// Summarizes nested host calls that executed inside a failing `run_code` program so the model
/// knows which mutations already landed before an exception aborted the program (e.g. inside
/// `asyncio.gather`).
fn summarize_program_host_calls(
    events: &[EventEnvelope],
    parent_call_id: &CallId,
    redactor: &harutal_core::redactor::SecretRedactor,
) -> Option<String> {
    let mut calls: Vec<(CallId, String)> = Vec::new();
    let mut results: BTreeMap<CallId, &ToolOutcome> = BTreeMap::new();
    for env in events {
        match &env.event {
            SessionEvent::ToolCall {
                call_id,
                payload:
                    ToolCallPayload::HostTool {
                        parent_call_id: pid,
                        call,
                    },
                ..
            } if pid == parent_call_id => {
                let summary = truncate_summary_entry(&redactor.redact(&host_tool_summary(call)));
                calls.push((call_id.clone(), summary));
            }
            SessionEvent::ToolResult {
                call_id, outcome, ..
            } => {
                results.insert(call_id.clone(), outcome);
            }
            _ => {}
        }
    }
    if calls.is_empty() {
        return None;
    }

    let mut ok_items: Vec<String> = Vec::new();
    let mut err_items: Vec<String> = Vec::new();
    let mut pending_count: usize = 0;
    for (call_id, summary) in calls {
        match results.get(&call_id) {
            Some(ToolOutcome::Ok(_)) => ok_items.push(summary),
            Some(ToolOutcome::Err(err)) => {
                err_items.push(format!("{summary} [{}]", err.to_wire_record().code));
            }
            None => pending_count = pending_count.saturating_add(1),
        }
    }

    let total = ok_items.len() + err_items.len() + pending_count;
    let mut counts = vec![format!("{} ok", ok_items.len())];
    if !err_items.is_empty() {
        counts.push(format!("{} err", err_items.len()));
    }
    if pending_count > 0 {
        counts.push(format!("{pending_count} unfinished"));
    }

    let mut sections: Vec<String> = Vec::new();
    if !ok_items.is_empty() {
        let shown: Vec<&str> = ok_items
            .iter()
            .take(MAX_SUMMARY_OK_CALLS)
            .map(String::as_str)
            .collect();
        let extra = ok_items.len().saturating_sub(shown.len());
        if extra > 0 {
            sections.push(format!("ok: {} (+{extra} more)", shown.join(", ")));
        } else {
            sections.push(format!("ok: {}", shown.join(", ")));
        }
    }
    if !err_items.is_empty() {
        let shown: Vec<&str> = err_items
            .iter()
            .take(MAX_SUMMARY_ERR_CALLS)
            .map(String::as_str)
            .collect();
        let extra = err_items.len().saturating_sub(shown.len());
        if extra > 0 {
            sections.push(format!("err: {} (+{extra} more)", shown.join(", ")));
        } else {
            sections.push(format!("err: {}", shown.join(", ")));
        }
    }

    if sections.is_empty() {
        Some(format!(
            "host calls completed before failure ({total} total; {})",
            counts.join(", ")
        ))
    } else {
        Some(format!(
            "host calls completed before failure ({total} total; {}): {}",
            counts.join(", "),
            sections.join("; ")
        ))
    }
}

fn failure_label(kind: RunFailureKind) -> &'static str {
    match kind {
        RunFailureKind::Exception => "exception",
        RunFailureKind::Timeout => "timeout",
        RunFailureKind::Abort => "abort",
        RunFailureKind::WorkerExit => "worker_exit",
        RunFailureKind::InvalidOutput => "invalid_output",
        RunFailureKind::OutputLimit => "output_limit",
        RunFailureKind::Protocol => "protocol",
    }
}

fn success_result_text(logs: &str, value: Option<&ProgramValue>) -> String {
    let value_text = match value {
        Some(value) => serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned()),
        None => "null".to_owned(),
    };
    let combined = if logs.is_empty() {
        value_text
    } else {
        format!("{logs}\n{value_text}")
    };
    bound_result_text(combined)
}

fn bound_result_text(text: String) -> String {
    if text.len() <= MAX_LOGGED_TOOL_RESULT_BYTES {
        return text;
    }
    let mut end = MAX_LOGGED_TOOL_RESULT_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut bounded = text[..end].to_owned();
    bounded.push_str("\n[tool result truncated at 1 MiB]");
    bounded
}

#[cfg(test)]
mod tests {
    use super::*;

    fn warning(message: &str) -> SessionEvent {
        SessionEvent::Diagnostic(SessionDiagnostic::Warning(
            DiagnosticWarning::RuntimeNotice {
                message: message.to_owned(),
            },
        ))
    }

    fn envelope(seq: u64, event: SessionEvent) -> EventEnvelope {
        EventEnvelope::new(
            Seq(seq),
            jiff::Timestamp::from_second(1_800_000_000).unwrap(),
            event,
        )
    }

    fn tool_call(seq: u64, call_id: &str, payload: ToolCallPayload) -> EventEnvelope {
        envelope(
            seq,
            SessionEvent::ToolCall {
                call_id: CallId::try_new(call_id.to_owned()).unwrap(),
                turn_id: "00000000-0000-7000-8000-000000000010".parse().unwrap(),
                step_id: "00000000-0000-7000-8000-000000000020".parse().unwrap(),
                payload,
            },
        )
    }

    #[test]
    fn event_cache_reads_only_the_events_appended_since_the_last_call() {
        let temp = tempfile::tempdir().unwrap();
        let dir = harutal_store::fs::SessionDir::new(temp.path().join("session"));
        dir.ensure_layout().unwrap();
        let log = JsonlLog::for_session(&dir);
        let session_id: SessionId = "00000000-0000-7000-8000-000000000001".parse().unwrap();
        let turn_id: TurnId = "00000000-0000-7000-8000-000000000010".parse().unwrap();
        log.create(&harutal_core::events::SessionHeader::new(
            session_id,
            jiff::Timestamp::from_second(1_800_000_000).unwrap(),
            PathBuf::from("/workspace"),
            "0.0.0",
        ))
        .unwrap();
        log.append_batch(&[envelope(0, SessionEvent::TurnStart { turn_id })])
            .unwrap();

        let cache = EventCache::new();
        let first = cache.events(&log).unwrap();
        assert_eq!(first.len(), 1);
        let repeated = cache.events(&log).unwrap();
        assert_eq!(repeated.len(), 1);

        log.append_batch(&[envelope(
            1,
            SessionEvent::TurnEnd {
                turn_id,
                reason: TurnEndReason::Complete,
            },
        )])
        .unwrap();
        let appended = cache.events(&log).unwrap();
        assert_eq!(appended.len(), 2);
        assert_eq!(appended[1].seq, Seq(1));
        assert_eq!(
            appended[0], first[0],
            "earlier events are kept from the previous read"
        );

        // A log whose cursor no longer matches is re-read from the start.
        let path = log.path();
        let bytes = std::fs::read(path).unwrap();
        let mut damaged = bytes.clone();
        damaged.extend_from_slice(b"{not-json\n");
        std::fs::write(path, &damaged).unwrap();
        assert!(matches!(
            cache.events(&log).unwrap_err(),
            StoreError::TruncatedLog { .. }
        ));
        std::fs::write(path, &bytes).unwrap();
        assert_eq!(cache.events(&log).unwrap().len(), 2);
    }

    #[test]
    fn preview_from_tools_prefers_the_first_nested_host_call_then_the_code_line() {
        let read = HostToolCall::FsRead(harutal_core::tools::FsReadArgs {
            end_line: None,
            path: "docs/design/gui.md".to_owned(),
            offset: None,
            limit: None,
        });
        let events = [
            tool_call(
                0,
                "outer-1",
                ToolCallPayload::RunCode(RunCodeArgs {
                    code: "\nimport json\nr = await tools.fs.read(path='x')\n".to_owned(),
                    timeout: None,
                }),
            ),
            tool_call(
                1,
                "nested-1",
                ToolCallPayload::HostTool {
                    parent_call_id: CallId::try_new("outer-1".to_owned()).unwrap(),
                    call: read,
                },
            ),
        ];
        assert_eq!(
            preview_from_tools(&events, Seq(0), Seq(1)).as_deref(),
            Some("fs.read docs/design/gui.md")
        );
        assert_eq!(
            preview_from_tools(&events, Seq(0), Seq(0)).as_deref(),
            Some("import json")
        );
        assert_eq!(preview_from_tools(&events, Seq(5), Seq(9)), None);
        assert_eq!(build_preview("", true), "run_code");
    }

    #[test]
    fn warning_watchdog_budgets_a_turn_and_resets() {
        let mut watchdog = WarningWatchdog::new();
        let cancel = CancelToken::new();
        watchdog.reset(cancel.clone());
        for _ in 0..WARNING_STORM_LIMIT {
            let kept = watchdog.filter_batch(vec![warning("one")]);
            assert_eq!(kept.len(), 1);
        }
        assert!(!watchdog.is_tripped());
        let kept = watchdog.filter_batch(vec![warning("one"), warning("two")]);
        assert!(watchdog.is_tripped());
        assert!(cancel.is_cancelled());
        assert_eq!(kept.len(), 1);
        assert!(matches!(
            &kept[0],
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::RuntimeNotice { message }
            )) if message.contains("Warning storm")
        ));
        assert!(watchdog.filter_batch(vec![warning("three")]).is_empty());
        watchdog.reset(CancelToken::new());
        assert!(!watchdog.is_tripped());
        assert!(watchdog.summary_message().is_none());
        assert_eq!(watchdog.filter_batch(vec![warning("four")]).len(), 1);
    }

    #[test]
    fn summarize_program_host_calls_reports_completed_and_failed_calls() {
        let parent = CallId::try_new("outer-1".to_owned()).unwrap();
        let edit_ok = HostToolCall::FsEdit(harutal_core::tools::FsEditArgs {
            path: "src/a.rs".to_owned(),
            old_string: Some("old".to_owned()),
            new_string: Some("new".to_owned()),
            replace_all: None,
            edits: None,
            expected_sha256: None,
        });
        let edit_err = HostToolCall::FsEdit(harutal_core::tools::FsEditArgs {
            path: "src/b.rs".to_owned(),
            old_string: Some("old".to_owned()),
            new_string: Some("new".to_owned()),
            replace_all: None,
            edits: None,
            expected_sha256: None,
        });
        let events = [
            tool_call(
                1,
                "child-1",
                ToolCallPayload::HostTool {
                    parent_call_id: parent.clone(),
                    call: edit_ok,
                },
            ),
            envelope(
                2,
                SessionEvent::ToolResult {
                    call_id: CallId::try_new("child-1".to_owned()).unwrap(),
                    outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(
                        harutal_core::tools::HostToolOutput::FsEdit(
                            harutal_core::tools::FsEditOutput {
                                replacements: 1,
                                diff: String::new(),
                                first_changed_line: Some(1),
                                sha256: Sha256Digest::from_bytes(b"ok"),
                            },
                        ),
                    )),
                    duration: Duration::from_millis(2),
                },
            ),
            tool_call(
                3,
                "child-2",
                ToolCallPayload::HostTool {
                    parent_call_id: parent.clone(),
                    call: edit_err,
                },
            ),
            envelope(
                4,
                SessionEvent::ToolResult {
                    call_id: CallId::try_new("child-2".to_owned()).unwrap(),
                    outcome: ToolOutcome::Err(ToolError::Validation {
                        message: "ambiguous match".to_owned(),
                    }),
                    duration: Duration::from_millis(1),
                },
            ),
            tool_call(
                5,
                "other-child",
                ToolCallPayload::HostTool {
                    parent_call_id: CallId::try_new("outer-other".to_owned()).unwrap(),
                    call: HostToolCall::GitStatus(harutal_core::tools::GitStatusArgs {
                        include_untracked: None,
                        limit: None,
                    }),
                },
            ),
        ];
        let redactor = harutal_core::redactor::SecretRedactor::new(Vec::<&str>::new()).unwrap();
        let summary = summarize_program_host_calls(&events, &parent, &redactor)
            .expect("nested host calls should be summarized");
        assert_eq!(
            summary,
            "host calls completed before failure (2 total; 1 ok, 1 err): ok: fs.edit src/a.rs; err: fs.edit src/b.rs [VALIDATION]"
        );
        assert_eq!(summarize_program_host_calls(&[], &parent, &redactor), None);
    }
}
