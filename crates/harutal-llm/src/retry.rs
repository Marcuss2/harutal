//! Pre-output-only transient retry scheduling with cancellation.

use std::future::Future;
use std::num::NonZeroU32;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use harutal_core::llm::{
    EventStream, GenerateRequest, ProviderError, ProviderErrorKind, StreamEvent,
};
use harutal_core::traits::{AttemptObserver, CancelToken};

/// Default number of transient retries (four total attempts).
pub const DEFAULT_MAX_RETRIES: u32 = 3;
/// Default exponential backoff base delay (2 s, 4 s, 8 s).
pub const DEFAULT_BASE_DELAY: Duration = Duration::from_secs(2);
/// Default upper bound for computed exponential backoff delays.
pub const DEFAULT_MAX_DELAY: Duration = Duration::from_secs(60);

/// Pre-output-only transient retry configuration.
///
/// Only transient failures (`network`, `timeout`, `408`, `429`, `5xx`) are retried, and only
/// before any response content or tool call has been emitted. A provider `Retry-After` delay
/// takes precedence over the computed exponential delay, but it is still capped at `max_delay`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Maximum number of retries after the initial attempt.
    pub max_retries: u32,
    /// Exponential backoff base delay.
    pub base_delay: Duration,
    /// Upper bound for retry delays, including `Retry-After` and jitter.
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: DEFAULT_MAX_RETRIES,
            base_delay: DEFAULT_BASE_DELAY,
            max_delay: DEFAULT_MAX_DELAY,
        }
    }
}

impl RetryPolicy {
    /// Creates a policy with the default delays and the given retry count.
    #[must_use]
    pub fn new(max_retries: u32) -> Self {
        Self {
            max_retries,
            ..Self::default()
        }
    }

    /// Replaces the maximum retry count.
    #[must_use]
    pub const fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = max_retries;
        self
    }

    /// Replaces the exponential backoff base delay.
    #[must_use]
    pub const fn with_base_delay(mut self, base_delay: Duration) -> Self {
        self.base_delay = base_delay;
        self
    }

    /// Replaces the computed backoff cap.
    #[must_use]
    pub const fn with_max_delay(mut self, max_delay: Duration) -> Self {
        self.max_delay = max_delay;
        self
    }

    /// Returns whether a failure may be retried after `retries_used` retries.
    #[must_use]
    pub fn should_retry(&self, retries_used: u32, error: &ProviderError) -> bool {
        retries_used < self.max_retries && is_transient_provider_error(error)
    }

    /// Computes the delay before retry number `retry_number` (1-based).
    ///
    /// A provider `Retry-After` delay wins when present, clamped to `max_delay` so huge integer
    /// or HTTP-date values cannot stall a retry for years. Otherwise the delay is exponential
    /// from `base_delay` (`2 s`, `4 s`, `8 s`, ...) plus jitter, capped at `max_delay`.
    #[must_use]
    pub fn delay_for(
        &self,
        retry_number: u32,
        retry_after: Option<Duration>,
        jitter: &dyn Jitter,
    ) -> Duration {
        if let Some(delay) = retry_after {
            return delay.min(self.max_delay);
        }
        let exponent = retry_number.saturating_sub(1).min(31);
        let factor = 1_u32 << exponent;
        let base = self.base_delay.saturating_mul(factor).min(self.max_delay);
        let jittered = base.saturating_add(jitter.jitter(retry_number, base));
        jittered.min(self.max_delay)
    }
}

/// Returns whether a normalized provider error is a retryable transient failure.
///
/// Cancellation is never retryable. Server, overload, rate-limit, timeout, and any explicit
/// `408`, `429`, or `5xx` HTTP status are transient.
#[must_use]
pub fn is_transient_provider_error(error: &ProviderError) -> bool {
    if matches!(
        error.kind,
        ProviderErrorKind::Cancelled | ProviderErrorKind::ExpiredPreviousResponseId
    ) {
        return false;
    }
    error.kind.is_transient() || matches!(error.status_code, Some(408 | 429 | 500..=599))
}

/// Deterministic jitter source for retry backoff delays.
pub trait Jitter: Send + Sync {
    /// Returns the jitter to add to `base` for retry `attempt` (1-based).
    fn jitter(&self, attempt: u32, base: Duration) -> Duration;
}

/// A jitter source that adds no jitter.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoJitter;

impl Jitter for NoJitter {
    fn jitter(&self, _attempt: u32, _base: Duration) -> Duration {
        Duration::ZERO
    }
}

/// Deterministic pseudo-random jitter bounded to at most one quarter of the base delay.
///
/// The same retry attempt always produces the same jitter, which keeps tests and replay
/// deterministic without a random-number dependency.
#[derive(Debug, Default, Clone, Copy)]
pub struct DeterministicJitter;

impl Jitter for DeterministicJitter {
    fn jitter(&self, attempt: u32, base: Duration) -> Duration {
        let base_ms = u64::try_from(base.as_millis()).unwrap_or(u64::MAX);
        let max_jitter = base_ms / 4;
        if max_jitter == 0 {
            return Duration::ZERO;
        }
        let hash = splitmix64(u64::from(attempt));
        Duration::from_millis(hash % max_jitter.saturating_add(1))
    }
}

fn splitmix64(mut value: u64) -> u64 {
    value = value.wrapping_add(0x9E37_79B9_7F4A_7C15);
    value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    value ^ (value >> 31)
}

