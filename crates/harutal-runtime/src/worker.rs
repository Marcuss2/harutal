//! Persistent crash-isolated Monty checkout ownership and host-call driving.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use harutal_core::error::ToolError;
use harutal_core::events::{OutputStream, ResetReason};
use harutal_core::ids::{CallId, SessionId};
use harutal_core::memory::MemoryCapture;
use harutal_core::tools::{HostToolOutput, RunFailureKind, RunOutcome, RunSpec, ToolDescriptor};
use harutal_core::traits::{BindingHost, CancelToken, CodeRuntime, ProgramOutputSink};
use monty_pool::{
    Checkout, Pool, PoolConfig, PoolError, PrintFuture, ReplConfig, ResumeValue, TurnEvent,
    on_print_sync,
};
use monty_proto::pb;
use monty_types::{ExcType, MontyException, MontyObject, MontyUuid, PrintStream, ResourceLimits};
use thiserror::Error;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::limits::{MAX_CONTROL_MESSAGE_BYTES, ValidatedLimits, max_program_timeout};
use crate::protocol::{
    self, CallArguments, ConversionBounds, ConversionError, encoded_program_value_len,
    host_output_to_monty_with_blobs, json_to_monty, memory_sync_inputs, monty_to_memory_capture,
    monty_to_program_value, tool_error_to_monty_exception,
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

    /// Appends `text` within the output cap and returns the accepted prefix.
    ///
    /// Returns `None` once the cap is exceeded or no bytes remain, so live output mirrors the
    /// captured logs exactly and never writes beyond the configured program output limit.
    fn push(&self, text: &str) -> Option<String> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.exceeded {
            return None;
        }
        let text_len = u64::try_from(text.len()).unwrap_or(u64::MAX);
        let remaining = self.limit.saturating_sub(inner.used);
        if text_len > remaining {
            let mut end = usize::try_from(remaining).unwrap_or(usize::MAX);
            end = end.min(text.len());
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            let accepted = text[..end].to_owned();
            inner.logs.push_str(&accepted);
            inner.used = self.limit;
            inner.exceeded = true;
            drop(inner);
            self.exceeded.fire();
            (!accepted.is_empty()).then_some(accepted)
        } else {
            inner.logs.push_str(text);
            inner.used = inner.used.saturating_add(text_len);
            Some(text.to_owned())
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

    /// Evicts one idle session's checked-out Monty worker, discarding its process while keeping
    /// durable `memory.session` / `context` in the session log for transparent respawn.
    ///
    /// Returns `true` when a worker was checked out and is being discarded.
    pub fn evict_session(&self, session_id: SessionId) -> bool {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        let slot = {
            let mut guard = self
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(existing) = guard.get(&session_id) else {
                return false;
            };
            if existing
                .active_cancel
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_some()
            {
                return false;
            }
            let Ok(run_guard) = existing.run_lock.try_lock() else {
                return false;
            };
            drop(run_guard);
            guard.remove(&session_id)
        };
        let Some(slot) = slot else {
            return false;
        };
        self.claim_reset(&slot, session_id, ResetReason::IdleEviction);
        let slot = Arc::clone(&slot);
        drop(handle.spawn(async move {
            let mut worker = slot.run_lock.lock().await;
            worker.discard().await;
            slot.worker_pid.store(0, Ordering::Release);
            slot.has_prior_state.store(false, Ordering::Release);
        }));
        true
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
            // Coalesce bursts into bounded live chunks; the worker still flushes before every
            // suspension and turn end, so live output is never delayed past a wait.
            print_flush_interval: None,
            stream_async_calls: false,
            ..ReplConfig::default()
        };
        self.pool.checkout(&repl).await
    }

    async fn run_inner<'a>(
        &'a self,
        spec: RunSpec,
        bindings: &'a dyn BindingHost,
        output_sink: Option<&'a dyn ProgramOutputSink>,
        cancel: CancelToken,
    ) -> (RunOutcome, Option<MemoryCapture>) {
        let limits = match ValidatedLimits::from_run_spec(&spec) {
            Ok(limits) => limits,
            Err(error) => {
                return (
                    RunOutcome::Failure {
                        kind: RunFailureKind::Protocol,
                        message: format!("invalid program limits: {error}"),
                        logs: String::new(),
                    },
                    None,
                );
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
                    return (
                        RunOutcome::Failure {
                            kind: RunFailureKind::Protocol,
                            message: format!("failed to start Monty worker: {error}"),
                            logs: String::new(),
                        },
                        None,
                    );
                }
            }
        }
        let Some(mut checkout) = worker.checkout.take() else {
            return (
                RunOutcome::Failure {
                    kind: RunFailureKind::Protocol,
                    message: "Monty worker checkout was unavailable".to_owned(),
                    logs: String::new(),
                },
                None,
            );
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
                output_sink,
                memory: &memory_signal,
                has_prior_state: &slot.has_prior_state,
            },
        ))
        .await;
        if let Some(monitor) = monitor {
            monitor.abort();
        }
        let capture = if end.discard {
            if let Some(message) = &end.abort_message {
                cooperative_abort(&mut checkout, message, self.config.stop_grace).await;
            }
            let _exit_status = checkout.terminate().await;
            slot.worker_pid.store(0, Ordering::Release);
            if let Some(reason) = end.reset_reason {
                self.claim_reset(&slot, session_id, reason);
            }
            None
        } else {
            let should_capture = matches!(
                end.outcome,
                RunOutcome::Success { .. }
                    | RunOutcome::Failure {
                        kind: RunFailureKind::Exception,
                        ..
                    }
            );
            let capture = if should_capture {
                Box::pin(capture_memory_session(
                    &mut checkout,
                    spec.memory.max_depth,
                    limits,
                    &cancel,
                    &clock,
                    &output,
                    &memory_signal,
                ))
                .await
            } else {
                None
            };
            worker.checkout = Some(checkout);
            capture
        };
        (end.outcome, capture)
    }
}

