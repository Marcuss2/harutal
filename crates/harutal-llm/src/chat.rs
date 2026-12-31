//! Streaming Chat Completions protocol adapter.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use harutal_core::content::{OpaqueProviderPayload, OriginIdentity, ProviderItem};
use harutal_core::ids::{CallId, SessionId};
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
use crate::wire_mapper::{
    chat_messages, chat_tool_call_extra_fields, chat_tools, prepare_history, tool_call_extras_item,
};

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
    timeout: Duration,
    blobs: &dyn BlobReader,
    cancel: CancelToken,
) -> Pin<Box<dyn EventStream + '_>> {
    let origin = request.origin.clone();
    let session_id = request.session_id;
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
    let task = runtime.spawn(Box::pin(run_chat_stream(ChatStreamTask {
        origin,
        http,
        credential,
        timeout,
        body,
        session_id,
        sender,
        cancel,
    })));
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
        session_id: _,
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

/// Builds the Chat Completions HTTP request with auth, SSE headers, and any base-URL override.
fn build_chat_http_request(
    http: &reqwest::Client,
    origin: &OriginIdentity,
    credential: &SecretString,
    body: Vec<u8>,
    session_id: Option<&SessionId>,
) -> reqwest::RequestBuilder {
    let builder = http
        .post(chat_completions_url(origin))
        .bearer_auth(credential.expose_secret())
        .header(reqwest::header::ACCEPT, "text/event-stream")
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body);
    crate::overrides::apply(builder, &origin.base_url, session_id)
}

struct ChatStreamTask {
    origin: OriginIdentity,
    http: reqwest::Client,
    credential: SecretString,
    timeout: Duration,
    body: Vec<u8>,
    session_id: Option<SessionId>,
    sender: mpsc::Sender<StreamEvent>,
    cancel: CancelToken,
}

/// Sends the HTTP request, decodes the SSE stream, and forwards canonical events.
async fn run_chat_stream(task: ChatStreamTask) {
    let ChatStreamTask {
        origin,
        http,
        credential,
        timeout,
        body,
        session_id,
        sender,
        cancel,
    } = task;
    let secrets = [credential.expose_secret()];
    if cancel.is_cancelled() {
        send_terminal(&sender, error::cancelled()).await;
        return;
    }
    let request = build_chat_http_request(&http, &origin, &credential, body, session_id.as_ref())
        .timeout(timeout);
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
    extras: Map<String, Value>,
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
        let extra_fields = chat_tool_call_extra_fields(object);
        for (key, value) in extra_fields {
            call.extras.entry(key).or_insert(value);
        }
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
        let mut extra_items = Vec::new();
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
            if let Some(item) = tool_call_extras_item(&self.origin, id.as_ref(), &call.extras) {
                extra_items.push(item);
            }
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
        for item in extra_items {
            events.push(StreamEvent::ItemDone(item));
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
mod tests;
