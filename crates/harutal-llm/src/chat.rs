//! Streaming Chat Completions protocol adapter.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::task::{Context, Poll};

use harutal_core::content::{OpaqueProviderPayload, OriginIdentity, ProviderItem};
use harutal_core::ids::CallId;
use harutal_core::llm::{
    EventStream, FinishReason, GenerateRequest, HistoryItem, ModelCapabilities, ProviderError,
    ProviderErrorKind, ReasoningCapability, RequestProtocol, StreamEvent, UsageStats, WireToolMode,
};
use harutal_core::tools::{RUN_CODE_TOOL_NAME, RunCodeArgs};
use harutal_core::traits::{BlobReader, CancelToken};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::error;
use crate::sse::{MAX_STREAM_ACCUMULATED_BYTES, SseDecoder, SseEvent, SseProtocol};
use crate::wire_mapper::{chat_messages, chat_tools, prepare_history};

/// Chat reasoning extension fields that are replayed as opaque provider items.
const REASONING_FIELDS: [&str; 3] = ["reasoning_content", "reasoning", "reasoning_text"];

/// Chat Completions generation endpoint path named in protocol guidance.
const CHAT_COMPLETIONS_ENDPOINT: &str = "/chat/completions";

/// Maximum number of distinct tool call indexes tracked for one response.
const MAX_TRACKED_TOOL_CALLS: usize = 2048;

/// Maximum byte length of one tracked identifier string.
const MAX_IDENTIFIER_BYTES: usize = 1024;

/// Maximum cumulative identifier bytes tracked for one response.
const MAX_TRACKED_IDENTIFIER_BYTES: usize = 1024 * 1024;

/// Starts one streaming Chat Completions request.
///
/// The returned stream yields canonical [`StreamEvent`] values and ends with a terminal
/// `Completed` or `Failed` event. Pre-HTTP validation failures are reported as the first
/// `Failed` event without sending an HTTP request.
pub(crate) fn stream_chat(
    request: GenerateRequest,
    capabilities: ModelCapabilities,
    http: reqwest::Client,
    credential: SecretString,
    blobs: &dyn BlobReader,
    cancel: CancelToken,
) -> Pin<Box<dyn EventStream + '_>> {
    let origin = request.origin.clone();
    let body = {
        let secrets = [credential.expose_secret()];
        if !matches!(request.protocol, RequestProtocol::ChatCompletions) {
            return failed_stream(ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                "chat completions adapter requires the chat_completions protocol",
            ));
        }
        if let Err(error) = validate_request_capabilities(&request, &capabilities, &secrets) {
            return failed_stream(error);
        }
        let prepared =
            match prepare_history(&request.history, capabilities.image_input.value, blobs) {
                Ok(prepared) => prepared,
                Err(error) => return failed_stream(error),
            };
        match build_chat_request(request, capabilities, &prepared, blobs, &secrets) {
            Ok(body) => body,
            Err(error) => return failed_stream(error),
        }
    };

    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return failed_stream(ProviderError::new(
            ProviderErrorKind::Server,
            "chat completion streaming requires a Tokio runtime",
        ));
    };
    let (sender, receiver) = mpsc::channel(64);
    let task = runtime.spawn(Box::pin(run_chat_stream(
        origin, http, credential, body, sender, cancel,
    )));
    Box::pin(ChatEventStream {
        receiver,
        task: Some(task),
    })
}

/// Event stream backed by the spawned Chat Completions request task.
struct ChatEventStream {
    receiver: mpsc::Receiver<StreamEvent>,
    task: Option<JoinHandle<()>>,
}

impl EventStream for ChatEventStream {
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<StreamEvent>> {
        self.get_mut().receiver.poll_recv(cx)
    }
}

