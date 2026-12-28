//! Opt-in live provider smoke tests, explicitly ignored by default.
//!
//! These tests are never part of offline CI and must not be executed by default.
//! Run them only by hand with credentials in the environment:
//!
//! ```text
//! cargo test -p harutal-llm --test live_provider_smoke -- --ignored
//! ```
//!
//! Required environment variables: `HARUTAL_LIVE_BASE_URL`, `HARUTAL_LIVE_API_KEY`,
//! `HARUTAL_LIVE_MODEL`, and `HARUTAL_LIVE_API` (`responses` or `chat_completions`).
//! The API key is never printed, logged, or captured into fixtures.

#![expect(
    clippy::unwrap_used,
    reason = "live smoke test helpers treat panics as assertion failures"
)]

use std::num::NonZeroU64;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use harutal_core::SecretString;
use harutal_core::content::{OriginIdentity, ProviderItem, UserContentPart};
use harutal_core::error::ImageError;
use harutal_core::ids::{
    ApiProtocol, BaseUrl, ModelId, ProviderId, ReasoningLevel, ResponseId, SessionId, Sha256Digest,
};
use harutal_core::llm::{
    EventStream, FinishReason, GenerateRequest, HistoryItem, ModelCapabilities, ProviderError,
    ProviderErrorKind, ReasoningCapability, RequestProtocol, ResponsesRequestState, StreamEvent,
    UsageStats, WireToolMode,
};
use harutal_core::tools::{OuterRunCodeCall, RunCodeArgs};
use harutal_core::traits::{BlobReader, CancelToken, LlmClient as _};
use harutal_llm::{HttpLlmClient, ProviderResolver};
use secrecy::ExposeSecret as _;

struct LiveConfig {
    base_url: BaseUrl,
    api_key: SecretString,
    model: ModelId,
    api: ApiProtocol,
}

fn live_config() -> LiveConfig {
    let base_url = std::env::var("HARUTAL_LIVE_BASE_URL")
        .unwrap_or_else(|_| panic!("HARUTAL_LIVE_BASE_URL must be set for live smoke tests"));
    let base_url = BaseUrl::parse(&base_url)
        .unwrap_or_else(|_| panic!("HARUTAL_LIVE_BASE_URL must be a valid http(s) URL"));
    let api_key = std::env::var("HARUTAL_LIVE_API_KEY")
        .unwrap_or_else(|_| panic!("HARUTAL_LIVE_API_KEY must be set for live smoke tests"));
    let api_key = SecretString::from(api_key);
    let model = std::env::var("HARUTAL_LIVE_MODEL")
        .unwrap_or_else(|_| panic!("HARUTAL_LIVE_MODEL must be set for live smoke tests"));
    let model = ModelId::try_new(model)
        .unwrap_or_else(|_| panic!("HARUTAL_LIVE_MODEL must be a non-empty model id"));
    let api = std::env::var("HARUTAL_LIVE_API")
        .unwrap_or_else(|_| panic!("HARUTAL_LIVE_API must be set for live smoke tests"));
    let api = match api.as_str() {
        "responses" => ApiProtocol::Responses,
        "chat_completions" | "chat" => ApiProtocol::ChatCompletions,
        other => {
            panic!("HARUTAL_LIVE_API must be `responses` or `chat_completions`, got `{other}`")
        }
    };
    LiveConfig {
        base_url,
        api_key,
        model,
        api,
    }
}

struct LiveResolver {
    credential: SecretString,
    capabilities: ModelCapabilities,
    max_retries: u32,
}

impl ProviderResolver for LiveResolver {
    fn credential(&self, _provider: &ProviderId) -> Result<SecretString, ProviderError> {
        Ok(self.credential.clone())
    }

    fn capabilities(&self, _provider: &ProviderId, _model: &ModelId) -> ModelCapabilities {
        self.capabilities.clone()
    }

    fn max_retries(&self, _provider: &ProviderId) -> u32 {
        self.max_retries
    }
}

struct NoBlobs;

impl BlobReader for NoBlobs {
    fn read_blob(&self, _digest: &Sha256Digest) -> Result<Vec<u8>, ImageError> {
        Ok(Vec::new())
    }
}

fn live_capabilities() -> ModelCapabilities {
    let mut capabilities = ModelCapabilities::conservative_fallback();
    capabilities.tool_calling.value = true;
    capabilities.image_input.value = false;
    capabilities.reasoning.value = ReasoningCapability::supported(
        vec![
            reasoning_level("low"),
            reasoning_level("medium"),
            reasoning_level("high"),
        ],
        Some(reasoning_level("low")),
    )
    .unwrap();
    capabilities
}

