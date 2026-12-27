//! Streaming stateless and stateful Responses protocol adapter.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use harutal_core::content::{OpaqueProviderPayload, ProviderItem};
use harutal_core::ids::{BaseUrl, CallId, ResponseId};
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
use crate::wire_mapper::{prepare_history, responses_input_items, responses_tools};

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
    let (tx, rx) = mpsc::unbounded_channel();
    let task = StreamTask {
        http,
        url,
        credential,
        body: Value::Object(body),
        origin: request.origin,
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
    body: Value,
    origin: harutal_core::content::OriginIdentity,
    cancel: CancelToken,
    tx: mpsc::UnboundedSender<StreamEvent>,
}

impl StreamTask {
    async fn run(self) {
        let Self {
            http,
            url,
            credential,
            body,
            origin,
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
        let request = http
            .post(&url)
            .header("authorization", format!("Bearer {secret}"))
            .json(&body);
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
mod tests {
    use super::*;

    use std::num::{NonZeroU32, NonZeroU64};
    use std::time::Duration;

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use harutal_core::content::{
        AssistantPart, ImageMediaType, ImageRef, OriginIdentity, UserContentPart,
    };
    use harutal_core::error::ImageError;
    use harutal_core::ids::{
        ApiProtocol, ModelId, PromptCacheKey, ProviderId, ReasoningLevel, Sha256Digest,
    };
    use harutal_core::llm::{HistoryItem, Resolved};
    use harutal_core::tools::OuterRunCodeCall;
    use serde_json::json;

    use crate::test_support::{MockOpenAiServer, MockResponse};

    const TEST_CREDENTIAL: &str = "test-key";

    struct FakeBlobs {
        bytes: Vec<u8>,
    }

    impl BlobReader for FakeBlobs {
        fn read_blob(&self, _digest: &Sha256Digest) -> Result<Vec<u8>, ImageError> {
            Ok(self.bytes.clone())
        }
    }

    fn test_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("test HTTP client builds")
    }

    fn origin(base_url: &str) -> OriginIdentity {
        OriginIdentity {
            provider: ProviderId::try_new("test-provider".to_owned()).unwrap(),
            base_url: BaseUrl::parse(base_url).unwrap(),
            model: ModelId::try_new("test-model".to_owned()).unwrap(),
            api: ApiProtocol::Responses,
            prompt_sha256: Sha256Digest::from_bytes(b"system prompt"),
            sdk_sha256: Sha256Digest::from_bytes(b"sdk"),
        }
    }

    fn request(
        origin: OriginIdentity,
        protocol: RequestProtocol,
        history: Vec<HistoryItem>,
    ) -> GenerateRequest {
        GenerateRequest {
            origin,
            protocol,
            system: "You are Harutal.".to_owned(),
            history,
            tool_mode: harutal_core::llm::WireToolMode::CodeMode,
            reasoning: None,
            output_limit: NonZeroU64::new(1024).unwrap(),
            prompt_cache_key: None,
        }
    }

    fn stateless() -> RequestProtocol {
        RequestProtocol::Responses {
            state: ResponsesRequestState::Stateless,
        }
    }

    fn stateful(previous_response_id: Option<&str>) -> RequestProtocol {
        RequestProtocol::Responses {
            state: ResponsesRequestState::Stateful {
                previous_response_id: previous_response_id
                    .map(|id| ResponseId::try_new(id.to_owned()).unwrap()),
            },
        }
    }

    fn user_text(text: &str) -> HistoryItem {
        HistoryItem::User {
            content: vec![UserContentPart::Text {
                text: text.to_owned(),
            }],
        }
    }

    fn image_ref() -> ImageRef {
        ImageRef {
            sha256: Sha256Digest::from_bytes(b"image-bytes"),
            media_type: ImageMediaType::Png,
            bytes: NonZeroU64::new(4).unwrap(),
            width: NonZeroU32::new(1).unwrap(),
            height: NonZeroU32::new(1).unwrap(),
            name: Some("shot.png".to_owned()),
        }
    }

    fn call(call_id: &str, code: &str) -> OuterRunCodeCall {
        OuterRunCodeCall {
            call_id: CallId::try_new(call_id.to_owned()).unwrap(),
            args: RunCodeArgs {
                code: code.to_owned(),
                timeout: None,
            },
        }
    }

    fn provider_item(origin: &OriginIdentity, payload: Value) -> ProviderItem {
        ProviderItem {
            origin: origin.clone(),
            payload: OpaqueProviderPayload::from(payload),
        }
    }

    fn frame(event: &str, data: Value) -> String {
        let rendered = data.to_string();
        drop(data);
        format!("event: {event}\ndata: {rendered}\n\n")
    }

    fn completed_sse(id: &str, usage: Option<Value>) -> String {
        let mut response = json!({"id": id, "status": "completed"});
        if let Some(usage) = usage {
            response["usage"] = usage;
        }
        frame(
            "response.completed",
            json!({"type": "response.completed", "response": response}),
        )
    }

    async fn collect_events(mut stream: Pin<Box<dyn EventStream + '_>>) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        while let Some(event) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
            events.push(event);
        }
        events
    }

    async fn run_request(
        request: GenerateRequest,
        capabilities: ModelCapabilities,
        blobs: &dyn BlobReader,
    ) -> Vec<StreamEvent> {
        let stream = stream_responses(
            request,
            capabilities,
            test_client(),
            SecretString::from(TEST_CREDENTIAL),
            blobs,
            CancelToken::new(),
        );
        tokio::time::timeout(Duration::from_secs(5), collect_events(stream))
            .await
            .expect("stream completes before timeout")
    }

    fn default_blobs() -> FakeBlobs {
        FakeBlobs { bytes: Vec::new() }
    }

    #[test]
    fn responses_url_joins_base_url() {
        assert_eq!(
            responses_url(&BaseUrl::parse("https://api.example.com/v1").unwrap()),
            "https://api.example.com/v1/responses"
        );
        assert_eq!(
            responses_url(&BaseUrl::parse("https://api.example.com/").unwrap()),
            "https://api.example.com/responses"
        );
    }

    #[tokio::test]
    async fn recorded_fixture_reasoning_tool_streams_expected_events() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let fixture = include_str!("../tests/fixtures/responses_reasoning_tool.sse");
        server.push("/v1/responses", MockResponse::sse(fixture));
        let origin = origin(&server.base_url());
        let req = request(origin.clone(), stateless(), vec![user_text("run it")]);
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;

        let reasoning_payload = json!({
            "id": "reason_offline",
            "type": "reasoning",
            "summary": [],
            "encrypted_content": "offline-encrypted-fixture"
        });
        let expected = vec![
            StreamEvent::ItemDone(provider_item(&origin, reasoning_payload)),
            StreamEvent::ToolCallStart {
                id: CallId::try_new("call_offline".to_owned()).unwrap(),
            },
            StreamEvent::ToolCallArgsDelta {
                id: CallId::try_new("call_offline".to_owned()).unwrap(),
                delta: "{\"code\":\"return 42\"}".to_owned(),
            },
            StreamEvent::ToolCallDone {
                id: CallId::try_new("call_offline".to_owned()).unwrap(),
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
                response_id: Some(ResponseId::try_new("resp_offline_tool".to_owned()).unwrap()),
            },
        ];
        assert_eq!(events, expected);

        let captured = server.captured_requests();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].path, "/v1/responses");
        let body = captured[0].json().unwrap();
        assert_eq!(body["model"], "test-model");
        assert_eq!(body["instructions"], "You are Harutal.");
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
        assert_eq!(body["parallel_tool_calls"], false);
        assert_eq!(body["max_output_tokens"], 1024);
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert!(body.get("previous_response_id").is_none());
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["name"], "run_code");
        assert_eq!(body["input"][0]["role"], "user");
        assert_eq!(body["input"][0]["content"][0]["type"], "input_text");
    }

    #[tokio::test]
    async fn stateless_full_history_replays_provider_items_and_reconstructs_tools() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        server.push(
            "/v1/responses",
            MockResponse::sse(&completed_sse(
                "resp_text",
                Some(json!({"input_tokens": 5, "output_tokens": 2})),
            )),
        );
        let origin = origin(&server.base_url());
        let reasoning = json!({"id": "rs_1", "type": "reasoning", "encrypted_content": "enc"});
        let message_item = json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "phase": "final_answer",
            "content": [{"type": "output_text", "text": "answer"}]
        });
        let history = vec![
            user_text("u1"),
            HistoryItem::Assistant {
                content: vec![AssistantPart::Text {
                    text: "answer".to_owned(),
                }],
                provider_items: vec![
                    provider_item(&origin, reasoning.clone()),
                    provider_item(&origin, message_item.clone()),
                ],
                tool_calls: vec![call("call_1", "print(1)")],
            },
            HistoryItem::ToolResult {
                call_id: CallId::try_new("call_1".to_owned()).unwrap(),
                content: "result text".to_owned(),
                suffix_notices: vec!["note".to_owned()],
            },
            user_text("u2"),
        ];
        let req = request(origin, stateless(), history);
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::Completed { response_id: Some(id), .. } if id.as_ref() == "resp_text"
        )));

        let captured = server.captured_requests();
        assert_eq!(captured.len(), 1);
        let body = captured[0].json().unwrap();
        assert_eq!(body["store"], false);
        assert!(body.get("previous_response_id").is_none());
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 6);
        assert_eq!(input[0]["type"], "message");
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[1], reasoning);
        assert_eq!(input[2], message_item);
        assert_eq!(input[3]["type"], "function_call");
        assert_eq!(input[3]["call_id"], "call_1");
        assert_eq!(input[3]["name"], "run_code");
        let arguments: RunCodeArgs =
            serde_json::from_str(input[3]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(arguments.code, "print(1)");
        assert_eq!(input[4]["type"], "function_call_output");
        assert_eq!(input[4]["call_id"], "call_1");
        assert_eq!(
            input[4]["output"],
            "result text\n<harutal-runtime>\nnote\n</harutal-runtime>"
        );
        assert_eq!(input[5]["role"], "user");
        assert_eq!(input[5]["content"][0]["text"], "u2");
    }

    #[tokio::test]
    async fn text_deltas_and_message_item_are_emitted_once() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let message_item = json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [{"type": "output_text", "text": "Hello world"}]
        });
        let mut sse = String::new();
        sse.push_str(&frame("response.output_text.delta", json!({"type": "response.output_text.delta", "item_id": "msg_1", "output_index": 0, "delta": "Hello "})));
        sse.push_str(&frame("response.output_text.delta", json!({"type": "response.output_text.delta", "item_id": "msg_1", "output_index": 0, "delta": "world"})));
        sse.push_str(&frame(
            "response.output_item.done",
            json!({"type": "response.output_item.done", "output_index": 0, "item": message_item}),
        ));
        sse.push_str(&completed_sse("resp_text", None));
        server.push("/v1/responses", MockResponse::sse(&sse));
        let origin = origin(&server.base_url());
        let req = request(origin.clone(), stateless(), vec![user_text("hi")]);
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        assert_eq!(
            events,
            vec![
                StreamEvent::TextDelta("Hello ".to_owned()),
                StreamEvent::TextDelta("world".to_owned()),
                StreamEvent::ItemDone(provider_item(&origin, message_item)),
                StreamEvent::Completed {
                    finish_reason: FinishReason::Stop,
                    response_id: Some(ResponseId::try_new("resp_text".to_owned()).unwrap()),
                },
            ]
        );
    }

    #[tokio::test]
    async fn message_item_done_without_deltas_emits_text() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let message_item = json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "Hello"}]
        });
        let mut sse = String::new();
        sse.push_str(&frame(
            "response.output_item.done",
            json!({"type": "response.output_item.done", "output_index": 0, "item": message_item}),
        ));
        sse.push_str(&completed_sse("resp_text", None));
        server.push("/v1/responses", MockResponse::sse(&sse));
        let origin = origin(&server.base_url());
        let req = request(origin.clone(), stateless(), vec![user_text("hi")]);
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        assert_eq!(
            events,
            vec![
                StreamEvent::TextDelta("Hello".to_owned()),
                StreamEvent::ItemDone(provider_item(&origin, message_item)),
                StreamEvent::Completed {
                    finish_reason: FinishReason::Stop,
                    response_id: Some(ResponseId::try_new("resp_text".to_owned()).unwrap()),
                },
            ]
        );
    }

    #[tokio::test]
    async fn reasoning_summary_deltas_and_item_are_not_duplicated() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let reasoning_item = json!({
            "id": "rs_1",
            "type": "reasoning",
            "summary": [{"type": "summary_text", "text": "think more"}],
            "encrypted_content": "enc"
        });
        let mut sse = String::new();
        sse.push_str(&frame("response.reasoning_summary_text.delta", json!({"type": "response.reasoning_summary_text.delta", "item_id": "rs_1", "output_index": 0, "delta": "think "})));
        sse.push_str(&frame("response.reasoning_summary_text.delta", json!({"type": "response.reasoning_summary_text.delta", "item_id": "rs_1", "output_index": 0, "delta": "more"})));
        sse.push_str(&frame(
            "response.output_item.done",
            json!({"type": "response.output_item.done", "output_index": 0, "item": reasoning_item}),
        ));
        sse.push_str(&completed_sse("resp_reason", None));
        server.push("/v1/responses", MockResponse::sse(&sse));
        let origin = origin(&server.base_url());
        let req = request(origin.clone(), stateless(), vec![user_text("hi")]);
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        assert_eq!(
            events,
            vec![
                StreamEvent::ReasoningDelta("think ".to_owned()),
                StreamEvent::ReasoningDelta("more".to_owned()),
                StreamEvent::ItemDone(provider_item(&origin, reasoning_item)),
                StreamEvent::Completed {
                    finish_reason: FinishReason::Stop,
                    response_id: Some(ResponseId::try_new("resp_reason".to_owned()).unwrap()),
                },
            ]
        );
    }

    #[tokio::test]
    async fn multiple_function_calls_are_decoded_in_order() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let mut sse = String::new();
        sse.push_str(&frame("response.output_item.added", json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": "fc_1", "type": "function_call", "call_id": "call_1", "name": "run_code", "arguments": ""}})));
        sse.push_str(&frame("response.function_call_arguments.delta", json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1", "output_index": 0, "delta": "{\"code\":\"1\"}"})));
        sse.push_str(&frame("response.output_item.done", json!({"type": "response.output_item.done", "output_index": 0, "item": {"id": "fc_1", "type": "function_call", "call_id": "call_1", "name": "run_code", "arguments": "{\"code\":\"1\"}"}})));
        sse.push_str(&frame("response.output_item.added", json!({"type": "response.output_item.added", "output_index": 1, "item": {"id": "fc_2", "type": "function_call", "call_id": "call_2", "name": "run_code", "arguments": ""}})));
        sse.push_str(&frame("response.function_call_arguments.delta", json!({"type": "response.function_call_arguments.delta", "item_id": "fc_2", "output_index": 1, "delta": "{\"code\":\"2\",\"timeout_ms\":500}"})));
        sse.push_str(&frame("response.output_item.done", json!({"type": "response.output_item.done", "output_index": 1, "item": {"id": "fc_2", "type": "function_call", "call_id": "call_2", "name": "run_code", "arguments": "{\"code\":\"2\",\"timeout_ms\":500}"}})));
        sse.push_str(&completed_sse("resp_multi", None));
        server.push("/v1/responses", MockResponse::sse(&sse));
        let origin = origin(&server.base_url());
        let req = request(origin, stateless(), vec![user_text("hi")]);
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        let id1 = CallId::try_new("call_1".to_owned()).unwrap();
        let id2 = CallId::try_new("call_2".to_owned()).unwrap();
        assert_eq!(
            events,
            vec![
                StreamEvent::ToolCallStart { id: id1.clone() },
                StreamEvent::ToolCallArgsDelta {
                    id: id1.clone(),
                    delta: "{\"code\":\"1\"}".to_owned(),
                },
                StreamEvent::ToolCallDone {
                    id: id1,
                    args: RunCodeArgs {
                        code: "1".to_owned(),
                        timeout: None,
                    },
                },
                StreamEvent::ToolCallStart { id: id2.clone() },
                StreamEvent::ToolCallArgsDelta {
                    id: id2.clone(),
                    delta: "{\"code\":\"2\",\"timeout_ms\":500}".to_owned(),
                },
                StreamEvent::ToolCallDone {
                    id: id2,
                    args: RunCodeArgs {
                        code: "2".to_owned(),
                        timeout: Some(Duration::from_millis(500)),
                    },
                },
                StreamEvent::Completed {
                    finish_reason: FinishReason::ToolCalls,
                    response_id: Some(ResponseId::try_new("resp_multi".to_owned()).unwrap()),
                },
            ]
        );
    }

    #[tokio::test]
    async fn stateful_continuation_sends_previous_id_and_new_delta_only() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        server.push(
            "/v1/responses",
            MockResponse::sse(&completed_sse("resp_next", None)),
        );
        let origin = origin(&server.base_url());
        let req = request(origin, stateful(Some("resp_prev")), vec![user_text("next")]);
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::Completed { response_id: Some(id), .. } if id.as_ref() == "resp_next"
        )));
        let captured = server.captured_requests();
        assert_eq!(captured.len(), 1);
        let body = captured[0].json().unwrap();
        assert_eq!(body["store"], true);
        assert_eq!(body["previous_response_id"], "resp_prev");
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 1);
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[0]["content"][0]["text"], "next");
    }

    #[tokio::test]
    async fn prompt_cache_key_is_sent_only_when_configured() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        server.push(
            "/v1/responses",
            MockResponse::sse(&completed_sse("resp_keyed", None)),
        );
        server.push(
            "/v1/responses",
            MockResponse::sse(&completed_sse("resp_plain", None)),
        );
        let blobs = default_blobs();
        let mut keyed = request(
            origin(&server.base_url()),
            stateless(),
            vec![user_text("hello")],
        );
        keyed.prompt_cache_key = Some(
            PromptCacheKey::try_new("0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11".to_owned()).unwrap(),
        );
        let events = run_request(keyed, ModelCapabilities::conservative_fallback(), &blobs).await;
        assert!(
            events.iter().any(|event| matches!(
                event,
                StreamEvent::Completed { response_id: Some(id), .. } if id.as_ref() == "resp_keyed"
            )),
            "the keyed request completes: {events:?}"
        );
        let plain = request(
            origin(&server.base_url()),
            stateless(),
            vec![user_text("hello")],
        );
        let events = run_request(plain, ModelCapabilities::conservative_fallback(), &blobs).await;
        assert!(
            events.iter().any(|event| matches!(
                event,
                StreamEvent::Completed { response_id: Some(id), .. } if id.as_ref() == "resp_plain"
            )),
            "the plain request completes: {events:?}"
        );
        let captured = server.captured_requests();
        assert_eq!(captured.len(), 2);
        let keyed_body = captured[0].json().unwrap();
        assert_eq!(
            keyed_body["prompt_cache_key"],
            json!("0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11")
        );
        let plain_body = captured[1].json().unwrap();
        assert!(
            plain_body.get("prompt_cache_key").is_none(),
            "no prompt_cache_key is sent unless the provider opts in"
        );
    }

    #[tokio::test]
    async fn stateful_continuation_function_call_output_delta_only() {
        // The Wave 0 strict mock validates each input[] in isolation, so a stateful
        // continuation that legitimately sends only a function_call_output is tested
        // against the non-strict scripted server.
        let server = MockOpenAiServer::start(false).await.unwrap();
        server.push(
            "/v1/responses",
            MockResponse::sse(&completed_sse("resp_next", None)),
        );
        let origin = origin(&server.base_url());
        let req = request(
            origin,
            stateful(Some("resp_prev")),
            vec![HistoryItem::ToolResult {
                call_id: CallId::try_new("call_1".to_owned()).unwrap(),
                content: "ok".to_owned(),
                suffix_notices: Vec::new(),
            }],
        );
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::Completed { .. }))
        );
        let captured = server.captured_requests();
        let body = captured[0].json().unwrap();
        assert_eq!(body["store"], true);
        assert_eq!(body["previous_response_id"], "resp_prev");
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 1);
        assert_eq!(input[0]["type"], "function_call_output");
        assert_eq!(input[0]["call_id"], "call_1");
        assert_eq!(input[0]["output"], "ok");
    }

    #[tokio::test]
    async fn stateful_new_chain_sends_full_history_without_previous_id() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        server.push(
            "/v1/responses",
            MockResponse::sse(&completed_sse("resp_new", None)),
        );
        let origin = origin(&server.base_url());
        let history = vec![
            user_text("u1"),
            HistoryItem::Assistant {
                content: vec![AssistantPart::Text {
                    text: "a1".to_owned(),
                }],
                provider_items: Vec::new(),
                tool_calls: Vec::new(),
            },
        ];
        let req = request(origin, stateful(None), history);
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::Completed { .. }))
        );
        let captured = server.captured_requests();
        let body = captured[0].json().unwrap();
        assert_eq!(body["store"], true);
        assert!(body.get("previous_response_id").is_none());
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 2);
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[1]["role"], "assistant");
        assert_eq!(input[1]["content"][0]["type"], "output_text");
        assert_eq!(input[1]["content"][0]["text"], "a1");
    }

    #[tokio::test]
    async fn stateful_new_input_image_is_inline_data_url_only() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        server.push(
            "/v1/responses",
            MockResponse::sse(&completed_sse("resp_img", None)),
        );
        let origin = origin(&server.base_url());
        let mut capabilities = ModelCapabilities::conservative_fallback();
        capabilities.image_input = Resolved::fallback(true);
        let history = vec![HistoryItem::User {
            content: vec![
                UserContentPart::Text {
                    text: "look".to_owned(),
                },
                UserContentPart::Image(image_ref()),
            ],
        }];
        let req = request(origin, stateful(Some("resp_prev")), history);
        let blobs = FakeBlobs {
            bytes: vec![1, 2, 3, 4],
        };
        let events = run_request(req, capabilities, &blobs).await;
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::Completed { .. }))
        );
        let captured = server.captured_requests();
        let body = captured[0].json().unwrap();
        assert_eq!(body["store"], true);
        assert_eq!(body["previous_response_id"], "resp_prev");
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 1);
        let content = input[0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "input_text");
        assert_eq!(content[0]["text"], "look");
        assert_eq!(content[1]["type"], "input_image");
        let expected_url = format!("data:image/png;base64,{}", STANDARD.encode([1_u8, 2, 3, 4]));
        assert_eq!(content[1]["image_url"], expected_url);
        assert!(content[1].get("file_id").is_none());
        let text = serde_json::to_string(&body).unwrap();
        assert!(!text.contains("http://") && !text.contains("https://"));
    }

    #[tokio::test]
    async fn images_on_text_only_model_fail_pre_http() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let origin = origin(&server.base_url());
        let history = vec![HistoryItem::User {
            content: vec![UserContentPart::Image(image_ref())],
        }];
        let req = request(origin, stateless(), history);
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        assert!(matches!(
            events.as_slice(),
            [StreamEvent::Failed(error)] if error.kind == ProviderErrorKind::CapabilityMismatch
        ));
        assert!(server.captured_requests().is_empty());
    }

    #[tokio::test]
    async fn unsupported_reasoning_fails_pre_http() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let origin = origin(&server.base_url());
        let mut req = request(origin.clone(), stateless(), vec![user_text("hi")]);
        req.reasoning = Some(ReasoningLevel::try_new("high".to_owned()).unwrap());
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        assert!(matches!(
            events.as_slice(),
            [StreamEvent::Failed(error)] if error.kind == ProviderErrorKind::CapabilityMismatch
        ));

        let mut capabilities = ModelCapabilities::conservative_fallback();
        capabilities.reasoning = Resolved::fallback(
            ReasoningCapability::supported(
                vec![ReasoningLevel::try_new("low".to_owned()).unwrap()],
                None,
            )
            .unwrap(),
        );
        let mut req = request(origin, stateless(), vec![user_text("hi")]);
        req.reasoning = Some(ReasoningLevel::try_new("high".to_owned()).unwrap());
        let events = run_request(req, capabilities, &blobs).await;
        assert!(matches!(
            events.as_slice(),
            [StreamEvent::Failed(error)] if error.kind == ProviderErrorKind::CapabilityMismatch
        ));
        assert!(server.captured_requests().is_empty());
    }

    #[tokio::test]
    async fn supported_reasoning_sends_effort_and_clamps_output_limit() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        server.push(
            "/v1/responses",
            MockResponse::sse(&completed_sse("resp_r", None)),
        );
        let origin = origin(&server.base_url());
        let mut capabilities = ModelCapabilities::conservative_fallback();
        capabilities.reasoning = Resolved::fallback(
            ReasoningCapability::supported(
                vec![
                    ReasoningLevel::try_new("low".to_owned()).unwrap(),
                    ReasoningLevel::try_new("high".to_owned()).unwrap(),
                ],
                None,
            )
            .unwrap(),
        );
        capabilities.max_output_tokens = Resolved::fallback(NonZeroU64::new(1000).unwrap());
        let mut req = request(origin, stateless(), vec![user_text("hi")]);
        req.reasoning = Some(ReasoningLevel::try_new("high".to_owned()).unwrap());
        req.output_limit = NonZeroU64::new(5000).unwrap();
        let blobs = default_blobs();
        let events = run_request(req, capabilities, &blobs).await;
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::Completed { .. }))
        );
        let captured = server.captured_requests();
        let body = captured[0].json().unwrap();
        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["max_output_tokens"], 1000);
    }

    #[tokio::test]
    async fn tool_mode_none_omits_tools_but_keeps_parallel_false() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        server.push(
            "/v1/responses",
            MockResponse::sse(&completed_sse("resp_none", None)),
        );
        let origin = origin(&server.base_url());
        let mut req = request(origin, stateless(), vec![user_text("hi")]);
        req.tool_mode = harutal_core::llm::WireToolMode::None;
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::Completed { .. }))
        );
        let captured = server.captured_requests();
        let body = captured[0].json().unwrap();
        assert!(body.get("tools").is_none());
        assert_eq!(body["parallel_tool_calls"], false);
    }

    #[tokio::test]
    async fn protocol_mismatch_fails_before_http() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let origin = origin(&server.base_url());
        let req = request(
            origin,
            RequestProtocol::ChatCompletions,
            vec![user_text("hi")],
        );
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        assert!(matches!(
            events.as_slice(),
            [StreamEvent::Failed(error)] if error.kind == ProviderErrorKind::InvalidRequest
        ));
        assert!(server.captured_requests().is_empty());
    }

    #[tokio::test]
    async fn expired_previous_response_id_is_typed_and_not_retried() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        server.push(
            "/v1/responses",
            MockResponse::json(
                400,
                json!({"error": {
                    "message": "Previous response with id 'resp_prev' not found for test-key",
                    "type": "invalid_request_error",
                    "param": "previous_response_id",
                    "code": "previous_response_not_found"
                }}),
            ),
        );
        let origin = origin(&server.base_url());
        let req = request(
            origin,
            stateful(Some("resp_prev")),
            vec![user_text("again")],
        );
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        let [StreamEvent::Failed(error)] = events.as_slice() else {
            panic!("expected a single Failed event, got {events:?}");
        };
        assert_eq!(error.kind, ProviderErrorKind::ExpiredPreviousResponseId);
        assert_eq!(error.status_code, Some(400));
        assert!(!error.message.contains(TEST_CREDENTIAL));
        assert!(
            !error.message.contains("`api` in Settings"),
            "expired previous_response_id must not get protocol guidance: {}",
            error.message
        );
        assert_eq!(server.captured_requests().len(), 1, "no retry or fallback");
    }

    #[tokio::test]
    async fn empty_404_response_names_endpoint_and_gives_conditional_settings_guidance() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        server.push(
            "/v1/responses",
            MockResponse {
                status: 404,
                headers: vec![("x-request-id".to_owned(), "req-responses-404".to_owned())],
                content_type: "application/json".to_owned(),
                chunks: Vec::new(),
                chunk_delay: Duration::ZERO,
            },
        );
        let origin = origin(&server.base_url());
        let req = request(origin, stateless(), vec![user_text("hi")]);
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        let [StreamEvent::Failed(error)] = events.as_slice() else {
            panic!("expected a single Failed event, got {events:?}");
        };
        assert_eq!(
            error.kind,
            ProviderErrorKind::NotFound,
            "empty 404 stays NotFound"
        );
        assert_eq!(error.status_code, Some(404), "HTTP status is preserved");
        assert_eq!(
            error.provider_request_id.as_deref(),
            Some("req-responses-404"),
            "provider request id is preserved"
        );
        assert!(
            error.message.contains("/responses"),
            "guidance names the generation endpoint: {}",
            error.message
        );
        assert!(
            error.message.contains("`api` in Settings"),
            "guidance tells the user to switch api in Settings: {}",
            error.message
        );
        assert!(
            error.message.contains("`chat_completions`"),
            "guidance names the alternative protocol: {}",
            error.message
        );
        assert!(
            error
                .message
                .contains("if this provider implements the other API"),
            "guidance is conditional for an empty 404: {}",
            error.message
        );
        assert_eq!(
            server.captured_requests().len(),
            1,
            "exactly one HTTP request is made; no protocol fallback"
        );
    }

    #[tokio::test]
    async fn missing_model_404_on_stateful_continuation_is_reclassified_as_expired() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        server.push(
            "/v1/responses",
            MockResponse::json(
                404,
                json!({"error": {
                    "message": "Model not found.",
                    "code": "model_not_found"
                }}),
            ),
        );
        let origin = origin(&server.base_url());
        let req = request(
            origin.clone(),
            stateful(Some("resp_prev")),
            vec![user_text("again")],
        );
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        let [StreamEvent::Failed(error)] = events.as_slice() else {
            panic!("expected a single Failed event, got {events:?}");
        };
        assert_eq!(error.kind, ProviderErrorKind::ExpiredPreviousResponseId);
        assert_eq!(error.status_code, Some(404));
        assert!(
            !error.message.contains("`api` in Settings"),
            "reclassified expiry must not get protocol guidance: {}",
            error.message
        );
        assert_eq!(server.captured_requests().len(), 1, "no client-level retry");

        server.push(
            "/v1/responses",
            MockResponse::json(
                404,
                json!({"error": {
                    "message": "Model not found.",
                    "code": "model_not_found"
                }}),
            ),
        );
        let req = request(origin, stateless(), vec![user_text("first")]);
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        let [StreamEvent::Failed(error)] = events.as_slice() else {
            panic!("expected a single Failed event, got {events:?}");
        };
        assert_eq!(
            error.kind,
            ProviderErrorKind::NotFound,
            "a missing-model 404 without previous_response_id stays NotFound"
        );
    }

    #[tokio::test]
    async fn unsupported_responses_parameter_appends_guidance_and_redacts_canary() {
        let canary = "sk-live-responses-protocol-canary-9f3a";
        let server = MockOpenAiServer::start(true).await.unwrap();
        let mut response = MockResponse::json(
            400,
            json!({
                "error": {
                    "message": format!(
                        "Unsupported parameter: max_output_tokens for {TEST_CREDENTIAL} and Bearer {canary}"
                    ),
                    "type": "invalid_request_error",
                    "code": "unsupported_parameter"
                }
            }),
        );
        response
            .headers
            .push(("x-request-id".to_owned(), format!("req-{TEST_CREDENTIAL}")));
        server.push("/v1/responses", response);
        let origin = origin(&server.base_url());
        let req = request(origin, stateless(), vec![user_text("hi")]);
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        let [StreamEvent::Failed(error)] = events.as_slice() else {
            panic!("expected a single Failed event, got {events:?}");
        };
        assert_eq!(
            error.kind,
            ProviderErrorKind::InvalidRequest,
            "classification is preserved"
        );
        assert_eq!(error.status_code, Some(400), "HTTP status is preserved");
        assert!(
            error.message.contains("/responses"),
            "guidance names the generation endpoint: {}",
            error.message
        );
        assert!(
            error.message.contains("`api` in Settings"),
            "guidance tells the user to switch api in Settings: {}",
            error.message
        );
        assert!(
            error.message.contains("`chat_completions`"),
            "guidance names the alternative protocol: {}",
            error.message
        );
        assert!(
            !error.message.contains(TEST_CREDENTIAL),
            "resolved credential must be redacted: {}",
            error.message
        );
        assert!(
            !error.message.contains(canary),
            "provider key token must be redacted: {}",
            error.message
        );
        assert!(
            !error
                .provider_request_id
                .as_deref()
                .unwrap_or_default()
                .contains(TEST_CREDENTIAL),
            "request id must be redacted"
        );
        assert_eq!(
            server.captured_requests().len(),
            1,
            "exactly one HTTP request is made; no protocol fallback"
        );
    }

    #[tokio::test]
    async fn expired_previous_response_id_stream_error_is_typed() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let mut sse = String::new();
        sse.push_str(&frame(
            "error",
            json!({
                "type": "error",
                "message": "Previous response not found",
                "param": "previous_response_id",
                "code": "previous_response_not_found"
            }),
        ));
        server.push("/v1/responses", MockResponse::sse(&sse));
        let origin = origin(&server.base_url());
        let req = request(
            origin,
            stateful(Some("resp_prev")),
            vec![user_text("again")],
        );
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        assert!(matches!(
            events.as_slice(),
            [StreamEvent::Failed(error)] if error.kind == ProviderErrorKind::ExpiredPreviousResponseId
        ));
    }

    #[tokio::test]
    async fn incomplete_stream_emits_usage_and_incomplete_without_response_id() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let mut sse = String::new();
        sse.push_str(&frame("response.created", json!({"type": "response.created", "response": {"id": "resp_inc", "status": "in_progress"}})));
        sse.push_str(&frame("response.incomplete", json!({
            "type": "response.incomplete",
            "response": {
                "id": "resp_inc",
                "status": "incomplete",
                "incomplete_details": {"reason": "max_output_tokens"},
                "usage": {"input_tokens": 10, "output_tokens": 2, "output_tokens_details": {"reasoning_tokens": 1}}
            }
        })));
        server.push("/v1/responses", MockResponse::sse(&sse));
        let origin = origin(&server.base_url());
        let req = request(origin, stateless(), vec![user_text("hi")]);
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        assert_eq!(
            events,
            vec![
                StreamEvent::Usage(UsageStats {
                    input_tokens: 10,
                    output_tokens: 2,
                    reasoning_tokens: Some(1),
                    cached_input_tokens: None,
                }),
                StreamEvent::Incomplete {
                    reason: "max_output_tokens".to_owned(),
                },
            ]
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, StreamEvent::Completed { .. }))
        );
    }

    #[tokio::test]
    async fn failed_stream_emits_failed_without_response_id() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let mut sse = String::new();
        sse.push_str(&frame("response.created", json!({"type": "response.created", "response": {"id": "resp_fail", "status": "in_progress"}})));
        sse.push_str(&frame(
            "response.failed",
            json!({
                "type": "response.failed",
                "response": {
                    "id": "resp_fail",
                    "status": "failed",
                    "error": {"type": "server_error", "message": "boom test-key"}
                }
            }),
        ));
        server.push("/v1/responses", MockResponse::sse(&sse));
        let origin = origin(&server.base_url());
        let req = request(origin, stateless(), vec![user_text("hi")]);
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        let [StreamEvent::Failed(error)] = events.as_slice() else {
            panic!("expected a single Failed event, got {events:?}");
        };
        assert!(!error.message.contains(TEST_CREDENTIAL));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, StreamEvent::Completed { .. }))
        );
    }

    #[tokio::test]
    async fn unknown_tool_name_is_parse_error_without_completion() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let mut sse = String::new();
        sse.push_str(&frame("response.output_item.done", json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {"id": "fc_1", "type": "function_call", "call_id": "call_1", "name": "shell", "arguments": "{}"}
        })));
        sse.push_str(&completed_sse("resp_bad", None));
        server.push("/v1/responses", MockResponse::sse(&sse));
        let origin = origin(&server.base_url());
        let req = request(origin, stateless(), vec![user_text("hi")]);
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        assert!(matches!(
            events.as_slice(),
            [StreamEvent::Failed(error)] if error.kind == ProviderErrorKind::Parse
        ));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, StreamEvent::Completed { .. }))
        );
    }

    #[tokio::test]
    async fn malformed_tool_arguments_is_parse_error_without_completion() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let mut sse = String::new();
        sse.push_str(&frame("response.output_item.done", json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {"id": "fc_1", "type": "function_call", "call_id": "call_1", "name": "run_code", "arguments": "not json"}
        })));
        sse.push_str(&completed_sse("resp_bad", None));
        server.push("/v1/responses", MockResponse::sse(&sse));
        let origin = origin(&server.base_url());
        let req = request(origin, stateless(), vec![user_text("hi")]);
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        assert!(matches!(
            events.as_slice(),
            [StreamEvent::Failed(error)] if error.kind == ProviderErrorKind::Parse
        ));
    }

    #[tokio::test]
    async fn malformed_sse_json_is_parse_error_without_completion() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let mut sse = String::new();
        sse.push_str("event: response.output_text.delta\ndata: {not json\n\n");
        server.push("/v1/responses", MockResponse::sse(&sse));
        let origin = origin(&server.base_url());
        let req = request(origin, stateless(), vec![user_text("hi")]);
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        assert!(matches!(
            events.as_slice(),
            [StreamEvent::Failed(error)] if error.kind == ProviderErrorKind::Parse
        ));
    }

    #[tokio::test]
    async fn unknown_events_and_unknown_items_are_skipped() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let mut sse = String::new();
        sse.push_str(&frame("response.created", json!({"type": "response.created", "response": {"id": "resp_unk", "status": "in_progress"}})));
        sse.push_str(&frame(
            "response.vendor_progress",
            json!({"type": "response.vendor_progress", "value": 1}),
        ));
        sse.push_str(&frame("response.output_item.done", json!({"type": "response.output_item.done", "output_index": 0, "item": {"id": "x", "type": "vendor_opaque"}})));
        sse.push_str(&frame("response.output_text.delta", json!({"type": "response.output_text.delta", "item_id": "msg_1", "output_index": 1, "delta": "ok"})));
        sse.push_str(&completed_sse("resp_unk", None));
        server.push("/v1/responses", MockResponse::sse(&sse));
        let origin = origin(&server.base_url());
        let req = request(origin, stateless(), vec![user_text("hi")]);
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        assert_eq!(
            events,
            vec![
                StreamEvent::TextDelta("ok".to_owned()),
                StreamEvent::Completed {
                    finish_reason: FinishReason::Stop,
                    response_id: Some(ResponseId::try_new("resp_unk".to_owned()).unwrap()),
                },
            ]
        );
    }

    #[tokio::test]
    async fn cancellation_before_request_emits_cancelled_without_http() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let origin = origin(&server.base_url());
        let req = request(origin, stateless(), vec![user_text("hi")]);
        let blobs = default_blobs();
        let cancel = CancelToken::new();
        cancel.cancel();
        let stream = stream_responses(
            req,
            ModelCapabilities::conservative_fallback(),
            test_client(),
            SecretString::from(TEST_CREDENTIAL),
            &blobs,
            cancel,
        );
        let events = tokio::time::timeout(Duration::from_secs(5), collect_events(stream))
            .await
            .unwrap();
        assert!(matches!(
            events.as_slice(),
            [StreamEvent::Failed(error)] if error.kind == ProviderErrorKind::Cancelled
        ));
        assert!(server.captured_requests().is_empty());
    }

    #[tokio::test]
    async fn cancellation_mid_stream_emits_cancelled_without_response_id() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let mut sse = String::new();
        sse.push_str(&frame("response.output_text.delta", json!({"type": "response.output_text.delta", "item_id": "msg_1", "output_index": 0, "delta": "partial"})));
        sse.push_str(&completed_sse("resp_cancel", None));
        let mut response = MockResponse::sse(&sse);
        response.chunk_delay = Duration::from_millis(50);
        server.push("/v1/responses", response);
        let origin = origin(&server.base_url());
        let req = request(origin, stateless(), vec![user_text("hi")]);
        let blobs = default_blobs();
        let cancel = CancelToken::new();
        let mut stream = stream_responses(
            req,
            ModelCapabilities::conservative_fallback(),
            test_client(),
            SecretString::from(TEST_CREDENTIAL),
            &blobs,
            cancel.clone(),
        );
        let first = tokio::time::timeout(
            Duration::from_secs(5),
            std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)),
        )
        .await
        .unwrap();
        assert!(matches!(first, Some(StreamEvent::TextDelta(_))));
        cancel.cancel();
        let rest = tokio::time::timeout(Duration::from_secs(5), collect_events(stream))
            .await
            .unwrap();
        assert!(rest.iter().any(|event| matches!(
            event,
            StreamEvent::Failed(error) if error.kind == ProviderErrorKind::Cancelled
        )));
        assert!(
            !rest
                .iter()
                .any(|event| matches!(event, StreamEvent::Completed { .. }))
        );
    }

    #[tokio::test]
    async fn missing_terminal_event_is_stream_interrupted() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let mut sse = String::new();
        sse.push_str(&frame("response.output_text.delta", json!({"type": "response.output_text.delta", "item_id": "msg_1", "output_index": 0, "delta": "partial"})));
        server.push("/v1/responses", MockResponse::sse(&sse));
        let origin = origin(&server.base_url());
        let req = request(origin, stateless(), vec![user_text("hi")]);
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        assert!(matches!(
            events.as_slice(),
            [StreamEvent::TextDelta(_), StreamEvent::Failed(error)] if error.kind == ProviderErrorKind::StreamInterrupted
        ));
    }

    fn responses_event(value: &Value) -> SseEvent {
        SseEvent {
            name: None,
            data: value.to_string(),
        }
    }

    #[test]
    fn accumulator_caps_text_reasoning_and_tool_argument_buffers() {
        let secrets: [&str; 0] = [];

        let mut at_limit = ResponseAccumulator::with_max_accumulated_bytes(
            origin("https://api.example.com/v1"),
            8,
        );
        let (events, terminal) = at_limit
            .process(
                &responses_event(&json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"delta":"12345678"})),
                &secrets,
            )
            .expect("text exactly at the cap is accepted");
        assert_eq!(events, vec![StreamEvent::TextDelta("12345678".to_owned())]);
        assert!(!terminal);
        let (_, terminal) = at_limit
            .process(
                &responses_event(&json!({"type":"response.output_text.done","item_id":"msg_1","output_index":0,"text":"12345678"})),
                &secrets,
            )
            .expect("reconciling text at the cap is accepted");
        assert!(!terminal);
        let (events, terminal) = at_limit
            .process(
                &responses_event(&json!({"type":"response.completed","response":{"id":"resp_1","status":"completed"}})),
                &secrets,
            )
            .expect("accumulator at the cap completes");
        assert!(terminal);
        assert!(matches!(events.as_slice(), [StreamEvent::Completed { .. }]));

        let mut over_text = ResponseAccumulator::with_max_accumulated_bytes(
            origin("https://api.example.com/v1"),
            8,
        );
        over_text
            .process(
                &responses_event(&json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"delta":"12345678"})),
                &secrets,
            )
            .expect("text at the cap is accepted");
        let error = over_text
            .process(
                &responses_event(&json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"delta":"9"})),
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

        let mut over_reasoning = ResponseAccumulator::with_max_accumulated_bytes(
            origin("https://api.example.com/v1"),
            8,
        );
        over_reasoning
            .process(
                &responses_event(&json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_1","output_index":0,"delta":"12345678"})),
                &secrets,
            )
            .expect("reasoning at the cap is accepted");
        let error = over_reasoning
            .process(
                &responses_event(&json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_1","output_index":0,"delta":"9"})),
                &secrets,
            )
            .expect_err("reasoning one byte past the cap must fail");
        assert_eq!(error.kind, ProviderErrorKind::StreamInterrupted);

        let mut over_args = ResponseAccumulator::with_max_accumulated_bytes(
            origin("https://api.example.com/v1"),
            8,
        );
        over_args
            .process(
                &responses_event(&json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","output_index":0,"delta":"12345678"})),
                &secrets,
            )
            .expect("buffered tool arguments at the cap are accepted");
        let error = over_args
            .process(
                &responses_event(&json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","output_index":0,"delta":"9"})),
                &secrets,
            )
            .expect_err("tool arguments one byte past the cap must fail");
        assert_eq!(error.kind, ProviderErrorKind::StreamInterrupted);

        let mut done_args = ResponseAccumulator::with_max_accumulated_bytes(
            origin("https://api.example.com/v1"),
            8,
        );
        let error = done_args
            .process(
                &responses_event(&json!({"type":"response.function_call_arguments.done","item_id":"fc_1","output_index":0,"arguments":"123456789"})),
                &secrets,
            )
            .expect_err("done arguments past the cap must fail");
        assert_eq!(error.kind, ProviderErrorKind::StreamInterrupted);

        let mut reconcile = ResponseAccumulator::with_max_accumulated_bytes(
            origin("https://api.example.com/v1"),
            8,
        );
        reconcile
            .process(
                &responses_event(&json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"delta":"12345"})),
                &secrets,
            )
            .expect("text within the cap is accepted");
        let error = reconcile
            .process(
                &responses_event(&json!({"type":"response.output_text.done","item_id":"msg_1","output_index":0,"text":"123456789"})),
                &secrets,
            )
            .expect_err("reconciled remainder past the cap must fail");
        assert_eq!(error.kind, ProviderErrorKind::StreamInterrupted);
    }

    #[test]
    fn default_accumulator_cap_is_64_mib_and_enforced_at_boundary() {
        assert_eq!(MAX_STREAM_ACCUMULATED_BYTES, 64 * 1024 * 1024);
        let secrets: [&str; 0] = [];
        let mut accumulator = ResponseAccumulator::new(origin("https://api.example.com/v1"));
        let chunk = "a".repeat(8 * 1024 * 1024);
        for _ in 0..8 {
            let event = responses_event(
                &json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"delta": chunk}),
            );
            accumulator
                .process(&event, &secrets)
                .expect("64 MiB of text stays at the cap");
        }
        let over = responses_event(
            &json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"delta":"x"}),
        );
        let error = accumulator
            .process(&over, &secrets)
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
        let server = MockOpenAiServer::start(true).await.unwrap();
        let mut body = format!("provider error {TEST_CREDENTIAL} ");
        body.push_str(&"x".repeat(error::MAX_HTTP_ERROR_BODY_BYTES));
        let response = MockResponse {
            status: 400,
            headers: Vec::new(),
            content_type: "text/plain".to_owned(),
            chunks: vec![body.into_bytes()],
            chunk_delay: Duration::ZERO,
        };
        server.push("/v1/responses", response);
        let origin = origin(&server.base_url());
        let req = request(origin, stateless(), vec![user_text("hi")]);
        let blobs = default_blobs();
        let events = run_request(req, ModelCapabilities::conservative_fallback(), &blobs).await;
        let [StreamEvent::Failed(error)] = events.as_slice() else {
            panic!("expected one bounded Failed event");
        };
        assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
        assert_eq!(error.status_code, Some(400));
        assert!(
            !error.message.contains(TEST_CREDENTIAL),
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
    fn keyless_text_and_reasoning_deltas_are_charged_and_capped() {
        let secrets: [&str; 0] = [];
        let base = origin("https://api.example.com/v1");

        let mut text = ResponseAccumulator::with_max_accumulated_bytes(base.clone(), 8);
        let (events, terminal) = text
            .process(
                &responses_event(&json!({"type":"response.output_text.delta","delta":"12345678"})),
                &secrets,
            )
            .expect("keyless text at the cap is accepted");
        assert_eq!(events, vec![StreamEvent::TextDelta("12345678".to_owned())]);
        assert!(!terminal);
        let error = text
            .process(
                &responses_event(&json!({"type":"response.output_text.delta","delta":"9"})),
                &secrets,
            )
            .expect_err("keyless text past the cap must fail");
        assert_eq!(error.kind, ProviderErrorKind::StreamInterrupted);
        assert!(
            error.message.contains("8 byte accumulation limit"),
            "keyless overflow error names the limit: {}",
            error.message
        );

        let mut reasoning = ResponseAccumulator::with_max_accumulated_bytes(base, 8);
        let (events, _) = reasoning
            .process(
                &responses_event(
                    &json!({"type":"response.reasoning_summary_text.delta","delta":"12345678"}),
                ),
                &secrets,
            )
            .expect("keyless reasoning at the cap is accepted");
        assert_eq!(
            events,
            vec![StreamEvent::ReasoningDelta("12345678".to_owned())]
        );
        let error = reasoning
            .process(
                &responses_event(
                    &json!({"type":"response.reasoning_summary_text.delta","delta":"9"}),
                ),
                &secrets,
            )
            .expect_err("keyless reasoning past the cap must fail");
        assert_eq!(error.kind, ProviderErrorKind::StreamInterrupted);
    }

    #[test]
    fn started_call_argument_deltas_are_charged_and_capped() {
        let secrets: [&str; 0] = [];
        let mut accumulator = ResponseAccumulator::with_max_accumulated_bytes(
            origin("https://api.example.com/v1"),
            8,
        );
        let (events, _) = accumulator
            .process(
                &responses_event(&json!({
                    "type":"response.output_item.added",
                    "output_index":0,
                    "item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"run_code","arguments":""}
                })),
                &secrets,
            )
            .expect("started call identifiers stay outside the payload cap");
        assert_eq!(
            events,
            vec![StreamEvent::ToolCallStart {
                id: CallId::try_new("call_1".to_owned()).unwrap(),
            }]
        );
        let (events, _) = accumulator
            .process(
                &responses_event(&json!({
                    "type":"response.function_call_arguments.delta",
                    "item_id":"fc_1",
                    "output_index":0,
                    "delta":"12345678"
                })),
                &secrets,
            )
            .expect("started argument delta at the cap is accepted");
        assert_eq!(
            events,
            vec![StreamEvent::ToolCallArgsDelta {
                id: CallId::try_new("call_1".to_owned()).unwrap(),
                delta: "12345678".to_owned(),
            }]
        );
        let error = accumulator
            .process(
                &responses_event(&json!({
                    "type":"response.function_call_arguments.delta",
                    "item_id":"fc_1",
                    "output_index":0,
                    "delta":"9"
                })),
                &secrets,
            )
            .expect_err("started argument delta past the cap must fail");
        assert_eq!(error.kind, ProviderErrorKind::StreamInterrupted);
    }

    #[test]
    fn output_item_done_function_call_arguments_are_charged_and_capped() {
        let secrets: [&str; 0] = [];
        let base = origin("https://api.example.com/v1");

        let mut over = ResponseAccumulator::with_max_accumulated_bytes(base.clone(), 11);
        let error = over
            .process(
                &responses_event(&json!({
                    "type":"response.output_item.done",
                    "output_index":0,
                    "item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"run_code","arguments":"{\"code\":\"x\"}"}
                })),
                &secrets,
            )
            .expect_err("output_item.done arguments past the cap must fail");
        assert_eq!(error.kind, ProviderErrorKind::StreamInterrupted);
        assert!(
            error.message.contains("11 byte accumulation limit"),
            "output_item.done overflow error names the limit: {}",
            error.message
        );

        let mut at_limit = ResponseAccumulator::with_max_accumulated_bytes(base, 11);
        let (events, _) = at_limit
            .process(
                &responses_event(&json!({
                    "type":"response.output_item.done",
                    "output_index":0,
                    "item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"run_code","arguments":"{\"code\":\"\"}"}
                })),
                &secrets,
            )
            .expect("output_item.done arguments at the cap are accepted");
        assert!(matches!(
            events.as_slice(),
            [
                StreamEvent::ToolCallStart { .. },
                StreamEvent::ToolCallDone { .. }
            ]
        ));
    }

    #[test]
    fn many_distinct_indexes_and_item_ids_are_bounded() {
        let secrets: [&str; 0] = [];
        let base = origin("https://api.example.com/v1");

        let mut text_items = ResponseAccumulator::new(base.clone());
        for index in 0..MAX_TRACKED_ITEM_KEYS as u64 {
            text_items
                .process(
                    &responses_event(&json!({"type":"response.output_text.delta","output_index":index,"item_id":"msg","delta":"x"})),
                    &secrets,
                )
                .expect("text item keys within the limit are accepted");
        }
        let error = text_items
            .process(
                &responses_event(&json!({"type":"response.output_text.delta","output_index":MAX_TRACKED_ITEM_KEYS as u64,"item_id":"msg","delta":"x"})),
                &secrets,
            )
            .expect_err("excess text item keys must fail");
        assert_eq!(error.kind, ProviderErrorKind::StreamInterrupted);
        assert!(
            error.message.contains("2048 tracked text item limit"),
            "text key error names the limit: {}",
            error.message
        );

        let mut reasoning_items = ResponseAccumulator::new(base.clone());
        for index in 0..MAX_TRACKED_ITEM_KEYS as u64 {
            reasoning_items
                .process(
                    &responses_event(&json!({"type":"response.reasoning_text.delta","output_index":index,"item_id":"rs","delta":"y"})),
                    &secrets,
                )
                .expect("reasoning item keys within the limit are accepted");
        }
        let error = reasoning_items
            .process(
                &responses_event(&json!({"type":"response.reasoning_text.delta","output_index":MAX_TRACKED_ITEM_KEYS as u64,"item_id":"rs","delta":"y"})),
                &secrets,
            )
            .expect_err("excess reasoning item keys must fail");
        assert_eq!(error.kind, ProviderErrorKind::StreamInterrupted);

        let mut tool_calls = ResponseAccumulator::new(base.clone());
        for index in 0..MAX_TRACKED_TOOL_CALLS as u64 {
            tool_calls
                .process(
                    &responses_event(&json!({"type":"response.function_call_arguments.delta","output_index":index,"delta":"z"})),
                    &secrets,
                )
                .expect("tool call entries within the limit are accepted");
        }
        let error = tool_calls
            .process(
                &responses_event(&json!({"type":"response.function_call_arguments.delta","output_index":MAX_TRACKED_TOOL_CALLS as u64,"delta":"z"})),
                &secrets,
            )
            .expect_err("excess tool call entries must fail");
        assert_eq!(error.kind, ProviderErrorKind::StreamInterrupted);
        assert!(
            error.message.contains("2048 tracked tool call limit"),
            "call table error names the limit: {}",
            error.message
        );

        let mut long_item = ResponseAccumulator::new(base.clone());
        let long = "x".repeat(MAX_IDENTIFIER_BYTES + 1);
        let error = long_item
            .process(
                &responses_event(
                    &json!({"type":"response.output_text.delta","item_id":long,"delta":"x"}),
                ),
                &secrets,
            )
            .expect_err("oversized item identifier must fail");
        assert_eq!(error.kind, ProviderErrorKind::Parse);

        let mut identifiers =
            ResponseAccumulator::with_limits(base, MAX_STREAM_ACCUMULATED_BYTES, 4);
        for (index, item_id) in ["ab", "cd"].into_iter().enumerate() {
            identifiers
                .process(
                    &responses_event(&json!({"type":"response.function_call_arguments.delta","output_index":index as u64,"item_id":item_id,"delta":"z"})),
                    &secrets,
                )
                .expect("identifiers within the budget are accepted");
        }
        let error = identifiers
            .process(
                &responses_event(&json!({"type":"response.function_call_arguments.delta","output_index":2,"item_id":"ef","delta":"z"})),
                &secrets,
            )
            .expect_err("identifier bytes past the budget must fail");
        assert_eq!(error.kind, ProviderErrorKind::StreamInterrupted);
        assert!(
            error.message.contains("4 byte identifier limit"),
            "identifier budget error names the limit: {}",
            error.message
        );
    }

    #[tokio::test]
    async fn code_mode_without_tool_calling_fails_pre_http() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let origin = origin(&server.base_url());
        let req = request(origin.clone(), stateless(), vec![user_text("hi")]);
        let mut capabilities = ModelCapabilities::conservative_fallback();
        capabilities.tool_calling.value = false;
        let blobs = default_blobs();
        let events = run_request(req, capabilities.clone(), &blobs).await;
        assert!(
            matches!(events.as_slice(), [StreamEvent::Failed(error)] if error.kind == ProviderErrorKind::CapabilityMismatch),
            "code mode without tool calling must fail CapabilityMismatch: {events:?}"
        );
        assert!(
            server.captured_requests().is_empty(),
            "pre-HTTP capability failure must not send a request"
        );

        server.push(
            "/v1/responses",
            MockResponse::sse(&completed_sse("resp_no_tools", None)),
        );
        let mut no_tools = request(origin, stateless(), vec![user_text("hi")]);
        no_tools.tool_mode = WireToolMode::None;
        let events = run_request(no_tools, capabilities, &blobs).await;
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::Completed { .. })),
            "tool-free request must still complete when tool calling is disabled: {events:?}"
        );
        assert_eq!(server.captured_requests().len(), 1);
    }
}
