//! Streaming stateless and stateful Responses protocol adapter.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use harutal_core::content::{OpaqueProviderPayload, ProviderItem};
use harutal_core::ids::{BaseUrl, CallId, ResponseId, SessionId};
use harutal_core::llm::{
    EventStream, FinishReason, GenerateRequest, ModelCapabilities, ProviderError,
    ProviderErrorKind, ReasoningCapability, RequestProtocol, ResponsesRequestState, StreamEvent,
    UsageStats, WireToolMode,
};
use harutal_core::tools::{RUN_CODE_TOOL_NAME, RunCodeArgs};
use harutal_core::traits::{BlobReader, CancelToken};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::{Map, Value};
use tokio::sync::mpsc;

use crate::error;
use crate::sse::{MAX_STREAM_ACCUMULATED_BYTES, SseDecoder, SseEvent, SseProtocol};
use crate::wire_mapper::{
    prepare_history, responses_function_call_extra_fields, responses_input_items, responses_tools,
    tool_call_extras_item,
};

/// Maximum number of distinct tool call entries tracked for one response.
const MAX_TRACKED_TOOL_CALLS: usize = 2048;

/// Maximum number of distinct text or reasoning item keys tracked per response.
const MAX_TRACKED_ITEM_KEYS: usize = 2048;

/// Maximum byte length of one tracked identifier string.
const MAX_IDENTIFIER_BYTES: usize = 1024;

/// Maximum cumulative identifier bytes tracked for one response.
const MAX_TRACKED_IDENTIFIER_BYTES: usize = 1024 * 1024;

/// Responses generation endpoint path named in protocol guidance.
const RESPONSES_ENDPOINT: &str = "/responses";

/// Starts one streaming Responses generation request.
///
/// Pre-HTTP validation failures (protocol mismatch, unsupported reasoning effort, image
/// capability mismatch, or invalid provider history) are delivered as a single `Failed`
/// stream event. The returned stream borrows nothing after request construction, so the
/// `BlobReader` reference only covers the pre-flight image resolution.
pub(crate) fn stream_responses(
    request: GenerateRequest,
    capabilities: ModelCapabilities,
    http: reqwest::Client,
    credential: SecretString,
    timeout: Duration,
    blobs: &dyn BlobReader,
    cancel: CancelToken,
) -> Pin<Box<dyn EventStream + '_>> {
    let secret = credential.expose_secret();
    let secrets = [secret];
    let effective_output_limit = capabilities.effective_output_limit(request.output_limit);
    let ModelCapabilities {
        image_input,
        reasoning,
        tool_calling,
        ..
    } = capabilities;
    let state = match &request.protocol {
        RequestProtocol::Responses { state } => state.clone(),
        RequestProtocol::ChatCompletions => {
            let error = error::sanitize_provider_error(
                ProviderError::new(
                    ProviderErrorKind::InvalidRequest,
                    "responses adapter received a Chat Completions request",
                ),
                &secrets,
            );
            return failed_stream(error);
        }
    };

    if request.tool_mode == WireToolMode::CodeMode && !tool_calling.value {
        let message = format!(
            "model `{}` does not support tool calling required by code mode; enable tool calling in the model capability settings",
            request.origin.model
        );
        return failed_stream(error::capability_mismatch(&message, &secrets));
    }

    if let Some(level) = &request.reasoning
        && !reasoning.value.supports(level)
    {
        let message = match &reasoning.value {
            ReasoningCapability::Unsupported => format!(
                "model `{}` does not support reasoning effort `{level}`",
                request.origin.model
            ),
            ReasoningCapability::Supported { levels, .. } => {
                let supported = levels
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "reasoning level `{level}` is not supported by model `{}` (supported: {supported})",
                    request.origin.model
                )
            }
        };
        return failed_stream(error::capability_mismatch(&message, &secrets));
    }

    let prepared = match prepare_history(&request.history, image_input.value, blobs) {
        Ok(prepared) => prepared,
        Err(error) => {
            return failed_stream(error::sanitize_provider_error(error, &secrets));
        }
    };
    let input_items = match responses_input_items(&prepared, blobs) {
        Ok(items) => items,
        Err(error) => {
            return failed_stream(error::sanitize_provider_error(error, &secrets));
        }
    };

    let mut body = Map::new();
    body.insert(
        "model".to_owned(),
        Value::String(request.origin.model.to_string()),
    );
    body.insert(
        "instructions".to_owned(),
        Value::String(request.system.clone()),
    );
    body.insert("input".to_owned(), Value::Array(input_items));
    if let Some(tools) = responses_tools(request.tool_mode) {
        body.insert("tools".to_owned(), Value::Array(tools));
    }
    body.insert("parallel_tool_calls".to_owned(), Value::Bool(false));
    body.insert(
        "max_output_tokens".to_owned(),
        Value::from(effective_output_limit.get()),
    );
    if let Some(key) = &request.prompt_cache_key {
        body.insert(
            "prompt_cache_key".to_owned(),
            Value::String(key.to_string()),
        );
    }
    if let Some(level) = &request.reasoning {
        let mut reasoning = Map::new();
        reasoning.insert("effort".to_owned(), Value::String(level.to_string()));
        body.insert("reasoning".to_owned(), Value::Object(reasoning));
    }
    body.insert(
        "include".to_owned(),
        Value::Array(vec![Value::String(
            "reasoning.encrypted_content".to_owned(),
        )]),
    );
    match state {
        ResponsesRequestState::Stateless => {
            body.insert("store".to_owned(), Value::Bool(false));
        }
        ResponsesRequestState::Stateful {
            previous_response_id,
        } => {
            body.insert("store".to_owned(), Value::Bool(true));
            if let Some(previous_response_id) = previous_response_id {
                body.insert(
                    "previous_response_id".to_owned(),
                    Value::String(previous_response_id.to_string()),
                );
            }
        }
    }
    body.insert("stream".to_owned(), Value::Bool(true));

    let url = responses_url(&request.origin.base_url);
    let session_id = request.session_id;
    let (tx, rx) = mpsc::unbounded_channel();
    let task = StreamTask {
        http,
        url,
        credential,
        timeout,
        body: Value::Object(body),
        origin: request.origin,
        session_id,
        cancel,
        tx,
    };
    let driver: Pin<Box<dyn Future<Output = ()> + Send>> =
        Box::pin(async move { task.run().await });
    Box::pin(ResponsesEventStream {
        driver,
        receiver: rx,
        driver_finished: false,
    })
}

