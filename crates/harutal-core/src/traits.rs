//! Cross-crate infrastructure seams owned by the domain core.
//!
//! These traits keep dependency direction strictly acyclic: `harutal-core` cannot depend on
//! `harutal-store`, `harutal-config`, `harutal-llm`, `harutal-runtime`, or
//! `harutal-agent`. Async-shaped operations use standard Rust `Future` and the core-owned
//! `EventStream` trait so no async runtime dependency is forced on the core crate.

use std::future::Future;
use std::num::NonZeroU32;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use secrecy::SecretString;

use crate::error::{ImageError, ToolError};
use crate::events::{ResetReason, SessionEvent};
use crate::ids::{CallId, Seq, SessionId, Sha256Digest};
use crate::llm::{
    DiscoveredModel, EventStream, GenerateRequest, ModelDiscoveryRequest, ProviderError,
};
use crate::policy::ToolContext;
use crate::tools::{HostToolCall, HostToolOutput, RunOutcome, RunSpec, ToolDescriptor};

/// Shared cancellation state for a cancellable operation.
#[derive(Debug, Default)]
struct CancelState {
    cancelled: AtomicBool,
    wakers: Mutex<Vec<Waker>>,
}

/// A cloneable cancellation token used by all cross-crate operations.
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    inner: Arc<CancelState>,
}

impl CancelToken {
    /// Creates a fresh, non-cancelled token.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests cancellation and wakes all registered waiters.
    pub fn cancel(&self) {
        if !self.inner.cancelled.swap(true, Ordering::SeqCst) {
            let wakers = {
                let mut guard = self
                    .inner
                    .wakers
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                std::mem::take(&mut *guard)
            };
            for waker in wakers {
                waker.wake();
            }
        }
    }

    /// Returns whether cancellation has been requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    /// Returns a future that resolves when this token is cancelled.
    #[must_use]
    pub fn cancelled(&self) -> CancelledFuture {
        CancelledFuture {
            token: self.clone(),
        }
    }
}

/// Future returned by `CancelToken::cancelled`.
#[derive(Debug)]
pub struct CancelledFuture {
    token: CancelToken,
}

impl Future for CancelledFuture {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        if this.token.is_cancelled() {
            return Poll::Ready(());
        }
        let mut guard = this
            .token
            .inner
            .wakers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if this.token.is_cancelled() {
            return Poll::Ready(());
        }
        guard.push(cx.waker().clone());
        Poll::Pending
    }
}

/// Read access to immutable session image blobs.
///
/// `harutal-llm` resolves image bytes through `&dyn BlobReader` and never depends on
/// `harutal-store`.
pub trait BlobReader: Send + Sync {
    /// Reads the raw bytes of a content-addressed image blob.
    ///
    /// # Errors
    ///
    /// Returns `ImageError::MissingBlob` when the blob does not exist or
    /// `ImageError::Invalid` when stored bytes fail verification.
    fn read_blob(&self, digest: &Sha256Digest) -> Result<Vec<u8>, ImageError>;
}

/// Durable session log and blob store seam.
///
/// Writer and reader types are associated so the store crate can provide concrete session
/// handles without the core depending on it. The error type is likewise store-owned.
pub trait SessionStore: BlobReader {
    /// Concrete writer handle returned by `open_writer`.
    type Writer;
    /// Concrete read-only viewer handle returned by `open_readonly`.
    type Reader;
    /// Store-specific error type.
    type Error;

    /// Opens the single-writer handle for a session.
    ///
    /// # Errors
    ///
    /// Returns the store error when the lock cannot be acquired, the header is invalid, or the
    /// log cannot be repaired.
    fn open_writer(&self, id: SessionId) -> Result<Self::Writer, Self::Error>;

    /// Opens a read-only viewer for a session without mutating the log.
    ///
    /// # Errors
    ///
    /// Returns the store error when the session cannot be opened or its header is unsupported.
    fn open_readonly(&self, id: SessionId) -> Result<Self::Reader, Self::Error>;

