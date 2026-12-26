//! Persistent crash-isolated Monty checkout ownership and host-call driving.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use harutal_core::error::ToolError;
use harutal_core::events::ResetReason;
use harutal_core::ids::{CallId, SessionId};
use harutal_core::tools::{HostToolOutput, RunFailureKind, RunOutcome, RunSpec, ToolDescriptor};
use harutal_core::traits::{BindingHost, CancelToken, CodeRuntime};
use monty_pool::{
    Checkout, Pool, PoolConfig, PoolError, PrintFuture, ReplConfig, ResumeValue, TurnEvent,
    on_print_sync,
};
use monty_proto::pb;
use monty_types::{ExcType, MontyException, MontyObject, MontyUuid, ResourceLimits};
use thiserror::Error;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::limits::{MAX_CONTROL_MESSAGE_BYTES, ValidatedLimits, max_program_timeout};
use crate::protocol::{
    self, CallArguments, ConversionBounds, ConversionError, encoded_program_value_len,
    host_output_to_monty, monty_to_program_value, tool_error_to_monty_exception,
};

/// Default maximum number of live Monty workers across sessions.
pub const DEFAULT_MAX_WORKERS: usize = 16;

/// Default grace period for a cooperative abort before killing the worker.
pub const DEFAULT_STOP_GRACE: Duration = Duration::from_millis(250);

/// Bounded grace for an in-flight binding call to settle after cooperative cancellation.
///
/// Cancellation is signalled through the child token first so handlers such as `shell.exec` can
/// terminate their process group (about 350 ms of SIGTERM grace) and the pipeline can append the
/// final `tool/call` + `tool/result` (and approval decision) events before the worker is killed.
const BINDING_SETTLEMENT_GRACE: Duration = Duration::from_millis(1_500);

/// Process RSS headroom above the configured worker heap limit.
pub const PROCESS_MEMORY_BACKSTOP_HEADROOM: u64 = 64 * 1024 * 1024;

/// Receiver notified when a worker with prior program state is discarded.
pub trait ResetSink: Send + Sync {
    /// Records exactly one runtime reset for the session and reason.
    fn worker_reset(&self, session_id: SessionId, reason: ResetReason);
}

type BindingFuture<'a> =
    Pin<Box<dyn Future<Output = Result<HostToolOutput, ToolError>> + Send + 'a>>;

/// Configuration for one persistent Monty runtime.
#[derive(Clone)]
pub struct MontyRuntimeConfig {
    /// Path to the Harutal-owned Monty worker executable.
    pub worker_binary: PathBuf,
    /// Active host tool descriptors exposed through the native tools namespace.
    pub tools: Vec<ToolDescriptor>,
    /// Maximum number of live worker processes across all sessions.
    pub max_workers: usize,
    /// Optional sink notified when prior worker state is discarded.
    pub reset_sink: Option<Arc<dyn ResetSink>>,
    /// Grace period for cooperative abort before killing the worker.
    pub stop_grace: Duration,
}

impl MontyRuntimeConfig {
    /// Creates a configuration for the worker binary with v1 defaults.
    #[must_use]
    pub fn new(worker_binary: impl Into<PathBuf>) -> Self {
        Self {
            worker_binary: worker_binary.into(),
            tools: Vec::new(),
            max_workers: DEFAULT_MAX_WORKERS,
            reset_sink: None,
            stop_grace: DEFAULT_STOP_GRACE,
        }
    }

    /// Sets the active tool descriptors.
    #[must_use]
    pub fn with_tools(mut self, tools: Vec<ToolDescriptor>) -> Self {
        self.tools = tools;
        self
    }

    /// Sets the reset sink.
    #[must_use]
    pub fn with_reset_sink(mut self, sink: Arc<dyn ResetSink>) -> Self {
        self.reset_sink = Some(sink);
        self
    }

    /// Sets the maximum number of live workers.
    #[must_use]
    pub fn with_max_workers(mut self, max_workers: usize) -> Self {
        self.max_workers = max_workers;
        self
    }

    /// Sets the cooperative abort grace period.
    #[must_use]
    pub fn with_stop_grace(mut self, stop_grace: Duration) -> Self {
        self.stop_grace = stop_grace;
        self
    }
}

/// Failure to initialize a Monty runtime.
#[derive(Debug, Error)]
pub enum RuntimeInitError {
    /// The configured worker limit is zero.
    #[error("Monty runtime requires at least one worker slot")]
    ZeroWorkers,
    /// The Monty worker pool could not start.
    #[error("Monty worker pool initialization failed: {0}")]
    Pool(#[from] PoolError),
}

/// A validated program clock that pauses during approval waits.
#[derive(Clone)]
pub struct ProgramClock {
    inner: Arc<ProgramClockInner>,
}

struct ProgramClockInner {
    limit: Duration,
    started: Instant,
    state: Mutex<ClockState>,
    changed: watch::Sender<()>,
}

#[derive(Default)]
struct ClockState {
    pause_depth: u32,
    paused_since: Option<Instant>,
    paused_total: Duration,
}

impl ProgramClock {
    /// Starts a clock with the given wall-clock limit.
    #[must_use]
    pub fn new(limit: Duration) -> Self {
        let (changed, _receiver) = watch::channel(());
        Self {
            inner: Arc::new(ProgramClockInner {
                limit,
                started: Instant::now(),
                state: Mutex::new(ClockState::default()),
                changed,
            }),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, ClockState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Pauses the clock until the returned guard is dropped.
    pub fn pause(&self) -> PauseGuard {
        {
            let mut state = self.lock_state();
            if state.pause_depth == 0 {
                state.paused_since = Some(Instant::now());
            }
            state.pause_depth = state.pause_depth.saturating_add(1);
        }
        self.inner.changed.send_replace(());
        PauseGuard {
            clock: self.clone(),
        }
    }

    fn resume(&self) {
        {
            let mut state = self.lock_state();
            if state.pause_depth > 0 {
                state.pause_depth -= 1;
                if state.pause_depth == 0
                    && let Some(since) = state.paused_since.take()
                {
                    let now = Instant::now();
                    state.paused_total = state
                        .paused_total
                        .saturating_add(now.saturating_duration_since(since));
                }
            }
        }
        self.inner.changed.send_replace(());
    }

    /// Returns whether an approval or other pause currently stops the clock.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.lock_state().pause_depth > 0
    }

    /// Returns active wall time excluding paused intervals.
    #[must_use]
    pub fn active_elapsed(&self) -> Duration {
        let now = Instant::now();
        let state = self.lock_state();
        let elapsed = now.saturating_duration_since(self.inner.started);
        let elapsed = elapsed.saturating_sub(state.paused_total);
        match state.paused_since {
            Some(since) => elapsed.saturating_sub(now.saturating_duration_since(since)),
            None => elapsed,
        }
    }

    /// Returns the remaining active time before expiry.
    #[must_use]
    pub fn remaining(&self) -> Duration {
        self.inner.limit.saturating_sub(self.active_elapsed())
    }

    /// Returns whether the active time has reached the limit.
    #[must_use]
    pub fn expired(&self) -> bool {
        self.active_elapsed() >= self.inner.limit
    }

    /// Resolves once the active time reaches the limit while not paused.
    pub async fn wait_expired(&self) {
        let mut receiver = self.inner.changed.subscribe();
        loop {
            let paused = self.is_paused();
            let remaining = self.remaining();
            if !paused && remaining.is_zero() {
                return;
            }
            if paused {
                if receiver.changed().await.is_err() {
                    return;
                }
            } else {
                tokio::select! {
                    () = tokio::time::sleep(remaining) => {}
                    _ = receiver.changed() => {}
                }
            }
        }
    }
}

/// An RAII pause of a [`ProgramClock`].
#[must_use = "the clock resumes when this guard is dropped"]
pub struct PauseGuard {
    clock: ProgramClock,
}

impl Drop for PauseGuard {
    fn drop(&mut self) {
        self.clock.resume();
    }
}

#[derive(Clone)]
struct Signal {
    inner: Arc<watch::Sender<bool>>,
}

impl Signal {
    fn new() -> Self {
        let (sender, _receiver) = watch::channel(false);
        Self {
            inner: Arc::new(sender),
        }
    }

    fn fire(&self) {
        let _previous = self.inner.send_replace(true);
    }

    fn is_fired(&self) -> bool {
        *self.inner.borrow()
    }

    async fn wait(&self) {
        let mut receiver = self.inner.subscribe();
        if *receiver.borrow() {
            return;
        }
        while receiver.changed().await.is_ok() {
            if *receiver.borrow() {
                return;
            }
        }
    }
}

struct OutputInner {
    logs: String,
    used: u64,
    exceeded: bool,
}

struct OutputState {
    limit: u64,
    inner: Mutex<OutputInner>,
    exceeded: Signal,
}

impl OutputState {
    fn new(limit: u64) -> Self {
        Self {
            limit,
            inner: Mutex::new(OutputInner {
                logs: String::new(),
                used: 0,
                exceeded: false,
            }),
            exceeded: Signal::new(),
        }
    }

