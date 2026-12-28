//! Deterministic end-to-end integration tests for both OpenAI-compatible wire protocols.
//!
//! Every test runs offline against the strict loopback mock server and the seeded SSE
//! fixtures. No test contacts a real provider, reads credentials, or captures live data.

#![expect(
    clippy::unwrap_used,
    reason = "integration test helpers treat panics as assertion failures"
)]

use std::future::Future;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harutal_core::SecretString;
use harutal_core::content::{
    AssistantPart, ImageMediaType, ImageRef, OpaqueProviderPayload, OriginIdentity, ProviderItem,
    UserContentPart,
};
use harutal_core::error::ImageError;
use harutal_core::ids::{
    ApiProtocol, BaseUrl, BlockId, BlockRange, CallId, ModelId, ProviderId, ResponseId,
    Sha256Digest,
};
use harutal_core::llm::{
    EventStream, FinishReason, GenerateRequest, HistoryItem, ModelCapabilities,
    ModelDiscoveryRequest, ProviderError, ProviderErrorKind, RequestProtocol,
    ResponsesRequestState, StreamEvent, UsageStats, WireToolMode,
};
use harutal_core::tools::{OuterRunCodeCall, RunCodeArgs};
use harutal_core::traits::{BlobReader, CancelToken, LlmClient};
use harutal_llm::client::{HttpLlmClient, ProviderResolver};
use harutal_llm::discovery::ModelDiscovery;
use harutal_llm::retry::{NoJitter, RetrySleeper};
use harutal_llm::test_support::{CapturedRequest, MockOpenAiServer, MockResponse};
use serde_json::{Value, json};

const CHAT_TEXT_FIXTURE: &str = include_str!("fixtures/chat_text.sse");
const CHAT_MULTI_TOOL_FIXTURE: &str = include_str!("fixtures/chat_multi_tool.sse");
const RESPONSES_REASONING_TOOL_FIXTURE: &str =
    include_str!("fixtures/responses_reasoning_tool.sse");
const CANARY: &str = "integration-secret-canary";

fn provider() -> ProviderId {
    ProviderId::try_new("mock".to_owned()).unwrap()
}

fn model() -> ModelId {
    ModelId::try_new("mock-model".to_owned()).unwrap()
}

fn call_id(raw: &str) -> CallId {
    CallId::try_new(raw.to_owned()).unwrap()
}

fn response_id(raw: &str) -> ResponseId {
    ResponseId::try_new(raw.to_owned()).unwrap()
}

fn origin_for(base_url: &str, api: ApiProtocol) -> OriginIdentity {
    OriginIdentity {
        provider: provider(),
        base_url: BaseUrl::parse(base_url).unwrap(),
        model: model(),
        api,
        prompt_sha256: Sha256Digest::from_bytes(b"prompt"),
        sdk_sha256: Sha256Digest::from_bytes(b"sdk"),
    }
}

fn request_for(
    base_url: &str,
    protocol: RequestProtocol,
    history: Vec<HistoryItem>,
) -> GenerateRequest {
    let api = match &protocol {
        RequestProtocol::ChatCompletions => ApiProtocol::ChatCompletions,
        RequestProtocol::Responses { .. } => ApiProtocol::Responses,
    };
    GenerateRequest {
        origin: origin_for(base_url, api),
        protocol,
        system: "You are a test harness.".to_owned(),
        history,
        tool_mode: WireToolMode::CodeMode,
        reasoning: None,
        output_limit: NonZeroU64::new(1024).unwrap(),
        prompt_cache_key: None,
        session_id: None,
    }
}

fn user_text(text: &str) -> HistoryItem {
    HistoryItem::User {
        content: vec![UserContentPart::Text {
            text: text.to_owned(),
        }],
    }
}

fn tool_result(call: &str, content: &str, suffix_notices: &[&str]) -> HistoryItem {
    HistoryItem::ToolResult {
        call_id: call_id(call),
        content: content.to_owned(),
        suffix_notices: suffix_notices
            .iter()
            .map(|notice| (*notice).to_owned())
            .collect(),
    }
}

fn provider_item(origin: &OriginIdentity, payload: Value) -> ProviderItem {
    ProviderItem {
        origin: origin.clone(),
        payload: OpaqueProviderPayload::from(payload),
    }
}

fn image_ref() -> ImageRef {
    ImageRef {
        sha256: Sha256Digest::from_bytes(b"fake-png-bytes"),
        media_type: ImageMediaType::Png,
        bytes: NonZeroU64::new(14).unwrap(),
        width: NonZeroU32::new(1).unwrap(),
        height: NonZeroU32::new(1).unwrap(),
        name: Some("shot.png".to_owned()),
    }
}

fn summary_range() -> BlockRange {
    BlockRange::new(BlockId::new(0), BlockId::new(3)).unwrap()
}

fn image_capabilities() -> ModelCapabilities {
    let mut capabilities = ModelCapabilities::conservative_fallback();
    capabilities.image_input.value = true;
    capabilities
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "harutal-llm-m2-{}-{}-{label}",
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
            tracing::warn!(%error, "failed to remove integration test temp directory");
        }
    }
}

struct NoBlobs;

impl BlobReader for NoBlobs {
    fn read_blob(&self, _digest: &Sha256Digest) -> Result<Vec<u8>, ImageError> {
        Ok(Vec::new())
    }
}

struct FixedBlobs;

impl BlobReader for FixedBlobs {
    fn read_blob(&self, _digest: &Sha256Digest) -> Result<Vec<u8>, ImageError> {
        Ok(b"fake-png-bytes".to_vec())
    }
}

struct TestResolver {
    credential: Result<SecretString, ProviderError>,
    capabilities: ModelCapabilities,
    max_retries: u32,
}

impl TestResolver {
    fn new() -> Self {
        Self {
            credential: Ok(SecretString::from(CANARY.to_owned())),
            capabilities: ModelCapabilities::conservative_fallback(),
            max_retries: 3,
        }
    }

    fn with_capabilities(capabilities: ModelCapabilities) -> Self {
        Self {
            capabilities,
            ..Self::new()
        }
    }

    fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = max_retries;
        self
    }

    fn without_credential() -> Self {
        Self {
            credential: Err(ProviderError::new(
                ProviderErrorKind::Auth,
                "credential unavailable",
            )),
            ..Self::new()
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

struct PendingSleeper;

impl RetrySleeper for PendingSleeper {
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

fn client_with_sleeper(
    resolver: TestResolver,
    temp: &TempDir,
    sleeper: Arc<dyn RetrySleeper>,
) -> HttpLlmClient {
    HttpLlmClient::new(Arc::new(resolver), temp.path())
        .with_jitter(Arc::new(NoJitter))
        .with_sleeper(sleeper)
}

async fn collect_events(mut stream: Pin<Box<dyn EventStream + '_>>) -> Vec<StreamEvent> {
    let mut events = Vec::new();
    while let Some(event) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
        events.push(event);
    }
    events
}

async fn run_request(
    client: &HttpLlmClient,
    request: GenerateRequest,
    blobs: &dyn BlobReader,
) -> Vec<StreamEvent> {
    let stream = client.stream(request, blobs, CancelToken::new());
    collect_events(stream).await
}

fn assert_captured_redacted(request: &CapturedRequest) {
    assert_eq!(
        request.headers.get("authorization").map(String::as_str),
        Some("[REDACTED]"),
        "authorization header must be redacted in captured requests"
    );
    assert_eq!(
        request.headers.get("content-type").map(String::as_str),
        Some("application/json"),
        "JSON requests must carry application/json"
    );
    let body = String::from_utf8_lossy(&request.body);
    assert!(
        !body.contains(CANARY),
        "captured request body must never contain the resolved credential"
    );
}

fn assert_only_native_roles(messages: &[Value]) {
    for message in messages {
        let role = message["role"].as_str().unwrap();
        assert!(
            matches!(role, "system" | "user" | "assistant" | "tool"),
            "only native wire roles are allowed, got `{role}`"
        );
    }
}

fn responses_text_sse(
    response_id: &str,
    text: &str,
    input_tokens: u64,
    output_tokens: u64,
) -> String {
    let created = json!({
        "type": "response.created",
        "sequence_number": 1,
        "response": {
            "id": response_id,
            "object": "response",
            "status": "in_progress",
            "model": "mock-model",
            "store": false
        }
    });
    let delta = json!({
        "type": "response.output_text.delta",
        "sequence_number": 2,
        "item_id": "msg_live",
        "output_index": 0,
        "delta": text
    });
    let done = json!({
        "type": "response.output_item.done",
        "sequence_number": 3,
        "output_index": 0,
        "item": {
            "id": "msg_live",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": text}]
        }
    });
    let completed = json!({
        "type": "response.completed",
        "sequence_number": 4,
        "response": {
            "id": response_id,
            "object": "response",
            "status": "completed",
            "model": "mock-model",
            "store": false,
            "usage": {
                "input_tokens": input_tokens,
                "output_tokens": output_tokens,
                "total_tokens": input_tokens + output_tokens
            }
        }
    });
    format!(
        "event: response.created\ndata: {created}\n\nevent: response.output_text.delta\ndata: {delta}\n\nevent: response.output_item.done\ndata: {done}\n\nevent: response.completed\ndata: {completed}\n\n"
    )
}

#[tokio::test]
async fn chat_text_fixture_round_trip_against_strict_mock() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    server.push("/v1/chat/completions", MockResponse::sse(CHAT_TEXT_FIXTURE));
    let temp = TempDir::new("chat-text");
    let sleeper = Arc::new(RecordingSleeper::default());
    let client = client_with_sleeper(
        TestResolver::new(),
        &temp,
        Arc::clone(&sleeper) as Arc<dyn RetrySleeper>,
    );
    let blobs = NoBlobs;
    let request = request_for(
        &server.base_url(),
        RequestProtocol::ChatCompletions,
        vec![user_text("hello")],
    );
    let events = run_request(&client, request, &blobs).await;
    let expected = vec![
        StreamEvent::TextDelta("Hello ".to_owned()),
        StreamEvent::TextDelta("world".to_owned()),
        StreamEvent::Usage(UsageStats {
            input_tokens: 1_000_000_000,
            output_tokens: 2,
            reasoning_tokens: None,
            cached_input_tokens: Some(999_999_999),
        }),
        StreamEvent::Completed {
            finish_reason: FinishReason::Stop,
            response_id: None,
        },
    ];
    assert_eq!(
        events, expected,
        "chat_text.sse must decode to exact canonical events"
    );
    assert!(
        sleeper.delays().is_empty(),
        "a successful request must not retry"
    );
    let captured = server.captured_requests();
    assert_eq!(
        captured.len(),
        1,
        "strict mock must accept exactly one request"
    );
    assert_eq!(
        captured[0].path, "/v1/chat/completions",
        "chat endpoint path"
    );
    assert_captured_redacted(&captured[0]);
    assert_eq!(
        captured[0].headers.get("accept").map(String::as_str),
        Some("text/event-stream"),
        "chat request must accept text/event-stream"
    );
    let body = captured[0].json().unwrap();
    assert_eq!(body["model"], json!("mock-model"), "wire model id");
    assert_eq!(
        body["messages"],
        json!([
            {"role": "system", "content": "You are a test harness."},
            {"role": "user", "content": "hello"}
        ]),
        "chat messages must start with system then user"
    );
    assert_eq!(
        body["store"],
        json!(false),
        "chat completions is always stateless"
    );
    assert_eq!(body["stream"], json!(true), "streaming must be enabled");
    assert_eq!(
        body["stream_options"],
        json!({"include_usage": true}),
        "stream_options.include_usage is unconditional"
    );
    assert_eq!(
        body["parallel_tool_calls"],
        json!(false),
        "parallel tool calls must be disabled"
    );
    assert_eq!(
        body["max_tokens"],
        json!(1024),
        "output limit is clamped to capabilities"
    );
    assert!(
        body.get("reasoning_effort").is_none(),
        "no reasoning_effort is sent when unset"
    );
    let tools = body["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1, "only run_code is advertised");
    assert_eq!(tools[0]["type"], json!("function"), "chat tool shape");
    assert_eq!(
        tools[0]["function"]["name"],
        json!("run_code"),
        "chat tool name"
    );
    assert_eq!(
        tools[0]["function"]["parameters"]["required"],
        json!(["code"]),
        "run_code schema requires code"
    );
}

#[tokio::test]
async fn chat_multi_tool_fixture_round_trip_decodes_ordered_calls_and_usage() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    server.push(
        "/v1/chat/completions",
        MockResponse::sse(CHAT_MULTI_TOOL_FIXTURE),
    );
    let temp = TempDir::new("chat-multi-tool");
    let sleeper = Arc::new(RecordingSleeper::default());
    let client = client_with_sleeper(
        TestResolver::new(),
        &temp,
        Arc::clone(&sleeper) as Arc<dyn RetrySleeper>,
    );
    let blobs = NoBlobs;
    let request = request_for(
        &server.base_url(),
        RequestProtocol::ChatCompletions,
        vec![user_text("hello")],
    );
    let origin = request.origin.clone();
    let events = run_request(&client, request, &blobs).await;
    let expected = vec![
        StreamEvent::ReasoningDelta("Inspect the workspace".to_owned()),
        StreamEvent::ToolCallStart {
            id: call_id("call_fs"),
        },
        StreamEvent::ToolCallArgsDelta {
            id: call_id("call_fs"),
            delta: "{\"code\":\"".to_owned(),
        },
        StreamEvent::ToolCallArgsDelta {
            id: call_id("call_fs"),
            delta: "return await tools.fs.list()\"}".to_owned(),
        },
        StreamEvent::ToolCallStart {
            id: call_id("call_shell"),
        },
        StreamEvent::ToolCallArgsDelta {
            id: call_id("call_shell"),
            delta: "{\"code\":\"return 2\",\"timeout_ms\":1000}".to_owned(),
        },
        StreamEvent::ItemDone(provider_item(
            &origin,
            json!({"reasoning_content": "Inspect the workspace"}),
        )),
        StreamEvent::ToolCallDone {
            id: call_id("call_fs"),
            args: RunCodeArgs {
                code: "return await tools.fs.list()".to_owned(),
                timeout: None,
            },
        },
        StreamEvent::ToolCallDone {
            id: call_id("call_shell"),
            args: RunCodeArgs {
                code: "return 2".to_owned(),
                timeout: Some(Duration::from_millis(1000)),
            },
        },
        StreamEvent::Usage(UsageStats {
            input_tokens: 1000,
            output_tokens: 50,
            reasoning_tokens: Some(7),
            cached_input_tokens: None,
        }),
        StreamEvent::Completed {
            finish_reason: FinishReason::ToolCalls,
            response_id: None,
        },
    ];
    assert_eq!(
        events, expected,
        "chat_multi_tool.sse must decode to ordered reasoning, calls, and exact usage"
    );
    assert!(
        sleeper.delays().is_empty(),
        "a successful request must not retry"
    );
    let captured = server.captured_requests();
    assert_eq!(
        captured.len(),
        1,
        "strict mock must accept exactly one request"
    );
    assert_captured_redacted(&captured[0]);
    let body = captured[0].json().unwrap();
    assert_eq!(
        body["stream_options"],
        json!({"include_usage": true}),
        "multi-tool request still requests usage"
    );
    assert_eq!(
        body["parallel_tool_calls"],
        json!(false),
        "multi-tool request disables parallel tool calls"
    );
}

#[tokio::test]
async fn responses_reasoning_tool_fixture_round_trip_replays_and_emits_exact_usage() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    server.push(
        "/v1/responses",
        MockResponse::sse(RESPONSES_REASONING_TOOL_FIXTURE),
    );
    let temp = TempDir::new("responses-reasoning-tool");
    let sleeper = Arc::new(RecordingSleeper::default());
    let client = client_with_sleeper(
        TestResolver::new(),
        &temp,
        Arc::clone(&sleeper) as Arc<dyn RetrySleeper>,
    );
    let blobs = NoBlobs;
    let request = request_for(
        &server.base_url(),
        RequestProtocol::Responses {
            state: ResponsesRequestState::Stateless,
        },
        vec![user_text("hello")],
    );
    let origin = request.origin.clone();
    let events = run_request(&client, request, &blobs).await;
    let expected = vec![
        StreamEvent::ItemDone(provider_item(
            &origin,
            json!({
                "id": "reason_offline",
                "type": "reasoning",
                "summary": [],
                "encrypted_content": "offline-encrypted-fixture"
            }),
        )),
        StreamEvent::ToolCallStart {
            id: call_id("call_offline"),
        },
        StreamEvent::ToolCallArgsDelta {
            id: call_id("call_offline"),
            delta: "{\"code\":\"return 42\"}".to_owned(),
        },
        StreamEvent::ToolCallDone {
            id: call_id("call_offline"),
            args: RunCodeArgs {
                code: "return 42".to_owned(),
                timeout: None,
            },
        },
        StreamEvent::Usage(UsageStats {
            input_tokens: 1_000_000_001,
            output_tokens: 42,
            reasoning_tokens: Some(3),
            cached_input_tokens: Some(1_000_000_000),
        }),
        StreamEvent::Completed {
            finish_reason: FinishReason::ToolCalls,
            response_id: Some(response_id("resp_offline_tool")),
        },
    ];
    assert_eq!(
        events, expected,
        "responses_reasoning_tool.sse must decode to exact canonical events"
    );
    assert!(
        sleeper.delays().is_empty(),
        "a successful request must not retry"
    );
    let captured = server.captured_requests();
    assert_eq!(
        captured.len(),
        1,
        "strict mock must accept exactly one request"
    );
    assert_eq!(captured[0].path, "/v1/responses", "responses endpoint path");
    assert_captured_redacted(&captured[0]);
    let body = captured[0].json().unwrap();
    assert_eq!(
        body["instructions"],
        json!("You are a test harness."),
        "responses sends top-level instructions"
    );
    assert_eq!(
        body["input"],
        json!([{
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "hello"}]
        }]),
        "responses input uses native user messages"
    );
    assert_eq!(
        body["tools"],
        json!([{
            "type": "function",
            "name": "run_code",
            "description": "Execute a Python 3 program that calls the generated tools SDK and returns a JSON result. The code argument must be Python source, never JavaScript.",
            "parameters": {
                "type": "object",
                "properties": {
                    "code": {"type": "string", "description": "Python 3 source code."},
                    "timeout_ms": {"type": "integer", "minimum": 1}
                },
                "required": ["code"],
                "additionalProperties": false
            }
        }]),
        "responses advertises the flat run_code function tool"
    );
    assert_eq!(
        body["parallel_tool_calls"],
        json!(false),
        "responses disables parallel tool calls"
    );
    assert_eq!(
        body["max_output_tokens"],
        json!(1024),
        "responses clamps max_output_tokens"
    );
    assert_eq!(
        body["include"],
        json!(["reasoning.encrypted_content"]),
        "responses requests encrypted reasoning content"
    );
    assert_eq!(
        body["store"],
        json!(false),
        "stateless responses store=false"
    );
    assert_eq!(body["stream"], json!(true), "responses streaming enabled");
    assert!(
        body.get("previous_response_id").is_none(),
        "stateless responses never send previous_response_id"
    );
    assert!(
        body.get("reasoning").is_none(),
        "no reasoning effort when unset"
    );
}

