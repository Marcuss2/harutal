//! Unit tests for `chat`.

use super::*;

use std::future::poll_fn;
use std::num::NonZeroU64;
use std::time::Duration;

use harutal_core::content::{AssistantPart, UserContentPart};
use harutal_core::error::ImageError;
use harutal_core::ids::{
    ApiProtocol, BaseUrl, ModelId, PromptCacheKey, ProviderId, ReasoningLevel, SessionId,
    Sha256Digest,
};
use harutal_core::llm::ReasoningReplayRequirement;
use harutal_core::tools::OuterRunCodeCall;
use serde_json::json;

use crate::test_support::{MockOpenAiServer, MockResponse};

const CHAT_TEXT_FIXTURE: &str = include_str!("../../tests/fixtures/chat_text.sse");
const SECRET_CANARY: &str = "sk-chat-canary-1234";

struct EmptyBlobs;

impl BlobReader for EmptyBlobs {
    fn read_blob(&self, digest: &Sha256Digest) -> Result<Vec<u8>, ImageError> {
        Err(ImageError::MissingBlob { digest: *digest })
    }
}

fn test_origin(server: &MockOpenAiServer, provider: &str, model: &str) -> OriginIdentity {
    OriginIdentity {
        provider: ProviderId::try_new(provider.to_owned()).unwrap(),
        base_url: BaseUrl::parse(&server.base_url()).unwrap(),
        model: ModelId::try_new(model.to_owned()).unwrap(),
        api: ApiProtocol::ChatCompletions,
        prompt_sha256: Sha256Digest::from_bytes(b"prompt"),
        sdk_sha256: Sha256Digest::from_bytes(b"sdk"),
    }
}

fn user_message(text: &str) -> HistoryItem {
    HistoryItem::User {
        content: vec![UserContentPart::Text {
            text: text.to_owned(),
        }],
    }
}

fn test_request(
    origin: OriginIdentity,
    history: Vec<HistoryItem>,
    tool_mode: WireToolMode,
    reasoning: Option<&str>,
    output_limit: u64,
) -> GenerateRequest {
    GenerateRequest {
        origin,
        protocol: RequestProtocol::ChatCompletions,
        system: "system prompt".to_owned(),
        history,
        tool_mode,
        reasoning: reasoning.map(|level| ReasoningLevel::try_new(level.to_owned()).unwrap()),
        output_limit: NonZeroU64::new(output_limit).unwrap(),
        prompt_cache_key: None,
        session_id: None,
    }
}

fn test_capabilities(max_output_tokens: u64, reasoning: ReasoningCapability) -> ModelCapabilities {
    let mut capabilities = ModelCapabilities::conservative_fallback();
    capabilities.max_output_tokens.value = NonZeroU64::new(max_output_tokens).unwrap();
    capabilities.reasoning.value = reasoning;
    capabilities
}

async fn collect_events(mut stream: Pin<Box<dyn EventStream + '_>>) -> Vec<StreamEvent> {
    let mut events = Vec::new();
    while let Some(event) = poll_fn(|cx| EventStream::poll_next(stream.as_mut(), cx)).await {
        events.push(event);
    }
    events
}

async fn run_stream(request: GenerateRequest, capabilities: ModelCapabilities) -> Vec<StreamEvent> {
    let http = reqwest::Client::new();
    let blobs = EmptyBlobs;
    let credential = SecretString::from(SECRET_CANARY.to_owned());
    let stream = stream_chat(
        request,
        capabilities,
        http,
        credential,
        Duration::from_secs(30),
        &blobs,
        CancelToken::new(),
    );
    collect_events(stream).await
}

fn sse_from_values(values: &[Value]) -> String {
    let mut body = String::new();
    for value in values {
        body.push_str("data: ");
        body.push_str(&value.to_string());
        body.push_str("\n\n");
    }
    body
}

fn sse_with_done(values: &[Value]) -> String {
    let mut body = sse_from_values(values);
    body.push_str("data: [DONE]\n\n");
    body
}

fn call_id(value: &str) -> CallId {
    CallId::try_new(value.to_owned()).unwrap()
}

#[tokio::test]
async fn prompt_cache_key_is_sent_only_when_configured() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    server.push("/v1/chat/completions", MockResponse::sse(CHAT_TEXT_FIXTURE));
    server.push("/v1/chat/completions", MockResponse::sse(CHAT_TEXT_FIXTURE));
    let origin = test_origin(&server, "offline", "offline-model");
    let mut keyed = test_request(
        origin.clone(),
        vec![user_message("hello")],
        WireToolMode::CodeMode,
        None,
        4096,
    );
    keyed.prompt_cache_key =
        Some(PromptCacheKey::try_new("0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11".to_owned()).unwrap());
    let capabilities = test_capabilities(1024, ReasoningCapability::Unsupported);
    let events = run_stream(keyed, capabilities.clone()).await;
    assert!(
        matches!(events.last(), Some(StreamEvent::Completed { .. })),
        "the keyed request completes: {events:?}"
    );
    let plain = test_request(
        origin,
        vec![user_message("hello")],
        WireToolMode::CodeMode,
        None,
        4096,
    );
    let events = run_stream(plain, capabilities).await;
    assert!(
        matches!(events.last(), Some(StreamEvent::Completed { .. })),
        "the plain request completes: {events:?}"
    );
    let captured = server.captured_requests();
    assert_eq!(captured.len(), 2);
    assert_eq!(
        captured[0].json().unwrap()["prompt_cache_key"],
        json!("0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11")
    );
    assert!(
        captured[1]
            .json()
            .unwrap()
            .get("prompt_cache_key")
            .is_none(),
        "no prompt_cache_key is sent unless the provider opts in"
    );
}

