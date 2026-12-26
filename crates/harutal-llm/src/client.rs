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

/// Builds the per-stream generation HTTP client with the configured total and connect timeouts.
fn build_generation_client(timeout: Duration) -> Result<reqwest::Client, String> {
    if timeout.is_zero() {
        return Err("provider timeout must be greater than zero".to_owned());
    }
    let connect_timeout = PROVIDER_CONNECT_TIMEOUT.min(timeout);
    reqwest::Client::builder()
        .timeout(timeout)
        .connect_timeout(connect_timeout)
        .build()
        .map_err(|error| {
            format!(
                "failed to build provider HTTP client: {}",
                error.without_url()
            )
        })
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
        let generation_http = build_generation_client(timeout);
        let jitter = Arc::clone(&self.jitter);
        let sleeper = Arc::clone(&self.sleeper);
        let attempt_cancel = cancel.clone();
        let observer_request = observer.map(|_| request.clone());
        let factory = move || -> Pin<Box<dyn EventStream + 'a>> {
            let request = request.clone();
            let capabilities = capabilities.clone();
            let credential = credential.clone();
            let cancel = attempt_cancel.clone();
            let http = match &generation_http {
                Ok(http) => http.clone(),
                Err(message) => {
                    let secrets = [credential.expose_secret()];
                    return Box::pin(FailedStream::new(crate::error::timeout(message, &secrets)));
                }
            };
            let is_chat = matches!(&request.protocol, RequestProtocol::ChatCompletions);
            if is_chat {
                crate::chat::stream_chat(request, capabilities, http, credential, blobs, cancel)
            } else {
                crate::responses::stream_responses(
                    request,
                    capabilities,
                    http,
                    credential,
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
mod tests {
    use std::future::Future;
    use std::net::{Ipv4Addr, SocketAddrV4};
    use std::num::NonZeroU32;
    use std::path::{Path, PathBuf};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use harutal_core::content::{OriginIdentity, UserContentPart};
    use harutal_core::error::ImageError;
    use harutal_core::ids::{ApiProtocol, BaseUrl, ResponseId, Sha256Digest};
    use harutal_core::llm::{HistoryItem, ProviderErrorKind, ResponsesRequestState, WireToolMode};
    use serde_json::json;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;
    use crate::test_support::{MockOpenAiServer, MockResponse};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let id = NEXT.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "harutal-llm-client-{}-{}-{label}",
                std::process::id(),
                id
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            if let Err(error) = std::fs::remove_dir_all(&self.path) {
                tracing::warn!(%error, "failed to remove client test temp directory");
            }
        }
    }

    struct NoBlobs;

    impl BlobReader for NoBlobs {
        fn read_blob(&self, _digest: &Sha256Digest) -> Result<Vec<u8>, ImageError> {
            Ok(Vec::new())
        }
    }

    struct TestResolver {
        credential: Result<SecretString, ProviderError>,
        capabilities: ModelCapabilities,
        max_retries: u32,
        timeout: Duration,
    }

    impl TestResolver {
        fn new() -> Self {
            Self {
                credential: Ok(SecretString::from("client-secret-canary".to_owned())),
                capabilities: ModelCapabilities::conservative_fallback(),
                max_retries: 3,
                timeout: DEFAULT_PROVIDER_TIMEOUT,
            }
        }
    }

    impl ProviderResolver for TestResolver {
        fn credential(&self, _provider: &ProviderId) -> Result<SecretString, ProviderError> {
            self.credential.clone()
        }

        fn capabilities(&self, _provider: &ProviderId, _model: &ModelId) -> ModelCapabilities {
            self.capabilities.clone()
        }

        fn max_retries(&self, _provider: &ProviderId) -> u32 {
            self.max_retries
        }

        fn timeout(&self, _provider: &ProviderId) -> Duration {
            self.timeout
        }
    }

    struct DefaultTimeoutResolver;

    impl ProviderResolver for DefaultTimeoutResolver {
        fn credential(&self, _provider: &ProviderId) -> Result<SecretString, ProviderError> {
            Ok(SecretString::from("client-secret-canary".to_owned()))
        }

        fn capabilities(&self, _provider: &ProviderId, _model: &ModelId) -> ModelCapabilities {
            ModelCapabilities::conservative_fallback()
        }

        fn max_retries(&self, _provider: &ProviderId) -> u32 {
            0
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

    fn generate_request(base_url: &str, protocol: RequestProtocol) -> GenerateRequest {
        let api = match &protocol {
            RequestProtocol::ChatCompletions => ApiProtocol::ChatCompletions,
            RequestProtocol::Responses { .. } => ApiProtocol::Responses,
        };
        GenerateRequest {
            origin: OriginIdentity {
                provider: ProviderId::try_new("mock".to_owned()).unwrap(),
                base_url: BaseUrl::parse(base_url).unwrap(),
                model: ModelId::try_new("mock-model".to_owned()).unwrap(),
                api,
                prompt_sha256: Sha256Digest::from_bytes(b"prompt"),
                sdk_sha256: Sha256Digest::from_bytes(b"sdk"),
            },
            protocol,
            system: "You are a test harness.".to_owned(),
            history: vec![HistoryItem::User {
                content: vec![UserContentPart::Text {
                    text: "hello".to_owned(),
                }],
            }],
            tool_mode: WireToolMode::CodeMode,
            reasoning: None,
            output_limit: std::num::NonZeroU64::new(1024).unwrap(),
            prompt_cache_key: None,
        }
    }

    fn nz(value: u32) -> NonZeroU32 {
        NonZeroU32::new(value).unwrap()
    }

    #[derive(Default)]
    struct ClientRecordingObserver {
        attempts: Mutex<Vec<(NonZeroU32, NonZeroU32)>>,
        retries: Mutex<Vec<(NonZeroU32, NonZeroU32, Duration, ProviderError)>>,
        current: AtomicU32,
    }

    impl ClientRecordingObserver {
        fn attempts(&self) -> Vec<(NonZeroU32, NonZeroU32)> {
            self.attempts.lock().unwrap().clone()
        }

        fn retries(&self) -> Vec<(NonZeroU32, NonZeroU32, Duration, ProviderError)> {
            self.retries.lock().unwrap().clone()
        }
    }

    impl AttemptObserver for ClientRecordingObserver {
        fn on_attempt(
            &self,
            _request: &GenerateRequest,
            attempt: NonZeroU32,
            max_attempts: NonZeroU32,
        ) {
            self.attempts.lock().unwrap().push((attempt, max_attempts));
            self.current.store(attempt.get(), Ordering::SeqCst);
        }

        fn on_retry(
            &self,
            _request: &GenerateRequest,
            attempt: NonZeroU32,
            max_attempts: NonZeroU32,
            delay: Duration,
            error: &ProviderError,
        ) {
            self.retries
                .lock()
                .unwrap()
                .push((attempt, max_attempts, delay, error.clone()));
        }

        fn current_attempt(&self) -> NonZeroU32 {
            NonZeroU32::new(self.current.load(Ordering::SeqCst)).unwrap_or(NonZeroU32::MIN)
        }
    }

    async fn collect_events(mut stream: Pin<Box<dyn EventStream + '_>>) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        while let Some(event) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
            events.push(event);
        }
        events
    }

    fn delayed_sse(body: &str, delay: Duration) -> MockResponse {
        let mut response = MockResponse::sse(body);
        response.chunk_delay = delay;
        response
    }

    async fn spawn_stalled_after_first_chunk_server(
        first_chunk: &'static str,
        stall: Duration,
    ) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let request_counter = Arc::clone(&requests);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let counter = Arc::clone(&request_counter);
                tokio::spawn(async move {
                    if read_full_request(&mut stream).await.is_err() {
                        return;
                    }
                    counter.fetch_add(1, Ordering::SeqCst);
                    let headers = concat!(
                        "HTTP/1.1 200 OK\r\n",
                        "Content-Type: text/event-stream\r\n",
                        "Connection: close\r\n\r\n"
                    );
                    if stream.write_all(headers.as_bytes()).await.is_err()
                        || stream.write_all(first_chunk.as_bytes()).await.is_err()
                        || stream.flush().await.is_err()
                    {
                        return;
                    }
                    tokio::time::sleep(stall).await;
                });
            }
        });
        (format!("http://{address}/v1"), requests)
    }

    async fn read_full_request(stream: &mut TcpStream) -> std::io::Result<()> {
        let mut buffer = Vec::new();
        let mut chunk = [0_u8; 2048];
        loop {
            let read = stream.read(&mut chunk).await?;
            if read == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "truncated request",
                ));
            }
            buffer.extend_from_slice(&chunk[..read]);
            let Some(header_end) = buffer.windows(4).position(|window| window == b"\r\n\r\n")
            else {
                continue;
            };
            let header_text = String::from_utf8_lossy(&buffer[..header_end]);
            let content_length = header_text
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buffer.len() >= header_end + 4 + content_length {
                return Ok(());
            }
        }
    }

    #[tokio::test]
    async fn stream_chat_retries_before_output_and_sends_bearer() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        server.push(
            "/v1/chat/completions",
            MockResponse::json(
                500,
                json!({"error": {"type": "server_error", "message": "try again"}}),
            ),
        );
        server.push(
            "/v1/chat/completions",
            MockResponse::sse(include_str!("../tests/fixtures/chat_text.sse")),
        );
        let temp = TempDir::new("chat-retry");
        let sleeper = Arc::new(RecordingSleeper::default());
        let client = HttpLlmClient::new(Arc::new(TestResolver::new()), temp.path())
            .with_jitter(Arc::new(crate::retry::NoJitter))
            .with_sleeper(Arc::clone(&sleeper) as Arc<dyn RetrySleeper>);
        let blobs = NoBlobs;
        let stream = client.stream(
            generate_request(&server.base_url(), RequestProtocol::ChatCompletions),
            &blobs,
            CancelToken::new(),
        );
        let events = collect_events(stream).await;
        assert_eq!(sleeper.delays(), vec![Duration::from_secs(2)]);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::TextDelta(text) if text == "Hello ")),
            "events: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::Completed { .. })),
            "events: {events:?}"
        );
        let captured = server.captured_requests();
        assert_eq!(captured.len(), 2);
        for request in &captured {
            assert_eq!(
                request.headers.get("authorization").map(String::as_str),
                Some("[REDACTED]")
            );
            assert!(!String::from_utf8_lossy(&request.body).contains("client-secret-canary"));
        }
    }

    #[tokio::test]
    async fn stream_missing_credential_emits_failed_without_http() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let temp = TempDir::new("missing-cred");
        let mut resolver = TestResolver::new();
        resolver.credential = Err(ProviderError::new(
            ProviderErrorKind::Auth,
            "credential unavailable",
        ));
        let client = HttpLlmClient::new(Arc::new(resolver), temp.path());
        let blobs = NoBlobs;
        let stream = client.stream(
            generate_request(&server.base_url(), RequestProtocol::ChatCompletions),
            &blobs,
            CancelToken::new(),
        );
        let events = collect_events(stream).await;
        assert_eq!(events.len(), 1);
        assert!(
            matches!(&events[0], StreamEvent::Failed(error) if error.kind == ProviderErrorKind::Auth)
        );
        assert!(server.captured_requests().is_empty());
    }

    #[tokio::test]
    async fn stream_with_observer_records_attempts_retries_and_sanitized_error() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        server.push(
            "/v1/chat/completions",
            MockResponse::json(
                500,
                json!({"error": {"type": "server_error", "message": "try again client-secret-canary"}}),
            ),
        );
        server.push(
            "/v1/chat/completions",
            MockResponse::sse(include_str!("../tests/fixtures/chat_text.sse")),
        );
        let temp = TempDir::new("observer");
        let sleeper = Arc::new(RecordingSleeper::default());
        let mut resolver = TestResolver::new();
        resolver.max_retries = 1;
        let client = HttpLlmClient::new(Arc::new(resolver), temp.path())
            .with_jitter(Arc::new(crate::retry::NoJitter))
            .with_sleeper(Arc::clone(&sleeper) as Arc<dyn RetrySleeper>);
        let blobs = NoBlobs;
        let observer = ClientRecordingObserver::default();
        let stream = client.stream_with_observer(
            generate_request(&server.base_url(), RequestProtocol::ChatCompletions),
            &blobs,
            CancelToken::new(),
            Some(&observer),
        );
        let events = collect_events(stream).await;
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::Completed { .. })),
            "events: {events:?}"
        );
        assert_eq!(observer.attempts(), vec![(nz(1), nz(2)), (nz(2), nz(2))]);
        let retries = observer.retries();
        assert_eq!(retries.len(), 1);
        assert_eq!(retries[0].0, nz(1));
        assert_eq!(retries[0].1, nz(2));
        assert_eq!(retries[0].2, Duration::from_secs(2));
        assert_eq!(retries[0].3.kind, ProviderErrorKind::Server);
        assert_eq!(retries[0].3.status_code, Some(500));
        assert!(!retries[0].3.message.contains("client-secret-canary"));
        assert!(!format!("{:?}", retries[0].3).contains("client-secret-canary"));
        assert_eq!(observer.current_attempt(), nz(2));
        assert_eq!(sleeper.delays(), vec![Duration::from_secs(2)]);
        assert_eq!(server.captured_requests().len(), 2);
    }

    #[tokio::test]
    async fn stream_with_observer_missing_credential_emits_no_attempt() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let temp = TempDir::new("observer-missing-cred");
        let mut resolver = TestResolver::new();
        resolver.credential = Err(ProviderError::new(
            ProviderErrorKind::Auth,
            "credential unavailable",
        ));
        let client = HttpLlmClient::new(Arc::new(resolver), temp.path());
        let blobs = NoBlobs;
        let observer = ClientRecordingObserver::default();
        let stream = client.stream_with_observer(
            generate_request(&server.base_url(), RequestProtocol::ChatCompletions),
            &blobs,
            CancelToken::new(),
            Some(&observer),
        );
        let events = collect_events(stream).await;
        assert_eq!(events.len(), 1);
        assert!(
            matches!(&events[0], StreamEvent::Failed(error) if error.kind == ProviderErrorKind::Auth)
        );
        assert!(observer.attempts().is_empty());
        assert!(observer.retries().is_empty());
        assert_eq!(observer.current_attempt(), nz(1));
        assert!(server.captured_requests().is_empty());
    }

    #[tokio::test]
    async fn stream_responses_propagates_expired_previous_response_id_without_retry() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        server.push(
            "/v1/responses",
            MockResponse::json(
                400,
                json!({
                    "error": {
                        "code": "previous_response_not_found",
                        "param": "previous_response_id",
                        "message": "Previous response with id 'resp_old' not found."
                    }
                }),
            ),
        );
        let temp = TempDir::new("expiry");
        let sleeper = Arc::new(RecordingSleeper::default());
        let client = HttpLlmClient::new(Arc::new(TestResolver::new()), temp.path())
            .with_sleeper(Arc::clone(&sleeper) as Arc<dyn RetrySleeper>);
        let blobs = NoBlobs;
        let protocol = RequestProtocol::Responses {
            state: ResponsesRequestState::Stateful {
                previous_response_id: Some(ResponseId::try_new("resp_old".to_owned()).unwrap()),
            },
        };
        let stream = client.stream(
            generate_request(&server.base_url(), protocol),
            &blobs,
            CancelToken::new(),
        );
        let events = collect_events(stream).await;
        assert_eq!(events.len(), 1);
        assert!(
            matches!(&events[0], StreamEvent::Failed(error) if error.kind == ProviderErrorKind::ExpiredPreviousResponseId),
            "events: {events:?}"
        );
        assert!(
            sleeper.delays().is_empty(),
            "expiry must not trigger transient backoff"
        );
        let captured = server.captured_requests();
        assert_eq!(
            captured.len(),
            1,
            "client must not retry expiry with partial history"
        );
        let body = captured[0].json().unwrap();
        assert_eq!(body["store"], json!(true));
        assert_eq!(body["previous_response_id"], json!("resp_old"));
        assert_eq!(body["parallel_tool_calls"], json!(false));
    }

    #[tokio::test]
    async fn stream_responses_stateless_dispatches_and_returns_response_id() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        server.push(
            "/v1/responses",
            MockResponse::sse(include_str!(
                "../tests/fixtures/responses_reasoning_tool.sse"
            )),
        );
        let temp = TempDir::new("responses");
        let client = HttpLlmClient::new(Arc::new(TestResolver::new()), temp.path());
        let blobs = NoBlobs;
        let protocol = RequestProtocol::Responses {
            state: ResponsesRequestState::Stateless,
        };
        let stream = client.stream(
            generate_request(&server.base_url(), protocol),
            &blobs,
            CancelToken::new(),
        );
        let events = collect_events(stream).await;
        assert!(
            events.iter().any(|event| matches!(
                event,
                StreamEvent::Completed { response_id: Some(id), .. } if id.as_ref() == "resp_offline_tool"
            )),
            "events: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::ToolCallDone { .. })),
            "events: {events:?}"
        );
        let captured = server.captured_requests();
        assert_eq!(captured.len(), 1);
        let body = captured[0].json().unwrap();
        assert_eq!(body["store"], json!(false));
        assert!(body.get("previous_response_id").is_none());
        assert_eq!(body["parallel_tool_calls"], json!(false));
    }

    #[tokio::test]
    async fn discover_models_uses_resolver_credential_and_supplied_cache_dir() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        server.push(
            "/v1/models",
            MockResponse::json(
                200,
                json!({"object": "list", "data": [{"id": "m1", "context_length": 1000000}]}),
            ),
        );
        let temp = TempDir::new("client-discovery");
        let client = HttpLlmClient::new(Arc::new(TestResolver::new()), temp.path());
        let request = ModelDiscoveryRequest {
            provider: ProviderId::try_new("mock".to_owned()).unwrap(),
            base_url: BaseUrl::parse(&server.base_url()).unwrap(),
            api: ApiProtocol::Responses,
        };
        let models = client
            .discover_models(&request, CancelToken::new())
            .await
            .unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id.as_ref(), "m1");
        let captured = server.captured_requests();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].path, "/v1/models");
        assert_eq!(
            captured[0].headers.get("authorization").map(String::as_str),
            Some("[REDACTED]")
        );
        let discovery = ModelDiscovery::new(temp.path());
        assert_eq!(discovery.cached(&request).unwrap(), models);
        let cache_text = std::fs::read_to_string(discovery.cache_file()).unwrap();
        assert!(!cache_text.contains("client-secret-canary"));
    }

    #[tokio::test]
    async fn discover_models_surfaces_resolver_error_without_http() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let temp = TempDir::new("client-discovery-error");
        let mut resolver = TestResolver::new();
        resolver.credential = Err(ProviderError::new(
            ProviderErrorKind::Auth,
            "credential unavailable",
        ));
        let client = HttpLlmClient::new(Arc::new(resolver), temp.path());
        let request = ModelDiscoveryRequest {
            provider: ProviderId::try_new("mock".to_owned()).unwrap(),
            base_url: BaseUrl::parse(&server.base_url()).unwrap(),
            api: ApiProtocol::Responses,
        };
        let error = client
            .discover_models(&request, CancelToken::new())
            .await
            .unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::Auth);
        assert!(server.captured_requests().is_empty());
    }

    #[tokio::test]
    async fn stream_stop_during_backoff_yields_cancelled_without_second_request() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        server.push(
            "/v1/chat/completions",
            MockResponse::json(
                500,
                json!({"error": {"type": "server_error", "message": "try again"}}),
            ),
        );
        server.push(
            "/v1/chat/completions",
            MockResponse::sse(include_str!("../tests/fixtures/chat_text.sse")),
        );
        let temp = TempDir::new("stop-backoff");
        let client = HttpLlmClient::new(Arc::new(TestResolver::new()), temp.path())
            .with_sleeper(Arc::new(PendingUntilCancel));
        let blobs = NoBlobs;
        let cancel = CancelToken::new();
        let stream = client.stream(
            generate_request(&server.base_url(), RequestProtocol::ChatCompletions),
            &blobs,
            cancel.clone(),
        );
        let cancel_after_request = async {
            loop {
                if !server.captured_requests().is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancel.cancel();
        };
        let (events, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(collect_events(stream), cancel_after_request)
        })
        .await
        .unwrap();
        assert_eq!(events.len(), 1);
        assert!(
            matches!(&events[0], StreamEvent::Failed(error) if error.kind == ProviderErrorKind::Cancelled),
            "events: {events:?}"
        );
        assert_eq!(
            server.captured_requests().len(),
            1,
            "Stop during backoff must not start another attempt"
        );
    }

    #[tokio::test]
    async fn stream_respects_resolver_max_retries_zero() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        server.push(
            "/v1/chat/completions",
            MockResponse::json(
                500,
                json!({"error": {"type": "server_error", "message": "try again"}}),
            ),
        );
        server.push(
            "/v1/chat/completions",
            MockResponse::sse(include_str!("../tests/fixtures/chat_text.sse")),
        );
        let temp = TempDir::new("zero-retries");
        let mut resolver = TestResolver::new();
        resolver.max_retries = 0;
        let sleeper = Arc::new(RecordingSleeper::default());
        let client = HttpLlmClient::new(Arc::new(resolver), temp.path())
            .with_sleeper(Arc::clone(&sleeper) as Arc<dyn RetrySleeper>);
        let blobs = NoBlobs;
        let stream = client.stream(
            generate_request(&server.base_url(), RequestProtocol::ChatCompletions),
            &blobs,
            CancelToken::new(),
        );
        let events = collect_events(stream).await;
        assert_eq!(events.len(), 1);
        assert!(
            matches!(&events[0], StreamEvent::Failed(error) if error.kind == ProviderErrorKind::Server),
            "events: {events:?}"
        );
        assert!(sleeper.delays().is_empty());
        assert_eq!(server.captured_requests().len(), 1);
    }

    #[tokio::test]
    async fn stream_error_messages_redact_the_resolved_credential() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        server.push(
            "/v1/chat/completions",
            MockResponse::json(
                401,
                json!({"error": {"type": "authentication_error", "message": "bad key client-secret-canary"}}),
            ),
        );
        let temp = TempDir::new("redact");
        let client = HttpLlmClient::new(Arc::new(TestResolver::new()), temp.path());
        let blobs = NoBlobs;
        let stream = client.stream(
            generate_request(&server.base_url(), RequestProtocol::ChatCompletions),
            &blobs,
            CancelToken::new(),
        );
        let events = collect_events(stream).await;
        assert_eq!(events.len(), 1);
        match &events[0] {
            StreamEvent::Failed(error) => {
                assert_eq!(error.kind, ProviderErrorKind::Auth);
                assert!(!error.message.contains("client-secret-canary"));
                assert!(!format!("{error:?}").contains("client-secret-canary"));
            }
            other => panic!("expected failed event, got {other:?}"),
        }
    }

    #[test]
    fn provider_resolver_default_timeout_is_six_hundred_seconds() {
        let provider = ProviderId::try_new("mock".to_owned()).unwrap();
        assert_eq!(
            DefaultTimeoutResolver.timeout(&provider),
            Duration::from_secs(600),
            "resolver default must preserve the 600 s provider timeout"
        );
    }

    #[tokio::test]
    async fn stream_uses_default_resolver_timeout_compatibility() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        server.push(
            "/v1/chat/completions",
            MockResponse::sse(include_str!("../tests/fixtures/chat_text.sse")),
        );
        let temp = TempDir::new("default-timeout");
        let client = HttpLlmClient::new(Arc::new(DefaultTimeoutResolver), temp.path());
        let blobs = NoBlobs;
        let stream = client.stream(
            generate_request(&server.base_url(), RequestProtocol::ChatCompletions),
            &blobs,
            CancelToken::new(),
        );
        let events = collect_events(stream).await;
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::Completed { .. })),
            "events: {events:?}"
        );
    }

    #[tokio::test]
    async fn stream_chat_enforces_resolver_timeout_and_retries_before_output() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let delay = Duration::from_secs(5);
        server.push(
            "/v1/chat/completions",
            delayed_sse(include_str!("../tests/fixtures/chat_text.sse"), delay),
        );
        server.push(
            "/v1/chat/completions",
            delayed_sse(include_str!("../tests/fixtures/chat_text.sse"), delay),
        );
        let temp = TempDir::new("chat-timeout");
        let sleeper = Arc::new(RecordingSleeper::default());
        let mut resolver = TestResolver::new();
        resolver.max_retries = 1;
        resolver.timeout = Duration::from_millis(300);
        let client = HttpLlmClient::new(Arc::new(resolver), temp.path())
            .with_jitter(Arc::new(crate::retry::NoJitter))
            .with_sleeper(Arc::clone(&sleeper) as Arc<dyn RetrySleeper>);
        let blobs = NoBlobs;
        let stream = client.stream(
            generate_request(&server.base_url(), RequestProtocol::ChatCompletions),
            &blobs,
            CancelToken::new(),
        );
        let events = tokio::time::timeout(Duration::from_secs(5), collect_events(stream))
            .await
            .unwrap();
        assert_eq!(events.len(), 1, "events: {events:?}");
        assert!(
            matches!(&events[0], StreamEvent::Failed(error) if error.kind == ProviderErrorKind::Timeout),
            "events: {events:?}"
        );
        assert_eq!(
            sleeper.delays(),
            vec![Duration::from_secs(2)],
            "pre-output timeout must follow normal retry backoff"
        );
        assert_eq!(
            server.captured_requests().len(),
            2,
            "configured retries must issue one new attempt per retry"
        );
    }

    #[tokio::test]
    async fn stream_responses_enforces_resolver_timeout() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        server.push(
            "/v1/responses",
            delayed_sse(
                include_str!("../tests/fixtures/responses_reasoning_tool.sse"),
                Duration::from_secs(5),
            ),
        );
        let temp = TempDir::new("responses-timeout");
        let mut resolver = TestResolver::new();
        resolver.max_retries = 0;
        resolver.timeout = Duration::from_millis(300);
        let client = HttpLlmClient::new(Arc::new(resolver), temp.path());
        let blobs = NoBlobs;
        let protocol = RequestProtocol::Responses {
            state: ResponsesRequestState::Stateless,
        };
        let stream = client.stream(
            generate_request(&server.base_url(), protocol),
            &blobs,
            CancelToken::new(),
        );
        let events = tokio::time::timeout(Duration::from_secs(5), collect_events(stream))
            .await
            .unwrap();
        assert_eq!(events.len(), 1, "events: {events:?}");
        assert!(
            matches!(&events[0], StreamEvent::Failed(error) if error.kind == ProviderErrorKind::Timeout),
            "events: {events:?}"
        );
        assert_eq!(server.captured_requests().len(), 1);
    }

    #[tokio::test]
    async fn stream_timeout_after_output_does_not_retry() {
        let partial = concat!(
            "data: {\"id\":\"chatcmpl-timeout\",\"object\":\"chat.completion.chunk\",",
            "\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",",
            "\"content\":\"partial\"},\"finish_reason\":null}]}\n\n"
        );
        let (base_url, requests) =
            spawn_stalled_after_first_chunk_server(partial, Duration::from_secs(5)).await;
        let temp = TempDir::new("timeout-after-output");
        let sleeper = Arc::new(RecordingSleeper::default());
        let mut resolver = TestResolver::new();
        resolver.max_retries = 3;
        resolver.timeout = Duration::from_millis(300);
        let client = HttpLlmClient::new(Arc::new(resolver), temp.path())
            .with_sleeper(Arc::clone(&sleeper) as Arc<dyn RetrySleeper>);
        let blobs = NoBlobs;
        let stream = client.stream(
            generate_request(&base_url, RequestProtocol::ChatCompletions),
            &blobs,
            CancelToken::new(),
        );
        let events = tokio::time::timeout(Duration::from_secs(5), collect_events(stream))
            .await
            .unwrap();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::TextDelta(text) if text == "partial")),
            "first chunk must be emitted before the timeout: {events:?}"
        );
        assert!(
            matches!(events.last(), Some(StreamEvent::Failed(error)) if error.kind == ProviderErrorKind::Timeout),
            "timeout after output must surface as Timeout: {events:?}"
        );
        assert!(
            sleeper.delays().is_empty(),
            "timeout after output must not retry: {:?}",
            sleeper.delays()
        );
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "timeout after output must not open a second request"
        );
    }

    #[tokio::test]
    async fn stream_invalid_provider_timeout_surfaces_retried_timeout_without_http() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let temp = TempDir::new("zero-timeout");
        let sleeper = Arc::new(RecordingSleeper::default());
        let mut resolver = TestResolver::new();
        resolver.max_retries = 1;
        resolver.timeout = Duration::ZERO;
        let client = HttpLlmClient::new(Arc::new(resolver), temp.path())
            .with_jitter(Arc::new(crate::retry::NoJitter))
            .with_sleeper(Arc::clone(&sleeper) as Arc<dyn RetrySleeper>);
        let blobs = NoBlobs;
        let stream = client.stream(
            generate_request(&server.base_url(), RequestProtocol::ChatCompletions),
            &blobs,
            CancelToken::new(),
        );
        let events = collect_events(stream).await;
        assert_eq!(events.len(), 1, "events: {events:?}");
        match &events[0] {
            StreamEvent::Failed(error) => {
                assert_eq!(error.kind, ProviderErrorKind::Timeout);
                assert!(!error.message.contains("client-secret-canary"));
            }
            other => panic!("expected failed event, got {other:?}"),
        }
        assert_eq!(
            sleeper.delays(),
            vec![Duration::from_secs(2)],
            "builder/timeout failure must flow through pre-output retry semantics"
        );
        assert!(
            server.captured_requests().is_empty(),
            "a rejected timeout must not send an HTTP request"
        );
    }
}