impl CodeRuntime for MontyRuntime {
    fn run<'a>(
        &'a self,
        spec: RunSpec,
        bindings: &'a dyn BindingHost,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = RunOutcome> + Send + 'a>> {
        Box::pin(async move {
            Box::pin(self.run_inner(spec, bindings, None, cancel))
                .await
                .0
        })
    }

    fn run_with_output<'a>(
        &'a self,
        spec: RunSpec,
        bindings: &'a dyn BindingHost,
        output: Option<&'a dyn ProgramOutputSink>,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = RunOutcome> + Send + 'a>> {
        Box::pin(async move {
            Box::pin(self.run_inner(spec, bindings, output, cancel))
                .await
                .0
        })
    }

    fn run_with_memory<'a>(
        &'a self,
        spec: RunSpec,
        bindings: &'a dyn BindingHost,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = (RunOutcome, Option<MemoryCapture>)> + Send + 'a>> {
        Box::pin(self.run_inner(spec, bindings, None, cancel))
    }

    fn run_with_output_and_memory<'a>(
        &'a self,
        spec: RunSpec,
        bindings: &'a dyn BindingHost,
        output: Option<&'a dyn ProgramOutputSink>,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = (RunOutcome, Option<MemoryCapture>)> + Send + 'a>> {
        Box::pin(self.run_inner(spec, bindings, output, cancel))
    }

    fn reset(&self, session_id: SessionId, reason: ResetReason) {
        self.reset_session(session_id, reason);
    }

