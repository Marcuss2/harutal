//! Unit tests for `error`.

use super::{MAX_HTTP_ERROR_BODY_BYTES, read_http_error_body};
use super::{
    cancelled, capability_mismatch, is_expired_previous_response_id, network_error,
    normalize_http_error, normalize_http_error_at, normalize_stream_error, parse_error,
    parse_retry_after, sanitize_message, sanitize_provider_error, stream_interrupted, timeout,
    with_protocol_rejection_guidance, with_stateful_unsupported_guidance,
};
use harutal_core::llm::{ProviderError, ProviderErrorKind};
use harutal_core::traits::CancelToken;
use std::time::{Duration, UNIX_EPOCH};

use crate::test_support::{MockOpenAiServer, MockResponse};

const EPOCH_1994_11_06: u64 = 784_111_777;

#[test]
fn http_statuses_map_to_expected_kinds() {
    let cases: &[(u16, ProviderErrorKind, &str)] = &[
        (
            401,
            ProviderErrorKind::Auth,
            r#"{"error":{"message":"bad key"}}"#,
        ),
        (403, ProviderErrorKind::Auth, "{}"),
        (
            404,
            ProviderErrorKind::NotFound,
            r#"{"error":{"message":"missing"}}"#,
        ),
        (408, ProviderErrorKind::Timeout, "{}"),
        (
            400,
            ProviderErrorKind::InvalidRequest,
            r#"{"error":{"message":"bad request"}}"#,
        ),
        (
            500,
            ProviderErrorKind::Server,
            r#"{"error":{"message":"boom"}}"#,
        ),
        (529, ProviderErrorKind::Overload, "{}"),
    ];
    for (status, expected, body) in cases {
        let error = normalize_http_error(*status, body, None, None, &[]);
        assert_eq!(
            error.kind, *expected,
            "status {status} must map to the expected kind"
        );
        assert_eq!(error.status_code, Some(*status), "status code is preserved");
    }
}

#[test]
fn body_signals_override_generic_status_classes() {
    let cases = [
        (
            400,
            r#"{"error":{"message":"This model's maximum context length is 65536 tokens","type":"invalid_request_error","code":"context_length_exceeded"}}"#,
            ProviderErrorKind::ContextOverflow,
        ),
        (
            400,
            r#"{"error":{"message":"blocked","type":"content_policy_violation"}}"#,
            ProviderErrorKind::ContentPolicy,
        ),
        (
            400,
            r#"{"error":{"message":"image input is not supported","code":"unsupported_image"}}"#,
            ProviderErrorKind::CapabilityMismatch,
        ),
        (
            400,
            r#"{"error":{"message":"bad key","type":"invalid_api_key"}}"#,
            ProviderErrorKind::Auth,
        ),
        (
            400,
            r#"{"error":{"message":"no such model","code":"model_not_found"}}"#,
            ProviderErrorKind::NotFound,
        ),
        (
            400,
            r#"{"error":{"message":"slow down","type":"rate_limit_exceeded"}}"#,
            ProviderErrorKind::RateLimit { retry_after: None },
        ),
        (
            503,
            r#"{"error":{"message":"engine is currently overloaded","type":"overloaded_error"}}"#,
            ProviderErrorKind::Overload,
        ),
        (
            400,
            r#"{"error":{"message":"Previous response with id 'resp_1' not found.","code":"previous_response_not_found"}}"#,
            ProviderErrorKind::ExpiredPreviousResponseId,
        ),
    ];
    for (status, body, expected) in cases {
        let error = normalize_http_error(status, body, None, None, &[]);
        assert_eq!(
            error.kind, expected,
            "body signal must override status {status}"
        );
    }
    let server = normalize_http_error(503, "{}", None, None, &[]);
    assert_eq!(
        server.kind,
        ProviderErrorKind::Server,
        "plain 503 without overload body stays Server"
    );
}

