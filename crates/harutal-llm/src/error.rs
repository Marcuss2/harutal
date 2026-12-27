//! Secret-safe HTTP, wire, and streaming error normalization.

use std::time::{Duration, SystemTime};

use harutal_core::llm::{ProviderError, ProviderErrorKind};
use harutal_core::redactor::SecretRedactor;
use harutal_core::traits::CancelToken;
use serde_json::Value;

const REDACTED: &str = "[REDACTED]";
const REDACTED_URL: &str = "[REDACTED_URL]";

/// Marker included in protocol-rejection guidance so the helper stays idempotent.
const PROTOCOL_GUIDANCE_MARKER: &str = "Harutal does not automatically retry on another protocol";
/// Marker included in stateful-rejection guidance so the helper stays idempotent.
const STATEFUL_UNSUPPORTED_GUIDANCE_MARKER: &str =
    "The provider rejected stateful Responses parameters";

/// Provider message phrases consistent with an unsupported endpoint or parameter.
const UNSUPPORTED_ENDPOINT_OR_PARAMETER_SIGNALS: &[&str] = &[
    "unsupported parameter",
    "unsupported endpoint",
    "unsupported route",
    "unsupported path",
    "unsupported api",
    "unsupported protocol",
    "unsupported field",
    "unsupported request argument",
    "unsupported request parameter",
    "not supported",
    "does not support",
    "not implemented",
    "unknown parameter",
    "unknown field",
    "unknown argument",
    "unknown endpoint",
    "unknown route",
    "unrecognized request argument",
    "unrecognized parameter",
    "unrecognized field",
    "unexpected parameter",
    "unexpected field",
    "unexpected keyword",
    "invalid parameter",
    "invalid endpoint",
    "extra inputs",
    "extra fields",
    "extra_forbidden",
    "endpoint",
    "route",
    "stream_options",
    "max_output_tokens",
    "max_completion_tokens",
    "reasoning_effort",
    "previous_response_id",
];