    fn evict_session(&self, session_id: SessionId) -> bool {
        Self::evict_session(self, session_id)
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
        PoolError::Runtime(exception) => {
            let message = if exception.exc_type() == ExcType::ModuleNotFoundError
                && !message.contains("Available Monty stdlib imports:")
            {
                format!(
                    "{message}\nAvailable Monty stdlib imports: annotationlib, asyncio, base64, binascii, bisect, collections, copy, csv, dataclasses, datetime, decimal, fnmatch, functools, hashlib, itertools, json, math, os (path only), os.path, pathlib, random, re, statistics, sys, time, tomllib, typing, unicodedata."
                )
            } else {
                message
            };
            DriveEnd {
                outcome: RunOutcome::Failure {
                    kind: RunFailureKind::Exception,
                    message,
                    logs,
                },
                discard: false,
                reset_reason: None,
                abort_message: None,
            }
        }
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
    concurrent: bool,
}

async fn drive_concurrent_batch<'a>(
    batch_calls: Vec<(u32, PendingCall<'a>)>,
    cancel: &CancelToken,
    clock: &ProgramClock,
    output: &OutputState,
    memory: &Signal,
    child_cancel: &CancelToken,
    limits: ValidatedLimits,
) -> Result<Vec<(u32, Result<HostToolOutput, ToolError>)>, DriveEnd> {
    let mut ids = Vec::with_capacity(batch_calls.len());
    let mut futures: Vec<Option<BindingFuture<'a>>> = Vec::with_capacity(batch_calls.len());
    let mut slots: Vec<Option<Result<HostToolOutput, ToolError>>> =
        Vec::with_capacity(batch_calls.len());
    for (id, mut call) in batch_calls {
        ids.push(id);
        if let Some(error) = call.ready_error.take() {
            futures.push(None);
            slots.push(Some(Err(error)));
        } else if let Some(future) = call.future.take() {
            futures.push(Some(future));
            slots.push(None);
        } else {
            futures.push(None);
            slots.push(Some(Err(ToolError::Io {
                message: "pending tool call had no execution future".to_owned(),
            })));
        }
    }
    let join_all = std::future::poll_fn(|cx| {
        let mut all_done = true;
        for (slot, fut_opt) in slots.iter_mut().zip(futures.iter_mut()) {
            if slot.is_some() {
                continue;
            }
            if let Some(fut) = fut_opt.as_mut() {
                match fut.as_mut().poll(cx) {
                    std::task::Poll::Ready(result) => {
                        *slot = Some(result);
                        *fut_opt = None;
                    }
                    std::task::Poll::Pending => {
                        all_done = false;
                    }
                }
            }
        }
        if all_done {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    });
    match race_turn(join_all, cancel, clock, output, memory).await {
        Ok(()) => {}
        Err(cause) => {
            child_cancel.cancel();
            let settle_all = std::future::poll_fn(|cx| {
                let mut all_done = true;
                for fut_opt in &mut futures {
                    if let Some(fut) = fut_opt.as_mut() {
                        match fut.as_mut().poll(cx) {
                            std::task::Poll::Ready(_) => *fut_opt = None,
                            std::task::Poll::Pending => all_done = false,
                        }
                    }
                }
                if all_done {
                    std::task::Poll::Ready(())
                } else {
                    std::task::Poll::Pending
                }
            });
            let _settled = tokio::time::timeout(BINDING_SETTLEMENT_GRACE, settle_all).await;
            return Err(terminal_end(cause, limits, output.logs(), true));
        }
    }
    if cancel.is_cancelled() {
        child_cancel.cancel();
        return Err(terminal_end(
            TerminalCause::Abort,
            limits,
            output.logs(),
            true,
        ));
    }
    if clock.expired() {
        child_cancel.cancel();
        return Err(terminal_end(
            TerminalCause::Timeout,
            limits,
            output.logs(),
            true,
        ));
    }
    if output.is_exceeded() {
        child_cancel.cancel();
        return Err(terminal_end(
            TerminalCause::OutputLimit,
            limits,
            output.logs(),
            true,
        ));
    }
    if memory.is_fired() {
        child_cancel.cancel();
        return Err(terminal_end(
            TerminalCause::Memory,
            limits,
            output.logs(),
            true,
        ));
    }
    let mut outcomes = Vec::with_capacity(ids.len());
    for (id, slot) in ids.into_iter().zip(slots) {
        let outcome = slot.unwrap_or_else(|| {
            Err(ToolError::Io {
                message: "concurrent tool call finished without an outcome".to_owned(),
            })
        });
        outcomes.push((id, outcome));
    }
    Ok(outcomes)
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
            concurrent: false,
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
                    concurrent: false,
                };
            }
        };
    let call = match protocol::decode_tool_call(descriptor, &arguments) {
        Ok(call) => call,
        Err(error) => {
            return PendingCall {
                future: None,
                ready_error: Some(error),
                concurrent: false,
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
                concurrent: false,
            };
        }
    };
    let concurrent = matches!(
        call,
        harutal_core::tools::HostToolCall::AgentsSpawnRlm(_)
            | harutal_core::tools::HostToolCall::AgentsGetResult(_)
            | harutal_core::tools::HostToolCall::AgentsCancel(_)
            | harutal_core::tools::HostToolCall::AgentsListModels(_)
            | harutal_core::tools::HostToolCall::AgentsListAgents(_)
            | harutal_core::tools::HostToolCall::SwarmPost(_)
            | harutal_core::tools::HostToolCall::SwarmRead(_)
    );
    let cancel = child_cancel.clone();
    PendingCall {
        future: Some(Box::pin(bindings.invoke(provider_call_id, call, cancel))),
        ready_error: None,
        concurrent,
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

const MEMORY_SYNC_CODE: &str = r#"if "memory" in locals():
    _harutal_session = getattr(memory, "session", None)
else:
    _harutal_session = None
if isinstance(_harutal_session, dict):
    _harutal_session.clear()
    _harutal_session.update(__harutal_memory_state__)
else:
    memory = __harutal_memory_module__
if "context" not in locals():
    context = __harutal_context__ if __harutal_has_context__ else None
__harutal_memory_state__ = None
__harutal_memory_module__ = None
__harutal_has_context__ = False
__harutal_context__ = None
_harutal_session = None"#;

const MEMORY_CAPTURE_CODE: &str = r#"{"__harutal_dict__": memory.session} if isinstance(getattr(memory, "session", None), dict) else {"__harutal_not_a_dict__": True}"#;

struct HiddenFeedParams<'a> {
    code: &'a str,
    inputs: Vec<(String, MontyObject)>,
    limits: ValidatedLimits,
    cancel: &'a CancelToken,
    clock: &'a ProgramClock,
    output: &'a OutputState,
    memory: &'a Signal,
}

