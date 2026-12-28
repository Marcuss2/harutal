//! Unit tests for `retry`.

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
        session_id: None,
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
    fn on_attempt(&self, request: &GenerateRequest, attempt: NonZeroU32, max_attempts: NonZeroU32) {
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