/// Maximum bytes read from a non-success HTTP error response body (4 MiB).
pub const MAX_HTTP_ERROR_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Reads a non-success HTTP response body, capped at [`MAX_HTTP_ERROR_BODY_BYTES`].
///
/// Reading stops as soon as the cap is reached and the bounded prefix is returned,
/// decoded lossily as UTF-8. Transport failures yield an empty string so callers still
/// report the HTTP status. The returned body is not redacted: callers pass it through
/// [`normalize_http_error`] with the resolved secrets.
///
/// # Errors
///
/// Returns a `Cancelled` provider error when `cancel` fires before the body finishes.
pub(crate) async fn read_http_error_body(
    response: &mut reqwest::Response,
    cancel: &CancelToken,
) -> Result<String, ProviderError> {
    let capacity = response
        .content_length()
        .and_then(|length| usize::try_from(length).ok())
        .unwrap_or(0)
        .min(MAX_HTTP_ERROR_BODY_BYTES);
    let mut bytes = Vec::with_capacity(capacity);
    let cancel_fut = cancel.cancelled();
    tokio::pin!(cancel_fut);
    loop {
        let chunk = tokio::select! {
            biased;
            () = &mut cancel_fut => return Err(cancelled()),
            chunk = response.chunk() => chunk,
        };
        let Ok(Some(chunk)) = chunk else {
            break;
        };
        let remaining = MAX_HTTP_ERROR_BODY_BYTES.saturating_sub(bytes.len());
        if chunk.len() > remaining {
            bytes.extend_from_slice(&chunk[..remaining]);
            break;
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Redacts known secrets, credential-like tokens, named secret values, and signed URLs.
///
/// Resolved secret values from `secrets` are replaced with `[REDACTED]` first;
/// common bearer/basic tokens, provider key prefixes, JWT-like values, and
/// URLs carrying signing or credential parameters are also redacted.
#[must_use]
pub fn sanitize_message(text: &str, secrets: &[&str]) -> String {
    let redacted_urls = redact_urls(text);
    let redacted_secrets = redact_known_secrets(&redacted_urls, secrets);
    let redacted_auth = redact_auth_schemes(&redacted_secrets);
    let redacted_names = redact_named_values(&redacted_auth);
    redact_key_patterns(&redacted_names)
}

/// Returns a copy of `error` whose message and request id are sanitized.
#[must_use]
pub fn sanitize_provider_error(error: ProviderError, secrets: &[&str]) -> ProviderError {
    ProviderError {
        kind: error.kind,
        message: sanitize_message(&error.message, secrets),
        status_code: error.status_code,
        provider_request_id: error
            .provider_request_id
            .map(|request_id| sanitize_message(&request_id, secrets)),
    }
}

/// Normalizes a non-success HTTP response into a redacted provider error.
///
/// `retry_after_header` is the raw `Retry-After` header value and
/// `provider_request_id` is the provider request id header value, when present.
/// Resolved secret values in `secrets` are redacted from the message and request id.
#[must_use]
pub fn normalize_http_error(
    status: u16,
    body: &str,
    retry_after_header: Option<&str>,
    provider_request_id: Option<&str>,
    secrets: &[&str],
) -> ProviderError {
    normalize_http_error_at(
        status,
        body,
        retry_after_header,
        provider_request_id,
        secrets,
        SystemTime::now(),
    )
}

/// Normalizes a non-success HTTP response using an explicit clock for `Retry-After` dates.
#[must_use]
pub fn normalize_http_error_at(
    status: u16,
    body: &str,
    retry_after_header: Option<&str>,
    provider_request_id: Option<&str>,
    secrets: &[&str],
    now: SystemTime,
) -> ProviderError {
    let retry_after = retry_after_header.and_then(|value| parse_retry_after(value, now));
    let fields = extract_error_fields(body);
    let kind = classify_http_kind(status, &fields, retry_after);
    let message = compose_message(Some(status), &fields, body);
    let mut error =
        ProviderError::new(kind, sanitize_message(&message, secrets)).with_status_code(status);
    let request_id = provider_request_id.or(fields.request_id.as_deref());
    if let Some(request_id) = request_id.map(str::trim).filter(|value| !value.is_empty()) {
        error = error.with_provider_request_id(sanitize_message(request_id, secrets));
    }
    error
}

/// Appends actionable protocol guidance to a pre-output HTTP rejection.
///
/// For a pre-output HTTP 400 or 404 consistent with an unsupported generation endpoint
/// or parameter, this appends guidance naming `endpoint` and telling the user to switch
/// `api` in Settings to `switch_to_api`. The original [`ProviderErrorKind`], HTTP status,
/// and provider request id are preserved, and no automatic protocol or response-state
/// fallback is performed. Unknown or expired `previous_response_id` errors are never
/// annotated. The resulting message and request id pass through [`sanitize_message`] so
/// resolved secrets cannot leak.
#[must_use]
pub fn with_protocol_rejection_guidance(
    error: ProviderError,
    endpoint: &str,
    switch_to_api: &str,
    secrets: &[&str],
) -> ProviderError {
    let Some(status) = error.status_code else {
        return error;
    };
    if !matches!(status, 400 | 404)
        || !is_unsupported_endpoint_or_parameter(status, &error)
        || error.message.contains(PROTOCOL_GUIDANCE_MARKER)
    {
        return error;
    }
    let guidance = format!(
        " The provider rejected the `{endpoint}` generation endpoint or one of its parameters as unsupported. {PROTOCOL_GUIDANCE_MARKER}; if this provider implements the other API, switch `api` in Settings to `{switch_to_api}` and send the request again."
    );
    ProviderError {
        kind: error.kind,
        message: sanitize_message(&format!("{}{guidance}", error.message), secrets),
        status_code: error.status_code,
        provider_request_id: error
            .provider_request_id
            .map(|request_id| sanitize_message(&request_id, secrets)),
    }
}

/// Appends actionable guidance when a provider explicitly rejects stateful Responses.
///
/// The original error kind, status, and request id are preserved; the guidance is idempotent
/// and redacted with the resolved secrets.
#[must_use]
pub fn with_stateful_unsupported_guidance(error: ProviderError, secrets: &[&str]) -> ProviderError {
    if error.kind != ProviderErrorKind::StatefulUnsupported
        || error.message.contains(STATEFUL_UNSUPPORTED_GUIDANCE_MARKER)
    {
        return error;
    }
    let guidance = format!(
        " {STATEFUL_UNSUPPORTED_GUIDANCE_MARKER} (`store` or `previous_response_id`) as unsupported. If `response_state` is explicitly `stateful`, set it to `stateless` or `autodetect` in Settings."
    );
    ProviderError {
        kind: error.kind,
        message: sanitize_message(&format!("{}{guidance}", error.message), secrets),
        status_code: error.status_code,
        provider_request_id: error
            .provider_request_id
            .map(|request_id| sanitize_message(&request_id, secrets)),
    }
}

/// Normalizes a provider error payload carried by a streamed SSE event.
///
/// Accepts Responses `response.failed`/`error` payloads and the same error body shapes
/// as HTTP errors. The returned error has no HTTP status code.
#[must_use]
pub fn normalize_stream_error(data: &str, secrets: &[&str]) -> ProviderError {
    let fields = extract_error_fields(data);
    let kind = classify_stream_kind(&fields);
    let message = compose_message(None, &fields, data);
    let mut error = ProviderError::new(kind, sanitize_message(&message, secrets));
    if let Some(request_id) = fields
        .request_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        error = error.with_provider_request_id(sanitize_message(request_id, secrets));
    }
    error
}

/// Parses a `Retry-After` header value as delta seconds or an HTTP date.
///
/// HTTP dates are compared against `now`; a date at or before `now` yields zero delay.
#[must_use]
pub fn parse_retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if value.bytes().all(|byte| byte.is_ascii_digit()) {
        return value.parse::<u64>().ok().map(Duration::from_secs);
    }
    let target = httpdate::parse_http_date(value).ok()?;
    Some(target.duration_since(now).unwrap_or(Duration::ZERO))
}

/// Builds a redacted `Parse` provider error.
#[must_use]
pub fn parse_error(message: &str, secrets: &[&str]) -> ProviderError {
    ProviderError::new(ProviderErrorKind::Parse, sanitize_message(message, secrets))
}

/// Builds a redacted `StreamInterrupted` provider error.
#[must_use]
pub fn stream_interrupted(message: &str, secrets: &[&str]) -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::StreamInterrupted,
        sanitize_message(message, secrets),
    )
}