#[test]
fn expired_previous_response_id_is_detected_from_param_and_message() {
    let by_param = normalize_http_error(
        400,
        r#"{"error":{"message":"invalid value","param":"previous_response_id"}}"#,
        None,
        None,
        &[],
    );
    assert_eq!(
        by_param.kind,
        ProviderErrorKind::ExpiredPreviousResponseId,
        "param previous_response_id classifies as expired"
    );
    assert!(
        is_expired_previous_response_id(&by_param),
        "predicate recognizes expired previous response id"
    );
    let by_message = normalize_http_error(
        400,
        r#"{"error":{"message":"Previous response resp_9 expired"}}"#,
        None,
        None,
        &[],
    );
    assert_eq!(
        by_message.kind,
        ProviderErrorKind::ExpiredPreviousResponseId,
        "message phrase classifies as expired"
    );
    let by_status = normalize_http_error(
        404,
        r#"{"error":{"message":"Previous response not found"}}"#,
        None,
        None,
        &[],
    );
    assert_eq!(
        by_status.kind,
        ProviderErrorKind::ExpiredPreviousResponseId,
        "404 previous response not found classifies as expired"
    );
    let generic = normalize_http_error(
        404,
        r#"{"error":{"message":"model missing"}}"#,
        None,
        None,
        &[],
    );
    assert_eq!(
        generic.kind,
        ProviderErrorKind::NotFound,
        "generic 404 stays NotFound"
    );
    assert!(
        !is_expired_previous_response_id(&generic),
        "generic NotFound is not an expired previous response id"
    );
}

#[test]
fn stateful_unsupported_is_detected_without_protocol_guidance() {
    let llama = normalize_http_error(
        400,
        r#"{"error":{"message":"llama.cpp does not support 'previous_response_id'.","type":"invalid_request_error","code":400}}"#,
        None,
        None,
        &[],
    );
    assert_eq!(llama.kind, ProviderErrorKind::StatefulUnsupported);
    assert!(!is_expired_previous_response_id(&llama));

    let store = normalize_http_error(
        400,
        r#"{"error":{"message":"store is not supported","param":"store","code":"unsupported_parameter"}}"#,
        None,
        None,
        &[],
    );
    assert_eq!(store.kind, ProviderErrorKind::StatefulUnsupported);

    let guided = with_protocol_rejection_guidance(llama, "/responses", "chat_completions", &[]);
    assert_eq!(guided.kind, ProviderErrorKind::StatefulUnsupported);
    assert!(
        !guided.message.contains("`api` in Settings"),
        "stateful rejection must not suggest switching the API protocol: {}",
        guided.message
    );
    let stateful_guided = with_stateful_unsupported_guidance(guided, &[]);
    assert!(stateful_guided.message.contains("`response_state`"));
    assert_eq!(
        stateful_guided
            .message
            .matches("The provider rejected stateful Responses parameters")
            .count(),
        1,
        "stateful guidance is appended once"
    );
    let repeated = with_stateful_unsupported_guidance(stateful_guided, &[]);
    assert_eq!(
        repeated
            .message
            .matches("The provider rejected stateful Responses parameters")
            .count(),
        1,
        "stateful guidance is idempotent"
    );

    let stream = normalize_stream_error(
        r#"{"type":"error","error":{"message":"llama.cpp does not support 'previous_response_id'.","type":"invalid_request_error","code":400}}"#,
        &[],
    );
    assert_eq!(stream.kind, ProviderErrorKind::StatefulUnsupported);
}

#[test]
fn opencode_stateful_rejections_are_stateful_unsupported() {
    let cases = [
        r#"{"type":"error","error":{"type":"invalid_request_error","message":"store: OpenCode doesn't store responses; omit `store` or set it to false, and include earlier output in the input"}}"#,
        r#"{"type":"error","error":{"type":"invalid_request_error","message":"store: stored responses require a native Responses target; use store=false and send prior output items in input"}}"#,
        r#"{"type":"error","error":{"type":"invalid_request_error","message":"previous_response_id: OpenCode doesn't store responses; include earlier output in the input instead"}}"#,
        r#"{"type":"error","error":{"type":"invalid_request_error","message":"previous_response_id: requires a native Responses target; portable routing requires the full conversation in input"}}"#,
    ];
    for body in cases {
        let error = normalize_http_error(400, body, None, None, &[]);
        assert_eq!(error.kind, ProviderErrorKind::StatefulUnsupported, "{body}");
        let guided = with_protocol_rejection_guidance(error, "/responses", "chat_completions", &[]);
        assert!(
            !guided.message.contains("`api` in Settings"),
            "a stateful rejection must not suggest switching the API protocol: {}",
            guided.message
        );
        let stream = normalize_stream_error(body, &[]);
        assert_eq!(
            stream.kind,
            ProviderErrorKind::StatefulUnsupported,
            "streamed rejection: {body}"
        );
    }

    let unknown_model = normalize_http_error(
        400,
        r#"{"error":{"type":"server_error","message":"Model gpt-5.6-luna-harutal-invalid-model isn't included in OpenCode Go. See the models it includes at https://opencode.ai/console/go."}}"#,
        None,
        None,
        &[],
    );
    assert_eq!(unknown_model.kind, ProviderErrorKind::InvalidRequest);
    assert!(
        !unknown_model.is_transient(),
        "an unknown-model 400 must not be retried as a server error"
    );
}