fn live_origin(cfg: &LiveConfig) -> OriginIdentity {
    OriginIdentity {
        provider: ProviderId::try_new("live".to_owned()).unwrap(),
        base_url: cfg.base_url.clone(),
        model: cfg.model.clone(),
        api: cfg.api,
        prompt_sha256: Sha256Digest::from_bytes(b"live-smoke-prompt"),
        sdk_sha256: Sha256Digest::from_bytes(b"live-smoke-sdk"),
    }
}

fn live_client(cfg: &LiveConfig) -> HttpLlmClient {
    let resolver = LiveResolver {
        credential: cfg.api_key.clone(),
        capabilities: live_capabilities(),
        max_retries: 1,
    };
    HttpLlmClient::new(
        Arc::new(resolver),
        std::env::temp_dir().join("harutal-live-smoke-cache"),
    )
}

fn reasoning_level(raw: &str) -> ReasoningLevel {
    ReasoningLevel::try_new(raw.to_owned()).unwrap()
}

fn live_session_id() -> SessionId {
    SessionId::from_u128(0x0190_f3a0_7c1e_7b2a_9d55_2f7a_5f0b_6c11)
}

fn user_text(text: &str) -> HistoryItem {
    HistoryItem::User {
        content: vec![UserContentPart::Text {
            text: text.to_owned(),
        }],
    }
}

fn stateless_protocol(api: ApiProtocol) -> RequestProtocol {
    match api {
        ApiProtocol::ChatCompletions => RequestProtocol::ChatCompletions,
        ApiProtocol::Responses => RequestProtocol::Responses {
            state: ResponsesRequestState::Stateless,
        },
    }
}

fn stateful_protocol(previous_response_id: Option<ResponseId>) -> RequestProtocol {
    RequestProtocol::Responses {
        state: ResponsesRequestState::Stateful {
            previous_response_id,
        },
    }
}

fn live_request(
    cfg: &LiveConfig,
    protocol: RequestProtocol,
    history: Vec<HistoryItem>,
    reasoning: Option<ReasoningLevel>,
) -> GenerateRequest {
    GenerateRequest {
        origin: live_origin(cfg),
        protocol,
        system: "You are a concise Harutal live smoke-test assistant.".to_owned(),
        history,
        tool_mode: WireToolMode::CodeMode,
        reasoning,
        output_limit: NonZeroU64::new(512).unwrap(),
        prompt_cache_key: None,
        session_id: Some(live_session_id()),
    }
}

async fn collect_events(mut stream: Pin<Box<dyn EventStream + '_>>) -> Vec<StreamEvent> {
    let mut events = Vec::new();
    while let Some(event) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
        events.push(event);
    }
    events
}

fn assert_no_secret(events: &[StreamEvent], cfg: &LiveConfig) {
    let secret = cfg.api_key.expose_secret();
    assert!(
        !format!("{events:?}").contains(secret),
        "live events must never expose the resolved credential"
    );
}

fn usage_of(events: &[StreamEvent]) -> Option<UsageStats> {
    events.iter().find_map(|event| match event {
        StreamEvent::Usage(usage) => Some(*usage),
        _ => None,
    })
}

