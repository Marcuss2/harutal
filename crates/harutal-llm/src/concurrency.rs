//! Per-`(ProviderId, ModelId)` concurrent provider request gating (ADR 0049).
//!
//! One [`ModelConcurrencyGate`] is shared by every root session and subagent in a host process.
//! Permits are acquired before a provider HTTP request (and its timeout) starts and waiting is
//! cooperatively cancellable through the request's [`CancelToken`].

use std::collections::BTreeMap;
use std::future::Future;
use std::num::NonZeroU32;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use harutal_core::ids::{ModelId, ProviderId};
use harutal_core::llm::{
    DiscoveredModel, EventStream, GenerateRequest, ModelDiscoveryRequest, ProviderError,
    ProviderErrorKind, StreamEvent,
};
use harutal_core::traits::{AttemptObserver, BlobReader, CancelToken, LlmClient};
use tokio::sync::watch;

/// One shared per-model concurrency gate keyed by `(ProviderId, ModelId)`.
pub struct ModelConcurrencyGate {
    limits: Mutex<BTreeMap<(ProviderId, ModelId), Arc<LimitState>>>,
}

struct LimitState {
    state: Mutex<LimitInner>,
    version: watch::Sender<u64>,
}

struct LimitInner {
    limit: Option<usize>,
    active: usize,
}

impl LimitState {
    fn new(limit: Option<NonZeroU32>) -> Self {
        let (version, _rx) = watch::channel(0_u64);
        Self {
            state: Mutex::new(LimitInner {
                limit: limit.map(|value| usize::try_from(value.get()).unwrap_or(usize::MAX)),
                active: 0,
            }),
            version,
        }
    }

    fn set_limit(&self, limit: Option<NonZeroU32>) {
        let next = limit.map(|value| usize::try_from(value.get()).unwrap_or(usize::MAX));
        {
            let mut inner = lock(&self.state);
            if inner.limit == next {
                return;
            }
            inner.limit = next;
        }
        self.version
            .send_modify(|value| *value = value.wrapping_add(1));
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Held permit that releases one model concurrency slot when dropped.
pub struct ModelPermit {
    state: Arc<LimitState>,
}

impl Drop for ModelPermit {
    fn drop(&mut self) {
        {
            let mut inner = lock(&self.state.state);
            inner.active = inner.active.saturating_sub(1);
        }
        self.state
            .version
            .send_modify(|value| *value = value.wrapping_add(1));
    }
}

/// Outcome of waiting for a model concurrency permit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcquireError {
    /// The request's cancellation token fired while queued for a permit.
    Cancelled,
}

impl ModelConcurrencyGate {
    /// Creates a gate with no configured model limits (unlimited).
    #[must_use]
    pub fn new() -> Self {
        Self {
            limits: Mutex::new(BTreeMap::new()),
        }
    }

    fn state_for(&self, provider: &ProviderId, model: &ModelId) -> Arc<LimitState> {
        let key = (provider.clone(), model.clone());
        let mut limits = lock(&self.limits);
        Arc::clone(
            limits
                .entry(key)
                .or_insert_with(|| Arc::new(LimitState::new(None))),
        )
    }

    /// Updates the concurrency limit for one `(provider, model)` dynamically.
    pub fn set_limit(&self, provider: &ProviderId, model: &ModelId, limit: Option<NonZeroU32>) {
        let state = self.state_for(provider, model);
        state.set_limit(limit);
    }

    /// Replaces the full set of per-model concurrency limits dynamically.
    ///
    /// Models absent from `entries` become unlimited; already-held permits are unaffected.
    pub fn apply_limits(&self, entries: &[((ProviderId, ModelId), Option<NonZeroU32>)]) {
        let configured: BTreeMap<(ProviderId, ModelId), Option<NonZeroU32>> =
            entries.iter().cloned().collect();
        let mut limits = lock(&self.limits);
        limits.retain(|key, state| {
            configured.contains_key(key)
                || lock(&state.state).active > 0
                || state.version.receiver_count() > 0
        });
        for (key, limit) in configured {
            let state = limits
                .entry(key)
                .or_insert_with(|| Arc::new(LimitState::new(None)));
            state.set_limit(limit);
        }
    }

