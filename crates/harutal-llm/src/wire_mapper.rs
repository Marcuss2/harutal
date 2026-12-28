//! Native history normalization and Chat/Responses wire mapping.
//!
//! Consumes projected [`HistoryItem`]s that are already truncated and footered by
//! `harutal-store::projection`; owns native role serialization, host-content tagging,
//! multimodal and consecutive-user coalescing, runtime suffix placement, and
//! `function_call`/`tool_calls` reconstruction. It never re-truncates or recomputes footers,
//! never emits a custom wire role, and resolves image bytes only through [`BlobReader`].

use std::collections::HashSet;

use base64::Engine as _;
use harutal_core::content::{
    AssistantPart, ImageRef, OpaqueProviderPayload, OriginIdentity, ProviderItem, UserContentPart,
};
use harutal_core::error::ImageError;
use harutal_core::ids::Sha256Digest;
use harutal_core::llm::{
    HistoryItem, ProviderError, ProviderErrorKind, ReasoningReplayRequirement, WireToolMode,
};
use harutal_core::tools::{OuterRunCodeCall, RunCodeArgs};
use harutal_core::traits::BlobReader;
use serde_json::{Map, Value, json};

const RUN_CODE_DESCRIPTION: &str = "Execute a Python 3 program that calls the generated tools SDK and returns a JSON result. The code argument must be Python source, never JavaScript.";

/// Keys that a replayed Chat provider-item payload must never overwrite on an assistant message.
const CHAT_RESERVED_MESSAGE_KEYS: [&str; 7] = [
    "role",
    "content",
    "tool_calls",
    "name",
    "tool_call_id",
    "function_call",
    "type",
];

/// Reserved keys that replayed per-tool-call extras must never overwrite on a Chat tool call.
const CHAT_RESERVED_TOOL_CALL_KEYS: [&str; 4] = ["id", "type", "function", "index"];

/// Reserved keys that replayed per-tool-call extras must never overwrite on a Responses
/// reconstructed `function_call` item.
const RESPONSES_RESERVED_FUNCTION_CALL_KEYS: [&str; 5] =
    ["type", "call_id", "name", "arguments", "id"];

/// Payload discriminator for per-tool-call opaque extra fields stored in `ProviderItem`s.
const TOOL_CALL_EXTRAS_TYPE: &str = "tool_call_extras";

/// Returns the opaque extra fields attached to a tool call from matching tool-call-extras
/// provider items.
fn tool_call_extras<'a>(
    provider_items: &'a [ProviderItem],
    call_id: &str,
) -> Option<&'a Map<String, Value>> {
    provider_items.iter().find_map(|item| {
        let payload = item.payload.as_value().as_object()?;
        if payload.get("type").and_then(Value::as_str) != Some(TOOL_CALL_EXTRAS_TYPE) {
            return None;
        }
        if payload.get("call_id").and_then(Value::as_str) != Some(call_id) {
            return None;
        }
        payload.get("fields").and_then(Value::as_object)
    })
}