#[tokio::test]
async fn chat_native_role_and_tool_result_ordering_round_trip() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    server.push("/v1/chat/completions", MockResponse::sse(CHAT_TEXT_FIXTURE));
    let temp = TempDir::new("chat-ordering");
    let client = client_with_sleeper(
        TestResolver::with_capabilities(image_capabilities()),
        &temp,
        Arc::new(RecordingSleeper::default()) as Arc<dyn RetrySleeper>,
    );
    let blobs = FixedBlobs;
    let origin = origin_for(&server.base_url(), ApiProtocol::ChatCompletions);
    let history = vec![
        HistoryItem::ProjectInstructions {
            text: "Follow the project guide.".to_owned(),
        },
        HistoryItem::User {
            content: vec![
                UserContentPart::Text {
                    text: "see".to_owned(),
                },
                UserContentPart::Image(image_ref()),
                UserContentPart::Text {
                    text: "this".to_owned(),
                },
            ],
        },
        HistoryItem::CompactedSummary {
            block_range: summary_range(),
            text: "earlier work".to_owned(),
            tag: "[summary b0-b3]".to_owned(),
        },
        HistoryItem::Assistant {
            content: vec![AssistantPart::Text {
                text: "Calling tools".to_owned(),
            }],
            provider_items: vec![provider_item(
                &origin,
                json!({"reasoning_content": "Inspect the workspace"}),
            )],
            tool_calls: vec![
                OuterRunCodeCall {
                    call_id: call_id("call_fs"),
                    args: RunCodeArgs {
                        code: "return await tools.fs.list()".to_owned(),
                        timeout: None,
                    },
                },
                OuterRunCodeCall {
                    call_id: call_id("call_shell"),
                    args: RunCodeArgs {
                        code: "return 2".to_owned(),
                        timeout: Some(Duration::from_millis(1000)),
                    },
                },
            ],
        },
        tool_result("call_fs", "fs result\n[block 1]", &[]),
        tool_result("call_shell", "shell result\n[block 1]", &["due reminder"]),
        HistoryItem::RuntimeNotice {
            text: "after tools".to_owned(),
        },
        user_text("next question"),
        user_text("second"),
    ];
    let request = request_for(
        &server.base_url(),
        RequestProtocol::ChatCompletions,
        history,
    );
    let events = run_request(&client, request, &blobs).await;
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, StreamEvent::Failed(_))),
        "strict mock must accept mapped chat history: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, StreamEvent::Completed { .. })),
        "follow-up chat turn must complete: {events:?}"
    );
    let captured = server.captured_requests();
    assert_eq!(captured.len(), 1, "strict mock accepted one request");
    assert_captured_redacted(&captured[0]);
    let body = captured[0].json().unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(
        messages.len(),
        6,
        "system, coalesced user, assistant, two tool results, coalesced user"
    );
    assert_only_native_roles(messages);
    assert_eq!(messages[0]["role"], json!("system"), "system first");
    assert_eq!(messages[1]["role"], json!("user"), "coalesced user second");
    let parts = messages[1]["content"].as_array().unwrap();
    assert_eq!(parts.len(), 5, "ordered multimodal parts preserved");
    assert!(
        parts[0]["text"].as_str().unwrap().starts_with(
            "<project-instructions>\nFollow the project guide.\n</project-instructions>"
        ),
        "project instructions use the host tag"
    );
    assert_eq!(parts[1]["text"], json!("see"), "text before image");
    assert_eq!(
        parts[2]["type"],
        json!("image_url"),
        "image part between texts"
    );
    assert!(
        parts[2]["image_url"]["url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,"),
        "image is an inline base64 data URL"
    );
    assert_eq!(parts[3]["text"], json!("this"), "text after image");
    assert!(
        parts[4]["text"].as_str().unwrap().starts_with(
            "<compacted-summary>\nearlier work\n</compacted-summary>\n[summary b0-b3]"
        ),
        "compacted summary keeps its host tag"
    );
    assert_eq!(messages[2]["role"], json!("assistant"), "assistant turn");
    assert_eq!(
        messages[2]["content"],
        json!("Calling tools"),
        "assistant text"
    );
    assert_eq!(
        messages[2]["reasoning_content"],
        json!("Inspect the workspace"),
        "reasoning_content is replayed from the provider item"
    );
    let tool_calls = messages[2]["tool_calls"].as_array().unwrap();
    assert_eq!(tool_calls.len(), 2, "two tool calls reconstructed");
    assert_eq!(tool_calls[0]["id"], json!("call_fs"), "first call id");
    assert_eq!(tool_calls[1]["id"], json!("call_shell"), "second call id");
    let first_args: RunCodeArgs =
        serde_json::from_str(tool_calls[0]["function"]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(
        first_args.code, "return await tools.fs.list()",
        "first call arguments round-trip"
    );
    let second_args: RunCodeArgs =
        serde_json::from_str(tool_calls[1]["function"]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(
        second_args.timeout,
        Some(Duration::from_millis(1000)),
        "second call timeout round-trips"
    );
    assert_eq!(messages[3]["role"], json!("tool"), "first tool result");
    assert_eq!(
        messages[3]["tool_call_id"],
        json!("call_fs"),
        "first tool result id"
    );
    assert_eq!(
        messages[3]["content"],
        json!("fs result\n[block 1]"),
        "first tool result content unchanged"
    );
    assert_eq!(messages[4]["role"], json!("tool"), "second tool result");
    assert_eq!(
        messages[4]["tool_call_id"],
        json!("call_shell"),
        "second tool result id"
    );
    assert_eq!(
        messages[4]["content"],
        json!(
            "shell result\n[block 1]\n<harutal-runtime>\ndue reminder\n</harutal-runtime>\n<harutal-runtime>\nafter tools\n</harutal-runtime>"
        ),
        "runtime suffixes follow the tool footer"
    );
    assert_eq!(
        messages[5]["role"],
        json!("user"),
        "user after tool results"
    );
    assert_eq!(
        messages[5]["content"],
        json!("next question\nsecond"),
        "consecutive user messages coalesce in order"
    );
}

#[tokio::test]
async fn responses_native_role_and_tool_result_ordering_round_trip() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let follow_up = responses_text_sse("resp_follow", "Done", 20, 1);
    server.push("/v1/responses", MockResponse::sse(&follow_up));
    let temp = TempDir::new("responses-ordering");
    let client = client_with_sleeper(
        TestResolver::with_capabilities(image_capabilities()),
        &temp,
        Arc::new(RecordingSleeper::default()) as Arc<dyn RetrySleeper>,
    );
    let blobs = FixedBlobs;
    let origin = origin_for(&server.base_url(), ApiProtocol::Responses);
    let reasoning_payload = json!({
        "id": "reason_offline",
        "type": "reasoning",
        "summary": [],
        "encrypted_content": "offline-encrypted-fixture"
    });
    let history = vec![
        HistoryItem::ProjectInstructions {
            text: "Follow the project guide.".to_owned(),
        },
        HistoryItem::User {
            content: vec![
                UserContentPart::Text {
                    text: "see".to_owned(),
                },
                UserContentPart::Image(image_ref()),
                UserContentPart::Text {
                    text: "this".to_owned(),
                },
            ],
        },
        HistoryItem::CompactedSummary {
            block_range: summary_range(),
            text: "earlier work".to_owned(),
            tag: "[summary b0-b3]".to_owned(),
        },
        HistoryItem::Assistant {
            content: vec![AssistantPart::Text {
                text: "Calling tools".to_owned(),
            }],
            provider_items: vec![provider_item(&origin, reasoning_payload.clone())],
            tool_calls: vec![OuterRunCodeCall {
                call_id: call_id("call_offline"),
                args: RunCodeArgs {
                    code: "return 42".to_owned(),
                    timeout: None,
                },
            }],
        },
        tool_result(
            "call_offline",
            "{\"result\": 42}\n[block 0]",
            &["due reminder"],
        ),
        HistoryItem::RuntimeNotice {
            text: "after tools".to_owned(),
        },
        user_text("next question"),
        user_text("second"),
    ];
    let request = request_for(
        &server.base_url(),
        RequestProtocol::Responses {
            state: ResponsesRequestState::Stateless,
        },
        history,
    );
    let events = run_request(&client, request, &blobs).await;
    let expected = vec![
        StreamEvent::TextDelta("Done".to_owned()),
        StreamEvent::ItemDone(provider_item(
            &origin,
            json!({
                "id": "msg_live",
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "Done"}]
            }),
        )),
        StreamEvent::Usage(UsageStats {
            input_tokens: 20,
            output_tokens: 1,
            reasoning_tokens: None,
            cached_input_tokens: None,
        }),
        StreamEvent::Completed {
            finish_reason: FinishReason::Stop,
            response_id: Some(response_id("resp_follow")),
        },
    ];
    assert_eq!(
        events, expected,
        "responses follow-up must decode to exact canonical events"
    );
    let captured = server.captured_requests();
    assert_eq!(captured.len(), 1, "strict mock accepted one request");
    assert_captured_redacted(&captured[0]);
    let body = captured[0].json().unwrap();
    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), 6, "six ordered Responses input items");
    let types: Vec<&str> = input
        .iter()
        .map(|item| item["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        types,
        vec![
            "message",
            "reasoning",
            "message",
            "function_call",
            "function_call_output",
            "message"
        ],
        "native role and tool-result ordering"
    );
    let parts = input[0]["content"].as_array().unwrap();
    assert_eq!(parts.len(), 5, "ordered multimodal parts preserved");
    assert!(
        parts[0]["text"].as_str().unwrap().starts_with(
            "<project-instructions>\nFollow the project guide.\n</project-instructions>"
        ),
        "project instructions use the host tag"
    );
    assert_eq!(parts[1]["text"], json!("see"), "text before image");
    assert_eq!(parts[2]["type"], json!("input_image"), "input_image part");
    assert!(
        parts[2]["image_url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,"),
        "input_image is an inline base64 data URL"
    );
    assert_eq!(parts[3]["text"], json!("this"), "text after image");
    assert!(
        parts[4]["text"].as_str().unwrap().starts_with(
            "<compacted-summary>\nearlier work\n</compacted-summary>\n[summary b0-b3]"
        ),
        "compacted summary keeps its host tag"
    );
    assert_eq!(
        input[1], reasoning_payload,
        "reasoning item is replayed verbatim"
    );
    assert_eq!(input[2]["role"], json!("assistant"), "assistant message");
    assert_eq!(
        input[2]["content"],
        json!([{"type": "output_text", "text": "Calling tools"}]),
        "assistant text is synthesized when no message item exists"
    );
    assert_eq!(
        input[3]["type"],
        json!("function_call"),
        "function call item"
    );
    assert_eq!(input[3]["call_id"], json!("call_offline"), "call id");
    assert_eq!(input[3]["name"], json!("run_code"), "tool name");
    let arguments: RunCodeArgs =
        serde_json::from_str(input[3]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(arguments.code, "return 42", "function call arguments");
    assert_eq!(
        input[4]["type"],
        json!("function_call_output"),
        "function call output follows its call"
    );
    assert_eq!(
        input[4]["call_id"],
        json!("call_offline"),
        "function call output id"
    );
    assert_eq!(
        input[4]["output"],
        json!(
            "{\"result\": 42}\n[block 0]\n<harutal-runtime>\ndue reminder\n</harutal-runtime>\n<harutal-runtime>\nafter tools\n</harutal-runtime>"
        ),
        "runtime suffixes follow the tool footer"
    );
    assert_eq!(
        input[5]["role"],
        json!("user"),
        "user message after outputs"
    );
    assert_eq!(
        input[5]["content"],
        json!([{"type": "input_text", "text": "next question\nsecond"}]),
        "consecutive user messages coalesce in order"
    );
}

#[tokio::test]
async fn responses_multi_call_tool_result_ordering_round_trip() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let follow_up = responses_text_sse("resp_multi", "ok", 10, 1);
    server.push("/v1/responses", MockResponse::sse(&follow_up));
    let temp = TempDir::new("responses-multi-call");
    let client = client_with_sleeper(
        TestResolver::new(),
        &temp,
        Arc::new(RecordingSleeper::default()) as Arc<dyn RetrySleeper>,
    );
    let blobs = NoBlobs;
    let history = vec![
        user_text("run both"),
        HistoryItem::Assistant {
            content: Vec::new(),
            provider_items: Vec::new(),
            tool_calls: vec![
                OuterRunCodeCall {
                    call_id: call_id("call_one"),
                    args: RunCodeArgs {
                        code: "return 1".to_owned(),
                        timeout: None,
                    },
                },
                OuterRunCodeCall {
                    call_id: call_id("call_two"),
                    args: RunCodeArgs {
                        code: "return 2".to_owned(),
                        timeout: None,
                    },
                },
            ],
        },
        tool_result("call_one", "one\n[block 0]", &[]),
        tool_result("call_two", "two\n[block 0]", &[]),
        user_text("summarize"),
    ];
    let request = request_for(
        &server.base_url(),
        RequestProtocol::Responses {
            state: ResponsesRequestState::Stateless,
        },
        history,
    );
    let events = run_request(&client, request, &blobs).await;
    assert!(
        events.iter().any(|event| matches!(event, StreamEvent::Completed { response_id: Some(id), .. } if id.as_ref() == "resp_multi")),
        "strict mock must accept multi-call Responses history: {events:?}"
    );
    let captured = server.captured_requests();
    assert_eq!(captured.len(), 1, "strict mock accepted one request");
    assert_captured_redacted(&captured[0]);
    let body = captured[0].json().unwrap();
    let input = body["input"].as_array().unwrap();
    let types: Vec<&str> = input
        .iter()
        .map(|item| item["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        types,
        vec![
            "message",
            "function_call",
            "function_call",
            "function_call_output",
            "function_call_output",
            "message"
        ],
        "consecutive function calls precede their FIFO outputs"
    );
    let call_ids: Vec<&str> = input
        .iter()
        .filter(|item| item["type"] == "function_call")
        .map(|item| item["call_id"].as_str().unwrap())
        .collect();
    assert_eq!(call_ids, vec!["call_one", "call_two"], "call order");
    let output_ids: Vec<&str> = input
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .map(|item| item["call_id"].as_str().unwrap())
        .collect();
    assert_eq!(output_ids, vec!["call_one", "call_two"], "output order");
}

#[tokio::test]
async fn strict_mock_rejects_interleaved_and_out_of_order_tool_history() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let client = reqwest::Client::new();
    let broken_chat = json!({
        "parallel_tool_calls": false,
        "messages": [
            {"role": "user", "content": "hello"},
            {"role": "assistant", "content": "", "tool_calls": [
                {"id": "call_1", "type": "function", "function": {"name": "run_code", "arguments": "{\"code\":\"return 1\"}"}}
            ]},
            {"role": "user", "content": "interleaved"},
            {"role": "tool", "tool_call_id": "call_1", "content": "result"}
        ]
    });
    let response = client
        .post(format!("{}/chat/completions", server.base_url()))
        .json(&broken_chat)
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        400,
        "a user message between tool call and result must be rejected"
    );
    let broken_roles = json!({
        "parallel_tool_calls": false,
        "messages": [{"role": "summary", "content": "summary body"}]
    });
    let response = client
        .post(format!("{}/chat/completions", server.base_url()))
        .json(&broken_roles)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400, "custom wire roles must be rejected");
    let out_of_order = json!({
        "parallel_tool_calls": false,
        "input": [
            {"type": "function_call", "call_id": "call_1", "name": "run_code", "arguments": "{\"code\":\"1\"}"},
            {"type": "function_call", "call_id": "call_2", "name": "run_code", "arguments": "{\"code\":\"2\"}"},
            {"type": "function_call_output", "call_id": "call_2", "output": "r2"},
            {"type": "function_call_output", "call_id": "call_1", "output": "r1"}
        ]
    });
    let response = client
        .post(format!("{}/responses", server.base_url()))
        .json(&out_of_order)
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        400,
        "out-of-order function outputs must be rejected"
    );
    let interleaved = json!({
        "parallel_tool_calls": false,
        "input": [
            {"type": "function_call", "call_id": "call_1", "name": "run_code", "arguments": "{\"code\":\"1\"}"},
            {"type": "function_call", "call_id": "call_2", "name": "run_code", "arguments": "{\"code\":\"2\"}"},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "interleaved"}]},
            {"type": "function_call_output", "call_id": "call_1", "output": "r1"},
            {"type": "function_call_output", "call_id": "call_2", "output": "r2"}
        ]
    });
    let response = client
        .post(format!("{}/responses", server.base_url()))
        .json(&interleaved)
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        400,
        "an item between function calls and outputs must be rejected"
    );
}