    fn push(&self, text: &str) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.exceeded {
            return;
        }
        let text_len = u64::try_from(text.len()).unwrap_or(u64::MAX);
        let remaining = self.limit.saturating_sub(inner.used);
        if text_len > remaining {
            let mut end = usize::try_from(remaining).unwrap_or(usize::MAX);
            end = end.min(text.len());
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            inner.logs.push_str(&text[..end]);
            inner.used = self.limit;
            inner.exceeded = true;
            drop(inner);
            self.exceeded.fire();
        } else {
            inner.logs.push_str(text);
            inner.used = inner.used.saturating_add(text_len);
        }
    }

    fn logs(&self) -> String {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .logs
            .clone()
    }

    fn is_exceeded(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .exceeded
    }

    async fn wait_exceeded(&self) {
        self.exceeded.wait().await;
    }
}

#[derive(Clone, Copy)]
enum TerminalCause {
    Abort,
    Timeout,
    OutputLimit,
    ToolCallLimit,
    Memory,
}

struct DriveEnd {
    outcome: RunOutcome,
    discard: bool,
    reset_reason: Option<ResetReason>,
    abort_message: Option<String>,
}

struct SessionWorker {
    checkout: Option<Checkout>,
    memory_mb: u64,
}

impl SessionWorker {
    fn new() -> Self {
        Self {
            checkout: None,
            memory_mb: 0,
        }
    }

    async fn discard(&mut self) {
        if let Some(checkout) = self.checkout.take() {
            let _exit_status = checkout.terminate().await;
        }
        self.memory_mb = 0;
    }
}

struct SessionSlot {
    run_lock: tokio::sync::Mutex<SessionWorker>,
    has_prior_state: AtomicBool,
    active_cancel: Mutex<Option<CancelToken>>,
    worker_pid: AtomicU32,
}

impl SessionSlot {
    fn new() -> Self {
        Self {
            run_lock: tokio::sync::Mutex::new(SessionWorker::new()),
            has_prior_state: AtomicBool::new(false),
            active_cancel: Mutex::new(None),
            worker_pid: AtomicU32::new(0),
        }
    }
}

struct ActiveRunGuard {
    slot: Arc<SessionSlot>,
}

impl ActiveRunGuard {
    fn new(slot: Arc<SessionSlot>, cancel: &CancelToken) -> Self {
        {
            let mut guard = slot
                .active_cancel
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard = Some(cancel.clone());
        }
        Self { slot }
    }
}

impl Drop for ActiveRunGuard {
    fn drop(&mut self) {
        let mut guard = self
            .slot
            .active_cancel
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
    }
}

struct ClockRegistration {
    clocks: Arc<Mutex<HashMap<SessionId, ProgramClock>>>,
    session: SessionId,
}

impl ClockRegistration {
    fn new(
        clocks: &Arc<Mutex<HashMap<SessionId, ProgramClock>>>,
        session: SessionId,
        clock: ProgramClock,
    ) -> Self {
        clocks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(session, clock);
        Self {
            clocks: Arc::clone(clocks),
            session,
        }
    }
}

impl Drop for ClockRegistration {
    fn drop(&mut self) {
        self.clocks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.session);
    }
}

/// Persistent crash-isolated Monty runtime implementing [`CodeRuntime`].
pub struct MontyRuntime {
    config: MontyRuntimeConfig,
    pool: Pool,
    sessions: Mutex<HashMap<SessionId, Arc<SessionSlot>>>,
    tools: RwLock<Vec<ToolDescriptor>>,
    clocks: Arc<Mutex<HashMap<SessionId, ProgramClock>>>,
}

impl MontyRuntime {
    /// Creates the worker pool and runtime.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeInitError`] when the worker limit is zero or the pool
    /// cannot start.
    pub async fn new(mut config: MontyRuntimeConfig) -> Result<Self, RuntimeInitError> {
        if config.max_workers == 0 {
            return Err(RuntimeInitError::ZeroWorkers);
        }
        normalize_tools(&mut config.tools);
        let mut pool_config = PoolConfig::subprocess(config.worker_binary.clone());
        pool_config.min_processes = 0;
        pool_config.max_processes = config.max_workers;
        pool_config.request_timeout = Some(max_program_timeout() + Duration::from_secs(5));
        pool_config.max_checkouts_per_worker = None;
        pool_config.stream_async_calls = false;
        pool_config.feed_duration_limit_grace = None;
        pool_config.turn_duration_limit_grace = None;
        let pool = Pool::new(pool_config).await?;
        let tools = config.tools.clone();
        Ok(Self {
            config,
            pool,
            sessions: Mutex::new(HashMap::new()),
            tools: RwLock::new(tools),
            clocks: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Cancels active runs, discards every checked-out session worker, and closes the pool.
    pub async fn close(&self) {
        let slots: Vec<Arc<SessionSlot>> = {
            let guard = self
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.values().map(Arc::clone).collect()
        };
        for slot in &slots {
            let active_cancel = slot
                .active_cancel
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(cancel) = active_cancel {
                cancel.cancel();
            }
        }
        for slot in &slots {
            let mut worker = slot.run_lock.lock().await;
            worker.discard().await;
            slot.worker_pid.store(0, Ordering::Release);
            slot.has_prior_state.store(false, Ordering::Release);
        }
        self.pool.close().await;
    }

    /// Replaces the active tool set and resets every session's worker.
    pub fn set_tools(&self, mut tools: Vec<ToolDescriptor>) {
        normalize_tools(&mut tools);
        let changed = {
            let mut guard = self
                .tools
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if *guard == tools {
                false
            } else {
                *guard = tools;
                true
            }
        };
        if changed {
            let sessions: Vec<SessionId> = {
                let guard = self
                    .sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.keys().copied().collect()
            };
            for session in sessions {
                self.reset_session(session, ResetReason::ToolSetChange);
            }
        }
    }

    /// Returns the PID of the session's current worker, if one is checked out.
    #[must_use]
    pub fn worker_pid(&self, session_id: SessionId) -> Option<u32> {
        let guard = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let slot = guard.get(&session_id)?;
        let pid = slot.worker_pid.load(Ordering::Acquire);
        (pid != 0).then_some(pid)
    }

    /// Returns whether the session's current worker holds program state from a prior run.
    #[must_use]
    pub fn has_prior_program_state(&self, session_id: SessionId) -> bool {
        let guard = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .get(&session_id)
            .is_some_and(|slot| slot.has_prior_state.load(Ordering::Acquire))
    }

    /// Returns the active program clock for a session, if a program is running.
    #[must_use]
    pub fn program_clock(&self, session_id: SessionId) -> Option<ProgramClock> {
        self.clocks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&session_id)
            .cloned()
    }

    /// Pauses the session's active program clock until the guard is dropped.
    ///
    /// Approval waits call this so time spent waiting for the user does not
    /// count against the program timeout. Returns [None] when no program is
    /// currently running for the session.
    #[must_use]
    pub fn pause_program_clock(&self, session_id: SessionId) -> Option<PauseGuard> {
        let clock = self.program_clock(session_id)?;
        Some(clock.pause())
    }

    fn session_slot(&self, session_id: SessionId) -> Arc<SessionSlot> {
        let mut guard = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            guard
                .entry(session_id)
                .or_insert_with(|| Arc::new(SessionSlot::new())),
        )
    }

    fn claim_reset(&self, slot: &SessionSlot, session_id: SessionId, reason: ResetReason) {
        let had_prior_state = slot.has_prior_state.swap(false, Ordering::AcqRel);
        if had_prior_state && let Some(sink) = &self.config.reset_sink {
            sink.worker_reset(session_id, reason);
        }
    }

    fn reset_session(&self, session_id: SessionId, reason: ResetReason) {
        let slot = {
            let mut guard = self
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.remove(&session_id)
        };
        let Some(slot) = slot else {
            return;
        };
        if let Some(cancel) = slot
            .active_cancel
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            cancel.cancel();
        }
        self.claim_reset(&slot, session_id, reason);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let slot = Arc::clone(&slot);
            drop(handle.spawn(async move {
                let mut worker = slot.run_lock.lock().await;
                worker.discard().await;
            }));
        } else {
            drop(slot);
        }
    }

    async fn create_checkout(&self, limits: &ValidatedLimits) -> Result<Checkout, PoolError> {
        let repl = ReplConfig {
            limits: Some(ResourceLimits {
                max_memory: Some(limits.max_memory_bytes_usize()),
                max_suspensions: usize::MAX,
                ..ResourceLimits::default()
            }),
            print_flush_interval: Some(Duration::ZERO),
            stream_async_calls: false,
            ..ReplConfig::default()
        };
        self.pool.checkout(&repl).await
    }

    async fn run_inner<'a>(
        &'a self,
        spec: RunSpec,
        bindings: &'a dyn BindingHost,
        cancel: CancelToken,
    ) -> RunOutcome {
        let limits = match ValidatedLimits::from_run_spec(&spec) {
            Ok(limits) => limits,
            Err(error) => {
                return RunOutcome::Failure {
                    kind: RunFailureKind::Protocol,
                    message: format!("invalid program limits: {error}"),
                    logs: String::new(),
                };
            }
        };
        let session_id = spec.state_owner;
        let slot = self.session_slot(session_id);
        let mut worker = slot.run_lock.lock().await;
        let _active_guard = ActiveRunGuard::new(Arc::clone(&slot), &cancel);
        let clock = ProgramClock::new(limits.timeout);
        let _clock_guard = ClockRegistration::new(&self.clocks, session_id, clock.clone());
        let tools = self
            .tools
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();

        if worker.checkout.is_some() && worker.memory_mb != limits.max_memory_mb {
            worker.discard().await;
            slot.worker_pid.store(0, Ordering::Release);
            self.claim_reset(&slot, session_id, ResetReason::ToolSetChange);
        }
        if worker.checkout.is_none() {
            match self.create_checkout(&limits).await {
                Ok(checkout) => {
                    if let Some(pid) = checkout.pid() {
                        slot.worker_pid.store(pid, Ordering::Release);
                    }
                    worker.checkout = Some(checkout);
                    worker.memory_mb = limits.max_memory_mb;
                }
                Err(error) => {
                    return RunOutcome::Failure {
                        kind: RunFailureKind::Protocol,
                        message: format!("failed to start Monty worker: {error}"),
                        logs: String::new(),
                    };
                }
            }
        }
        let Some(mut checkout) = worker.checkout.take() else {
            return RunOutcome::Failure {
                kind: RunFailureKind::Protocol,
                message: "Monty worker checkout was unavailable".to_owned(),
                logs: String::new(),
            };
        };
        let output = Arc::new(OutputState::new(limits.max_output_bytes));
        let memory_signal = Signal::new();
        let backstop = limits
            .max_memory_bytes()
            .saturating_add(PROCESS_MEMORY_BACKSTOP_HEADROOM);
        let monitor = spawn_memory_monitor(checkout.pid(), backstop, memory_signal.clone());
        let end = Box::pin(drive(
            &mut checkout,
            DriveParams {
                tools: &tools,
                spec: &spec,
                limits,
                bindings,
                cancel: &cancel,
                clock: &clock,
                output: &output,
                memory: &memory_signal,
                has_prior_state: &slot.has_prior_state,
            },
        ))
        .await;
        if let Some(monitor) = monitor {
            monitor.abort();
        }
        if end.discard {
            if let Some(message) = &end.abort_message {
                cooperative_abort(&mut checkout, message, self.config.stop_grace).await;
            }
            let _exit_status = checkout.terminate().await;
            slot.worker_pid.store(0, Ordering::Release);
            if let Some(reason) = end.reset_reason {
                self.claim_reset(&slot, session_id, reason);
            }
        } else {
            worker.checkout = Some(checkout);
        }
        end.outcome
    }
}