/// Builds a redacted transient `Timeout` provider error.
#[must_use]
pub fn timeout(message: &str, secrets: &[&str]) -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::Timeout,
        sanitize_message(message, secrets),
    )
}

/// Builds a redacted transient `Server` error for a non-timeout transport failure.
#[must_use]
pub fn network_error(message: &str, secrets: &[&str]) -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::Server,
        sanitize_message(message, secrets),
    )
}

/// Builds a `Cancelled` provider error for a Stop request.
#[must_use]
pub fn cancelled() -> ProviderError {
    ProviderError::new(ProviderErrorKind::Cancelled, "request cancelled")
}

/// Builds a redacted `CapabilityMismatch` provider error.
#[must_use]
pub fn capability_mismatch(message: &str, secrets: &[&str]) -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::CapabilityMismatch,
        sanitize_message(message, secrets),
    )
}

/// Returns whether `error` reports an unknown or expired `previous_response_id`.
#[must_use]
pub fn is_expired_previous_response_id(error: &ProviderError) -> bool {
    if error.kind == ProviderErrorKind::ExpiredPreviousResponseId {
        return true;
    }
    let fields = ErrorFields {
        message: Some(error.message.clone()),
        ..ErrorFields::default()
    };
    is_expired_previous_response_id_fields(&fields)
}

/// Reclassifies a missing-model 404 on a stateful Responses continuation as an expired
/// `previous_response_id`.
///
/// Some OpenAI-compatible providers resolve the model of a stored response internally and report
/// a missing model instead of naming `previous_response_id`. Harutal resets the chain whenever
/// the provider/model origin changes, so a missing-model 404 on a continuation identifies a stale
/// stored response; the caller retries once with full history, which either succeeds or surfaces
/// a real model error without looping.
#[must_use]
pub fn reclassify_continuation_not_found(
    error: ProviderError,
    continuation: bool,
) -> ProviderError {
    if !continuation || error.status_code != Some(404) || error.kind != ProviderErrorKind::NotFound
    {
        return error;
    }
    let message = error.message.to_ascii_lowercase();
    let names_model = message.contains("model");
    let missing = contains_any(
        &message,
        &[
            "not found",
            "not_found",
            "does not exist",
            "no such model",
            "unknown model",
        ],
    );
    if names_model && missing {
        ProviderError {
            kind: ProviderErrorKind::ExpiredPreviousResponseId,
            ..error
        }
    } else {
        error
    }
}

#[derive(Debug, Default)]
struct ErrorFields {
    message: Option<String>,
    error_type: Option<String>,
    code: Option<String>,
    param: Option<String>,
    request_id: Option<String>,
}

fn extract_error_fields(body: &str) -> ErrorFields {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return ErrorFields::default();
    }
    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
        return ErrorFields {
            message: Some(trimmed.to_owned()),
            ..ErrorFields::default()
        };
    };
    let mut fields = ErrorFields::default();
    if let Some(request_id) = value.get("request_id").and_then(Value::as_str) {
        fields.request_id = Some(request_id.to_owned());
    }
    if let Some(error) = value.get("error") {
        if error.is_object() {
            apply_error_object(error, &mut fields);
        } else if let Some(message) = error.as_str() {
            fields.message = Some(message.to_owned());
        } else if let Some(code) = json_scalar_to_string(Some(error)) {
            fields.code = Some(code);
        }
    }
    if let Some(response_error) = value
        .get("response")
        .and_then(|response| response.get("error"))
        .filter(|error| error.is_object())
    {
        apply_error_object(response_error, &mut fields);
    }
    apply_error_object(&value, &mut fields);
    fields
}

