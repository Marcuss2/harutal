//! Unit tests for `discovery`.

use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use harutal_core::SecretString;
use harutal_core::compaction::CompactionWarning;
use harutal_core::ids::{ApiProtocol, BaseUrl, ModelId, ProviderId};
use harutal_core::llm::{
    DiscoveredModel, ModelDiscoveryRequest, Provenance, ProviderErrorKind, ReasoningCapability,
};
use harutal_core::traits::CancelToken;
use serde_json::json;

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
            "harutal-llm-discovery-{}-{}-{label}",
            std::process::id(),
            id
        ));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.path) {
            tracing::warn!(%error, "failed to remove discovery test temp directory");
        }
    }
}

fn request_for(server: &MockOpenAiServer) -> ModelDiscoveryRequest {
    ModelDiscoveryRequest {
        provider: ProviderId::try_new("mock".to_owned()).unwrap(),
        base_url: BaseUrl::parse(&server.base_url()).unwrap(),
        api: ApiProtocol::Responses,
    }
}

fn secret() -> SecretString {
    SecretString::from("discovery-secret-canary".to_owned())
}

#[test]
fn parses_standard_models_list_and_skips_malformed_entries() {
    let body = json!({
        "object": "list",
        "data": [
            {
                "id": "model-a",
                "context_length": 2_000_000,
                "max_output_tokens": 64_000,
                "supports_tools": true,
                "supports_images": true,
                "reasoning": {
                    "supported": true,
                    "levels": ["low", "high", "low"],
                    "default": "high"
                },
                "owned_by": "mock",
                "unknown": {"nested": 1}
            },
            {"id": "model-b"},
            {"no_id": true},
            "junk",
            {"id": "  "}
        ]
    });
    let models = parse_models_response(body.to_string().as_bytes(), MAX_DISCOVERED_MODELS).unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id.as_ref(), "model-a");
    assert_eq!(models[0].context_window.unwrap().get(), 2_000_000);
    assert_eq!(models[0].max_output_tokens.unwrap().get(), 64_000);
    assert_eq!(models[0].tool_calling, Some(true));
    assert_eq!(models[0].image_input, Some(true));
    match models[0].reasoning.as_ref().unwrap() {
        ReasoningCapability::Supported { levels, default } => {
            assert_eq!(levels.len(), 2);
            assert_eq!(levels[0].as_ref(), "low");
            assert_eq!(levels[1].as_ref(), "high");
            assert_eq!(default.as_ref().map(AsRef::as_ref), Some("high"));
        }
        ReasoningCapability::Unsupported => panic!("expected supported reasoning"),
    }
    assert_eq!(models[1].id.as_ref(), "model-b");
    assert!(models[1].context_window.is_none());
    assert!(models[1].reasoning.is_none());
}

#[test]
fn parses_tolerant_gateway_shapes_and_capability_aliases() {
    let body = json!({
        "models": {
            "gw-model": {
                "capabilities": {
                    "context_window": "1000000",
                    "max_output_tokens": 32000,
                    "tool_calling": true
                },
                "modalities": {"input": ["text", "image"]}
            }
        }
    });
    let models = parse_models_response(body.to_string().as_bytes(), MAX_DISCOVERED_MODELS).unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id.as_ref(), "gw-model");
    assert_eq!(models[0].context_window.unwrap().get(), 1_000_000);
    assert_eq!(models[0].max_output_tokens.unwrap().get(), 32_000);
    assert_eq!(models[0].tool_calling, Some(true));
    assert_eq!(models[0].image_input, Some(true));

    let array_body = json!({
        "models": [{
            "id": "array-model",
            "reasoning_levels": ["medium", "high"],
            "default_reasoning_level": "medium",
            "vision": false
        }]
    });
    let models =
        parse_models_response(array_body.to_string().as_bytes(), MAX_DISCOVERED_MODELS).unwrap();
    assert_eq!(models[0].id.as_ref(), "array-model");
    assert_eq!(models[0].image_input, Some(false));
    match models[0].reasoning.as_ref().unwrap() {
        ReasoningCapability::Supported { levels, default } => {
            assert_eq!(levels.len(), 2);
            assert_eq!(default.as_ref().unwrap().as_ref(), "medium");
        }
        ReasoningCapability::Unsupported => panic!("expected supported reasoning"),
    }
}