#[test]
fn opencode_inference_base_url_sends_session_and_user_agent() {
    let session_id = SessionId::from_u128(0x0190_f3a0_7c1e_7b2a_9d55_2f7a_5f0b_6c11);
    let origin = OriginIdentity {
        provider: ProviderId::try_new("opencode".to_owned()).unwrap(),
        base_url: BaseUrl::parse("https://opencode.ai/inference/go/openai/v1").unwrap(),
        model: ModelId::try_new("kimi-k3".to_owned()).unwrap(),
        api: ApiProtocol::ChatCompletions,
        prompt_sha256: Sha256Digest::from_bytes(b"prompt"),
        sdk_sha256: Sha256Digest::from_bytes(b"sdk"),
    };
    let credential = SecretString::from(SECRET_CANARY.to_owned());
    let request = build_chat_http_request(
        &reqwest::Client::new(),
        &origin,
        &credential,
        b"{}".to_vec(),
        Some(&session_id),
    )
    .build()
    .unwrap();
    assert_eq!(
        request.url().as_str(),
        "https://opencode.ai/inference/go/openai/v1/chat/completions"
    );
    assert_eq!(
        request
            .headers()
            .get("x-opencode-session")
            .and_then(|value| value.to_str().ok()),
        Some(format!("ses_{session_id}").as_str())
    );
    assert_eq!(
        request
            .headers()
            .get(reqwest::header::USER_AGENT)
            .and_then(|value| value.to_str().ok()),
        Some(concat!("harutal/", env!("CARGO_PKG_VERSION")))
    );
}

#[tokio::test]
async fn text_fixture_round_trip_sends_strict_chat_request() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    server.push("/v1/chat/completions", MockResponse::sse(CHAT_TEXT_FIXTURE));
    let origin = test_origin(&server, "offline", "offline-model");
    let request = test_request(
        origin,
        vec![user_message("hello")],
        WireToolMode::CodeMode,
        None,
        4096,
    );
    let capabilities = test_capabilities(1024, ReasoningCapability::Unsupported);
    let events = run_stream(request, capabilities.clone()).await;
    assert_eq!(
        events,
        vec![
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
        ]
    );
    let captured = server.captured_requests();
    assert_eq!(captured.len(), 1, "exactly one chat request must be sent");
    assert_eq!(captured[0].path, "/v1/chat/completions");
    assert_eq!(
        captured[0].headers.get("authorization").map(String::as_str),
        Some("[REDACTED]")
    );
    assert!(
        !captured[0].headers.contains_key("x-opencode-session")
            && !captured[0].headers.contains_key("user-agent"),
        "non-OpenCode base URLs get no override headers"
    );
    assert!(
        !String::from_utf8_lossy(&captured[0].body).contains(SECRET_CANARY),
        "credential must never appear in the request body"
    );
    let body = captured[0].json().unwrap();
    assert_eq!(body["model"], json!("offline-model"));
    assert_eq!(body["stream"], json!(true));
    assert_eq!(body["stream_options"], json!({ "include_usage": true }));
    assert_eq!(body["parallel_tool_calls"], json!(false));
    assert_eq!(body["store"], json!(false));
    assert_eq!(body["max_tokens"], json!(1024));
    assert_eq!(body["tools"][0]["type"], json!("function"));
    assert_eq!(body["tools"][0]["function"]["name"], json!("run_code"));
    assert_eq!(
        body["tools"][0]["function"]["parameters"]["required"][0],
        json!("code")
    );
    assert_eq!(body["messages"][0]["role"], json!("system"));
    assert_eq!(body["messages"][0]["content"], json!("system prompt"));
    assert_eq!(body["messages"][1]["role"], json!("user"));
    assert_eq!(body["messages"][1]["content"], json!("hello"));
}

#[tokio::test]
async fn reasoning_and_multiple_tools_round_trip() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let body = sse_with_done(&[
        json!({"id":"chatcmpl-tools","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","reasoning_content":"Think","tool_calls":[{"index":0,"id":"call_one","type":"function","function":{"name":"run_code","arguments":"{\"code\":\"print(1)\"}"}}]},"finish_reason":null}]}),
        json!({"id":"chatcmpl-tools","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"reasoning_content":"ing","tool_calls":[{"index":1,"id":"call_two","type":"function","function":{"name":"run_code","arguments":"{\"code\":\"print(2)\",\"timeout_ms\":1500}"}}]},"finish_reason":null}]}),
        json!({"id":"chatcmpl-tools","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        json!({"id":"chatcmpl-tools","object":"chat.completion.chunk","choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15,"completion_tokens_details":{"reasoning_tokens":2}}}),
    ]);
    server.push("/v1/chat/completions", MockResponse::sse(&body));
    let origin = test_origin(&server, "offline", "offline-model");
    let request = test_request(
        origin.clone(),
        vec![user_message("run")],
        WireToolMode::CodeMode,
        None,
        4096,
    );
    let capabilities = test_capabilities(8192, ReasoningCapability::Unsupported);
    let events = run_stream(request, capabilities).await;
    let expected_item = ProviderItem {
        origin,
        payload: OpaqueProviderPayload::from(json!({ "reasoning_content": "Thinking" })),
    };
    assert_eq!(
        events,
        vec![
            StreamEvent::ReasoningDelta("Think".to_owned()),
            StreamEvent::ToolCallStart {
                id: call_id("call_one"),
            },
            StreamEvent::ToolCallArgsDelta {
                id: call_id("call_one"),
                delta: "{\"code\":\"print(1)\"}".to_owned(),
            },
            StreamEvent::ReasoningDelta("ing".to_owned()),
            StreamEvent::ToolCallStart {
                id: call_id("call_two"),
            },
            StreamEvent::ToolCallArgsDelta {
                id: call_id("call_two"),
                delta: "{\"code\":\"print(2)\",\"timeout_ms\":1500}".to_owned(),
            },
            StreamEvent::ItemDone(expected_item),
            StreamEvent::ToolCallDone {
                id: call_id("call_one"),
                args: RunCodeArgs {
                    code: "print(1)".to_owned(),
                    timeout: None,
                },
            },
            StreamEvent::ToolCallDone {
                id: call_id("call_two"),
                args: RunCodeArgs {
                    code: "print(2)".to_owned(),
                    timeout: Some(Duration::from_millis(1500)),
                },
            },
            StreamEvent::Usage(UsageStats {
                input_tokens: 10,
                output_tokens: 5,
                reasoning_tokens: Some(2),
                cached_input_tokens: None,
            }),
            StreamEvent::Completed {
                finish_reason: FinishReason::ToolCalls,
                response_id: None,
            },
        ]
    );
}