fn responses_url(base_url: &BaseUrl) -> String {
    let base = base_url.as_str();
    if base.ends_with('/') {
        format!("{base}{}", RESPONSES_ENDPOINT.trim_start_matches('/'))
    } else {
        format!("{base}{RESPONSES_ENDPOINT}")
    }
}

fn failed_stream(error: ProviderError) -> Pin<Box<dyn EventStream + 'static>> {
    Box::pin(OnceEventStream {
        event: Some(StreamEvent::Failed(error)),
    })
}

struct OnceEventStream {
    event: Option<StreamEvent>,
}

impl EventStream for OnceEventStream {
    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<StreamEvent>> {
        let this = self.get_mut();
        Poll::Ready(this.event.take())
    }
}

struct ResponsesEventStream {
    driver: Pin<Box<dyn Future<Output = ()> + Send>>,
    receiver: mpsc::UnboundedReceiver<StreamEvent>,
    driver_finished: bool,
}

impl EventStream for ResponsesEventStream {
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<StreamEvent>> {
        let this = self.get_mut();
        if !this.driver_finished {
            match this.driver.as_mut().poll(cx) {
                Poll::Ready(()) => this.driver_finished = true,
                Poll::Pending => {}
            }
        }
        match this.receiver.poll_recv(cx) {
            Poll::Ready(event) => Poll::Ready(event),
            Poll::Pending if this.driver_finished => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

struct StreamTask {
    http: reqwest::Client,
    url: String,
    credential: SecretString,
    timeout: Duration,
    body: Value,
    origin: harutal_core::content::OriginIdentity,
    session_id: Option<SessionId>,
    cancel: CancelToken,
    tx: mpsc::UnboundedSender<StreamEvent>,
}

/// Builds the Responses HTTP request with auth, SSE headers, JSON body, and any base-URL override.
fn build_responses_http_request(
    http: &reqwest::Client,
    url: &str,
    secret: &str,
    body: &Value,
    base_url: &BaseUrl,
    session_id: Option<&SessionId>,
) -> reqwest::RequestBuilder {
    let builder = http
        .post(url)
        .header("authorization", format!("Bearer {secret}"))
        .header(reqwest::header::ACCEPT, "text/event-stream")
        .json(body);
    crate::overrides::apply(builder, base_url, session_id)
}

impl StreamTask {
    async fn run(self) {
        let Self {
            http,
            url,
            credential,
            timeout,
            body,
            origin,
            session_id,
            cancel,
            tx,
        } = self;
        let secret = credential.expose_secret();
        let secrets = [secret];
        let cancel_fut = cancel.cancelled();
        tokio::pin!(cancel_fut);
        if cancel.is_cancelled() {
            emit(&tx, StreamEvent::Failed(error::cancelled()));
            return;
        }
        let request = build_responses_http_request(
            &http,
            &url,
            secret,
            &body,
            &origin.base_url,
            session_id.as_ref(),
        )
        .timeout(timeout);
        let response_result = tokio::select! {
            biased;
            () = &mut cancel_fut => {
                emit(&tx, StreamEvent::Failed(error::cancelled()));
                return;
            }
            result = request.send() => result,
        };
        let mut response = match response_result {
            Ok(response) => response,
            Err(error) => {
                let provider_error = if error.is_timeout() {
                    error::timeout("provider request timed out", &secrets)
                } else {
                    error::network_error("provider transport error", &secrets)
                };
                emit(&tx, StreamEvent::Failed(provider_error));
                return;
            }
        };
        let status = response.status();
        let continuation = body.get("previous_response_id").is_some();
        if !status.is_success() {
            let retry_after = header_value(response.headers(), "retry-after");
            let request_id = header_value(response.headers(), "x-request-id")
                .or_else(|| header_value(response.headers(), "request-id"));
            let body_text = match error::read_http_error_body(&mut response, &cancel).await {
                Ok(body) => body,
                Err(error) => {
                    emit(&tx, StreamEvent::Failed(error));
                    return;
                }
            };
            let provider_error = error::reclassify_continuation_not_found(
                error::normalize_http_error(
                    status.as_u16(),
                    &body_text,
                    retry_after.as_deref(),
                    request_id.as_deref(),
                    &secrets,
                ),
                continuation,
            );
            let provider_error =
                error::with_stateful_unsupported_guidance(provider_error, &secrets);
            let provider_error = error::with_protocol_rejection_guidance(
                provider_error,
                RESPONSES_ENDPOINT,
                "chat_completions",
                &secrets,
            );
            emit(&tx, StreamEvent::Failed(provider_error));
            return;
        }

        let mut decoder = SseDecoder::new(SseProtocol::Responses);
        let mut accumulator = ResponseAccumulator::new(origin);
        loop {
            if cancel.is_cancelled() {
                emit(&tx, StreamEvent::Failed(error::cancelled()));
                return;
            }
            let chunk_result = tokio::select! {
                biased;
                () = &mut cancel_fut => {
                    emit(&tx, StreamEvent::Failed(error::cancelled()));
                    return;
                }
                chunk = response.chunk() => chunk,
            };
            match chunk_result {
                Ok(Some(chunk)) => {
                    let events = match decoder.push_chunk(&chunk) {
                        Ok(events) => events,
                        Err(error) => {
                            emit(&tx, StreamEvent::Failed(error));
                            return;
                        }
                    };
                    for event in events {
                        let (out, terminal) = match accumulator.process(&event, &secrets) {
                            Ok(result) => result,
                            Err(error) => {
                                emit(&tx, StreamEvent::Failed(error));
                                return;
                            }
                        };
                        for stream_event in out {
                            if !emit(&tx, stream_event) {
                                return;
                            }
                        }
                        if terminal {
                            return;
                        }
                    }
                }
                Ok(None) => {
                    match decoder.finish() {
                        Ok(()) => {
                            emit(
                                &tx,
                                StreamEvent::Failed(error::stream_interrupted(
                                    "provider stream ended without a terminal event",
                                    &secrets,
                                )),
                            );
                        }
                        Err(error) => {
                            emit(&tx, StreamEvent::Failed(error));
                        }
                    }
                    return;
                }
                Err(error) => {
                    let provider_error = if error.is_timeout() {
                        error::timeout("provider stream timed out", &secrets)
                    } else {
                        error::stream_interrupted("provider stream interrupted", &secrets)
                    };
                    emit(&tx, StreamEvent::Failed(provider_error));
                    return;
                }
            }
        }
    }
}

fn emit(tx: &mpsc::UnboundedSender<StreamEvent>, event: StreamEvent) -> bool {
    tx.send(event).is_ok()
}

fn header_value(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

struct ResponseAccumulator {
    origin: harutal_core::content::OriginIdentity,
    calls: Vec<CallState>,
    text_by_item: BTreeMap<String, String>,
    reasoning_by_item: BTreeMap<String, String>,
    saw_tool_call: bool,
    accumulated_bytes: usize,
    max_accumulated_bytes: usize,
    identifier_bytes: usize,
    max_identifier_bytes: usize,
}

#[derive(Default)]
struct CallState {
    output_index: Option<u64>,
    item_id: Option<String>,
    call_id: Option<CallId>,
    name: Option<String>,
    started: bool,
    completed: bool,
    buffered_arguments: String,
    done_arguments: Option<String>,
}

impl ResponseAccumulator {
    fn new(origin: harutal_core::content::OriginIdentity) -> Self {
        Self::with_limits(
            origin,
            MAX_STREAM_ACCUMULATED_BYTES,
            MAX_TRACKED_IDENTIFIER_BYTES,
        )
    }

    #[cfg(test)]
    fn with_max_accumulated_bytes(
        origin: harutal_core::content::OriginIdentity,
        max_accumulated_bytes: usize,
    ) -> Self {
        Self::with_limits(origin, max_accumulated_bytes, MAX_TRACKED_IDENTIFIER_BYTES)
    }

    fn with_limits(
        origin: harutal_core::content::OriginIdentity,
        max_accumulated_bytes: usize,
        max_identifier_bytes: usize,
    ) -> Self {
        Self {
            origin,
            calls: Vec::new(),
            text_by_item: BTreeMap::new(),
            reasoning_by_item: BTreeMap::new(),
            saw_tool_call: false,
            accumulated_bytes: 0,
            max_accumulated_bytes,
            identifier_bytes: 0,
            max_identifier_bytes,
        }
    }

    fn process(
        &mut self,
        event: &SseEvent,
        secrets: &[&str],
    ) -> Result<(Vec<StreamEvent>, bool), ProviderError> {
        let data = event.data.trim();
        if data.is_empty() {
            return Ok((Vec::new(), false));
        }
        let value: Value = serde_json::from_str(data).map_err(|json_error| {
            parse_error(
                &format!("malformed Responses SSE JSON: {json_error}"),
                secrets,
            )
        })?;
        let Some(object) = value.as_object() else {
            return Err(parse_error(
                "Responses SSE payload must be a JSON object",
                secrets,
            ));
        };
        let event_type = object
            .get("type")
            .and_then(Value::as_str)
            .or(event.name.as_deref());
        let Some(event_type) = event_type else {
            return Ok((Vec::new(), false));
        };
        match event_type {
            "response.created" | "response.in_progress" | "response.queued" => {
                Ok((Vec::new(), false))
            }
            "response.output_item.added" => self.on_output_item_added(object, secrets),
            "response.output_item.done" => self.on_output_item_done(object, secrets),
            "response.output_text.delta" | "response.refusal.delta" => {
                let delta = required_str(object, "delta", "text delta event", secrets)?;
                if delta.is_empty() {
                    return Ok((Vec::new(), false));
                }
                let key = text_key(object, secrets)?;
                self.record_text(key, delta, secrets)?;
                Ok((vec![StreamEvent::TextDelta(delta.to_owned())], false))
            }
            "response.output_text.done" => {
                let text = object.get("text").and_then(Value::as_str).unwrap_or("");
                let key = text_key(object, secrets)?;
                let event = self.reconcile_text(key, text, secrets)?;
                Ok((event.into_iter().collect(), false))
            }
            "response.refusal.done" => {
                let text = object.get("refusal").and_then(Value::as_str).unwrap_or("");
                let key = text_key(object, secrets)?;
                let event = self.reconcile_text(key, text, secrets)?;
                Ok((event.into_iter().collect(), false))
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let delta = required_str(object, "delta", "reasoning delta event", secrets)?;
                if delta.is_empty() {
                    return Ok((Vec::new(), false));
                }
                let key = text_key(object, secrets)?;
                self.record_reasoning(key, delta, secrets)?;
                Ok((vec![StreamEvent::ReasoningDelta(delta.to_owned())], false))
            }
            "response.function_call_arguments.delta" => self.on_tool_args_delta(object, secrets),
            "response.function_call_arguments.done" => self.on_tool_args_done(object, secrets),
            "response.reasoning_summary_text.done"
            | "response.reasoning_text.done"
            | "response.content_part.added"
            | "response.content_part.done"
            | "response.reasoning_summary_part.added"
            | "response.reasoning_summary_part.done"
            | "response.output_text.annotation.added" => Ok((Vec::new(), false)),
            "response.completed" => self.on_completed(object, secrets),
            "response.incomplete" => Self::on_incomplete(object, secrets),
            "response.failed" => Self::on_failed(data, object, secrets),
            "error" => {
                let provider_error = error::normalize_stream_error(data, secrets);
                Ok((vec![StreamEvent::Failed(provider_error)], true))
            }
            _ => {
                tracing::debug!(event_type, "skipping unknown Responses SSE event");
                Ok((Vec::new(), false))
            }
        }
    }

    fn on_output_item_added(
        &mut self,
        object: &Map<String, Value>,
        secrets: &[&str],
    ) -> Result<(Vec<StreamEvent>, bool), ProviderError> {
        let item = object
            .get("item")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                parse_error("response.output_item.added missing item object", secrets)
            })?;
        let Some(item_type) = item.get("type").and_then(Value::as_str) else {
            return Ok((Vec::new(), false));
        };
        if item_type != "function_call" {
            return Ok((Vec::new(), false));
        }
        let output_index = object.get("output_index").and_then(Value::as_u64);
        let item_id = item.get("id").and_then(Value::as_str);
        let name = item.get("name").and_then(Value::as_str);
        if let Some(name) = name {
            check_identifier_len(name, "function_call name", secrets)?;
            if name != RUN_CODE_TOOL_NAME {
                return Err(unknown_tool_error(name, secrets));
            }
        }
        let raw_call_id = item.get("call_id").and_then(Value::as_str);
        let call_id = match raw_call_id {
            Some(raw) => Some(parse_call_id(Some(raw), secrets)?),
            None => None,
        };
        let index = self.find_or_create_call(output_index, item_id, secrets)?;
        if let Some(name) = name
            && self.calls[index].name.is_none()
        {
            reserve_identifier(
                &mut self.identifier_bytes,
                self.max_identifier_bytes,
                name,
                secrets,
            )?;
        }
        if let Some(call_id) = &call_id {
            if let Some(existing) = &self.calls[index].call_id {
                if existing != call_id {
                    return Err(parse_error("conflicting function_call call_id", secrets));
                }
            } else if let Some(raw) = raw_call_id {
                reserve_identifier(
                    &mut self.identifier_bytes,
                    self.max_identifier_bytes,
                    raw,
                    secrets,
                )?;
            }
        }
        let state = &mut self.calls[index];
        if let Some(name) = name {
            state.name = Some(name.to_owned());
        }
        if let Some(call_id) = call_id {
            if state
                .call_id
                .as_ref()
                .is_some_and(|existing| existing != &call_id)
            {
                return Err(parse_error("conflicting function_call call_id", secrets));
            }
            state.call_id = Some(call_id);
        }
        let mut out = Vec::new();
        if !state.started
            && let (Some(call_id), Some(name)) = (state.call_id.clone(), state.name.clone())
            && name == RUN_CODE_TOOL_NAME
        {
            state.started = true;
            out.push(StreamEvent::ToolCallStart {
                id: call_id.clone(),
            });
            let buffered = std::mem::take(&mut state.buffered_arguments);
            if !buffered.is_empty() {
                out.push(StreamEvent::ToolCallArgsDelta {
                    id: call_id.clone(),
                    delta: buffered,
                });
            }
        }
        Ok((out, false))
    }

    fn on_output_item_done(
        &mut self,
        object: &Map<String, Value>,
        secrets: &[&str],
    ) -> Result<(Vec<StreamEvent>, bool), ProviderError> {
        let item_value = object
            .get("item")
            .ok_or_else(|| parse_error("response.output_item.done missing item", secrets))?;
        let item = item_value.as_object().ok_or_else(|| {
            parse_error("response.output_item.done item must be an object", secrets)
        })?;
        let Some(item_type) = item.get("type").and_then(Value::as_str) else {
            return Ok((Vec::new(), false));
        };
        match item_type {
            "function_call" => self.on_function_call_done(item, object, secrets),
            "message" => {
                let mut out = Vec::new();
                let full_text = message_text(item);
                let key = item_text_key(item, object, secrets)?;
                if let Some(event) = self.reconcile_text(key, &full_text, secrets)? {
                    out.push(event);
                }
                if item.get("role").and_then(Value::as_str) == Some("assistant") {
                    reserve_accumulated(
                        &mut self.accumulated_bytes,
                        self.max_accumulated_bytes,
                        item_value.to_string().len(),
                        secrets,
                    )?;
                    out.push(StreamEvent::ItemDone(ProviderItem {
                        origin: self.origin.clone(),
                        payload: OpaqueProviderPayload::from(item_value.clone()),
                    }));
                }
                Ok((out, false))
            }
            "reasoning" => {
                let mut out = Vec::new();
                let full_text = reasoning_text(item);
                let key = item_text_key(item, object, secrets)?;
                if let Some(event) = self.reconcile_reasoning(key, &full_text, secrets)? {
                    out.push(event);
                }
                reserve_accumulated(
                    &mut self.accumulated_bytes,
                    self.max_accumulated_bytes,
                    item_value.to_string().len(),
                    secrets,
                )?;
                out.push(StreamEvent::ItemDone(ProviderItem {
                    origin: self.origin.clone(),
                    payload: OpaqueProviderPayload::from(item_value.clone()),
                }));
                Ok((out, false))
            }
            other => {
                tracing::debug!(item_type = other, "skipping unknown Responses output item");
                Ok((Vec::new(), false))
            }
        }
    }

    fn on_function_call_done(
        &mut self,
        item: &Map<String, Value>,
        object: &Map<String, Value>,
        secrets: &[&str],
    ) -> Result<(Vec<StreamEvent>, bool), ProviderError> {
        let output_index = object.get("output_index").and_then(Value::as_u64);
        let item_id = item.get("id").and_then(Value::as_str);
        let index = self.find_or_create_call(output_index, item_id, secrets)?;
        if self.calls[index].completed {
            return Err(parse_error("duplicate function_call item", secrets));
        }
        let raw_call_id = item.get("call_id").and_then(Value::as_str);
        let call_id = parse_call_id(raw_call_id, secrets)?;
        let name = required_str(item, "name", "function_call item", secrets)?;
        check_identifier_len(name, "function_call name", secrets)?;
        if name != RUN_CODE_TOOL_NAME {
            return Err(unknown_tool_error(name, secrets));
        }
        let arguments = match item.get("arguments").and_then(Value::as_str) {
            Some(arguments) => arguments.to_owned(),
            None => self.calls[index]
                .done_arguments
                .clone()
                .ok_or_else(|| parse_error("function_call item is missing arguments", secrets))?,
        };
        reserve_accumulated(
            &mut self.accumulated_bytes,
            self.max_accumulated_bytes,
            arguments.len(),
            secrets,
        )?;
        let args: RunCodeArgs = serde_json::from_str(&arguments).map_err(|json_error| {
            parse_error(
                &format!("malformed run_code arguments: {json_error}"),
                secrets,
            )
        })?;
        if let Some(existing) = &self.calls[index].call_id {
            if existing != &call_id {
                return Err(parse_error("conflicting function_call call_id", secrets));
            }
        } else if let Some(raw) = raw_call_id {
            reserve_identifier(
                &mut self.identifier_bytes,
                self.max_identifier_bytes,
                raw,
                secrets,
            )?;
        }
        if self.calls[index].name.is_none() {
            reserve_identifier(
                &mut self.identifier_bytes,
                self.max_identifier_bytes,
                name,
                secrets,
            )?;
        }
        let state = &mut self.calls[index];
        let mut out = Vec::new();
        if !state.started {
            state.started = true;
            state.call_id = Some(call_id.clone());
            out.push(StreamEvent::ToolCallStart {
                id: call_id.clone(),
            });
            let buffered = std::mem::take(&mut state.buffered_arguments);
            if !buffered.is_empty() {
                out.push(StreamEvent::ToolCallArgsDelta {
                    id: call_id.clone(),
                    delta: buffered,
                });
            }
        } else if state.call_id.as_ref() != Some(&call_id) {
            state.call_id = Some(call_id.clone());
        }
        state.completed = true;
        state.name = Some(name.to_owned());
        self.saw_tool_call = true;
        if let Some(item) = tool_call_extras_item(
            &self.origin,
            call_id.as_ref(),
            &responses_function_call_extra_fields(item),
        ) {
            out.push(StreamEvent::ItemDone(item));
        }
        out.push(StreamEvent::ToolCallDone { id: call_id, args });
        Ok((out, false))
    }

    fn on_tool_args_delta(
        &mut self,
        object: &Map<String, Value>,
        secrets: &[&str],
    ) -> Result<(Vec<StreamEvent>, bool), ProviderError> {
        let delta = required_str(
            object,
            "delta",
            "function_call_arguments.delta event",
            secrets,
        )?;
        if delta.is_empty() {
            return Ok((Vec::new(), false));
        }
        let output_index = object.get("output_index").and_then(Value::as_u64);
        let item_id = object.get("item_id").and_then(Value::as_str);
        let index = self.find_or_create_call(output_index, item_id, secrets)?;
        reserve_accumulated(
            &mut self.accumulated_bytes,
            self.max_accumulated_bytes,
            delta.len(),
            secrets,
        )?;
        let state = &mut self.calls[index];
        if state.started {
            let id = state
                .call_id
                .clone()
                .ok_or_else(|| parse_error("function call is missing call_id", secrets))?;
            Ok((
                vec![StreamEvent::ToolCallArgsDelta {
                    id,
                    delta: delta.to_owned(),
                }],
                false,
            ))
        } else {
            state.buffered_arguments.push_str(delta);
            Ok((Vec::new(), false))
        }
    }

    fn on_tool_args_done(
        &mut self,
        object: &Map<String, Value>,
        secrets: &[&str],
    ) -> Result<(Vec<StreamEvent>, bool), ProviderError> {
        let arguments = required_str(
            object,
            "arguments",
            "function_call_arguments.done event",
            secrets,
        )?;
        let output_index = object.get("output_index").and_then(Value::as_u64);
        let item_id = object.get("item_id").and_then(Value::as_str);
        let index = self.find_or_create_call(output_index, item_id, secrets)?;
        reserve_accumulated(
            &mut self.accumulated_bytes,
            self.max_accumulated_bytes,
            arguments.len(),
            secrets,
        )?;
        self.calls[index].done_arguments = Some(arguments.to_owned());
        Ok((Vec::new(), false))
    }

    fn on_completed(
        &self,
        object: &Map<String, Value>,
        secrets: &[&str],
    ) -> Result<(Vec<StreamEvent>, bool), ProviderError> {
        let response = object
            .get("response")
            .and_then(Value::as_object)
            .ok_or_else(|| parse_error("response.completed missing response object", secrets))?;
        let usage = parse_usage(response, secrets)?;
        let response_id = parse_response_id(response.get("id"), secrets)?;
        let mut out = Vec::new();
        if let Some(usage) = usage {
            out.push(StreamEvent::Usage(usage));
        }
        let finish_reason = if self.saw_tool_call {
            FinishReason::ToolCalls
        } else {
            FinishReason::Stop
        };
        out.push(StreamEvent::Completed {
            finish_reason,
            response_id,
        });
        Ok((out, true))
    }

    fn on_incomplete(
        object: &Map<String, Value>,
        secrets: &[&str],
    ) -> Result<(Vec<StreamEvent>, bool), ProviderError> {
        let response = object
            .get("response")
            .and_then(Value::as_object)
            .ok_or_else(|| parse_error("response.incomplete missing response object", secrets))?;
        let usage = parse_usage(response, secrets)?;
        let reason = response
            .get("incomplete_details")
            .and_then(Value::as_object)
            .and_then(|details| details.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or("incomplete")
            .to_owned();
        let mut out = Vec::new();
        if let Some(usage) = usage {
            out.push(StreamEvent::Usage(usage));
        }
        out.push(StreamEvent::Incomplete { reason });
        Ok((out, true))
    }

    fn on_failed(
        data: &str,
        object: &Map<String, Value>,
        secrets: &[&str],
    ) -> Result<(Vec<StreamEvent>, bool), ProviderError> {
        let mut out = Vec::new();
        if let Some(response) = object.get("response").and_then(Value::as_object)
            && let Some(usage) = parse_usage(response, secrets)?
        {
            out.push(StreamEvent::Usage(usage));
        }
        let provider_error = error::normalize_stream_error(data, secrets);
        out.push(StreamEvent::Failed(provider_error));
        Ok((out, true))
    }

    fn find_or_create_call(
        &mut self,
        output_index: Option<u64>,
        item_id: Option<&str>,
        secrets: &[&str],
    ) -> Result<usize, ProviderError> {
        if let Some(item_id) = item_id {
            check_identifier_len(item_id, "output item id", secrets)?;
        }
        if let Some(index) = self.calls.iter().position(|state| {
            (output_index.is_some() && state.output_index == output_index)
                || (item_id.is_some() && state.item_id.as_deref() == item_id)
        }) {
            if let Some(item_id) = item_id
                && self.calls[index].item_id.is_none()
            {
                reserve_identifier(
                    &mut self.identifier_bytes,
                    self.max_identifier_bytes,
                    item_id,
                    secrets,
                )?;
            }
            let state = &mut self.calls[index];
            if state.output_index.is_none() {
                state.output_index = output_index;
            }
            if state.item_id.is_none() {
                state.item_id = item_id.map(str::to_owned);
            }
            return Ok(index);
        }
        if self.calls.len() >= MAX_TRACKED_TOOL_CALLS {
            return Err(error::stream_interrupted(
                &format!(
                    "responses response exceeds the {MAX_TRACKED_TOOL_CALLS} tracked tool call limit"
                ),
                secrets,
            ));
        }
        if let Some(item_id) = item_id {
            reserve_identifier(
                &mut self.identifier_bytes,
                self.max_identifier_bytes,
                item_id,
                secrets,
            )?;
        }
        let index = self.calls.len();
        self.calls.push(CallState {
            output_index,
            item_id: item_id.map(str::to_owned),
            ..CallState::default()
        });
        Ok(index)
    }

    fn record_text(
        &mut self,
        key: Option<String>,
        delta: &str,
        secrets: &[&str],
    ) -> Result<(), ProviderError> {
        if delta.is_empty() {
            return Ok(());
        }
        reserve_accumulated(
            &mut self.accumulated_bytes,
            self.max_accumulated_bytes,
            delta.len(),
            secrets,
        )?;
        if let Some(key) = key {
            if !self.text_by_item.contains_key(&key) {
                if self.text_by_item.len() >= MAX_TRACKED_ITEM_KEYS {
                    return Err(error::stream_interrupted(
                        &format!(
                            "responses response exceeds the {MAX_TRACKED_ITEM_KEYS} tracked text item limit"
                        ),
                        secrets,
                    ));
                }
                reserve_identifier(
                    &mut self.identifier_bytes,
                    self.max_identifier_bytes,
                    &key,
                    secrets,
                )?;
            }
            self.text_by_item.entry(key).or_default().push_str(delta);
        }
        Ok(())
    }

    fn record_reasoning(
        &mut self,
        key: Option<String>,
        delta: &str,
        secrets: &[&str],
    ) -> Result<(), ProviderError> {
        if delta.is_empty() {
            return Ok(());
        }
        reserve_accumulated(
            &mut self.accumulated_bytes,
            self.max_accumulated_bytes,
            delta.len(),
            secrets,
        )?;
        if let Some(key) = key {
            if !self.reasoning_by_item.contains_key(&key) {
                if self.reasoning_by_item.len() >= MAX_TRACKED_ITEM_KEYS {
                    return Err(error::stream_interrupted(
                        &format!(
                            "responses response exceeds the {MAX_TRACKED_ITEM_KEYS} tracked reasoning item limit"
                        ),
                        secrets,
                    ));
                }
                reserve_identifier(
                    &mut self.identifier_bytes,
                    self.max_identifier_bytes,
                    &key,
                    secrets,
                )?;
            }
            self.reasoning_by_item
                .entry(key)
                .or_default()
                .push_str(delta);
        }
        Ok(())
    }

    fn reconcile_text(
        &mut self,
        key: Option<String>,
        full_text: &str,
        secrets: &[&str],
    ) -> Result<Option<StreamEvent>, ProviderError> {
        let Some(key) = key else {
            return Ok(None);
        };
        if full_text.is_empty() {
            return Ok(None);
        }
        let streamed = self.text_by_item.get(&key).map_or("", String::as_str);
        let remainder = if streamed.is_empty() {
            full_text
        } else {
            let Some(remainder) = full_text.strip_prefix(streamed) else {
                return Ok(None);
            };
            remainder
        };
        if remainder.is_empty() {
            return Ok(None);
        }
        reserve_accumulated(
            &mut self.accumulated_bytes,
            self.max_accumulated_bytes,
            remainder.len(),
            secrets,
        )?;
        if !self.text_by_item.contains_key(&key) {
            if self.text_by_item.len() >= MAX_TRACKED_ITEM_KEYS {
                return Err(error::stream_interrupted(
                    &format!(
                        "responses response exceeds the {MAX_TRACKED_ITEM_KEYS} tracked text item limit"
                    ),
                    secrets,
                ));
            }
            reserve_identifier(
                &mut self.identifier_bytes,
                self.max_identifier_bytes,
                &key,
                secrets,
            )?;
        }
        self.text_by_item
            .entry(key)
            .or_default()
            .push_str(remainder);
        Ok(Some(StreamEvent::TextDelta(remainder.to_owned())))
    }

    fn reconcile_reasoning(
        &mut self,
        key: Option<String>,
        full_text: &str,
        secrets: &[&str],
    ) -> Result<Option<StreamEvent>, ProviderError> {
        let Some(key) = key else {
            return Ok(None);
        };
        if full_text.is_empty() {
            return Ok(None);
        }
        let streamed = self.reasoning_by_item.get(&key).map_or("", String::as_str);
        let remainder = if streamed.is_empty() {
            full_text
        } else {
            let Some(remainder) = full_text.strip_prefix(streamed) else {
                return Ok(None);
            };
            remainder
        };
        if remainder.is_empty() {
            return Ok(None);
        }
        reserve_accumulated(
            &mut self.accumulated_bytes,
            self.max_accumulated_bytes,
            remainder.len(),
            secrets,
        )?;
        if !self.reasoning_by_item.contains_key(&key) {
            if self.reasoning_by_item.len() >= MAX_TRACKED_ITEM_KEYS {
                return Err(error::stream_interrupted(
                    &format!(
                        "responses response exceeds the {MAX_TRACKED_ITEM_KEYS} tracked reasoning item limit"
                    ),
                    secrets,
                ));
            }
            reserve_identifier(
                &mut self.identifier_bytes,
                self.max_identifier_bytes,
                &key,
                secrets,
            )?;
        }
        self.reasoning_by_item
            .entry(key)
            .or_default()
            .push_str(remainder);
        Ok(Some(StreamEvent::ReasoningDelta(remainder.to_owned())))
    }
}

fn text_key(
    object: &Map<String, Value>,
    secrets: &[&str],
) -> Result<Option<String>, ProviderError> {
    if let Some(index) = object.get("output_index").and_then(Value::as_u64) {
        return Ok(Some(format!("index:{index}")));
    }
    match object.get("item_id").and_then(Value::as_str) {
        Some(item_id) => {
            check_identifier_len(item_id, "output item id", secrets)?;
            Ok(Some(format!("id:{item_id}")))
        }
        None => Ok(None),
    }
}

fn item_text_key(
    item: &Map<String, Value>,
    object: &Map<String, Value>,
    secrets: &[&str],
) -> Result<Option<String>, ProviderError> {
    if let Some(index) = object.get("output_index").and_then(Value::as_u64) {
        return Ok(Some(format!("index:{index}")));
    }
    match item.get("id").and_then(Value::as_str) {
        Some(item_id) => {
            check_identifier_len(item_id, "output item id", secrets)?;
            Ok(Some(format!("id:{item_id}")))
        }
        None => Ok(None),
    }
}

fn message_text(item: &Map<String, Value>) -> String {
    let mut text = String::new();
    if let Some(parts) = item.get("content").and_then(Value::as_array) {
        for part in parts {
            let Some(part) = part.as_object() else {
                continue;
            };
            match part.get("type").and_then(Value::as_str) {
                Some("output_text") => {
                    if let Some(chunk) = part.get("text").and_then(Value::as_str) {
                        text.push_str(chunk);
                    }
                }
                Some("refusal") => {
                    if let Some(chunk) = part.get("refusal").and_then(Value::as_str) {
                        text.push_str(chunk);
                    }
                }
                _ => {}
            }
        }
    }
    text
}

fn reasoning_text(item: &Map<String, Value>) -> String {
    let mut text = String::new();
    for field in ["summary", "content"] {
        if let Some(parts) = item.get(field).and_then(Value::as_array) {
            for part in parts {
                if let Some(chunk) = part.get("text").and_then(Value::as_str) {
                    text.push_str(chunk);
                }
            }
        }
    }
    text
}

fn required_str<'a>(
    object: &'a Map<String, Value>,
    key: &str,
    what: &str,
    secrets: &[&str],
) -> Result<&'a str, ProviderError> {
    object
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| parse_error(&format!("{what} is missing `{key}`"), secrets))
}