#[test]
fn modality_mime_types_imply_image_input() {
    let body = json!({
        "object": "list",
        "data": [
            {
                "id": "hy4-flash",
                "modalities": {
                    "input": ["text", "image/jpeg", "image/png", "image/gif", "image/webp"],
                    "output": ["text"]
                }
            },
            {
                "id": "text-only",
                "modalities": {"input": ["text"], "output": ["text"]}
            }
        ]
    });
    let models = parse_models_response(body.to_string().as_bytes(), MAX_DISCOVERED_MODELS).unwrap();
    assert_eq!(models[0].id.as_ref(), "hy4-flash");
    assert_eq!(models[0].image_input, Some(true));
    assert_eq!(models[1].image_input, Some(false));
}

#[test]
fn reasoning_replay_is_parsed_only_from_explicit_response_fields() {
    let body = json!({
        "data": [
            {"id": "deepseek-reasoner"},
            {"id": "explicit", "reasoning_replay": true},
            {"id": "requires", "requires_reasoning_replay": true},
            {"id": "content-required", "reasoning_content_required": true},
            {
                "id": "capability-alias",
                "capabilities": {"reasoning_content_required": true}
            },
            {
                "id": "nested-reasoning",
                "reasoning": {
                    "supported": true,
                    "levels": ["high"],
                    "requires_reasoning_replay": true
                }
            },
            {"id": "explicit-false", "reasoning_replay": false},
            {"id": "string-not-bool", "reasoning_replay": "true"},
            {"id": "signature", "reasoning_replay": "tool_call_signature"},
            {"id": "none", "reasoning_replay": "none"}
        ]
    });
    let models = parse_models_response(body.to_string().as_bytes(), MAX_DISCOVERED_MODELS).unwrap();
    let by_id = |id: &str| {
        models
            .iter()
            .find(|model| model.id.as_ref() == id)
            .unwrap_or_else(|| panic!("missing model {id}"))
    };
    assert_eq!(
        by_id("deepseek-reasoner").reasoning_replay,
        None,
        "model names must never imply reasoning_replay"
    );
    assert_eq!(
        by_id("explicit").reasoning_replay,
        Some(harutal_core::llm::ReasoningReplayRequirement::ReasoningContent)
    );
    assert_eq!(
        by_id("requires").reasoning_replay,
        Some(harutal_core::llm::ReasoningReplayRequirement::ReasoningContent)
    );
    assert_eq!(
        by_id("content-required").reasoning_replay,
        Some(harutal_core::llm::ReasoningReplayRequirement::ReasoningContent)
    );
    assert_eq!(
        by_id("capability-alias").reasoning_replay,
        Some(harutal_core::llm::ReasoningReplayRequirement::ReasoningContent)
    );
    assert_eq!(
        by_id("nested-reasoning").reasoning_replay,
        Some(harutal_core::llm::ReasoningReplayRequirement::ReasoningContent)
    );
    assert_eq!(
        by_id("explicit-false").reasoning_replay,
        Some(harutal_core::llm::ReasoningReplayRequirement::None)
    );
    assert_eq!(by_id("string-not-bool").reasoning_replay, None);
    assert_eq!(
        by_id("signature").reasoning_replay,
        Some(harutal_core::llm::ReasoningReplayRequirement::ToolCallSignature)
    );
    assert_eq!(
        by_id("none").reasoning_replay,
        Some(harutal_core::llm::ReasoningReplayRequirement::None)
    );
}