    /// Appends one atomic batch of events to the active session log.
    ///
    /// # Errors
    ///
    /// Returns the store error when the log is not writable or the append fails validation.
    fn append_batch(&self, events: &[SessionEvent]) -> Result<Vec<Seq>, Self::Error>;

    /// Stores an immutable content-addressed blob, deduplicating identical content.
    ///
    /// # Errors
    ///
    /// Returns the store error when validation or the atomic write fails.
    fn put_blob(&self, bytes: &[u8]) -> Result<Sha256Digest, Self::Error>;
}

/// Resolves, saves, and deletes provider credentials.
///
/// Reference, name, outcome, and error types are associated so `harutal-config` owns its
/// `credential:` / `env:` reference grammar and fallback-store result types without
/// reversing the dependency direction.
pub trait CredentialResolver {
    /// Parsed credential reference (keychain-or-fallback or explicit environment variable).
    type Reference;
    /// Validated credential name.
    type Name;
    /// Save outcome (for example keychain or fallback file).
    type Outcome;
    /// Resolver-specific error type.
    type Error;

    /// Resolves a credential reference to a secret value in the host only.
    ///
    /// # Errors
    ///
    /// Returns the resolver error when the credential is missing or the referenced environment
    /// variable is unset.
    fn resolve(&self, reference: &Self::Reference) -> Result<SecretString, Self::Error>;

    /// Saves a secret under a credential name, preferring the OS keychain.
    ///
    /// # Errors
    ///
    /// Returns the resolver error when neither the keychain nor the fallback file can be written.
    fn save(&self, name: &Self::Name, secret: &SecretString) -> Result<Self::Outcome, Self::Error>;

    /// Deletes Harutal-owned entries for a credential name from both stores.
    ///
    /// # Errors
    ///
    /// Returns the resolver error when cleanup fails.
    fn delete(&self, name: &Self::Name) -> Result<(), Self::Error>;
}

/// Provider wire client seam implemented by `harutal-llm`.
pub trait LlmClient: Send + Sync {
    /// Starts one streaming generation request.
    ///
    /// The returned standard-Rust stream yields `StreamEvent` values, ending with a terminal
    /// `Completed`, `Incomplete`, or `Failed` event. Cancellation is signalled through
    /// `cancel` and the request must stop promptly without auto-retry.
    fn stream<'a>(
        &'a self,
        request: GenerateRequest,
        blobs: &'a dyn BlobReader,
        cancel: CancelToken,
    ) -> Pin<Box<dyn EventStream + 'a>>;

    /// Starts one streaming generation request while reporting attempt and retry accounting to
    /// `observer`.
    ///
    /// The default implementation ignores the observer and delegates to [`LlmClient::stream`], so
    /// existing client fakes remain compatible.
    fn stream_with_observer<'a>(
        &'a self,
        request: GenerateRequest,
        blobs: &'a dyn BlobReader,
        cancel: CancelToken,
        observer: Option<&'a dyn AttemptObserver>,
    ) -> Pin<Box<dyn EventStream + 'a>> {
        let _ = observer;
        self.stream(request, blobs, cancel)
    }

    /// Performs an explicit `GET /models` discovery call.
    ///
    /// # Errors
    ///
    /// Returns a normalized `ProviderError` when the request fails, is cancelled, or the
    /// response exceeds the discovery caps.
    fn discover_models(
        &self,
        request: &ModelDiscoveryRequest,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<DiscoveredModel>, ProviderError>> + Send + '_>>;
}