#[test]
fn protocol_guidance_covers_empty_404_and_unsupported_parameter_without_misclassifying_expiry() {
    let secret = "canary-protocol-secret-7c1d";
    let empty_404 = with_protocol_rejection_guidance(
        normalize_http_error(404, "", None, Some("req-empty-404"), &[]),
        "/responses",
        "chat_completions",
        &[],
    );
    assert_eq!(
        empty_404.kind,
        ProviderErrorKind::NotFound,
        "empty 404 stays NotFound"
    );
    assert_eq!(empty_404.status_code, Some(404), "404 status is preserved");
    assert_eq!(
        empty_404.provider_request_id.as_deref(),
        Some("req-empty-404"),
        "provider request id is preserved"
    );
    assert!(
        empty_404.message.contains("/responses"),
        "empty 404 names the generation endpoint: {}",
        empty_404.message
    );
    assert!(
        empty_404.message.contains("`api` in Settings"),
        "empty 404 gives Settings guidance: {}",
        empty_404.message
    );
    assert!(
        empty_404.message.contains("`chat_completions`"),
        "empty 404 names the alternative api value: {}",
        empty_404.message
    );
    assert!(
        empty_404
            .message
            .contains("if this provider implements the other API"),
        "empty 404 guidance is conditional: {}",
        empty_404.message
    );

    let body = format!(
        r#"{{"error":{{"message":"Unsupported parameter: stream_options for {secret}","type":"invalid_request_error","code":"unsupported_parameter"}}}}"#
    );
    let request_id = format!("req-{secret}");
    let unsupported = with_protocol_rejection_guidance(
        normalize_http_error(400, &body, None, Some(&request_id), &[secret]),
        "/chat/completions",
        "responses",
        &[secret],
    );
    assert_eq!(
        unsupported.kind,
        ProviderErrorKind::InvalidRequest,
        "400 stays InvalidRequest"
    );
    assert_eq!(
        unsupported.status_code,
        Some(400),
        "400 status is preserved"
    );
    assert!(
        unsupported.message.contains("/chat/completions"),
        "400 names the generation endpoint: {}",
        unsupported.message
    );
    assert!(
        unsupported.message.contains("`api` in Settings"),
        "400 gives Settings guidance: {}",
        unsupported.message
    );
    assert!(
        unsupported.message.contains("`responses`"),
        "400 names the alternative api value: {}",
        unsupported.message
    );
    assert!(
        !unsupported.message.contains(secret),
        "guidance must not leak the resolved secret: {}",
        unsupported.message
    );
    assert!(
        !unsupported
            .provider_request_id
            .as_deref()
            .unwrap_or_default()
            .contains(secret),
        "request id must remain redacted"
    );
    let repeated =
        with_protocol_rejection_guidance(unsupported, "/chat/completions", "responses", &[secret]);
    assert_eq!(
        repeated.message.matches("`api` in Settings").count(),
        1,
        "guidance is appended only once"
    );

    let generic_400 = with_protocol_rejection_guidance(
        normalize_http_error(
            400,
            r#"{"error":{"message":"bad request"}}"#,
            None,
            None,
            &[],
        ),
        "/responses",
        "chat_completions",
        &[],
    );
    assert_eq!(
        generic_400.kind,
        ProviderErrorKind::InvalidRequest,
        "generic 400 kind stays InvalidRequest"
    );
    assert!(
        !generic_400.message.contains("`api` in Settings"),
        "generic 400 is not annotated: {}",
        generic_400.message
    );

    let expired = with_protocol_rejection_guidance(
        normalize_http_error(
            404,
            r#"{"error":{"message":"Previous response not found","code":"previous_response_not_found"}}"#,
            None,
            None,
            &[],
        ),
        "/responses",
        "chat_completions",
        &[],
    );
    assert_eq!(
        expired.kind,
        ProviderErrorKind::ExpiredPreviousResponseId,
        "expiry classification is preserved"
    );
    assert!(
        !expired.message.contains("`api` in Settings"),
        "expired previous_response_id must not get protocol guidance: {}",
        expired.message
    );

    let server_error = with_protocol_rejection_guidance(
        normalize_http_error(500, "unsupported parameter", None, None, &[]),
        "/responses",
        "chat_completions",
        &[],
    );
    assert_eq!(
        server_error.kind,
        ProviderErrorKind::Server,
        "500 stays Server"
    );
    assert!(
        !server_error.message.contains("`api` in Settings"),
        "5xx errors never receive protocol guidance: {}",
        server_error.message
    );
}