#[test]
fn rejects_malformed_or_listless_models_responses() {
    let error = parse_models_response(b"not json", MAX_DISCOVERED_MODELS).unwrap_err();
    assert_eq!(error.kind, ProviderErrorKind::Parse);
    let error = parse_models_response(br#"{"object":"list"}"#, MAX_DISCOVERED_MODELS).unwrap_err();
    assert_eq!(error.kind, ProviderErrorKind::Parse);
    let error = parse_models_response(br#"{"data":"nope"}"#, MAX_DISCOVERED_MODELS).unwrap_err();
    assert_eq!(error.kind, ProviderErrorKind::Parse);
}

#[test]
fn caps_retained_models_at_five_thousand() {
    let data: Vec<Value> = (0..5_001)
        .map(|index| json!({"id": format!("model-{index}")}))
        .collect();
    let body = json!({"data": data}).to_string();
    let models = parse_models_response(body.as_bytes(), MAX_DISCOVERED_MODELS).unwrap();
    assert_eq!(models.len(), 5_000);
    assert_eq!(models[0].id.as_ref(), "model-0");
    assert_eq!(models[4_999].id.as_ref(), "model-4999");
}

#[test]
fn parse_models_page_reports_cursor_only_for_explicit_has_more() {
    let page = parse_models_page(
        br#"{"object":"list","data":[{"id":"m1"},{"id":"m2"}],"has_more":false,"last_id":"m2"}"#,
        MAX_DISCOVERED_MODELS,
    )
    .unwrap();
    assert_eq!(page.models.len(), 2);
    assert_eq!(page.next_cursor, None);

    let page = parse_models_page(
        br#"{"object":"list","data":[{"id":"m1"},{"id":"m2"}],"has_more":true,"last_id":"m2"}"#,
        MAX_DISCOVERED_MODELS,
    )
    .unwrap();
    assert_eq!(page.next_cursor.as_deref(), Some("m2"));

    let page = parse_models_page(
        br#"{"data":[{"id":"m1"},{"id":"m2"}],"has_more":true}"#,
        MAX_DISCOVERED_MODELS,
    )
    .unwrap();
    assert_eq!(
        page.next_cursor.as_deref(),
        Some("m2"),
        "missing last_id falls back to the last parsed model id"
    );

    let page = parse_models_page(br#"{"data":[],"has_more":true}"#, MAX_DISCOVERED_MODELS).unwrap();
    assert_eq!(page.next_cursor, None, "an empty page has no next cursor");
}

#[tokio::test]
async fn discovery_follows_has_more_pagination_with_after_cursor() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    server.push(
        "/v1/models",
        MockResponse::json(
            200,
            json!({
                "object": "list",
                "data": [{"id": "model-a"}, {"id": "model-b"}],
                "first_id": "model-a",
                "last_id": "model-b",
                "has_more": true
            }),
        ),
    );
    server.push(
        "/v1/models?after=model-b",
        MockResponse::json(
            200,
            json!({
                "object": "list",
                "data": [{"id": "model-c", "context_length": 1000000}],
                "first_id": "model-c",
                "last_id": "model-c",
                "has_more": false
            }),
        ),
    );
    let temp = TempDir::new("pagination");
    let discovery = ModelDiscovery::new(temp.path());
    let request = request_for(&server);
    let models = discovery
        .fetch(&request, &secret(), CancelToken::new())
        .await
        .unwrap();
    let ids: Vec<&str> = models.iter().map(|model| model.id.as_ref()).collect();
    assert_eq!(ids, ["model-a", "model-b", "model-c"]);
    let captured = server.captured_requests();
    assert_eq!(captured.len(), 2);
    assert_eq!(captured[0].path, "/v1/models");
    assert_eq!(captured[1].path, "/v1/models?after=model-b");
    assert_eq!(
        discovery.cached(&request).unwrap(),
        models,
        "all followed pages are cached together"
    );
}

#[tokio::test]
async fn discovery_stops_when_a_provider_repeats_the_pagination_cursor() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let repeated = || {
        MockResponse::json(
            200,
            json!({
                "object": "list",
                "data": [{"id": "model-a"}],
                "last_id": "model-a",
                "has_more": true
            }),
        )
    };
    server.push("/v1/models", repeated());
    server.push("/v1/models?after=model-a", repeated());
    let temp = TempDir::new("repeat-cursor");
    let discovery = ModelDiscovery::new(temp.path());
    let models = discovery
        .fetch(&request_for(&server), &secret(), CancelToken::new())
        .await
        .unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id.as_ref(), "model-a");
    assert_eq!(
        server.captured_requests().len(),
        2,
        "a repeated cursor stops pagination instead of looping"
    );
}