#[tokio::test]
async fn single_tool_call_round_trip() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let body = sse_with_done(&[
        json!({"id":"chatcmpl-single","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_single","type":"function","function":{"name":"run_code","arguments":"{\"code\":\""}}]},"finish_reason":null}]}),
        json!({"id":"chatcmpl-single","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"print(7)\"}"}}]},"finish_reason":null}]}),
        json!({"id":"chatcmpl-single","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
    ]);
    server.push("/v1/chat/completions", MockResponse::sse(&body));
    let origin = test_origin(&server, "offline", "offline-model");
    let request = test_request(
        origin,
        vec![user_message("run")],
        WireToolMode::CodeMode,
        None,
        4096,
    );
    let capabilities = test_capabilities(8192, ReasoningCapability::Unsupported);
    let events = run_stream(request, capabilities).await;
    assert_eq!(
        events,
        vec![
            StreamEvent::ToolCallStart {
                id: call_id("call_single"),
            },
            StreamEvent::ToolCallArgsDelta {
                id: call_id("call_single"),
                delta: "{\"code\":\"".to_owned(),
            },
            StreamEvent::ToolCallArgsDelta {
                id: call_id("call_single"),
                delta: "print(7)\"}".to_owned(),
            },
            StreamEvent::ToolCallDone {
                id: call_id("call_single"),
                args: RunCodeArgs {
                    code: "print(7)".to_owned(),
                    timeout: None,
                },
            },
            StreamEvent::Completed {
                finish_reason: FinishReason::ToolCalls,
                response_id: None,
            },
        ]
    );
}

#[tokio::test]
async fn malformed_tool_json_fails_parse() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let body = sse_with_done(&[
        json!({"id":"chatcmpl-malformed","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_bad_json","type":"function","function":{"name":"run_code","arguments":"{\"code\":\"print(1)"}}]},"finish_reason":null}]}),
        json!({"id":"chatcmpl-malformed","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
    ]);
    server.push("/v1/chat/completions", MockResponse::sse(&body));
    let origin = test_origin(&server, "offline", "offline-model");
    let request = test_request(
        origin,
        vec![user_message("run")],
        WireToolMode::CodeMode,
        None,
        4096,
    );
    let capabilities = test_capabilities(8192, ReasoningCapability::Unsupported);
    let events = run_stream(request, capabilities).await;
    assert!(
        matches!(events.last(), Some(StreamEvent::Failed(error)) if error.kind == ProviderErrorKind::Parse),
        "malformed tool arguments must end in Failed(Parse): {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, StreamEvent::ToolCallDone { .. })),
        "no tool call may complete when one call is malformed"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, StreamEvent::Completed { .. })),
        "a malformed tool call must not produce Completed"
    );
}

#[tokio::test]
async fn unknown_tool_name_fails_parse() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let body = sse_with_done(&[
        json!({"id":"chatcmpl-unknown","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_bad","type":"function","function":{"name":"shell_exec","arguments":"{\"code\":\"x\"}"}}]},"finish_reason":null}]}),
        json!({"id":"chatcmpl-unknown","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
    ]);
    server.push("/v1/chat/completions", MockResponse::sse(&body));
    let origin = test_origin(&server, "offline", "offline-model");
    let request = test_request(
        origin,
        vec![user_message("run")],
        WireToolMode::CodeMode,
        None,
        4096,
    );
    let capabilities = test_capabilities(8192, ReasoningCapability::Unsupported);
    let events = run_stream(request, capabilities).await;
    assert!(
        matches!(events.last(), Some(StreamEvent::Failed(error)) if error.kind == ProviderErrorKind::Parse),
        "unknown tool names must end in Failed(Parse): {events:?}"
    );
}