impl CodeRuntime for MontyRuntime {
    fn run<'a>(
        &'a self,
        spec: RunSpec,
        bindings: &'a dyn BindingHost,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = RunOutcome> + Send + 'a>> {
        Box::pin(self.run_inner(spec, bindings, cancel))
    }

    fn reset(&self, session_id: SessionId, reason: ResetReason) {
        self.reset_session(session_id, reason);
    }
}

fn normalize_tools(tools: &mut [ToolDescriptor]) {
    tools.sort_by(|left, right| left.name.cmp(&right.name));
}

/// Parses a `TOOL_ERROR <json>` envelope out of a caught exception message into its wire
/// record dict, or `None` when the message is not a Harutal tool-error envelope.
fn parse_tool_error_record(message: &str) -> MontyObject {
    let Some(json) = message.strip_prefix("TOOL_ERROR ") else {
        return MontyObject::none();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json.trim()) else {
        return MontyObject::none();
    };
    protocol::json_to_monty(&value, protocol::CONTROL_MAX_DEPTH)
        .unwrap_or_else(|_| MontyObject::none())
}

fn build_tools_input(tools: &[ToolDescriptor]) -> MontyObject {
    let mut namespaces: BTreeMap<String, Vec<(String, &ToolDescriptor)>> = BTreeMap::new();
    let mut root_tools: Vec<(String, &ToolDescriptor)> = Vec::new();
    for descriptor in tools {
        let name = descriptor.name.to_string();
        match name.split_once('.') {
            Some((namespace, leaf)) => {
                namespaces
                    .entry(namespace.to_owned())
                    .or_default()
                    .push((leaf.to_owned(), descriptor));
            }
            None => root_tools.push((name, descriptor)),
        }
    }
    let mut next_id = 2_u128;
    let mut attrs = Vec::new();
    for (namespace, entries) in namespaces {
        let mut ns_attrs = Vec::new();
        for (leaf, descriptor) in entries {
            ns_attrs.push((
                MontyObject::string(leaf),
                MontyObject::async_function(
                    descriptor.name.to_string(),
                    Some(descriptor.description.clone()),
                ),
            ));
        }
        let module =
            MontyObject::module(namespace.clone(), MontyUuid::from_u128(next_id), ns_attrs);
        next_id = next_id.saturating_add(1);
        attrs.push((MontyObject::string(namespace), module));
    }
    for (name, descriptor) in root_tools {
        attrs.push((
            MontyObject::string(name),
            MontyObject::async_function(
                descriptor.name.to_string(),
                Some(descriptor.description.clone()),
            ),
        ));
    }
    attrs.push((
        MontyObject::string("parse_tool_error"),
        MontyObject::function(
            "parse_tool_error",
            Some(
                "Parse a caught host-tool exception message (`str(err)`) into its wire record {code, message, details?}; returns None for any other message.".to_owned(),
            ),
        ),
    ));
    MontyObject::module("tools", MontyUuid::from_u128(1), attrs)
}

fn spawn_memory_monitor(
    pid: Option<u32>,
    backstop_bytes: u64,
    signal: Signal,
) -> Option<JoinHandle<()>> {
    let pid = pid?;
    Some(tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(50));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            if let Some(rss) = read_rss_bytes(pid)
                && rss > backstop_bytes
            {
                signal.fire();
                return;
            }
        }
    }))
}

fn read_rss_bytes(pid: u32) -> Option<u64> {
    let statm = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
    let resident_pages = statm.split_whitespace().nth(1)?.parse::<u64>().ok()?;
    Some(resident_pages.saturating_mul(4096))
}

async fn cooperative_abort(checkout: &mut Checkout, message: &str, grace: Duration) {
    let exception = MontyException::new(ExcType::Exception, Some(message.to_owned()));
    let request = pb::ClientRequest {
        traceparent: None,
        kind: Some(pb::client_request::Kind::AbortFeed(pb::AbortFeed {
            exception: Some((&exception).into()),
        })),
    };
    let mut on_event = |_event: &pb::WorkerEvent| -> PrintFuture { Box::pin(async {}) };
    let abort_future = checkout.turn_raw(&request, &mut on_event);
    let _outcome = tokio::time::timeout(grace, abort_future).await;
}

async fn race_turn<F: Future>(
    future: F,
    cancel: &CancelToken,
    clock: &ProgramClock,
    output: &OutputState,
    memory: &Signal,
) -> Result<F::Output, TerminalCause> {
    let mut future = std::pin::pin!(future);
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(TerminalCause::Abort),
        () = clock.wait_expired() => Err(TerminalCause::Timeout),
        () = output.wait_exceeded() => Err(TerminalCause::OutputLimit),
        () = memory.wait() => Err(TerminalCause::Memory),
        result = future.as_mut() => Ok(result),
    }
}

fn terminal_end(
    cause: TerminalCause,
    limits: ValidatedLimits,
    logs: String,
    abortable: bool,
) -> DriveEnd {
    let (kind, message, reset_reason) = match cause {
        TerminalCause::Abort => (
            RunFailureKind::Abort,
            "program aborted by Stop".to_owned(),
            ResetReason::Stop,
        ),
        TerminalCause::Timeout => (
            RunFailureKind::Timeout,
            format!(
                "program exceeded its {} ms timeout",
                limits.timeout.as_millis()
            ),
            ResetReason::Timeout,
        ),
        TerminalCause::OutputLimit => (
            RunFailureKind::OutputLimit,
            format!(
                "program output exceeded the {} byte limit",
                limits.max_output_bytes
            ),
            ResetReason::OutputLimit,
        ),
        TerminalCause::ToolCallLimit => (
            RunFailureKind::Exception,
            format!(
                "TOOL_CALL_LIMIT: tool call limit of {} exceeded",
                limits.max_tool_calls
            ),
            ResetReason::ToolCallLimit,
        ),
        TerminalCause::Memory => (
            RunFailureKind::Exception,
            format!(
                "MemoryError: worker exceeded the {} MiB memory limit",
                limits.max_memory_mb
            ),
            ResetReason::WorkerExit,
        ),
    };
    let abort_message = if abortable {
        Some(message.clone())
    } else {
        None
    };
    DriveEnd {
        outcome: RunOutcome::Failure {
            kind,
            message,
            logs,
        },
        discard: true,
        reset_reason: Some(reset_reason),
        abort_message,
    }
}