/// Extracts opaque extra fields from a streamed Chat tool-call object, excluding reserved
/// protocol keys that are reconstructed canonically on replay.
pub(crate) fn chat_tool_call_extra_fields(object: &Map<String, Value>) -> Map<String, Value> {
    object
        .iter()
        .filter(|(key, _)| !CHAT_RESERVED_TOOL_CALL_KEYS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// Extracts opaque extra fields from a Responses `function_call` item, excluding standard
/// keys reconstructed canonically on replay.
pub(crate) fn responses_function_call_extra_fields(
    item: &Map<String, Value>,
) -> Map<String, Value> {
    item.iter()
        .filter(|(key, _)| !RESPONSES_RESERVED_FUNCTION_CALL_KEYS.contains(&key.as_str()))
        .filter(|(key, _)| key.as_str() != "status")
        .filter(|(_, value)| !value.is_null())
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// Builds a tool-call-extras provider item for one tool call when fields are non-empty.
pub(crate) fn tool_call_extras_item(
    origin: &OriginIdentity,
    call_id: &str,
    fields: &Map<String, Value>,
) -> Option<ProviderItem> {
    if fields.is_empty() {
        return None;
    }
    Some(ProviderItem {
        origin: origin.clone(),
        payload: OpaqueProviderPayload::from(json!({
            "type": TOOL_CALL_EXTRAS_TYPE,
            "call_id": call_id,
            "fields": fields,
        })),
    })
}

/// Normalizes projected history for both OpenAI-compatible wire protocols.
///
/// The input items are already projected, truncated, and footered; this function never
/// truncates or rewrites tool-result content. It:
///
/// - converts host-only items to native user-role tagged text (`<project-instructions>`,
///   `<compacted-summary>` plus the existing bare summary tag, and `<harutal-runtime>`),
/// - coalesces every adjacent user-role item in order while preserving ordered content parts
///   (including `[text, image, text]` order),
/// - suffixes runtime notices onto an adjacent or trailing [`HistoryItem::ToolResult`] after
///   its existing content/footer, and otherwise emits them as user-role tagged text,
/// - never inserts a user-role item between an assistant `tool_calls` item and its tool results,
/// - gates images on `image_input` before any HTTP request and verifies each image blob resolves
///   through `blobs`.
///
/// The returned history contains only [`HistoryItem::User`], [`HistoryItem::Assistant`], and
/// [`HistoryItem::ToolResult`] items. Image parts remain [`UserContentPart::Image`] references;
/// callers resolve them to typed base64 data URLs with [`image_data_url`] when serializing.
///
/// # Errors
///
/// Returns [`ProviderErrorKind::CapabilityMismatch`] when any image is present and `image_input`
/// is false, and [`ProviderErrorKind::InvalidRequest`] when an image blob cannot be read.
pub(crate) fn prepare_history(
    history: &[HistoryItem],
    image_input: bool,
    blobs: &dyn BlobReader,
) -> Result<Vec<HistoryItem>, ProviderError> {
    validate_images(history, image_input, blobs)?;

    let mut out: Vec<HistoryItem> = Vec::new();
    let mut pending_results: usize = 0;
    let mut pending_notices: Vec<String> = Vec::new();
    let mut deferred_user: Vec<UserContentPart> = Vec::new();

    for item in history {
        match item {
            HistoryItem::ProjectInstructions { text } => {
                let parts = vec![UserContentPart::Text {
                    text: wrap_project_instructions(text),
                }];
                route_user_parts(&mut out, &mut deferred_user, pending_results, parts);
            }
            HistoryItem::User { content } => {
                route_user_parts(
                    &mut out,
                    &mut deferred_user,
                    pending_results,
                    content.clone(),
                );
            }
            HistoryItem::CompactedSummary { text, tag, .. } => {
                let parts = vec![UserContentPart::Text {
                    text: wrap_compacted_summary(text, tag),
                }];
                route_user_parts(&mut out, &mut deferred_user, pending_results, parts);
            }
            HistoryItem::RuntimeNotice { text } => {
                let wrapped = wrap_runtime_notice(text);
                if let Some(HistoryItem::ToolResult { suffix_notices, .. }) = out.last_mut() {
                    suffix_notices.push(wrapped);
                } else if pending_results > 0 {
                    pending_notices.push(text.clone());
                } else {
                    push_user_content(&mut out, vec![UserContentPart::Text { text: wrapped }]);
                }
            }
            HistoryItem::Assistant {
                content,
                provider_items,
                tool_calls,
            } => {
                flush_pending_before_assistant(&mut out, &mut deferred_user, &mut pending_notices);
                pending_results = tool_calls.len();
                out.push(HistoryItem::Assistant {
                    content: content.clone(),
                    provider_items: provider_items.clone(),
                    tool_calls: tool_calls.clone(),
                });
            }
            HistoryItem::ToolResult {
                call_id,
                content,
                suffix_notices,
            } => {
                let mut wrapped =
                    Vec::with_capacity(pending_notices.len().saturating_add(suffix_notices.len()));
                for notice in pending_notices.drain(..) {
                    wrapped.push(wrap_runtime_notice(&notice));
                }
                for notice in suffix_notices {
                    wrapped.push(wrap_runtime_notice(notice));
                }
                pending_results = pending_results.saturating_sub(1);
                out.push(HistoryItem::ToolResult {
                    call_id: call_id.clone(),
                    content: content.clone(),
                    suffix_notices: wrapped,
                });
                if pending_results == 0 && !deferred_user.is_empty() {
                    push_user_content(&mut out, std::mem::take(&mut deferred_user));
                }
            }
        }
    }

    if !pending_notices.is_empty() {
        let parts: Vec<UserContentPart> = pending_notices
            .drain(..)
            .map(|text| UserContentPart::Text {
                text: wrap_runtime_notice(&text),
            })
            .collect();
        push_user_content(&mut out, parts);
    }
    if !deferred_user.is_empty() {
        push_user_content(&mut out, deferred_user);
    }
    Ok(out)
}

/// Builds a typed inline base64 data URL for one user image blob.
///
/// The media type comes from the validated [`ImageRef`] (PNG, JPEG, or WebP) and bytes come
/// only from [`BlobReader`]; remote URLs and file ids are never produced.
///
/// # Errors
///
/// Returns [`ProviderErrorKind::InvalidRequest`] with the typed `IMAGE_*` code when the blob
/// is missing or fails verification.
pub(crate) fn image_data_url(
    image: &ImageRef,
    blobs: &dyn BlobReader,
) -> Result<String, ProviderError> {
    let bytes = blobs
        .read_blob(&image.sha256)
        .map_err(|error| image_error_to_provider(&error))?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    Ok(format!(
        "data:{};base64,{encoded}",
        image.media_type.mime_type()
    ))
}

/// Renders a tool result's wire text: the already-truncated/footered content followed by
/// already-wrapped `<harutal-runtime>` suffixes, each on its own line.
pub(crate) fn tool_result_text(content: &str, suffix_notices: &[String]) -> String {
    let mut text = content.to_owned();
    for notice in suffix_notices {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(notice);
    }
    text
}

/// Serializes the system prompt and prepared history into Chat Completions `messages[]`.
///
/// `history` must come from [`prepare_history`]. The returned array starts with the system
/// message, coalesces nothing further, reconstructs `tool_calls` from committed
/// [`OuterRunCodeCall`]s, replays Chat provider-item fields (such as `reasoning_content`) in
/// order, and renders images as typed base64 `image_url` parts.
///
/// # Errors
///
/// Returns a pre-HTTP [`ProviderErrorKind::CapabilityMismatch`] when the explicit
/// `reasoning_replay` requirement is `ReasoningContent`, `tool_mode == CodeMode`, and any
/// prior assistant turn is missing a non-empty `reasoning_content` provider item; when the
/// requirement is `ToolCallSignature`, the first tool call of each assistant turn in the
/// current turn (after the most recent user message) must carry opaque extra fields; or an
/// image data URL/blob error.
pub(crate) fn chat_messages(
    system: &str,
    history: &[HistoryItem],
    tool_mode: WireToolMode,
    reasoning_replay: ReasoningReplayRequirement,
    blobs: &dyn BlobReader,
) -> Result<Vec<Value>, ProviderError> {
    check_reasoning_replay(history, tool_mode, reasoning_replay)?;
    let mut messages = Vec::with_capacity(history.len().saturating_add(1));
    messages.push(json!({"role": "system", "content": system}));
    for item in history {
        match item {
            HistoryItem::User { content } => {
                messages.push(chat_user_message(content, blobs)?);
            }
            HistoryItem::ProjectInstructions { text } => {
                let parts = [UserContentPart::Text {
                    text: wrap_project_instructions(text),
                }];
                messages.push(chat_user_message(&parts, blobs)?);
            }
            HistoryItem::CompactedSummary { text, tag, .. } => {
                let parts = [UserContentPart::Text {
                    text: wrap_compacted_summary(text, tag),
                }];
                messages.push(chat_user_message(&parts, blobs)?);
            }
            HistoryItem::RuntimeNotice { text } => {
                let parts = [UserContentPart::Text {
                    text: wrap_runtime_notice(text),
                }];
                messages.push(chat_user_message(&parts, blobs)?);
            }
            HistoryItem::Assistant {
                content,
                provider_items,
                tool_calls,
            } => {
                messages.push(chat_assistant_message(content, provider_items, tool_calls)?);
            }
            HistoryItem::ToolResult {
                call_id,
                content,
                suffix_notices,
            } => {
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id.as_ref(),
                    "content": tool_result_text(content, suffix_notices),
                }));
            }
        }
    }
    Ok(messages)
}