#[tokio::test]
async fn missing_done_marker_fails_stream_interrupted() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let body = sse_from_values(&[
        json!({"id":"chatcmpl-cut","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"partial"},"finish_reason":null}]}),
        json!({"id":"chatcmpl-cut","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
    ]);
    server.push("/v1/chat/completions", MockResponse::sse(&body));
    let origin = test_origin(&server, "offline", "offline-model");
    let request = test_request(
        origin,
        vec![user_message("hi")],
        WireToolMode::CodeMode,
        None,
        4096,
    );
    let capabilities = test_capabilities(8192, ReasoningCapability::Unsupported);
    let events = run_stream(request, capabilities).await;
    assert_eq!(
        events.first(),
        Some(&StreamEvent::TextDelta("partial".to_owned()))
    );
    assert!(
        matches!(events.last(), Some(StreamEvent::Failed(error)) if error.kind == ProviderErrorKind::StreamInterrupted),
        "a stream without [DONE] must end in Failed(StreamInterrupted): {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, StreamEvent::Completed { .. })),
        "a stream without [DONE] must not produce Completed"
    );
}

#[tokio::test]
async fn reasoning_replay_serializes_provider_item() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    server.push("/v1/chat/completions", MockResponse::sse(CHAT_TEXT_FIXTURE));
    let origin = test_origin(&server, "deepseek", "deepseek-v4.1-flash");
    let prior_item = ProviderItem {
        origin: origin.clone(),
        payload: OpaqueProviderPayload::from(json!({ "reasoning_content": "prior reasoning" })),
    };
    let history = vec![
        user_message("first"),
        HistoryItem::Assistant {
            content: vec![AssistantPart::Text {
                text: "thinking done".to_owned(),
            }],
            provider_items: vec![prior_item],
            tool_calls: vec![OuterRunCodeCall {
                call_id: call_id("call_prior"),
                args: RunCodeArgs {
                    code: "print(1)".to_owned(),
                    timeout: None,
                },
            }],
        },
        HistoryItem::ToolResult {
            call_id: call_id("call_prior"),
            content: "ok [block 0]".to_owned(),
            suffix_notices: Vec::new(),
        },
        user_message("second"),
    ];
    let request = test_request(origin, history, WireToolMode::CodeMode, None, 4096);
    let mut capabilities = test_capabilities(8192, ReasoningCapability::Unsupported);
    capabilities.reasoning_replay.value = ReasoningReplayRequirement::ReasoningContent;
    let events = run_stream(request, capabilities).await;
    assert!(
        matches!(
            events.last(),
            Some(StreamEvent::Completed {
                finish_reason: FinishReason::Stop,
                response_id: None
            })
        ),
        "replayed history must complete normally: {events:?}"
    );
    let body = server.captured_requests()[0].json().unwrap();
    let messages = body["messages"].as_array().unwrap();
    let assistant = messages
        .iter()
        .find(|message| message["role"] == json!("assistant"))
        .unwrap();
    assert_eq!(assistant["reasoning_content"], json!("prior reasoning"));
    assert_eq!(assistant["tool_calls"][0]["id"], json!("call_prior"));
    assert_eq!(
        assistant["tool_calls"][0]["function"]["name"],
        json!("run_code")
    );
    let tool = messages
        .iter()
        .find(|message| message["role"] == json!("tool"))
        .unwrap();
    assert_eq!(tool["tool_call_id"], json!("call_prior"));
    assert_eq!(tool["content"], json!("ok [block 0]"));
}

#[tokio::test]
async fn explicit_reasoning_replay_missing_reasoning_fails_before_http() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let origin = test_origin(&server, "custom-alias", "acme-model");
    let history = vec![
        user_message("first"),
        HistoryItem::Assistant {
            content: vec![AssistantPart::Text {
                text: "no reasoning".to_owned(),
            }],
            provider_items: Vec::new(),
            tool_calls: vec![OuterRunCodeCall {
                call_id: call_id("call_prior"),
                args: RunCodeArgs {
                    code: "print(1)".to_owned(),
                    timeout: None,
                },
            }],
        },
        HistoryItem::ToolResult {
            call_id: call_id("call_prior"),
            content: "ok".to_owned(),
            suffix_notices: Vec::new(),
        },
    ];
    let request = test_request(origin, history, WireToolMode::CodeMode, None, 4096);
    let mut capabilities = test_capabilities(8192, ReasoningCapability::Unsupported);
    capabilities.reasoning_replay.value = ReasoningReplayRequirement::ReasoningContent;
    let events = run_stream(request, capabilities).await;
    assert_eq!(events.len(), 1, "pre-HTTP failure yields one Failed event");
    assert!(
        matches!(&events[0], StreamEvent::Failed(error) if error.kind == ProviderErrorKind::CapabilityMismatch),
        "explicit reasoning_replay with missing reasoning_content must fail CapabilityMismatch: {events:?}"
    );
    assert!(
        server.captured_requests().is_empty(),
        "no HTTP request may be sent when required reasoning is missing"
    );
}

#[tokio::test]
async fn deepseek_named_route_without_explicit_flag_continues_normally() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    server.push("/v1/chat/completions", MockResponse::sse(CHAT_TEXT_FIXTURE));
    let origin = test_origin(&server, "deepseek", "deepseek-chat");
    let history = vec![
        user_message("first"),
        HistoryItem::Assistant {
            content: vec![AssistantPart::Text {
                text: "no reasoning".to_owned(),
            }],
            provider_items: Vec::new(),
            tool_calls: vec![OuterRunCodeCall {
                call_id: call_id("call_prior"),
                args: RunCodeArgs {
                    code: "print(1)".to_owned(),
                    timeout: None,
                },
            }],
        },
        HistoryItem::ToolResult {
            call_id: call_id("call_prior"),
            content: "ok".to_owned(),
            suffix_notices: Vec::new(),
        },
    ];
    let request = test_request(origin, history, WireToolMode::CodeMode, None, 4096);
    let capabilities = test_capabilities(8192, ReasoningCapability::Unsupported);
    assert_eq!(
        capabilities.reasoning_replay.value,
        ReasoningReplayRequirement::None
    );
    let events = run_stream(request, capabilities).await;
    assert!(
        matches!(events.last(), Some(StreamEvent::Completed { .. })),
        "non-thinking route without explicit reasoning_replay must continue normally: {events:?}"
    );
    assert_eq!(server.captured_requests().len(), 1);
}

#[tokio::test]
async fn explicit_reasoning_replay_with_empty_reasoning_fails_before_http() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let origin = test_origin(&server, "custom-alias", "acme-model");
    let prior_item = ProviderItem {
        origin: origin.clone(),
        payload: OpaqueProviderPayload::from(json!({ "reasoning_content": "" })),
    };
    let history = vec![
        user_message("first"),
        HistoryItem::Assistant {
            content: vec![AssistantPart::Text {
                text: "empty reasoning".to_owned(),
            }],
            provider_items: vec![prior_item],
            tool_calls: vec![OuterRunCodeCall {
                call_id: call_id("call_prior"),
                args: RunCodeArgs {
                    code: "print(1)".to_owned(),
                    timeout: None,
                },
            }],
        },
        HistoryItem::ToolResult {
            call_id: call_id("call_prior"),
            content: "ok".to_owned(),
            suffix_notices: Vec::new(),
        },
    ];
    let request = test_request(origin, history, WireToolMode::CodeMode, None, 4096);
    let mut capabilities = test_capabilities(8192, ReasoningCapability::Unsupported);
    capabilities.reasoning_replay.value = ReasoningReplayRequirement::ReasoningContent;
    let events = run_stream(request, capabilities).await;
    assert_eq!(events.len(), 1, "pre-HTTP failure yields one Failed event");
    assert!(
        matches!(&events[0], StreamEvent::Failed(error) if error.kind == ProviderErrorKind::CapabilityMismatch),
        "empty reasoning_content must fail CapabilityMismatch when replay is required: {events:?}"
    );
    assert!(
        server.captured_requests().is_empty(),
        "no HTTP request may be sent for empty required reasoning"
    );
}