#[tokio::test]
async fn responses_stateful_continuation_and_reset_round_trip() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    server.push(
        "/v1/responses",
        MockResponse::sse(RESPONSES_REASONING_TOOL_FIXTURE),
    );
    let continue_sse = responses_text_sse("resp_continue", "Continued", 30, 2);
    server.push("/v1/responses", MockResponse::sse(&continue_sse));
    let reset_sse = responses_text_sse("resp_reset", "Reset", 40, 2);
    server.push("/v1/responses", MockResponse::sse(&reset_sse));
    let temp = TempDir::new("responses-stateful");
    let client = client_with_sleeper(
        TestResolver::new(),
        &temp,
        Arc::new(RecordingSleeper::default()) as Arc<dyn RetrySleeper>,
    );
    let blobs = NoBlobs;
    let origin = origin_for(&server.base_url(), ApiProtocol::Responses);
    let reasoning_payload = json!({
        "id": "reason_offline",
        "type": "reasoning",
        "summary": [],
        "encrypted_content": "offline-encrypted-fixture"
    });

    let first = request_for(
        &server.base_url(),
        RequestProtocol::Responses {
            state: ResponsesRequestState::Stateful {
                previous_response_id: None,
            },
        },
        vec![user_text("hello")],
    );
    let first_events = run_request(&client, first, &blobs).await;
    assert!(
        first_events.iter().any(|event| matches!(
            event,
            StreamEvent::Completed { response_id: Some(id), .. } if id.as_ref() == "resp_offline_tool"
        )),
        "first stateful response completes with an id: {first_events:?}"
    );

    let second = request_for(
        &server.base_url(),
        RequestProtocol::Responses {
            state: ResponsesRequestState::Stateful {
                previous_response_id: Some(response_id("resp_offline_tool")),
            },
        },
        vec![tool_result("call_offline", "42", &[])],
    );
    let second_events = run_request(&client, second, &blobs).await;
    assert!(
        second_events.iter().any(|event| matches!(
            event,
            StreamEvent::Completed { response_id: Some(id), .. } if id.as_ref() == "resp_continue"
        )),
        "stateful continuation completes with an id: {second_events:?}"
    );

    let reset = request_for(
        &server.base_url(),
        RequestProtocol::Responses {
            state: ResponsesRequestState::Stateful {
                previous_response_id: None,
            },
        },
        vec![
            user_text("hello"),
            HistoryItem::Assistant {
                content: Vec::new(),
                provider_items: vec![provider_item(&origin, reasoning_payload.clone())],
                tool_calls: vec![OuterRunCodeCall {
                    call_id: call_id("call_offline"),
                    args: RunCodeArgs {
                        code: "return 42".to_owned(),
                        timeout: None,
                    },
                }],
            },
            tool_result("call_offline", "42", &[]),
        ],
    );
    let reset_events = run_request(&client, reset, &blobs).await;
    assert!(
        reset_events.iter().any(|event| matches!(
            event,
            StreamEvent::Completed { response_id: Some(id), .. } if id.as_ref() == "resp_reset"
        )),
        "stateful reset completes with an id: {reset_events:?}"
    );

    let captured = server.captured_requests();
    assert_eq!(captured.len(), 3, "three stateful requests round-trip");
    for request in &captured {
        assert_captured_redacted(request);
        assert_eq!(
            request.json().unwrap()["store"],
            json!(true),
            "stateful requests send store=true"
        );
    }
    let first_body = captured[0].json().unwrap();
    assert!(
        first_body.get("previous_response_id").is_none(),
        "new chain omits previous_response_id"
    );
    assert_eq!(
        first_body["input"].as_array().unwrap().len(),
        1,
        "new chain sends full projected history"
    );
    let second_body = captured[1].json().unwrap();
    assert_eq!(
        second_body["previous_response_id"],
        json!("resp_offline_tool"),
        "continuation sends previous_response_id"
    );
    assert_eq!(
        second_body["input"],
        json!([{
            "type": "function_call_output",
            "call_id": "call_offline",
            "output": "42"
        }]),
        "continuation sends only the new input delta"
    );
    assert_eq!(
        second_body["instructions"],
        json!("You are a test harness."),
        "continuation still sends instructions"
    );
    assert!(
        second_body.get("tools").is_some(),
        "continuation still sends tools"
    );
    let reset_body = captured[2].json().unwrap();
    assert!(
        reset_body.get("previous_response_id").is_none(),
        "reset omits previous_response_id"
    );
    let reset_types: Vec<&str> = reset_body["input"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        reset_types,
        vec![
            "message",
            "reasoning",
            "function_call",
            "function_call_output"
        ],
        "reset sends full projected history with opaque replay"
    );
}

