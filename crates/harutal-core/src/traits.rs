//! Cross-crate infrastructure seams owned by the domain core.
//!
//! These traits keep dependency direction strictly acyclic: `harutal-core` cannot depend on
//! `harutal-store`, `harutal-config`, `harutal-llm`, `harutal-runtime`, or
//! `harutal-agent`. Async-shaped operations use standard Rust `Future` and the core-owned
//! `EventStream` trait so no async runtime dependency is forced on the core crate.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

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
    use super::*;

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
}