async fn hidden_feed(
    checkout: &mut Checkout,
    params: HiddenFeedParams<'_>,
) -> Result<MontyObject, DriveEnd> {
    let HiddenFeedParams {
        code,
        inputs,
        limits,
        cancel,
        clock,
        output,
        memory,
    } = params;
    let mut on_print = on_print_sync(|_stream, _text| {});
    let feed = checkout.feed(code.to_owned(), inputs, Vec::new(), false, &mut on_print);
    let mut event = match race_turn(feed, cancel, clock, output, memory).await {
        Ok(Ok(event)) => event,
        Ok(Err(error)) => return Err(pool_error_end(&error, output.logs())),
        Err(cause) => return Err(terminal_end(cause, limits, output.logs(), false)),
    };
    loop {
        match event {
            TurnEvent::Complete(value) => return Ok(value),
            TurnEvent::NameLookup { .. } => {
                let resume = checkout.resume_name_lookup(None::<MontyObject>, &mut on_print);
                event = match race_turn(resume, cancel, clock, output, memory).await {
                    Ok(Ok(event)) => event,
                    Ok(Err(error)) => return Err(pool_error_end(&error, output.logs())),
                    Err(cause) => return Err(terminal_end(cause, limits, output.logs(), false)),
                };
            }
            other => {
                let message = format!("unexpected event while syncing memory.session: {other:?}");
                return Err(DriveEnd {
                    outcome: RunOutcome::Failure {
                        kind: RunFailureKind::Protocol,
                        message,
                        logs: output.logs(),
                    },
                    discard: true,
                    reset_reason: Some(ResetReason::WorkerExit),
                    abort_message: None,
                });
            }
        }
    }
}

async fn sync_memory_session(
    checkout: &mut Checkout,
    spec: &RunSpec,
    limits: ValidatedLimits,
    cancel: &CancelToken,
    clock: &ProgramClock,
    output: &OutputState,
    memory: &Signal,
) -> Result<(), DriveEnd> {
    let (state, module) = match memory_sync_inputs(&spec.memory) {
        Ok(inputs) => inputs,
        Err(error) => {
            return Err(DriveEnd {
                outcome: RunOutcome::Failure {
                    kind: RunFailureKind::Protocol,
                    message: format!("failed to prepare memory.session input: {error}"),
                    logs: output.logs(),
                },
                discard: false,
                reset_reason: None,
                abort_message: None,
            });
        }
    };
    let (has_context, context_obj) = match &spec.memory.subagent_context {
        Some(value) => match json_to_monty(value, crate::protocol::CONTROL_MAX_DEPTH) {
            Ok(obj) => (true, obj),
            Err(error) => {
                return Err(DriveEnd {
                    outcome: RunOutcome::Failure {
                        kind: RunFailureKind::Protocol,
                        message: format!("failed to prepare subagent context input: {error}"),
                        logs: output.logs(),
                    },
                    discard: false,
                    reset_reason: None,
                    abort_message: None,
                });
            }
        },
        None => (false, MontyObject::none()),
    };
    let inputs = vec![
        ("__harutal_memory_state__".to_owned(), state),
        ("__harutal_memory_module__".to_owned(), module),
        (
            "__harutal_has_context__".to_owned(),
            MontyObject::bool(has_context),
        ),
        ("__harutal_context__".to_owned(), context_obj),
    ];
    Box::pin(hidden_feed(
        checkout,
        HiddenFeedParams {
            code: MEMORY_SYNC_CODE,
            inputs,
            limits,
            cancel,
            clock,
            output,
            memory,
        },
    ))
    .await
    .map(|_| ())
}

async fn capture_memory_session(
    checkout: &mut Checkout,
    max_depth: u32,
    limits: ValidatedLimits,
    cancel: &CancelToken,
    clock: &ProgramClock,
    output: &OutputState,
    memory: &Signal,
) -> Option<MemoryCapture> {
    let value = Box::pin(hidden_feed(
        checkout,
        HiddenFeedParams {
            code: MEMORY_CAPTURE_CODE,
            inputs: Vec::new(),
            limits,
            cancel,
            clock,
            output,
            memory,
        },
    ))
    .await
    .ok()?;
    Some(monty_to_memory_capture(&value, max_depth))
}