#[tokio::test]
#[ignore = "opt-in live provider smoke test; requires HARUTAL_LIVE_BASE_URL, HARUTAL_LIVE_API_KEY, HARUTAL_LIVE_MODEL, HARUTAL_LIVE_API"]
async fn live_streaming_text_and_run_code_tool_call() {
    let cfg = live_config();
    let client = live_client(&cfg);
    let blobs = NoBlobs;
    let protocol = stateless_protocol(cfg.api);

    let text_request = live_request(
        &cfg,
        protocol.clone(),
        vec![user_text("Reply with exactly the single word: hello")],
        None,
    );
    let text_events = collect_events(client.stream(text_request, &blobs, CancelToken::new())).await;
    assert_no_secret(&text_events, &cfg);
    assert!(
        text_events
            .iter()
            .all(|event| !matches!(event, StreamEvent::Failed(_))),
        "streaming text request failed: {text_events:?}"
    );
    let text: String = text_events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::TextDelta(delta) => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert!(!text.trim().is_empty(), "expected streamed assistant text");
    assert!(
        text_events
            .iter()
            .any(|event| matches!(event, StreamEvent::Completed { .. })),
        "text request must complete"
    );
    assert!(
        usage_of(&text_events).is_some(),
        "text request must report usage"
    );

    let tool_request = live_request(
        &cfg,
        protocol,
        vec![user_text(
            "You must call the run_code tool once with Python code `return 21 * 2`. Do not answer in text before the tool call.",
        )],
        None,
    );
    let tool_events = collect_events(client.stream(tool_request, &blobs, CancelToken::new())).await;
    assert_no_secret(&tool_events, &cfg);
    assert!(
        tool_events
            .iter()
            .all(|event| !matches!(event, StreamEvent::Failed(_))),
        "run_code request failed: {tool_events:?}"
    );
    let calls: Vec<&RunCodeArgs> = tool_events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::ToolCallDone { args, .. } => Some(args),
            _ => None,
        })
        .collect();
    assert!(
        !calls.is_empty(),
        "expected at least one run_code ToolCallDone: {tool_events:?}"
    );
    assert!(
        calls.iter().all(|args| !args.code.trim().is_empty()),
        "run_code arguments must carry non-empty code"
    );
    assert!(
        tool_events.iter().any(|event| matches!(
            event,
            StreamEvent::Completed {
                finish_reason: FinishReason::ToolCalls,
                ..
            }
        )),
        "tool request must complete with tool_calls: {tool_events:?}"
    );
}

#[tokio::test]
#[ignore = "opt-in live provider smoke test; requires HARUTAL_LIVE_BASE_URL, HARUTAL_LIVE_API_KEY, HARUTAL_LIVE_MODEL, HARUTAL_LIVE_API"]
async fn live_reasoning_or_opaque_replay_across_two_steps() {
    let cfg = live_config();
    let client = live_client(&cfg);
    let blobs = NoBlobs;
    let protocol = stateless_protocol(cfg.api);
    let initial_prompt =
        "Call the run_code tool with Python code `return 6 * 7`. Think briefly before calling it.";
    let first_request = live_request(
        &cfg,
        protocol.clone(),
        vec![user_text(initial_prompt)],
        Some(reasoning_level("low")),
    );
    let first_events =
        collect_events(client.stream(first_request, &blobs, CancelToken::new())).await;
    assert_no_secret(&first_events, &cfg);
    assert!(
        first_events
            .iter()
            .all(|event| !matches!(event, StreamEvent::Failed(_))),
        "first reasoning step failed: {first_events:?}"
    );
    let (tool_call_id, args) = first_events
        .iter()
        .find_map(|event| match event {
            StreamEvent::ToolCallDone { id, args } => Some((id.clone(), args.clone())),
            _ => None,
        })
        .expect("first step must return a run_code tool call");
    let opaque: Vec<ProviderItem> = first_events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::ItemDone(item) => Some(item.clone()),
            _ => None,
        })
        .collect();
    let has_reasoning_carrier = opaque.iter().any(|item| match cfg.api {
        ApiProtocol::ChatCompletions => ["reasoning_content", "reasoning", "reasoning_text"]
            .iter()
            .any(|field| {
                item.payload
                    .as_value()
                    .get(field)
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|text| !text.is_empty())
            }),
        ApiProtocol::Responses => {
            let value = item.payload.as_value();
            value.get("type").and_then(serde_json::Value::as_str) == Some("reasoning")
                && (value
                    .get("encrypted_content")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|text| !text.is_empty())
                    || value
                        .get("summary")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|parts| !parts.is_empty())
                    || value
                        .get("content")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|parts| !parts.is_empty()))
        }
    });
    assert!(
        has_reasoning_carrier,
        "first step must emit a replayable reasoning carrier: {first_events:?}"
    );
    let history = vec![
        user_text(initial_prompt),
        HistoryItem::Assistant {
            content: Vec::new(),
            provider_items: opaque,
            tool_calls: vec![OuterRunCodeCall {
                call_id: tool_call_id.clone(),
                args,
            }],
        },
        HistoryItem::ToolResult {
            call_id: tool_call_id,
            content: "42\n[block 0]".to_owned(),
            suffix_notices: Vec::new(),
        },
        user_text("State the numeric result in one short sentence."),
    ];
    let second_request = live_request(&cfg, protocol, history, Some(reasoning_level("low")));
    let second_events =
        collect_events(client.stream(second_request, &blobs, CancelToken::new())).await;
    assert_no_secret(&second_events, &cfg);
    assert!(
        second_events
            .iter()
            .all(|event| !matches!(event, StreamEvent::Failed(_))),
        "second replay step failed: {second_events:?}"
    );
    assert!(
        second_events
            .iter()
            .any(|event| matches!(event, StreamEvent::Completed { .. })),
        "second replay step must complete"
    );
    assert!(
        usage_of(&second_events).is_some(),
        "second replay step must report usage"
    );
}