/// Cancellable wait seam used by retry backoff.
///
/// Returns `true` when the full delay elapsed and `false` when cancellation interrupted the wait.
pub trait RetrySleeper: Send + Sync {
    /// Waits for `delay`, resolving `false` if `cancel` fires first.
    fn sleep(
        &self,
        delay: Duration,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'static>>;
}

/// Default sleeper backed by `tokio::time::sleep`, interrupted by Stop.
#[derive(Debug, Default, Clone, Copy)]
pub struct TokioRetrySleeper;

impl RetrySleeper for TokioRetrySleeper {
    fn sleep(
        &self,
        delay: Duration,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'static>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return false;
            }
            if delay.is_zero() {
                return true;
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => false,
                () = tokio::time::sleep(delay) => !cancel.is_cancelled(),
            }
        })
    }
}

type AttemptFactory<'a> = Box<dyn FnMut() -> Pin<Box<dyn EventStream + 'a>> + Send + 'a>;
type SleepFuture<'a> = Pin<Box<dyn Future<Output = bool> + Send + 'a>>;

enum StreamState<'a> {
    Polling,
    Sleeping(SleepFuture<'a>),
    Done,
}

struct ObserverBinding<'a> {
    request: GenerateRequest,
    observer: &'a dyn AttemptObserver,
}

fn max_attempts_for(policy: &RetryPolicy) -> NonZeroU32 {
    NonZeroU32::MIN.saturating_add(policy.max_retries)
}

fn attempt_number(retries_used: u32) -> NonZeroU32 {
    NonZeroU32::MIN.saturating_add(retries_used)
}

/// An `EventStream` wrapper that retries transient pre-output failures with cancellable backoff.
pub struct RetryEventStream<'a> {
    policy: RetryPolicy,
    jitter: Arc<dyn Jitter>,
    sleeper: Arc<dyn RetrySleeper>,
    cancel: CancelToken,
    factory: AttemptFactory<'a>,
    current: Option<Pin<Box<dyn EventStream + 'a>>>,
    state: StreamState<'a>,
    retries_used: u32,
    output_seen: bool,
    terminal_emitted: bool,
    max_attempts: NonZeroU32,
    observer: Option<ObserverBinding<'a>>,
}

impl<'a> RetryEventStream<'a> {
    /// Creates a retrying stream from an attempt factory.
    ///
    /// The factory is called once per attempt. A cancelled token prevents the first attempt from
    /// starting and emits a single `Failed(Cancelled)` event.
    #[must_use]
    pub fn new<F>(
        policy: RetryPolicy,
        jitter: Arc<dyn Jitter>,
        sleeper: Arc<dyn RetrySleeper>,
        cancel: CancelToken,
        factory: F,
    ) -> Self
    where
        F: FnMut() -> Pin<Box<dyn EventStream + 'a>> + Send + 'a,
    {
        Self::new_inner(policy, jitter, sleeper, cancel, None, factory)
    }

    /// Creates a retrying stream that reports attempt and retry accounting to `observer`.
    ///
    /// `request` is the immutable generation request handed to every observer callback. The
    /// observer receives one `on_attempt` per attempt factory call (initial attempt and each
    /// retry) and one `on_retry` whenever a transient failure schedules backoff.
    #[must_use]
    pub fn new_with_observer<F>(
        policy: RetryPolicy,
        jitter: Arc<dyn Jitter>,
        sleeper: Arc<dyn RetrySleeper>,
        cancel: CancelToken,
        request: GenerateRequest,
        observer: &'a dyn AttemptObserver,
        factory: F,
    ) -> Self
    where
        F: FnMut() -> Pin<Box<dyn EventStream + 'a>> + Send + 'a,
    {
        Self::new_inner(
            policy,
            jitter,
            sleeper,
            cancel,
            Some(ObserverBinding { request, observer }),
            factory,
        )
    }

    fn new_inner<F>(
        policy: RetryPolicy,
        jitter: Arc<dyn Jitter>,
        sleeper: Arc<dyn RetrySleeper>,
        cancel: CancelToken,
        observer: Option<ObserverBinding<'a>>,
        mut factory: F,
    ) -> Self
    where
        F: FnMut() -> Pin<Box<dyn EventStream + 'a>> + Send + 'a,
    {
        let max_attempts = max_attempts_for(&policy);
        let current = if cancel.is_cancelled() {
            None
        } else {
            if let Some(binding) = &observer {
                binding
                    .observer
                    .on_attempt(&binding.request, NonZeroU32::MIN, max_attempts);
            }
            Some(factory())
        };
        Self {
            policy,
            jitter,
            sleeper,
            cancel,
            factory: Box::new(factory),
            current,
            state: StreamState::Polling,
            retries_used: 0,
            output_seen: false,
            terminal_emitted: false,
            max_attempts,
            observer,
        }
    }

    /// Returns the number of retries started so far.
    #[must_use]
    pub const fn retries_used(&self) -> u32 {
        self.retries_used
    }

    fn cancelled_event(message: &'static str) -> StreamEvent {
        StreamEvent::Failed(ProviderError::new(ProviderErrorKind::Cancelled, message))
    }
}