fn apply_error_object(object: &Value, fields: &mut ErrorFields) {
    if fields.message.is_none() {
        fields.message = object
            .get("message")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
    }
    if fields.error_type.is_none() {
        fields.error_type = object
            .get("type")
            .and_then(Value::as_str)
            .or_else(|| object.get("error_type").and_then(Value::as_str))
            .map(ToOwned::to_owned);
    }
    if fields.code.is_none() {
        fields.code = json_scalar_to_string(object.get("code"));
    }
    if fields.param.is_none() {
        fields.param = object
            .get("param")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
    }
    if fields.request_id.is_none() {
        fields.request_id = object
            .get("request_id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
    }
}

fn json_scalar_to_string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(boolean) => Some(boolean.to_string()),
        _ => None,
    }
}

fn compose_message(status: Option<u16>, fields: &ErrorFields, raw_body: &str) -> String {
    let mut message = fields.message.clone().unwrap_or_default();
    if let Some(code) = fields.code.as_deref().filter(|code| !code.is_empty()) {
        if message.is_empty() {
            message = code.to_owned();
        } else if !message
            .to_ascii_lowercase()
            .contains(&code.to_ascii_lowercase())
        {
            message.push_str(" (code: ");
            message.push_str(code);
            message.push(')');
        }
    }
    if message.is_empty()
        && let Some(error_type) = fields
            .error_type
            .as_deref()
            .filter(|error_type| !error_type.is_empty())
    {
        message = error_type.to_owned();
    }
    if message.is_empty() {
        let trimmed = raw_body.trim();
        if !trimmed.is_empty() {
            message = trimmed.to_owned();
        } else if let Some(status) = status {
            message = format!("provider returned HTTP {status}");
        } else {
            message = "provider reported an error".to_owned();
        }
    }
    message
}

fn lowercase(value: Option<&str>) -> String {
    value.unwrap_or_default().to_ascii_lowercase()
}

