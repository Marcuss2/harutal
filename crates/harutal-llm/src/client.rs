//! Canonical LLM client implementation over the two owned wire adapters.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use harutal_core::SecretString;
use harutal_core::ids::{ModelId, ProviderId};
use harutal_core::llm::{
    DiscoveredModel, EventStream, GenerateRequest, ModelCapabilities, ModelDiscoveryRequest,
    ProviderError, RequestProtocol, StreamEvent,
};
use harutal_core::traits::{AttemptObserver, BlobReader, CancelToken, LlmClient};
use secrecy::ExposeSecret as _;

use crate::discovery::ModelDiscovery;
use crate::retry::{
    DEFAULT_MAX_RETRIES, DeterministicJitter, Jitter, RetryPolicy, RetrySleeper, TokioRetrySleeper,
    retrying_stream, retrying_stream_with_observer,
};

/// Default total request timeout for provider generation requests (600 seconds).
const DEFAULT_PROVIDER_TIMEOUT: Duration = Duration::from_secs(600);
/// Upper bound for the generation client TCP connect timeout (15 seconds).
const PROVIDER_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Resolves per-provider credentials, capabilities, timeout, and retry settings for
/// [`HttpLlmClient`].
pub trait ProviderResolver: Send + Sync {
    /// Resolves the provider credential at request time.
    ///
    /// # Errors
    ///
    /// Returns a normalized provider error when the credential is unavailable.
    fn credential(&self, provider: &ProviderId) -> Result<SecretString, ProviderError>;

    /// Returns resolved capabilities for the provider/model route.
    fn capabilities(&self, provider: &ProviderId, model: &ModelId) -> ModelCapabilities;

    /// Returns the configured transient retry count for the provider.
    fn max_retries(&self, provider: &ProviderId) -> u32;

    /// Returns the total HTTP request timeout for provider generation requests.
    ///
    /// The default is 600 seconds to preserve implementors that predate configurable
    /// provider timeouts.
    fn timeout(&self, _provider: &ProviderId) -> Duration {
        DEFAULT_PROVIDER_TIMEOUT
    }
}

/// `LlmClient` implementation over the Chat Completions and Responses wire adapters.
///
/// This public API exposes only canonical Harutal types: no `reqwest` or `serde_json` wire
/// types leak out. The client applies pre-output-only transient retries and delegates stateful
/// expired-chain recovery to the session actor (it only propagates the typed error).
pub struct HttpLlmClient {
    resolver: Arc<dyn ProviderResolver>,
    generation_http: reqwest::Client,
    retry: RetryPolicy,
    jitter: Arc<dyn Jitter>,
    sleeper: Arc<dyn RetrySleeper>,
    discovery: ModelDiscovery,
}

impl HttpLlmClient {
    /// Creates a client using the supplied resolver and Harutal cache directory.
    ///
    /// The cache directory is normally `$XDG_CACHE_HOME/harutal`; callers supply it explicitly
    /// so tests never touch the global home directory.
    #[must_use]
    pub fn new(resolver: Arc<dyn ProviderResolver>, cache_dir: impl Into<PathBuf>) -> Self {
        let discovery_http = reqwest::Client::new();
        Self {
            resolver,
            generation_http: build_pooled_generation_client(),
            retry: RetryPolicy::default(),
            jitter: Arc::new(DeterministicJitter),
            sleeper: Arc::new(TokioRetrySleeper),
            discovery: ModelDiscovery::new(cache_dir).with_http_client(discovery_http),
        }
    }

    /// Replaces the retry delay policy; per-provider retry counts still come from the resolver.
    #[must_use]
    pub fn with_retry_policy(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// Replaces the deterministic jitter source.
    #[must_use]
    pub fn with_jitter(mut self, jitter: Arc<dyn Jitter>) -> Self {
        self.jitter = jitter;
        self
    }

    /// Replaces the cancellable retry sleeper.
    #[must_use]
    pub fn with_sleeper(mut self, sleeper: Arc<dyn RetrySleeper>) -> Self {
        self.sleeper = sleeper;
        self
    }

    /// Replaces the explicit model discovery transport and cache.
    #[must_use]
    pub fn with_discovery(mut self, discovery: ModelDiscovery) -> Self {
        self.discovery = discovery;
        self
    }
}

/// Builds the pooled generation HTTP client shared across requests.
///
/// Per-provider total request timeouts are applied on each `RequestBuilder`, so connections
/// remain reusable across steps while every request keeps its configured deadline.
fn build_pooled_generation_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(PROVIDER_CONNECT_TIMEOUT)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

impl LlmClient for HttpLlmClient {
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
        let credential = match self.resolver.credential(&provider) {
            Ok(credential) => credential,
            Err(error) => return Box::pin(FailedStream::new(error)),
        };
        let capabilities = self.resolver.capabilities(&provider, &model);
        let mut policy = self.retry.clone();
        policy.max_retries = self.resolver.max_retries(&provider);
        let timeout = self.resolver.timeout(&provider);
        let generation_http = self.generation_http.clone();
        let jitter = Arc::clone(&self.jitter);
        let sleeper = Arc::clone(&self.sleeper);
        let attempt_cancel = cancel.clone();
        let observer_request = observer.map(|_| request.clone());
        let factory = move || -> Pin<Box<dyn EventStream + 'a>> {
            let request = request.clone();
            let capabilities = capabilities.clone();
            let credential = credential.clone();
            let cancel = attempt_cancel.clone();
            if timeout.is_zero() {
                let secrets = [credential.expose_secret()];
                return Box::pin(FailedStream::new(crate::error::timeout(
                    "provider timeout must be greater than zero",
                    &secrets,
                )));
            }
            let http = generation_http.clone();
            let is_chat = matches!(&request.protocol, RequestProtocol::ChatCompletions);
            if is_chat {
                crate::chat::stream_chat(
                    request,
                    capabilities,
                    http,
                    credential,
                    timeout,
                    blobs,
                    cancel,
                )
            } else {
                crate::responses::stream_responses(
                    request,
                    capabilities,
                    http,
                    credential,
                    timeout,
                    blobs,
                    cancel,
                )
            }
        };
        let stream = match (observer_request, observer) {
            (Some(observer_request), Some(observer)) => retrying_stream_with_observer(
                policy,
                jitter,
                sleeper,
                cancel,
                observer_request,
                observer,
                factory,
            ),
            _ => retrying_stream(policy, jitter, sleeper, cancel, factory),
        };
        Box::pin(stream)
    }

    fn discover_models<'a>(
        &'a self,
        request: &ModelDiscoveryRequest,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<DiscoveredModel>, ProviderError>> + Send + 'a>>
    {
        let request = request.clone();
        Box::pin(async move {
            let credential = self.resolver.credential(&request.provider)?;
            self.discovery.fetch(&request, &credential, cancel).await
        })
    }
}

struct FailedStream {
    error: Option<ProviderError>,
}

impl FailedStream {
    fn new(error: ProviderError) -> Self {
        Self { error: Some(error) }
    }
}

impl EventStream for FailedStream {
    fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<StreamEvent>> {
        Poll::Ready(self.error.take().map(StreamEvent::Failed))
    }
}

/// Default retry count used when a resolver does not override the policy count.
pub const DEFAULT_PROVIDER_MAX_RETRIES: u32 = DEFAULT_MAX_RETRIES;

#[cfg(test)]
mod tests;