/// Observer for provider request attempt and retry accounting.
///
/// `harutal-llm` invokes these callbacks from its retrying stream so the session actor can
/// record `request/attempt` and `request/retry` events without the wire layer depending on
/// the event log. Implementations track the current attempt themselves and expose it through
/// [`AttemptObserver::current_attempt`].
pub trait AttemptObserver: Send + Sync {
    /// Called immediately before each provider attempt starts.
    ///
    /// `attempt` is the 1-based attempt number and `max_attempts` is the configured attempt
    /// budget for the request.
    fn on_attempt(&self, request: &GenerateRequest, attempt: NonZeroU32, max_attempts: NonZeroU32);

    /// Called when a transient failure of `attempt` scheduled a retry after `delay`.
    ///
    /// `delay` is the exact capped backoff handed to the retry sleeper, and `error` is the
    /// sanitized provider error that caused the retry. `attempt` is the failed 1-based attempt
    /// number.
    fn on_retry(
        &self,
        request: &GenerateRequest,
        attempt: NonZeroU32,
        max_attempts: NonZeroU32,
        delay: Duration,
        error: &ProviderError,
    );

    /// Returns the 1-based attempt number currently in progress.
    fn current_attempt(&self) -> NonZeroU32;
}

/// Persistent Python code-runtime seam implemented by `harutal-runtime`.
pub trait CodeRuntime: Send + Sync {
    /// Runs one Python program, invoking host tools through `bindings`.
    ///
    /// The returned future resolves to a bounded `RunOutcome` and must respect `cancel`.
    fn run<'a>(
        &'a self,
        spec: RunSpec,
        bindings: &'a dyn BindingHost,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = RunOutcome> + Send + 'a>>;

    /// Resets the persistent worker for a session, discarding prior program state.
    fn reset(&self, session_id: SessionId, reason: ResetReason);
}

/// Host-side receiver for nested SDK tool calls from the Python worker.
pub trait BindingHost: Send + Sync {
    /// Executes one typed host tool call through policy, approvals, and limits.
    ///
    /// # Errors
    ///
    /// Returns a typed `ToolError` for policy denials, approval denials, validation failures,
    /// limits, cancellation, or execution failures.
    fn invoke(
        &self,
        call_id: CallId,
        call: HostToolCall,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<HostToolOutput, ToolError>> + Send + '_>>;
}

/// Built-in host tool executor seam implemented by `harutal-agent`.
pub trait ToolExecutor: Send + Sync {
    /// Returns the deterministic descriptors of the tools implemented by this executor.
    fn descriptors(&self) -> &[ToolDescriptor];

    /// Executes one typed host tool call.
    ///
    /// # Errors
    ///
    /// Returns a typed `ToolError` for validation, permission, approval, path, or I/O failures.
    fn execute(
        &self,
        ctx: &ToolContext,
        call: HostToolCall,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<HostToolOutput, ToolError>> + Send + '_>>;
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;
    use std::sync::atomic::AtomicU32;

    use super::*;
    use crate::content::OriginIdentity;
    use crate::ids::{ApiProtocol, BaseUrl, ModelId, ProviderId};
    use crate::llm::{RequestProtocol, StreamEvent, WireToolMode};

    struct DummyBlobs;

    impl BlobReader for DummyBlobs {
        fn read_blob(&self, _digest: &Sha256Digest) -> Result<Vec<u8>, ImageError> {
            Ok(vec![1, 2, 3])
        }
    }

    #[test]
    fn cancel_token_transitions_once_and_is_cloneable() {
        let token = CancelToken::new();
        let clone = token.clone();
        assert!(!token.is_cancelled());
        assert!(!clone.is_cancelled());

        token.cancel();
        assert!(token.is_cancelled());
        assert!(clone.is_cancelled());
        // Repeated cancellation is idempotent.
        clone.cancel();
        assert!(token.is_cancelled());
    }

    #[test]
    fn cancelled_future_is_pending_until_cancel_then_ready() {
        let token = CancelToken::new();
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let mut future = std::pin::pin!(token.cancelled());

        assert!(matches!(future.as_mut().poll(&mut cx), Poll::Pending));
        token.cancel();
        assert!(matches!(future.as_mut().poll(&mut cx), Poll::Ready(())));

        // A future created after cancellation is immediately ready.
        let mut ready = std::pin::pin!(token.cancelled());
        assert!(matches!(ready.as_mut().poll(&mut cx), Poll::Ready(())));
    }

    #[test]
    fn blob_reader_is_object_safe_and_used_through_dyn() {
        let blobs = DummyBlobs;
        let reader: &dyn BlobReader = &blobs;
        let digest: Sha256Digest =
            serde_json::from_value(serde_json::Value::String("a".repeat(64))).unwrap();
        assert_eq!(reader.read_blob(&digest).unwrap(), vec![1, 2, 3]);
    }

    fn sample_generate_request() -> GenerateRequest {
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
            system: "system".to_owned(),
            history: Vec::new(),
            tool_mode: WireToolMode::CodeMode,
            reasoning: None,
            output_limit: NonZeroU64::new(1024).unwrap(),
            prompt_cache_key: None,
            session_id: None,
        }
    }