#[tokio::test]
async fn stateful_expired_previous_response_id_is_typed_and_not_retried() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let mut expired = MockResponse::json(
        400,
        json!({
            "error": {
                "code": "previous_response_not_found",
                "param": "previous_response_id",
                "message": format!("Previous response with id 'resp_expired' not found; key {CANARY}")
            }
        }),
    );
    expired
        .headers
        .push(("x-request-id".to_owned(), "req_expired".to_owned()));
    server.push("/v1/responses", expired);
    let temp = TempDir::new("responses-expired");
    let sleeper = Arc::new(RecordingSleeper::default());
    let client = client_with_sleeper(
        TestResolver::new(),
        &temp,
        Arc::clone(&sleeper) as Arc<dyn RetrySleeper>,
    );
    let blobs = NoBlobs;
    let request = request_for(
        &server.base_url(),
        RequestProtocol::Responses {
            state: ResponsesRequestState::Stateful {
                previous_response_id: Some(response_id("resp_expired")),
            },
        },
        vec![tool_result("call_offline", "42", &[])],
    );
    let events = run_request(&client, request, &blobs).await;
    assert_eq!(events.len(), 1, "expiry emits one terminal failure event");
    match &events[0] {
        StreamEvent::Failed(error) => {
            assert_eq!(
                error.kind,
                ProviderErrorKind::ExpiredPreviousResponseId,
                "expired previous_response_id is classified distinctly"
            );
            assert_eq!(error.status_code, Some(400), "HTTP status is preserved");
            assert_eq!(
                error.provider_request_id.as_deref(),
                Some("req_expired"),
                "provider request id is preserved"
            );
            assert!(
                !error.message.contains(CANARY),
                "error message must redact the resolved credential"
            );
            assert!(
                !format!("{error:?}").contains(CANARY),
                "debug rendering must redact the resolved credential"
            );
        }
        other => panic!("expected failed event, got {other:?}"),
    }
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
    assert_captured_redacted(&captured[0]);
    let body = captured[0].json().unwrap();
    assert_eq!(
        body["store"],
        json!(true),
        "stateful expiry request store=true"
    );
    assert_eq!(
        body["previous_response_id"],
        json!("resp_expired"),
        "expiry request carries the stored chain id"
    );
    assert_eq!(
        body["input"].as_array().unwrap().len(),
        1,
        "expiry request carries only the new delta"
    );
}