#[tokio::test]
async fn chat_tool_call_extras_are_captured_and_replayed_on_the_same_call() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let sse = sse_with_done(&[json!({
        "object": "chat.completion.chunk",
        "choices": [{
            "index": 0,
            "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": "call_gemini",
                    "type": "function",
                    "function": {"name": "run_code", "arguments": "{\"code\":\"print(1)\"}"},
                    "extra_content": {"google": {"thought_signature": "sig_abc"}}
                }]
            },
            "finish_reason": "tool_calls"
        }]
    })]);
    server.push("/v1/chat/completions", MockResponse::sse(&sse));
    server.push("/v1/chat/completions", MockResponse::sse(CHAT_TEXT_FIXTURE));
    let origin = test_origin(&server, "gemini", "gemini-test");
    let request = test_request(
        origin.clone(),
        vec![user_message("hello")],
        WireToolMode::CodeMode,
        None,
        4096,
    );
    let mut capabilities = test_capabilities(8192, ReasoningCapability::Unsupported);
    capabilities.reasoning_replay.value = ReasoningReplayRequirement::ToolCallSignature;
    let events = run_stream(request, capabilities.clone()).await;
    assert!(
        matches!(events.last(), Some(StreamEvent::Completed { .. })),
        "first Gemini step must complete: {events:?}"
    );
    let item = events
        .iter()
        .find_map(|event| match event {
            StreamEvent::ItemDone(item) => Some(item),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        item.payload.as_value()["fields"]["extra_content"]["google"]["thought_signature"],
        json!("sig_abc")
    );
    let history = vec![
        user_message("hello"),
        HistoryItem::Assistant {
            content: vec![],
            provider_items: vec![item.clone()],
            tool_calls: vec![OuterRunCodeCall {
                call_id: call_id("call_gemini"),
                args: RunCodeArgs {
                    code: "print(1)".to_owned(),
                    timeout: None,
                },
            }],
        },
        HistoryItem::ToolResult {
            call_id: call_id("call_gemini"),
            content: "ok [block 0]".to_owned(),
            suffix_notices: Vec::new(),
        },
    ];
    let second = test_request(origin, history, WireToolMode::CodeMode, None, 4096);
    let events = run_stream(second, capabilities).await;
    assert!(
        matches!(events.last(), Some(StreamEvent::Completed { .. })),
        "second Gemini step with replayed signature must complete: {events:?}"
    );
    let second_body = server.captured_requests()[1].json().unwrap();
    let second_assistant = second_body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == json!("assistant"))
        .unwrap();
    assert_eq!(
        second_assistant["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
        json!("sig_abc")
    );
}

#[tokio::test]
async fn tool_call_signature_requirement_fails_before_http_when_current_turn_call_lacks_extras() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let origin = test_origin(&server, "gemini", "gemini-test");
    let request = test_request(
        origin,
        vec![
            user_message("first"),
            HistoryItem::Assistant {
                content: vec![AssistantPart::Text {
                    text: "answer".to_owned(),
                }],
                provider_items: Vec::new(),
                tool_calls: vec![OuterRunCodeCall {
                    call_id: call_id("call_1"),
                    args: RunCodeArgs {
                        code: "print(1)".to_owned(),
                        timeout: None,
                    },
                }],
            },
            HistoryItem::ToolResult {
                call_id: call_id("call_1"),
                content: "ok".to_owned(),
                suffix_notices: Vec::new(),
            },
        ],
        WireToolMode::CodeMode,
        None,
        4096,
    );
    let mut capabilities = test_capabilities(8192, ReasoningCapability::Unsupported);
    capabilities.reasoning_replay.value = ReasoningReplayRequirement::ToolCallSignature;
    let events = run_stream(request, capabilities).await;
    assert_eq!(events.len(), 1, "pre-HTTP failure yields one Failed event");
    assert!(
        matches!(&events[0], StreamEvent::Failed(error) if error.kind == ProviderErrorKind::CapabilityMismatch),
        "missing required tool-call signature must fail CapabilityMismatch: {events:?}"
    );
    assert!(server.captured_requests().is_empty());
}

#[tokio::test]
async fn unsupported_reasoning_effort_fails_before_http() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let origin = test_origin(&server, "offline", "offline-model");
    let request = test_request(
        origin,
        vec![user_message("hi")],
        WireToolMode::CodeMode,
        Some("high"),
        4096,
    );
    let capabilities = test_capabilities(8192, ReasoningCapability::Unsupported);
    let events = run_stream(request, capabilities).await;
    assert_eq!(events.len(), 1, "pre-HTTP failure yields one Failed event");
    assert!(
        matches!(&events[0], StreamEvent::Failed(error) if error.kind == ProviderErrorKind::CapabilityMismatch),
        "unsupported reasoning level must fail CapabilityMismatch: {events:?}"
    );
    assert!(
        server.captured_requests().is_empty(),
        "no HTTP request may be sent for an unsupported reasoning level"
    );
}

#[tokio::test]
async fn supported_reasoning_effort_is_serialized() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    server.push("/v1/chat/completions", MockResponse::sse(CHAT_TEXT_FIXTURE));
    let origin = test_origin(&server, "offline", "offline-model");
    let request = test_request(
        origin,
        vec![user_message("hi")],
        WireToolMode::CodeMode,
        Some("high"),
        4096,
    );
    let reasoning = ReasoningCapability::supported(
        vec![ReasoningLevel::try_new("high".to_owned()).unwrap()],
        None,
    )
    .unwrap();
    let capabilities = test_capabilities(8192, reasoning);
    let events = run_stream(request, capabilities).await;
    assert!(
        matches!(events.last(), Some(StreamEvent::Completed { .. })),
        "supported reasoning request must complete: {events:?}"
    );
    let body = server.captured_requests()[0].json().unwrap();
    assert_eq!(body["reasoning_effort"], json!("high"));
}

#[tokio::test]
async fn complete_compaction_tool_mode_omits_tools() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    server.push("/v1/chat/completions", MockResponse::sse(CHAT_TEXT_FIXTURE));
    let origin = test_origin(&server, "offline", "offline-model");
    let request = test_request(
        origin,
        vec![user_message("summarize")],
        WireToolMode::None,
        None,
        4096,
    );
    let mut capabilities = test_capabilities(8192, ReasoningCapability::Unsupported);
    capabilities.tool_calling.value = false;
    let events = run_stream(request, capabilities).await;
    assert!(
        matches!(events.last(), Some(StreamEvent::Completed { .. })),
        "tool-free request must complete: {events:?}"
    );
    let body = server.captured_requests()[0].json().unwrap();
    assert!(
        body.get("tools").is_none(),
        "WireToolMode::None must omit tools"
    );
    assert_eq!(body["parallel_tool_calls"], json!(false));
}