/// Serializes prepared history into Responses `input[]` items.
///
/// `history` must come from [`prepare_history`]. User content uses `input_text`/`input_image`
/// parts with typed base64 data URLs. Assistant items replay non-tool-call provider items
/// verbatim in order; a stored assistant `message` provider item suppresses synthesizing an
/// assistant message from canonical text, and `function_call` items are reconstructed from
/// committed [`OuterRunCodeCall`]s. Tool results become `function_call_output` items.
///
/// # Errors
///
/// Returns a [`ProviderError`] when an image blob cannot be read or run-code arguments cannot
/// be serialized.
pub(crate) fn responses_input_items(
    history: &[HistoryItem],
    blobs: &dyn BlobReader,
) -> Result<Vec<Value>, ProviderError> {
    let mut items = Vec::new();
    for item in history {
        match item {
            HistoryItem::User { content } => {
                items.push(responses_user_message(content, blobs)?);
            }
            HistoryItem::ProjectInstructions { text } => {
                let parts = [UserContentPart::Text {
                    text: wrap_project_instructions(text),
                }];
                items.push(responses_user_message(&parts, blobs)?);
            }
            HistoryItem::CompactedSummary { text, tag, .. } => {
                let parts = [UserContentPart::Text {
                    text: wrap_compacted_summary(text, tag),
                }];
                items.push(responses_user_message(&parts, blobs)?);
            }
            HistoryItem::RuntimeNotice { text } => {
                let parts = [UserContentPart::Text {
                    text: wrap_runtime_notice(text),
                }];
                items.push(responses_user_message(&parts, blobs)?);
            }
            HistoryItem::Assistant {
                content,
                provider_items,
                tool_calls,
            } => {
                let mut has_message_item = false;
                let mut message_metadata: Option<Map<String, Value>> = None;
                for provider_item in provider_items {
                    let payload = provider_item.payload.as_value();
                    let item_type = payload.get("type").and_then(Value::as_str);
                    if matches!(
                        item_type,
                        Some("function_call" | "function_call_output" | TOOL_CALL_EXTRAS_TYPE)
                    ) {
                        continue;
                    }
                    let Value::Object(fields) = payload else {
                        continue;
                    };
                    if item_type == Some("message")
                        && fields.get("role").and_then(Value::as_str) == Some("assistant")
                    {
                        let has_content = match fields.get("content") {
                            Some(Value::Array(parts)) => !parts.is_empty(),
                            Some(Value::String(text)) => !text.is_empty(),
                            _ => false,
                        };
                        if has_content {
                            has_message_item = true;
                            items.push(payload.clone());
                        } else {
                            message_metadata = Some(fields.clone());
                        }
                        continue;
                    }
                    items.push(payload.clone());
                }
                let text = assistant_text(content);
                if !has_message_item && !text.is_empty() {
                    let mut message = message_metadata.unwrap_or_default();
                    message.insert("type".to_owned(), Value::String("message".to_owned()));
                    message.insert("role".to_owned(), Value::String("assistant".to_owned()));
                    message.insert(
                        "content".to_owned(),
                        json!([{"type": "output_text", "text": text}]),
                    );
                    items.push(Value::Object(message));
                }
                for call in tool_calls {
                    let mut item = Map::new();
                    item.insert("type".to_owned(), Value::String("function_call".to_owned()));
                    item.insert(
                        "call_id".to_owned(),
                        Value::String(call.call_id.to_string()),
                    );
                    item.insert("name".to_owned(), Value::String("run_code".to_owned()));
                    item.insert(
                        "arguments".to_owned(),
                        Value::String(run_code_arguments(&call.args)?),
                    );
                    if let Some(fields) = tool_call_extras(provider_items, call.call_id.as_ref()) {
                        for (key, value) in fields {
                            if RESPONSES_RESERVED_FUNCTION_CALL_KEYS.contains(&key.as_str()) {
                                continue;
                            }
                            item.insert(key.clone(), value.clone());
                        }
                    }
                    items.push(Value::Object(item));
                }
            }
            HistoryItem::ToolResult {
                call_id,
                content,
                suffix_notices,
            } => {
                items.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id.as_ref(),
                    "output": tool_result_text(content, suffix_notices),
                }));
            }
        }
    }
    Ok(items)
}