#[tokio::test]
async fn chat_retries_transient_pre_output_and_honors_retry_after() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let mut rate_limited = MockResponse::json(
        429,
        json!({"error": {"type": "rate_limit_error", "message": format!("slow down {CANARY}")}}),
    );
    rate_limited
        .headers
        .push(("retry-after".to_owned(), "5".to_owned()));
    server.push("/v1/chat/completions", rate_limited);
    server.push("/v1/chat/completions", MockResponse::sse(CHAT_TEXT_FIXTURE));
    let temp = TempDir::new("chat-retry-after");
    let sleeper = Arc::new(RecordingSleeper::default());
    let client = client_with_sleeper(
        TestResolver::new(),
        &temp,
        Arc::clone(&sleeper) as Arc<dyn RetrySleeper>,
    );
    let blobs = NoBlobs;
    let request = request_for(
        &server.base_url(),
        RequestProtocol::ChatCompletions,
        vec![user_text("hello")],
    );
    let events = run_request(&client, request, &blobs).await;
    assert!(
        events.iter().any(|event| matches!(
            event,
            StreamEvent::Completed {
                finish_reason: FinishReason::Stop,
                ..
            }
        )),
        "retry succeeds after a transient rate limit: {events:?}"
    );
    assert_eq!(
        sleeper.delays(),
        vec![Duration::from_secs(5)],
        "Retry-After takes precedence over exponential backoff"
    );
    let captured = server.captured_requests();
    assert_eq!(captured.len(), 2, "one retry after the 429");
    assert_captured_redacted(&captured[0]);
    assert_captured_redacted(&captured[1]);
    assert_eq!(
        captured[0].body, captured[1].body,
        "the retried request body is identical"
    );
}

#[tokio::test]
async fn chat_exhausted_retries_emit_final_server_error_after_exponential_schedule() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    for _ in 0..4 {
        server.push(
            "/v1/chat/completions",
            MockResponse::json(
                500,
                json!({"error": {"type": "server_error", "message": format!("boom {CANARY}")}}),
            ),
        );
    }
    let temp = TempDir::new("chat-exhausted");
    let sleeper = Arc::new(RecordingSleeper::default());
    let client = client_with_sleeper(
        TestResolver::new().with_max_retries(3),
        &temp,
        Arc::clone(&sleeper) as Arc<dyn RetrySleeper>,
    );
    let blobs = NoBlobs;
    let request = request_for(
        &server.base_url(),
        RequestProtocol::ChatCompletions,
        vec![user_text("hello")],
    );
    let events = run_request(&client, request, &blobs).await;
    assert_eq!(
        events.len(),
        1,
        "exhausted retries emit one terminal failure"
    );
    match &events[0] {
        StreamEvent::Failed(error) => {
            assert_eq!(error.kind, ProviderErrorKind::Server, "server error kind");
            assert_eq!(error.status_code, Some(500), "HTTP status is preserved");
            assert!(
                !error.message.contains(CANARY),
                "server error message must redact the resolved credential"
            );
            assert!(
                !format!("{error:?}").contains(CANARY),
                "debug rendering must redact the resolved credential"
            );
        }
        other => panic!("expected failed event, got {other:?}"),
    }
    assert_eq!(
        sleeper.delays(),
        vec![
            Duration::from_secs(2),
            Duration::from_secs(4),
            Duration::from_secs(8)
        ],
        "default exponential schedule is 2s, 4s, 8s"
    );
    assert_eq!(server.captured_requests().len(), 4, "four total attempts");
}

#[tokio::test]
async fn chat_does_not_retry_after_streamed_content() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let partial_chunk = json!({
        "id": "chatcmpl-partial",
        "object": "chat.completion.chunk",
        "choices": [{"index": 0, "delta": {"content": "partial"}, "finish_reason": null}]
    });
    let error_chunk = json!({
        "error": {"type": "server_error", "message": format!("stream boom {CANARY}")}
    });
    let body = format!("data: {partial_chunk}\n\ndata: {error_chunk}\n\n");
    server.push("/v1/chat/completions", MockResponse::sse(&body));
    let temp = TempDir::new("chat-no-retry-after-output");
    let sleeper = Arc::new(RecordingSleeper::default());
    let client = client_with_sleeper(
        TestResolver::new(),
        &temp,
        Arc::clone(&sleeper) as Arc<dyn RetrySleeper>,
    );
    let blobs = NoBlobs;
    let request = request_for(
        &server.base_url(),
        RequestProtocol::ChatCompletions,
        vec![user_text("hello")],
    );
    let events = run_request(&client, request, &blobs).await;
    assert_eq!(events.len(), 2, "partial delta then terminal failure");
    assert_eq!(
        events[0],
        StreamEvent::TextDelta("partial".to_owned()),
        "streamed content is emitted before the failure"
    );
    match &events[1] {
        StreamEvent::Failed(error) => {
            assert_eq!(
                error.kind,
                ProviderErrorKind::Server,
                "transient stream failure"
            );
            assert!(
                !error.message.contains(CANARY),
                "stream error message must redact the resolved credential"
            );
        }
        other => panic!("expected failed event, got {other:?}"),
    }
    assert!(
        sleeper.delays().is_empty(),
        "no retry after streamed content"
    );
    assert_eq!(
        server.captured_requests().len(),
        1,
        "no second request after streamed content"
    );
}

#[tokio::test]
async fn responses_retries_transient_pre_output_and_reuses_strict_request() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    server.push(
        "/v1/responses",
        MockResponse::json(
            503,
            json!({"error": {"type": "server_error", "message": format!("overloaded {CANARY}")}}),
        ),
    );
    server.push(
        "/v1/responses",
        MockResponse::sse(RESPONSES_REASONING_TOOL_FIXTURE),
    );
    let temp = TempDir::new("responses-retry");
    let sleeper = Arc::new(RecordingSleeper::default());
    let client = client_with_sleeper(
        TestResolver::new(),
        &temp,
        Arc::clone(&sleeper) as Arc<dyn RetrySleeper>,
    );
    let blobs = NoBlobs;
    let request = request_for(
        &server.base_url(),
        RequestProtocol::Responses {
            state: ResponsesRequestState::Stateless,
        },
        vec![user_text("hello")],
    );
    let events = run_request(&client, request, &blobs).await;
    assert!(
        events.iter().any(|event| matches!(
            event,
            StreamEvent::Completed {
                finish_reason: FinishReason::ToolCalls,
                ..
            }
        )),
        "retry succeeds after a transient 503: {events:?}"
    );
    assert_eq!(
        sleeper.delays(),
        vec![Duration::from_secs(2)],
        "first exponential backoff is 2s"
    );
    let captured = server.captured_requests();
    assert_eq!(captured.len(), 2, "one retry after the 503");
    assert_captured_redacted(&captured[0]);
    assert_captured_redacted(&captured[1]);
    assert_eq!(
        captured[0].body, captured[1].body,
        "the retried responses body is identical"
    );
}