impl Drop for ChatEventStream {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Builds a stream that yields a single terminal `Failed` event without any HTTP request.
fn failed_stream<'a>(error: ProviderError) -> Pin<Box<dyn EventStream + 'a>> {
    let (sender, receiver) = mpsc::channel(1);
    if sender.try_send(StreamEvent::Failed(error)).is_err() {
        tracing::debug!("chat completion failed stream receiver closed before send");
    }
    drop(sender);
    Box::pin(ChatEventStream {
        receiver,
        task: None,
    })
}

/// Validates capability-dependent request options before any HTTP request is sent.
fn validate_request_capabilities(
    request: &GenerateRequest,
    capabilities: &ModelCapabilities,
    secrets: &[&str],
) -> Result<(), ProviderError> {
    if request.tool_mode == WireToolMode::CodeMode && !capabilities.tool_calling.value {
        return Err(error::capability_mismatch(
            &format!(
                "model `{}` does not support tool calling required by code mode; enable tool calling in the model capability settings",
                request.origin.model
            ),
            secrets,
        ));
    }
    if let Some(level) = &request.reasoning {
        match &capabilities.reasoning.value {
            ReasoningCapability::Unsupported => {
                return Err(error::capability_mismatch(
                    &format!(
                        "model `{}` does not support reasoning levels; clear the agent reasoning level or choose a reasoning-capable model",
                        request.origin.model
                    ),
                    secrets,
                ));
            }
            ReasoningCapability::Supported { levels, .. } => {
                if !capabilities.reasoning.value.supports(level) {
                    let allowed = levels
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(error::capability_mismatch(
                        &format!(
                            "reasoning level `{level}` is not supported by model `{}`; supported levels: {allowed}",
                            request.origin.model
                        ),
                        secrets,
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Serializes one stateless Chat Completions request body.
fn build_chat_request(
    request: GenerateRequest,
    capabilities: ModelCapabilities,
    prepared_history: &[HistoryItem],
    blobs: &dyn BlobReader,
    secrets: &[&str],
) -> Result<Vec<u8>, ProviderError> {
    let GenerateRequest {
        origin,
        protocol: _,
        system,
        history: _,
        tool_mode,
        reasoning,
        output_limit,
        prompt_cache_key,
    } = request;
    let ModelCapabilities {
        max_output_tokens,
        reasoning_replay,
        ..
    } = capabilities;
    let messages = chat_messages(
        &system,
        prepared_history,
        tool_mode,
        reasoning_replay.value,
        blobs,
    )?;
    let output_limit = output_limit.min(max_output_tokens.value);
    let mut body = Map::new();
    body.insert("model".to_owned(), Value::String(origin.model.to_string()));
    body.insert("messages".to_owned(), Value::Array(messages));
    body.insert("store".to_owned(), Value::Bool(false));
    body.insert("stream".to_owned(), Value::Bool(true));
    body.insert(
        "stream_options".to_owned(),
        serde_json::json!({ "include_usage": true }),
    );
    body.insert("parallel_tool_calls".to_owned(), Value::Bool(false));
    body.insert(
        "max_tokens".to_owned(),
        serde_json::json!(output_limit.get()),
    );
    if let Some(key) = &prompt_cache_key {
        body.insert(
            "prompt_cache_key".to_owned(),
            Value::String(key.to_string()),
        );
    }
    if let Some(level) = &reasoning {
        body.insert(
            "reasoning_effort".to_owned(),
            Value::String(level.to_string()),
        );
    }
    if let Some(tools) = chat_tools(tool_mode) {
        body.insert("tools".to_owned(), Value::Array(tools));
    }
    serde_json::to_vec(&Value::Object(body)).map_err(|err| {
        error::parse_error(
            &format!("failed to serialize chat completion request: {err}"),
            secrets,
        )
    })
}

/// Returns the Chat Completions endpoint for a normalized base URL.
fn chat_completions_url(origin: &OriginIdentity) -> reqwest::Url {
    let mut url = origin.base_url.as_url().clone();
    let base_path = url.path().trim_end_matches('/');
    url.set_path(&format!("{base_path}{CHAT_COMPLETIONS_ENDPOINT}"));
    url
}

/// Sends the HTTP request, decodes the SSE stream, and forwards canonical events.
async fn run_chat_stream(
    origin: OriginIdentity,
    http: reqwest::Client,
    credential: SecretString,
    body: Vec<u8>,
    sender: mpsc::Sender<StreamEvent>,
    cancel: CancelToken,
) {
    let secrets = [credential.expose_secret()];
    if cancel.is_cancelled() {
        send_terminal(&sender, error::cancelled()).await;
        return;
    }
    let request = http
        .post(chat_completions_url(&origin))
        .bearer_auth(credential.expose_secret())
        .header(reqwest::header::ACCEPT, "text/event-stream")
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body);
    let response = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            send_terminal(&sender, error::cancelled()).await;
            return;
        }
        result = request.send() => result,
    };
    let mut response = match response {
        Ok(response) => response,
        Err(err) => {
            let error = if err.is_timeout() {
                error::timeout("chat completion request timed out", &secrets)
            } else {
                error::network_error(
                    &format!("chat completion request failed: {}", err.without_url()),
                    &secrets,
                )
            };
            send_terminal(&sender, error).await;
            return;
        }
    };
    if !response.status().is_success() {
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let request_id = response
            .headers()
            .get("x-request-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let error_body = match error::read_http_error_body(&mut response, &cancel).await {
            Ok(body) => body,
            Err(error) => {
                send_terminal(&sender, error).await;
                return;
            }
        };
        let normalized = error::normalize_http_error(
            status,
            &error_body,
            retry_after.as_deref(),
            request_id.as_deref(),
            &secrets,
        );
        let error = error::with_protocol_rejection_guidance(
            normalized,
            CHAT_COMPLETIONS_ENDPOINT,
            "responses",
            &secrets,
        );
        send_terminal(&sender, error).await;
        return;
    }
    let mut decoder = SseDecoder::new(SseProtocol::ChatCompletions);
    let mut accumulator = ChatAccumulator::new(origin);
    loop {
        if cancel.is_cancelled() {
            send_terminal(&sender, error::cancelled()).await;
            return;
        }
        let next = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                send_terminal(&sender, error::cancelled()).await;
                return;
            }
            result = response.chunk() => result,
        };
        match next {
            Ok(Some(bytes)) => {
                let events = match decoder.push_chunk(&bytes) {
                    Ok(events) => events,
                    Err(error) => {
                        send_terminal(&sender, error).await;
                        return;
                    }
                };
                for event in &events {
                    let step = match accumulator.handle_event(event, &secrets) {
                        Ok(step) => step,
                        Err(error) => {
                            send_terminal(&sender, error).await;
                            return;
                        }
                    };
                    for output in step.events {
                        if !send_event(&sender, &cancel, output).await {
                            if cancel.is_cancelled() {
                                send_terminal(&sender, error::cancelled()).await;
                            }
                            return;
                        }
                    }
                    if step.terminal {
                        return;
                    }
                }
            }
            Ok(None) => {
                match decoder.finish() {
                    Ok(()) => match accumulator.finish_terminal(&secrets) {
                        Ok(events) => {
                            for output in events {
                                if !send_event(&sender, &cancel, output).await {
                                    if cancel.is_cancelled() {
                                        send_terminal(&sender, error::cancelled()).await;
                                    }
                                    return;
                                }
                            }
                        }
                        Err(error) => send_terminal(&sender, error).await,
                    },
                    Err(error) => send_terminal(&sender, error).await,
                }
                return;
            }
            Err(err) => {
                let error = if err.is_timeout() {
                    error::timeout("chat completion stream timed out", &secrets)
                } else {
                    error::stream_interrupted(
                        &format!("chat completion stream interrupted: {}", err.without_url()),
                        &secrets,
                    )
                };
                send_terminal(&sender, error).await;
                return;
            }
        }
    }
}

/// Sends a terminal `Failed` event, ignoring a closed receiver.
async fn send_terminal(sender: &mpsc::Sender<StreamEvent>, error: ProviderError) {
    if sender.send(StreamEvent::Failed(error)).await.is_err() {
        tracing::debug!("chat completion receiver closed before terminal error");
    }
}

/// Sends one event, returning false when the receiver closed or cancellation won.
async fn send_event(
    sender: &mpsc::Sender<StreamEvent>,
    cancel: &CancelToken,
    event: StreamEvent,
) -> bool {
    tokio::select! {
        biased;
        () = cancel.cancelled() => false,
        result = sender.send(event) => result.is_ok(),
    }
}

/// Events produced by processing one SSE event.
#[derive(Debug)]
struct Accumulated {
    events: Vec<StreamEvent>,
    terminal: bool,
}

impl Accumulated {
    fn empty() -> Self {
        Self {
            events: Vec::new(),
            terminal: false,
        }
    }
}

/// One indexed streaming tool call under reconstruction.
#[derive(Default)]
struct PendingCall {
    id: Option<CallId>,
    name: String,
    arguments: String,
    started: bool,
    sent_args_len: usize,
}

/// Accumulates Chat Completions chunks into canonical stream events.
struct ChatAccumulator {
    origin: OriginIdentity,
    text: String,
    reasoning: BTreeMap<String, String>,
    calls: BTreeMap<u64, PendingCall>,
    finish_reason: Option<FinishReason>,
    finalized: bool,
    finished: bool,
    accumulated_bytes: usize,
    max_accumulated_bytes: usize,
    identifier_bytes: usize,
    max_identifier_bytes: usize,
}

impl ChatAccumulator {
    fn new(origin: OriginIdentity) -> Self {
        Self::with_limits(
            origin,
            MAX_STREAM_ACCUMULATED_BYTES,
            MAX_TRACKED_IDENTIFIER_BYTES,
        )
    }

    #[cfg(test)]
    fn with_max_accumulated_bytes(origin: OriginIdentity, max_accumulated_bytes: usize) -> Self {
        Self::with_limits(origin, max_accumulated_bytes, MAX_TRACKED_IDENTIFIER_BYTES)
    }

    fn with_limits(
        origin: OriginIdentity,
        max_accumulated_bytes: usize,
        max_identifier_bytes: usize,
    ) -> Self {
        Self {
            origin,
            text: String::new(),
            reasoning: BTreeMap::new(),
            calls: BTreeMap::new(),
            finish_reason: None,
            finalized: false,
            finished: false,
            accumulated_bytes: 0,
            max_accumulated_bytes,
            identifier_bytes: 0,
            max_identifier_bytes,
        }
    }

    fn handle_event(
        &mut self,
        event: &SseEvent,
        secrets: &[&str],
    ) -> Result<Accumulated, ProviderError> {
        let data = event.data.trim();
        if data.is_empty() {
            return Ok(Accumulated::empty());
        }
        if data == "[DONE]" {
            let events = self.finish_terminal(secrets)?;
            return Ok(Accumulated {
                events,
                terminal: true,
            });
        }
        let value: Value = serde_json::from_str(data).map_err(|err| {
            error::parse_error(&format!("malformed chat completion chunk: {err}"), secrets)
        })?;
        let object = value.as_object().ok_or_else(|| {
            error::parse_error("chat completion chunk must be a JSON object", secrets)
        })?;
        if object.get("error").is_some_and(|error| !error.is_null()) {
            return Err(error::normalize_stream_error(data, secrets));
        }
        if let Some(kind) = object.get("object") {
            match kind.as_str() {
                Some("chat.completion.chunk") => {}
                Some(_) => return Ok(Accumulated::empty()),
                None => {
                    return Err(error::parse_error(
                        "chat completion chunk object must be a string",
                        secrets,
                    ));
                }
            }
        }
        let mut events = Vec::new();
        if let Some(choices) = object.get("choices").filter(|choices| !choices.is_null()) {
            let choices = choices.as_array().ok_or_else(|| {
                error::parse_error("chat completion choices must be an array", secrets)
            })?;
            let choice = choices
                .iter()
                .find(|choice| choice.get("index").and_then(Value::as_u64) == Some(0))
                .or_else(|| choices.first());
            if let Some(choice) = choice {
                self.handle_choice(choice, &mut events, secrets)?;
            }
        }
        if let Some(usage) = object.get("usage").filter(|usage| !usage.is_null()) {
            events.push(StreamEvent::Usage(parse_usage(usage, secrets)?));
        }
        Ok(Accumulated {
            events,
            terminal: false,
        })
    }

    fn handle_choice(
        &mut self,
        choice: &Value,
        events: &mut Vec<StreamEvent>,
        secrets: &[&str],
    ) -> Result<(), ProviderError> {
        let choice = choice.as_object().ok_or_else(|| {
            error::parse_error("chat completion choice must be an object", secrets)
        })?;
        if let Some(delta) = choice.get("delta").filter(|delta| !delta.is_null()) {
            let delta = delta.as_object().ok_or_else(|| {
                error::parse_error("chat completion delta must be an object", secrets)
            })?;
            self.handle_delta(delta, events, secrets)?;
        }
        if let Some(finish_reason) = choice.get("finish_reason").filter(|value| !value.is_null()) {
            let text = finish_reason.as_str().ok_or_else(|| {
                error::parse_error("chat completion finish_reason must be a string", secrets)
            })?;
            let reason = parse_finish_reason(text, secrets)?;
            match self.finish_reason {
                None => {
                    self.finish_reason = Some(reason);
                    self.finalize_pending(events, secrets)?;
                }
                Some(existing) if existing == reason => {}
                Some(_) => {
                    return Err(error::parse_error(
                        "chat completion reported conflicting finish_reason values",
                        secrets,
                    ));
                }
            }
        }
        Ok(())
    }

    fn handle_delta(
        &mut self,
        delta: &Map<String, Value>,
        events: &mut Vec<StreamEvent>,
        secrets: &[&str],
    ) -> Result<(), ProviderError> {
        if let Some(content) = delta.get("content").filter(|value| !value.is_null()) {
            let content = content.as_str().ok_or_else(|| {
                error::parse_error("chat completion delta content must be a string", secrets)
            })?;
            if !content.is_empty() {
                reserve_accumulated(
                    &mut self.accumulated_bytes,
                    self.max_accumulated_bytes,
                    content.len(),
                    secrets,
                )?;
                self.text.push_str(content);
                events.push(StreamEvent::TextDelta(content.to_owned()));
            }
        }
        for field in REASONING_FIELDS {
            let Some(value) = delta.get(field).filter(|value| !value.is_null()) else {
                continue;
            };
            let Some(reasoning) = value.as_str() else {
                if field == "reasoning_content" {
                    return Err(error::parse_error(
                        "chat completion delta reasoning_content must be a string",
                        secrets,
                    ));
                }
                continue;
            };
            if !reasoning.is_empty() {
                reserve_accumulated(
                    &mut self.accumulated_bytes,
                    self.max_accumulated_bytes,
                    reasoning.len(),
                    secrets,
                )?;
                self.reasoning
                    .entry(field.to_owned())
                    .or_default()
                    .push_str(reasoning);
                events.push(StreamEvent::ReasoningDelta(reasoning.to_owned()));
            }
        }
        if let Some(tool_calls) = delta.get("tool_calls").filter(|value| !value.is_null()) {
            let tool_calls = tool_calls.as_array().ok_or_else(|| {
                error::parse_error("chat completion delta tool_calls must be an array", secrets)
            })?;
            for tool_call in tool_calls {
                self.handle_tool_call_delta(tool_call, events, secrets)?;
            }
        }
        Ok(())
    }

    fn handle_tool_call_delta(
        &mut self,
        value: &Value,
        events: &mut Vec<StreamEvent>,
        secrets: &[&str],
    ) -> Result<(), ProviderError> {
        let object = value.as_object().ok_or_else(|| {
            error::parse_error("chat completion tool call delta must be an object", secrets)
        })?;
        let index = object.get("index").and_then(Value::as_u64).ok_or_else(|| {
            error::parse_error(
                "chat completion tool call delta is missing a numeric index",
                secrets,
            )
        })?;
        if !self.calls.contains_key(&index) && self.calls.len() >= MAX_TRACKED_TOOL_CALLS {
            return Err(error::stream_interrupted(
                &format!(
                    "chat completion response exceeds the {MAX_TRACKED_TOOL_CALLS} tracked tool call limit"
                ),
                secrets,
            ));
        }
        let call = self.calls.entry(index).or_default();
        if let Some(id_value) = object.get("id").filter(|value| !value.is_null()) {
            let id_text = id_value.as_str().ok_or_else(|| {
                error::parse_error("chat completion tool call id must be a string", secrets)
            })?;
            if id_text.len() > MAX_IDENTIFIER_BYTES {
                return Err(error::parse_error(
                    &format!(
                        "chat completion tool call id exceeds the {MAX_IDENTIFIER_BYTES} byte limit"
                    ),
                    secrets,
                ));
            }
            let Ok(id) = CallId::try_new(id_text.to_owned()) else {
                return Err(error::parse_error(
                    "chat completion tool call id must not be empty",
                    secrets,
                ));
            };
            if let Some(existing) = &call.id {
                if existing != &id {
                    return Err(error::parse_error(
                        "chat completion reported conflicting ids for one tool call index",
                        secrets,
                    ));
                }
            } else {
                reserve_identifier(
                    &mut self.identifier_bytes,
                    self.max_identifier_bytes,
                    id_text,
                    secrets,
                )?;
                call.id = Some(id.clone());
                if !call.started {
                    call.started = true;
                    events.push(StreamEvent::ToolCallStart { id: id.clone() });
                }
                let buffered = call.arguments[call.sent_args_len..].to_owned();
                if !buffered.is_empty() {
                    call.sent_args_len = call.arguments.len();
                    events.push(StreamEvent::ToolCallArgsDelta {
                        id,
                        delta: buffered,
                    });
                }
            }
        }
        if let Some(type_value) = object.get("type").filter(|value| !value.is_null()) {
            let type_text = type_value.as_str().ok_or_else(|| {
                error::parse_error("chat completion tool call type must be a string", secrets)
            })?;
            if type_text != "function" {
                return Err(error::parse_error(
                    &format!("unsupported chat completion tool call type `{type_text}`"),
                    secrets,
                ));
            }
        }
        if let Some(function_value) = object.get("function").filter(|value| !value.is_null()) {
            let function = function_value.as_object().ok_or_else(|| {
                error::parse_error(
                    "chat completion tool call function must be an object",
                    secrets,
                )
            })?;
            if let Some(name_value) = function.get("name").filter(|value| !value.is_null()) {
                let name = name_value.as_str().ok_or_else(|| {
                    error::parse_error(
                        "chat completion tool call function name must be a string",
                        secrets,
                    )
                })?;
                if call.name.len().saturating_add(name.len()) > MAX_IDENTIFIER_BYTES {
                    return Err(error::parse_error(
                        &format!(
                            "chat completion tool call function name exceeds the {MAX_IDENTIFIER_BYTES} byte limit"
                        ),
                        secrets,
                    ));
                }
                reserve_accumulated(
                    &mut self.accumulated_bytes,
                    self.max_accumulated_bytes,
                    name.len(),
                    secrets,
                )?;
                call.name.push_str(name);
            }
            if let Some(arguments_value) =
                function.get("arguments").filter(|value| !value.is_null())
            {
                let delta = arguments_value.as_str().ok_or_else(|| {
                    error::parse_error(
                        "chat completion tool call function arguments must be a string",
                        secrets,
                    )
                })?;
                reserve_accumulated(
                    &mut self.accumulated_bytes,
                    self.max_accumulated_bytes,
                    delta.len(),
                    secrets,
                )?;
                call.arguments.push_str(delta);
                if let Some(id) = &call.id
                    && !delta.is_empty()
                {
                    call.sent_args_len = call.arguments.len();
                    events.push(StreamEvent::ToolCallArgsDelta {
                        id: id.clone(),
                        delta: delta.to_owned(),
                    });
                }
            }
        }
        Ok(())
    }

    fn finalize_pending(
        &mut self,
        events: &mut Vec<StreamEvent>,
        secrets: &[&str],
    ) -> Result<(), ProviderError> {
        if self.finalized {
            return Ok(());
        }
        let mut completed = Vec::with_capacity(self.calls.len());
        for (index, call) in &self.calls {
            let Some(id) = call.id.clone() else {
                return Err(error::parse_error(
                    &format!("chat completion tool call index {index} is missing an id"),
                    secrets,
                ));
            };
            if call.name != RUN_CODE_TOOL_NAME {
                return Err(error::parse_error(
                    &format!(
                        "unsupported tool call name `{}`; only {RUN_CODE_TOOL_NAME} is allowed",
                        call.name
                    ),
                    secrets,
                ));
            }
            let args: RunCodeArgs = serde_json::from_str(&call.arguments).map_err(|err| {
                error::parse_error(
                    &format!("invalid {RUN_CODE_TOOL_NAME} arguments: {err}"),
                    secrets,
                )
            })?;
            completed.push((id, args));
        }
        if self.finish_reason == Some(FinishReason::ToolCalls) && completed.is_empty() {
            return Err(error::parse_error(
                "chat completion finish_reason was tool_calls but no tool calls were received",
                secrets,
            ));
        }
        let mut reasoning_fields = Map::new();
        for (field, text) in &self.reasoning {
            if !text.is_empty() {
                reasoning_fields.insert(field.clone(), Value::String(text.clone()));
            }
        }
        if !reasoning_fields.is_empty() {
            events.push(StreamEvent::ItemDone(ProviderItem {
                origin: self.origin.clone(),
                payload: OpaqueProviderPayload::from(Value::Object(reasoning_fields)),
            }));
        }
        for (id, args) in completed {
            events.push(StreamEvent::ToolCallDone { id, args });
        }
        self.finalized = true;
        Ok(())
    }

    fn finish_terminal(&mut self, secrets: &[&str]) -> Result<Vec<StreamEvent>, ProviderError> {
        if self.finished {
            return Ok(Vec::new());
        }
        let mut events = Vec::new();
        if !self.finalized {
            if self.finish_reason.is_none() {
                return Err(error::parse_error(
                    "chat completion stream ended without a finish_reason",
                    secrets,
                ));
            }
            self.finalize_pending(&mut events, secrets)?;
        }
        let finish_reason = self.finish_reason.ok_or_else(|| {
            error::parse_error(
                "chat completion stream ended without a finish_reason",
                secrets,
            )
        })?;
        tracing::trace!(
            text_chars = self.text.len(),
            reasoning_fields = self.reasoning.len(),
            "chat completion stream finished"
        );
        events.push(StreamEvent::Completed {
            finish_reason,
            response_id: None,
        });
        self.finished = true;
        Ok(events)
    }
}

/// Reserves cumulative text/reasoning/tool-call buffer bytes before appending.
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
                "chat completion response exceeds the {max_accumulated_bytes} byte accumulation limit"
            ),
            secrets,
        ));
    }
    *accumulated_bytes = new_total;
    Ok(())
}