fn code_type_signal(fields: &ErrorFields) -> String {
    let mut signal = lowercase(fields.error_type.as_deref());
    if !signal.is_empty() {
        signal.push(' ');
    }
    signal.push_str(&lowercase(fields.code.as_deref()));
    signal
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

fn is_expired_previous_response_id_fields(fields: &ErrorFields) -> bool {
    let code_type = code_type_signal(fields);
    let message = lowercase(fields.message.as_deref());
    let param = lowercase(fields.param.as_deref());
    if contains_any(
        &code_type,
        &[
            "previous_response_not_found",
            "previous_response_expired",
            "expired_previous_response",
            "previous_response_id",
        ],
    ) || param.contains("previous_response_id")
    {
        return true;
    }
    let mentions_previous = contains_any(
        &message,
        &[
            "previous_response_id",
            "previous response",
            "previous_response",
            "response id",
            "response_id",
        ],
    );
    let mentions_missing = contains_any(
        &message,
        &[
            "not found",
            "not_found",
            "expired",
            "does not exist",
            "not exist",
            "no longer exists",
            "unknown",
            "deleted",
            "invalid",
        ],
    );
    mentions_previous && mentions_missing
}

fn mentions_token(text: &str, token: &str) -> bool {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .any(|part| part == token)
}

fn is_stateful_unsupported_fields(fields: &ErrorFields) -> bool {
    let code_type = code_type_signal(fields);
    let message = lowercase(fields.message.as_deref());
    let param = lowercase(fields.param.as_deref());
    let mentions_stateful_parameter = mentions_token(&param, "previous_response_id")
        || mentions_token(&param, "store")
        || mentions_token(&message, "previous_response_id")
        || mentions_token(&message, "store")
        || mentions_token(&message, "stateful")
        || message.contains("previous response")
        || message.contains("previous_response")
        || code_type.contains("previous_response");
    let unsupported = contains_any(
        &code_type,
        &[
            "unsupported_parameter",
            "unknown_parameter",
            "unsupported_field",
            "unknown_field",
        ],
    ) || contains_any(
        &message,
        &[
            "does not support",
            "doesn't support",
            "not supported",
            "unsupported",
            "not implemented",
            "unknown parameter",
            "unrecognized parameter",
            "unexpected parameter",
            "unknown field",
            "unexpected field",
            "not allowed",
        ],
    );
    mentions_stateful_parameter && unsupported
}

fn is_unsupported_endpoint_or_parameter(status: u16, error: &ProviderError) -> bool {
    if error.kind == ProviderErrorKind::ExpiredPreviousResponseId
        || error.kind == ProviderErrorKind::StatefulUnsupported
        || is_expired_previous_response_id(error)
    {
        return false;
    }
    let message = error.message.to_ascii_lowercase();
    match status {
        404 => {
            if error.kind != ProviderErrorKind::NotFound {
                return false;
            }
            // A bare or empty 404 on the generation endpoint is consistent with an
            // unsupported endpoint; a 404 that names only a missing model is not.
            !message.contains("model")
                || contains_any(&message, UNSUPPORTED_ENDPOINT_OR_PARAMETER_SIGNALS)
        }
        400 => {
            error.kind == ProviderErrorKind::InvalidRequest
                && contains_any(&message, UNSUPPORTED_ENDPOINT_OR_PARAMETER_SIGNALS)
        }
        _ => false,
    }
}

fn is_context_overflow(fields: &ErrorFields) -> bool {
    let code_type = code_type_signal(fields);
    let message = lowercase(fields.message.as_deref());
    contains_any(
        &code_type,
        &[
            "context_length_exceeded",
            "context_overflow",
            "context_window_exceeded",
            "context_window",
            "maximum_context_length",
            "max_context_length",
            "prompt_too_long",
            "too_many_tokens",
            "token_limit_exceeded",
        ],
    ) || contains_any(
        &message,
        &[
            "maximum context length",
            "context length exceeded",
            "context length",
            "context window",
            "too many tokens",
            "context overflow",
            "exceeds the context",
            "exceeds the maximum",
            "prompt is too long",
            "reduce the length of the messages",
            "input is too long",
        ],
    )
}

fn is_content_policy(fields: &ErrorFields) -> bool {
    let code_type = code_type_signal(fields);
    let message = lowercase(fields.message.as_deref());
    contains_any(
        &code_type,
        &[
            "content_policy",
            "policy_violation",
            "content_filter",
            "moderation",
            "safety",
            "refusal",
            "blocked",
        ],
    ) || contains_any(
        &message,
        &[
            "content policy",
            "policy violation",
            "content filter",
            "safety system",
            "safety policy",
            "moderation",
            "refused",
            "refusal",
            "flagged",
            "inappropriate",
        ],
    )
}

fn is_capability_mismatch(fields: &ErrorFields) -> bool {
    let code_type = code_type_signal(fields);
    let message = lowercase(fields.message.as_deref());
    contains_any(
        &code_type,
        &[
            "capability",
            "unsupported_modality",
            "unsupported_image",
            "image_not_supported",
            "model_not_support",
            "unsupported_content_type",
            "unsupported_media",
        ],
    ) || contains_any(
        &message,
        &[
            "does not support image",
            "image input is not supported",
            "images are not supported",
            "unsupported image",
            "capability",
            "does not support this modality",
            "model does not support",
            "modality is not supported",
        ],
    )
}

fn is_overload(fields: &ErrorFields) -> bool {
    let code_type = code_type_signal(fields);
    let message = lowercase(fields.message.as_deref());
    contains_any(
        &code_type,
        &[
            "overload",
            "overloaded",
            "server_overloaded",
            "service_unavailable",
            "capacity",
        ],
    ) || contains_any(
        &message,
        &[
            "overloaded",
            "over capacity",
            "server is busy",
            "engine is currently overloaded",
            "temporarily unavailable due to load",
        ],
    )
}

fn is_auth(fields: &ErrorFields) -> bool {
    let code_type = code_type_signal(fields);
    let message = lowercase(fields.message.as_deref());
    contains_any(
        &code_type,
        &[
            "authentication",
            "invalid_api_key",
            "incorrect_api_key",
            "unauthorized",
            "permission",
            "forbidden",
            "api_key",
        ],
    ) || contains_any(
        &message,
        &[
            "invalid api key",
            "incorrect api key",
            "authentication failed",
            "unauthorized",
            "permission denied",
            "api key",
        ],
    )
}

fn is_not_found(fields: &ErrorFields) -> bool {
    let code_type = code_type_signal(fields);
    let message = lowercase(fields.message.as_deref());
    contains_any(
        &code_type,
        &[
            "not_found",
            "does_not_exist",
            "unknown_model",
            "model_not_found",
            "previous_response_not_found",
        ],
    ) || contains_any(
        &message,
        &[
            "not found",
            "does not exist",
            "no such model",
            "unknown model",
        ],
    )
}

fn is_rate_limit(fields: &ErrorFields) -> bool {
    let code_type = code_type_signal(fields);
    let message = lowercase(fields.message.as_deref());
    contains_any(
        &code_type,
        &["rate_limit", "too_many_requests", "quota", "requests_limit"],
    ) || contains_any(
        &message,
        &["rate limit", "too many requests", "quota exceeded"],
    )
}

fn is_server(fields: &ErrorFields) -> bool {
    let code_type = code_type_signal(fields);
    let message = lowercase(fields.message.as_deref());
    contains_any(
        &code_type,
        &[
            "server_error",
            "internal_error",
            "internal_server",
            "service_unavailable",
            "api_error",
            "bad_gateway",
            "gateway_timeout",
            "unavailable",
        ],
    ) || contains_any(
        &message,
        &[
            "internal server error",
            "server error",
            "temporarily unavailable",
            "gateway",
        ],
    )
}

fn classify_http_kind(
    status: u16,
    fields: &ErrorFields,
    retry_after: Option<Duration>,
) -> ProviderErrorKind {
    match status {
        401 | 403 => ProviderErrorKind::Auth,
        404 => {
            if is_stateful_unsupported_fields(fields) {
                ProviderErrorKind::StatefulUnsupported
            } else if is_expired_previous_response_id_fields(fields) {
                ProviderErrorKind::ExpiredPreviousResponseId
            } else {
                ProviderErrorKind::NotFound
            }
        }
        408 => ProviderErrorKind::Timeout,
        429 => ProviderErrorKind::RateLimit { retry_after },
        529 => ProviderErrorKind::Overload,
        400..=499 => {
            if is_stateful_unsupported_fields(fields) {
                ProviderErrorKind::StatefulUnsupported
            } else if is_expired_previous_response_id_fields(fields) {
                ProviderErrorKind::ExpiredPreviousResponseId
            } else if is_context_overflow(fields) {
                ProviderErrorKind::ContextOverflow
            } else if is_content_policy(fields) {
                ProviderErrorKind::ContentPolicy
            } else if is_capability_mismatch(fields) {
                ProviderErrorKind::CapabilityMismatch
            } else if is_auth(fields) {
                ProviderErrorKind::Auth
            } else if is_not_found(fields) {
                ProviderErrorKind::NotFound
            } else if is_rate_limit(fields) {
                ProviderErrorKind::RateLimit { retry_after }
            } else if is_overload(fields) {
                ProviderErrorKind::Overload
            } else if is_server(fields) {
                ProviderErrorKind::Server
            } else {
                ProviderErrorKind::InvalidRequest
            }
        }
        500..=599 => {
            if is_stateful_unsupported_fields(fields) {
                ProviderErrorKind::StatefulUnsupported
            } else if is_expired_previous_response_id_fields(fields) {
                ProviderErrorKind::ExpiredPreviousResponseId
            } else if is_context_overflow(fields) {
                ProviderErrorKind::ContextOverflow
            } else if is_overload(fields) {
                ProviderErrorKind::Overload
            } else {
                ProviderErrorKind::Server
            }
        }
        _ => {
            if is_stateful_unsupported_fields(fields) {
                ProviderErrorKind::StatefulUnsupported
            } else if is_expired_previous_response_id_fields(fields) {
                ProviderErrorKind::ExpiredPreviousResponseId
            } else if is_context_overflow(fields) {
                ProviderErrorKind::ContextOverflow
            } else if is_content_policy(fields) {
                ProviderErrorKind::ContentPolicy
            } else if is_capability_mismatch(fields) {
                ProviderErrorKind::CapabilityMismatch
            } else {
                ProviderErrorKind::Server
            }
        }
    }
}

fn classify_stream_kind(fields: &ErrorFields) -> ProviderErrorKind {
    if is_stateful_unsupported_fields(fields) {
        ProviderErrorKind::StatefulUnsupported
    } else if is_expired_previous_response_id_fields(fields) {
        ProviderErrorKind::ExpiredPreviousResponseId
    } else if is_context_overflow(fields) {
        ProviderErrorKind::ContextOverflow
    } else if is_content_policy(fields) {
        ProviderErrorKind::ContentPolicy
    } else if is_capability_mismatch(fields) {
        ProviderErrorKind::CapabilityMismatch
    } else if is_rate_limit(fields) {
        ProviderErrorKind::RateLimit { retry_after: None }
    } else if is_auth(fields) {
        ProviderErrorKind::Auth
    } else if is_not_found(fields) {
        ProviderErrorKind::NotFound
    } else if is_overload(fields) {
        ProviderErrorKind::Overload
    } else if is_server(fields) {
        ProviderErrorKind::Server
    } else {
        ProviderErrorKind::InvalidRequest
    }
}

fn redact_known_secrets(text: &str, secrets: &[&str]) -> String {
    let filtered: Vec<&str> = secrets
        .iter()
        .copied()
        .filter(|secret| !secret.is_empty() && *secret != REDACTED && *secret != REDACTED_URL)
        .collect();
    if filtered.is_empty() {
        return text.to_owned();
    }
    match SecretRedactor::new(filtered) {
        Ok(redactor) => redactor.redact(text),
        // The filtered list is non-empty and contains no empty entries, so construction cannot
        // fail; fail closed instead of ever returning an unredacted provider error.
        Err(_) => REDACTED.to_owned(),
    }
}

fn redact_urls(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while let Some((start, scheme_len)) = find_url_start(bytes, cursor) {
        output.push_str(&text[cursor..start]);
        let mut end = start + scheme_len;
        while end < bytes.len() && !is_url_terminator(bytes[end]) {
            end += 1;
        }
        let url = &text[start..end];
        if url_is_sensitive(url) {
            output.push_str(REDACTED_URL);
        } else {
            output.push_str(url);
        }
        cursor = end;
    }
    output.push_str(&text[cursor..]);
    output
}

fn find_url_start(bytes: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut index = from;
    while index < bytes.len() {
        if bytes[index].eq_ignore_ascii_case(&b'h') {
            for scheme in [&b"https://"[..], &b"http://"[..]] {
                let end = index + scheme.len();
                if end <= bytes.len() && bytes[index..end].eq_ignore_ascii_case(scheme) {
                    return Some((index, scheme.len()));
                }
            }
        }
        index += 1;
    }
    None
}

fn is_url_terminator(byte: u8) -> bool {
    byte.is_ascii_whitespace()
        || matches!(
            byte,
            b'"' | 0x27 | b'<' | b'>' | b')' | b']' | b'}' | b',' | b';' | b'`' | b'|' | b'['
        )
}

fn url_is_sensitive(url: &str) -> bool {
    let Some((_, after_scheme)) = url.split_once("://") else {
        return false;
    };
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    if authority.contains('@') {
        return true;
    }
    let lower = url.to_ascii_lowercase();
    if lower.contains("x-amz-signature")
        || lower.contains("x-amz-credential")
        || lower.contains("x-amz-security-token")
        || lower.contains("x-goog-signature")
        || lower.contains("x-goog-credential")
    {
        return true;
    }
    let query = after_scheme
        .split_once('?')
        .map_or("", |(_, rest)| rest.split('#').next().unwrap_or_default());
    let fragment = after_scheme.split_once('#').map_or("", |(_, rest)| rest);
    for part in [query, fragment] {
        for pair in part.split('&') {
            let name = pair.split('=').next().unwrap_or_default();
            if is_sensitive_query_name(name) {
                return true;
            }
        }
    }
    false
}

fn is_sensitive_query_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "x-amz-signature"
            | "x-amz-credential"
            | "x-amz-security-token"
            | "x-amz-algorithm"
            | "x-goog-signature"
            | "x-goog-credential"
            | "x-goog-algorithm"
            | "signature"
            | "sig"
            | "token"
            | "access_token"
            | "refresh_token"
            | "id_token"
            | "api_key"
            | "apikey"
            | "api-key"
            | "key"
            | "secret"
            | "client_secret"
            | "password"
            | "passwd"
            | "auth"
            | "authorization"
            | "credential"
            | "credentials"
            | "session"
            | "sessiontoken"
    )
}

