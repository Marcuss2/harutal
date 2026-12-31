//! Behavioral gap coverage for M4 suites C and E over the real session actor, durable log,
//! Monty runtime, and strict loopback provider: Stop with multiple `run_code` calls in one
//! response, child crash after a tool result, 64 KiB footer truncation, `parallel_tool_calls`
//! and multiple calls on both protocols, and native summary/runtime wire roles.

#[expect(
    dead_code,
    reason = "shared Wave 0 harness exposes helpers used by later behavioral suites"
)]
mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{CrashEventSink, CrashWindow, HarnessEnvironment, HarnessOptions, HarnessResult};
use harutal_agent::compaction::validate::dropped_tool_result_placeholder;
use harutal_agent::protocol::{
    AgentError, SessionCommand, SessionCommandHandler as _, SessionStatus, UiEvent,
    UserImageAttachment,
};
use harutal_agent::{
    EventSink, ProgramClockPause, SessionActor, SessionActorConfig, SessionResetSink,
};
use harutal_config::credentials::CredentialRef;
use harutal_config::schema::{ConfigV1, ModelConfig, ProviderConfig, ResponseState};
use harutal_config::xdg::XdgRoots;
use harutal_core::SecretString;
use harutal_core::error::{DiagnosticWarning, SessionDiagnostic, ToolError};
use harutal_core::events::{
    CompactionStatus, EventEnvelope, PruneAction, ReminderTier, ResetReason, SessionEvent,
    ToolCallPayload, ToolOutcome, ToolResultPayload, TurnEndReason,
};
use harutal_core::ids::{
    ApiProtocol, BaseUrl, BlockId, BlockRange, CallId, ModelId, ProviderId, Seq, SessionId,
};
use harutal_core::llm::{ModelCapabilities, ProviderError};
use harutal_core::traits::{CancelToken, CodeRuntime, LlmClient};
use harutal_llm::test_support::{CapturedRequest, MockResponse};
use harutal_llm::{HttpLlmClient, ProviderResolver};
use harutal_runtime::{MontyRuntime, MontyRuntimeConfig};
use harutal_store::fs::SessionDir;
use harutal_store::jsonl::JsonlLog;
use serde_json::{Value, json};

const CHAT_PATH: &str = "/v1/chat/completions";
const RESPONSES_PATH: &str = "/v1/responses";
const SOFT_INPUT: u64 = 400_000;
const REMINDER_NEEDLE: &str = "Context usage is 400000 of 1000000 context tokens";

const E3_DROP_PROGRAM: &str = r#"res = await tools.context.compact(ranges=[{"from": "block 0", "to": "block 0", "drop_tool_results": True}])
return res"#;

const E4_SUMMARY_PROGRAM: &str = r#"res = await tools.context.compact(ranges=[{"from": "block 0", "to": "block 1", "remove_block": True, "summary": "E4-SUMMARY-TEXT"}])
return res"#;

#[derive(Debug, Clone)]
struct BlockRow {
    block_id: BlockId,
    event_seq: Seq,
    first_seq: Seq,
    last_seq: Seq,
    tool_results: u32,
}

fn sse_frame(event: &str, data: &Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

fn responses_completed(response_id: &str, input_tokens: u64) -> String {
    sse_frame(
        "response.completed",
        &json!({
            "type": "response.completed",
            "response": {
                "id": response_id,
                "status": "completed",
                "usage": {
                    "input_tokens": input_tokens,
                    "output_tokens": 20,
                    "total_tokens": input_tokens + 20,
                },
            },
        }),
    )
}

fn responses_final_text(response_id: &str, text: &str, input_tokens: u64) -> String {
    let mut sse = String::new();
    sse.push_str(&sse_frame(
        "response.output_text.delta",
        &json!({
            "type": "response.output_text.delta",
            "item_id": "msg_final",
            "output_index": 0,
            "delta": text,
        }),
    ));
    sse.push_str(&sse_frame(
        "response.output_item.done",
        &json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "msg_final",
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": text}],
            },
        }),
    ));
    sse.push_str(&responses_completed(response_id, input_tokens));
    sse
}

fn responses_tool_calls(
    response_id: &str,
    calls: &[(&str, &str, &str)],
    input_tokens: u64,
) -> String {
    let mut sse = String::new();
    for (index, (call_id, item_id, code)) in calls.iter().enumerate() {
        let arguments = serde_json::to_string(&json!({"code": code})).unwrap_or_default();
        sse.push_str(&sse_frame(
            "response.output_item.done",
            &json!({
                "type": "response.output_item.done",
                "output_index": index,
                "item": {
                    "id": item_id,
                    "type": "function_call",
                    "call_id": call_id,
                    "name": "run_code",
                    "arguments": arguments,
                },
            }),
        ));
    }
    sse.push_str(&responses_completed(response_id, input_tokens));
    sse
}

fn responses_tool_call_with_reasoning(
    response_id: &str,
    call_id: &str,
    item_id: &str,
    code: &str,
    input_tokens: u64,
    reasoning_id: &str,
    reasoning_marker: &str,
) -> String {
    let arguments = serde_json::to_string(&json!({"code": code})).unwrap_or_default();
    let mut sse = String::new();
    sse.push_str(&sse_frame(
        "response.output_item.done",
        &json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": reasoning_id,
                "type": "reasoning",
                "summary": [{"type": "summary_text", "text": reasoning_marker}],
            },
        }),
    ));
    sse.push_str(&sse_frame(
        "response.output_item.done",
        &json!({
            "type": "response.output_item.done",
            "output_index": 1,
            "item": {
                "id": item_id,
                "type": "function_call",
                "call_id": call_id,
                "name": "run_code",
                "arguments": arguments,
            },
        }),
    ));
    sse.push_str(&responses_completed(response_id, input_tokens));
    sse
}

fn responses_slow_stream(text: &str) -> String {
    let mut sse = String::new();
    sse.push_str(&sse_frame(
        "response.output_text.delta",
        &json!({
            "type": "response.output_text.delta",
            "item_id": "msg_slow",
            "output_index": 0,
            "delta": text,
        }),
    ));
    sse.push_str(&sse_frame(
        "response.output_item.done",
        &json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "msg_slow",
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": text}],
            },
        }),
    ));
    sse.push_str(&responses_completed("resp_e4_slow", 1_000));
    sse
}

fn chat_usage_chunk(input_tokens: u64) -> String {
    let chunk = json!({
        "id": "chatcmpl-missing-ce",
        "object": "chat.completion.chunk",
        "choices": [],
        "usage": {
            "prompt_tokens": input_tokens,
            "completion_tokens": 20,
            "total_tokens": input_tokens + 20,
        },
    });
    format!("data: {chunk}\n\n")
}

fn chat_final_text(text: &str, input_tokens: u64) -> String {
    let mut sse = String::new();
    sse.push_str(&format!(
        "data: {}\n\n",
        json!({
            "id": "chatcmpl-missing-ce",
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": null}],
        }),
    ));
    sse.push_str(&format!(
        "data: {}\n\n",
        json!({
            "id": "chatcmpl-missing-ce",
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        }),
    ));
    sse.push_str(&chat_usage_chunk(input_tokens));
    sse.push_str("data: [DONE]\n\n");
    sse
}

fn chat_tool_calls(calls: &[(&str, &str)], input_tokens: u64) -> String {
    let mut sse = String::new();
    for (index, (call_id, code)) in calls.iter().enumerate() {
        let arguments = serde_json::to_string(&json!({"code": code})).unwrap_or_default();
        let delta = if index == 0 {
            json!({"role": "assistant", "tool_calls": [{"index": 0, "id": call_id, "type": "function", "function": {"name": "run_code", "arguments": arguments}}]})
        } else {
            json!({"tool_calls": [{"index": index, "id": call_id, "type": "function", "function": {"name": "run_code", "arguments": arguments}}]})
        };
        sse.push_str(&format!(
            "data: {}\n\n",
            json!({
                "id": "chatcmpl-missing-ce",
                "object": "chat.completion.chunk",
                "choices": [{"index": 0, "delta": delta, "finish_reason": null}],
            }),
        ));
    }
    sse.push_str(&format!(
        "data: {}\n\n",
        json!({
            "id": "chatcmpl-missing-ce",
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
        }),
    ));
    sse.push_str(&chat_usage_chunk(input_tokens));
    sse.push_str("data: [DONE]\n\n");
    sse
}