#[tokio::test]
async fn unknown_chunk_object_is_skipped_nonfatally() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let body = sse_with_done(&[
        json!({"object":"chat.completion.keepalive","choices":[]}),
        json!({"id":"chatcmpl-skip","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":null}]}),
        json!({"id":"chatcmpl-skip","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
    ]);
    server.push("/v1/chat/completions", MockResponse::sse(&body));
    let origin = test_origin(&server, "offline", "offline-model");
    let request = test_request(
        origin,
        vec![user_message("hi")],
        WireToolMode::CodeMode,
        None,
        4096,
    );
    let capabilities = test_capabilities(8192, ReasoningCapability::Unsupported);
    let events = run_stream(request, capabilities).await;
    assert_eq!(
        events,
        vec![
            StreamEvent::TextDelta("ok".to_owned()),
            StreamEvent::Completed {
                finish_reason: FinishReason::Stop,
                response_id: None,
            },
        ]
    );
}

#[tokio::test]
async fn cancellation_aborts_promptly() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let mut response = MockResponse::sse(CHAT_TEXT_FIXTURE);
    response.chunk_delay = Duration::from_secs(5);
    server.push("/v1/chat/completions", response);
    let origin = test_origin(&server, "offline", "offline-model");
    let request = test_request(
        origin,
        vec![user_message("hi")],
        WireToolMode::CodeMode,
        None,
        4096,
    );
    let capabilities = test_capabilities(8192, ReasoningCapability::Unsupported);
    let cancel = CancelToken::new();
    let http = reqwest::Client::new();
    let blobs = EmptyBlobs;
    let stream = stream_chat(
        request,
        capabilities,
        http,
        SecretString::from(SECRET_CANARY.to_owned()),
        Duration::from_secs(30),
        &blobs,
        cancel.clone(),
    );
    let cancel_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();
    });
    let events = tokio::time::timeout(Duration::from_secs(2), collect_events(stream))
        .await
        .expect("cancellation must abort the stream promptly");
    cancel_task.await.unwrap();
    assert!(
        matches!(events.last(), Some(StreamEvent::Failed(error)) if error.kind == ProviderErrorKind::Cancelled),
        "cancelled stream must end in Failed(Cancelled): {events:?}"
    );
}

#[tokio::test]
async fn stream_error_payload_is_normalized_and_redacted() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let body = sse_from_values(&[json!({
        "error": {
            "message": format!("invalid credential {SECRET_CANARY}"),
            "type": "invalid_request_error"
        }
    })]);
    server.push("/v1/chat/completions", MockResponse::sse(&body));
    let origin = test_origin(&server, "offline", "offline-model");
    let request = test_request(
        origin,
        vec![user_message("hi")],
        WireToolMode::CodeMode,
        None,
        4096,
    );
    let capabilities = test_capabilities(8192, ReasoningCapability::Unsupported);
    let events = run_stream(request, capabilities).await;
    assert_eq!(events.len(), 1, "a stream error event is terminal");
    let StreamEvent::Failed(error) = &events[0] else {
        panic!("expected a Failed event, got {events:?}");
    };
    assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
    assert!(
        !error.message.contains(SECRET_CANARY),
        "stream error message must redact the credential: {}",
        error.message
    );
    assert!(
        error.message.contains("[REDACTED]"),
        "stream error message must carry a redaction marker: {}",
        error.message
    );
}

#[tokio::test]
async fn http_error_is_normalized_with_retry_after() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let mut response = MockResponse::json(
        429,
        json!({"error": {"message": "slow down", "type": "rate_limit_error"}}),
    );
    response
        .headers
        .push(("Retry-After".to_owned(), "2".to_owned()));
    server.push("/v1/chat/completions", response);
    let origin = test_origin(&server, "offline", "offline-model");
    let request = test_request(
        origin,
        vec![user_message("hi")],
        WireToolMode::CodeMode,
        None,
        4096,
    );
    let capabilities = test_capabilities(8192, ReasoningCapability::Unsupported);
    let events = run_stream(request, capabilities).await;
    assert_eq!(events.len(), 1, "an HTTP error is terminal");
    let StreamEvent::Failed(error) = &events[0] else {
        panic!("expected a Failed event, got {events:?}");
    };
    assert_eq!(
        error.kind,
        ProviderErrorKind::RateLimit {
            retry_after: Some(Duration::from_secs(2))
        }
    );
    assert_eq!(error.status_code, Some(429));
}

#[tokio::test]
async fn unsupported_chat_parameter_appends_settings_guidance_without_fallback() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let mut response = MockResponse::json(
        400,
        json!({
            "error": {
                "message": format!("Unsupported parameter: stream_options for {SECRET_CANARY}"),
                "type": "invalid_request_error",
                "code": "unsupported_parameter"
            }
        }),
    );
    response
        .headers
        .push(("x-request-id".to_owned(), "req-chat-guidance".to_owned()));
    server.push("/v1/chat/completions", response);
    let origin = test_origin(&server, "offline", "offline-model");
    let request = test_request(
        origin,
        vec![user_message("hi")],
        WireToolMode::CodeMode,
        None,
        4096,
    );
    let capabilities = test_capabilities(8192, ReasoningCapability::Unsupported);
    let events = run_stream(request, capabilities).await;
    assert_eq!(events.len(), 1, "an HTTP error is terminal");
    let StreamEvent::Failed(error) = &events[0] else {
        panic!("expected a Failed event, got {events:?}");
    };
    assert_eq!(
        error.kind,
        ProviderErrorKind::InvalidRequest,
        "classification is preserved"
    );
    assert_eq!(error.status_code, Some(400), "HTTP status is preserved");
    assert_eq!(
        error.provider_request_id.as_deref(),
        Some("req-chat-guidance"),
        "provider request id is preserved"
    );
    assert!(
        error.message.contains("/chat/completions"),
        "guidance names the generation endpoint: {}",
        error.message
    );
    assert!(
        error.message.contains("`api` in Settings"),
        "guidance tells the user to switch api in Settings: {}",
        error.message
    );
    assert!(
        error.message.contains("`responses`"),
        "guidance names the alternative protocol: {}",
        error.message
    );
    assert!(
        !error.message.contains(SECRET_CANARY),
        "guidance and provider message must redact the credential: {}",
        error.message
    );
    assert_eq!(
        server.captured_requests().len(),
        1,
        "exactly one HTTP request is made; no protocol fallback"
    );
}