fn redact_auth_schemes(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut search_from = 0usize;
    while let Some((scheme_start, scheme_span)) = find_auth_scheme(bytes, search_from) {
        let token_start = scheme_start + scheme_span;
        let mut token_end = token_start;
        while token_end < bytes.len() && !is_token_terminator(bytes[token_end]) {
            token_end += 1;
        }
        output.push_str(&text[cursor..token_start]);
        let token = &text[token_start..token_end];
        if token.is_empty() || token == REDACTED {
            output.push_str(token);
        } else {
            output.push_str(REDACTED);
        }
        cursor = token_end;
        search_from = token_end;
    }
    output.push_str(&text[cursor..]);
    output
}

fn find_auth_scheme(bytes: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut index = from;
    while index < bytes.len() {
        for scheme in [&b"bearer"[..], &b"basic"[..]] {
            let end = index + scheme.len();
            if end < bytes.len()
                && bytes[index..end].eq_ignore_ascii_case(scheme)
                && (index == 0 || !is_word_byte(bytes[index - 1]))
                && (bytes[end] == b' ' || bytes[end] == b'\t')
            {
                let mut token_start = end;
                while token_start < bytes.len()
                    && (bytes[token_start] == b' ' || bytes[token_start] == b'\t')
                {
                    token_start += 1;
                }
                return Some((index, token_start - index));
            }
        }
        index += 1;
    }
    None
}