fn chat_slow_stream(text: &str) -> String {
    let mut sse = String::new();
    sse.push_str(&format!(
        "data: {}\n\n",
        json!({
            "id": "chatcmpl-slow",
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": null}],
        }),
    ));
    sse.push_str(&format!(
        "data: {}\n\n",
        json!({
            "id": "chatcmpl-slow",
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        }),
    ));
    sse.push_str(&chat_usage_chunk(1_000));
    sse.push_str("data: [DONE]\n\n");
    sse
}

fn png_bytes(width: u32, height: u32, tag: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    bytes.extend_from_slice(&13u32.to_be_bytes());
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
    bytes.extend_from_slice(&[0, 0, 0, 0]);
    bytes.extend_from_slice(b"IDAT-PAYLOAD");
    bytes.extend_from_slice(tag.as_bytes());
    bytes
}

fn image_attachment(name: &str, bytes: Vec<u8>) -> UserImageAttachment {
    UserImageAttachment {
        name: Some(name.to_owned()),
        bytes,
    }
}

fn protocol_path(protocol: ApiProtocol) -> &'static str {
    match protocol {
        ApiProtocol::ChatCompletions => CHAT_PATH,
        ApiProtocol::Responses => RESPONSES_PATH,
    }
}

fn protocol_options(protocol: ApiProtocol) -> HarnessOptions {
    HarnessOptions {
        protocol,
        ..HarnessOptions::default()
    }
}

fn block_rows(events: &[EventEnvelope]) -> Vec<BlockRow> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::BlockCompleted {
                block_id,
                first_seq,
                last_seq,
                tool_results,
                ..
            } => Some(BlockRow {
                block_id: *block_id,
                event_seq: env.seq,
                first_seq: *first_seq,
                last_seq: *last_seq,
                tool_results: *tool_results,
            }),
            _ => None,
        })
        .collect()
}

fn outer_tool_calls(events: &[EventEnvelope]) -> Vec<(CallId, Seq)> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::ToolCall {
                call_id,
                payload: ToolCallPayload::RunCode(_),
                ..
            } => Some((call_id.clone(), env.seq)),
            _ => None,
        })
        .collect()
}

fn outer_tool_results(events: &[EventEnvelope]) -> Vec<(CallId, Seq, ToolOutcome)> {
    let outer: BTreeSet<CallId> = outer_tool_calls(events)
        .into_iter()
        .map(|(call_id, _)| call_id)
        .collect();
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::ToolResult {
                call_id, outcome, ..
            } if outer.contains(call_id) => Some((call_id.clone(), env.seq, outcome.clone())),
            _ => None,
        })
        .collect()
}

fn turn_end_reasons(events: &[EventEnvelope]) -> Vec<TurnEndReason> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::TurnEnd { reason, .. } => Some(*reason),
            _ => None,
        })
        .collect()
}

fn runtime_resets(events: &[EventEnvelope]) -> Vec<ResetReason> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::RuntimeReset { reason } => Some(*reason),
            _ => None,
        })
        .collect()
}

fn reminder_tiers(events: &[EventEnvelope]) -> Vec<(ReminderTier, u64)> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionReminder {
                tier, input_tokens, ..
            } => Some((*tier, *input_tokens)),
            _ => None,
        })
        .collect()
}

fn log_has_provider_marker(events: &[EventEnvelope], marker: &str) -> bool {
    events.iter().any(|env| match &env.event {
        SessionEvent::AssistantMessage { provider_items, .. } => provider_items
            .iter()
            .any(|item| item.payload.as_value().to_string().contains(marker)),
        _ => false,
    })
}

fn summary_rows(events: &[EventEnvelope]) -> Vec<(BlockRange, String)> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionSummary {
                block_range, text, ..
            } => Some((*block_range, text.clone())),
            _ => None,
        })
        .collect()
}

fn responses_input(body: &Value) -> HarnessResult<&[Value]> {
    body.get("input")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| io::Error::other("responses input array").into())
}

fn chat_messages(body: &Value) -> HarnessResult<&[Value]> {
    body.get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| io::Error::other("chat messages array").into())
}

fn function_calls(body: &Value) -> HarnessResult<Vec<String>> {
    let mut ids = Vec::new();
    for item in responses_input(body)? {
        if item.get("type").and_then(Value::as_str) == Some("function_call") {
            let call_id = item
                .get("call_id")
                .and_then(Value::as_str)
                .ok_or_else(|| io::Error::other("function_call call_id"))?;
            ids.push(call_id.to_owned());
        }
    }
    Ok(ids)
}

fn function_call_outputs(body: &Value) -> HarnessResult<Vec<(String, String)>> {
    let mut outputs = Vec::new();
    for item in responses_input(body)? {
        if item.get("type").and_then(Value::as_str) == Some("function_call_output") {
            let call_id = item
                .get("call_id")
                .and_then(Value::as_str)
                .ok_or_else(|| io::Error::other("function_call_output call_id"))?;
            let output = item
                .get("output")
                .and_then(Value::as_str)
                .ok_or_else(|| io::Error::other("function_call_output output"))?;
            outputs.push((call_id.to_owned(), output.to_owned()));
        }
    }
    Ok(outputs)
}

fn chat_tool_call_ids(body: &Value) -> HarnessResult<Vec<String>> {
    let mut ids = Vec::new();
    for message in chat_messages(body)? {
        if message.get("role").and_then(Value::as_str) == Some("assistant") {
            for call in message
                .get("tool_calls")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let call_id = call
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| io::Error::other("chat tool call id"))?;
                ids.push(call_id.to_owned());
            }
        }
    }
    Ok(ids)
}

fn chat_tool_outputs(body: &Value) -> HarnessResult<Vec<(String, String)>> {
    let mut outputs = Vec::new();
    for message in chat_messages(body)? {
        if message.get("role").and_then(Value::as_str) == Some("tool") {
            let call_id = message
                .get("tool_call_id")
                .and_then(Value::as_str)
                .ok_or_else(|| io::Error::other("chat tool_call_id"))?;
            let content = message
                .get("content")
                .and_then(Value::as_str)
                .ok_or_else(|| io::Error::other("chat tool content"))?;
            outputs.push((call_id.to_owned(), content.to_owned()));
        }
    }
    Ok(outputs)
}

fn assert_no_custom_roles(body: &Value) -> HarnessResult<()> {
    fn bad_role(value: &Value) -> Option<String> {
        match value {
            Value::Object(fields) => {
                if let Some(role) = fields.get("role").and_then(Value::as_str)
                    && !matches!(role, "system" | "user" | "assistant" | "tool")
                {
                    return Some(role.to_owned());
                }
                fields.values().find_map(bad_role)
            }
            Value::Array(items) => items.iter().find_map(bad_role),
            _ => None,
        }
    }
    if let Some(role) = bad_role(body) {
        return Err(io::Error::other(format!("non-native wire role {role}")).into());
    }
    Ok(())
}

fn assert_turn_complete(events: &[UiEvent], label: &str) {
    assert!(
        events.iter().any(|event| matches!(
            event,
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::TurnEnd {
                    reason: TurnEndReason::Complete,
                    ..
                },
                ..
            })
        )),
        "{label} completes"
    );
}

struct DirectHarness {
    environment: HarnessEnvironment,
    actor: SessionActor,
}

impl DirectHarness {
    fn new(environment: HarnessEnvironment) -> HarnessResult<Self> {
        let actor = SessionActor::new(environment.actor_config())?;
        Ok(Self { environment, actor })
    }

    async fn send_message(&mut self, text: &str) -> Result<Vec<UiEvent>, AgentError> {
        self.actor
            .handle(SessionCommand::SendMessage {
                text: text.to_owned(),
                images: Vec::new(),
            })
            .await
    }

    async fn stop(&mut self) -> Result<Vec<UiEvent>, AgentError> {
        self.actor.handle(SessionCommand::Stop).await
    }

    fn events(&self) -> HarnessResult<Vec<EventEnvelope>> {
        Ok(JsonlLog::for_session(&self.environment.session_dir)
            .read_valid_prefix()?
            .events)
    }

    fn request_json(&self) -> HarnessResult<Vec<Value>> {
        Ok(self
            .environment
            .server()
            .captured_requests()
            .iter()
            .map(CapturedRequest::json)
            .collect::<Result<Vec<_>, _>>()?)
    }

