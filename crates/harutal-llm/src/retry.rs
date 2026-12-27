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
mod tests;