fn parse_usage(
    response: &Map<String, Value>,
    secrets: &[&str],
) -> Result<Option<UsageStats>, ProviderError> {
    let Some(usage) = response.get("usage") else {
        return Ok(None);
    };
    if usage.is_null() {
        return Ok(None);
    }
    let usage = usage
        .as_object()
        .ok_or_else(|| parse_error("response usage must be an object", secrets))?;
    let input_tokens = usage
        .get("input_tokens")
        .and_then(Value::as_u64)
        .ok_or_else(|| parse_error("usage.input_tokens must be an unsigned integer", secrets))?;
    let output_tokens = usage
        .get("output_tokens")
        .and_then(Value::as_u64)
        .ok_or_else(|| parse_error("usage.output_tokens must be an unsigned integer", secrets))?;
    let cached_input_tokens = optional_u64(
        usage
            .get("input_tokens_details")
            .and_then(Value::as_object)
            .and_then(|details| details.get("cached_tokens")),
        "input_tokens_details.cached_tokens",
        secrets,
    )?;
    let reasoning_tokens = optional_u64(
        usage
            .get("output_tokens_details")
            .and_then(Value::as_object)
            .and_then(|details| details.get("reasoning_tokens")),
        "output_tokens_details.reasoning_tokens",
        secrets,
    )?;
    Ok(Some(UsageStats {
        input_tokens,
        output_tokens,
        reasoning_tokens,
        cached_input_tokens,
    }))
}