fn pool_error_end(error: &PoolError, logs: String) -> DriveEnd {
    let message = error.to_string();
    match error {
        PoolError::Runtime(exception) if exception.exc_type() == ExcType::MemoryError => DriveEnd {
            outcome: RunOutcome::Failure {
                kind: RunFailureKind::Exception,
                message: format!("MemoryError: {message}"),
                logs,
            },
            discard: true,
            reset_reason: Some(ResetReason::WorkerExit),
            abort_message: None,
        },
        PoolError::Runtime(_) => DriveEnd {
            outcome: RunOutcome::Failure {
                kind: RunFailureKind::Exception,
                message,
                logs,
            },
            discard: false,
            reset_reason: None,
            abort_message: None,
        },
        PoolError::Typing(_) => DriveEnd {
            outcome: RunOutcome::Failure {
                kind: RunFailureKind::Protocol,
                message,
                logs,
            },
            discard: false,
            reset_reason: None,
            abort_message: None,
        },
        PoolError::Crashed { .. } | PoolError::Finished => DriveEnd {
            outcome: RunOutcome::Failure {
                kind: RunFailureKind::WorkerExit,
                message,
                logs,
            },
            discard: true,
            reset_reason: Some(ResetReason::WorkerExit),
            abort_message: None,
        },
        PoolError::Timeout { .. } | PoolError::CpuLimit { .. } => DriveEnd {
            outcome: RunOutcome::Failure {
                kind: RunFailureKind::Timeout,
                message,
                logs,
            },
            discard: true,
            reset_reason: Some(ResetReason::Timeout),
            abort_message: None,
        },
        PoolError::Protocol(_)
        | PoolError::Exhausted
        | PoolError::Spawn(_)
        | PoolError::Configuration(_)
        | PoolError::Connect { .. }
        | PoolError::Refused { .. }
        | PoolError::Disconnected { .. }
        | PoolError::Shutdown { .. } => DriveEnd {
            outcome: RunOutcome::Failure {
                kind: RunFailureKind::Protocol,
                message,
                logs,
            },
            discard: true,
            reset_reason: Some(ResetReason::WorkerExit),
            abort_message: None,
        },
    }
}

struct PendingCall<'a> {
    future: Option<BindingFuture<'a>>,
    ready_error: Option<ToolError>,
}

struct CancelOnDrop {
    token: CancelToken,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.token.cancel();
    }
}

fn build_pending_call<'a>(
    function_name: &str,
    args: &monty_types::CallArgs,
    call_id: u32,
    tools: &[ToolDescriptor],
    limits: ValidatedLimits,
    bindings: &'a dyn BindingHost,
    child_cancel: &CancelToken,
) -> PendingCall<'a> {
    let Some(descriptor) = tools
        .iter()
        .find(|descriptor| descriptor.name.to_string() == function_name)
    else {
        return PendingCall {
            future: None,
            ready_error: Some(ToolError::Validation {
                message: format!("unknown tool '{function_name}'"),
            }),
        };
    };
    let arguments: CallArguments =
        match protocol::call_args_to_json(args, limits.max_control_message_bytes) {
            Ok(arguments) => arguments,
            Err(error) => {
                return PendingCall {
                    future: None,
                    ready_error: Some(ToolError::Validation {
                        message: error.to_string(),
                    }),
                };
            }
        };
    let call = match protocol::decode_tool_call(descriptor, &arguments) {
        Ok(call) => call,
        Err(error) => {
            return PendingCall {
                future: None,
                ready_error: Some(error),
            };
        }
    };
    let provider_call_id = match CallId::try_new(call_id.to_string()) {
        Ok(call_id) => call_id,
        Err(error) => {
            return PendingCall {
                future: None,
                ready_error: Some(ToolError::Validation {
                    message: format!("invalid tool call id: {error}"),
                }),
            };
        }
    };
    let cancel = child_cancel.clone();
    PendingCall {
        future: Some(Box::pin(bindings.invoke(provider_call_id, call, cancel))),
        ready_error: None,
    }
}

fn invalid_output_end(message: String, logs: String) -> DriveEnd {
    DriveEnd {
        outcome: RunOutcome::Failure {
            kind: RunFailureKind::InvalidOutput,
            message,
            logs,
        },
        discard: false,
        reset_reason: None,
        abort_message: None,
    }
}

struct DriveParams<'a> {
    tools: &'a [ToolDescriptor],
    spec: &'a RunSpec,
    limits: ValidatedLimits,
    bindings: &'a dyn BindingHost,
    cancel: &'a CancelToken,
    clock: &'a ProgramClock,
    output: &'a Arc<OutputState>,
    memory: &'a Signal,
    has_prior_state: &'a AtomicBool,
}