fn is_token_terminator(byte: u8) -> bool {
    byte.is_ascii_whitespace()
        || matches!(
            byte,
            b'"' | 0x27 | b'<' | b'>' | b')' | b']' | b'}' | b',' | b';' | b'`' | b'|' | b'['
        )
}

const SENSITIVE_NAMES: &[&str] = &[
    "x-api-key",
    "api_key",
    "api-key",
    "apikey",
    "access_token",
    "refresh_token",
    "id_token",
    "client_secret",
    "authorization",
    "credential",
    "password",
    "passwd",
    "secret",
    "token",
];

fn redact_named_values(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut search_from = 0usize;
    while search_from < bytes.len() {
        let Some((value_start, value_end, after_value)) =
            find_sensitive_value_span(bytes, search_from)
        else {
            break;
        };
        let value = &text[value_start..value_end];
        if value.is_empty()
            || value == REDACTED
            || value == REDACTED_URL
            || value == "[REDACTED"
            || value.eq_ignore_ascii_case("bearer")
            || value.eq_ignore_ascii_case("basic")
        {
            search_from = after_value;
            continue;
        }
        output.push_str(&text[cursor..value_start]);
        output.push_str(REDACTED);
        cursor = value_end;
        search_from = after_value;
    }
    output.push_str(&text[cursor..]);
    output
}