#[tokio::test]
async fn responses_cancel_mid_stream_emits_cancelled_without_retry() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let created = json!({
        "type": "response.created",
        "sequence_number": 1,
        "response": {
            "id": "resp_cancel",
            "object": "response",
            "status": "in_progress",
            "model": "mock-model",
            "store": false
        }
    });
    let delta_one = json!({
        "type": "response.output_text.delta",
        "sequence_number": 2,
        "item_id": "msg_cancel",
        "output_index": 0,
        "delta": "partial"
    });
    let delta_two = json!({
        "type": "response.output_text.delta",
        "sequence_number": 3,
        "item_id": "msg_cancel",
        "output_index": 0,
        "delta": "more"
    });
    let completed = json!({
        "type": "response.completed",
        "sequence_number": 4,
        "response": {
            "id": "resp_cancel",
            "object": "response",
            "status": "completed",
            "model": "mock-model",
            "store": false,
            "usage": {"input_tokens": 1, "output_tokens": 2}
        }
    });
    let stream_text = format!(
        "event: response.created\ndata: {created}\n\nevent: response.output_text.delta\ndata: {delta_one}\n\nevent: response.output_text.delta\ndata: {delta_two}\n\nevent: response.completed\ndata: {completed}\n\n"
    );
    let mut response = MockResponse::sse(&stream_text);
    response.chunk_delay = Duration::from_millis(50);
    server.push("/v1/responses", response);
    let temp = TempDir::new("responses-cancel");
    let sleeper = Arc::new(RecordingSleeper::default());
    let client = client_with_sleeper(
        TestResolver::new(),
        &temp,
        Arc::clone(&sleeper) as Arc<dyn RetrySleeper>,
    );
    let blobs = NoBlobs;
    let cancel = CancelToken::new();
    let request = request_for(
        &server.base_url(),
        RequestProtocol::Responses {
            state: ResponsesRequestState::Stateless,
        },
        vec![user_text("hello")],
    );
    let mut stream = client.stream(request, &blobs, cancel.clone());
    let mut events = Vec::new();
    let () = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
            let first_delta = matches!(event, StreamEvent::TextDelta(_));
            events.push(event);
            if first_delta {
                cancel.cancel();
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(events.len(), 2, "delta then cancellation, no completion");
    assert_eq!(
        events[0],
        StreamEvent::TextDelta("partial".to_owned()),
        "first delta is emitted before cancellation"
    );
    assert!(
        matches!(&events[1], StreamEvent::Failed(error) if error.kind == ProviderErrorKind::Cancelled),
        "cancellation emits a cancelled failure: {events:?}"
    );
    assert!(sleeper.delays().is_empty(), "cancellation is never retried");
    assert_eq!(
        server.captured_requests().len(),
        1,
        "cancelled stream starts no second request"
    );
}

#[tokio::test]
async fn stop_during_retry_backoff_yields_cancelled_without_second_request() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    server.push(
        "/v1/responses",
        MockResponse::json(
            500,
            json!({"error": {"type": "server_error", "message": "try again"}}),
        ),
    );
    server.push(
        "/v1/responses",
        MockResponse::sse(RESPONSES_REASONING_TOOL_FIXTURE),
    );
    let temp = TempDir::new("responses-stop-backoff");
    let client = client_with_sleeper(
        TestResolver::new(),
        &temp,
        Arc::new(PendingSleeper) as Arc<dyn RetrySleeper>,
    );
    let blobs = NoBlobs;
    let cancel = CancelToken::new();
    let request = request_for(
        &server.base_url(),
        RequestProtocol::Responses {
            state: ResponsesRequestState::Stateless,
        },
        vec![user_text("hello")],
    );
    let stream = client.stream(request, &blobs, cancel.clone());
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
    let (events, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(collect_events(stream), cancel_after_request)
    })
    .await
    .unwrap();
    assert_eq!(events.len(), 1, "backoff cancellation emits one event");
    assert!(
        matches!(&events[0], StreamEvent::Failed(error) if error.kind == ProviderErrorKind::Cancelled),
        "Stop during backoff emits cancelled: {events:?}"
    );
    assert_eq!(
        server.captured_requests().len(),
        1,
        "Stop during backoff must not start another attempt"
    );
}

#[tokio::test]
async fn pre_cancelled_token_makes_no_http_request_for_either_protocol() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let temp = TempDir::new("pre-cancelled");
    let client = client_with_sleeper(
        TestResolver::new(),
        &temp,
        Arc::new(RecordingSleeper::default()) as Arc<dyn RetrySleeper>,
    );
    let blobs = NoBlobs;
    for protocol in [
        RequestProtocol::ChatCompletions,
        RequestProtocol::Responses {
            state: ResponsesRequestState::Stateless,
        },
    ] {
        let cancel = CancelToken::new();
        cancel.cancel();
        let request = request_for(&server.base_url(), protocol, vec![user_text("hello")]);
        let events = collect_events(client.stream(request, &blobs, cancel)).await;
        assert_eq!(events.len(), 1, "pre-cancelled request emits one event");
        assert!(
            matches!(&events[0], StreamEvent::Failed(error) if error.kind == ProviderErrorKind::Cancelled),
            "pre-cancelled request emits cancelled: {events:?}"
        );
    }
    assert!(
        server.captured_requests().is_empty(),
        "pre-cancelled requests never reach HTTP"
    );
}

#[tokio::test]
async fn error_shapes_are_normalized_and_redacted() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let mut auth = MockResponse::json(
        401,
        json!({"error": {"type": "authentication_error", "message": format!("bad key {CANARY}")}}),
    );
    auth.headers
        .push(("x-request-id".to_owned(), "req_auth".to_owned()));
    server.push("/v1/chat/completions", auth);
    let mut overflow = MockResponse::json(
        400,
        json!({
            "error": {
                "type": "invalid_request_error",
                "code": "context_length_exceeded",
                "message": format!("maximum context length exceeded {CANARY}")
            }
        }),
    );
    overflow
        .headers
        .push(("x-request-id".to_owned(), "req_overflow".to_owned()));
    server.push("/v1/chat/completions", overflow);
    server.push(
        "/v1/chat/completions",
        MockResponse::json(
            400,
            json!({
                "error": {
                    "type": "invalid_request_error",
                    "param": "reasoning_effort",
                    "message": format!("unsupported parameter {CANARY}")
                }
            }),
        ),
    );
    let temp = TempDir::new("error-shapes");
    let sleeper = Arc::new(RecordingSleeper::default());
    let client = client_with_sleeper(
        TestResolver::new(),
        &temp,
        Arc::clone(&sleeper) as Arc<dyn RetrySleeper>,
    );
    let blobs = NoBlobs;
    let mut observed = Vec::new();
    for _ in 0..3 {
        let request = request_for(
            &server.base_url(),
            RequestProtocol::ChatCompletions,
            vec![user_text("hello")],
        );
        let events = run_request(&client, request, &blobs).await;
        assert_eq!(events.len(), 1, "each error yields one terminal failure");
        match events[0].clone() {
            StreamEvent::Failed(error) => observed.push(error),
            other => panic!("expected failed event, got {other:?}"),
        }
    }
    assert_eq!(observed.len(), 3, "three normalized errors");
    assert_eq!(
        observed[0].kind,
        ProviderErrorKind::Auth,
        "401 maps to auth"
    );
    assert_eq!(observed[0].status_code, Some(401), "auth status");
    assert_eq!(
        observed[0].provider_request_id.as_deref(),
        Some("req_auth"),
        "auth request id"
    );
    assert_eq!(
        observed[1].kind,
        ProviderErrorKind::ContextOverflow,
        "context_length_exceeded maps to context_overflow"
    );
    assert_eq!(observed[1].status_code, Some(400), "overflow status");
    assert_eq!(
        observed[1].provider_request_id.as_deref(),
        Some("req_overflow"),
        "overflow request id"
    );
    assert_eq!(
        observed[2].kind,
        ProviderErrorKind::InvalidRequest,
        "unsupported parameter maps to invalid_request"
    );
    for error in &observed {
        assert!(
            !error.message.contains(CANARY),
            "normalized error must redact the credential: {}",
            error.message
        );
        assert!(
            !format!("{error:?}").contains(CANARY),
            "debug rendering must redact the credential"
        );
    }
    assert!(
        sleeper.delays().is_empty(),
        "non-transient errors are never retried"
    );
    let captured = server.captured_requests();
    assert_eq!(captured.len(), 3, "three requests, no retries");
    for request in &captured {
        assert_captured_redacted(request);
    }
}