#[tokio::test]
async fn usage_in_finish_chunk_is_captured_before_completed() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let body = sse_with_done(&[json!({
        "id": "chatcmpl-fireworks",
        "object": "chat.completion.chunk",
        "choices": [{"index": 0, "delta": {"content": "hi"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 3, "completion_tokens": 1, "total_tokens": 4}
    })]);
    server.push("/v1/chat/completions", MockResponse::sse(&body));
    let origin = test_origin(&server, "offline", "offline-model");
    let request = test_request(
        origin,
        vec![user_message("hi")],
        WireToolMode::CodeMode,
        None,
        4096,
    );
    let capabilities = test_capabilities(8192, ReasoningCapability::Unsupported);
    let events = run_stream(request, capabilities).await;
    assert_eq!(
        events,
        vec![
            StreamEvent::TextDelta("hi".to_owned()),
            StreamEvent::Usage(UsageStats {
                input_tokens: 3,
                output_tokens: 1,
                reasoning_tokens: None,
                cached_input_tokens: None,
            }),
            StreamEvent::Completed {
                finish_reason: FinishReason::Stop,
                response_id: None,
            },
        ]
    );
}
#[test]
fn usage_parses_openai_details_and_flat_reasoning_tokens() {
    let usage = parse_usage(
        &json!({
            "prompt_tokens": 10,
            "completion_tokens": 4,
            "prompt_tokens_details": { "cached_tokens": 3 },
            "completion_tokens_details": { "reasoning_tokens": 2 }
        }),
        &[],
    )
    .unwrap();
    assert_eq!(
        usage,
        UsageStats {
            input_tokens: 10,
            output_tokens: 4,
            reasoning_tokens: Some(2),
            cached_input_tokens: Some(3),
        }
    );
    let usage = parse_usage(
        &json!({
            "prompt_tokens": 5,
            "completion_tokens": 1,
            "reasoning_tokens": 7
        }),
        &[],
    )
    .unwrap();
    assert_eq!(usage.reasoning_tokens, Some(7));
    assert_eq!(usage.cached_input_tokens, None);
    let usage = parse_usage(
        &json!({
            "prompt_tokens": u64::MAX,
            "completion_tokens": 1
        }),
        &[],
    )
    .unwrap();
    assert_eq!(usage.input_tokens, u64::MAX);
}

fn direct_origin() -> OriginIdentity {
    OriginIdentity {
        provider: ProviderId::try_new("test-provider".to_owned()).unwrap(),
        base_url: BaseUrl::parse("https://api.example.com/v1").unwrap(),
        model: ModelId::try_new("test-model".to_owned()).unwrap(),
        api: ApiProtocol::ChatCompletions,
        prompt_sha256: Sha256Digest::from_bytes(b"prompt"),
        sdk_sha256: Sha256Digest::from_bytes(b"sdk"),
    }
}

fn chat_event(value: &Value) -> SseEvent {
    SseEvent {
        name: None,
        data: value.to_string(),
    }
}

#[test]
fn accumulator_caps_combined_text_reasoning_and_tool_argument_buffers() {
    let origin = direct_origin();
    let secrets: [&str; 0] = [];

    let mut at_limit = ChatAccumulator::with_max_accumulated_bytes(origin.clone(), 8);
    let step = at_limit
            .handle_event(
                &chat_event(&json!({"choices":[{"index":0,"delta":{"content":"12345678"},"finish_reason":null}]})),
                &secrets,
            )
            .expect("text exactly at the cap is accepted");
    assert_eq!(
        step.events,
        vec![StreamEvent::TextDelta("12345678".to_owned())]
    );
    at_limit
        .handle_event(
            &chat_event(&json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]})),
            &secrets,
        )
        .expect("finish_reason event is accepted");
    let terminal = at_limit
        .finish_terminal(&secrets)
        .expect("accumulator at the cap completes");
    assert!(matches!(
        terminal.as_slice(),
        [StreamEvent::Completed {
            finish_reason: FinishReason::Stop,
            ..
        }]
    ));

    let mut over_text = ChatAccumulator::with_max_accumulated_bytes(origin.clone(), 8);
    over_text
            .handle_event(
                &chat_event(&json!({"choices":[{"index":0,"delta":{"content":"12345678"},"finish_reason":null}]})),
                &secrets,
            )
            .expect("text at the cap is accepted");
    let error = over_text
        .handle_event(
            &chat_event(
                &json!({"choices":[{"index":0,"delta":{"content":"9"},"finish_reason":null}]}),
            ),
            &secrets,
        )
        .expect_err("text one byte past the cap must fail");
    assert_eq!(
        error.kind,
        ProviderErrorKind::StreamInterrupted,
        "accumulator overflow is StreamInterrupted"
    );
    assert!(
        error.message.contains("8 byte accumulation limit"),
        "accumulator error names the limit: {}",
        error.message
    );

    let mut reasoning = ChatAccumulator::with_max_accumulated_bytes(origin.clone(), 8);
    reasoning
            .handle_event(
                &chat_event(&json!({"choices":[{"index":0,"delta":{"reasoning_content":"12345678"},"finish_reason":null}]})),
                &secrets,
            )
            .expect("reasoning at the cap is accepted");
    let error = reasoning
            .handle_event(
                &chat_event(&json!({"choices":[{"index":0,"delta":{"reasoning_content":"9"},"finish_reason":null}]})),
                &secrets,
            )
            .expect_err("reasoning one byte past the cap must fail");
    assert_eq!(error.kind, ProviderErrorKind::StreamInterrupted);

    let mut tool = ChatAccumulator::with_max_accumulated_bytes(origin.clone(), 8);
    tool.handle_event(
            &chat_event(&json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"run_code"}}]},"finish_reason":null}]})),
            &secrets,
        )
        .expect("tool name exactly at the cap is accepted");
    let error = tool
            .handle_event(
                &chat_event(&json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{"}}]},"finish_reason":null}]})),
                &secrets,
            )
            .expect_err("tool arguments past the cap must fail");
    assert_eq!(error.kind, ProviderErrorKind::StreamInterrupted);

    let mut combined = ChatAccumulator::with_max_accumulated_bytes(origin, 8);
    combined
        .handle_event(
            &chat_event(
                &json!({"choices":[{"index":0,"delta":{"content":"12345"},"finish_reason":null}]}),
            ),
            &secrets,
        )
        .expect("text within the cap is accepted");
    let error = combined
            .handle_event(
                &chat_event(&json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"run_code"}}]},"finish_reason":null}]})),
                &secrets,
            )
            .expect_err("combined text and tool buffers past the cap must fail");
    assert_eq!(error.kind, ProviderErrorKind::StreamInterrupted);
}