/// Reserves cumulative tracked identifier bytes, capping each identifier string length.
fn reserve_identifier(
    identifier_bytes: &mut usize,
    max_identifier_bytes: usize,
    identifier: &str,
    secrets: &[&str],
) -> Result<(), ProviderError> {
    if identifier.len() > MAX_IDENTIFIER_BYTES {
        return Err(error::parse_error(
            &format!("chat completion identifier exceeds the {MAX_IDENTIFIER_BYTES} byte limit"),
            secrets,
        ));
    }
    let new_total = identifier_bytes.saturating_add(identifier.len());
    if new_total > max_identifier_bytes {
        return Err(error::stream_interrupted(
            &format!(
                "chat completion response exceeds the {max_identifier_bytes} byte identifier limit"
            ),
            secrets,
        ));
    }
    *identifier_bytes = new_total;
    Ok(())
}

/// Parses the trailing Chat Completions usage object into exact `u64` counts.
fn parse_usage(value: &Value, secrets: &[&str]) -> Result<UsageStats, ProviderError> {
    let usage: ChatUsageWire = serde_json::from_value(value.clone()).map_err(|err| {
        error::parse_error(&format!("invalid chat completion usage: {err}"), secrets)
    })?;
    let cached_input_tokens = usage
        .prompt_tokens_details
        .as_ref()
        .and_then(|details| details.cached_tokens)
        .or(usage.prompt_cache_hit_tokens);
    let reasoning_tokens = usage
        .completion_tokens_details
        .as_ref()
        .and_then(|details| details.reasoning_tokens)
        .or(usage.reasoning_tokens);
    Ok(UsageStats {
        input_tokens: usage.prompt_tokens,
        output_tokens: usage.completion_tokens,
        reasoning_tokens,
        cached_input_tokens,
    })
}