#[test]
fn retry_after_parses_integer_seconds_and_http_dates() {
    let now_before = UNIX_EPOCH + Duration::from_secs(EPOCH_1994_11_06 - 10);
    let now_equal = UNIX_EPOCH + Duration::from_secs(EPOCH_1994_11_06);
    let now_after = UNIX_EPOCH + Duration::from_secs(EPOCH_1994_11_06 + 5);
    assert_eq!(
        parse_retry_after("120", UNIX_EPOCH),
        Some(Duration::from_secs(120)),
        "delta seconds parse"
    );
    assert_eq!(
        parse_retry_after("0", UNIX_EPOCH),
        Some(Duration::ZERO),
        "zero delta seconds parse"
    );
    assert_eq!(
        parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT", now_before),
        Some(Duration::from_secs(10)),
        "IMF-fixdate parses relative to now"
    );
    assert_eq!(
        parse_retry_after("Sunday, 06-Nov-94 08:49:37 GMT", now_before),
        Some(Duration::from_secs(10)),
        "RFC 850 date parses"
    );
    assert_eq!(
        parse_retry_after("Sun Nov  6 08:49:37 1994", now_before),
        Some(Duration::from_secs(10)),
        "asctime date parses"
    );
    assert_eq!(
        parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT", now_equal),
        Some(Duration::ZERO),
        "date equal to now yields zero delay"
    );
    assert_eq!(
        parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT", now_after),
        Some(Duration::ZERO),
        "past date yields zero delay"
    );
    for invalid in [
        "",
        "   ",
        "-5",
        "not-a-date",
        "Sun, 99 Nov 1994 08:49:37 GMT",
    ] {
        assert_eq!(
            parse_retry_after(invalid, UNIX_EPOCH),
            None,
            "invalid Retry-After {invalid:?} yields None"
        );
    }
}

#[test]
fn rate_limit_carries_retry_after_from_header() {
    let integer = normalize_http_error(429, "{}", Some("2"), None, &[]);
    assert_eq!(
        integer.kind,
        ProviderErrorKind::RateLimit {
            retry_after: Some(Duration::from_secs(2))
        },
        "integer Retry-After is carried by RateLimit"
    );
    assert_eq!(
        integer.retry_after(),
        Some(Duration::from_secs(2)),
        "retry_after accessor returns parsed delay"
    );
    let now = UNIX_EPOCH + Duration::from_secs(EPOCH_1994_11_06 - 10);
    let date = normalize_http_error_at(
        429,
        r#"{"error":{"message":"slow"}}"#,
        Some("Sun, 06 Nov 1994 08:49:37 GMT"),
        None,
        &[],
        now,
    );
    assert_eq!(
        date.kind,
        ProviderErrorKind::RateLimit {
            retry_after: Some(Duration::from_secs(10))
        },
        "HTTP-date Retry-After is carried by RateLimit"
    );
}

#[test]
fn stream_errors_classify_failed_and_error_events() {
    let context = normalize_stream_error(
        r#"{"type":"response.failed","response":{"error":{"code":"context_length_exceeded","message":"too long"}}}"#,
        &[],
    );
    assert_eq!(
        context.kind,
        ProviderErrorKind::ContextOverflow,
        "response.failed context overflow is classified"
    );
    let rate = normalize_stream_error(
        r#"{"type":"error","code":"rate_limit_exceeded","message":"slow down"}"#,
        &[],
    );
    assert_eq!(
        rate.kind,
        ProviderErrorKind::RateLimit { retry_after: None },
        "error event rate limit is classified"
    );
    let policy = normalize_stream_error(
        r#"{"type":"error","code":"content_policy_violation","message":"blocked"}"#,
        &[],
    );
    assert_eq!(
        policy.kind,
        ProviderErrorKind::ContentPolicy,
        "error event content policy is classified"
    );
    let server = normalize_stream_error(
        r#"{"type":"response.failed","response":{"error":{"code":"server_error","message":"boom"}}}"#,
        &[],
    );
    assert_eq!(
        server.kind,
        ProviderErrorKind::Server,
        "response.failed server error is classified"
    );
}