    /// Acquires one concurrency permit for `(provider, model)`, waiting cooperatively.
    ///
    /// # Errors
    ///
    /// Returns [`AcquireError::Cancelled`] immediately when `cancel` fires while queued.
    pub async fn acquire(
        &self,
        provider: &ProviderId,
        model: &ModelId,
        cancel: CancelToken,
    ) -> Result<ModelPermit, AcquireError> {
        let mut state = self.state_for(provider, model);
        let mut version = state.version.subscribe();
        loop {
            {
                let mut inner = lock(&state.state);
                if inner.limit.is_none_or(|limit| inner.active < limit) {
                    inner.active = inner.active.saturating_add(1);
                    return Ok(ModelPermit {
                        state: Arc::clone(&state),
                    });
                }
            }
            if cancel.is_cancelled() {
                return Err(AcquireError::Cancelled);
            }
            let cancelled = cancel.cancelled();
            tokio::pin!(cancelled);
            let replaced = tokio::select! {
                biased;
                () = &mut cancelled => return Err(AcquireError::Cancelled),
                changed = version.changed() => changed.is_err(),
            };
            if replaced {
                // The state entry was replaced; re-resolve the current limit state.
                state = self.state_for(provider, model);
                version = state.version.subscribe();
            }
        }
    }
}

impl Default for ModelConcurrencyGate {
    fn default() -> Self {
        Self::new()
    }
}

/// `LlmClient` wrapper that enforces a shared [`ModelConcurrencyGate`] before every request.
pub struct ConcurrencyLimitedLlmClient {
    inner: Arc<dyn LlmClient>,
    gate: Arc<ModelConcurrencyGate>,
}

impl ConcurrencyLimitedLlmClient {
    /// Wraps `inner` so every generation request acquires a per-model permit first.
    #[must_use]
    pub fn new(inner: Arc<dyn LlmClient>, gate: Arc<ModelConcurrencyGate>) -> Self {
        Self { inner, gate }
    }

    /// Returns the shared gate.
    #[must_use]
    pub fn gate(&self) -> &Arc<ModelConcurrencyGate> {
        &self.gate
    }
}

impl LlmClient for ConcurrencyLimitedLlmClient {
    fn stream<'a>(
        &'a self,
        request: GenerateRequest,
        blobs: &'a dyn BlobReader,
        cancel: CancelToken,
    ) -> Pin<Box<dyn EventStream + 'a>> {
        self.stream_with_observer(request, blobs, cancel, None)
    }

    fn stream_with_observer<'a>(
        &'a self,
        request: GenerateRequest,
        blobs: &'a dyn BlobReader,
        cancel: CancelToken,
        observer: Option<&'a dyn AttemptObserver>,
    ) -> Pin<Box<dyn EventStream + 'a>> {
        let provider = request.origin.provider.clone();
        let model = request.origin.model.clone();
        let gate = Arc::clone(&self.gate);
        let acquire_cancel = cancel.clone();
        let acquire: Pin<Box<dyn Future<Output = Result<ModelPermit, ProviderError>> + Send + 'a>> =
            Box::pin(async move {
                gate.acquire(&provider, &model, acquire_cancel)
                    .await
                    .map_err(|AcquireError::Cancelled| {
                        ProviderError::new(
                            ProviderErrorKind::Cancelled,
                            "request cancelled while waiting for a model concurrency permit",
                        )
                    })
            });
        let inner: &'a dyn LlmClient = self.inner.as_ref();
        let factory: StreamFactory<'a> =
            Box::new(move || inner.stream_with_observer(request, blobs, cancel, observer));
        Box::pin(GatedStream {
            acquire: Some(acquire),
            factory: Some(factory),
            inner: None,
            permit: None,
            finished: false,
        })
    }

    /// Model discovery is a provider-level catalog request, not a per-model generation request,
    /// so it is intentionally not gated by a per-model concurrency limit.
    fn discover_models<'a>(
        &'a self,
        request: &ModelDiscoveryRequest,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<DiscoveredModel>, ProviderError>> + Send + 'a>>
    {
        self.inner.discover_models(request, cancel)
    }
}

type AcquireFuture<'a> =
    Pin<Box<dyn Future<Output = Result<ModelPermit, ProviderError>> + Send + 'a>>;
type StreamFactory<'a> = Box<dyn FnOnce() -> Pin<Box<dyn EventStream + 'a>> + Send + 'a>;

struct GatedStream<'a> {
    acquire: Option<AcquireFuture<'a>>,
    factory: Option<StreamFactory<'a>>,
    inner: Option<Pin<Box<dyn EventStream + 'a>>>,
    permit: Option<ModelPermit>,
    finished: bool,
}