/// Returns the shared `run_code` function parameter JSON Schema.
pub(crate) fn run_code_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "code": {"type": "string", "description": "Python 3 source code."},
            "timeout_ms": {"type": "integer", "minimum": 1},
        },
        "required": ["code"],
        "additionalProperties": false,
    })
}

/// Returns the Chat Completions `run_code` tool definition (`tools[].function`).
pub(crate) fn chat_run_code_tool() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "run_code",
            "description": RUN_CODE_DESCRIPTION,
            "parameters": run_code_parameters(),
        },
    })
}

/// Returns the Responses flat `run_code` tool definition.
pub(crate) fn responses_run_code_tool() -> Value {
    json!({
        "type": "function",
        "name": "run_code",
        "description": RUN_CODE_DESCRIPTION,
        "parameters": run_code_parameters(),
    })
}

/// Returns the Chat `tools[]` array for the requested wire tool mode.
pub(crate) fn chat_tools(tool_mode: WireToolMode) -> Option<Vec<Value>> {
    match tool_mode {
        WireToolMode::CodeMode => Some(vec![chat_run_code_tool()]),
        WireToolMode::None => None,
    }
}

/// Returns the Responses `tools[]` array for the requested wire tool mode.
pub(crate) fn responses_tools(tool_mode: WireToolMode) -> Option<Vec<Value>> {
    match tool_mode {
        WireToolMode::CodeMode => Some(vec![responses_run_code_tool()]),
        WireToolMode::None => None,
    }
}