#[tokio::test]
async fn discovery_page_budget_is_shared_across_pages() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    server.push(
        "/v1/models",
        MockResponse::json(
            200,
            json!({
                "data": [{"id": "model-a"}],
                "last_id": "model-a",
                "has_more": true
            }),
        ),
    );
    let padding = "x".repeat(MAX_DISCOVERY_BODY_BYTES);
    server.push(
        "/v1/models?after=model-a",
        MockResponse::json(200, json!({"data": [], "padding": padding})),
    );
    let temp = TempDir::new("page-budget");
    let discovery = ModelDiscovery::new(temp.path());
    let error = discovery
        .fetch(&request_for(&server), &secret(), CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.kind, ProviderErrorKind::Parse);
    assert!(error.message.contains("cap") || error.message.contains('4'));
}

#[tokio::test]
async fn discovery_gets_models_with_bearer_and_caches_without_secret() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    server.push(
        "/v1/models",
        MockResponse::json(
            200,
            json!({"object": "list", "data": [{"id": "cached-model", "context_length": 1000000}]}),
        ),
    );
    let temp = TempDir::new("cache");
    let discovery = ModelDiscovery::new(temp.path());
    let request = request_for(&server);
    let credential = secret();
    let models = discovery
        .fetch(&request, &credential, CancelToken::new())
        .await
        .unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id.as_ref(), "cached-model");
    let captured = server.captured_requests();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].path, "/v1/models");
    assert!(captured[0].body.is_empty());
    assert_eq!(
        captured[0].headers.get("authorization").map(String::as_str),
        Some("[REDACTED]")
    );
    assert!(discovery.cache_file().exists());
    let cache_text = fs::read_to_string(discovery.cache_file()).unwrap();
    assert!(
        !cache_text.contains("discovery-secret-canary"),
        "cache must never contain credentials"
    );
    let cached = discovery.cached(&request).unwrap();
    assert_eq!(cached, models);
    let other_base = ModelDiscoveryRequest {
        provider: request.provider.clone(),
        base_url: BaseUrl::parse("http://127.0.0.1:9/v1").unwrap(),
        api: ApiProtocol::Responses,
    };
    assert!(discovery.cached(&other_base).is_none());
    let other_api = ModelDiscoveryRequest {
        provider: request.provider.clone(),
        base_url: request.base_url.clone(),
        api: ApiProtocol::ChatCompletions,
    };
    assert!(discovery.cached(&other_api).is_none());
}

#[tokio::test]
async fn cache_ignores_corrupt_files_and_skips_malformed_entries() {
    let temp = TempDir::new("corrupt");
    let discovery = ModelDiscovery::new(temp.path());
    let request = ModelDiscoveryRequest {
        provider: ProviderId::try_new("mock".to_owned()).unwrap(),
        base_url: BaseUrl::parse("http://127.0.0.1:9/v1").unwrap(),
        api: ApiProtocol::Responses,
    };
    fs::write(discovery.cache_file(), "not json").unwrap();
    assert!(discovery.cached(&request).is_none());
    let document = json!({
        "version": 1,
        "providers": {
            "mock": {
                "base_url": "http://127.0.0.1:9/v1",
                "api": "responses",
                "models": [
                    {"id": "ok"},
                    {"id": ""},
                    "junk",
                    {"id": "also-ok", "unknown": true}
                ]
            }
        }
    });
    fs::write(discovery.cache_file(), document.to_string()).unwrap();
    let cached = discovery.cached(&request).unwrap();
    assert_eq!(cached.len(), 2);
    assert_eq!(cached[0].id.as_ref(), "ok");
    assert_eq!(cached[1].id.as_ref(), "also-ok");
}