#[tokio::test]
#[ignore = "opt-in live provider smoke test; requires HARUTAL_LIVE_BASE_URL, HARUTAL_LIVE_API_KEY, HARUTAL_LIVE_MODEL, HARUTAL_LIVE_API"]
async fn live_stateful_responses_continuation_and_reset() {
    let cfg = live_config();
    if cfg.api != ApiProtocol::Responses {
        return;
    }
    let client = live_client(&cfg);
    let blobs = NoBlobs;

    let first_request = live_request(
        &cfg,
        stateful_protocol(None),
        vec![user_text("Reply with the single word: alpha")],
        None,
    );
    let first_events =
        collect_events(client.stream(first_request, &blobs, CancelToken::new())).await;
    assert_no_secret(&first_events, &cfg);
    if matches!(
        first_events.last(),
        Some(StreamEvent::Failed(error)) if error.kind == ProviderErrorKind::StatefulUnsupported
    ) {
        // Gateways such as OpenCode inference explicitly reject stored responses; Harutal's
        // `response_state = "autodetect"` falls back to stateless for them.
        return;
    }
    assert!(
        first_events
            .iter()
            .all(|event| !matches!(event, StreamEvent::Failed(_))),
        "first stateful request failed: {first_events:?}"
    );
    let first_id = first_events
        .iter()
        .find_map(|event| match event {
            StreamEvent::Completed {
                response_id: Some(id),
                ..
            } => Some(id.clone()),
            _ => None,
        })
        .expect("stateful response.completed must return a response id");

    let second_request = live_request(
        &cfg,
        stateful_protocol(Some(first_id.clone())),
        vec![user_text("Reply with the single word: beta")],
        None,
    );
    let second_events =
        collect_events(client.stream(second_request, &blobs, CancelToken::new())).await;
    assert_no_secret(&second_events, &cfg);
    assert!(
        second_events
            .iter()
            .all(|event| !matches!(event, StreamEvent::Failed(_))),
        "stateful continuation failed: {second_events:?}"
    );
    let second_id = second_events
        .iter()
        .find_map(|event| match event {
            StreamEvent::Completed {
                response_id: Some(id),
                ..
            } => Some(id.clone()),
            _ => None,
        })
        .expect("stateful continuation must return a response id");
    assert_ne!(
        second_id, first_id,
        "stateful continuation must return a new response id"
    );

    let reset_request = live_request(
        &cfg,
        stateful_protocol(None),
        vec![user_text("Reply with the single word: gamma")],
        None,
    );
    let reset_events =
        collect_events(client.stream(reset_request, &blobs, CancelToken::new())).await;
    assert_no_secret(&reset_events, &cfg);
    assert!(
        reset_events
            .iter()
            .all(|event| !matches!(event, StreamEvent::Failed(_))),
        "stateful reset failed: {reset_events:?}"
    );
    assert!(
        reset_events.iter().any(|event| matches!(
            event,
            StreamEvent::Completed {
                response_id: Some(_),
                ..
            }
        )),
        "stateful reset must complete with a response id: {reset_events:?}"
    );
}

#[tokio::test]
#[ignore = "opt-in live provider smoke test; requires HARUTAL_LIVE_BASE_URL, HARUTAL_LIVE_API_KEY, HARUTAL_LIVE_MODEL, HARUTAL_LIVE_API"]
async fn live_exact_usage_and_cached_fields() {
    let cfg = live_config();
    let client = live_client(&cfg);
    let blobs = NoBlobs;
    let protocol = stateless_protocol(cfg.api);
    let prompt =
        "Repeat this sentence exactly: Harutal records exact provider-reported token usage.";
    for attempt in 0..2 {
        let request = live_request(&cfg, protocol.clone(), vec![user_text(prompt)], None);
        let events = collect_events(client.stream(request, &blobs, CancelToken::new())).await;
        assert_no_secret(&events, &cfg);
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, StreamEvent::Failed(_))),
            "usage attempt {attempt} failed: {events:?}"
        );
        let usage = usage_of(&events).expect("provider must report usage");
        assert!(
            usage.input_tokens > 0,
            "input_tokens must be exact and positive"
        );
        assert!(
            usage.output_tokens > 0,
            "output_tokens must be exact and positive"
        );
        if let Some(cached) = usage.cached_input_tokens {
            assert!(
                cached <= usage.input_tokens,
                "cached_input_tokens must not exceed input_tokens"
            );
        }
        if let Some(reasoning) = usage.reasoning_tokens {
            assert!(
                reasoning <= usage.output_tokens,
                "reasoning_tokens must not exceed output_tokens"
            );
        }
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::Completed { .. })),
            "usage attempt {attempt} must complete"
        );
    }
}