async fn drive<'a>(checkout: &mut Checkout, params: DriveParams<'a>) -> DriveEnd {
    let DriveParams {
        tools,
        spec,
        limits,
        bindings,
        cancel,
        clock,
        output,
        memory,
        has_prior_state,
    } = params;
    let child_cancel = CancelToken::new();
    let _cancel_guard = CancelOnDrop {
        token: child_cancel.clone(),
    };
    let mut pending: BTreeMap<u32, PendingCall<'a>> = BTreeMap::new();
    let mut order: Vec<u32> = Vec::new();
    let mut call_count: u32 = 0;

    let tools_module = build_tools_input(tools);
    let inputs = vec![("tools".to_owned(), tools_module)];
    let print_output = Arc::clone(output);
    let mut on_print = on_print_sync(move |_stream, text| print_output.push(text));

    let previous_state = has_prior_state.swap(true, Ordering::AcqRel);
    let feed_future = checkout.feed(
        spec.program.clone(),
        inputs,
        Vec::new(),
        false,
        &mut on_print,
    );
    let feed_result = race_turn(feed_future, cancel, clock, output, memory).await;
    let mut event = match feed_result {
        Ok(Ok(event)) => event,
        Ok(Err(error)) => {
            if !previous_state
                && let PoolError::Runtime(exception) = &error
                && exception.exc_type() == ExcType::SyntaxError
            {
                has_prior_state.store(false, Ordering::Release);
            }
            return pool_error_end(&error, output.logs());
        }
        Err(cause) => return terminal_end(cause, limits, output.logs(), false),
    };

    loop {
        match event {
            TurnEvent::Complete(value) => {
                let logs = output.logs();
                if output.is_exceeded() {
                    return terminal_end(TerminalCause::OutputLimit, limits, logs, false);
                }
                let log_bytes = u64::try_from(logs.len()).unwrap_or(u64::MAX);
                let remaining = limits.max_output_bytes.saturating_sub(log_bytes);
                let bounds = ConversionBounds::output(remaining);
                let program_value = match monty_to_program_value(&value, bounds) {
                    Ok(value) => value,
                    Err(ConversionError::SizeLimit { .. }) => {
                        return terminal_end(TerminalCause::OutputLimit, limits, logs, false);
                    }
                    Err(error) => {
                        return invalid_output_end(error.to_string(), logs);
                    }
                };
                let result_len = match encoded_program_value_len(&program_value) {
                    Ok(length) => length,
                    Err(error) => return invalid_output_end(error.to_string(), logs),
                };
                if log_bytes.saturating_add(result_len) > limits.max_output_bytes {
                    return terminal_end(TerminalCause::OutputLimit, limits, logs, false);
                }
                return DriveEnd {
                    outcome: RunOutcome::Success {
                        value: program_value,
                        logs,
                    },
                    discard: false,
                    reset_reason: None,
                    abort_message: None,
                };
            }
            TurnEvent::FunctionCall {
                function_name,
                args,
                call_id,
                ..
            } => {
                call_count = call_count.saturating_add(1);
                if call_count > limits.max_tool_calls {
                    return terminal_end(TerminalCause::ToolCallLimit, limits, output.logs(), true);
                }
                if function_name == "parse_tool_error" {
                    // A synchronous host helper on the `tools` module: turn a caught host-tool
                    // exception message back into its wire record without the model
                    // hand-parsing the `TOOL_ERROR <json>` envelope.
                    let message =
                        protocol::call_args_to_json(&args, limits.max_control_message_bytes)
                            .ok()
                            .and_then(|arguments| arguments.positional.first().cloned())
                            .and_then(|value| value.as_str().map(str::to_owned))
                            .unwrap_or_default();
                    let record = parse_tool_error_record(&message);
                    let resume = checkout.resume(ResumeValue::Return(record), &mut on_print);
                    match race_turn(resume, cancel, clock, output, memory).await {
                        Ok(Ok(next_event)) => event = next_event,
                        Ok(Err(error)) => return pool_error_end(&error, output.logs()),
                        Err(cause) => return terminal_end(cause, limits, output.logs(), false),
                    }
                    continue;
                }
                if function_name == "__import__" {
                    // Monty resolves `import x` itself, but `__import__("x")` arrives as a
                    // function call. Raise a synchronous `ModuleNotFoundError` so a feature
                    // probe (`try: __import__(name)`) does not see a host-tool coroutine and
                    // report every module as present.
                    let module =
                        protocol::call_args_to_json(&args, limits.max_control_message_bytes)
                            .ok()
                            .and_then(|arguments| arguments.positional.first().cloned())
                            .and_then(|value| value.as_str().map(str::to_owned))
                            .unwrap_or_else(|| "<unknown>".to_owned());
                    let exception = MontyException::new(
                        ExcType::ModuleNotFoundError,
                        Some(format!(
                            "No module named '{module}'; use an `import` statement for the modules this runtime provides"
                        )),
                    );
                    let resume = checkout.resume(ResumeValue::Error(exception), &mut on_print);
                    match race_turn(resume, cancel, clock, output, memory).await {
                        Ok(Ok(next_event)) => event = next_event,
                        Ok(Err(error)) => return pool_error_end(&error, output.logs()),
                        Err(cause) => return terminal_end(cause, limits, output.logs(), false),
                    }
                    continue;
                }
                let pending_call = build_pending_call(
                    &function_name,
                    &args,
                    call_id,
                    tools,
                    limits,
                    bindings,
                    &child_cancel,
                );
                pending.insert(call_id, pending_call);
                order.push(call_id);
                let resume_future = checkout.resume(ResumeValue::Future, &mut on_print);
                match race_turn(resume_future, cancel, clock, output, memory).await {
                    Ok(Ok(next_event)) => event = next_event,
                    Ok(Err(error)) => return pool_error_end(&error, output.logs()),
                    Err(cause) => return terminal_end(cause, limits, output.logs(), false),
                }
            }
            TurnEvent::ResolveFutures {
                pending_call_ids, ..
            } => {
                for id in &pending_call_ids {
                    if !pending.contains_key(id) {
                        return DriveEnd {
                            outcome: RunOutcome::Failure {
                                kind: RunFailureKind::Protocol,
                                message: format!("Monty requested unknown pending future id {id}"),
                                logs: output.logs(),
                            },
                            discard: true,
                            reset_reason: Some(ResetReason::WorkerExit),
                            abort_message: None,
                        };
                    }
                }
                let mut results: Vec<(u32, ResumeValue)> = Vec::new();
                let current_order: Vec<u32> = order.clone();
                for id in current_order {
                    if !pending_call_ids.contains(&id) {
                        continue;
                    }
                    let Some(mut call) = pending.remove(&id) else {
                        continue;
                    };
                    let outcome = if let Some(error) = call.ready_error.take() {
                        Err(error)
                    } else if let Some(future) = call.future.as_mut() {
                        match race_turn(&mut *future, cancel, clock, output, memory).await {
                            Ok(result) => result,
                            Err(cause) => {
                                child_cancel.cancel();
                                let _settled =
                                    tokio::time::timeout(BINDING_SETTLEMENT_GRACE, &mut *future)
                                        .await;
                                return terminal_end(cause, limits, output.logs(), true);
                            }
                        }
                    } else {
                        Err(ToolError::Io {
                            message: "pending tool call had no execution future".to_owned(),
                        })
                    };
                    if cancel.is_cancelled() {
                        child_cancel.cancel();
                        return terminal_end(TerminalCause::Abort, limits, output.logs(), true);
                    }
                    if clock.expired() {
                        child_cancel.cancel();
                        return terminal_end(TerminalCause::Timeout, limits, output.logs(), true);
                    }
                    if output.is_exceeded() {
                        child_cancel.cancel();
                        return terminal_end(
                            TerminalCause::OutputLimit,
                            limits,
                            output.logs(),
                            true,
                        );
                    }
                    if memory.is_fired() {
                        child_cancel.cancel();
                        return terminal_end(TerminalCause::Memory, limits, output.logs(), true);
                    }
                    match outcome {
                        Ok(output_value) => {
                            let converted = host_output_to_monty(
                                &output_value,
                                limits.max_control_message_bytes,
                            )
                            .map_err(|error| ToolError::Io {
                                message: format!(
                                    "tool result could not be returned to Python: {error}"
                                ),
                            });
                            let resume = match converted {
                                Ok(value) => ResumeValue::Return(value),
                                Err(error) => {
                                    ResumeValue::Error(tool_error_to_monty_exception(&error))
                                }
                            };
                            results.push((id, resume));
                        }
                        Err(error) => {
                            if matches!(error, ToolError::ToolCallLimit { .. }) {
                                child_cancel.cancel();
                                return terminal_end(
                                    TerminalCause::ToolCallLimit,
                                    limits,
                                    output.logs(),
                                    true,
                                );
                            }
                            results.push((
                                id,
                                ResumeValue::Error(tool_error_to_monty_exception(&error)),
                            ));
                        }
                    }
                }
                order.retain(|id| pending.contains_key(id));
                let resume_future = checkout.resume_futures(results, &mut on_print);
                match race_turn(resume_future, cancel, clock, output, memory).await {
                    Ok(Ok(next_event)) => event = next_event,
                    Ok(Err(error)) => return pool_error_end(&error, output.logs()),
                    Err(cause) => return terminal_end(cause, limits, output.logs(), false),
                }
            }
            TurnEvent::OsCall {
                call_id,
                allow_eager_await,
                system_sleep,
                ..
            } => {
                if let Some(delay) = system_sleep {
                    match race_turn(tokio::time::sleep(delay), cancel, clock, output, memory).await
                    {
                        Ok(()) => {}
                        Err(cause) => {
                            return terminal_end(cause, limits, output.logs(), true);
                        }
                    }
                    if allow_eager_await {
                        let response = checkout.resume_futures(
                            vec![(call_id, ResumeValue::Return(MontyObject::none()))],
                            &mut on_print,
                        );
                        match race_turn(response, cancel, clock, output, memory).await {
                            Ok(Ok(next_event)) => event = next_event,
                            Ok(Err(error)) => return pool_error_end(&error, output.logs()),
                            Err(cause) => {
                                return terminal_end(cause, limits, output.logs(), false);
                            }
                        }
                    } else {
                        let response = checkout
                            .resume(ResumeValue::Return(MontyObject::none()), &mut on_print);
                        match race_turn(response, cancel, clock, output, memory).await {
                            Ok(Ok(next_event)) => event = next_event,
                            Ok(Err(error)) => return pool_error_end(&error, output.logs()),
                            Err(cause) => {
                                return terminal_end(cause, limits, output.logs(), false);
                            }
                        }
                    }
                } else {
                    let response = checkout.resume(ResumeValue::NotHandled, &mut on_print);
                    match race_turn(response, cancel, clock, output, memory).await {
                        Ok(Ok(next_event)) => event = next_event,
                        Ok(Err(error)) => return pool_error_end(&error, output.logs()),
                        Err(cause) => return terminal_end(cause, limits, output.logs(), false),
                    }
                }
            }
            TurnEvent::NameLookup { .. } => {
                let response = checkout.resume_name_lookup(None::<MontyObject>, &mut on_print);
                match race_turn(response, cancel, clock, output, memory).await {
                    Ok(Ok(next_event)) => event = next_event,
                    Ok(Err(error)) => return pool_error_end(&error, output.logs()),
                    Err(cause) => return terminal_end(cause, limits, output.logs(), false),
                }
            }
        }
    }
}

/// Maximum bytes in one binding control message, re-exported for tests.
pub const CONTROL_MESSAGE_CAP: u64 = MAX_CONTROL_MESSAGE_BYTES;

#[cfg(test)]
mod tests {
    use harutal_core::content::ProgramValue;
    use harutal_core::ids::Sha256Digest;
    use harutal_core::tools::{
        FsReadArgs, FsReadOutput, HostToolCall, ParamSpec, RunLimits, ToolAnnotations,
        ToolDescriptor, ValueType,
    };
    use tokio::sync::Notify;

    use super::*;

    fn worker_binary() -> PathBuf {
        if let Ok(path) = std::env::var("HARUTAL_MONTY_WORKER_BIN") {
            return PathBuf::from(path);
        }
        if let Ok(path) = std::env::var("CARGO_BIN_EXE_harutal-monty-worker") {
            return PathBuf::from(path);
        }
        let executable = std::env::current_exe().unwrap();
        let mut directory = executable.parent();
        while let Some(path) = directory {
            let is_profile_dir = matches!(
                path.file_name().and_then(|name| name.to_str()),
                Some("debug" | "release")
            );
            if is_profile_dir {
                let candidate = path.join("harutal-monty-worker");
                if candidate.is_file() {
                    return candidate;
                }
            }
            directory = path.parent();
        }
        panic!("worker binary not built near {}", executable.display());
    }

    fn session(number: u128) -> SessionId {
        let text = format!("0190a5c0-0000-7000-8000-{number:012x}");
        serde_json::from_value(serde_json::Value::String(text)).unwrap()
    }

    fn fs_read_descriptor() -> ToolDescriptor {
        ToolDescriptor {
            name: harutal_core::ids::ToolName::try_new("fs.read".to_owned()).unwrap(),
            display_name: "Read file".to_owned(),
            description: "Read a file".to_owned(),
            params: vec![
                ParamSpec {
                    name: "path".to_owned(),
                    ty: ValueType::Str,
                    required: true,
                    description: "Path".to_owned(),
                },
                ParamSpec {
                    name: "offset".to_owned(),
                    ty: ValueType::Int,
                    required: false,
                    description: "Offset".to_owned(),
                },
                ParamSpec {
                    name: "limit".to_owned(),
                    ty: ValueType::Int,
                    required: false,
                    description: "Limit".to_owned(),
                },
            ],
            returns: ValueType::Any,
            annotations: ToolAnnotations::default(),
            version: "1".to_owned(),
        }
    }

    fn test_tools() -> Vec<ToolDescriptor> {
        vec![fs_read_descriptor()]
    }

    fn spec(session_id: SessionId, program: &str, timeout_ms: u64, limits: RunLimits) -> RunSpec {
        RunSpec {
            program: program.to_owned(),
            cwd: PathBuf::from("/workspace"),
            timeout: Duration::from_millis(timeout_ms),
            limits,
            state_owner: session_id,
        }
    }

    #[derive(Default)]
    struct ResetRecorder {
        events: Mutex<Vec<(SessionId, ResetReason)>>,
    }