fn validate_images(
    history: &[HistoryItem],
    image_input: bool,
    blobs: &dyn BlobReader,
) -> Result<(), ProviderError> {
    let mut checked: HashSet<Sha256Digest> = HashSet::new();
    for item in history {
        let HistoryItem::User { content } = item else {
            continue;
        };
        for part in content {
            let UserContentPart::Image(image) = part else {
                continue;
            };
            if !image_input {
                return Err(ProviderError::new(
                    ProviderErrorKind::CapabilityMismatch,
                    "CAPABILITY_UNSUPPORTED: the selected model does not accept image input; enable image_input or compact away the images",
                ));
            }
            if checked.insert(image.sha256) {
                blobs
                    .read_blob(&image.sha256)
                    .map_err(|error| image_error_to_provider(&error))?;
            }
        }
    }
    Ok(())
}

fn image_error_to_provider(error: &ImageError) -> ProviderError {
    let code = error.code();
    ProviderError::new(
        ProviderErrorKind::InvalidRequest,
        format!("{code}: {error}"),
    )
}

fn wrap_project_instructions(text: &str) -> String {
    format!("<project-instructions>\n{text}\n</project-instructions>")
}

fn wrap_compacted_summary(text: &str, tag: &str) -> String {
    format!("<compacted-summary>\n{text}\n</compacted-summary>\n{tag}")
}