#[test]
fn non_json_and_empty_bodies_fall_back_to_readable_messages() {
    let raw = normalize_http_error(502, "upstream gateway failed", None, None, &[]);
    assert_eq!(raw.kind, ProviderErrorKind::Server, "502 maps to Server");
    assert_eq!(
        raw.message, "upstream gateway failed",
        "non-JSON body is preserved as the message"
    );
    let empty = normalize_http_error(500, "", None, None, &[]);
    assert_eq!(
        empty.message, "provider returned HTTP 500",
        "empty body gets a status fallback message"
    );
}

#[test]
fn secret_canary_is_redacted_from_message_request_id_and_rendering() {
    let secret = "canary-super-secret-9f3a";
    let body = format!(
        r#"{{"error":{{"message":"invalid key {secret} with Authorization: Bearer sk-live-{secret}","type":"authentication_error"}}}}"#
    );
    let request_id = format!("req-{secret}");
    let error = normalize_http_error(401, &body, None, Some(&request_id), &[secret]);
    assert_eq!(error.kind, ProviderErrorKind::Auth, "401 maps to Auth");
    assert!(
        !error.message.contains(secret),
        "resolved secret must not remain in the message"
    );
    assert!(
        !error.message.contains("sk-live"),
        "provider key token must not remain in the message"
    );
    assert!(
        error.message.contains("[REDACTED]"),
        "redaction marker is present"
    );
    assert!(
        !error
            .provider_request_id
            .as_deref()
            .unwrap_or_default()
            .contains(secret),
        "secret must not remain in provider request id"
    );
    let debug = format!("{error:?}");
    let display = format!("{error}");
    let serialized = serde_json::to_string(&error).expect("provider error serializes");
    for rendered in [&debug, &display, &serialized] {
        assert!(
            !rendered.contains(secret),
            "rendered error must not contain the secret"
        );
        assert!(
            !rendered.contains("sk-live"),
            "rendered error must not contain the key token"
        );
    }
}

#[test]
fn signed_urls_and_userinfo_urls_are_redacted() {
    let signed = concat!(
        "https://bucket.example/object?X-Amz-Algorithm=AWS4-HMAC-SHA256",
        "&X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20261225%2Fus-east-1%2Fs3%2Faws4_request",
        "&X-Amz-Signature=deadbeefcafebabe"
    );
    let message = format!("failed fetching {signed} please retry");
    let sanitized = sanitize_message(&message, &[]);
    assert!(
        !sanitized.contains("X-Amz-Signature"),
        "signed URL query marker must be removed"
    );
    assert!(
        !sanitized.contains("deadbeef"),
        "signature value must be removed"
    );
    assert!(
        !sanitized.contains("AKIAIOSFODNN7EXAMPLE"),
        "credential value must be removed"
    );
    assert!(
        sanitized.contains("[REDACTED_URL]"),
        "signed URL is replaced with the URL marker"
    );
    let plain = "see https://example.com/docs for details";
    assert_eq!(
        sanitize_message(plain, &[]),
        plain,
        "ordinary URLs are preserved"
    );
    assert_eq!(
        sanitize_message("https://user:pass@example.com/path", &[]),
        "[REDACTED_URL]",
        "URL userinfo is redacted"
    );
    let token_url = sanitize_message("https://example.com/file?token=abc123", &[]);
    assert_eq!(
        token_url, "[REDACTED_URL]",
        "token query parameter marks the URL sensitive"
    );
    let fragment_url = sanitize_message("https://example.com/file#access_token=abc123", &[]);
    assert_eq!(
        fragment_url, "[REDACTED_URL]",
        "token fragment marks the URL sensitive"
    );
}