    struct CountingObserver {
        current: AtomicU32,
        retries: AtomicU32,
    }

    impl AttemptObserver for CountingObserver {
        fn on_attempt(
            &self,
            _request: &GenerateRequest,
            attempt: NonZeroU32,
            _max_attempts: NonZeroU32,
        ) {
            self.current.store(attempt.get(), Ordering::SeqCst);
        }

        fn on_retry(
            &self,
            _request: &GenerateRequest,
            _attempt: NonZeroU32,
            _max_attempts: NonZeroU32,
            _delay: Duration,
            _error: &ProviderError,
        ) {
            self.retries.fetch_add(1, Ordering::SeqCst);
        }

        fn current_attempt(&self) -> NonZeroU32 {
            NonZeroU32::new(self.current.load(Ordering::SeqCst)).unwrap_or(NonZeroU32::MIN)
        }
    }

    struct EmptyStream;

    impl EventStream for EmptyStream {
        fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<StreamEvent>> {
            Poll::Ready(None)
        }
    }

    struct FakeLlm;

    impl LlmClient for FakeLlm {
        fn stream<'a>(
            &'a self,
            _request: GenerateRequest,
            _blobs: &'a dyn BlobReader,
            _cancel: CancelToken,
        ) -> Pin<Box<dyn EventStream + 'a>> {
            Box::pin(EmptyStream)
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

    #[test]
    fn attempt_observer_is_object_safe_and_tracks_current_attempt() {
        let observer = CountingObserver {
            current: AtomicU32::new(1),
            retries: AtomicU32::new(0),
        };
        let dyn_observer: &dyn AttemptObserver = &observer;
        let request = sample_generate_request();
        dyn_observer.on_attempt(
            &request,
            NonZeroU32::new(2).unwrap(),
            NonZeroU32::new(4).unwrap(),
        );
        assert_eq!(dyn_observer.current_attempt().get(), 2);
        let error = ProviderError::new(crate::llm::ProviderErrorKind::Server, "boom");
        dyn_observer.on_retry(
            &request,
            NonZeroU32::new(1).unwrap(),
            NonZeroU32::new(4).unwrap(),
            Duration::from_secs(2),
            &error,
        );
        assert_eq!(observer.retries.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn default_stream_with_observer_delegates_to_stream_for_legacy_fakes() {
        let client = FakeLlm;
        let blobs = DummyBlobs;
        let observer = CountingObserver {
            current: AtomicU32::new(1),
            retries: AtomicU32::new(0),
        };
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        for observer in [None, Some(&observer as &dyn AttemptObserver)] {
            let mut stream = client.stream_with_observer(
                sample_generate_request(),
                &blobs,
                CancelToken::new(),
                observer,
            );
            assert!(matches!(
                stream.as_mut().poll_next(&mut cx),
                Poll::Ready(None)
            ));
        }
        assert_eq!(observer.current_attempt().get(), 1);
    }
}