#[test]
fn default_accumulator_cap_is_64_mib_and_enforced_at_boundary() {
    assert_eq!(MAX_STREAM_ACCUMULATED_BYTES, 64 * 1024 * 1024);
    let secrets: [&str; 0] = [];
    let mut accumulator = ChatAccumulator::new(direct_origin());
    let chunk = "a".repeat(8 * 1024 * 1024);
    for _ in 0..8 {
        let event = chat_event(
            &json!({"choices":[{"index":0,"delta":{"content": chunk},"finish_reason":null}]}),
        );
        accumulator
            .handle_event(&event, &secrets)
            .expect("64 MiB of text stays at the cap");
    }
    let over =
        chat_event(&json!({"choices":[{"index":0,"delta":{"content":"x"},"finish_reason":null}]}));
    let error = accumulator
        .handle_event(&over, &secrets)
        .expect_err("one byte past 64 MiB must fail");
    assert_eq!(error.kind, ProviderErrorKind::StreamInterrupted);
    assert!(
        error.message.contains("67108864 byte accumulation limit"),
        "default cap error names 64 MiB: {}",
        error.message
    );
}

#[tokio::test]
async fn oversized_http_error_body_is_bounded_and_redacted() {
    let server = MockOpenAiServer::start(false).await.unwrap();
    let mut body = format!("provider error {SECRET_CANARY} ");
    body.push_str(&"x".repeat(error::MAX_HTTP_ERROR_BODY_BYTES));
    let response = MockResponse {
        status: 400,
        headers: Vec::new(),
        content_type: "text/plain".to_owned(),
        chunks: vec![body.into_bytes()],
        chunk_delay: Duration::ZERO,
    };
    server.push("/v1/chat/completions", response);
    let origin = test_origin(&server, "offline", "offline-model");
    let request = test_request(
        origin,
        vec![user_message("hi")],
        WireToolMode::CodeMode,
        None,
        4096,
    );
    let capabilities = test_capabilities(8192, ReasoningCapability::Unsupported);
    let events = run_stream(request, capabilities).await;
    let [StreamEvent::Failed(error)] = events.as_slice() else {
        panic!("expected one bounded Failed event");
    };
    assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
    assert_eq!(error.status_code, Some(400));
    assert!(
        !error.message.contains(SECRET_CANARY),
        "resolved secret must be redacted from the bounded error body"
    );
    assert!(
        error.message.contains("[REDACTED]"),
        "redaction marker must remain in the bounded error message"
    );
    assert!(
        error.message.len() <= error::MAX_HTTP_ERROR_BODY_BYTES + 64,
        "error message length {} must stay bounded by the 4 MiB body cap (redaction markers may expand)",
        error.message.len()
    );
}

#[test]
fn accumulator_bounds_tracked_tool_calls_and_identifier_strings() {
    let secrets: [&str; 0] = [];
    let origin = direct_origin();

    let mut calls = ChatAccumulator::new(origin.clone());
    for index in 0..MAX_TRACKED_TOOL_CALLS as u64 {
        calls
                .handle_event(
                    &chat_event(&json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":index}]},"finish_reason":null}]})),
                    &secrets,
                )
                .expect("indexes within the tracked tool call limit are accepted");
    }
    let error = calls
            .handle_event(
                &chat_event(&json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":MAX_TRACKED_TOOL_CALLS as u64}]},"finish_reason":null}]})),
                &secrets,
            )
            .expect_err("one more tracked tool call index must fail");
    assert_eq!(error.kind, ProviderErrorKind::StreamInterrupted);
    assert!(
        error.message.contains("2048 tracked tool call limit"),
        "call table error names the limit: {}",
        error.message
    );

    let mut long_id = ChatAccumulator::new(origin.clone());
    let long = "x".repeat(MAX_IDENTIFIER_BYTES + 1);
    let error = long_id
            .handle_event(
                &chat_event(&json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":long,"type":"function"}]},"finish_reason":null}]})),
                &secrets,
            )
            .expect_err("oversized tool call identifier must fail");
    assert_eq!(error.kind, ProviderErrorKind::Parse);

    let mut identifiers = ChatAccumulator::with_limits(origin, MAX_STREAM_ACCUMULATED_BYTES, 6);
    for index in 0..2u64 {
        identifiers
                .handle_event(
                    &chat_event(&json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":index,"id":format!("id{index}"),"type":"function"}]},"finish_reason":null}]})),
                    &secrets,
                )
                .expect("identifiers within the budget are accepted");
    }
    let error = identifiers
            .handle_event(
                &chat_event(&json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":2,"id":"id2","type":"function"}]},"finish_reason":null}]})),
                &secrets,
            )
            .expect_err("identifier bytes past the budget must fail");
    assert_eq!(error.kind, ProviderErrorKind::StreamInterrupted);
    assert!(
        error.message.contains("6 byte identifier limit"),
        "identifier budget error names the limit: {}",
        error.message
    );
}

#[tokio::test]
async fn code_mode_without_tool_calling_fails_pre_http() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let origin = test_origin(&server, "offline", "offline-model");
    let request = test_request(
        origin,
        vec![user_message("hi")],
        WireToolMode::CodeMode,
        None,
        4096,
    );
    let mut capabilities = test_capabilities(8192, ReasoningCapability::Unsupported);
    capabilities.tool_calling.value = false;
    let events = run_stream(request, capabilities).await;
    assert!(
        matches!(events.as_slice(), [StreamEvent::Failed(error)] if error.kind == ProviderErrorKind::CapabilityMismatch),
        "code mode without tool calling must fail CapabilityMismatch: {events:?}"
    );
    assert!(
        server.captured_requests().is_empty(),
        "pre-HTTP capability failure must not send a request"
    );
}