fn optional_u64(
    value: Option<&Value>,
    field: &str,
    secrets: &[&str],
) -> Result<Option<u64>, ProviderError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_u64().map(Some).ok_or_else(|| {
            parse_error(
                &format!("usage.{field} must be an unsigned integer"),
                secrets,
            )
        }),
    }
}

fn parse_response_id(
    value: Option<&Value>,
    secrets: &[&str],
) -> Result<Option<ResponseId>, ProviderError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            if raw.is_empty() {
                return Err(parse_error("response id must not be empty", secrets));
            }
            check_identifier_len(raw, "response id", secrets)?;
            ResponseId::try_new(raw.clone())
                .map(Some)
                .map_err(|error| parse_error(&format!("invalid response id: {error}"), secrets))
        }
        Some(_) => Err(parse_error("response id must be a string", secrets)),
    }
}

fn parse_call_id(raw: Option<&str>, secrets: &[&str]) -> Result<CallId, ProviderError> {
    match raw {
        Some(raw) if !raw.is_empty() => {
            check_identifier_len(raw, "function call id", secrets)?;
            CallId::try_new(raw.to_owned()).map_err(|error| {
                parse_error(&format!("invalid function call id: {error}"), secrets)
            })
        }
        Some(_) => Err(parse_error("function call id must not be empty", secrets)),
        None => Err(parse_error(
            "function_call item is missing call_id",
            secrets,
        )),
    }
}