struct DriveParams<'a> {
    tools: &'a [ToolDescriptor],
    spec: &'a RunSpec,
    limits: ValidatedLimits,
    bindings: &'a dyn BindingHost,
    cancel: &'a CancelToken,
    clock: &'a ProgramClock,
    output: &'a Arc<OutputState>,
    output_sink: Option<&'a dyn ProgramOutputSink>,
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
        output_sink,
        memory,
        has_prior_state,
    } = params;
    // A child token so Stop reaches an in-flight host call immediately even while the task
    // driving this program is blocked inside a synchronous handler; `CancelOnDrop` still
    // cancels it independently when the drive ends for timeout, output, or memory causes.
    let child_cancel = cancel.child();
    let _cancel_guard = CancelOnDrop {
        token: child_cancel.clone(),
    };
    let mut pending: BTreeMap<u32, PendingCall<'a>> = BTreeMap::new();
    let mut order: Vec<u32> = Vec::new();
    let mut call_count: u32 = 0;

    if let Err(end) = Box::pin(sync_memory_session(
        checkout, spec, limits, cancel, clock, output, memory,
    ))
    .await
    {
        return end;
    }
    let tools_module = build_tools_input(tools);
    let inputs = vec![("tools".to_owned(), tools_module)];
    let print_output = Arc::clone(output);
    let mut on_print = on_print_sync(move |stream, text| {
        if let Some(accepted) = print_output.push(text)
            && let Some(sink) = output_sink
        {
            let stream = match stream {
                PrintStream::Stderr => OutputStream::Stderr,
                PrintStream::Stdout => OutputStream::Stdout,
            };
            sink.program_output(stream, &accepted);
        }
    });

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
                if !tools
                    .iter()
                    .any(|descriptor| descriptor.name.as_ref() == function_name)
                {
                    // Unknown top-level functions (including unsupported Python builtins such as
                    // `dir`, `vars`, or `help`) otherwise fall through to `ResumeValue::Future`,
                    // which hands back a coroutine and produces confusing `TypeError`s.
                    let detail = if matches!(function_name.as_str(), "dir" | "vars" | "help") {
                        format!(
                            "name '{function_name}' is not defined; Monty does not provide builtin `{function_name}()` — consult the generated SDK or inspect keys directly"
                        )
                    } else {
                        format!("name '{function_name}' is not defined")
                    };
                    let exception = MontyException::new(ExcType::NameError, Some(detail));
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
                let current_order: Vec<u32> = order
                    .iter()
                    .copied()
                    .filter(|id| pending_call_ids.contains(id))
                    .collect();
                let mut batch_calls: Vec<(u32, PendingCall<'_>)> = Vec::new();
                for id in current_order {
                    if let Some(call) = pending.remove(&id) {
                        batch_calls.push((id, call));
                    }
                }
                let all_concurrent =
                    batch_calls.len() > 1 && batch_calls.iter().all(|(_, call)| call.concurrent);
                let outcomes: Vec<(u32, Result<HostToolOutput, ToolError>)> = if all_concurrent {
                    match drive_concurrent_batch(
                        batch_calls,
                        cancel,
                        clock,
                        output,
                        memory,
                        &child_cancel,
                        limits,
                    )
                    .await
                    {
                        Ok(outcomes) => outcomes,
                        Err(end) => return end,
                    }
                } else {
                    let mut sequential = Vec::with_capacity(batch_calls.len());
                    for (id, mut call) in batch_calls {
                        let outcome = if let Some(error) = call.ready_error.take() {
                            Err(error)
                        } else if let Some(future) = call.future.as_mut() {
                            match race_turn(&mut *future, cancel, clock, output, memory).await {
                                Ok(result) => result,
                                Err(cause) => {
                                    child_cancel.cancel();
                                    let _settled = tokio::time::timeout(
                                        BINDING_SETTLEMENT_GRACE,
                                        &mut *future,
                                    )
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
                            return terminal_end(
                                TerminalCause::Timeout,
                                limits,
                                output.logs(),
                                true,
                            );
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
                            return terminal_end(
                                TerminalCause::Memory,
                                limits,
                                output.logs(),
                                true,
                            );
                        }
                        sequential.push((id, outcome));
                    }
                    sequential
                };
                for (id, outcome) in outcomes {
                    match outcome {
                        Ok(output_value) => {
                            let converted = host_output_to_monty_with_blobs(
                                &output_value,
                                limits.max_control_message_bytes,
                                |digest| bindings.resolve_data_blob(digest),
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
mod tests;