    impl ResetRecorder {
        fn events(&self) -> Vec<(SessionId, ResetReason)> {
            self.events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    impl ResetSink for ResetRecorder {
        fn worker_reset(&self, session_id: SessionId, reason: ResetReason) {
            self.events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((session_id, reason));
        }
    }

    struct TestHost {
        calls: Arc<Mutex<Vec<HostToolCall>>>,
        started: Arc<Notify>,
        delay: Duration,
        fail_path: Option<String>,
        runtime: Option<Arc<MontyRuntime>>,
        session: SessionId,
        pause_clock: bool,
    }

    impl TestHost {
        fn new(session_id: SessionId) -> Self {
            Self {
                calls: Arc::new(Mutex::new(Vec::new())),
                started: Arc::new(Notify::new()),
                delay: Duration::ZERO,
                fail_path: None,
                runtime: None,
                session: session_id,
                pause_clock: false,
            }
        }

        fn with_delay(mut self, delay: Duration) -> Self {
            self.delay = delay;
            self
        }

        fn with_failure(mut self, path: &str) -> Self {
            self.fail_path = Some(path.to_owned());
            self
        }

        fn with_clock_pause(mut self, runtime: Arc<MontyRuntime>, session_id: SessionId) -> Self {
            self.runtime = Some(runtime);
            self.session = session_id;
            self.pause_clock = true;
            self
        }

        fn calls(&self) -> Vec<HostToolCall> {
            self.calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    impl BindingHost for TestHost {
        fn invoke(
            &self,
            _call_id: CallId,
            call: HostToolCall,
            cancel: CancelToken,
        ) -> Pin<Box<dyn Future<Output = Result<HostToolOutput, ToolError>> + Send + '_>> {
            let calls = Arc::clone(&self.calls);
            let started = Arc::clone(&self.started);
            let delay = self.delay;
            let fail_path = self.fail_path.clone();
            let runtime = self.runtime.clone();
            let session_id = self.session;
            let pause_clock = self.pause_clock;
            Box::pin(async move {
                calls
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(call.clone());
                started.notify_one();
                let _pause_guard = if pause_clock {
                    runtime
                        .as_ref()
                        .and_then(|runtime| runtime.pause_program_clock(session_id))
                } else {
                    None
                };
                if !delay.is_zero() {
                    tokio::select! {
                        () = tokio::time::sleep(delay) => {}
                        () = cancel.cancelled() => return Err(ToolError::Cancelled),
                    }
                }
                match call {
                    HostToolCall::FsRead(FsReadArgs { path, .. }) => {
                        if fail_path.as_deref() == Some(path.as_str()) {
                            return Err(ToolError::Validation {
                                message: format!("failed to read {path}"),
                            });
                        }
                        let content = format!("content:{path}");
                        Ok(HostToolOutput::FsRead(FsReadOutput {
                            content: content.clone(),
                            start_line: 1,
                            end_line: 1,
                            total_lines: 1,
                            truncated: false,
                            sha256: Sha256Digest::from_bytes(content.as_bytes()),
                        }))
                    }
                    _ => Err(ToolError::Validation {
                        message: "unsupported test call".to_owned(),
                    }),
                }
            })
        }
    }

    async fn wait_process_gone(pid: u32) -> bool {
        let path = format!("/proc/{pid}");
        for _ in 0..100 {
            if !std::path::Path::new(&path).exists() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    async fn wait_pid(runtime: &MontyRuntime, session_id: SessionId) -> u32 {
        for _ in 0..200 {
            if let Some(pid) = runtime.worker_pid(session_id) {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("worker pid never became visible");
    }

    async fn new_runtime(
        tools: Vec<ToolDescriptor>,
        reset_sink: Option<Arc<ResetRecorder>>,
    ) -> Arc<MontyRuntime> {
        let mut config = MontyRuntimeConfig::new(worker_binary())
            .with_tools(tools)
            .with_max_workers(8)
            .with_stop_grace(Duration::from_millis(500));
        if let Some(sink) = reset_sink {
            config = config.with_reset_sink(sink);
        }
        Arc::new(MontyRuntime::new(config).await.unwrap())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn persistent_state_and_tool_binding_protocol() {
        let runtime = new_runtime(test_tools(), None).await;
        let session_id = session(1);
        let host = TestHost::new(session_id);

        let first = runtime
            .run(
                spec(
                    session_id,
                    "x = 41\nprint('hello')\nx",
                    5_000,
                    RunLimits::default(),
                ),
                &host,
                CancelToken::new(),
            )
            .await;
        let RunOutcome::Success { value, logs } = first else {
            panic!("first program failed: {first:?}");
        };
        assert_eq!(value, Some(ProgramValue::Int(41)));
        assert_eq!(logs, "hello\n");
        let pid = runtime.worker_pid(session_id).unwrap();

        let second = runtime
            .run(
                spec(session_id, "x + 1", 5_000, RunLimits::default()),
                &host,
                CancelToken::new(),
            )
            .await;
        assert_eq!(
            second,
            RunOutcome::Success {
                value: Some(ProgramValue::Int(42)),
                logs: String::new(),
            }
        );
        assert_eq!(runtime.worker_pid(session_id), Some(pid));

        let third = runtime
            .run(
                spec(
                    session_id,
                    "import asyncio\nr = await tools.fs.read(path='a.txt')\nr['content']",
                    5_000,
                    RunLimits::default(),
                ),
                &host,
                CancelToken::new(),
            )
            .await;
        assert_eq!(
            third,
            RunOutcome::Success {
                value: Some(ProgramValue::Str("content:a.txt".to_owned())),
                logs: String::new(),
            }
        );
        assert_eq!(
            host.calls(),
            vec![HostToolCall::FsRead(FsReadArgs {
                path: "a.txt".to_owned(),
                offset: None,
                limit: None,
            })]
        );
        assert_eq!(runtime.worker_pid(session_id), Some(pid));
        runtime.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn parse_tool_error_returns_the_wire_record_for_a_caught_host_error() {
        let runtime = new_runtime(test_tools(), None).await;
        let session_id = session(6);
        let host = TestHost::new(session_id).with_failure("bad");
        let program = "record = None\ntry:\n    await tools.fs.read(path='bad')\nexcept Exception as err:\n    record = tools.parse_tool_error(str(err))\nplain = tools.parse_tool_error('not an envelope')\n[record['code'], record['message'], str(plain)]";
        let outcome = runtime
            .run(
                spec(session_id, program, 5_000, RunLimits::default()),
                &host,
                CancelToken::new(),
            )
            .await;
        match outcome {
            RunOutcome::Success {
                value: Some(ProgramValue::List(items)),
                ..
            } => {
                assert_eq!(
                    items[0],
                    ProgramValue::Str("VALIDATION".to_owned()),
                    "{items:?}"
                );
                let ProgramValue::Str(message) = &items[1] else {
                    panic!("expected message string: {items:?}");
                };
                assert!(message.contains("failed to read bad"), "{message}");
                assert_eq!(
                    items[2],
                    ProgramValue::Str("None".to_owned()),
                    "a non-envelope message parses to None: {items:?}"
                );
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
        runtime.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dunder_import_raises_module_not_found_without_reaching_the_host() {
        let runtime = new_runtime(test_tools(), None).await;
        let session_id = session(7);
        let host = TestHost::new(session_id);
        let program = "caught = ''\ntry:\n    __import__('enum')\nexcept ModuleNotFoundError as err:\n    caught = str(err)\ncaught";
        let outcome = runtime
            .run(
                spec(session_id, program, 5_000, RunLimits::default()),
                &host,
                CancelToken::new(),
            )
            .await;
        match outcome {
            RunOutcome::Success {
                value: Some(ProgramValue::Str(text)),
                ..
            } => {
                assert!(text.contains("No module named 'enum'"), "{text}");
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
        assert!(
            host.calls().is_empty(),
            "__import__ must not reach the host tool dispatcher"
        );
        runtime.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gather_serializes_calls_in_initiation_order_and_propagates_tool_errors() {
        let runtime = new_runtime(test_tools(), None).await;
        let session_id = session(2);
        let host = TestHost::new(session_id)
            .with_delay(Duration::from_millis(10))
            .with_failure("bad");

        let program = "import asyncio\nresults = await asyncio.gather(\n    tools.fs.read(path='a'),\n    tools.fs.read(path='b'),\n    tools.fs.read(path='c'),\n)\n[results[0]['content'], results[1]['content'], results[2]['content']]";
        let outcome = runtime
            .run(
                spec(session_id, program, 5_000, RunLimits::default()),
                &host,
                CancelToken::new(),
            )
            .await;
        assert_eq!(
            outcome,
            RunOutcome::Success {
                value: Some(ProgramValue::List(vec![
                    ProgramValue::Str("content:a".to_owned()),
                    ProgramValue::Str("content:b".to_owned()),
                    ProgramValue::Str("content:c".to_owned()),
                ])),
                logs: String::new(),
            }
        );
        let paths: Vec<String> = host
            .calls()
            .into_iter()
            .map(|call| match call {
                HostToolCall::FsRead(args) => args.path,
                _ => panic!("unexpected call"),
            })
            .collect();
        assert_eq!(paths, vec!["a", "b", "c"]);

        let program = "import asyncio\ncaught = ''\ntry:\n    await asyncio.gather(tools.fs.read(path='ok'), tools.fs.read(path='bad'))\nexcept Exception as err:\n    caught = str(err)\ncaught";
        let outcome = runtime
            .run(
                spec(session_id, program, 5_000, RunLimits::default()),
                &host,
                CancelToken::new(),
            )
            .await;
        let RunOutcome::Success { value, .. } = outcome else {
            panic!("caught gather error failed: {outcome:?}");
        };
        let Some(ProgramValue::Str(message)) = value else {
            panic!("expected caught error string");
        };
        assert!(message.starts_with("TOOL_ERROR "));
        assert!(message.contains("\"code\":\"VALIDATION\""));
        assert!(message.contains("failed to read bad"));
        let paths: Vec<String> = host
            .calls()
            .into_iter()
            .map(|call| match call {
                HostToolCall::FsRead(args) => args.path,
                _ => panic!("unexpected call"),
            })
            .collect();
        assert_eq!(paths, vec!["a", "b", "c", "ok", "bad"]);

        let program = "import asyncio\nasync def read(p):\n    r = await tools.fs.read(path=p)\n    return r['content']\nt1 = asyncio.create_task(read('t1'))\nt2 = asyncio.create_task(read('t2'))\nr1 = await t1\nr2 = await t2\n[r1, r2]";
        let outcome = runtime
            .run(
                spec(session_id, program, 5_000, RunLimits::default()),
                &host,
                CancelToken::new(),
            )
            .await;
        assert_eq!(
            outcome,
            RunOutcome::Success {
                value: Some(ProgramValue::List(vec![
                    ProgramValue::Str("content:t1".to_owned()),
                    ProgramValue::Str("content:t2".to_owned()),
                ])),
                logs: String::new(),
            }
        );
        runtime.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tool_validation_errors_are_catchable_and_counted() {
        let runtime = new_runtime(test_tools(), None).await;
        let session_id = session(3);
        let host = TestHost::new(session_id);
        let program = "caught = ''\ntry:\n    await tools.fs.read('positional')\nexcept Exception as err:\n    caught = str(err)\ncaught";
        let outcome = runtime
            .run(
                spec(session_id, program, 5_000, RunLimits::default()),
                &host,
                CancelToken::new(),
            )
            .await;
        let RunOutcome::Success { value, .. } = outcome else {
            panic!("positional validation failed: {outcome:?}");
        };
        let Some(ProgramValue::Str(message)) = value else {
            panic!("expected validation error string");
        };
        assert!(message.starts_with("TOOL_ERROR "));
        assert!(message.contains("\"code\":\"VALIDATION\""));
        assert!(host.calls().is_empty());
        runtime.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn approval_clock_pause_extends_timeout() {
        let runtime = new_runtime(test_tools(), None).await;
        let session_id = session(4);
        let host = TestHost::new(session_id)
            .with_delay(Duration::from_millis(900))
            .with_clock_pause(Arc::clone(&runtime), session_id);
        let started = std::time::Instant::now();
        let outcome = runtime
            .run(
                spec(
                    session_id,
                    "await tools.fs.read(path='slow')",
                    500,
                    RunLimits::default(),
                ),
                &host,
                CancelToken::new(),
            )
            .await;
        assert!(
            matches!(outcome, RunOutcome::Success { .. }),
            "approval wait should pause the timeout: {outcome:?}"
        );
        assert!(started.elapsed() >= Duration::from_millis(800));

        let other_session = session(5);
        let slow_host = TestHost::new(other_session).with_delay(Duration::from_millis(900));
        let outcome = runtime
            .run(
                spec(
                    other_session,
                    "await tools.fs.read(path='slow')",
                    200,
                    RunLimits::default(),
                ),
                &slow_host,
                CancelToken::new(),
            )
            .await;
        assert!(
            matches!(
                outcome,
                RunOutcome::Failure {
                    kind: RunFailureKind::Timeout,
                    ..
                }
            ),
            "unpaused wait should time out: {outcome:?}"
        );
        runtime.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tool_call_limit_rejects_new_calls_and_resets_once() {
        let recorder = Arc::new(ResetRecorder::default());
        let runtime = new_runtime(test_tools(), Some(Arc::clone(&recorder))).await;
        let session_id = session(6);
        let host = TestHost::new(session_id);
        let limits = RunLimits {
            max_tool_calls: 2,
            ..RunLimits::default()
        };
        let program = "caught = False\nfor i in range(3):\n    try:\n        await tools.fs.read(path='a')\n    except Exception:\n        caught = True\ncaught";
        let outcome = runtime
            .run(
                spec(session_id, program, 5_000, limits),
                &host,
                CancelToken::new(),
            )
            .await;
        let RunOutcome::Failure { kind, message, .. } = outcome else {
            panic!("tool call limit should fail: {outcome:?}");
        };
        assert_eq!(kind, RunFailureKind::Exception);
        assert!(
            message.starts_with("TOOL_CALL_LIMIT"),
            "message was {message}"
        );
        assert_eq!(host.calls().len(), 2);
        assert_eq!(
            recorder.events(),
            vec![(session_id, ResetReason::ToolCallLimit)]
        );

        runtime.reset(session_id, ResetReason::ToolCallLimit);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            recorder.events(),
            vec![(session_id, ResetReason::ToolCallLimit)]
        );

        let fresh = runtime
            .run(
                spec(session_id, "1 + 1", 5_000, RunLimits::default()),
                &host,
                CancelToken::new(),
            )
            .await;
        assert_eq!(
            fresh,
            RunOutcome::Success {
                value: Some(ProgramValue::Int(2)),
                logs: String::new(),
            }
        );
        assert_eq!(recorder.events().len(), 1);
        let pid = runtime.worker_pid(session_id).unwrap();

        runtime.reset(session_id, ResetReason::Stop);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            recorder.events(),
            vec![
                (session_id, ResetReason::ToolCallLimit),
                (session_id, ResetReason::Stop)
            ]
        );
        assert!(
            wait_process_gone(pid).await,
            "worker pid {pid} survived reset"
        );
        runtime.reset(session_id, ResetReason::Stop);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(recorder.events().len(), 2);
        runtime.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn timeout_kills_worker_and_no_process_survives() {
        let recorder = Arc::new(ResetRecorder::default());
        let runtime = new_runtime(Vec::new(), Some(Arc::clone(&recorder))).await;
        let session_id = session(7);
        let host = TestHost::new(session_id);
        let runtime_clone = Arc::clone(&runtime);
        let handle = tokio::spawn(async move {
            runtime_clone
                .run(
                    spec(
                        session_id,
                        "while True:\n    pass",
                        150,
                        RunLimits::default(),
                    ),
                    &host,
                    CancelToken::new(),
                )
                .await
        });
        let pid = wait_pid(&runtime, session_id).await;
        let outcome = handle.await.unwrap();
        assert!(
            matches!(
                outcome,
                RunOutcome::Failure {
                    kind: RunFailureKind::Timeout,
                    ..
                }
            ),
            "expected timeout, got {outcome:?}"
        );
        assert!(
            wait_process_gone(pid).await,
            "worker pid {pid} survived timeout"
        );
        assert_eq!(recorder.events(), vec![(session_id, ResetReason::Timeout)]);
        runtime.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_cancels_pending_call_and_kills_worker() {
        let recorder = Arc::new(ResetRecorder::default());
        let runtime = new_runtime(test_tools(), Some(Arc::clone(&recorder))).await;
        let session_id = session(8);
        let host = TestHost::new(session_id).with_delay(Duration::from_secs(5));
        let started = Arc::clone(&host.started);
        let cancel = CancelToken::new();
        let cancel_clone = cancel.clone();
        let runtime_clone = Arc::clone(&runtime);
        let handle = tokio::spawn(async move {
            runtime_clone
                .run(
                    spec(
                        session_id,
                        "await tools.fs.read(path='slow')",
                        10_000,
                        RunLimits::default(),
                    ),
                    &host,
                    cancel_clone,
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .expect("host call never started");
        let pid = runtime.worker_pid(session_id).unwrap();
        cancel.cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("stop did not complete")
            .unwrap();
        assert!(
            matches!(
                outcome,
                RunOutcome::Failure {
                    kind: RunFailureKind::Abort,
                    ..
                }
            ),
            "expected abort, got {outcome:?}"
        );
        assert!(
            wait_process_gone(pid).await,
            "worker pid {pid} survived stop"
        );
        assert_eq!(recorder.events(), vec![(session_id, ResetReason::Stop)]);
        runtime.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn close_cancels_active_run_and_discards_worker() {
        let recorder = Arc::new(ResetRecorder::default());
        let runtime = new_runtime(test_tools(), Some(Arc::clone(&recorder))).await;
        let session_id = session(21);
        let host = TestHost::new(session_id).with_delay(Duration::from_secs(5));
        let started = Arc::clone(&host.started);
        let runtime_clone = Arc::clone(&runtime);
        let handle = tokio::spawn(async move {
            runtime_clone
                .run(
                    spec(
                        session_id,
                        "await tools.fs.read(path='slow')",
                        10_000,
                        RunLimits::default(),
                    ),
                    &host,
                    CancelToken::new(),
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .expect("host call never started");
        let pid = runtime.worker_pid(session_id).unwrap();
        tokio::time::timeout(Duration::from_secs(3), runtime.close())
            .await
            .expect("close must cancel the active run promptly");
        let outcome = tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("active run did not settle after close")
            .unwrap();
        assert!(
            matches!(
                outcome,
                RunOutcome::Failure {
                    kind: RunFailureKind::Abort,
                    ..
                }
            ),
            "expected abort, got {outcome:?}"
        );
        assert!(
            wait_process_gone(pid).await,
            "worker pid {pid} survived close"
        );
        assert_eq!(runtime.worker_pid(session_id), None);
        assert!(!runtime.has_prior_program_state(session_id));
        assert_eq!(recorder.events(), vec![(session_id, ResetReason::Stop)]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn close_discards_idle_worker_without_reset_event() {
        let recorder = Arc::new(ResetRecorder::default());
        let runtime = new_runtime(Vec::new(), Some(Arc::clone(&recorder))).await;
        let session_id = session(22);
        let host = TestHost::new(session_id);
        let outcome = runtime
            .run(
                spec(session_id, "1 + 1", 5_000, RunLimits::default()),
                &host,
                CancelToken::new(),
            )
            .await;
        assert!(
            matches!(outcome, RunOutcome::Success { .. }),
            "expected success, got {outcome:?}"
        );
        let pid = runtime.worker_pid(session_id).unwrap();
        assert!(runtime.has_prior_program_state(session_id));
        runtime.close().await;
        assert!(
            wait_process_gone(pid).await,
            "worker pid {pid} survived close"
        );
        assert_eq!(runtime.worker_pid(session_id), None);
        assert!(!runtime.has_prior_program_state(session_id));
        assert!(
            recorder.events().is_empty(),
            "close must not emit runtime/reset events"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn output_limit_stops_runaway_logging() {
        let recorder = Arc::new(ResetRecorder::default());
        let runtime = new_runtime(Vec::new(), Some(Arc::clone(&recorder))).await;
        let session_id = session(9);
        let host = TestHost::new(session_id);
        let limits = RunLimits {
            max_output_bytes: 128,
            ..RunLimits::default()
        };
        let program = "for i in range(10000):\n    print('x' * 20)";
        let outcome = runtime
            .run(
                spec(session_id, program, 5_000, limits),
                &host,
                CancelToken::new(),
            )
            .await;
        let RunOutcome::Failure { kind, logs, .. } = outcome else {
            panic!("output limit should fail: {outcome:?}");
        };
        assert_eq!(kind, RunFailureKind::OutputLimit);
        assert!(logs.len() <= 128);
        assert_eq!(
            recorder.events(),
            vec![(session_id, ResetReason::OutputLimit)]
        );
        runtime.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_crash_reports_worker_exit_and_resets() {
        let recorder = Arc::new(ResetRecorder::default());
        let runtime = new_runtime(Vec::new(), Some(Arc::clone(&recorder))).await;
        let session_id = session(10);
        let host = TestHost::new(session_id);
        let runtime_clone = Arc::clone(&runtime);
        let handle = tokio::spawn(async move {
            runtime_clone
                .run(
                    spec(
                        session_id,
                        "while True:\n    pass",
                        5_000,
                        RunLimits::default(),
                    ),
                    &host,
                    CancelToken::new(),
                )
                .await
        });
        let pid = wait_pid(&runtime, session_id).await;
        let kill_result = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(i32::try_from(pid).unwrap()),
            nix::sys::signal::Signal::SIGKILL,
        );
        assert!(kill_result.is_ok());
        let outcome = tokio::time::timeout(Duration::from_secs(3), handle)
            .await
            .expect("crash did not surface")
            .unwrap();
        assert!(
            matches!(
                outcome,
                RunOutcome::Failure {
                    kind: RunFailureKind::WorkerExit,
                    ..
                }
            ),
            "expected worker exit, got {outcome:?}"
        );
        assert!(
            wait_process_gone(pid).await,
            "worker pid {pid} survived crash"
        );
        assert_eq!(
            recorder.events(),
            vec![(session_id, ResetReason::WorkerExit)]
        );
        runtime.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn invalid_output_keeps_worker_and_does_not_reset() {
        let recorder = Arc::new(ResetRecorder::default());
        let runtime = new_runtime(Vec::new(), Some(Arc::clone(&recorder))).await;
        let session_id = session(11);
        let host = TestHost::new(session_id);
        let outcome = runtime
            .run(
                spec(session_id, "b'bytes'", 5_000, RunLimits::default()),
                &host,
                CancelToken::new(),
            )
            .await;
        assert!(
            matches!(
                outcome,
                RunOutcome::Failure {
                    kind: RunFailureKind::InvalidOutput,
                    ..
                }
            ),
            "expected invalid output, got {outcome:?}"
        );
        let pid = runtime.worker_pid(session_id).unwrap();
        assert!(recorder.events().is_empty());
        let next = runtime
            .run(
                spec(session_id, "1 + 2", 5_000, RunLimits::default()),
                &host,
                CancelToken::new(),
            )
            .await;
        assert_eq!(
            next,
            RunOutcome::Success {
                value: Some(ProgramValue::Int(3)),
                logs: String::new(),
            }
        );
        assert_eq!(runtime.worker_pid(session_id), Some(pid));
        runtime.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn memory_limit_is_enforced() {
        let recorder = Arc::new(ResetRecorder::default());
        let runtime = new_runtime(Vec::new(), Some(Arc::clone(&recorder))).await;
        let session_id = session(12);
        let host = TestHost::new(session_id);
        let limits = RunLimits {
            max_memory_mb: 16,
            ..RunLimits::default()
        };
        let program = "x = 'a' * (64 * 1024 * 1024)\nlen(x)";
        let outcome = runtime
            .run(
                spec(session_id, program, 5_000, limits),
                &host,
                CancelToken::new(),
            )
            .await;
        let RunOutcome::Failure { kind, message, .. } = outcome else {
            panic!("memory limit should fail: {outcome:?}");
        };
        assert_eq!(kind, RunFailureKind::Exception);
        assert!(
            message.to_lowercase().contains("memory"),
            "unexpected memory failure message: {message}"
        );
        assert_eq!(
            recorder.events(),
            vec![(session_id, ResetReason::WorkerExit)]
        );
        runtime.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn idle_eviction_and_tool_set_change_reset_exactly_once() {
        let recorder = Arc::new(ResetRecorder::default());
        let runtime = new_runtime(test_tools(), Some(Arc::clone(&recorder))).await;
        let session_id = session(13);
        let host = TestHost::new(session_id);

        let outcome = runtime
            .run(
                spec(session_id, "x = 1", 5_000, RunLimits::default()),
                &host,
                CancelToken::new(),
            )
            .await;
        assert!(matches!(outcome, RunOutcome::Success { .. }));
        let pid = runtime.worker_pid(session_id).unwrap();
        runtime.reset(session_id, ResetReason::IdleEviction);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            recorder.events(),
            vec![(session_id, ResetReason::IdleEviction)]
        );
        assert!(
            wait_process_gone(pid).await,
            "worker pid {pid} survived eviction"
        );
        runtime.reset(session_id, ResetReason::IdleEviction);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(recorder.events().len(), 1);

        let outcome = runtime
            .run(
                spec(session_id, "x = 2", 5_000, RunLimits::default()),
                &host,
                CancelToken::new(),
            )
            .await;
        assert!(matches!(outcome, RunOutcome::Success { .. }));
        let pid = runtime.worker_pid(session_id).unwrap();
        runtime.set_tools(test_tools());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(recorder.events().len(), 1);
        assert_eq!(runtime.worker_pid(session_id), Some(pid));

        let mut changed = test_tools();
        changed.push(ToolDescriptor {
            name: harutal_core::ids::ToolName::try_new("fs.list".to_owned()).unwrap(),
            display_name: "List directory".to_owned(),
            description: "List a directory".to_owned(),
            params: Vec::new(),
            returns: ValueType::Any,
            annotations: ToolAnnotations::default(),
            version: "1".to_owned(),
        });
        runtime.set_tools(changed.clone());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            recorder.events(),
            vec![
                (session_id, ResetReason::IdleEviction),
                (session_id, ResetReason::ToolSetChange)
            ]
        );
        assert!(
            wait_process_gone(pid).await,
            "worker pid {pid} survived tool change"
        );
        runtime.set_tools(changed);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(recorder.events().len(), 2);
        runtime.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn taskgroup_reports_explicit_unsupported_feature_error() {
        let recorder = Arc::new(ResetRecorder::default());
        let runtime = new_runtime(Vec::new(), Some(Arc::clone(&recorder))).await;
        let session_id = session(14);
        let host = TestHost::new(session_id);
        let program = "import asyncio\nasyncio.TaskGroup";
        let outcome = runtime
            .run(
                spec(session_id, program, 5_000, RunLimits::default()),
                &host,
                CancelToken::new(),
            )
            .await;
        let RunOutcome::Failure { kind, message, .. } = outcome else {
            panic!("TaskGroup must fail as unsupported: {outcome:?}");
        };
        assert_eq!(kind, RunFailureKind::Exception);
        assert!(
            message.contains("TaskGroup"),
            "TaskGroup failure must name the missing capability: {message}"
        );
        assert!(
            message.contains("AttributeError")
                || message.contains("no attribute")
                || message.to_lowercase().contains("unsupported"),
            "TaskGroup failure must be explicit: {message}"
        );
        assert!(recorder.events().is_empty());
        let pid = runtime.worker_pid(session_id).unwrap();
        let next = runtime
            .run(
                spec(session_id, "1 + 1", 5_000, RunLimits::default()),
                &host,
                CancelToken::new(),
            )
            .await;
        assert_eq!(
            next,
            RunOutcome::Success {
                value: Some(ProgramValue::Int(2)),
                logs: String::new(),
            }
        );
        assert_eq!(runtime.worker_pid(session_id), Some(pid));
        runtime.close().await;
    }
}