fn wrap_runtime_notice(text: &str) -> String {
    format!("<harutal-runtime>\n{text}\n</harutal-runtime>")
}

fn route_user_parts(
    out: &mut Vec<HistoryItem>,
    deferred: &mut Vec<UserContentPart>,
    pending_results: usize,
    parts: Vec<UserContentPart>,
) {
    if parts.is_empty() {
        return;
    }
    if pending_results == 0 {
        push_user_content(out, parts);
    } else {
        deferred.extend(parts);
    }
}

fn flush_pending_before_assistant(
    out: &mut Vec<HistoryItem>,
    deferred: &mut Vec<UserContentPart>,
    pending_notices: &mut Vec<String>,
) {
    if !pending_notices.is_empty() {
        let parts: Vec<UserContentPart> = pending_notices
            .drain(..)
            .map(|text| UserContentPart::Text {
                text: wrap_runtime_notice(&text),
            })
            .collect();
        push_user_content(out, parts);
    }
    if !deferred.is_empty() {
        push_user_content(out, std::mem::take(deferred));
    }
}

fn push_user_content(out: &mut Vec<HistoryItem>, parts: Vec<UserContentPart>) {
    if parts.is_empty() {
        return;
    }
    if let Some(HistoryItem::User { content }) = out.last_mut() {
        content.extend(parts);
    } else {
        out.push(HistoryItem::User { content: parts });
    }
}

fn joined_text(content: &[UserContentPart]) -> String {
    let mut out = String::new();
    for part in content {
        if let UserContentPart::Text { text } = part
            && !text.is_empty()
        {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(text);
        }
    }
    out
}

fn assistant_text(content: &[AssistantPart]) -> String {
    let mut out = String::new();
    for part in content {
        if let AssistantPart::Text { text } = part {
            out.push_str(text);
        }
    }
    out
}

fn chat_user_message(
    content: &[UserContentPart],
    blobs: &dyn BlobReader,
) -> Result<Value, ProviderError> {
    let has_image = content
        .iter()
        .any(|part| matches!(part, UserContentPart::Image(_)));
    if !has_image {
        return Ok(json!({
            "role": "user",
            "content": joined_text(content),
        }));
    }
    let mut parts = Vec::with_capacity(content.len());
    for part in content {
        match part {
            UserContentPart::Text { text } => {
                if !text.is_empty() {
                    parts.push(json!({"type": "text", "text": text}));
                }
            }
            UserContentPart::Image(image) => {
                let url = image_data_url(image, blobs)?;
                parts.push(json!({
                    "type": "image_url",
                    "image_url": {"url": url},
                }));
            }
        }
    }
    Ok(json!({"role": "user", "content": parts}))
}

fn responses_user_message(
    content: &[UserContentPart],
    blobs: &dyn BlobReader,
) -> Result<Value, ProviderError> {
    let has_image = content
        .iter()
        .any(|part| matches!(part, UserContentPart::Image(_)));
    let parts = if has_image {
        let mut parts = Vec::with_capacity(content.len());
        for part in content {
            match part {
                UserContentPart::Text { text } => {
                    if !text.is_empty() {
                        parts.push(json!({"type": "input_text", "text": text}));
                    }
                }
                UserContentPart::Image(image) => {
                    let url = image_data_url(image, blobs)?;
                    parts.push(json!({"type": "input_image", "image_url": url}));
                }
            }
        }
        parts
    } else {
        vec![json!({"type": "input_text", "text": joined_text(content)})]
    };
    Ok(json!({
        "type": "message",
        "role": "user",
        "content": parts,
    }))
}