#[tokio::test]
async fn oversized_cache_file_degrades_to_none_without_parsing() {
    let temp = TempDir::new("oversized-cache");
    let discovery = ModelDiscovery::new(temp.path());
    let request = ModelDiscoveryRequest {
        provider: ProviderId::try_new("mock".to_owned()).unwrap(),
        base_url: BaseUrl::parse("http://127.0.0.1:9/v1").unwrap(),
        api: ApiProtocol::Responses,
    };
    // Valid JSON cache document whose padding pushes it past the 4 MiB cap; without a
    // bounded read this would parse and return the cached model.
    let mut document = String::from(
        r#"{"version":1,"providers":{"mock":{"base_url":"http://127.0.0.1:9/v1","api":"responses","models":[{"id":"oversized"}]}}}"#,
    );
    document.push_str(&" ".repeat(MAX_DISCOVERY_BODY_BYTES));
    assert!(document.len() > MAX_DISCOVERY_BODY_BYTES);
    fs::write(discovery.cache_file(), &document).unwrap();
    assert!(
        discovery.cached(&request).is_none(),
        "an oversized cache file must degrade to no cached models"
    );
    assert!(read_cached_providers(&discovery.cache_file()).is_none());
}

#[tokio::test]
async fn discovery_rejects_responses_over_four_mib() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let padding = "x".repeat(MAX_DISCOVERY_BODY_BYTES + 1);
    server.push(
        "/v1/models",
        MockResponse::json(200, json!({"data": [], "padding": padding})),
    );
    let temp = TempDir::new("oversize");
    let discovery = ModelDiscovery::new(temp.path());
    let error = discovery
        .fetch(&request_for(&server), &secret(), CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.kind, ProviderErrorKind::Parse);
    assert!(error.message.contains("cap") || error.message.contains('4'));
}

#[tokio::test]
async fn discovery_times_out_after_configured_timeout() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let mut response = MockResponse::json(200, json!({"data": [{"id": "slow"}]}));
    response.chunk_delay = Duration::from_millis(250);
    server.push("/v1/models", response);
    let temp = TempDir::new("timeout");
    let discovery = ModelDiscovery::new(temp.path()).with_timeout(Duration::from_millis(40));
    let started = std::time::Instant::now();
    let error = discovery
        .fetch(&request_for(&server), &secret(), CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.kind, ProviderErrorKind::Timeout);
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "timeout must fire promptly"
    );
}

#[tokio::test]
async fn discovery_cancel_stops_promptly_and_pre_cancel_makes_no_request() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let mut response = MockResponse::json(200, json!({"data": [{"id": "slow"}]}));
    response.chunk_delay = Duration::from_millis(500);
    server.push("/v1/models", response);
    let temp = TempDir::new("cancel");
    let discovery = ModelDiscovery::new(temp.path());
    let request = request_for(&server);

    let pre_cancelled = CancelToken::new();
    pre_cancelled.cancel();
    let error = discovery
        .fetch(&request, &secret(), pre_cancelled)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ProviderErrorKind::Cancelled);
    assert!(
        server.captured_requests().is_empty(),
        "pre-cancelled discovery must not contact the provider"
    );

    let cancel = CancelToken::new();
    let task_cancel = cancel.clone();
    let task_discovery = discovery.clone();
    let task_request = request.clone();
    let discovery_task =
        tokio::spawn(async move { task_discovery.fetch(&task_request, &secret(), cancel).await });
    tokio::time::sleep(Duration::from_millis(30)).await;
    task_cancel.cancel();
    let result = tokio::time::timeout(Duration::from_millis(500), discovery_task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.unwrap_err().kind, ProviderErrorKind::Cancelled);
}