#[test]
fn auth_tokens_key_patterns_and_named_values_are_redacted() {
    let bearer = sanitize_message("Authorization: Bearer bearer-token-canary", &[]);
    assert!(
        !bearer.contains("bearer-token-canary"),
        "bearer token must be redacted"
    );
    assert!(
        bearer.contains("Bearer [REDACTED]"),
        "bearer scheme is preserved with marker"
    );
    assert_eq!(
        sanitize_message("Basic dXNlcjpwYXNz", &[]),
        "Basic [REDACTED]",
        "basic token is redacted"
    );
    let key = sanitize_message("failed with sk-proj-abcdefghijklmnop", &[]);
    assert!(!key.contains("sk-proj"), "provider key token is redacted");
    assert!(key.contains("[REDACTED]"), "key token is replaced");
    let jwt = sanitize_message(
        "token eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signaturevalue",
        &[],
    );
    assert!(
        !jwt.contains("eyJhbGciOiJIUzI1NiJ9"),
        "JWT-like token is redacted"
    );
    let json = sanitize_message(r#"{"api_key":"plain-secret-value","message":"bad"}"#, &[]);
    assert!(
        !json.contains("plain-secret-value"),
        "named JSON secret value is redacted"
    );
    assert!(
        json.contains(r#""[REDACTED]""#),
        "quoted value is replaced inside quotes"
    );
    let header = sanitize_message("x-api-key: header-secret-value", &[]);
    assert!(
        !header.contains("header-secret-value"),
        "named header value is redacted"
    );
}

#[test]
fn sanitization_is_idempotent() {
    let secret = "canary-super-secret-9f3a";
    let message = format!(
        "Authorization: Bearer sk-live-{secret} https://bucket.example/object?X-Amz-Signature=deadbeef api_key=plain"
    );
    let once = sanitize_message(&message, &[secret]);
    let twice = sanitize_message(&once, &[secret]);
    assert_eq!(once, twice, "sanitization must be idempotent");
}

#[test]
fn sanitize_provider_error_cleans_existing_errors() {
    let secret = "canary-super-secret-9f3a";
    let raw = ProviderError::new(ProviderErrorKind::Parse, format!("bad payload {secret}"))
        .with_provider_request_id(format!("req-{secret}"));
    let clean = sanitize_provider_error(raw, &[secret]);
    assert_eq!(clean.kind, ProviderErrorKind::Parse, "kind is preserved");
    assert!(
        !clean.message.contains(secret),
        "message secret is redacted"
    );
    assert!(
        !clean
            .provider_request_id
            .as_deref()
            .unwrap_or_default()
            .contains(secret),
        "request id secret is redacted"
    );
}

#[test]
fn every_provider_error_kind_is_produced() {
    let kinds = [
            normalize_http_error(401, "", None, None, &[]).kind,
            normalize_http_error(404, "", None, None, &[]).kind,
            normalize_http_error(
                400,
                r#"{"error":{"code":"previous_response_not_found","message":"previous response not found"}}"#,
                None,
                None,
                &[],
            )
            .kind,
            normalize_http_error(400, r#"{"error":{"message":"invalid"}}"#, None, None, &[]).kind,
            normalize_http_error(
                400,
                r#"{"error":{"type":"content_policy_violation","message":"policy"}}"#,
                None,
                None,
                &[],
            )
            .kind,
            normalize_http_error(429, "", None, None, &[]).kind,
            normalize_http_error(500, "", None, None, &[]).kind,
            normalize_http_error(529, "", None, None, &[]).kind,
            normalize_http_error(
                400,
                r#"{"error":{"code":"context_length_exceeded","message":"context length"}}"#,
                None,
                None,
                &[],
            )
            .kind,
            stream_interrupted("cut", &[]).kind,
            parse_error("bad json", &[]).kind,
            cancelled().kind,
            timeout("slow", &[]).kind,
            capability_mismatch("no images", &[]).kind,
        ];
    let expected = [
        ProviderErrorKind::Auth,
        ProviderErrorKind::NotFound,
        ProviderErrorKind::ExpiredPreviousResponseId,
        ProviderErrorKind::InvalidRequest,
        ProviderErrorKind::ContentPolicy,
        ProviderErrorKind::RateLimit { retry_after: None },
        ProviderErrorKind::Server,
        ProviderErrorKind::Overload,
        ProviderErrorKind::ContextOverflow,
        ProviderErrorKind::StreamInterrupted,
        ProviderErrorKind::Parse,
        ProviderErrorKind::Cancelled,
        ProviderErrorKind::Timeout,
        ProviderErrorKind::CapabilityMismatch,
    ];
    assert_eq!(
        kinds.as_slice(),
        expected.as_slice(),
        "every provider error kind must be producible"
    );
    let network = network_error("connect failed", &[]);
    assert_eq!(
        network.kind,
        ProviderErrorKind::Server,
        "network error is transient Server"
    );
    assert!(network.is_transient(), "network error must be retryable");
    assert!(
        !cancelled().is_transient(),
        "cancelled errors must not be retryable"
    );
}

fn raw_response(status: u16, chunks: Vec<Vec<u8>>) -> MockResponse {
    MockResponse {
        status,
        headers: Vec::new(),
        content_type: "text/plain".to_owned(),
        chunks,
        chunk_delay: Duration::ZERO,
    }
}

#[tokio::test]
async fn http_error_body_reader_enforces_4_mib_cap_and_valid_boundary() {
    let server = MockOpenAiServer::start(false).await.unwrap();
    let boundary = vec![b'a'; MAX_HTTP_ERROR_BODY_BYTES];
    server.push("/v1/boundary", raw_response(400, vec![boundary.clone()]));
    server.push(
        "/v1/over",
        raw_response(400, vec![boundary.clone(), vec![b'z'; 128]]),
    );
    let client = reqwest::Client::new();

    let mut response = client
        .get(format!("{}/boundary", server.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 400);
    let body = read_http_error_body(&mut response, &CancelToken::new())
        .await
        .expect("uncancelled read succeeds");
    assert_eq!(
        body.len(),
        MAX_HTTP_ERROR_BODY_BYTES,
        "body exactly at the 4 MiB cap is read fully"
    );
    assert!(body.bytes().all(|byte| byte == b'a'));

    let mut response = client
        .get(format!("{}/over", server.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 400);
    let body = read_http_error_body(&mut response, &CancelToken::new())
        .await
        .expect("uncancelled read succeeds");
    assert_eq!(
        body.len(),
        MAX_HTTP_ERROR_BODY_BYTES,
        "body past the 4 MiB cap is truncated to the cap"
    );
    assert!(
        body.bytes().all(|byte| byte == b'a'),
        "truncated body keeps only the bounded prefix"
    );
}

#[tokio::test]
async fn http_error_body_reader_preserves_cancellation() {
    let server = MockOpenAiServer::start(false).await.unwrap();
    let mut slow = raw_response(500, vec![vec![b'x'; 64]]);
    slow.chunk_delay = Duration::from_secs(5);
    server.push("/v1/slow", slow);
    let mut response = reqwest::Client::new()
        .get(format!("{}/slow", server.base_url()))
        .send()
        .await
        .unwrap();
    let cancel = CancelToken::new();
    let cancel_clone = cancel.clone();
    let cancel_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel_clone.cancel();
    });
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        read_http_error_body(&mut response, &cancel),
    )
    .await
    .expect("cancellation must abort the error-body read promptly");
    cancel_task.await.unwrap();
    let error = result.expect_err("cancelled read must fail");
    assert_eq!(
        error.kind,
        ProviderErrorKind::Cancelled,
        "cancellation yields a typed Cancelled error"
    );

    let server = MockOpenAiServer::start(false).await.unwrap();
    server.push("/v1/ready", raw_response(500, vec![b"body".to_vec()]));
    let mut response = reqwest::Client::new()
        .get(format!("{}/ready", server.base_url()))
        .send()
        .await
        .unwrap();
    let cancelled = CancelToken::new();
    cancelled.cancel();
    let error = read_http_error_body(&mut response, &cancelled)
        .await
        .expect_err("pre-cancelled token must not read the body");
    assert_eq!(error.kind, ProviderErrorKind::Cancelled);
}

#[test]
fn streamed_timeout_errors_classify_as_transient_timeout() {
    let by_code = normalize_stream_error(
        r#"{"error":{"code":"timeout","message":"upstream stream ended"}}"#,
        &[],
    );
    assert_eq!(by_code.kind, ProviderErrorKind::Timeout);
    assert!(
        crate::retry::is_transient_provider_error(&by_code),
        "streamed timeout by code must be transient"
    );

    let by_message = normalize_stream_error(
        r#"{"error":{"code":"request_failed","message":"upstream request timed out"}}"#,
        &[],
    );
    assert_eq!(by_message.kind, ProviderErrorKind::Timeout);
    assert!(
        crate::retry::is_transient_provider_error(&by_message),
        "streamed timeout by message must be transient"
    );
}