fn chat_assistant_message(
    content: &[AssistantPart],
    provider_items: &[ProviderItem],
    tool_calls: &[OuterRunCodeCall],
) -> Result<Value, ProviderError> {
    let mut message = Map::new();
    message.insert("role".to_owned(), Value::String("assistant".to_owned()));
    message.insert("content".to_owned(), Value::String(assistant_text(content)));
    for provider_item in provider_items {
        let payload = provider_item.payload.as_value();
        if payload.get("type").and_then(Value::as_str) == Some(TOOL_CALL_EXTRAS_TYPE) {
            continue;
        }
        let Value::Object(fields) = payload else {
            continue;
        };
        for (key, value) in fields {
            if CHAT_RESERVED_MESSAGE_KEYS.contains(&key.as_str()) {
                continue;
            }
            message.insert(key.clone(), value.clone());
        }
    }
    if !tool_calls.is_empty() {
        let mut calls = Vec::with_capacity(tool_calls.len());
        for call in tool_calls {
            let mut entry = Map::new();
            entry.insert("id".to_owned(), Value::String(call.call_id.to_string()));
            entry.insert("type".to_owned(), Value::String("function".to_owned()));
            entry.insert(
                "function".to_owned(),
                json!({
                    "name": "run_code",
                    "arguments": run_code_arguments(&call.args)?,
                }),
            );
            if let Some(fields) = tool_call_extras(provider_items, call.call_id.as_ref()) {
                for (key, value) in fields {
                    if CHAT_RESERVED_TOOL_CALL_KEYS.contains(&key.as_str()) {
                        continue;
                    }
                    entry.insert(key.clone(), value.clone());
                }
            }
            calls.push(Value::Object(entry));
        }
        message.insert("tool_calls".to_owned(), Value::Array(calls));
    }
    Ok(Value::Object(message))
}

fn run_code_arguments(args: &RunCodeArgs) -> Result<String, ProviderError> {
    serde_json::to_string(args).map_err(|error| {
        ProviderError::new(
            ProviderErrorKind::Parse,
            format!("failed to serialize run_code arguments: {error}"),
        )
    })
}

fn check_reasoning_replay(
    history: &[HistoryItem],
    tool_mode: WireToolMode,
    reasoning_replay: ReasoningReplayRequirement,
) -> Result<(), ProviderError> {
    if reasoning_replay == ReasoningReplayRequirement::None || tool_mode != WireToolMode::CodeMode {
        return Ok(());
    }
    match reasoning_replay {
        ReasoningReplayRequirement::None => Ok(()),
        ReasoningReplayRequirement::ReasoningContent => {
            for item in history {
                let HistoryItem::Assistant { provider_items, .. } = item else {
                    continue;
                };
                let has_reasoning = provider_items.iter().any(|provider_item| {
                    provider_item
                        .payload
                        .as_value()
                        .get("reasoning_content")
                        .and_then(Value::as_str)
                        .is_some_and(|text| !text.is_empty())
                });
                if !has_reasoning {
                    return Err(ProviderError::new(
                        ProviderErrorKind::CapabilityMismatch,
                        "this route requires reasoning_content replay for every prior assistant turn; compact earlier history or start a new session",
                    ));
                }
            }
            Ok(())
        }
        ReasoningReplayRequirement::ToolCallSignature => {
            let current_turn_start = history
                .iter()
                .rposition(|item| matches!(item, HistoryItem::User { .. }))
                .map_or(0, |index| index + 1);
            for item in &history[current_turn_start..] {
                let HistoryItem::Assistant {
                    provider_items,
                    tool_calls,
                    ..
                } = item
                else {
                    continue;
                };
                let Some(first) = tool_calls.first() else {
                    continue;
                };
                if tool_call_extras(provider_items, first.call_id.as_ref()).is_none() {
                    return Err(ProviderError::new(
                        ProviderErrorKind::CapabilityMismatch,
                        "this route requires tool_call_signature replay on the first tool call of each current-turn step; compact earlier history or start a new session",
                    ));
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests;