#[tokio::test]
async fn missing_credential_fails_without_http() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let temp = TempDir::new("missing-credential");
    let client = client_with_sleeper(
        TestResolver::without_credential(),
        &temp,
        Arc::new(RecordingSleeper::default()) as Arc<dyn RetrySleeper>,
    );
    let blobs = NoBlobs;
    let request = request_for(
        &server.base_url(),
        RequestProtocol::ChatCompletions,
        vec![user_text("hello")],
    );
    let events = run_request(&client, request, &blobs).await;
    assert_eq!(events.len(), 1, "missing credential emits one failure");
    assert!(
        matches!(&events[0], StreamEvent::Failed(error) if error.kind == ProviderErrorKind::Auth),
        "missing credential emits auth failure: {events:?}"
    );
    assert!(
        server.captured_requests().is_empty(),
        "missing credential makes no HTTP request"
    );
}

#[tokio::test]
async fn public_api_uses_only_canonical_types_and_discovery_round_trips() {
    fn assert_canonical_client<T: LlmClient + Send + Sync>() {}
    fn assert_provider_resolver<T: ProviderResolver>() {}
    assert_canonical_client::<harutal_llm::HttpLlmClient>();
    assert_provider_resolver::<TestResolver>();
    let _reexported_discovery: harutal_llm::ModelDiscovery =
        ModelDiscovery::new(std::env::temp_dir());
    let _reexported_retry = harutal_llm::RetryPolicy::default();

    let server = MockOpenAiServer::start(true).await.unwrap();
    server.push(
        "/v1/models",
        MockResponse::json(
            200,
            json!({
                "object": "list",
                "data": [{
                    "id": "mock-model",
                    "context_length": 1000000,
                    "max_output_tokens": 128000,
                    "tool_calling": true,
                    "image_input": true
                }]
            }),
        ),
    );
    let temp = TempDir::new("public-boundary");
    let client = client_with_sleeper(
        TestResolver::new(),
        &temp,
        Arc::new(RecordingSleeper::default()) as Arc<dyn RetrySleeper>,
    );
    let request = ModelDiscoveryRequest {
        provider: provider(),
        base_url: BaseUrl::parse(&server.base_url()).unwrap(),
        api: ApiProtocol::Responses,
    };
    let models = client
        .discover_models(&request, CancelToken::new())
        .await
        .unwrap();
    assert_eq!(models.len(), 1, "one discovered model");
    assert_eq!(models[0].id.as_ref(), "mock-model", "discovered model id");
    assert_eq!(
        models[0].context_window.map(NonZeroU64::get),
        Some(1_000_000),
        "discovered context window is exact"
    );
    assert_eq!(
        models[0].tool_calling,
        Some(true),
        "discovered tool calling"
    );
    assert_eq!(models[0].image_input, Some(true), "discovered image input");
    let captured = server.captured_requests();
    assert_eq!(captured.len(), 1, "one discovery request");
    assert_eq!(captured[0].path, "/v1/models", "discovery endpoint path");
    assert_eq!(
        captured[0].headers.get("authorization").map(String::as_str),
        Some("[REDACTED]"),
        "discovery authorization header is redacted"
    );
    assert!(captured[0].body.is_empty(), "discovery is a bodyless GET");
    let discovery = ModelDiscovery::new(temp.path());
    assert_eq!(
        discovery.cached(&request).unwrap(),
        models,
        "discovery cache round-trips canonical models"
    );
    let cache_text = std::fs::read_to_string(discovery.cache_file()).unwrap();
    assert!(
        !cache_text.contains(CANARY),
        "discovery cache must not contain the resolved credential"
    );
}

#[test]
fn dependency_and_source_boundaries_isolate_wire_code() {
    const LLM_MANIFEST: &str = include_str!("../Cargo.toml");
    const CORE_MANIFEST: &str = include_str!("../../harutal-core/Cargo.toml");
    const AGENT_MANIFEST: &str = include_str!("../../harutal-agent/Cargo.toml");
    const WORKSPACE_LOCK: &str = include_str!("../../../Cargo.lock");

    assert!(
        LLM_MANIFEST.contains("harutal-core.workspace = true"),
        "harutal-llm depends on canonical core types"
    );
    for forbidden in [
        "harutal-store",
        "harutal-config",
        "harutal-runtime",
        "harutal-agent",
        "harutal-app",
    ] {
        assert!(
            !LLM_MANIFEST.contains(forbidden),
            "harutal-llm must not depend on {forbidden}"
        );
    }
    let llm_manifest_lower = LLM_MANIFEST.to_ascii_lowercase();
    for forbidden in [
        "async-openai",
        "anthropic",
        "genai",
        "rig-core",
        "llm-chain",
        "mistral",
        "gemini",
    ] {
        assert!(
            !llm_manifest_lower.contains(forbidden),
            "harutal-llm must not depend on third-party provider SDK {forbidden}"
        );
    }
    for forbidden_package in [
        "async-openai",
        "anthropic",
        "genai",
        "rig-core",
        "llm-chain",
    ] {
        let needle = format!("name = \"{forbidden_package}\"");
        assert!(
            !WORKSPACE_LOCK.contains(&needle),
            "workspace lockfile must not contain {forbidden_package}"
        );
    }
    assert!(
        !CORE_MANIFEST.contains("reqwest"),
        "harutal-core public boundary must not depend on reqwest"
    );
    assert!(
        !AGENT_MANIFEST.contains("reqwest"),
        "harutal-agent public boundary must not depend on reqwest"
    );
    assert!(
        AGENT_MANIFEST.contains("harutal-core.workspace = true"),
        "harutal-agent must depend on canonical core traits"
    );

    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for crate_name in ["harutal-core", "harutal-agent"] {
        let source_dir = workspace.join("crates").join(crate_name).join("src");
        let sources = rust_sources_under(&source_dir);
        assert!(
            !sources.is_empty(),
            "{crate_name} sources must be discoverable"
        );
        for (path, source) in sources {
            let production = source.split("#[cfg(test)]").next().unwrap_or(&source);
            assert!(
                !production.to_ascii_lowercase().contains("reqwest"),
                "{} must not reference reqwest",
                path.display()
            );
            if crate_name == "harutal-core" {
                assert!(
                    !production.contains("harutal_llm"),
                    "{} must not reference the wire crate",
                    path.display()
                );
            } else {
                for forbidden in [
                    "harutal_llm::chat",
                    "harutal_llm::responses",
                    "harutal_llm::sse",
                    "harutal_llm::wire_mapper",
                    "harutal_llm::error",
                    "harutal_llm::test_support",
                ] {
                    assert!(
                        !production.contains(forbidden),
                        "{} must use only the canonical client seam, not {forbidden}",
                        path.display()
                    );
                }
            }
        }
    }
    let llm_src = workspace.join("crates/harutal-llm/src");
    for (path, source) in rust_sources_under(&llm_src) {
        for line in source.lines() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();
            for forbidden in [
                "anthropic",
                "async_openai",
                "async-openai",
                "genai",
                "rig_core",
                "llm_chain",
            ] {
                assert!(
                    !lower.contains(forbidden),
                    "{} must not contain provider SDK code ({forbidden})",
                    path.display()
                );
            }
        }
    }
}

fn rust_sources_under(dir: &Path) -> Vec<(PathBuf, String)> {
    let mut stack = vec![dir.to_path_buf()];
    let mut sources = Vec::new();
    while let Some(current) = stack.pop() {
        for entry in std::fs::read_dir(&current).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs")
                && path.file_name().and_then(|name| name.to_str()) != Some("tests.rs")
            {
                let source = std::fs::read_to_string(&path).unwrap();
                sources.push((path, source));
            }
        }
    }
    sources
}