impl EventStream for GatedStream<'_> {
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<StreamEvent>> {
        if self.finished {
            return Poll::Ready(None);
        }
        if self.inner.is_none() {
            let Some(acquire) = self.acquire.as_mut() else {
                self.finished = true;
                return Poll::Ready(None);
            };
            match acquire.as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => {
                    self.acquire = None;
                    self.finished = true;
                    return Poll::Ready(Some(StreamEvent::Failed(error)));
                }
                Poll::Ready(Ok(permit)) => {
                    self.acquire = None;
                    self.permit = Some(permit);
                    let Some(factory) = self.factory.take() else {
                        self.finished = true;
                        return Poll::Ready(None);
                    };
                    self.inner = Some(factory());
                }
            }
        }
        let Some(inner) = self.inner.as_mut() else {
            self.finished = true;
            return Poll::Ready(None);
        };
        match inner.as_mut().poll_next(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(event)) => Poll::Ready(Some(event)),
            Poll::Ready(None) => {
                self.finished = true;
                self.inner = None;
                self.permit = None;
                Poll::Ready(None)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider() -> ProviderId {
        ProviderId::try_new("p").unwrap()
    }

    fn model() -> ModelId {
        ModelId::try_new("m").unwrap()
    }

    #[tokio::test]
    async fn enforces_limit_and_wakes_queued_waiter_on_release() {
        let gate = Arc::new(ModelConcurrencyGate::new());
        gate.set_limit(&provider(), &model(), NonZeroU32::new(1));
        let first = gate
            .acquire(&provider(), &model(), CancelToken::new())
            .await
            .unwrap();
        let gate2 = Arc::clone(&gate);
        let waiter = tokio::spawn(async move {
            let _permit = gate2
                .acquire(&provider(), &model(), CancelToken::new())
                .await
                .unwrap();
            7
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!waiter.is_finished());
        drop(first);
        let value = tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .expect("waiter wakes after permit release")
            .unwrap();
        assert_eq!(value, 7);
    }

    #[tokio::test]
    async fn waiting_acquisition_cancels_immediately() {
        let gate = Arc::new(ModelConcurrencyGate::new());
        gate.set_limit(&provider(), &model(), NonZeroU32::new(1));
        let _held = gate
            .acquire(&provider(), &model(), CancelToken::new())
            .await
            .unwrap();
        let cancel = CancelToken::new();
        let gate2 = Arc::clone(&gate);
        let cancel2 = cancel.clone();
        let waiter =
            tokio::spawn(async move { gate2.acquire(&provider(), &model(), cancel2).await });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!waiter.is_finished());
        cancel.cancel();
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .expect("cancel resolves immediately")
            .unwrap();
        assert_eq!(result.err(), Some(AcquireError::Cancelled));
    }

    #[tokio::test]
    async fn unchanged_limit_update_does_not_wake_waiters_or_cancel_removed_model() {
        let gate = Arc::new(ModelConcurrencyGate::new());
        gate.set_limit(&provider(), &model(), NonZeroU32::new(1));
        let _held = gate
            .acquire(&provider(), &model(), CancelToken::new())
            .await
            .unwrap();
        let gate2 = Arc::clone(&gate);
        let waiter = tokio::spawn(async move {
            gate2
                .acquire(&provider(), &model(), CancelToken::new())
                .await
                .map(|_permit| 5)
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!waiter.is_finished());
        // Re-applying the identical limit must not release or cancel the waiter.
        gate.apply_limits(&[((provider(), model()), NonZeroU32::new(1))]);
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!waiter.is_finished());
        // Removing the model from config keeps the active/queued state alive.
        gate.apply_limits(&[]);
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!waiter.is_finished());
        drop(_held);
        let value = tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .expect("waiter completes after permit release")
            .unwrap();
        assert_eq!(value.unwrap(), 5);
    }

    #[tokio::test]
    async fn dynamic_limit_update_applies_to_subsequent_requests() {
        let gate = Arc::new(ModelConcurrencyGate::new());
        gate.set_limit(&provider(), &model(), NonZeroU32::new(1));
        let _held = gate
            .acquire(&provider(), &model(), CancelToken::new())
            .await
            .unwrap();
        let gate2 = Arc::clone(&gate);
        let waiter = tokio::spawn(async move {
            let _permit = gate2
                .acquire(&provider(), &model(), CancelToken::new())
                .await
                .unwrap();
            1
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!waiter.is_finished());
        gate.set_limit(&provider(), &model(), NonZeroU32::new(2));
        let value = tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .expect("limit raise wakes waiter")
            .unwrap();
        assert_eq!(value, 1);
    }
}