#[tokio::test]
#[ignore = "opt-in live provider smoke test; requires HARUTAL_LIVE_BASE_URL, HARUTAL_LIVE_API_KEY, HARUTAL_LIVE_MODEL, HARUTAL_LIVE_API"]
async fn live_cancellation_and_error_shapes() {
    let cfg = live_config();
    let client = live_client(&cfg);
    let blobs = NoBlobs;
    let protocol = stateless_protocol(cfg.api);

    let cancel = CancelToken::new();
    let request = live_request(
        &cfg,
        protocol.clone(),
        vec![user_text(
            "Write a 200-word explanation of Rust ownership. Do not call any tool.",
        )],
        None,
    );
    let mut stream = client.stream(request, &blobs, cancel.clone());
    let mut events = Vec::new();
    let mut requested_cancel = false;
    let () = tokio::time::timeout(Duration::from_secs(60), async {
        while let Some(event) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
            let provisional = matches!(
                event,
                StreamEvent::TextDelta(_) | StreamEvent::ReasoningDelta(_)
            );
            events.push(event);
            if provisional {
                cancel.cancel();
                requested_cancel = true;
            }
        }
    })
    .await
    .expect("cancelled live stream must finish promptly");
    assert_no_secret(&events, &cfg);
    if requested_cancel {
        assert!(
            matches!(events.last(), Some(StreamEvent::Failed(error)) if error.kind == ProviderErrorKind::Cancelled),
            "cancellation must end with a cancelled failure: {events:?}"
        );
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, StreamEvent::Completed { .. })),
            "cancelled stream must not complete"
        );
    }

    let mut invalid_origin = live_origin(&cfg);
    invalid_origin.model =
        ModelId::try_new(format!("{}-harutal-invalid-model", cfg.model.as_ref())).unwrap();
    let invalid_request = GenerateRequest {
        origin: invalid_origin,
        protocol: protocol.clone(),
        system: "You are a concise Harutal live smoke-test assistant.".to_owned(),
        history: vec![user_text("hello")],
        tool_mode: WireToolMode::CodeMode,
        reasoning: None,
        output_limit: NonZeroU64::new(64).unwrap(),
        prompt_cache_key: None,
        session_id: Some(live_session_id()),
    };
    let invalid_events =
        collect_events(client.stream(invalid_request, &blobs, CancelToken::new())).await;
    assert_no_secret(&invalid_events, &cfg);
    assert_eq!(
        invalid_events.len(),
        1,
        "invalid request yields one terminal failure: {invalid_events:?}"
    );
    match &invalid_events[0] {
        StreamEvent::Failed(error) => {
            assert!(
                matches!(
                    &error.kind,
                    ProviderErrorKind::InvalidRequest | ProviderErrorKind::NotFound
                ),
                "invalid model must map to invalid_request or not_found, got {:?}",
                error.kind
            );
            assert!(
                error
                    .status_code
                    .is_some_and(|status| (400..500).contains(&status)),
                "invalid request must carry a 4xx status: {:?}",
                error.status_code
            );
            assert!(
                !error.message.is_empty(),
                "invalid request must carry a redacted message"
            );
        }
        other => panic!("expected failed event, got {other:?}"),
    }

    if std::env::var("HARUTAL_LIVE_CONTEXT_OVERFLOW").is_ok_and(|value| value == "1") {
        let big = "harutal context overflow probe ".repeat(200_000);
        let overflow_request = live_request(&cfg, protocol, vec![user_text(&big)], None);
        let overflow_events =
            collect_events(client.stream(overflow_request, &blobs, CancelToken::new())).await;
        assert_no_secret(&overflow_events, &cfg);
        assert!(
            overflow_events.iter().any(|event| matches!(
                event,
                StreamEvent::Failed(error) if matches!(
                    &error.kind,
                    ProviderErrorKind::ContextOverflow | ProviderErrorKind::InvalidRequest
                )
            )),
            "oversized request must surface a typed error: {overflow_events:?}"
        );
    }
}