fn unknown_tool_error(name: &str, secrets: &[&str]) -> ProviderError {
    parse_error(
        &format!("unknown tool name `{name}`; only `{RUN_CODE_TOOL_NAME}` is supported"),
        secrets,
    )
}

/// Reserves cumulative text/reasoning/tool-argument buffer bytes before appending.
fn reserve_accumulated(
    accumulated_bytes: &mut usize,
    max_accumulated_bytes: usize,
    additional: usize,
    secrets: &[&str],
) -> Result<(), ProviderError> {
    let new_total = accumulated_bytes.saturating_add(additional);
    if new_total > max_accumulated_bytes {
        return Err(error::stream_interrupted(
            &format!(
                "responses response exceeds the {max_accumulated_bytes} byte accumulation limit"
            ),
            secrets,
        ));
    }
    *accumulated_bytes = new_total;
    Ok(())
}

/// Rejects one identifier string longer than [`MAX_IDENTIFIER_BYTES`].
fn check_identifier_len(
    identifier: &str,
    what: &str,
    secrets: &[&str],
) -> Result<(), ProviderError> {
    if identifier.len() > MAX_IDENTIFIER_BYTES {
        return Err(parse_error(
            &format!("{what} exceeds the {MAX_IDENTIFIER_BYTES} byte identifier limit"),
            secrets,
        ));
    }
    Ok(())
}

/// Reserves cumulative tracked identifier bytes before retaining an identifier.
fn reserve_identifier(
    identifier_bytes: &mut usize,
    max_identifier_bytes: usize,
    identifier: &str,
    secrets: &[&str],
) -> Result<(), ProviderError> {
    let new_total = identifier_bytes.saturating_add(identifier.len());
    if new_total > max_identifier_bytes {
        return Err(error::stream_interrupted(
            &format!("responses response exceeds the {max_identifier_bytes} byte identifier limit"),
            secrets,
        ));
    }
    *identifier_bytes = new_total;
    Ok(())
}

fn parse_error(message: &str, secrets: &[&str]) -> ProviderError {
    error::parse_error(message, secrets)
}

#[cfg(test)]
mod tests;