#[tokio::test]
async fn discovery_redacts_secret_and_normalizes_http_errors() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    let canary = "discovery-secret-canary";
    server.push(
            "/v1/models",
            MockResponse::json(
                401,
                json!({"error": {"type": "authentication_error", "message": format!("bad key {canary}")}}),
            ),
        );
    server.push(
        "/v1/models",
        MockResponse::json(
            404,
            json!({"error": {"type": "not_found", "message": "missing"}}),
        ),
    );
    let mut rate_limit = MockResponse::json(
        429,
        json!({"error": {"type": "rate_limit", "message": "slow down"}}),
    );
    rate_limit
        .headers
        .push(("Retry-After".to_owned(), "7".to_owned()));
    server.push("/v1/models", rate_limit);
    server.push(
        "/v1/models",
        MockResponse::json(
            500,
            json!({"error": {"type": "server_error", "message": format!("boom {canary}")}}),
        ),
    );
    let temp = TempDir::new("errors");
    let discovery = ModelDiscovery::new(temp.path());
    let request = request_for(&server);
    let credential = secret();

    let auth = discovery
        .fetch(&request, &credential, CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(auth.kind, ProviderErrorKind::Auth);
    assert!(
        !auth.message.contains(canary),
        "error message must redact the credential"
    );
    assert!(!format!("{auth:?}").contains(canary));
    let not_found = discovery
        .fetch(&request, &credential, CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(not_found.kind, ProviderErrorKind::NotFound);
    let rate_limit = discovery
        .fetch(&request, &credential, CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(
        rate_limit.kind,
        ProviderErrorKind::RateLimit {
            retry_after: Some(Duration::from_secs(7))
        }
    );
    let server_error = discovery
        .fetch(&request, &credential, CancelToken::new())
        .await
        .unwrap_err();
    assert_eq!(server_error.kind, ProviderErrorKind::Server);
    assert!(!server_error.message.contains(canary));
    assert_eq!(server.captured_requests().len(), 4);
}

#[test]
fn fallback_discovered_precedence_and_warnings() {
    let fallback = fallback_capabilities();
    assert_eq!(fallback.context_window.value.get(), 1_000_000);
    assert_eq!(fallback.context_window.provenance, Provenance::Default);
    assert_eq!(fallback.max_output_tokens.value.get(), 128_000);
    assert_eq!(fallback.max_output_tokens.provenance, Provenance::Default);
    assert!(fallback.tool_calling.value);
    assert!(!fallback.image_input.value);
    assert_eq!(fallback.reasoning.value, ReasoningCapability::Unsupported);
    assert_eq!(
        fallback.reasoning_replay.value,
        harutal_core::llm::ReasoningReplayRequirement::None
    );
    assert_eq!(fallback.reasoning_replay.provenance, Provenance::Default);

    let discovered = DiscoveredModel {
        id: ModelId::try_new("small".to_owned()).unwrap(),
        context_window: NonZeroU64::new(200_000),
        max_output_tokens: NonZeroU64::new(250_000),
        tool_calling: None,
        image_input: Some(true),
        reasoning: None,
        reasoning_replay: Some(harutal_core::llm::ReasoningReplayRequirement::ReasoningContent),
    };
    let resolved = discovered_capabilities(Some(&discovered));
    assert_eq!(resolved.context_window.value.get(), 200_000);
    assert_eq!(resolved.context_window.provenance, Provenance::Discovered);
    assert_eq!(resolved.max_output_tokens.value.get(), 250_000);
    assert_eq!(
        resolved.max_output_tokens.provenance,
        Provenance::Discovered
    );
    assert!(resolved.image_input.value);
    assert_eq!(resolved.image_input.provenance, Provenance::Discovered);
    assert!(resolved.tool_calling.value);
    assert_eq!(resolved.tool_calling.provenance, Provenance::Default);
    assert_eq!(resolved.reasoning.provenance, Provenance::Default);
    assert_eq!(
        resolved.reasoning_replay.value,
        harutal_core::llm::ReasoningReplayRequirement::ReasoningContent
    );
    assert_eq!(resolved.reasoning_replay.provenance, Provenance::Discovered);

    let warnings = capability_warnings(&resolved, NonZeroU64::new(200_000).unwrap());
    assert!(warnings.iter().any(|warning| matches!(
        warning,
        CompactionWarning::ContextWindowBelowBaseline { .. }
    )));
    assert!(warnings.iter().any(|warning| matches!(
        warning,
        CompactionWarning::OutputLimitExceedsInputBudget { output_limit, .. }
        if output_limit.get() == 200_000
    )));
    let wide = discovered_capabilities(None);
    let warnings = capability_warnings(&wide, NonZeroU64::new(128_000).unwrap());
    assert!(warnings.is_empty(), "1M/128k fallback must not warn");
}