    async fn close(mut self) -> Result<(), AgentError> {
        self.actor.close().await?;
        self.environment.runtime.close().await;
        Ok(())
    }
}

struct ChildResolver;

impl ProviderResolver for ChildResolver {
    fn credential(&self, _provider: &ProviderId) -> Result<SecretString, ProviderError> {
        Ok(SecretString::from("offline-test-secret"))
    }

    fn capabilities(&self, _provider: &ProviderId, _model: &ModelId) -> ModelCapabilities {
        ModelCapabilities::conservative_fallback()
    }

    fn max_retries(&self, _provider: &ProviderId) -> u32 {
        0
    }

    fn timeout(&self, _provider: &ProviderId) -> Duration {
        Duration::from_secs(5)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c3_stop_command_settles_two_run_code_calls_and_orders_next_request() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        RESPONSES_PATH,
        MockResponse::sse(&responses_tool_calls(
            "resp_c3_1",
            &[
                ("call_c3_first", "fc_c3_first", r#"return "C3-FIRST-REAL""#),
                (
                    "call_c3_second",
                    "fc_c3_second",
                    r#"return await tools.shell.exec(command="sleep 30")"#,
                ),
            ],
            1_000,
        )),
    );
    environment.server().push(
        RESPONSES_PATH,
        MockResponse::sse(&responses_final_text("resp_c3_2", "C3 after stop.", 1_000)),
    );
    let mut harness = DirectHarness::new(environment)?;
    let prelude = harness.send_message("C3 run two programs").await?;
    assert!(
        prelude.iter().any(|event| matches!(
            event,
            UiEvent::StatusChanged(SessionStatus::AwaitingApproval)
        )),
        "second program suspends at approval"
    );
    let events_at_approval = harness.events()?;
    let results_at_approval = outer_tool_results(&events_at_approval);
    assert_eq!(
        results_at_approval.len(),
        1,
        "first call already has its real result"
    );
    let (first_call_id, _, first_outcome) = &results_at_approval[0];
    assert_eq!(first_call_id.as_ref(), "call_c3_first", "first call id");
    match first_outcome {
        ToolOutcome::Ok(ToolResultPayload::RunCode { text }) => {
            assert!(text.contains("C3-FIRST-REAL"), "first result is real");
        }
        other => panic!("expected first real result, got {other:?}"),
    }
    assert!(
        events_at_approval.iter().any(|env| matches!(
            &env.event,
            SessionEvent::ProgramStart { call_id, .. }
                if call_id.as_ref() == "call_c3_second"
        )),
        "second program started after the first result"
    );
    assert!(
        !events_at_approval.iter().any(|env| matches!(
            &env.event,
            SessionEvent::ToolResult { call_id, .. }
                if call_id.as_ref() == "call_c3_second"
        )),
        "second result is not durable before Stop"
    );
    let stop_events = harness.stop().await?;
    assert!(
        stop_events.iter().any(|event| matches!(
            event,
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::TurnEnd {
                    reason: TurnEndReason::Cancelled,
                    ..
                },
                ..
            })
        )),
        "SessionCommand::Stop settles the active turn cancelled"
    );
    let events = harness.events()?;
    let results = outer_tool_results(&events);
    assert_eq!(results.len(), 2, "two outer results with no duplicates");
    let (first_id, _, first) = &results[0];
    assert_eq!(first_id.as_ref(), "call_c3_first", "first result id");
    match first {
        ToolOutcome::Ok(ToolResultPayload::RunCode { text }) => {
            assert!(text.contains("C3-FIRST-REAL"), "first result stays real");
        }
        other => panic!("expected first real result, got {other:?}"),
    }
    let (second_id, _, second) = &results[1];
    assert_eq!(second_id.as_ref(), "call_c3_second", "second result id");
    match second {
        ToolOutcome::Err(ToolError::Cancelled) => {}
        other => panic!("expected cancelled second result, got {other:?}"),
    }
    let blocks = block_rows(&events);
    assert_eq!(blocks.len(), 1, "one block completed for the step");
    assert_eq!(blocks[0].block_id, BlockId::new(0), "block id is b0");
    assert_eq!(
        blocks[0].tool_results, 2,
        "both results belong to the single block"
    );
    assert_eq!(
        turn_end_reasons(&events),
        vec![TurnEndReason::Cancelled],
        "turn ends cancelled"
    );
    let next_events = harness.send_message("C3 after stop").await?;
    assert_turn_complete(&next_events, "C3 follow-up turn");
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 2, "two provider requests");
    let calls = function_calls(&bodies[1])?;
    assert_eq!(
        calls,
        vec!["call_c3_first".to_owned(), "call_c3_second".to_owned()],
        "assistant calls ordered"
    );
    let outputs = function_call_outputs(&bodies[1])?;
    assert_eq!(outputs.len(), 2, "two ordered outer results");
    assert_eq!(outputs[0].0, "call_c3_first", "first output first");
    assert_eq!(outputs[1].0, "call_c3_second", "second output second");
    assert!(
        outputs[0].1.contains("C3-FIRST-REAL"),
        "first real result replayed"
    );
    assert!(
        outputs[1].1.contains("CANCELLED"),
        "second cancelled result replayed"
    );
    assert!(
        outputs[1].1.contains("[block 0]"),
        "footer on last outer result"
    );
    let input = responses_input(&bodies[1])?;
    let first_call_index = input
        .iter()
        .position(|item| item.get("type").and_then(Value::as_str) == Some("function_call"))
        .ok_or_else(|| io::Error::other("first function call"))?;
    let last_output_index = input
        .iter()
        .rposition(|item| item.get("type").and_then(Value::as_str) == Some("function_call_output"))
        .ok_or_else(|| io::Error::other("last function output"))?;
    assert!(
        !input[first_call_index..=last_output_index]
            .iter()
            .any(|item| item.get("role").and_then(Value::as_str) == Some("user")),
        "no user message between assistant calls and results"
    );
    assert_no_custom_roles(&bodies[1])?;
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c5b_child_crash_after_tool_result_recovers_block_turn_and_drops_opaque_items()
-> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let temp_root = environment
        .workspace
        .parent()
        .ok_or_else(|| io::Error::other("workspace parent"))?
        .to_path_buf();
    environment.server().push(
        RESPONSES_PATH,
        MockResponse::sse(&responses_tool_call_with_reasoning(
            "resp_c5b_crash",
            "call_c5b",
            "fc_c5b",
            r#"state = "C5B"; return "C5B-REAL-RESULT""#,
            1_000,
            "rs_c5b",
            "RS_C5B_OPAQUE",
        )),
    );
    environment.server().push(
        RESPONSES_PATH,
        MockResponse::sse(&responses_final_text(
            "resp_c5b_after",
            "C5B recovered follow-up.",
            1_000,
        )),
    );
    let exe = std::env::current_exe()?;
    let mut child = Command::new(exe)
        .arg("--exact")
        .arg("child_c5b_crash_worker")
        .arg("--nocapture")
        .env("HARUTAL_MISSING_CE_CHILD", "1")
        .env("HARUTAL_MISSING_CE_HOME", &temp_root)
        .env("HARUTAL_MISSING_CE_WORKSPACE", &environment.workspace)
        .env(
            "HARUTAL_MISSING_CE_SESSION_ID",
            environment.session_id.to_string(),
        )
        .env(
            "HARUTAL_MISSING_CE_BASE_URL",
            environment.server().base_url(),
        )
        .spawn()?;
    let log = JsonlLog::for_session(&environment.session_dir);
    let deadline = Instant::now() + Duration::from_secs(20);
    let reached_result = loop {
        if let Ok(prefix) = log.read_valid_prefix()
            && prefix.events.iter().any(|env| {
                matches!(
                    &env.event,
                    SessionEvent::ToolResult {
                        call_id,
                        outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { .. }),
                        ..
                    } if call_id.as_ref() == "call_c5b"
                )
            })
        {
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    if !reached_result {
        let _kill = child.kill();
        let _wait = child.wait();
        return Err(io::Error::other("child never reached the outer tool result barrier").into());
    }
    child.kill()?;
    let status = child.wait()?;
    assert!(!status.success(), "child was killed by a signal");
    let events_before = log.read_valid_prefix()?.events;
    assert!(
        matches!(
            events_before.last().map(|env| &env.event),
            Some(SessionEvent::ToolResult { .. })
        ),
        "outer tool result is durable before the crash window"
    );
    assert!(
        !events_before.iter().any(|env| matches!(
            env.event,
            SessionEvent::BlockCompleted { .. } | SessionEvent::TurnEnd { .. }
        )),
        "crash window leaves block and turn open"
    );
    let results_before = outer_tool_results(&events_before);
    assert_eq!(
        results_before.len(),
        1,
        "one durable outer result before recovery"
    );
    assert_eq!(results_before[0].0.as_ref(), "call_c5b", "outer call id");
    let ToolOutcome::Ok(ToolResultPayload::RunCode { text }) = &results_before[0].2 else {
        panic!("outer result is ok before recovery");
    };
    assert!(
        text.contains("C5B-REAL-RESULT"),
        "outer result text is durable"
    );
    assert!(
        log_has_provider_marker(&events_before, "RS_C5B_OPAQUE"),
        "opaque provider item is durable before recovery"
    );
    let assistant_seq = events_before
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::AssistantMessage { .. } => Some(env.seq),
            _ => None,
        })
        .ok_or_else(|| io::Error::other("assistant message seq"))?;
    let result_seq = results_before[0].1;
    let reopened = SessionActor::new(environment.actor_config())?;
    let events_after = log.read_valid_prefix()?.events;
    assert_eq!(
        events_after.len(),
        events_before.len() + 4,
        "recovery appends marker, block completion, turn end, and app restart reset"
    );
    for (index, (left, right)) in events_before.iter().zip(events_after.iter()).enumerate() {
        assert_eq!(left, right, "recovery preserves event {index}");
    }
    let appended: Vec<&SessionEvent> = events_after[events_before.len()..]
        .iter()
        .map(|env| &env.event)
        .collect();
    assert!(
        matches!(
            appended[0],
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::CrashRecoveredBlock { block_id }
            )) if *block_id == BlockId::new(0)
        ),
        "recovery marks block b0 crash recovered"
    );
    let SessionEvent::BlockCompleted {
        block_id,
        first_seq,
        last_seq,
        tool_results,
        ..
    } = appended[1]
    else {
        panic!("recovery completes the block");
    };
    assert_eq!(*block_id, BlockId::new(0), "recovered block id");
    assert_eq!(
        *first_seq, assistant_seq,
        "recovered block starts at assistant message"
    );
    assert_eq!(
        *last_seq, result_seq,
        "recovered block ends at the existing tool result"
    );
    assert_eq!(
        *tool_results, 1,
        "recovered block counts the existing result once"
    );
    assert!(
        matches!(
            appended[2],
            SessionEvent::TurnEnd {
                reason: TurnEndReason::Interrupted,
                ..
            }
        ),
        "recovery closes the open turn interrupted"
    );
    assert!(
        matches!(
            appended[3],
            SessionEvent::RuntimeReset {
                reason: ResetReason::AppRestart
            }
        ),
        "recovery records the app restart reset"
    );
    assert_eq!(
        outer_tool_results(&events_after).len(),
        1,
        "recovery does not duplicate the outer result"
    );
    assert_eq!(
        runtime_resets(&events_after),
        vec![ResetReason::AppRestart],
        "recovery appends exactly one app restart reset"
    );
    drop(reopened);
    let second = SessionActor::new(environment.actor_config())?;
    let events_reopened = log.read_valid_prefix()?.events;
    assert_eq!(
        events_reopened.len(),
        events_after.len(),
        "second open appends no duplicate recovery events"
    );
    let harness = environment.into_actor_harness(second);
    let follow_up = harness.send_message("after c5b crash", Vec::new()).await?;
    assert_turn_complete(&follow_up, "C5b follow-up turn");
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(
        turn_end_reasons(&events),
        vec![TurnEndReason::Interrupted, TurnEndReason::Complete],
        "interrupted then complete"
    );
    let bodies = harness.request_json()?;
    assert_eq!(
        bodies.len(),
        2,
        "child crash request plus post-recovery request"
    );
    assert_no_custom_roles(&bodies[1])?;
    assert!(
        !bodies[1].to_string().contains("RS_C5B_OPAQUE"),
        "recovered block drops opaque provider items"
    );
    let outputs = function_call_outputs(&bodies[1])?;
    assert_eq!(outputs.len(), 1, "one recovered outer result is replayed");
    assert_eq!(outputs[0].0, "call_c5b", "recovered call id");
    assert!(
        outputs[0].1.contains("C5B-REAL-RESULT"),
        "recovered result replayed"
    );
    assert!(
        outputs[0].1.ends_with("</harutal-runtime>"),
        "app restart notice suffixed after footer"
    );
    let footer_at = outputs[0]
        .1
        .find("[block 0]")
        .ok_or_else(|| io::Error::other("footer"))?;
    let runtime_at = outputs[0]
        .1
        .find("<harutal-runtime>")
        .ok_or_else(|| io::Error::other("runtime suffix"))?;
    assert!(footer_at < runtime_at, "footer precedes runtime suffix");
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_c5b_crash_worker() -> HarnessResult<()> {
    if std::env::var_os("HARUTAL_MISSING_CE_CHILD").is_none() {
        return Ok(());
    }
    let home = PathBuf::from(
        std::env::var_os("HARUTAL_MISSING_CE_HOME")
            .ok_or_else(|| io::Error::other("missing child home"))?,
    );
    let workspace = PathBuf::from(
        std::env::var_os("HARUTAL_MISSING_CE_WORKSPACE")
            .ok_or_else(|| io::Error::other("missing child workspace"))?,
    );
    let session_id_text = std::env::var("HARUTAL_MISSING_CE_SESSION_ID")?;
    let base_url_text = std::env::var("HARUTAL_MISSING_CE_BASE_URL")?;
    let session_id: SessionId = serde_json::from_value(Value::String(session_id_text))?;
    let xdg = XdgRoots::for_home(&home)?;
    let provider_id = ProviderId::try_new("mock".to_owned())?;
    let model_id = ModelId::try_new("mock-model".to_owned())?;
    let model = ModelConfig {
        image_input: Some(true),
        reasoning_replay: Some(harutal_core::llm::ReasoningReplayRequirement::None),
        ..ModelConfig::default()
    };
    let provider = ProviderConfig {
        display_name: "Offline Mock".to_owned(),
        base_url: BaseUrl::parse(&base_url_text)?,
        api: ApiProtocol::Responses,
        response_state: ResponseState::Stateless,
        credential: CredentialRef::parse("credential:offline")?,
        timeout_ms: 5_000,
        max_retries: 0,
        prompt_cache_key: false,
        models: BTreeMap::from([(model_id.clone(), model)]),
    };
    let mut config = ConfigV1::default();
    config.agent.provider = provider_id.clone();
    config.agent.model = Some(model_id);
    config.providers.insert(provider_id, provider);
    config.validate()?;
    let session_dir = SessionDir::for_session(&xdg.sessions_dir(), &session_id);
    session_dir.ensure_layout()?;
    let log = JsonlLog::for_session(&session_dir);
    let sink = Arc::new(CrashEventSink::new(log));
    sink.barrier().arm(CrashWindow::AfterOuterResult);
    let reset_sink = Arc::new(SessionResetSink::new(
        session_id,
        Arc::<CrashEventSink>::clone(&sink),
    ));
    let worker_binary = common::worker::resolve_worker_binary()?;
    let mut tools = harutal_agent::tools::fs::descriptors();
    tools.push(harutal_agent::tools::shell::shell_descriptor());
    tools.extend(harutal_agent::tools::context_read::descriptors());
    let runtime = Arc::new(
        MontyRuntime::new(
            MontyRuntimeConfig::new(worker_binary.clone())
                .with_tools(tools)
                .with_reset_sink(Arc::<SessionResetSink>::clone(&reset_sink)),
        )
        .await?,
    );
    let resolver: Arc<dyn ProviderResolver> = Arc::new(ChildResolver);
    let llm = Arc::new(HttpLlmClient::new(Arc::clone(&resolver), xdg.cache_dir()));
    let llm_dyn: Arc<dyn LlmClient> = Arc::<HttpLlmClient>::clone(&llm);
    let runtime_dyn: Arc<dyn CodeRuntime> = Arc::<MontyRuntime>::clone(&runtime);
    let clock: Arc<dyn ProgramClockPause> = Arc::<MontyRuntime>::clone(&runtime);
    let sink_dyn: Arc<dyn EventSink> = Arc::<CrashEventSink>::clone(&sink);
    let cancel = Arc::new(Mutex::new(CancelToken::new()));
    let actor_config = SessionActorConfig {
        session_id,
        workspace,
        xdg,
        config,
        worker_binary,
        resolver,
        llm: llm_dyn,
        runtime: runtime_dyn,
        clock,
        sink: sink_dyn,
        cancel,
        reset_sink,
        child_observer: None,
    };
    let mut actor = SessionActor::new(actor_config)?;
    actor
        .handle(SessionCommand::SendMessage {
            text: "c5b crash prompt".to_owned(),
            images: Vec::new(),
        })
        .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e1_large_outer_result_truncates_head_tail_and_keeps_footer_last() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let program = r#"print("E1-HEAD-MARKER-START")
for i in range(3000):
    print("E1-BODY-LINE-abcdefghijklmnopqrstuvwxyz0123456789")
print("E1-TAIL-MARKER-END")
return "E1-RETURN""#;
    environment.server().push(
        RESPONSES_PATH,
        MockResponse::sse(&responses_tool_calls(
            "resp_e1_1",
            &[("call_e1", "fc_e1", program)],
            1_000,
        )),
    );
    environment.server().push(
        RESPONSES_PATH,
        MockResponse::sse(&responses_final_text("resp_e1_2", "E1 done.", 1_000)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let ui = harness.send_message("E1 large result", Vec::new()).await?;
    assert_turn_complete(&ui, "E1 turn");
    harness.assert_gap_free()?;
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 2, "tool step plus final text step");
    let events = harness.events()?;
    let results = outer_tool_results(&events);
    assert_eq!(results.len(), 1, "one outer result event");
    let ToolOutcome::Ok(ToolResultPayload::RunCode { text: original }) = &results[0].2 else {
        panic!("outer result is ok");
    };
    assert!(original.len() > 64 * 1024, "original result exceeds 64 KiB");
    assert!(
        original.len() < 1024 * 1024,
        "original result fits the 1 MiB log cap"
    );
    assert_eq!(
        original.matches("E1-BODY-LINE-").count(),
        3000,
        "log keeps every original line"
    );
    assert!(
        original.contains("E1-HEAD-MARKER-START"),
        "original head marker"
    );
    assert!(
        original.contains("E1-TAIL-MARKER-END"),
        "original tail marker"
    );
    assert!(
        original.ends_with("\"E1-RETURN\""),
        "original keeps the return value"
    );
    assert!(
        !original.contains("[truncated:"),
        "log result is not truncated"
    );
    assert!(
        !original.contains("[block 0]"),
        "footer is not an event mutation"
    );
    let outputs = function_call_outputs(&bodies[1])?;
    assert_eq!(outputs.len(), 1, "one replayed outer result");
    assert_eq!(outputs[0].0, "call_e1", "replayed call id");
    let output = &outputs[0].1;
    let footered = if let Some((before, suffix)) = output.split_once("\n<harutal-runtime>\n") {
        assert!(
            suffix.contains("Active permission mode:") && suffix.ends_with("\n</harutal-runtime>"),
            "permission mode notice follows the footer in one runtime block"
        );
        before
    } else {
        output.as_str()
    };
    assert!(
        footered.ends_with("\n[block 0]"),
        "bare footer at the end of result content before any runtime suffix"
    );
    assert_eq!(
        footered.matches("[block 0]").count(),
        1,
        "footer appears once"
    );
    let truncated = footered
        .strip_suffix("\n[block 0]")
        .ok_or_else(|| io::Error::other("footer suffix"))?;
    assert!(
        truncated.len() <= 64 * 1024,
        "truncated content fits 64 KiB cap"
    );
    assert!(
        truncated.len() > 64 * 1024 - 512,
        "truncated content uses the cap"
    );
    assert_eq!(
        truncated.matches("[truncated:").count(),
        1,
        "exactly one truncation marker"
    );
    let marker_at = truncated
        .find("[truncated:")
        .ok_or_else(|| io::Error::other("truncation marker"))?;
    let marker_line_end = truncated[marker_at..]
        .find('\n')
        .map(|offset| marker_at + offset)
        .ok_or_else(|| io::Error::other("marker line end"))?;
    let head = &truncated[..marker_at];
    let tail = &truncated[marker_line_end + 1..];
    assert!(
        head.starts_with("E1-HEAD-MARKER-START\n"),
        "head begins with the first line"
    );
    assert!(
        tail.ends_with("\"E1-RETURN\""),
        "tail ends with the return value"
    );
    assert!(
        tail.contains("E1-TAIL-MARKER-END"),
        "tail keeps the final printed line"
    );
    assert!(
        !head.contains("E1-TAIL-MARKER-END"),
        "tail marker is not in head"
    );
    let head_lines = head.matches("E1-BODY-LINE-").count();
    let tail_lines = tail.matches("E1-BODY-LINE-").count();
    assert!(
        head_lines > 0 && tail_lines > 0,
        "both head and tail contain body lines"
    );
    assert!(
        tail_lines > head_lines,
        "tail has more body lines than head"
    );
    assert!(
        tail_lines >= head_lines + head_lines / 2,
        "tail is roughly two thirds"
    );
    assert!(
        head.len() < 22_000 && head.len() > 20_000,
        "head is roughly one third of the content budget"
    );
    assert!(
        tail.len() < 45_000 && tail.len() > 40_000,
        "tail is roughly two thirds of the content budget"
    );
    harness.close().await?;
    Ok(())
}

async fn run_e3_multi_call(protocol: ApiProtocol) -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(protocol_options(protocol)).await?;
    let path = protocol_path(protocol);
    let first_program = r#"return "E3-FIRST-RESULT""#;
    let second_program = r#"return "E3-SECOND-RESULT""#;
    match protocol {
        ApiProtocol::ChatCompletions => {
            environment.server().push(
                path,
                MockResponse::sse(&chat_tool_calls(
                    &[("call_e3_1", first_program), ("call_e3_2", second_program)],
                    1_000,
                )),
            );
            environment.server().push(
                path,
                MockResponse::sse(&chat_final_text("E3 turn one done.", 1_000)),
            );
            environment.server().push(
                path,
                MockResponse::sse(&chat_tool_calls(
                    &[("call_e3_drop", E3_DROP_PROGRAM)],
                    1_000,
                )),
            );
            environment.server().push(
                path,
                MockResponse::sse(&chat_final_text("E3 drop done.", 1_000)),
            );
        }
        ApiProtocol::Responses => {
            environment.server().push(
                path,
                MockResponse::sse(&responses_tool_calls(
                    "resp_e3_1",
                    &[
                        ("call_e3_1", "fc_e3_1", first_program),
                        ("call_e3_2", "fc_e3_2", second_program),
                    ],
                    1_000,
                )),
            );
            environment.server().push(
                path,
                MockResponse::sse(&responses_final_text(
                    "resp_e3_2",
                    "E3 turn one done.",
                    1_000,
                )),
            );
            environment.server().push(
                path,
                MockResponse::sse(&responses_tool_calls(
                    "resp_e3_3",
                    &[("call_e3_drop", "fc_e3_drop", E3_DROP_PROGRAM)],
                    1_000,
                )),
            );
            environment.server().push(
                path,
                MockResponse::sse(&responses_final_text("resp_e3_4", "E3 drop done.", 1_000)),
            );
        }
    }
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let first_turn = harness.send_message("E3 run two calls", Vec::new()).await?;
    assert_turn_complete(&first_turn, "E3 first turn");
    let second_turn = harness
        .send_message("E3 drop both results", Vec::new())
        .await?;
    assert_turn_complete(&second_turn, "E3 second turn");
    harness.assert_gap_free()?;
    let requests = harness.captured_requests();
    assert_eq!(requests.len(), 4, "four model steps");
    assert!(
        requests.iter().all(|request| request.path == path),
        "protocol endpoint used"
    );
    let bodies = harness.request_json()?;
    for body in &bodies {
        assert_eq!(
            body["parallel_tool_calls"],
            json!(false),
            "parallel_tool_calls is false"
        );
        assert_no_custom_roles(body)?;
    }
    let events = harness.events()?;
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::RequestFailed { .. })),
        "strict mock accepted every request"
    );
    let blocks = block_rows(&events);
    assert_eq!(blocks.len(), 4, "two steps per turn complete a block");
    let b0 = &blocks[0];
    assert_eq!(b0.block_id, BlockId::new(0), "first block is b0");
    assert_eq!(b0.tool_results, 2, "b0 records both outer results");
    assert_eq!(
        blocks.iter().filter(|row| row.tool_results == 2).count(),
        1,
        "one block carries both outer results"
    );
    let calls = outer_tool_calls(&events);
    assert_eq!(calls.len(), 3, "three outer run_code calls");
    assert_eq!(calls[0].0.as_ref(), "call_e3_1", "first call id");
    assert_eq!(calls[1].0.as_ref(), "call_e3_2", "second call id");
    assert_eq!(calls[2].0.as_ref(), "call_e3_drop", "drop call id");
    let results = outer_tool_results(&events);
    assert_eq!(results.len(), 3, "three outer results");
    assert_eq!(results[0].0.as_ref(), "call_e3_1", "first result id");
    assert_eq!(results[1].0.as_ref(), "call_e3_2", "second result id");
    assert!(results[0].1.0 < results[1].1.0, "results are in call order");
    assert!(
        results[1].1.0 < b0.event_seq.0,
        "both results precede the single block completion"
    );
    let first_assistant_seq = events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::AssistantMessage { .. } => Some(env.seq),
            _ => None,
        })
        .ok_or_else(|| io::Error::other("first assistant message"))?;
    assert_eq!(
        b0.first_seq, first_assistant_seq,
        "b0 starts at the assistant message"
    );
    assert_eq!(
        b0.last_seq, results[1].1,
        "b0 ends at the second outer result"
    );
    match &results[0].2 {
        ToolOutcome::Ok(ToolResultPayload::RunCode { text }) => {
            assert!(text.contains("E3-FIRST-RESULT"), "first result text");
        }
        other => panic!("expected first ok result, got {other:?}"),
    }
    match &results[1].2 {
        ToolOutcome::Ok(ToolResultPayload::RunCode { text }) => {
            assert!(text.contains("E3-SECOND-RESULT"), "second result text");
        }
        other => panic!("expected second ok result, got {other:?}"),
    }
    let prunes: Vec<Seq> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionPrune {
                target_seq,
                action: PruneAction::ToolResultsDropped { .. },
                ..
            } => Some(*target_seq),
            _ => None,
        })
        .collect();
    assert_eq!(
        prunes,
        vec![results[0].1, results[1].1],
        "drop prunes both outer results"
    );
    assert!(
        events.iter().any(|env| matches!(
            env.event,
            SessionEvent::CompactionEnd {
                status: CompactionStatus::Ok,
                ..
            }
        )),
        "drop compaction commits ok"
    );
    match protocol {
        ApiProtocol::ChatCompletions => {
            let ids = chat_tool_call_ids(&bodies[1])?;
            assert_eq!(
                ids,
                vec!["call_e3_1".to_owned(), "call_e3_2".to_owned()],
                "assistant carries both tool calls in order"
            );
            let outputs = chat_tool_outputs(&bodies[1])?;
            assert_eq!(outputs.len(), 2, "two tool results");
            assert_eq!(outputs[0].0, "call_e3_1", "first tool result first");
            assert_eq!(outputs[1].0, "call_e3_2", "second tool result second");
            assert!(
                outputs[0].1.contains("E3-FIRST-RESULT"),
                "first result replayed"
            );
            assert!(
                outputs[1].1.contains("E3-SECOND-RESULT"),
                "second result replayed"
            );
            assert!(
                !outputs[0].1.contains("[block 0]"),
                "first outer result has no footer"
            );
            let last_body = outputs[1]
                .1
                .split_once("\n<harutal-runtime>\n")
                .map_or(outputs[1].1.as_str(), |(before, _)| before);
            assert!(
                last_body.ends_with("\n[block 0]"),
                "only the last outer result has the footer"
            );
        }
        ApiProtocol::Responses => {
            let ids = function_calls(&bodies[1])?;
            assert_eq!(
                ids,
                vec!["call_e3_1".to_owned(), "call_e3_2".to_owned()],
                "assistant carries both tool calls in order"
            );
            let outputs = function_call_outputs(&bodies[1])?;
            assert_eq!(outputs.len(), 2, "two tool results");
            assert_eq!(outputs[0].0, "call_e3_1", "first tool result first");
            assert_eq!(outputs[1].0, "call_e3_2", "second tool result second");
            assert!(
                outputs[0].1.contains("E3-FIRST-RESULT"),
                "first result replayed"
            );
            assert!(
                outputs[1].1.contains("E3-SECOND-RESULT"),
                "second result replayed"
            );
            assert!(
                !outputs[0].1.contains("[block 0]"),
                "first outer result has no footer"
            );
            let last_body = outputs[1]
                .1
                .split_once("\n<harutal-runtime>\n")
                .map_or(outputs[1].1.as_str(), |(before, _)| before);
            assert!(
                last_body.ends_with("\n[block 0]"),
                "only the last outer result has the footer"
            );
        }
    }
    let dropped = match protocol {
        ApiProtocol::ChatCompletions => chat_tool_outputs(&bodies[3])?,
        ApiProtocol::Responses => function_call_outputs(&bodies[3])?,
    };
    let dropped_first = dropped
        .iter()
        .find(|(call_id, _)| call_id == "call_e3_1")
        .ok_or_else(|| io::Error::other("dropped first result"))?;
    let dropped_second = dropped
        .iter()
        .find(|(call_id, _)| call_id == "call_e3_2")
        .ok_or_else(|| io::Error::other("dropped second result"))?;
    let placeholder_first =
        dropped_tool_result_placeholder(BlockId::new(0), &results[0].0, results[0].1);
    let placeholder_second =
        dropped_tool_result_placeholder(BlockId::new(0), &results[1].0, results[1].1);
    assert_eq!(
        dropped_first.1, placeholder_first,
        "first outer result replaced by placeholder"
    );
    assert_eq!(
        dropped_second.1, placeholder_second,
        "second outer result replaced by placeholder"
    );
    assert!(
        !dropped_first.1.contains("E3-FIRST-RESULT"),
        "first original result absent after drop"
    );
    assert!(
        !dropped_second.1.contains("E3-SECOND-RESULT"),
        "second original result absent after drop"
    );
    assert!(
        !dropped_first.1.contains("[block 0]"),
        "dropped first result has no footer"
    );
    assert!(
        !dropped_second.1.contains("[block 0]"),
        "dropped second result has no footer"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e3_chat_parallel_false_multiple_calls_footer_and_drop() -> HarnessResult<()> {
    run_e3_multi_call(ApiProtocol::ChatCompletions).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e3_responses_parallel_false_multiple_calls_footer_and_drop() -> HarnessResult<()> {
    run_e3_multi_call(ApiProtocol::Responses).await
}

async fn run_e4_summary_multimodal(protocol: ApiProtocol) -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(protocol_options(protocol)).await?;
    let path = protocol_path(protocol);
    match protocol {
        ApiProtocol::ChatCompletions => {
            environment.server().push(
                path,
                MockResponse::sse(&chat_tool_calls(
                    &[("call_e4_s0", r#"return "E4-SUMMARY-B0""#)],
                    1_000,
                )),
            );
            environment.server().push(
                path,
                MockResponse::sse(&chat_final_text("E4 summary turn one done.", 1_000)),
            );
            environment.server().push(
                path,
                MockResponse::sse(&chat_tool_calls(
                    &[("call_e4_s2", E4_SUMMARY_PROGRAM)],
                    1_000,
                )),
            );
            environment.server().push(
                path,
                MockResponse::sse(&chat_final_text("E4 summary turn two done.", 1_000)),
            );
        }
        ApiProtocol::Responses => {
            environment.server().push(
                path,
                MockResponse::sse(&responses_tool_calls(
                    "resp_e4_s0",
                    &[("call_e4_s0", "fc_e4_s0", r#"return "E4-SUMMARY-B0""#)],
                    1_000,
                )),
            );
            environment.server().push(
                path,
                MockResponse::sse(&responses_final_text(
                    "resp_e4_s1",
                    "E4 summary turn one done.",
                    1_000,
                )),
            );
            environment.server().push(
                path,
                MockResponse::sse(&responses_tool_calls(
                    "resp_e4_s2",
                    &[("call_e4_s2", "fc_e4_s2", E4_SUMMARY_PROGRAM)],
                    1_000,
                )),
            );
            environment.server().push(
                path,
                MockResponse::sse(&responses_final_text(
                    "resp_e4_s3",
                    "E4 summary turn two done.",
                    1_000,
                )),
            );
        }
    }
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let turn_one = harness.send_message("E4-OLD-PROMPT", Vec::new()).await?;
    assert_turn_complete(&turn_one, "E4 summary turn one");
    let turn_two = harness
        .send_message(
            "E4-NEW-PROMPT",
            vec![image_attachment("e4.png", png_bytes(2, 2, "e4-image"))],
        )
        .await?;
    assert_turn_complete(&turn_two, "E4 summary turn two");
    harness.assert_gap_free()?;
    let requests = harness.captured_requests();
    assert_eq!(requests.len(), 4, "four model steps");
    assert!(
        requests.iter().all(|request| request.path == path),
        "protocol endpoint used"
    );
    let bodies = harness.request_json()?;
    for body in &bodies {
        assert_no_custom_roles(body)?;
        assert_eq!(
            body["parallel_tool_calls"],
            json!(false),
            "parallel_tool_calls is false"
        );
    }
    let events = harness.events()?;
    let summaries = summary_rows(&events);
    assert_eq!(summaries.len(), 1, "one summary created");
    assert_eq!(
        summaries[0].0,
        BlockRange::new(BlockId::new(0), BlockId::new(1))?,
        "summary covers b0 through b1"
    );
    assert_eq!(summaries[0].1, "E4-SUMMARY-TEXT", "summary text");
    assert_eq!(
        turn_end_reasons(&events),
        vec![TurnEndReason::Complete, TurnEndReason::Complete],
        "two complete turns"
    );
    match protocol {
        ApiProtocol::ChatCompletions => {
            let messages = chat_messages(&bodies[3])?;
            let user_messages: Vec<&Value> = messages
                .iter()
                .filter(|message| message["role"] == json!("user"))
                .collect();
            assert_eq!(
                user_messages.len(),
                1,
                "summary coalesced into the single user message"
            );
            let content = user_messages[0]["content"]
                .as_array()
                .ok_or_else(|| io::Error::other("multimodal user content"))?;
            assert_eq!(content.len(), 3, "summary text, user text, and image parts");
            let summary_part = content[0]["text"]
                .as_str()
                .ok_or_else(|| io::Error::other("summary part"))?;
            assert!(
                summary_part.starts_with(
                    "<compacted-summary>\nE4-SUMMARY-TEXT\n</compacted-summary>\n[summary block 0–1]"
                ),
                "summary is native user text"
            );
            let prompt_part = content[1]["text"]
                .as_str()
                .ok_or_else(|| io::Error::other("prompt part"))?;
            assert!(
                prompt_part.contains("E4-NEW-PROMPT"),
                "user prompt follows summary"
            );
            assert_eq!(
                content[2]["type"],
                json!("image_url"),
                "image part follows user text"
            );
            let url = content[2]["image_url"]["url"]
                .as_str()
                .ok_or_else(|| io::Error::other("image url"))?;
            assert!(
                url.starts_with("data:image/png;base64,"),
                "image is inline base64"
            );
            assert!(
                !messages.iter().any(|message| {
                    message["role"] == json!("user")
                        && message.to_string().contains("E4-OLD-PROMPT")
                }),
                "old user message folded into summary"
            );
        }
        ApiProtocol::Responses => {
            let input = responses_input(&bodies[3])?;
            let user_messages: Vec<&Value> = input
                .iter()
                .filter(|item| item.get("role").and_then(Value::as_str) == Some("user"))
                .collect();
            assert_eq!(
                user_messages.len(),
                1,
                "summary coalesced into the single user message"
            );
            let content = user_messages[0]["content"]
                .as_array()
                .ok_or_else(|| io::Error::other("multimodal user content"))?;
            assert_eq!(content.len(), 3, "summary text, user text, and image parts");
            assert_eq!(
                content[0]["type"],
                json!("input_text"),
                "summary is input_text"
            );
            let summary_part = content[0]["text"]
                .as_str()
                .ok_or_else(|| io::Error::other("summary part"))?;
            assert!(
                summary_part.starts_with(
                    "<compacted-summary>\nE4-SUMMARY-TEXT\n</compacted-summary>\n[summary block 0–1]"
                ),
                "summary is native user text"
            );
            assert_eq!(
                content[1]["type"],
                json!("input_text"),
                "prompt is input_text"
            );
            let prompt_part = content[1]["text"]
                .as_str()
                .ok_or_else(|| io::Error::other("prompt part"))?;
            assert!(
                prompt_part.contains("E4-NEW-PROMPT"),
                "user prompt follows summary"
            );
            assert_eq!(
                content[2]["type"],
                json!("input_image"),
                "image part follows user text"
            );
            let url = content[2]["image_url"]
                .as_str()
                .ok_or_else(|| io::Error::other("image url"))?;
            assert!(
                url.starts_with("data:image/png;base64,"),
                "image is inline base64"
            );
            assert!(
                !input.iter().any(|item| {
                    item.get("role").and_then(Value::as_str) == Some("user")
                        && item.to_string().contains("E4-OLD-PROMPT")
                }),
                "old user message folded into summary"
            );
        }
    }
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e4_chat_summary_multimodal_coalescing_and_native_roles() -> HarnessResult<()> {
    run_e4_summary_multimodal(ApiProtocol::ChatCompletions).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e4_responses_summary_multimodal_coalescing_and_native_roles() -> HarnessResult<()> {
    run_e4_summary_multimodal(ApiProtocol::Responses).await
}

async fn run_e4_runtime_suffix(protocol: ApiProtocol) -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(protocol_options(protocol)).await?;
    let path = protocol_path(protocol);
    match protocol {
        ApiProtocol::ChatCompletions => {
            environment.server().push(
                path,
                MockResponse::sse(&chat_tool_calls(
                    &[("call_e4_r", r#"return "E4-RUNTIME-B0""#)],
                    SOFT_INPUT,
                )),
            );
            environment.server().push(
                path,
                MockResponse::sse(&chat_final_text("E4 runtime done.", SOFT_INPUT)),
            );
        }
        ApiProtocol::Responses => {
            environment.server().push(
                path,
                MockResponse::sse(&responses_tool_calls(
                    "resp_e4_r1",
                    &[("call_e4_r", "fc_e4_r", r#"return "E4-RUNTIME-B0""#)],
                    SOFT_INPUT,
                )),
            );
            environment.server().push(
                path,
                MockResponse::sse(&responses_final_text(
                    "resp_e4_r2",
                    "E4 runtime done.",
                    SOFT_INPUT,
                )),
            );
        }
    }
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let ui = harness
        .send_message("E4 runtime prompt", Vec::new())
        .await?;
    assert_turn_complete(&ui, "E4 runtime turn");
    harness.assert_gap_free()?;
    let requests = harness.captured_requests();
    assert_eq!(requests.len(), 2, "two model steps");
    assert!(
        requests.iter().all(|request| request.path == path),
        "protocol endpoint used"
    );
    let bodies = harness.request_json()?;
    for body in &bodies {
        assert_no_custom_roles(body)?;
        assert_eq!(
            body["parallel_tool_calls"],
            json!(false),
            "parallel_tool_calls is false"
        );
    }
    let events = harness.events()?;
    let reminders = reminder_tiers(&events);
    assert_eq!(reminders.len(), 1, "one soft reminder logged");
    assert_eq!(
        reminders[0],
        (ReminderTier::Soft, SOFT_INPUT),
        "exact provider input tokens"
    );
    match protocol {
        ApiProtocol::ChatCompletions => {
            let messages = chat_messages(&bodies[1])?;
            let last = messages
                .last()
                .ok_or_else(|| io::Error::other("last chat message"))?;
            assert_eq!(
                last["role"],
                json!("tool"),
                "trailing message is native tool result"
            );
            let content = last["content"]
                .as_str()
                .ok_or_else(|| io::Error::other("tool content"))?;
            assert!(content.contains("[block 0]"), "footer present");
            assert!(content.contains(REMINDER_NEEDLE), "reminder text present");
            let footer_at = content
                .find("[block 0]")
                .ok_or_else(|| io::Error::other("footer"))?;
            let runtime_at = content
                .find("<harutal-runtime>")
                .ok_or_else(|| io::Error::other("runtime suffix"))?;
            assert!(footer_at < runtime_at, "footer precedes runtime suffix");
            assert!(
                content.ends_with("</harutal-runtime>"),
                "runtime suffix is last"
            );
            let assistant_index = messages
                .iter()
                .rposition(|message| message["role"] == json!("assistant"))
                .ok_or_else(|| io::Error::other("assistant message"))?;
            let tool_index = messages.len() - 1;
            assert_eq!(
                tool_index,
                assistant_index + 1,
                "assistant tool call immediately precedes tool result"
            );
            let tool_calls = messages[assistant_index]["tool_calls"]
                .as_array()
                .ok_or_else(|| io::Error::other("tool_calls array"))?;
            assert_eq!(tool_calls.len(), 1, "one tool call");
            assert_eq!(tool_calls[0]["id"], json!("call_e4_r"), "tool call id");
            assert!(
                !messages[assistant_index..=tool_index]
                    .iter()
                    .any(|message| message["role"] == json!("user")),
                "no user message between assistant call and result"
            );
        }
        ApiProtocol::Responses => {
            let input = responses_input(&bodies[1])?;
            let last = input
                .last()
                .ok_or_else(|| io::Error::other("last responses item"))?;
            assert_eq!(
                last["type"],
                json!("function_call_output"),
                "trailing item is native tool result"
            );
            let output = last["output"]
                .as_str()
                .ok_or_else(|| io::Error::other("tool output"))?;
            assert!(output.contains("[block 0]"), "footer present");
            assert!(output.contains(REMINDER_NEEDLE), "reminder text present");
            let footer_at = output
                .find("[block 0]")
                .ok_or_else(|| io::Error::other("footer"))?;
            let runtime_at = output
                .find("<harutal-runtime>")
                .ok_or_else(|| io::Error::other("runtime suffix"))?;
            assert!(footer_at < runtime_at, "footer precedes runtime suffix");
            assert!(
                output.ends_with("</harutal-runtime>"),
                "runtime suffix is last"
            );
            let call_index = input
                .iter()
                .position(|item| item["type"] == json!("function_call"))
                .ok_or_else(|| io::Error::other("function call"))?;
            let output_index = input.len() - 1;
            assert_eq!(
                output_index,
                call_index + 1,
                "function call immediately precedes output"
            );
            assert_eq!(input[call_index]["call_id"], json!("call_e4_r"), "call id");
            assert!(
                !input[call_index..=output_index]
                    .iter()
                    .any(|item| { item.get("role").and_then(Value::as_str) == Some("user") }),
                "no user message between call and result"
            );
        }
    }
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e4_chat_runtime_suffix_after_footer() -> HarnessResult<()> {
    run_e4_runtime_suffix(ApiProtocol::ChatCompletions).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e4_responses_runtime_suffix_after_footer() -> HarnessResult<()> {
    run_e4_runtime_suffix(ApiProtocol::Responses).await
}

async fn run_e4_cancelled_coalescing(protocol: ApiProtocol) -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(protocol_options(protocol)).await?;
    let path = protocol_path(protocol);
    let slow_body = match protocol {
        ApiProtocol::ChatCompletions => chat_slow_stream("E4 partial"),
        ApiProtocol::Responses => responses_slow_stream("E4 partial"),
    };
    let mut slow = MockResponse::sse(&slow_body);
    slow.chunk_delay = Duration::from_millis(500);
    environment.server().push(path, slow);
    match protocol {
        ApiProtocol::ChatCompletions => {
            environment.server().push(
                path,
                MockResponse::sse(&chat_final_text("E4 after cancel done.", 1_000)),
            );
        }
        ApiProtocol::Responses => {
            environment.server().push(
                path,
                MockResponse::sse(&responses_final_text(
                    "resp_e4_c2",
                    "E4 after cancel done.",
                    1_000,
                )),
            );
        }
    }
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let stop_future = async {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if !harness.captured_requests().is_empty() {
                break;
            }
            assert!(Instant::now() < deadline, "cancelled request was captured");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        harness.stop().await
    };
    let (first_result, stop_result) = tokio::join!(
        harness.send_message("E4-CANCELLED-U1", Vec::new()),
        stop_future
    );
    let first_events = first_result?;
    assert!(stop_result?.is_empty(), "stop returns no immediate events");
    assert!(
        first_events.iter().any(|event| matches!(
            event,
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::TurnEnd {
                    reason: TurnEndReason::Cancelled,
                    ..
                },
                ..
            })
        )),
        "first turn cancelled before a committed assistant block"
    );
    let second_events = harness
        .send_message(
            "E4-AFTER-CANCEL-U2",
            vec![image_attachment(
                "e4-cancel.png",
                png_bytes(3, 3, "e4-cancel-image"),
            )],
        )
        .await?;
    assert_turn_complete(&second_events, "E4 turn two after cancel");
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(
        turn_end_reasons(&events),
        vec![TurnEndReason::Cancelled, TurnEndReason::Complete],
        "cancelled then complete"
    );
    assert_eq!(
        events
            .iter()
            .filter(|env| matches!(env.event, SessionEvent::AssistantMessage { .. }))
            .count(),
        1,
        "only the completed turn committed an assistant message"
    );
    let requests = harness.captured_requests();
    assert_eq!(
        requests.len(),
        2,
        "cancelled request plus follow-up request"
    );
    assert!(
        requests.iter().all(|request| request.path == path),
        "protocol endpoint used"
    );
    let bodies = harness.request_json()?;
    assert_no_custom_roles(&bodies[1])?;
    match protocol {
        ApiProtocol::ChatCompletions => {
            let messages = chat_messages(&bodies[1])?;
            let user_messages: Vec<&Value> = messages
                .iter()
                .filter(|message| message["role"] == json!("user"))
                .collect();
            assert_eq!(user_messages.len(), 1, "consecutive user messages coalesce");
            let content = user_messages[0]["content"]
                .as_array()
                .ok_or_else(|| io::Error::other("multimodal user content"))?;
            assert_eq!(
                content.len(),
                4,
                "two user texts then image then runtime notice"
            );
            assert!(
                content[0]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("E4-CANCELLED-U1")),
                "first user text first"
            );
            assert!(
                content[1]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("E4-AFTER-CANCEL-U2")),
                "second user text second"
            );
            assert_eq!(
                content[2]["type"],
                json!("image_url"),
                "image follows texts"
            );
            assert!(
                content[2]["image_url"]["url"]
                    .as_str()
                    .is_some_and(|url| url.starts_with("data:image/png;base64,")),
                "inline image data URL"
            );
            assert_eq!(
                content[3]["type"],
                json!("text"),
                "trailing runtime notice is a text part"
            );
            assert!(
                content[3]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("<harutal-runtime>")
                        && text.contains("Active permission mode:")),
                "trailing permission mode notice part"
            );
        }
        ApiProtocol::Responses => {
            let input = responses_input(&bodies[1])?;
            let user_messages: Vec<&Value> = input
                .iter()
                .filter(|item| item.get("role").and_then(Value::as_str) == Some("user"))
                .collect();
            assert_eq!(user_messages.len(), 1, "consecutive user messages coalesce");
            let content = user_messages[0]["content"]
                .as_array()
                .ok_or_else(|| io::Error::other("multimodal user content"))?;
            assert_eq!(
                content.len(),
                4,
                "two user texts then image then runtime notice"
            );
            assert_eq!(content[0]["type"], json!("input_text"), "first text part");
            assert!(
                content[0]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("E4-CANCELLED-U1")),
                "first user text first"
            );
            assert_eq!(content[1]["type"], json!("input_text"), "second text part");
            assert!(
                content[1]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("E4-AFTER-CANCEL-U2")),
                "second user text second"
            );
            assert_eq!(
                content[2]["type"],
                json!("input_image"),
                "image follows texts"
            );
            assert!(
                content[2]["image_url"]
                    .as_str()
                    .is_some_and(|url| url.starts_with("data:image/png;base64,")),
                "inline image data URL"
            );
            assert_eq!(
                content[3]["type"],
                json!("input_text"),
                "trailing runtime notice is input_text"
            );
            assert!(
                content[3]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("<harutal-runtime>")
                        && text.contains("Active permission mode:")),
                "trailing permission mode notice part"
            );
        }
    }
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e4_chat_cancelled_turn_user_coalescing() -> HarnessResult<()> {
    run_e4_cancelled_coalescing(ApiProtocol::ChatCompletions).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e4_responses_cancelled_turn_user_coalescing() -> HarnessResult<()> {
    run_e4_cancelled_coalescing(ApiProtocol::Responses).await
}