fn find_sensitive_value_span(bytes: &[u8], from: usize) -> Option<(usize, usize, usize)> {
    let mut index = from;
    while index < bytes.len() {
        for name in SENSITIVE_NAMES {
            let name_bytes = name.as_bytes();
            let name_end = index + name_bytes.len();
            if name_end <= bytes.len()
                && bytes[index..name_end].eq_ignore_ascii_case(name_bytes)
                && (index == 0 || !is_word_byte(bytes[index - 1]))
                && let Some(span) = parse_assignment_after(bytes, name_end)
            {
                return Some(span);
            }
        }
        index += 1;
    }
    None
}

fn parse_assignment_after(bytes: &[u8], mut index: usize) -> Option<(usize, usize, usize)> {
    while index < bytes.len() && (bytes[index] == b' ' || bytes[index] == b'\t') {
        index += 1;
    }
    if index < bytes.len() && (bytes[index] == b'"' || bytes[index] == 0x27) {
        index += 1;
    }
    while index < bytes.len() && (bytes[index] == b' ' || bytes[index] == b'\t') {
        index += 1;
    }
    if index >= bytes.len() || (bytes[index] != b':' && bytes[index] != b'=') {
        return None;
    }
    index += 1;
    while index < bytes.len() && (bytes[index] == b' ' || bytes[index] == b'\t') {
        index += 1;
    }
    if index >= bytes.len() {
        return None;
    }
    let first = bytes[index];
    if first == b'"' || first == 0x27 {
        let quote = first;
        index += 1;
        let value_start = index;
        let mut scan = index;
        let mut value_end = bytes.len();
        let mut after = bytes.len();
        while scan < bytes.len() {
            let byte = bytes[scan];
            if byte == b'\\' && scan + 1 < bytes.len() {
                scan += 2;
                continue;
            }
            if byte == quote {
                value_end = scan;
                after = scan + 1;
                break;
            }
            scan += 1;
        }
        Some((value_start, value_end, after))
    } else {
        let value_start = index;
        let mut scan = index;
        while scan < bytes.len() && !is_bare_value_terminator(bytes[scan]) {
            scan += 1;
        }
        if scan == value_start {
            return None;
        }
        Some((value_start, scan, scan))
    }
}

fn is_bare_value_terminator(byte: u8) -> bool {
    byte.is_ascii_whitespace()
        || matches!(
            byte,
            b'"' | 0x27 | b'<' | b'>' | b')' | b']' | b'}' | b',' | b';' | b'&' | b'|' | b'`'
        )
}

fn redact_key_patterns(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = String::with_capacity(text.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if is_token_char(bytes[index]) {
            let start = index;
            while index < bytes.len() && is_token_char(bytes[index]) {
                index += 1;
            }
            let token = &text[start..index];
            if looks_like_secret_token(token) {
                output.push_str(REDACTED);
            } else {
                output.push_str(token);
            }
        } else {
            let char_len = text[index..].chars().next().map_or(1, char::len_utf8);
            output.push_str(&text[index..index + char_len]);
            index += char_len;
        }
    }
    output
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

fn is_token_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'+' | b'/' | b'=')
}

fn looks_like_secret_token(token: &str) -> bool {
    if token == REDACTED || token == "REDACTED" || token == "REDACTED_URL" {
        return false;
    }
    let len = token.len();
    if (token.starts_with("sk-")
        || token.starts_with("sk_")
        || token.starts_with("gsk_")
        || token.starts_with("xai-")
        || token.starts_with("pplx-"))
        && len >= 10
    {
        return true;
    }
    if (token.starts_with("hf_")
        || token.starts_with("ghp_")
        || token.starts_with("gho_")
        || token.starts_with("ghu_")
        || token.starts_with("ghs_")
        || token.starts_with("github_pat_")
        || token.starts_with("glpat-")
        || token.starts_with("xoxb-")
        || token.starts_with("xoxp-")
        || token.starts_with("xoxa-")
        || token.starts_with("xoxr-")
        || token.starts_with("xoxs-"))
        && len >= 12
    {
        return true;
    }
    if (token.starts_with("AKIA") || token.starts_with("ASIA") || token.starts_with("AIza"))
        && len >= 20
    {
        return true;
    }
    token.starts_with("eyJ") && len >= 20 && token.matches('.').count() >= 2
}

#[cfg(test)]
mod tests {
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
    fn protocol_guidance_covers_empty_404_and_unsupported_parameter_without_misclassifying_expiry()
    {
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
        let repeated = with_protocol_rejection_guidance(
            unsupported,
            "/chat/completions",
            "responses",
            &[secret],
        );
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
}