#[derive(Deserialize)]
struct ChatUsageWire {
    prompt_tokens: u64,
    completion_tokens: u64,
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetails>,
    #[serde(default)]
    completion_tokens_details: Option<CompletionTokensDetails>,
    #[serde(default)]
    prompt_cache_hit_tokens: Option<u64>,
    #[serde(default)]
    reasoning_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct PromptTokensDetails {
    #[serde(default)]
    cached_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct CompletionTokensDetails {
    #[serde(default)]
    reasoning_tokens: Option<u64>,
}

/// Maps a Chat Completions finish reason string to the canonical enum.
fn parse_finish_reason(value: &str, secrets: &[&str]) -> Result<FinishReason, ProviderError> {
    match value {
        "stop" => Ok(FinishReason::Stop),
        "length" => Ok(FinishReason::Length),
        "tool_calls" | "function_call" => Ok(FinishReason::ToolCalls),
        "content_filter" => Ok(FinishReason::ContentFilter),
        other => Err(error::parse_error(
            &format!("unknown chat completion finish_reason `{other}`"),
            secrets,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::future::poll_fn;
    use std::num::NonZeroU64;
    use std::time::Duration;

    use harutal_core::content::{AssistantPart, UserContentPart};
    use harutal_core::error::ImageError;
    use harutal_core::ids::{
        ApiProtocol, BaseUrl, ModelId, PromptCacheKey, ProviderId, ReasoningLevel, Sha256Digest,
    };
    use harutal_core::tools::OuterRunCodeCall;
    use serde_json::json;

    use crate::test_support::{MockOpenAiServer, MockResponse};

    const CHAT_TEXT_FIXTURE: &str = include_str!("../tests/fixtures/chat_text.sse");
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
        }
    }

    fn test_capabilities(
        max_output_tokens: u64,
        reasoning: ReasoningCapability,
    ) -> ModelCapabilities {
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

    async fn run_stream(
        request: GenerateRequest,
        capabilities: ModelCapabilities,
    ) -> Vec<StreamEvent> {
        let http = reqwest::Client::new();
        let blobs = EmptyBlobs;
        let credential = SecretString::from(SECRET_CANARY.to_owned());
        let stream = stream_chat(
            request,
            capabilities,
            http,
            credential,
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
        keyed.prompt_cache_key = Some(
            PromptCacheKey::try_new("0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11".to_owned()).unwrap(),
        );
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
        let events = run_stream(request, capabilities).await;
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
                content: "ok [block b0]".to_owned(),
                suffix_notices: Vec::new(),
            },
            user_message("second"),
        ];
        let request = test_request(origin, history, WireToolMode::CodeMode, None, 4096);
        let mut capabilities = test_capabilities(8192, ReasoningCapability::Unsupported);
        capabilities.reasoning_replay.value = true;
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
        assert_eq!(tool["content"], json!("ok [block b0]"));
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
        capabilities.reasoning_replay.value = true;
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
        assert!(!capabilities.reasoning_replay.value);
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
        capabilities.reasoning_replay.value = true;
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
                &chat_event(&json!({"choices":[{"index":0,"delta":{"content":"12345"},"finish_reason":null}]})),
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
        let over = chat_event(
            &json!({"choices":[{"index":0,"delta":{"content":"x"},"finish_reason":null}]}),
        );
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
}