impl EventStream for RetryEventStream<'_> {
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<StreamEvent>> {
        let this = self.get_mut();
        loop {
            if this.terminal_emitted {
                return Poll::Ready(None);
            }
            if this.cancel.is_cancelled() {
                this.current = None;
                this.state = StreamState::Done;
                this.terminal_emitted = true;
                return Poll::Ready(Some(Self::cancelled_event("request cancelled")));
            }
            match &mut this.state {
                StreamState::Done => {
                    this.terminal_emitted = true;
                    return Poll::Ready(None);
                }
                StreamState::Sleeping(future) => match future.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(false) => {
                        this.state = StreamState::Done;
                        this.terminal_emitted = true;
                        return Poll::Ready(Some(Self::cancelled_event("retry wait cancelled")));
                    }
                    Poll::Ready(true) => {
                        this.state = StreamState::Polling;
                        if this.cancel.is_cancelled() {
                            continue;
                        }
                        if let Some(binding) = &this.observer {
                            binding.observer.on_attempt(
                                &binding.request,
                                attempt_number(this.retries_used),
                                this.max_attempts,
                            );
                        }
                        this.current = Some((this.factory)());
                    }
                },
                StreamState::Polling => {
                    let Some(stream) = this.current.as_mut() else {
                        this.state = StreamState::Done;
                        this.terminal_emitted = true;
                        return Poll::Ready(None);
                    };
                    match stream.as_mut().poll_next(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(None) => {
                            this.current = None;
                            this.state = StreamState::Done;
                            this.terminal_emitted = true;
                            return Poll::Ready(Some(StreamEvent::Failed(ProviderError::new(
                                ProviderErrorKind::StreamInterrupted,
                                "provider stream ended without a terminal event",
                            ))));
                        }
                        Poll::Ready(Some(StreamEvent::Failed(error))) => {
                            this.current = None;
                            if this.cancel.is_cancelled() {
                                this.state = StreamState::Done;
                                this.terminal_emitted = true;
                                return Poll::Ready(Some(Self::cancelled_event(
                                    "request cancelled",
                                )));
                            }
                            if !this.output_seen
                                && this.policy.should_retry(this.retries_used, &error)
                            {
                                let failed_attempt = attempt_number(this.retries_used);
                                this.retries_used = this.retries_used.saturating_add(1);
                                let delay = this.policy.delay_for(
                                    this.retries_used,
                                    error.retry_after(),
                                    this.jitter.as_ref(),
                                );
                                if let Some(binding) = &this.observer {
                                    binding.observer.on_retry(
                                        &binding.request,
                                        failed_attempt,
                                        this.max_attempts,
                                        delay,
                                        &error,
                                    );
                                }
                                tracing::warn!(
                                    attempt = this.retries_used,
                                    delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                                    kind = %error.kind,
                                    "retrying transient provider failure before output"
                                );
                                this.state = StreamState::Sleeping(
                                    this.sleeper.sleep(delay, this.cancel.clone()),
                                );
                                continue;
                            }
                            this.state = StreamState::Done;
                            this.terminal_emitted = true;
                            return Poll::Ready(Some(StreamEvent::Failed(error)));
                        }
                        Poll::Ready(Some(
                            event
                            @ (StreamEvent::Completed { .. } | StreamEvent::Incomplete { .. }),
                        )) => {
                            this.state = StreamState::Done;
                            this.terminal_emitted = true;
                            return Poll::Ready(Some(event));
                        }
                        Poll::Ready(Some(event)) => {
                            this.output_seen = true;
                            return Poll::Ready(Some(event));
                        }
                    }
                }
            }
        }
    }
}

/// Wraps an attempt factory in a cancellable, pre-output-only retrying `EventStream`.
#[must_use]
pub fn retrying_stream<'a, F>(
    policy: RetryPolicy,
    jitter: Arc<dyn Jitter>,
    sleeper: Arc<dyn RetrySleeper>,
    cancel: CancelToken,
    factory: F,
) -> RetryEventStream<'a>
where
    F: FnMut() -> Pin<Box<dyn EventStream + 'a>> + Send + 'a,
{
    RetryEventStream::new(policy, jitter, sleeper, cancel, factory)
}

