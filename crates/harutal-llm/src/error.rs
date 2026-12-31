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
            // Gateways that translate Responses to another API family, or that keep no
            // provider-side state, reject `store`/`previous_response_id` explicitly and tell
            // the client to resend the full conversation instead.
            "doesn't store",
            "does not store",
            "do not store",
            "doesn't retain",
            "does not retain",
            "doesn't persist",
            "does not persist",
            "never stores",
            "never stored",
            "not stored",
            "no stored responses",
            "requires a native responses target",
            "portable routing requires the full conversation",
            "include earlier output",
            "send prior output items",
            "use store=false",
            "store=false",
            "store: false",
            "store = false",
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
            } else {
                // A 4xx status is a client rejection even when the body's error type claims a
                // server or overload error (OpenCode answers an unknown model with HTTP 400 and
                // `type: server_error`); classifying it as transient would retry a doomed request.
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

fn is_timeout(fields: &ErrorFields) -> bool {
    let code_type = code_type_signal(fields);
    let message = lowercase(fields.message.as_deref());
    contains_any(
        &code_type,
        &[
            "timeout",
            "timed_out",
            "request_timeout",
            "gateway_timeout",
            "deadline_exceeded",
        ],
    ) || contains_any(
        &message,
        &[
            "timed out",
            "request timeout",
            "gateway timeout",
            "deadline exceeded",
        ],
    )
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
    } else if is_timeout(fields) {
        ProviderErrorKind::Timeout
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
mod tests;