/// Wraps an attempt factory in a cancellable, pre-output-only retrying `EventStream` that
/// reports attempt and retry accounting to `observer`.
#[must_use]
pub fn retrying_stream_with_observer<'a, F>(
    policy: RetryPolicy,
    jitter: Arc<dyn Jitter>,
    sleeper: Arc<dyn RetrySleeper>,
    cancel: CancelToken,
    request: GenerateRequest,
    observer: &'a dyn AttemptObserver,
    factory: F,
) -> RetryEventStream<'a>
where
    F: FnMut() -> Pin<Box<dyn EventStream + 'a>> + Send + 'a,
{
    RetryEventStream::new_with_observer(policy, jitter, sleeper, cancel, request, observer, factory)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::future::Future;
    use std::num::NonZeroU64;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};
    use std::time::Duration;

    use harutal_core::content::OriginIdentity;
    use harutal_core::ids::{ApiProtocol, BaseUrl, CallId, ModelId, ProviderId, Sha256Digest};
    use harutal_core::llm::{FinishReason, RequestProtocol, WireToolMode};
    use harutal_core::traits::CancelToken;

    use super::*;

    struct VecStream {
        events: VecDeque<StreamEvent>,
    }

    impl EventStream for VecStream {
        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<StreamEvent>> {
            Poll::Ready(self.events.pop_front())
        }
    }

    struct ScriptedAttempts {
        scripts: Arc<Mutex<VecDeque<Vec<StreamEvent>>>>,
        attempts: Arc<AtomicUsize>,
    }

    impl ScriptedAttempts {
        fn new(scripts: Vec<Vec<StreamEvent>>) -> Self {
            Self {
                scripts: Arc::new(Mutex::new(scripts.into())),
                attempts: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn attempts(&self) -> usize {
            self.attempts.load(Ordering::SeqCst)
        }

        fn factory(&self) -> impl FnMut() -> Pin<Box<dyn EventStream + 'static>> + Send + 'static {
            let scripts = Arc::clone(&self.scripts);
            let attempts = Arc::clone(&self.attempts);
            move || {
                attempts.fetch_add(1, Ordering::SeqCst);
                let events = scripts.lock().unwrap().pop_front().unwrap_or_default();
                Box::pin(VecStream {
                    events: events.into(),
                })
            }
        }
    }

    #[derive(Default)]
    struct RecordingSleeper {
        delays: Mutex<Vec<Duration>>,
    }

    impl RecordingSleeper {
        fn delays(&self) -> Vec<Duration> {
            self.delays.lock().unwrap().clone()
        }
    }

    impl RetrySleeper for RecordingSleeper {
        fn sleep(
            &self,
            delay: Duration,
            _cancel: CancelToken,
        ) -> Pin<Box<dyn Future<Output = bool> + Send + 'static>> {
            self.delays.lock().unwrap().push(delay);
            Box::pin(async { true })
        }
    }

    struct PendingUntilCancel;

    impl RetrySleeper for PendingUntilCancel {
        fn sleep(
            &self,
            _delay: Duration,
            cancel: CancelToken,
        ) -> Pin<Box<dyn Future<Output = bool> + Send + 'static>> {
            Box::pin(async move {
                cancel.cancelled().await;
                false
            })
        }
    }

    struct FixedJitter(Duration);

    impl Jitter for FixedJitter {
        fn jitter(&self, _attempt: u32, _base: Duration) -> Duration {
            self.0
        }
    }

    fn failed(kind: ProviderErrorKind, status: Option<u16>) -> StreamEvent {
        let mut error = ProviderError::new(kind, "transient failure");
        if let Some(code) = status {
            error = error.with_status_code(code);
        }
        StreamEvent::Failed(error)
    }

    fn completed() -> StreamEvent {
        StreamEvent::Completed {
            finish_reason: FinishReason::Stop,
            response_id: None,
        }
    }

    fn nz(value: u32) -> NonZeroU32 {
        NonZeroU32::new(value).unwrap()
    }

    fn sample_request() -> GenerateRequest {
        GenerateRequest {
            origin: OriginIdentity {
                provider: ProviderId::try_new("mock".to_owned()).unwrap(),
                base_url: BaseUrl::parse("http://127.0.0.1:1/v1").unwrap(),
                model: ModelId::try_new("mock-model".to_owned()).unwrap(),
                api: ApiProtocol::ChatCompletions,
                prompt_sha256: Sha256Digest::from_bytes(b"prompt"),
                sdk_sha256: Sha256Digest::from_bytes(b"sdk"),
            },
            protocol: RequestProtocol::ChatCompletions,
            system: "You are a test harness.".to_owned(),
            history: Vec::new(),
            tool_mode: WireToolMode::CodeMode,
            reasoning: None,
            output_limit: NonZeroU64::new(1024).unwrap(),
            prompt_cache_key: None,
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct RetryRecord {
        attempt: NonZeroU32,
        max_attempts: NonZeroU32,
        delay: Duration,
        error: ProviderError,
    }

    #[derive(Default)]
    struct RecordingObserver {
        attempts: Mutex<Vec<(NonZeroU32, NonZeroU32)>>,
        retries: Mutex<Vec<RetryRecord>>,
        requests: Mutex<Vec<GenerateRequest>>,
        current: AtomicU32,
    }

    impl RecordingObserver {
        fn attempts(&self) -> Vec<(NonZeroU32, NonZeroU32)> {
            self.attempts.lock().unwrap().clone()
        }

        fn retries(&self) -> Vec<RetryRecord> {
            self.retries.lock().unwrap().clone()
        }

        fn requests(&self) -> Vec<GenerateRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    fn observed_factory<'a>(
        attempts: &ScriptedAttempts,
        observer: &'a RecordingObserver,
    ) -> impl FnMut() -> Pin<Box<dyn EventStream + 'a>> + Send + 'a {
        let mut base = attempts.factory();
        let observer_ref: &'a RecordingObserver = observer;
        move || {
            let _ = observer_ref;
            let stream: Pin<Box<dyn EventStream + 'a>> = base();
            stream
        }
    }

    impl AttemptObserver for RecordingObserver {
        fn on_attempt(
            &self,
            request: &GenerateRequest,
            attempt: NonZeroU32,
            max_attempts: NonZeroU32,
        ) {
            self.attempts.lock().unwrap().push((attempt, max_attempts));
            self.requests.lock().unwrap().push(request.clone());
            self.current.store(attempt.get(), Ordering::SeqCst);
        }

        fn on_retry(
            &self,
            request: &GenerateRequest,
            attempt: NonZeroU32,
            max_attempts: NonZeroU32,
            delay: Duration,
            error: &ProviderError,
        ) {
            self.requests.lock().unwrap().push(request.clone());
            self.retries.lock().unwrap().push(RetryRecord {
                attempt,
                max_attempts,
                delay,
                error: error.clone(),
            });
        }

        fn current_attempt(&self) -> NonZeroU32 {
            NonZeroU32::new(self.current.load(Ordering::SeqCst)).unwrap_or(NonZeroU32::MIN)
        }
    }

    fn collect(stream: &mut RetryEventStream<'_>) -> Vec<StreamEvent> {
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let mut events = Vec::new();
        let mut pinned = Pin::new(stream);
        loop {
            match pinned.as_mut().poll_next(&mut cx) {
                Poll::Ready(Some(event)) => events.push(event),
                Poll::Ready(None) => break,
                Poll::Pending => panic!("unexpected pending retry stream"),
            }
        }
        events
    }

    #[test]
    fn default_policy_exponential_schedule_caps_and_retry_after() {
        let policy = RetryPolicy::default();
        let jitter = NoJitter;
        assert_eq!(policy.max_retries, 3);
        assert_eq!(policy.delay_for(1, None, &jitter), Duration::from_secs(2));
        assert_eq!(policy.delay_for(2, None, &jitter), Duration::from_secs(4));
        assert_eq!(policy.delay_for(3, None, &jitter), Duration::from_secs(8));
        assert_eq!(policy.delay_for(4, None, &jitter), Duration::from_secs(16));
        assert_eq!(policy.delay_for(5, None, &jitter), Duration::from_secs(32));
        assert_eq!(policy.delay_for(6, None, &jitter), Duration::from_secs(60));
        assert_eq!(policy.delay_for(10, None, &jitter), Duration::from_secs(60));
        let fixed = FixedJitter(Duration::from_secs(1));
        assert_eq!(policy.delay_for(1, None, &fixed), Duration::from_secs(3));
        assert_eq!(policy.delay_for(6, None, &fixed), Duration::from_secs(60));
        assert_eq!(
            policy.delay_for(1, Some(Duration::from_secs(7)), &fixed),
            Duration::from_secs(7)
        );
        assert_eq!(
            policy.delay_for(1, Some(Duration::from_secs(120)), &fixed),
            Duration::from_secs(60)
        );
        assert_eq!(
            policy.delay_for(1, Some(Duration::from_secs(120)), &jitter),
            Duration::from_secs(60)
        );
        assert_eq!(
            policy.delay_for(1, Some(Duration::from_secs(u64::MAX)), &jitter),
            Duration::from_secs(60)
        );
        assert_eq!(
            policy.delay_for(1, Some(Duration::from_secs(86_400 * 365 * 100)), &jitter),
            Duration::from_secs(60)
        );
        let short_cap = RetryPolicy::default().with_max_delay(Duration::from_secs(10));
        assert_eq!(
            short_cap.delay_for(1, Some(Duration::from_secs(120)), &jitter),
            Duration::from_secs(10)
        );
        assert_eq!(
            policy.delay_for(1, Some(Duration::from_millis(250)), &jitter),
            Duration::from_millis(250)
        );
    }

    #[test]
    fn deterministic_jitter_is_stable_and_bounded() {
        let jitter = DeterministicJitter;
        for attempt in 1..=8 {
            let base = Duration::from_secs(2);
            let first = jitter.jitter(attempt, base);
            let second = jitter.jitter(attempt, base);
            assert_eq!(first, second);
            assert!(
                first <= Duration::from_millis(500),
                "jitter must stay within one quarter of base"
            );
        }
        assert_eq!(jitter.jitter(1, Duration::ZERO), Duration::ZERO);
    }

    #[test]
    fn retries_transient_failures_until_completed() {
        let attempts = ScriptedAttempts::new(vec![
            vec![failed(ProviderErrorKind::Server, Some(500))],
            vec![failed(ProviderErrorKind::Overload, Some(503))],
            vec![failed(ProviderErrorKind::Timeout, None)],
            vec![StreamEvent::TextDelta("hello".to_owned()), completed()],
        ]);
        let sleeper = Arc::new(RecordingSleeper::default());
        let mut stream = RetryEventStream::new(
            RetryPolicy::default(),
            Arc::new(NoJitter),
            Arc::clone(&sleeper) as Arc<dyn RetrySleeper>,
            CancelToken::new(),
            attempts.factory(),
        );
        let events = collect(&mut stream);
        assert_eq!(attempts.attempts(), 4);
        assert_eq!(
            sleeper.delays(),
            vec![
                Duration::from_secs(2),
                Duration::from_secs(4),
                Duration::from_secs(8)
            ]
        );
        assert_eq!(
            events,
            vec![StreamEvent::TextDelta("hello".to_owned()), completed()]
        );
        assert_eq!(stream.retries_used(), 3);
    }

    #[test]
    fn retry_after_precedence_overrides_exponential_delay() {
        let attempts = ScriptedAttempts::new(vec![
            vec![failed(
                ProviderErrorKind::RateLimit {
                    retry_after: Some(Duration::from_secs(7)),
                },
                Some(429),
            )],
            vec![failed(
                ProviderErrorKind::RateLimit { retry_after: None },
                Some(429),
            )],
            vec![completed()],
        ]);
        let sleeper = Arc::new(RecordingSleeper::default());
        let mut stream = RetryEventStream::new(
            RetryPolicy::default(),
            Arc::new(NoJitter),
            Arc::clone(&sleeper) as Arc<dyn RetrySleeper>,
            CancelToken::new(),
            attempts.factory(),
        );
        let events = collect(&mut stream);
        assert_eq!(events, vec![completed()]);
        assert_eq!(
            sleeper.delays(),
            vec![Duration::from_secs(7), Duration::from_secs(4)]
        );
    }

    #[test]
    fn huge_retry_after_values_are_clamped_to_max_delay() {
        let attempts = ScriptedAttempts::new(vec![
            vec![failed(
                ProviderErrorKind::RateLimit {
                    retry_after: Some(Duration::from_secs(120)),
                },
                Some(429),
            )],
            vec![failed(
                ProviderErrorKind::RateLimit {
                    retry_after: Some(Duration::from_secs(u64::MAX)),
                },
                Some(429),
            )],
            vec![failed(
                ProviderErrorKind::RateLimit {
                    retry_after: Some(Duration::from_secs(86_400 * 365 * 100)),
                },
                Some(429),
            )],
            vec![completed()],
        ]);
        let sleeper = Arc::new(RecordingSleeper::default());
        let mut stream = RetryEventStream::new(
            RetryPolicy::default(),
            Arc::new(NoJitter),
            Arc::clone(&sleeper) as Arc<dyn RetrySleeper>,
            CancelToken::new(),
            attempts.factory(),
        );
        let events = collect(&mut stream);
        assert_eq!(events, vec![completed()]);
        assert_eq!(
            sleeper.delays(),
            vec![Duration::from_secs(60); 3],
            "120s and huge Retry-After values are clamped to the 60s maximum"
        );
    }

    #[test]
    fn does_not_retry_after_content_or_tool_output() {
        for output in [
            StreamEvent::TextDelta("partial".to_owned()),
            StreamEvent::ReasoningDelta("thinking".to_owned()),
            StreamEvent::ToolCallStart {
                id: CallId::try_new("call_1".to_owned()).unwrap(),
            },
        ] {
            let attempts = ScriptedAttempts::new(vec![
                vec![output.clone(), failed(ProviderErrorKind::Server, Some(500))],
                vec![completed()],
            ]);
            let sleeper = Arc::new(RecordingSleeper::default());
            let mut stream = RetryEventStream::new(
                RetryPolicy::default(),
                Arc::new(NoJitter),
                Arc::clone(&sleeper) as Arc<dyn RetrySleeper>,
                CancelToken::new(),
                attempts.factory(),
            );
            let events = collect(&mut stream);
            assert_eq!(attempts.attempts(), 1);
            assert!(sleeper.delays().is_empty());
            assert_eq!(events.len(), 2);
            assert!(matches!(events[1], StreamEvent::Failed(_)));
        }
    }

    #[test]
    fn non_transient_errors_are_not_retried() {
        for (kind, status) in [
            (ProviderErrorKind::Auth, Some(401)),
            (ProviderErrorKind::NotFound, Some(404)),
            (ProviderErrorKind::ExpiredPreviousResponseId, Some(400)),
            (ProviderErrorKind::InvalidRequest, Some(400)),
            (ProviderErrorKind::ContentPolicy, Some(400)),
            (ProviderErrorKind::ContextOverflow, Some(400)),
            (ProviderErrorKind::StreamInterrupted, None),
            (ProviderErrorKind::Parse, None),
            (ProviderErrorKind::Cancelled, None),
            (ProviderErrorKind::CapabilityMismatch, None),
        ] {
            let attempts =
                ScriptedAttempts::new(vec![vec![failed(kind.clone(), status)], vec![completed()]]);
            let sleeper = Arc::new(RecordingSleeper::default());
            let mut stream = RetryEventStream::new(
                RetryPolicy::default(),
                Arc::new(NoJitter),
                Arc::clone(&sleeper) as Arc<dyn RetrySleeper>,
                CancelToken::new(),
                attempts.factory(),
            );
            let events = collect(&mut stream);
            assert_eq!(attempts.attempts(), 1, "kind {kind:?} must not be retried");
            assert!(sleeper.delays().is_empty());
            assert_eq!(events.len(), 1);
        }
    }

    #[test]
    fn retries_exhaust_after_max_retries() {
        let attempts = ScriptedAttempts::new(vec![
            vec![failed(ProviderErrorKind::Server, Some(500))],
            vec![failed(ProviderErrorKind::Server, Some(500))],
            vec![failed(ProviderErrorKind::Server, Some(500))],
            vec![failed(ProviderErrorKind::Server, Some(500))],
            vec![completed()],
        ]);
        let sleeper = Arc::new(RecordingSleeper::default());
        let mut stream = RetryEventStream::new(
            RetryPolicy::default(),
            Arc::new(NoJitter),
            Arc::clone(&sleeper) as Arc<dyn RetrySleeper>,
            CancelToken::new(),
            attempts.factory(),
        );
        let events = collect(&mut stream);
        assert_eq!(attempts.attempts(), 4);
        assert_eq!(
            sleeper.delays(),
            vec![
                Duration::from_secs(2),
                Duration::from_secs(4),
                Duration::from_secs(8)
            ]
        );
        assert_eq!(events.len(), 1);
        assert!(
            matches!(&events[0], StreamEvent::Failed(error) if error.kind == ProviderErrorKind::Server)
        );
    }

    #[test]
    fn zero_retries_attempts_once() {
        let attempts = ScriptedAttempts::new(vec![
            vec![failed(ProviderErrorKind::Server, Some(500))],
            vec![completed()],
        ]);
        let sleeper = Arc::new(RecordingSleeper::default());
        let mut stream = RetryEventStream::new(
            RetryPolicy::new(0),
            Arc::new(NoJitter),
            Arc::clone(&sleeper) as Arc<dyn RetrySleeper>,
            CancelToken::new(),
            attempts.factory(),
        );
        let events = collect(&mut stream);
        assert_eq!(attempts.attempts(), 1);
        assert!(sleeper.delays().is_empty());
        assert_eq!(events.len(), 1);
    }

    #[test]
    fn stop_during_backoff_emits_cancelled_without_retrying() {
        let attempts = ScriptedAttempts::new(vec![
            vec![failed(ProviderErrorKind::Server, Some(500))],
            vec![completed()],
        ]);
        let cancel = CancelToken::new();
        let mut stream = RetryEventStream::new(
            RetryPolicy::default(),
            Arc::new(NoJitter),
            Arc::new(PendingUntilCancel),
            cancel.clone(),
            attempts.factory(),
        );
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let mut pinned = Pin::new(&mut stream);
        assert!(matches!(pinned.as_mut().poll_next(&mut cx), Poll::Pending));
        assert_eq!(attempts.attempts(), 1);
        cancel.cancel();
        match pinned.as_mut().poll_next(&mut cx) {
            Poll::Ready(Some(StreamEvent::Failed(error))) => {
                assert_eq!(error.kind, ProviderErrorKind::Cancelled);
            }
            other => panic!("expected cancelled failure, got {other:?}"),
        }
        assert!(matches!(
            pinned.as_mut().poll_next(&mut cx),
            Poll::Ready(None)
        ));
        assert_eq!(attempts.attempts(), 1);
    }

    #[test]
    fn pre_cancelled_token_never_starts_an_attempt() {
        let attempts = ScriptedAttempts::new(vec![vec![completed()]]);
        let cancel = CancelToken::new();
        cancel.cancel();
        let mut stream = RetryEventStream::new(
            RetryPolicy::default(),
            Arc::new(NoJitter),
            Arc::new(RecordingSleeper::default()),
            cancel,
            attempts.factory(),
        );
        let events = collect(&mut stream);
        assert_eq!(attempts.attempts(), 0);
        assert_eq!(events.len(), 1);
        assert!(
            matches!(&events[0], StreamEvent::Failed(error) if error.kind == ProviderErrorKind::Cancelled)
        );
    }

    #[test]
    fn stop_during_stream_aborts_with_cancelled_event() {
        let attempts = ScriptedAttempts::new(vec![vec![
            StreamEvent::TextDelta("partial".to_owned()),
            completed(),
        ]]);
        let cancel = CancelToken::new();
        let mut stream = RetryEventStream::new(
            RetryPolicy::default(),
            Arc::new(NoJitter),
            Arc::new(RecordingSleeper::default()),
            cancel.clone(),
            attempts.factory(),
        );
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let mut pinned = Pin::new(&mut stream);
        match pinned.as_mut().poll_next(&mut cx) {
            Poll::Ready(Some(StreamEvent::TextDelta(text))) => assert_eq!(text, "partial"),
            other => panic!("expected text delta, got {other:?}"),
        }
        cancel.cancel();
        match pinned.as_mut().poll_next(&mut cx) {
            Poll::Ready(Some(StreamEvent::Failed(error))) => {
                assert_eq!(error.kind, ProviderErrorKind::Cancelled);
            }
            other => panic!("expected cancelled failure, got {other:?}"),
        }
    }

    #[test]
    fn stream_without_terminal_emits_interrupted_without_retry() {
        let attempts = ScriptedAttempts::new(vec![
            vec![StreamEvent::TextDelta("partial".to_owned())],
            vec![completed()],
        ]);
        let sleeper = Arc::new(RecordingSleeper::default());
        let mut stream = RetryEventStream::new(
            RetryPolicy::default(),
            Arc::new(NoJitter),
            Arc::clone(&sleeper) as Arc<dyn RetrySleeper>,
            CancelToken::new(),
            attempts.factory(),
        );
        let events = collect(&mut stream);
        assert_eq!(attempts.attempts(), 1);
        assert!(sleeper.delays().is_empty());
        assert_eq!(events.len(), 2);
        assert!(
            matches!(&events[1], StreamEvent::Failed(error) if error.kind == ProviderErrorKind::StreamInterrupted)
        );
    }

    #[test]
    fn transient_status_codes_are_recognized() {
        for status in [408, 429, 500, 502, 503, 599] {
            let error = ProviderError::new(ProviderErrorKind::InvalidRequest, "status")
                .with_status_code(status);
            assert!(
                is_transient_provider_error(&error),
                "status {status} must be transient"
            );
        }
        let bad_request =
            ProviderError::new(ProviderErrorKind::InvalidRequest, "bad").with_status_code(400);
        assert!(!is_transient_provider_error(&bad_request));
        let expired = ProviderError::new(ProviderErrorKind::ExpiredPreviousResponseId, "expired")
            .with_status_code(429);
        assert!(!is_transient_provider_error(&expired));
        let cancelled =
            ProviderError::new(ProviderErrorKind::Cancelled, "cancelled").with_status_code(500);
        assert!(!is_transient_provider_error(&cancelled));
    }

    #[test]
    fn observer_records_two_attempts_retry_fields_and_final_current_attempt() {
        let request = sample_request();
        let attempts = ScriptedAttempts::new(vec![
            vec![failed(ProviderErrorKind::Server, Some(500))],
            vec![completed()],
        ]);
        let sleeper = Arc::new(RecordingSleeper::default());
        let observer = RecordingObserver::default();
        let mut stream = RetryEventStream::new_with_observer(
            RetryPolicy::new(1),
            Arc::new(NoJitter),
            Arc::clone(&sleeper) as Arc<dyn RetrySleeper>,
            CancelToken::new(),
            request.clone(),
            &observer,
            observed_factory(&attempts, &observer),
        );
        let events = collect(&mut stream);
        assert_eq!(attempts.attempts(), 2);
        assert_eq!(events, vec![completed()]);
        assert_eq!(observer.attempts(), vec![(nz(1), nz(2)), (nz(2), nz(2))]);
        let retries = observer.retries();
        assert_eq!(retries.len(), 1);
        assert_eq!(retries[0].attempt, nz(1));
        assert_eq!(retries[0].max_attempts, nz(2));
        assert_eq!(retries[0].delay, Duration::from_secs(2));
        assert_eq!(retries[0].error.kind, ProviderErrorKind::Server);
        assert_eq!(retries[0].error.status_code, Some(500));
        assert_eq!(retries[0].error.message, "transient failure");
        assert_eq!(sleeper.delays(), vec![Duration::from_secs(2)]);
        assert_eq!(observer.current_attempt(), nz(2));
        assert_eq!(observer.requests().len(), 3);
        assert!(observer.requests().iter().all(|seen| seen == &request));
    }

    #[test]
    fn observer_receives_exact_capped_retry_delay() {
        let attempts = ScriptedAttempts::new(vec![
            vec![failed(
                ProviderErrorKind::RateLimit {
                    retry_after: Some(Duration::from_secs(120)),
                },
                Some(429),
            )],
            vec![completed()],
        ]);
        let sleeper = Arc::new(RecordingSleeper::default());
        let observer = RecordingObserver::default();
        let mut stream = RetryEventStream::new_with_observer(
            RetryPolicy::new(1).with_max_delay(Duration::from_secs(10)),
            Arc::new(FixedJitter(Duration::from_secs(1))),
            Arc::clone(&sleeper) as Arc<dyn RetrySleeper>,
            CancelToken::new(),
            sample_request(),
            &observer,
            observed_factory(&attempts, &observer),
        );
        let events = collect(&mut stream);
        assert_eq!(events, vec![completed()]);
        assert_eq!(sleeper.delays(), vec![Duration::from_secs(10)]);
        let retries = observer.retries();
        assert_eq!(retries.len(), 1);
        assert_eq!(retries[0].delay, Duration::from_secs(10));
        assert_eq!(retries[0].attempt, nz(1));
        assert_eq!(retries[0].max_attempts, nz(2));
    }

    #[test]
    fn observer_stop_during_backoff_does_not_start_next_attempt() {
        let attempts = ScriptedAttempts::new(vec![
            vec![failed(ProviderErrorKind::Server, Some(500))],
            vec![completed()],
        ]);
        let cancel = CancelToken::new();
        let observer = RecordingObserver::default();
        let mut stream = RetryEventStream::new_with_observer(
            RetryPolicy::new(1),
            Arc::new(NoJitter),
            Arc::new(PendingUntilCancel),
            cancel.clone(),
            sample_request(),
            &observer,
            observed_factory(&attempts, &observer),
        );
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let mut pinned = Pin::new(&mut stream);
        assert!(matches!(pinned.as_mut().poll_next(&mut cx), Poll::Pending));
        assert_eq!(attempts.attempts(), 1);
        assert_eq!(observer.attempts(), vec![(nz(1), nz(2))]);
        assert_eq!(observer.retries().len(), 1);
        assert_eq!(observer.current_attempt(), nz(1));
        cancel.cancel();
        match pinned.as_mut().poll_next(&mut cx) {
            Poll::Ready(Some(StreamEvent::Failed(error))) => {
                assert_eq!(error.kind, ProviderErrorKind::Cancelled);
            }
            other => panic!("expected cancelled failure, got {other:?}"),
        }
        assert!(matches!(
            pinned.as_mut().poll_next(&mut cx),
            Poll::Ready(None)
        ));
        assert_eq!(attempts.attempts(), 1);
        assert_eq!(
            observer.attempts(),
            vec![(nz(1), nz(2))],
            "Stop during backoff must not start attempt 2"
        );
        assert_eq!(observer.retries().len(), 1);
        assert_eq!(observer.current_attempt(), nz(1));
    }

    #[test]
    fn observer_emits_no_retry_after_output_or_non_transient_failure() {
        let cases = [
            vec![
                StreamEvent::TextDelta("partial".to_owned()),
                failed(ProviderErrorKind::Server, Some(500)),
            ],
            vec![failed(
                ProviderErrorKind::ExpiredPreviousResponseId,
                Some(400),
            )],
        ];
        for script in cases {
            let attempts = ScriptedAttempts::new(vec![script, vec![completed()]]);
            let sleeper = Arc::new(RecordingSleeper::default());
            let observer = RecordingObserver::default();
            let mut stream = RetryEventStream::new_with_observer(
                RetryPolicy::default(),
                Arc::new(NoJitter),
                Arc::clone(&sleeper) as Arc<dyn RetrySleeper>,
                CancelToken::new(),
                sample_request(),
                &observer,
                observed_factory(&attempts, &observer),
            );
            let events = collect(&mut stream);
            assert_eq!(attempts.attempts(), 1);
            assert!(sleeper.delays().is_empty());
            assert_eq!(observer.attempts(), vec![(nz(1), nz(4))]);
            assert!(observer.retries().is_empty());
            assert_eq!(observer.current_attempt(), nz(1));
            assert!(matches!(events.last(), Some(StreamEvent::Failed(_))));
        }
    }

    #[test]
    fn observer_records_final_current_attempt_after_retry_exhaustion() {
        let attempts = ScriptedAttempts::new(vec![
            vec![failed(ProviderErrorKind::Server, Some(500))],
            vec![failed(ProviderErrorKind::Overload, Some(503))],
            vec![completed()],
        ]);
        let observer = RecordingObserver::default();
        let mut stream = RetryEventStream::new_with_observer(
            RetryPolicy::new(1),
            Arc::new(NoJitter),
            Arc::new(RecordingSleeper::default()),
            CancelToken::new(),
            sample_request(),
            &observer,
            observed_factory(&attempts, &observer),
        );
        let events = collect(&mut stream);
        assert_eq!(attempts.attempts(), 2);
        assert_eq!(observer.attempts(), vec![(nz(1), nz(2)), (nz(2), nz(2))]);
        let retries = observer.retries();
        assert_eq!(retries.len(), 1);
        assert_eq!(retries[0].attempt, nz(1));
        assert_eq!(retries[0].error.kind, ProviderErrorKind::Server);
        assert_eq!(observer.current_attempt(), nz(2));
        assert!(
            matches!(events.as_slice(), [StreamEvent::Failed(error)] if error.kind == ProviderErrorKind::Overload)
        );
    }
}
