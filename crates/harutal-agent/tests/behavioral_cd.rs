//! Behavioral suites C and D: stateful Responses chains and compaction retention/enforcement.

#[expect(
    dead_code,
    reason = "shared Wave 0 harness exposes helpers used by later behavioral suites"
)]
mod common;

use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{CrashEventSink, CrashWindow, HarnessEnvironment, HarnessOptions, HarnessResult};
use harutal_agent::protocol::{
    AgentError, SessionCommand, SessionCommandHandler as _, UiEvent, UserImageAttachment,
};
use harutal_agent::{
    EventSink, ProgramClockPause, SessionActor, SessionActorConfig, SessionResetSink,
};
use harutal_config::credentials::CredentialRef;
use harutal_config::schema::{ConfigV1, ModelConfig, ProviderConfig, ResponseState};
use harutal_config::store::ConfigStore;
use harutal_config::xdg::XdgRoots;
use harutal_core::SecretString;
use harutal_core::error::{
    CompactionError, DiagnosticError, DiagnosticWarning, SessionDiagnostic, ToolError,
};
use harutal_core::events::{
    ChainResetReason, CompactionStatus, CompactionTrigger, EventEnvelope, PruneAction,
    ReminderTier, SessionEvent, ToolOutcome, ToolResultPayload, TurnEndReason, ViolationReason,
};
use harutal_core::ids::{
    ApiProtocol, BaseUrl, BlockId, BlockRange, ChainId, ModelId, ProviderId, RequestId, ResponseId,
    Seq, SessionId,
};
use harutal_core::llm::{
    ModelCapabilities, ProviderError, ProviderErrorKind, RequestProtocol, ResponsesRequestState,
};
use harutal_core::traits::{CancelToken, CodeRuntime, LlmClient};
use harutal_llm::test_support::MockResponse;
use harutal_llm::{HttpLlmClient, ProviderResolver, ResponseStateCache};
use harutal_runtime::{MontyRuntime, MontyRuntimeConfig};
use harutal_store::fs::SessionDir;
use harutal_store::jsonl::JsonlLog;
use serde_json::{Value, json};

#[derive(Debug, Clone)]
struct BlockRow {
    first_seq: Seq,
    last_seq: Seq,
    chars: u64,
}

#[derive(Debug, Clone)]
struct SummaryRow {
    event_seq: Seq,
    block_range: BlockRange,
    anchor_seq: Seq,
    shadowed_seqs: Vec<Seq>,
    text: String,
    chars: u64,
    chars_freed: Option<u64>,
}

fn sse_frame(event: &str, data: &Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

fn completed_frame(response_id: &str, input_tokens: u64) -> String {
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

fn tool_call_sse(
    response_id: &str,
    call_id: &str,
    item_id: &str,
    code: &str,
    input_tokens: u64,
) -> String {
    let arguments = serde_json::to_string(&json!({"code": code})).unwrap_or_default();
    let mut sse = String::new();
    sse.push_str(&sse_frame(
        "response.output_item.done",
        &json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": item_id,
                "type": "function_call",
                "call_id": call_id,
                "name": "run_code",
                "arguments": arguments,
            },
        }),
    ));
    sse.push_str(&completed_frame(response_id, input_tokens));
    sse
}

fn tool_call_sse_with_reasoning(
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
    sse.push_str(&completed_frame(response_id, input_tokens));
    sse
}

fn final_text_sse(response_id: &str, text: &str, input_tokens: u64) -> String {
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
    sse.push_str(&completed_frame(response_id, input_tokens));
    sse
}

fn chat_usage_chunk(input_tokens: u64) -> String {
    let chunk = json!({
        "id": "chatcmpl-matrix",
        "object": "chat.completion.chunk",
        "choices": [],
        "usage": {
            "prompt_tokens": input_tokens,
            "completion_tokens": 2,
            "total_tokens": input_tokens + 2,
        },
    });
    format!("data: {chunk}\n\n")
}

fn chat_final_text_sse(text: &str, input_tokens: u64) -> String {
    let mut sse = String::new();
    sse.push_str(&format!(
        "data: {}\n\n",
        json!({
            "id": "chatcmpl-matrix",
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": null}],
        }),
    ));
    sse.push_str(&format!(
        "data: {}\n\n",
        json!({
            "id": "chatcmpl-matrix",
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        }),
    ));
    sse.push_str(&chat_usage_chunk(input_tokens));
    sse.push_str("data: [DONE]\n\n");
    sse
}

fn final_text_sse_with_reasoning(
    response_id: &str,
    text: &str,
    input_tokens: u64,
    reasoning_id: &str,
    reasoning_marker: &str,
) -> String {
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
    sse.push_str(&completed_frame(response_id, input_tokens));
    sse
}

fn incomplete_sse(response_id: &str, partial_text: &str, input_tokens: u64) -> String {
    let mut sse = String::new();
    sse.push_str(&sse_frame(
        "response.output_text.delta",
        &json!({
            "type": "response.output_text.delta",
            "item_id": "msg_partial",
            "output_index": 0,
            "delta": partial_text,
        }),
    ));
    sse.push_str(&sse_frame(
        "response.incomplete",
        &json!({
            "type": "response.incomplete",
            "response": {
                "id": response_id,
                "status": "incomplete",
                "incomplete_details": {"reason": "max_output_tokens"},
                "usage": {
                    "input_tokens": input_tokens,
                    "output_tokens": 2,
                    "total_tokens": input_tokens + 2,
                },
            },
        }),
    ));
    sse
}

fn failed_sse(response_id: &str) -> String {
    sse_frame(
        "response.failed",
        &json!({
            "type": "response.failed",
            "response": {
                "id": response_id,
                "status": "failed",
                "error": {"type": "server_error", "message": "boom"},
            },
        }),
    )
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

fn compaction_starts(events: &[EventEnvelope]) -> Vec<CompactionTrigger> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionStart { trigger, .. } => Some(*trigger),
            _ => None,
        })
        .collect()
}

fn compaction_ends(events: &[EventEnvelope]) -> Vec<CompactionStatus> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionEnd { status, .. } => Some(status.clone()),
            _ => None,
        })
        .collect()
}

fn turn_ends(events: &[EventEnvelope]) -> Vec<TurnEndReason> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::TurnEnd { reason, .. } => Some(*reason),
            _ => None,
        })
        .collect()
}

fn usage_inputs(events: &[EventEnvelope]) -> Vec<u64> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::Usage { input_tokens, .. } => Some(*input_tokens),
            _ => None,
        })
        .collect()
}

fn request_header_ids(events: &[EventEnvelope]) -> Vec<(Seq, RequestId)> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::RequestHeader { request_id, .. } => Some((env.seq, *request_id)),
            _ => None,
        })
        .collect()
}

fn request_failures(
    events: &[EventEnvelope],
) -> Vec<(Seq, RequestId, ProviderErrorKind, NonZeroU32)> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::RequestFailed {
                request_id,
                attempts,
                error,
                ..
            } => Some((env.seq, *request_id, error.kind.clone(), *attempts)),
            _ => None,
        })
        .collect()
}

fn chain_rows(events: &[EventEnvelope]) -> Vec<(ChainId, ResponseId)> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::ResponseChain {
                chain_id,
                response_id,
                ..
            } => Some((*chain_id, response_id.clone())),
            _ => None,
        })
        .collect()
}

fn chain_resets(events: &[EventEnvelope]) -> Vec<(ChainResetReason, Option<ResponseId>)> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::ResponseChainReset {
                reason,
                previous_response_id,
            } => Some((*reason, previous_response_id.clone())),
            _ => None,
        })
        .collect()
}

fn blocks_map(events: &[EventEnvelope]) -> BTreeMap<BlockId, BlockRow> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::BlockCompleted {
                block_id,
                first_seq,
                last_seq,
                chars,
                ..
            } => Some((
                *block_id,
                BlockRow {
                    first_seq: *first_seq,
                    last_seq: *last_seq,
                    chars: *chars,
                },
            )),
            _ => None,
        })
        .collect()
}

fn summaries(events: &[EventEnvelope]) -> Vec<SummaryRow> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionSummary {
                block_range,
                anchor_seq,
                shadowed_seqs,
                text,
                chars,
                chars_freed,
                ..
            } => Some(SummaryRow {
                event_seq: env.seq,
                block_range: *block_range,
                anchor_seq: *anchor_seq,
                shadowed_seqs: shadowed_seqs.clone(),
                text: text.clone(),
                chars: *chars,
                chars_freed: *chars_freed,
            }),
            _ => None,
        })
        .collect()
}

fn user_message_seqs(events: &[EventEnvelope]) -> Vec<Seq> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::UserMessage { .. } => Some(env.seq),
            _ => None,
        })
        .collect()
}

fn stateful_previous_ids(events: &[EventEnvelope]) -> Vec<Option<String>> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::RequestHeader {
                protocol:
                    RequestProtocol::Responses {
                        state:
                            ResponsesRequestState::Stateful {
                                previous_response_id,
                            },
                    },
                ..
            } => Some(
                previous_response_id
                    .as_ref()
                    .map(ResponseId::as_ref)
                    .map(str::to_owned),
            ),
            _ => None,
        })
        .collect()
}

fn reminder_tiers(events: &[EventEnvelope]) -> Vec<ReminderTier> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionReminder { tier, .. } => Some(*tier),
            _ => None,
        })
        .collect()
}

fn violation_reasons(events: &[EventEnvelope]) -> Vec<ViolationReason> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionViolation { reason, .. } => Some(*reason),
            _ => None,
        })
        .collect()
}

fn log_contains_provider_marker(events: &[EventEnvelope], marker: &str) -> bool {
    events.iter().any(|env| match &env.event {
        SessionEvent::AssistantMessage { provider_items, .. } => provider_items
            .iter()
            .any(|item| item.payload.as_value().to_string().contains(marker)),
        _ => false,
    })
}

fn assert_block_shadowed(
    block_id: BlockId,
    shadowed: &[Seq],
    blocks: &BTreeMap<BlockId, BlockRow>,
    events: &[EventEnvelope],
) {
    let Some(row) = blocks.get(&block_id) else {
        panic!("block b{block_id} was not completed");
    };
    for value in row.first_seq.0..=row.last_seq.0 {
        let seq = Seq(value);
        if events.iter().any(|env| {
            env.seq == seq
                && matches!(
                    env.event,
                    SessionEvent::CompactionStart { .. }
                        | SessionEvent::CompactionPrune { .. }
                        | SessionEvent::CompactionSummary { .. }
                        | SessionEvent::CompactionEnd { .. }
                        | SessionEvent::CompactionSummarizer { .. }
                        | SessionEvent::InstructionsSnapshot { .. }
                )
        }) {
            continue;
        }
        assert!(
            shadowed.contains(&seq),
            "shadow closure must include block b{block_id} seq {value}"
        );
    }
}

fn assert_block_unshadowed(
    block_id: BlockId,
    shadowed: &[Seq],
    blocks: &BTreeMap<BlockId, BlockRow>,
) {
    let Some(row) = blocks.get(&block_id) else {
        panic!("block b{block_id} was not completed");
    };
    for value in row.first_seq.0..=row.last_seq.0 {
        assert!(
            !shadowed.contains(&Seq(value)),
            "shadow closure must not include block b{block_id} seq {value}"
        );
    }
}

fn stateful_options() -> HarnessOptions {
    HarnessOptions {
        protocol: ApiProtocol::Responses,
        response_state: ResponseState::Stateful,
        ..HarnessOptions::default()
    }
}

fn small_window_options() -> HarnessOptions {
    HarnessOptions {
        context_window: NonZeroU64::new(10_000).unwrap_or(NonZeroU64::MIN),
        ..HarnessOptions::default()
    }
}

fn configure_window(
    environment: &mut HarnessEnvironment,
    output_limit_tokens: u64,
    safety_margin_tokens: u64,
) -> HarnessResult<()> {
    let Some(output_limit) = NonZeroU64::new(output_limit_tokens) else {
        return Err("output limit must be nonzero".into());
    };
    environment.config.agent.output_limit_tokens = output_limit;
    environment.config.compaction.safety_margin_tokens = safety_margin_tokens;
    environment.config.validate()?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stateful_continuation_sends_previous_response_id_and_new_delta_only() -> HarnessResult<()>
{
    let environment = HarnessEnvironment::new(stateful_options()).await?;
    assert!(
        environment.server().strict(),
        "strict mock validation is enabled"
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_tool",
            "call_t",
            "fc_t",
            r#"return "x""#,
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_final1", "First answer.", 1100)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_final2", "Second answer.", 1200)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let first = harness.send_message("alpha", Vec::new()).await?;
    assert!(
        first.iter().any(|event| matches!(
            event,
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::TurnEnd {
                    reason: TurnEndReason::Complete,
                    ..
                },
                ..
            })
        )),
        "first turn completes"
    );
    let second = harness.send_message("beta", Vec::new()).await?;
    assert!(
        second.iter().any(|event| matches!(
            event,
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::TurnEnd {
                    reason: TurnEndReason::Complete,
                    ..
                },
                ..
            })
        )),
        "second turn completes"
    );
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(
        stateful_previous_ids(&events),
        vec![
            None,
            Some("resp_tool".to_owned()),
            Some("resp_final1".to_owned()),
        ]
    );
    let chains = chain_rows(&events);
    assert_eq!(chains.len(), 3);
    assert_eq!(chains[0].1.as_ref(), "resp_tool");
    assert_eq!(chains[1].1.as_ref(), "resp_final1");
    assert_eq!(chains[2].1.as_ref(), "resp_final2");
    assert_eq!(
        chains[0].0, chains[1].0,
        "tool continuation keeps the chain id"
    );
    assert_eq!(
        chains[1].0, chains[2].0,
        "new-turn continuation keeps the chain id"
    );
    assert!(
        chain_resets(&events).is_empty(),
        "no chain reset is emitted"
    );
    assert_eq!(usage_inputs(&events), vec![1000, 1100, 1200]);
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 3);
    for body in &bodies {
        assert_eq!(
            body["store"],
            json!(true),
            "stateful Responses sends store true"
        );
    }
    assert!(
        bodies[0].get("previous_response_id").is_none(),
        "first request starts a chain"
    );
    let input0 = bodies[0]["input"].as_array().ok_or("first input array")?;
    assert_eq!(input0.len(), 1);
    assert!(bodies[0].to_string().contains("alpha"));
    assert_eq!(bodies[1]["previous_response_id"], json!("resp_tool"));
    let input1 = bodies[1]["input"].as_array().ok_or("second input array")?;
    assert_eq!(
        input1.len(),
        1,
        "tool continuation sends only the new delta"
    );
    assert_eq!(input1[0]["type"], json!("function_call_output"));
    assert_eq!(input1[0]["call_id"], json!("call_t"));
    let output = input1[0]["output"]
        .as_str()
        .ok_or("function_call_output output")?;
    assert!(output.contains("[block 0]"));
    assert!(
        !bodies[1].to_string().contains("alpha"),
        "continuation omits prior user input"
    );
    assert!(
        !bodies[1].to_string().contains("First answer."),
        "continuation omits prior assistant text"
    );
    assert_eq!(bodies[2]["previous_response_id"], json!("resp_final1"));
    let input2 = bodies[2]["input"].as_array().ok_or("third input array")?;
    assert_eq!(
        input2.len(),
        1,
        "new turn continuation sends only the new user message"
    );
    assert_eq!(input2[0]["role"], json!("user"));
    assert_eq!(input2[0]["content"][0]["type"], json!("input_text"));
    assert_eq!(input2[0]["content"][0]["text"], json!("beta"));
    assert!(!bodies[2].to_string().contains("alpha"));
    assert!(!bodies[2].to_string().contains("First answer."));
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compaction_resets_stateful_chain_and_replays_full_history() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(stateful_options()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_1",
            "call_1",
            "fc_1",
            r#"return "alpha-output""#,
            1000,
        )),
    );
    let compact_program = r#"await tools.context.compact(ranges=[{"from": "block 0", "to": "block 0", "remove_block": True, "summary": "S"}])
return "compact-done""#;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_2",
            "call_2",
            "fc_2",
            compact_program,
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_3", "Done.", 1000)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let ui_events = harness.send_message("Work on it", Vec::new()).await?;
    assert!(
        ui_events.iter().any(|event| matches!(
            event,
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::TurnEnd {
                    reason: TurnEndReason::Complete,
                    ..
                },
                ..
            })
        )),
        "compaction turn completes"
    );
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(
        compaction_starts(&events),
        vec![CompactionTrigger::ModelBlocks]
    );
    assert_eq!(compaction_ends(&events), vec![CompactionStatus::Ok]);
    let rows = summaries(&events);
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].block_range,
        BlockRange::new(BlockId::new(0), BlockId::new(0))?
    );
    assert_eq!(rows[0].text, "S");
    let blocks = blocks_map(&events);
    let Some(b0) = blocks.get(&BlockId::new(0)) else {
        panic!("b0 must be completed");
    };
    assert_eq!(rows[0].anchor_seq, b0.first_seq);
    assert_block_shadowed(BlockId::new(0), &rows[0].shadowed_seqs, &blocks, &events);
    let resets = chain_resets(&events);
    assert_eq!(resets.len(), 1);
    assert_eq!(resets[0].0, ChainResetReason::Compaction);
    assert_eq!(resets[0].1.as_ref().map(ResponseId::as_ref), Some("resp_2"));
    let chains = chain_rows(&events);
    assert_eq!(chains.len(), 3);
    assert_eq!(
        chains[0].0, chains[1].0,
        "pre-compaction continuation keeps the chain id"
    );
    assert_ne!(chains[1].0, chains[2].0, "compaction starts a new chain");
    assert_eq!(
        stateful_previous_ids(&events),
        vec![None, Some("resp_1".to_owned()), None]
    );
    assert_eq!(usage_inputs(&events), vec![1000, 1000, 1000]);
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 3);
    assert_eq!(bodies[1]["previous_response_id"], json!("resp_1"));
    let delta = bodies[1]["input"].as_array().ok_or("delta input")?;
    assert_eq!(delta.len(), 1);
    assert_eq!(delta[0]["type"], json!("function_call_output"));
    assert_eq!(delta[0]["call_id"], json!("call_1"));
    assert!(
        bodies[2].get("previous_response_id").is_none(),
        "compaction reset sends no previous_response_id"
    );
    assert_eq!(bodies[2]["store"], json!(true));
    let full = bodies[2]["input"].as_array().ok_or("full replay input")?;
    assert_eq!(
        full.len(),
        3,
        "full replay coalesces user and summary, then assistant call and tool result"
    );
    let full_text = bodies[2].to_string();
    assert!(full_text.contains("Work on it"));
    assert!(full_text.contains("<compacted-summary>"));
    assert!(full_text.contains("[summary block 0]"));
    assert!(
        !full_text.contains("alpha-output"),
        "compacted block content is gone"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_cache_key_is_sent_only_when_the_provider_opts_in() -> HarnessResult<()> {
    let mut environment = HarnessEnvironment::new(stateful_options()).await?;
    let provider_id = ProviderId::try_new("mock".to_owned())?;
    let key = environment.session_id.to_string();
    environment
        .config
        .providers
        .get_mut(&provider_id)
        .ok_or("mock provider missing")?
        .prompt_cache_key = true;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_1", "First answer.", 1000)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_2", "Second answer.", 1100)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("one", Vec::new()).await?;
    harness.send_message("two", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Complete; 2]);
    let header_keys: Vec<Option<String>> = events
        .iter()
        .filter_map(|envelope| match &envelope.event {
            SessionEvent::RequestHeader {
                prompt_cache_key, ..
            } => Some(prompt_cache_key.as_ref().map(|key| key.to_string())),
            _ => None,
        })
        .collect();
    assert_eq!(
        header_keys,
        vec![Some(key.clone()), Some(key.clone())],
        "every request header records the stable session-wide key"
    );
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0]["prompt_cache_key"], json!(key));
    assert_eq!(
        bodies[1]["prompt_cache_key"],
        json!(key),
        "the key is stable across turns of one conversation"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_cache_key_is_omitted_by_default() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(stateful_options()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_1", "First answer.", 1000)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("one", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert!(
        events.iter().all(|envelope| !matches!(
            &envelope.event,
            SessionEvent::RequestHeader {
                prompt_cache_key: Some(_),
                ..
            }
        )),
        "no prompt cache key is recorded unless the provider opts in"
    );
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 1);
    assert!(
        bodies[0].get("prompt_cache_key").is_none(),
        "the default provider configuration sends no prompt_cache_key"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_previous_response_id_recovers_once_with_full_history() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(stateful_options()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_1", "First answer.", 1000)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::json(
            400,
            json!({"error": {"message": "Previous response not found", "param": "previous_response_id", "code": "previous_response_not_found"}}),
        ),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_2", "Recovered answer.", 1200)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("one", Vec::new()).await?;
    harness.send_message("two", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Complete; 2]);
    let resets = chain_resets(&events);
    assert_eq!(resets.len(), 1);
    assert_eq!(resets[0].0, ChainResetReason::ExpiryRecovery);
    assert_eq!(resets[0].1.as_ref().map(ResponseId::as_ref), Some("resp_1"));
    let chains = chain_rows(&events);
    assert_eq!(chains.len(), 2);
    assert_eq!(chains[0].1.as_ref(), "resp_1");
    assert_eq!(chains[1].1.as_ref(), "resp_2");
    assert_ne!(
        chains[0].0, chains[1].0,
        "expiry recovery starts a new chain"
    );
    let reset_seq = events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::ResponseChainReset { .. } => Some(env.seq),
            _ => None,
        })
        .ok_or("expiry recovery reset event")?;
    let headers = request_header_ids(&events);
    assert_eq!(headers.len(), 3, "initial, expired, and recovery requests");
    let failures = request_failures(&events);
    assert_eq!(
        failures.len(),
        1,
        "the expired request is reported once before recovery"
    );
    assert_eq!(
        failures[0].1, headers[1].1,
        "RequestFailed names the expired request id"
    );
    assert_eq!(failures[0].2, ProviderErrorKind::ExpiredPreviousResponseId);
    assert_eq!(failures[0].3, NonZeroU32::MIN);
    assert!(
        headers[1].0 < failures[0].0 && failures[0].0 < reset_seq,
        "RequestFailed is logged before the expiry reset"
    );
    assert_ne!(
        headers[2].1, headers[1].1,
        "the recovery request uses a fresh request id"
    );
    assert!(
        headers[2].0 > reset_seq,
        "the recovery request header follows the reset"
    );
    assert_eq!(usage_inputs(&events), vec![1000, 1200]);
    assert_eq!(
        stateful_previous_ids(&events),
        vec![None, Some("resp_1".to_owned()), None]
    );
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 3);
    assert_eq!(bodies[1]["previous_response_id"], json!("resp_1"));
    let delta = bodies[1]["input"].as_array().ok_or("expiry delta input")?;
    assert_eq!(delta.len(), 1);
    assert!(bodies[1].to_string().contains("two"));
    assert!(bodies[2].get("previous_response_id").is_none());
    assert_eq!(bodies[2]["store"], json!(true));
    let full = bodies[2]["input"].as_array().ok_or("recovery full input")?;
    assert_eq!(full.len(), 3, "full-history recovery replays both turns");
    let full_text = bodies[2].to_string();
    assert!(full_text.contains("one"));
    assert!(full_text.contains("First answer."));
    assert!(full_text.contains("two"));
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn autodetect_downgrades_after_two_rejected_continuations() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions {
        protocol: ApiProtocol::Responses,
        response_state: ResponseState::Autodetect,
        ..HarnessOptions::default()
    })
    .await?;
    let cache_file = environment.xdg.response_state_cache_file();
    assert!(
        !cache_file.exists(),
        "no detection is recorded before the first expiry"
    );
    let expired = MockResponse::json(
        404,
        json!({"error": {"type": "not_found_error", "code": "model_not_found", "message": "Model not found."}}),
    );
    // The preflight probe uses a nonexistent previous_response_id and is rejected as expired,
    // validating that this provider checks chain state before the real requests start.
    environment.server().push("/v1/responses", expired.clone());
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_1", "First answer.", 1000)),
    );
    // First expiry: ordinary recovery into a new stateful chain, no permanent downgrade yet.
    environment.server().push("/v1/responses", expired.clone());
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_2", "Recovered answer.", 1200)),
    );
    // Second expiry with no successful continuation anywhere: the provider never stores.
    environment.server().push("/v1/responses", expired);
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_3", "Stateless answer.", 1300)),
    );
    // Later turns start stateless straight away.
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_4", "Fourth answer.", 1400)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("one", Vec::new()).await?;
    harness.send_message("two", Vec::new()).await?;
    harness.send_message("three", Vec::new()).await?;
    harness.send_message("four", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Complete; 4]);
    let resets = chain_resets(&events);
    assert_eq!(resets.len(), 2, "two expiries are logged before detection");
    assert!(
        resets
            .iter()
            .all(|reset| reset.0 == ChainResetReason::ExpiryRecovery)
    );
    assert_eq!(resets[0].1.as_ref().map(ResponseId::as_ref), Some("resp_1"));
    assert_eq!(resets[1].1.as_ref().map(ResponseId::as_ref), Some("resp_2"));
    assert_eq!(
        stateful_previous_ids(&events),
        vec![
            None,
            Some("resp_1".to_owned()),
            None,
            Some("resp_2".to_owned()),
        ],
        "the first recovery stays stateful; only the detected downgrade goes stateless"
    );
    assert!(
        events.iter().any(|envelope| matches!(
            &envelope.event,
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::RuntimeNotice { message }
            )) if message.contains("Response state autodetect")
        )),
        "the downgrade is recorded as a durable runtime warning"
    );
    assert!(
        cache_file.is_file(),
        "the detected downgrade is cached for the provider"
    );
    let cached = std::fs::read_to_string(&cache_file)?;
    assert!(cached.contains("\"mock\""), "cache names the provider");
    assert!(
        cached.contains("\"resolved_response_state\": \"stateless\""),
        "cache records the resolved state"
    );
    let bodies = harness.request_json()?;
    assert_eq!(
        bodies.len(),
        7,
        "one validating probe, two continuations, and two recoveries"
    );
    assert_eq!(bodies[2]["previous_response_id"], json!("resp_1"));
    assert_eq!(
        bodies[3]["store"],
        json!(true),
        "the first recovery keeps the provider stateful"
    );
    assert!(bodies[3].get("previous_response_id").is_none());
    assert_eq!(bodies[4]["previous_response_id"], json!("resp_2"));
    assert!(
        bodies[5].get("previous_response_id").is_none(),
        "the detected retry drops chain continuation"
    );
    assert_eq!(bodies[5]["store"], json!(false), "the retry is stateless");
    assert_eq!(
        bodies[5]["input"].as_array().map(Vec::len),
        Some(5),
        "the stateless retry replays the full history"
    );
    assert_eq!(
        bodies[6]["store"],
        json!(false),
        "later turns stay stateless"
    );
    assert!(bodies[6].get("previous_response_id").is_none());
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn autodetect_downgrades_immediately_on_explicit_stateful_rejection() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions {
        protocol: ApiProtocol::Responses,
        response_state: ResponseState::Autodetect,
        ..HarnessOptions::default()
    })
    .await?;
    let cache_file = environment.xdg.response_state_cache_file();
    assert!(
        !cache_file.exists(),
        "no detection is recorded before the provider rejects stateful continuation"
    );
    // Probe first: an unknown previous_response_id validates that the provider checks it.
    environment.server().push(
        "/v1/responses",
        MockResponse::json(
            404,
            json!({"error": {"type": "invalid_request_error", "code": "previous_response_not_found", "param": "previous_response_id", "message": "Previous response not found"}}),
        ),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_1", "First answer.", 1000)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::json(
            400,
            json!({"error": {"message": "llama.cpp does not support 'previous_response_id'.", "type": "invalid_request_error", "code": 400}}),
        ),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_2", "Second answer.", 1100)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_3", "Third answer.", 1200)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("one", Vec::new()).await?;
    harness.send_message("two", Vec::new()).await?;
    harness.send_message("three", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Complete; 3]);
    let resets = chain_resets(&events);
    assert_eq!(resets.len(), 1, "one explicit stateful rejection is logged");
    assert_eq!(resets[0].0, ChainResetReason::StatefulUnsupported);
    assert_eq!(resets[0].1.as_ref().map(ResponseId::as_ref), Some("resp_1"));
    assert_eq!(
        stateful_previous_ids(&events),
        vec![None, Some("resp_1".to_owned())],
        "only the first turn and its rejected continuation are stateful"
    );
    let failures = request_failures(&events);
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].2, ProviderErrorKind::StatefulUnsupported);
    assert!(
        events.iter().any(|envelope| matches!(
            &envelope.event,
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::RuntimeNotice { message }
            )) if message.contains("Response state autodetect")
        )),
        "the downgrade is recorded as a durable runtime warning"
    );
    assert!(cache_file.is_file(), "the detection is cached");
    let cached = std::fs::read_to_string(&cache_file)?;
    assert!(cached.contains("\"resolved_response_state\": \"stateless\""));
    let bodies = harness.request_json()?;
    assert_eq!(
        bodies.len(),
        5,
        "one validating probe, one rejected continuation, and one stateless retry"
    );
    assert_eq!(bodies[2]["previous_response_id"], json!("resp_1"));
    assert_eq!(bodies[3]["store"], json!(false));
    assert!(bodies[3].get("previous_response_id").is_none());
    let full = bodies[3]["input"].to_string();
    assert!(full.contains("one") && full.contains("First answer.") && full.contains("two"));
    assert_eq!(bodies[4]["store"], json!(false));
    assert!(bodies[4].get("previous_response_id").is_none());
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_stateful_unsupported_fails_without_stateless_fallback() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions {
        protocol: ApiProtocol::Responses,
        response_state: ResponseState::Stateful,
        ..HarnessOptions::default()
    })
    .await?;
    let cache_file = environment.xdg.response_state_cache_file();
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_1", "First answer.", 1000)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::json(
            400,
            json!({"error": {"message": "llama.cpp does not support 'previous_response_id'.", "type": "invalid_request_error", "code": 400}}),
        ),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("one", Vec::new()).await?;
    harness.send_message("two", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(
        turn_ends(&events),
        vec![TurnEndReason::Complete, TurnEndReason::Error],
        "explicit stateful mode never falls back automatically"
    );
    let resets = chain_resets(&events);
    assert_eq!(resets.len(), 1);
    assert_eq!(resets[0].0, ChainResetReason::StatefulUnsupported);
    let failures = request_failures(&events);
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].2, ProviderErrorKind::StatefulUnsupported);
    let cached = std::fs::read_to_string(&cache_file)?;
    assert!(
        cached.contains("\"resolved_response_state\": \"stateful\""),
        "explicit mode never records a stateless autodetect result"
    );
    assert_eq!(
        harness.request_json()?.len(),
        2,
        "no stateless retry is sent"
    );
    harness.close().await?;
    Ok(())
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn autodetect_keeps_stateful_after_a_successful_continuation() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions {
        protocol: ApiProtocol::Responses,
        response_state: ResponseState::Autodetect,
        ..HarnessOptions::default()
    })
    .await?;
    let cache_file = environment.xdg.response_state_cache_file();
    let expired = MockResponse::json(
        404,
        json!({"error": {"type": "not_found_error", "code": "model_not_found", "message": "Model not found."}}),
    );
    // Probe first: a missing-model 404 on a continuation is reclassified as expired and
    // validates that this provider checks chain state.
    environment.server().push("/v1/responses", expired.clone());
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse("resp_1", "call_1", "fc_1", "x = 1", 1000)),
    );
    // A continuation that succeeds proves the provider keeps stored responses.
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_2", "First answer.", 1100)),
    );
    // Two later expiries must not downgrade the provider.
    environment.server().push("/v1/responses", expired.clone());
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_3", "Second answer.", 1200)),
    );
    environment.server().push("/v1/responses", expired);
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_4", "Third answer.", 1300)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("one", Vec::new()).await?;
    harness.send_message("two", Vec::new()).await?;
    harness.send_message("three", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Complete; 3]);
    let resets = chain_resets(&events);
    assert_eq!(resets.len(), 2, "each aged-out tip is logged once");
    assert!(
        resets
            .iter()
            .all(|reset| reset.0 == ChainResetReason::ExpiryRecovery)
    );
    assert_eq!(
        stateful_previous_ids(&events),
        vec![
            None,
            Some("resp_1".to_owned()),
            Some("resp_2".to_owned()),
            None,
            Some("resp_3".to_owned()),
            None,
        ],
        "every recovery starts a new stateful chain"
    );
    assert!(
        cache_file.is_file(),
        "the validating probe is cached positively"
    );
    let cached = std::fs::read_to_string(&cache_file)?;
    assert!(
        cached.contains("\"resolved_response_state\": \"stateful\""),
        "a provider that continued a stored response stays stateful"
    );
    assert!(
        !events.iter().any(|envelope| matches!(
            &envelope.event,
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::RuntimeNotice { message }
            )) if message.contains("Response state autodetect")
        )),
        "no autodetect downgrade warning is recorded"
    );
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 7);
    assert_eq!(
        bodies[2]["previous_response_id"],
        json!("resp_1"),
        "the successful continuation carries the chain tip"
    );
    assert_eq!(bodies[3]["store"], json!(true));
    assert_eq!(
        bodies[3]["previous_response_id"],
        json!("resp_2"),
        "the aged-out tip is the second stored response"
    );
    assert_eq!(bodies[4]["store"], json!(true));
    assert!(bodies[4].get("previous_response_id").is_none());
    assert_eq!(bodies[6]["store"], json!(true));
    assert!(bodies[6].get("previous_response_id").is_none());
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn autodetect_probe_ignored_switches_to_stateless_and_caches() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions {
        protocol: ApiProtocol::Responses,
        response_state: ResponseState::Autodetect,
        ..HarnessOptions::default()
    })
    .await?;
    let cache_file = environment.xdg.response_state_cache_file();
    assert!(!cache_file.exists());
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_probe", ".", 3)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_1", "Hello.", 100)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_2", "Again.", 110)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("hello", Vec::new()).await?;
    harness.send_message("again", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Complete; 2]);
    assert!(
        stateful_previous_ids(&events).is_empty(),
        "real requests are stateless after the ignored probe"
    );
    assert_eq!(
        request_header_ids(&events).len(),
        2,
        "the probe is not logged as a request"
    );
    assert_eq!(
        usage_inputs(&events),
        vec![100, 110],
        "probe usage is not logged"
    );
    assert_eq!(
        events
            .iter()
            .filter(|env| matches!(&env.event, SessionEvent::RequestAttempt { .. }))
            .count(),
        2,
        "the probe does not log request attempts"
    );
    assert!(
        chain_resets(&events).is_empty(),
        "there is no existing chain to reset on the first turn"
    );
    assert!(
        events.iter().any(|env| matches!(
            &env.event,
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::RuntimeNotice { message }
            )) if message.contains("Response state autodetect")
                && message.contains("preflight probe")
                && message.contains("ignored")
        )),
        "the probe result is recorded as a durable runtime warning"
    );
    let cached = std::fs::read_to_string(&cache_file)?;
    assert!(cached.contains("\"resolved_response_state\": \"stateless\""));
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 3, "one probe and two stateless requests");
    let probe = &bodies[0];
    assert_eq!(probe["store"], json!(true));
    assert_eq!(probe["max_output_tokens"], json!(1));
    assert!(probe.get("tools").is_none());
    assert_eq!(probe["instructions"], json!("Reply with one period."));
    let probe_previous = probe["previous_response_id"]
        .as_str()
        .ok_or("probe previous_response_id")?;
    assert!(probe_previous.starts_with("resp_harutal_stateful_probe"));
    assert!(probe["input"].to_string().contains("ping"));
    assert_eq!(bodies[1]["store"], json!(false));
    assert!(bodies[1].get("previous_response_id").is_none());
    assert_eq!(bodies[2]["store"], json!(false));
    assert!(bodies[2].get("previous_response_id").is_none());
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn autodetect_probe_validated_caches_stateful_and_uses_stateful() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions {
        protocol: ApiProtocol::Responses,
        response_state: ResponseState::Autodetect,
        ..HarnessOptions::default()
    })
    .await?;
    let cache_file = environment.xdg.response_state_cache_file();
    environment.server().push(
        "/v1/responses",
        MockResponse::json(
            404,
            json!({"error": {"type": "invalid_request_error", "code": "previous_response_not_found", "param": "previous_response_id", "message": "Previous response not found"}}),
        ),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_1", "One.", 100)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_2", "Two.", 110)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("one", Vec::new()).await?;
    harness.send_message("two", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Complete; 2]);
    assert_eq!(
        stateful_previous_ids(&events),
        vec![None, Some("resp_1".to_owned())],
        "the validated provider uses stateful continuation"
    );
    assert_eq!(request_header_ids(&events).len(), 2);
    assert_eq!(usage_inputs(&events), vec![100, 110]);
    let cached = std::fs::read_to_string(&cache_file)?;
    assert!(cached.contains("\"resolved_response_state\": \"stateful\""));
    assert!(
        !events.iter().any(|env| matches!(
            &env.event,
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::RuntimeNotice { message }
            )) if message.contains("Response state autodetect")
        )),
        "a validated provider gets no downgrade warning"
    );
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 3, "one probe and two stateful requests");
    assert!(bodies[0]["previous_response_id"].is_string());
    assert_eq!(bodies[1]["store"], json!(true));
    assert!(bodies[1].get("previous_response_id").is_none());
    assert_eq!(bodies[2]["store"], json!(true));
    assert_eq!(bodies[2]["previous_response_id"], json!("resp_1"));
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn omitted_response_state_defaults_to_autodetect_and_separates_probe_from_first_user_request()
-> HarnessResult<()> {
    let mut environment = HarnessEnvironment::new(HarnessOptions {
        protocol: ApiProtocol::Responses,
        response_state: ResponseState::Autodetect,
        ..HarnessOptions::default()
    })
    .await?;
    let provider_id = ProviderId::try_new("mock".to_owned())?;
    let base_url = environment.config.providers[&provider_id]
        .base_url
        .as_str()
        .to_owned();
    let config_path = environment.workspace.join("omitted-response-state.toml");
    std::fs::write(
        &config_path,
        format!(
            "version = 1\n[agent]\nprovider = \"mock\"\nmodel = \"mock-model\"\n[providers.mock]\nbase_url = \"{base_url}\"\napi = \"responses\"\ncredential = \"credential:offline\"\ntimeout_ms = 5000\nmax_retries = 0\n[providers.mock.models.\"mock-model\"]\nimage_input = true\nreasoning_replay = \"none\"\n"
        ),
    )?;
    let loaded = ConfigStore::new(&config_path).load()?;
    assert_eq!(
        loaded.config().providers[&provider_id].response_state,
        ResponseState::Autodetect,
        "an omitted response_state loads as the autodetect default"
    );
    environment.config = loaded.into_config();
    let cache_file = environment.xdg.response_state_cache_file();
    assert!(
        !cache_file.exists(),
        "cold cache before the first stateful request"
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::json(
            404,
            json!({"error": {"type": "invalid_request_error", "code": "previous_response_not_found", "param": "previous_response_id", "message": "Previous response not found"}}),
        ),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_1", "One.", 100)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("hello", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Complete]);
    assert_eq!(
        request_header_ids(&events).len(),
        1,
        "the probe is not a session request"
    );
    assert_eq!(
        usage_inputs(&events),
        vec![100],
        "probe usage is not logged"
    );
    assert_eq!(stateful_previous_ids(&events), vec![None]);
    let cached = std::fs::read_to_string(&cache_file)?;
    assert!(cached.contains("\"resolved_response_state\": \"stateful\""));
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 2, "one probe and one real request");
    let probe = &bodies[0];
    assert_eq!(probe["store"], json!(true));
    assert_eq!(probe["max_output_tokens"], json!(1));
    assert!(probe.get("tools").is_none());
    assert_eq!(probe["instructions"], json!("Reply with one period."));
    let probe_previous = probe["previous_response_id"]
        .as_str()
        .ok_or("probe previous_response_id")?;
    assert!(probe_previous.starts_with("resp_harutal_stateful_probe"));
    let probe_text = probe["input"].to_string();
    assert!(probe_text.contains("ping"));
    assert!(
        !probe_text.contains("hello"),
        "the probe never carries user content: {probe_text}"
    );
    let first = &bodies[1];
    assert_eq!(first["store"], json!(true));
    assert!(
        first.get("previous_response_id").is_none(),
        "the first real request starts a new stateful chain"
    );
    assert_ne!(first["instructions"], probe["instructions"]);
    let first_text = first["input"].to_string();
    assert!(
        first_text.contains("hello"),
        "the first real request carries the user message: {first_text}"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_stateless_never_probes_or_sends_provider_state() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions {
        protocol: ApiProtocol::Responses,
        response_state: ResponseState::Stateless,
        ..HarnessOptions::default()
    })
    .await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_1", "One.", 100)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_2", "Two.", 110)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("one", Vec::new()).await?;
    harness.send_message("two", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Complete; 2]);
    assert!(chain_resets(&events).is_empty());
    assert_eq!(
        request_header_ids(&events).len(),
        2,
        "explicit stateless sends no probe"
    );
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 2, "explicit stateless sends no probe");
    for body in &bodies {
        assert_eq!(body["store"], json!(false));
        assert!(body.get("previous_response_id").is_none());
        assert!(!body.to_string().contains("resp_harutal_stateful_probe"));
        assert_ne!(body["instructions"], json!("Reply with one period."));
    }
    assert!(bodies[0]["input"].to_string().contains("one"));
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_completions_autodetect_is_inert_and_never_probes() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions {
        protocol: ApiProtocol::ChatCompletions,
        response_state: ResponseState::Autodetect,
        ..HarnessOptions::default()
    })
    .await?;
    environment.server().push(
        "/v1/chat/completions",
        MockResponse::sse(&chat_final_text_sse("One.", 100)),
    );
    environment.server().push(
        "/v1/chat/completions",
        MockResponse::sse(&chat_final_text_sse("Two.", 110)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("one", Vec::new()).await?;
    harness.send_message("two", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Complete; 2]);
    assert_eq!(request_header_ids(&events).len(), 2);
    let captured = harness.captured_requests();
    assert_eq!(captured.len(), 2, "Chat Completions never probes");
    assert!(
        captured
            .iter()
            .all(|request| request.path == "/v1/chat/completions")
    );
    let bodies = harness.request_json()?;
    for body in &bodies {
        assert_eq!(body["store"], json!(false));
        assert!(body.get("previous_response_id").is_none());
        assert!(!body.to_string().contains("resp_harutal_stateful_probe"));
        assert_ne!(
            body["messages"][0]["content"],
            json!("Reply with one period.")
        );
    }
    assert!(bodies[0]["messages"].to_string().contains("one"));
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cached_stateless_fallback_skips_probe_and_starts_stateless() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions {
        protocol: ApiProtocol::Responses,
        response_state: ResponseState::Autodetect,
        ..HarnessOptions::default()
    })
    .await?;
    let provider_id = ProviderId::try_new("mock".to_owned())?;
    let model_id = environment
        .config
        .agent
        .model
        .clone()
        .ok_or("agent model")?;
    let provider = environment.config.providers[&provider_id].clone();
    ResponseStateCache::new(environment.xdg.cache_dir()).record_stateful_unsupported(
        &provider_id,
        &model_id,
        &provider.base_url,
        provider.api,
    )?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_1", "One.", 100)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_2", "Two.", 110)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("one", Vec::new()).await?;
    harness.send_message("two", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Complete; 2]);
    assert_eq!(request_header_ids(&events).len(), 2);
    assert!(chain_resets(&events).is_empty());
    let bodies = harness.request_json()?;
    assert_eq!(
        bodies.len(),
        2,
        "a cached stateless fallback sends no probe"
    );
    for body in &bodies {
        assert_eq!(body["store"], json!(false));
        assert!(body.get("previous_response_id").is_none());
        assert!(!body.to_string().contains("resp_harutal_stateful_probe"));
    }
    assert!(bodies[0]["input"].to_string().contains("one"));
    let cached = std::fs::read_to_string(harness.environment().xdg.response_state_cache_file())?;
    assert!(cached.contains("\"resolved_response_state\": \"stateless\""));
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cached_stateful_validation_skips_probe_and_continues_stateful() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions {
        protocol: ApiProtocol::Responses,
        response_state: ResponseState::Autodetect,
        ..HarnessOptions::default()
    })
    .await?;
    let provider_id = ProviderId::try_new("mock".to_owned())?;
    let model_id = environment
        .config
        .agent
        .model
        .clone()
        .ok_or("agent model")?;
    let provider = environment.config.providers[&provider_id].clone();
    ResponseStateCache::new(environment.xdg.cache_dir()).record_stateful_supported(
        &provider_id,
        &model_id,
        &provider.base_url,
        provider.api,
    )?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_1", "One.", 100)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_2", "Two.", 110)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("one", Vec::new()).await?;
    harness.send_message("two", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Complete; 2]);
    assert_eq!(request_header_ids(&events).len(), 2);
    assert_eq!(
        stateful_previous_ids(&events),
        vec![None, Some("resp_1".to_owned())]
    );
    let bodies = harness.request_json()?;
    assert_eq!(
        bodies.len(),
        2,
        "a cached stateful validation sends no probe"
    );
    assert_eq!(bodies[0]["store"], json!(true));
    assert!(bodies[0].get("previous_response_id").is_none());
    assert_eq!(bodies[1]["store"], json!(true));
    assert_eq!(bodies[1]["previous_response_id"], json!("resp_1"));
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn autodetect_probe_explicit_unsupported_switches_to_stateless() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions {
        protocol: ApiProtocol::Responses,
        response_state: ResponseState::Autodetect,
        ..HarnessOptions::default()
    })
    .await?;
    let cache_file = environment.xdg.response_state_cache_file();
    environment.server().push(
        "/v1/responses",
        MockResponse::json(
            400,
            json!({"error": {"message": "llama.cpp does not support 'previous_response_id'.", "type": "invalid_request_error", "code": 400}}),
        ),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_1", "One.", 100)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_2", "Two.", 110)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("one", Vec::new()).await?;
    harness.send_message("two", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Complete; 2]);
    assert!(stateful_previous_ids(&events).is_empty());
    assert_eq!(request_header_ids(&events).len(), 2);
    assert!(
        events.iter().any(|env| matches!(
            &env.event,
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::RuntimeNotice { message }
            )) if message.contains("Response state autodetect")
                && message.contains("explicitly rejected")
        )),
        "the explicit probe rejection is recorded as a durable warning"
    );
    let cached = std::fs::read_to_string(&cache_file)?;
    assert!(cached.contains("\"resolved_response_state\": \"stateless\""));
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 3, "one probe and two stateless requests");
    assert_eq!(bodies[0]["store"], json!(true));
    assert_eq!(bodies[1]["store"], json!(false));
    assert!(bodies[1].get("previous_response_id").is_none());
    assert_eq!(bodies[2]["store"], json!(false));
    assert!(bodies[2].get("previous_response_id").is_none());
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_stateful_probe_ignored_fails_the_turn() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions {
        protocol: ApiProtocol::Responses,
        response_state: ResponseState::Stateful,
        ..HarnessOptions::default()
    })
    .await?;
    let cache_file = environment.xdg.response_state_cache_file();
    std::fs::remove_file(&cache_file)?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_probe", ".", 3)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let ui_events = harness.send_message("hello", Vec::new()).await?;
    assert!(
        ui_events.iter().any(|event| matches!(
            event,
            UiEvent::Error(message)
                if message.contains("preflight probe") && message.contains("ignored")
        )),
        "explicit stateful reports the ignored probe"
    );
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Error]);
    assert!(
        events.iter().any(|env| matches!(
            &env.event,
            SessionEvent::Diagnostic(SessionDiagnostic::Error(
                DiagnosticError::Runtime { message }
            )) if message.contains("preflight probe")
        )),
        "the failure is recorded as a durable diagnostic error"
    );
    assert!(request_header_ids(&events).is_empty());
    assert!(
        !cache_file.exists(),
        "a failed explicit probe writes no cache"
    );
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 1, "no real request follows the failed probe");
    assert_eq!(bodies[0]["store"], json!(true));
    assert!(bodies[0]["previous_response_id"].is_string());
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_stateful_probe_unsupported_fails_the_turn() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions {
        protocol: ApiProtocol::Responses,
        response_state: ResponseState::Stateful,
        ..HarnessOptions::default()
    })
    .await?;
    let cache_file = environment.xdg.response_state_cache_file();
    std::fs::remove_file(&cache_file)?;
    environment.server().push(
        "/v1/responses",
        MockResponse::json(
            400,
            json!({"error": {"message": "llama.cpp does not support 'previous_response_id'.", "type": "invalid_request_error", "code": 400}}),
        ),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let ui_events = harness.send_message("hello", Vec::new()).await?;
    assert!(
        ui_events.iter().any(|event| matches!(
            event,
            UiEvent::Error(message)
                if message.contains("preflight probe") && message.contains("explicitly rejected")
        )),
        "explicit stateful reports the rejected probe"
    );
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Error]);
    assert!(events.iter().any(|env| matches!(
        &env.event,
        SessionEvent::Diagnostic(SessionDiagnostic::Error(
            DiagnosticError::Runtime { message }
        )) if message.contains("preflight probe")
    )));
    assert!(request_header_ids(&events).is_empty());
    assert!(!cache_file.exists());
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 1);
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_stateful_probe_validated_caches_stateful_and_proceeds() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions {
        protocol: ApiProtocol::Responses,
        response_state: ResponseState::Stateful,
        ..HarnessOptions::default()
    })
    .await?;
    let cache_file = environment.xdg.response_state_cache_file();
    std::fs::remove_file(&cache_file)?;
    environment.server().push(
        "/v1/responses",
        MockResponse::json(
            404,
            json!({"error": {"type": "invalid_request_error", "code": "previous_response_not_found", "param": "previous_response_id", "message": "Previous response not found"}}),
        ),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_1", "One.", 100)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_2", "Two.", 110)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("one", Vec::new()).await?;
    harness.send_message("two", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Complete; 2]);
    assert_eq!(
        stateful_previous_ids(&events),
        vec![None, Some("resp_1".to_owned())]
    );
    let cached = std::fs::read_to_string(&cache_file)?;
    assert!(cached.contains("\"resolved_response_state\": \"stateful\""));
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 3, "one probe and two stateful requests");
    assert_eq!(bodies[0]["max_output_tokens"], json!(1));
    assert!(
        !bodies[0]["input"].to_string().contains("one"),
        "the probe carries only synthetic input"
    );
    assert_eq!(bodies[1]["store"], json!(true));
    assert!(bodies[1].get("previous_response_id").is_none());
    assert!(bodies[1]["input"].to_string().contains("one"));
    assert_eq!(bodies[2]["store"], json!(true));
    assert_eq!(bodies[2]["previous_response_id"], json!("resp_1"));
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_stateful_probe_inconclusive_proceeds_without_cache() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions {
        protocol: ApiProtocol::Responses,
        response_state: ResponseState::Stateful,
        ..HarnessOptions::default()
    })
    .await?;
    let cache_file = environment.xdg.response_state_cache_file();
    std::fs::remove_file(&cache_file)?;
    environment.server().push(
        "/v1/responses",
        MockResponse::json(500, json!({"error": {"message": "probe backend failure"}})),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_1", "One.", 100)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("hello", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Complete]);
    assert!(!cache_file.exists(), "an inconclusive probe caches nothing");
    let bodies = harness.request_json()?;
    assert_eq!(
        bodies.len(),
        2,
        "one inconclusive probe and one stateful request"
    );
    assert_eq!(bodies[1]["store"], json!(true));
    assert!(bodies[1].get("previous_response_id").is_none());
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn autodetect_probe_inconclusive_keeps_stateful_without_cache() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions {
        protocol: ApiProtocol::Responses,
        response_state: ResponseState::Autodetect,
        ..HarnessOptions::default()
    })
    .await?;
    let cache_file = environment.xdg.response_state_cache_file();
    environment.server().push(
        "/v1/responses",
        MockResponse::json(500, json!({"error": {"message": "probe backend failure"}})),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_1", "One.", 100)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("hello", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Complete]);
    assert_eq!(stateful_previous_ids(&events), vec![None]);
    assert!(!cache_file.exists(), "an inconclusive probe caches nothing");
    assert!(
        !events.iter().any(|env| matches!(
            &env.event,
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::RuntimeNotice { message }
            )) if message.contains("Response state autodetect")
        )),
        "an inconclusive probe records no detection warning"
    );
    let bodies = harness.request_json()?;
    assert_eq!(
        bodies.len(),
        2,
        "one inconclusive probe and one stateful request"
    );
    assert_eq!(bodies[1]["store"], json!(true));
    assert!(bodies[1].get("previous_response_id").is_none());
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_during_probe_cancels_turn_without_real_request() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions {
        protocol: ApiProtocol::Responses,
        response_state: ResponseState::Autodetect,
        ..HarnessOptions::default()
    })
    .await?;
    let cache_file = environment.xdg.response_state_cache_file();
    let mut slow = MockResponse::sse(&final_text_sse("resp_probe", ".", 3));
    slow.chunk_delay = Duration::from_secs(5);
    environment.server().push("/v1/responses", slow);
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let stop_future = async {
        loop {
            if !harness.captured_requests().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        harness.stop().await
    };
    let (send_result, stop_result) =
        tokio::join!(harness.send_message("hello", Vec::new()), stop_future);
    let send_events = send_result?;
    assert!(stop_result?.is_empty());
    assert!(
        send_events.iter().any(|event| matches!(
            event,
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::TurnEnd {
                    reason: TurnEndReason::Cancelled,
                    ..
                },
                ..
            })
        )),
        "stopped probe settles the turn cancelled"
    );
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Cancelled]);
    assert!(request_header_ids(&events).is_empty());
    assert!(usage_inputs(&events).is_empty());
    assert!(!cache_file.exists());
    assert_eq!(
        harness.request_json()?.len(),
        1,
        "no real request follows the stopped probe"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_previous_response_id_retry_is_single_attempt() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(stateful_options()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_1", "First answer.", 1000)),
    );
    let expired = MockResponse::json(
        400,
        json!({"error": {"message": "Previous response not found", "param": "previous_response_id", "code": "previous_response_not_found"}}),
    );
    environment.server().push("/v1/responses", expired.clone());
    environment.server().push("/v1/responses", expired);
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("one", Vec::new()).await?;
    harness.send_message("two", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(
        turn_ends(&events),
        vec![TurnEndReason::Complete, TurnEndReason::Error]
    );
    assert_eq!(
        chain_rows(&events).len(),
        1,
        "no chain advances past the expired tip"
    );
    let resets = chain_resets(&events);
    assert_eq!(resets.len(), 1, "expiry recovery is attempted only once");
    assert_eq!(resets[0].0, ChainResetReason::ExpiryRecovery);
    assert_eq!(resets[0].1.as_ref().map(ResponseId::as_ref), Some("resp_1"));
    let reset_seq = events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::ResponseChainReset { .. } => Some(env.seq),
            _ => None,
        })
        .ok_or("expiry recovery reset event")?;
    let headers = request_header_ids(&events);
    assert_eq!(headers.len(), 3, "initial, expired, and retried requests");
    let failures = request_failures(&events);
    assert_eq!(
        failures.len(),
        2,
        "each expired request id is reported once"
    );
    assert_eq!(failures[0].1, headers[1].1);
    assert_eq!(failures[1].1, headers[2].1);
    assert_ne!(failures[0].1, failures[1].1);
    assert!(failures.iter().all(|(_, _, kind, attempts)| {
        *kind == ProviderErrorKind::ExpiredPreviousResponseId && *attempts == NonZeroU32::MIN
    }));
    assert!(
        headers[1].0 < failures[0].0 && failures[0].0 < reset_seq,
        "the failed continuation is reported before the reset"
    );
    assert!(
        reset_seq < headers[2].0 && headers[2].0 < failures[1].0,
        "the failed retry is reported after the reset"
    );
    assert_eq!(usage_inputs(&events), vec![1000]);
    let bodies = harness.request_json()?;
    assert_eq!(
        bodies.len(),
        3,
        "initial request, expired continuation, one full retry"
    );
    assert!(bodies[2].get("previous_response_id").is_none());
    let full = bodies[2]["input"].as_array().ok_or("retry full input")?;
    assert_eq!(full.len(), 3);
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn incomplete_response_does_not_advance_stateful_chain() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(stateful_options()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_1", "First answer.", 1000)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&incomplete_sse("resp_inc", "Partial text", 500)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_3", "Third answer.", 1200)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("one", Vec::new()).await?;
    harness.send_message("two", Vec::new()).await?;
    harness.send_message("three", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(
        turn_ends(&events),
        vec![
            TurnEndReason::Complete,
            TurnEndReason::Error,
            TurnEndReason::Complete
        ]
    );
    let chains = chain_rows(&events);
    assert_eq!(chains.len(), 2);
    assert_eq!(
        chains[0].0, chains[1].0,
        "incomplete stream does not advance or reset the chain"
    );
    assert_eq!(chains[0].1.as_ref(), "resp_1");
    assert_eq!(chains[1].1.as_ref(), "resp_3");
    assert!(chain_resets(&events).is_empty());
    assert_eq!(
        events
            .iter()
            .filter(|env| matches!(env.event, SessionEvent::RequestFailed { .. }))
            .count(),
        1
    );
    assert_eq!(
        blocks_map(&events).len(),
        2,
        "no block is completed for the incomplete step"
    );
    assert!(
        !events.iter().any(|env| match &env.event {
            SessionEvent::AssistantMessage { content, .. } =>
                serde_json::to_string(content).is_ok_and(|text| text.contains("Partial text")),
            _ => false,
        }),
        "partial stream text is never committed"
    );
    assert_eq!(usage_inputs(&events), vec![1000, 1200]);
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 3);
    assert_eq!(bodies[1]["previous_response_id"], json!("resp_1"));
    assert_eq!(
        bodies[2]["previous_response_id"],
        json!("resp_1"),
        "next request continues from the old accepted tip"
    );
    let third = bodies[2].to_string();
    assert!(third.contains("two"));
    assert!(third.contains("three"));
    assert!(!third.contains("Partial text"));
    assert!(!third.contains("resp_inc"));
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_response_does_not_advance_stateful_chain() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(stateful_options()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_1", "First answer.", 1000)),
    );
    environment
        .server()
        .push("/v1/responses", MockResponse::sse(&failed_sse("resp_fail")));
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_3", "Third answer.", 1200)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("one", Vec::new()).await?;
    harness.send_message("two", Vec::new()).await?;
    harness.send_message("three", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(
        turn_ends(&events),
        vec![
            TurnEndReason::Complete,
            TurnEndReason::Error,
            TurnEndReason::Complete
        ]
    );
    let chains = chain_rows(&events);
    assert_eq!(chains.len(), 2);
    assert_eq!(
        chains[0].0, chains[1].0,
        "failed stream does not advance or reset the chain"
    );
    assert_eq!(chains[0].1.as_ref(), "resp_1");
    assert_eq!(chains[1].1.as_ref(), "resp_3");
    assert!(chain_resets(&events).is_empty());
    assert_eq!(
        events
            .iter()
            .filter(|env| matches!(env.event, SessionEvent::RequestFailed { .. }))
            .count(),
        1
    );
    assert_eq!(usage_inputs(&events), vec![1000, 1200]);
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 3);
    assert_eq!(
        bodies[2]["previous_response_id"],
        json!("resp_1"),
        "next request continues from the old accepted tip"
    );
    let third = bodies[2].to_string();
    assert!(third.contains("two"));
    assert!(third.contains("three"));
    assert!(!third.contains("resp_fail"));
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_during_stream_does_not_advance_stateful_chain() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(stateful_options()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_1", "First answer.", 1000)),
    );
    let slow_body = format!(
        "{}{}{}{}",
        sse_frame(
            "response.output_text.delta",
            &json!({"type": "response.output_text.delta", "item_id": "msg_slow", "output_index": 0, "delta": "Partial "}),
        ),
        sse_frame(
            "response.output_text.delta",
            &json!({"type": "response.output_text.delta", "item_id": "msg_slow", "output_index": 0, "delta": "stream"}),
        ),
        sse_frame(
            "response.output_text.delta",
            &json!({"type": "response.output_text.delta", "item_id": "msg_slow", "output_index": 0, "delta": " tail"}),
        ),
        completed_frame("resp_slow", 1000),
    );
    let mut slow = MockResponse::sse(&slow_body);
    slow.chunk_delay = Duration::from_millis(300);
    environment.server().push("/v1/responses", slow);
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_3", "Third answer.", 1200)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("one", Vec::new()).await?;
    let stop_future = async {
        loop {
            if harness.captured_requests().len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        harness.stop().await
    };
    let (send_result, stop_result) =
        tokio::join!(harness.send_message("two", Vec::new()), stop_future);
    let send_events = send_result?;
    assert!(stop_result?.is_empty());
    assert!(
        send_events.iter().any(|event| matches!(
            event,
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::TurnEnd {
                    reason: TurnEndReason::Cancelled,
                    ..
                },
                ..
            })
        )),
        "stopped turn settles cancelled"
    );
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(
        turn_ends(&events),
        vec![TurnEndReason::Complete, TurnEndReason::Cancelled]
    );
    assert_eq!(
        chain_rows(&events).len(),
        1,
        "cancelled stream does not advance the chain"
    );
    assert!(chain_resets(&events).is_empty());
    assert_eq!(
        blocks_map(&events).len(),
        1,
        "no block is completed for the cancelled step"
    );
    assert!(
        !events.iter().any(|env| match &env.event {
            SessionEvent::AssistantMessage { content, .. } =>
                serde_json::to_string(content).is_ok_and(|text| text.contains("Partial")),
            _ => false,
        }),
        "partial stream text is never committed"
    );
    harness.send_message("three", Vec::new()).await?;
    let events = harness.events()?;
    assert_eq!(usage_inputs(&events), vec![1000, 1200]);
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 3);
    assert_eq!(bodies[1]["previous_response_id"], json!("resp_1"));
    assert_eq!(
        bodies[2]["previous_response_id"],
        json!("resp_1"),
        "next request continues from the old accepted tip"
    );
    let third = bodies[2].to_string();
    assert!(third.contains("two"));
    assert!(third.contains("three"));
    assert!(!third.contains("Partial"));
    assert!(!third.contains("First answer."));
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opaque_items_survive_earlier_compaction_and_drop_on_alter_or_origin_change()
-> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse_with_reasoning(
            "resp_0",
            "call_0",
            "fc_0",
            r#"return "b0-output""#,
            1000,
            "rs_0",
            "RS_B0",
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse_with_reasoning(
            "resp_1",
            "call_1",
            "fc_1",
            r#"return "b1-output""#,
            1000,
            "rs_1",
            "RS_B1",
        )),
    );
    let compact_b0 = r#"await tools.context.compact(ranges=[{"from": "block 0", "to": "block 0", "remove_block": True, "summary": "S0"}])
return "compact-done""#;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse("resp_2", "call_2", "fc_2", compact_b0, 1000)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse(
            "resp_3",
            "Done after earlier compaction.",
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse_with_reasoning(
            "resp_4",
            "call_4",
            "fc_4",
            r#"return "b2-output""#,
            1000,
            "rs_4",
            "RS_B2",
        )),
    );
    let drop_b4 = r#"await tools.context.compact(ranges=[{"from": "block 4", "to": "block 4", "drop_tool_results": True}])
return "compact-done""#;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse("resp_5", "call_5", "fc_5", drop_b4, 1000)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_6", "Done after drop.", 1000)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_7", "After origin change.", 1000)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("first turn", Vec::new()).await?;
    harness.send_message("second turn", Vec::new()).await?;
    let mut updated = harness.environment().config.clone();
    updated.agent.system_prompt = "Origin changed prompt.".to_owned();
    updated.validate()?;
    harness.update_settings(updated).await?;
    harness.send_message("third turn", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Complete; 3]);
    assert_eq!(
        compaction_starts(&events),
        vec![
            CompactionTrigger::ModelBlocks,
            CompactionTrigger::ModelBlocks
        ]
    );
    assert_eq!(
        compaction_ends(&events),
        vec![CompactionStatus::Ok, CompactionStatus::Ok]
    );
    let rows = summaries(&events);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "S0");
    assert_eq!(
        rows[0].block_range,
        BlockRange::new(BlockId::new(0), BlockId::new(0))?
    );
    let blocks = blocks_map(&events);
    let prunes: Vec<(Seq, PruneAction)> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionPrune {
                target_seq, action, ..
            } => Some((*target_seq, action.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(prunes.len(), 1);
    let Some(b4) = blocks.get(&BlockId::new(4)) else {
        panic!("b4 must be completed");
    };
    assert_eq!(prunes[0].0, b4.last_seq);
    assert!(matches!(
        &prunes[0].1,
        PruneAction::ToolResultsDropped {
            block_id,
            replacement_text,
        } if *block_id == BlockId::new(4) && replacement_text.contains("tool result dropped")
    ));
    for marker in ["RS_B0", "RS_B1", "RS_B2"] {
        assert!(
            log_contains_provider_marker(&events, marker),
            "durable opaque item {marker} stays in the log"
        );
    }
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 8);
    let after_earlier = bodies[3].to_string();
    assert!(
        after_earlier.contains("RS_B1"),
        "untouched later block keeps its opaque item"
    );
    assert!(
        !after_earlier.contains("RS_B0"),
        "shadowed earlier block loses its opaque item"
    );
    assert!(after_earlier.contains("[summary block 0]"));
    let after_drop = bodies[6].to_string();
    assert!(
        after_drop.contains("RS_B1"),
        "untouched earlier block keeps its opaque item"
    );
    assert!(
        !after_drop.contains("RS_B2"),
        "altered block loses its opaque item"
    );
    assert!(after_drop.contains("tool result dropped"));
    let after_origin = bodies[7].to_string();
    assert!(!after_origin.contains("RS_B0"));
    assert!(!after_origin.contains("RS_B1"));
    assert!(!after_origin.contains("RS_B2"));
    assert!(
        after_origin.contains("Origin changed prompt."),
        "updated system prompt is sent"
    );
    assert_eq!(usage_inputs(&events), vec![1000; 8]);
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovered_block_drops_opaque_provider_items_after_child_crash() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let temp_root = environment
        .workspace
        .parent()
        .ok_or("workspace parent")?
        .to_path_buf();
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse_with_reasoning(
            "resp_crash",
            "Recovered answer.",
            1000,
            "rs_crash",
            "RS_RECOVERED",
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_after", "After recovery.", 1000)),
    );
    let exe = std::env::current_exe()?;
    let mut child = std::process::Command::new(exe)
        .arg("--exact")
        .arg("child_crash_recovered_worker")
        .arg("--nocapture")
        .env("HARUTAL_CD_CHILD", "1")
        .env("HARUTAL_CD_HOME", &temp_root)
        .env("HARUTAL_CD_WORKSPACE", &environment.workspace)
        .env("HARUTAL_CD_SESSION_ID", environment.session_id.to_string())
        .env("HARUTAL_CD_BASE_URL", environment.server().base_url())
        .spawn()?;
    let log = JsonlLog::for_session(&environment.session_dir);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let reached_assistant = loop {
        if let Ok(prefix) = log.read_valid_prefix()
            && prefix
                .events
                .iter()
                .any(|env| matches!(env.event, SessionEvent::AssistantMessage { .. }))
        {
            break true;
        }
        if tokio::time::Instant::now() >= deadline {
            break false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    if !reached_assistant {
        let _kill = child.kill();
        let _wait = child.wait();
        return Err("child never reached the crash barrier".into());
    }
    child.kill()?;
    let status = child.wait()?;
    assert!(!status.success(), "child was killed by a signal");
    let events_before = log.read_valid_prefix()?.events;
    assert!(
        matches!(
            events_before.last().map(|env| &env.event),
            Some(SessionEvent::AssistantMessage { .. })
        ),
        "assistant message is durable before the crash window"
    );
    assert!(
        !events_before.iter().any(|env| matches!(
            env.event,
            SessionEvent::BlockCompleted { .. } | SessionEvent::TurnEnd { .. }
        )),
        "crash window leaves block and turn open"
    );
    assert!(
        log_contains_provider_marker(&events_before, "RS_RECOVERED"),
        "opaque item is durable before recovery"
    );
    let reopened = SessionActor::new(environment.actor_config())?;
    let events_after = log.read_valid_prefix()?.events;
    assert_eq!(
        events_after.len(),
        events_before.len() + 3,
        "recovery appends marker, block completion, and turn end"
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
        "recovery marks the block crash recovered"
    );
    let SessionEvent::BlockCompleted {
        block_id,
        first_seq,
        last_seq,
        chars,
        tool_results,
        ..
    } = appended[1]
    else {
        panic!("recovery completes the block");
    };
    assert_eq!(*block_id, BlockId::new(0));
    let Some(assistant_seq) = events_before.iter().find_map(|env| match &env.event {
        SessionEvent::AssistantMessage { .. } => Some(env.seq),
        _ => None,
    }) else {
        panic!("assistant message has a sequence");
    };
    assert_eq!(*first_seq, assistant_seq);
    assert_eq!(*last_seq, assistant_seq);
    assert_eq!(
        *chars,
        u64::try_from("RS_RECOVERED".chars().count() + "Recovered answer.".chars().count())?
    );
    assert_eq!(*tool_results, 0);
    assert!(matches!(
        appended[2],
        SessionEvent::TurnEnd {
            reason: TurnEndReason::Interrupted,
            ..
        }
    ));
    assert!(
        !appended
            .iter()
            .any(|event| matches!(event, SessionEvent::RuntimeReset { .. })),
        "no program state was lost"
    );
    let harness = environment.into_actor_harness(reopened);
    let follow_up = harness.send_message("after crash", Vec::new()).await?;
    assert!(
        follow_up.iter().any(|event| matches!(
            event,
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::TurnEnd {
                    reason: TurnEndReason::Complete,
                    ..
                },
                ..
            })
        )),
        "follow-up turn completes after recovery"
    );
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(
        turn_ends(&events),
        vec![TurnEndReason::Interrupted, TurnEndReason::Complete]
    );
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::RequestFailed { .. }))
    );
    let bodies = harness.request_json()?;
    assert_eq!(
        bodies.len(),
        2,
        "child crash request plus post-recovery request"
    );
    let after = bodies[1].to_string();
    assert!(
        after.contains("Recovered answer."),
        "recovered canonical assistant text is replayed"
    );
    assert!(after.contains("crash prompt"));
    assert!(after.contains("after crash"));
    assert!(
        !after.contains("RS_RECOVERED"),
        "recovered block drops opaque provider items"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_crash_recovered_worker() -> HarnessResult<()> {
    if std::env::var_os("HARUTAL_CD_CHILD").is_none() {
        return Ok(());
    }
    let home = PathBuf::from(std::env::var_os("HARUTAL_CD_HOME").ok_or("missing HARUTAL_CD_HOME")?);
    let workspace = PathBuf::from(
        std::env::var_os("HARUTAL_CD_WORKSPACE").ok_or("missing HARUTAL_CD_WORKSPACE")?,
    );
    let session_id_text = std::env::var("HARUTAL_CD_SESSION_ID")?;
    let base_url_text = std::env::var("HARUTAL_CD_BASE_URL")?;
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
    sink.barrier().arm(CrashWindow::BeforeBlockCompleted);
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
            text: "crash prompt".to_owned(),
            images: Vec::new(),
        })
        .await?;
    Ok(())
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
async fn stateful_new_input_images_only_on_new_messages() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(stateful_options()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_1", "First image answer.", 1000)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_2", "Follow up answer.", 1000)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_3", "Second image answer.", 1000)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let first_image = UserImageAttachment {
        name: Some("one.png".to_owned()),
        bytes: png_bytes(2, 2, "first-image"),
    };
    let second_image = UserImageAttachment {
        name: Some("two.png".to_owned()),
        bytes: png_bytes(3, 3, "second-image"),
    };
    harness
        .send_message("describe image one", vec![first_image])
        .await?;
    harness.send_message("follow up", Vec::new()).await?;
    harness
        .send_message("second image", vec![second_image])
        .await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Complete; 3]);
    assert_eq!(chain_rows(&events).len(), 3);
    assert_eq!(
        stateful_previous_ids(&events),
        vec![None, Some("resp_1".to_owned()), Some("resp_2".to_owned()),]
    );
    assert!(chain_resets(&events).is_empty());
    assert_eq!(usage_inputs(&events), vec![1000, 1000, 1000]);
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 3);
    let first_input = bodies[0]["input"].as_array().ok_or("first input")?;
    assert_eq!(first_input.len(), 1);
    let first_content = first_input[0]["content"]
        .as_array()
        .ok_or("first content")?;
    assert_eq!(first_content.len(), 3);
    assert_eq!(first_content[0]["type"], json!("input_text"));
    assert_eq!(first_content[0]["text"], json!("describe image one"));
    assert_eq!(first_content[1]["type"], json!("input_image"));
    assert_eq!(
        first_content[2]["type"],
        json!("input_text"),
        "permission notice is an input_text part"
    );
    assert!(
        first_content[2]["text"].as_str().is_some_and(|text| text
            .starts_with("<harutal-runtime>\nActive permission mode: workspace-write",)
            && text.ends_with("\n</harutal-runtime>")),
        "chain start delivers the steady permission mode notice after user content"
    );
    let first_url = first_content[1]["image_url"]
        .as_str()
        .ok_or("first image url")?
        .to_owned();
    assert!(
        first_url.starts_with("data:image/png;base64,"),
        "image is sent as an inline data URL"
    );
    let second_input = bodies[1]["input"].as_array().ok_or("second input")?;
    assert_eq!(
        second_input.len(),
        1,
        "continuation sends only the new user message"
    );
    assert_eq!(bodies[1]["previous_response_id"], json!("resp_1"));
    let second_content = second_input[0]["content"]
        .as_array()
        .ok_or("second content")?;
    assert_eq!(second_content.len(), 1);
    assert_eq!(second_content[0]["type"], json!("input_text"));
    assert_eq!(second_content[0]["text"], json!("follow up"));
    let second_text = bodies[1].to_string();
    assert!(
        !second_text.contains("input_image"),
        "prior image is not resent"
    );
    assert!(
        !second_text.contains("data:image"),
        "prior image bytes are not resent"
    );
    assert!(!second_text.contains(&first_url));
    let third_input = bodies[2]["input"].as_array().ok_or("third input")?;
    assert_eq!(
        third_input.len(),
        1,
        "continuation sends only the new image message"
    );
    assert_eq!(bodies[2]["previous_response_id"], json!("resp_2"));
    let third_content = third_input[0]["content"]
        .as_array()
        .ok_or("third content")?;
    assert_eq!(third_content.len(), 2);
    assert_eq!(third_content[0]["type"], json!("input_text"));
    assert_eq!(third_content[0]["text"], json!("second image"));
    assert_eq!(third_content[1]["type"], json!("input_image"));
    let third_url = third_content[1]["image_url"]
        .as_str()
        .ok_or("third image url")?
        .to_owned();
    assert!(third_url.starts_with("data:image/png;base64,"));
    assert_ne!(first_url, third_url, "new image has its own bytes");
    let third_text = bodies[2].to_string();
    assert!(!third_text.contains(&first_url), "old image is not resent");
    assert!(!third_text.contains("follow up"));
    assert!(!third_text.contains("describe image one"));
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn threshold_retains_newest_block_over_budget_and_folds_summary_whole() -> HarnessResult<()> {
    let mut environment = HarnessEnvironment::new(small_window_options()).await?;
    configure_window(&mut environment, 1_000, 1_000)?;
    let policy = environment.config.compaction.policy()?;
    let thresholds = policy.thresholds.tier_thresholds(10_000, 8_000);
    assert_eq!(thresholds.enforce, 6_000);
    assert_eq!(thresholds.complete, 8_000);
    let huge = "Z".repeat(4_000);
    let huge_code = format!(r#"return "{huge}""#);
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_1",
            "call_1",
            "fc_1",
            r#"return "b0-output""#,
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_2",
            "call_2",
            "fc_2",
            r#"return "b1-output""#,
            1000,
        )),
    );
    let compact_b1 = r#"await tools.context.compact(ranges=[{"from": "block 1", "to": "block 1", "remove_block": True, "summary": "OLD_SUMMARY_MARKER"}])
return "compact-done""#;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse("resp_3", "call_3", "fc_3", compact_b1, 1000)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_4", "call_4", "fc_4", &huge_code, 8_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_summary", "NEW_SUMMARY_MARKER", 2000)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_done", "Done.", 1000)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let ui_events = harness.send_message("threshold prompt", Vec::new()).await?;
    assert!(
        ui_events.iter().any(|event| matches!(
            event,
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::TurnEnd {
                    reason: TurnEndReason::Complete,
                    ..
                },
                ..
            })
        )),
        "threshold turn completes"
    );
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Complete]);
    assert_eq!(
        compaction_starts(&events),
        vec![CompactionTrigger::ModelBlocks, CompactionTrigger::Threshold]
    );
    assert_eq!(
        compaction_ends(&events),
        vec![CompactionStatus::Ok, CompactionStatus::Ok]
    );
    let rows = summaries(&events);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].text, "OLD_SUMMARY_MARKER");
    assert_eq!(
        rows[0].block_range,
        BlockRange::new(BlockId::new(1), BlockId::new(1))?
    );
    let blocks = blocks_map(&events);
    let Some(b0) = blocks.get(&BlockId::new(0)) else {
        panic!("b0 must be completed");
    };
    let Some(b1) = blocks.get(&BlockId::new(1)) else {
        panic!("b1 must be completed");
    };
    let Some(b2) = blocks.get(&BlockId::new(2)) else {
        panic!("b2 must be completed");
    };
    let Some(b3) = blocks.get(&BlockId::new(3)) else {
        panic!("b3 must be completed");
    };
    assert_eq!(rows[0].anchor_seq, b1.first_seq);
    let new_row = &rows[1];
    assert_eq!(new_row.text, "NEW_SUMMARY_MARKER");
    assert_eq!(
        new_row.block_range,
        BlockRange::new(BlockId::new(0), BlockId::new(2))?
    );
    assert_eq!(new_row.anchor_seq, b0.first_seq);
    assert_eq!(
        new_row.chars,
        u64::try_from("NEW_SUMMARY_MARKER".chars().count())?
    );
    let total_chars = b0.chars + rows[0].chars + b2.chars + b3.chars;
    let budget = policy.thresholds.retain_budget(total_chars);
    assert!(
        b3.chars > budget,
        "newest block exceeds the retained-char budget"
    );
    assert_eq!(
        new_row.chars_freed,
        Some(b0.chars + rows[0].chars + b2.chars - new_row.chars)
    );
    assert_block_shadowed(BlockId::new(0), &new_row.shadowed_seqs, &blocks, &events);
    assert_block_shadowed(BlockId::new(1), &new_row.shadowed_seqs, &blocks, &events);
    assert_block_shadowed(BlockId::new(2), &new_row.shadowed_seqs, &blocks, &events);
    assert_block_unshadowed(BlockId::new(3), &new_row.shadowed_seqs, &blocks);
    assert!(
        new_row.shadowed_seqs.contains(&rows[0].event_seq),
        "folded summary event seq is shadowed"
    );
    assert!(new_row.shadowed_seqs.contains(&rows[0].anchor_seq));
    let user_seqs = user_message_seqs(&events);
    assert_eq!(user_seqs.len(), 1);
    assert!(
        !new_row.shadowed_seqs.contains(&user_seqs[0]),
        "protected current prompt is not shadowed"
    );
    assert_eq!(usage_inputs(&events), vec![1000, 1000, 1000, 8000, 1000]);
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 6, "four steps, summarizer, final step");
    assert!(bodies[4].get("tools").is_none(), "summarizer has no tools");
    assert_eq!(bodies[4]["store"], json!(false));
    let instructions = bodies[4]["instructions"]
        .as_str()
        .ok_or("summarizer instructions")?;
    for section in [
        "## Goal",
        "## Constraints & Preferences",
        "## Progress",
        "## Outstanding Work",
        "## Key Decisions",
        "## Next Steps",
        "## Critical Context",
    ] {
        assert!(
            instructions.contains(section),
            "summarizer prompt has section {section}"
        );
    }
    let summary_body = bodies[4].to_string();
    assert!(summary_body.contains("OLD_SUMMARY_MARKER"));
    assert!(summary_body.contains("b0-output"));
    assert!(
        !summary_body.contains("b1-output"),
        "folded summary does not resend original b1 content"
    );
    assert!(
        !summary_body.contains("ZZZZ"),
        "retained newest block is not sent to the summarizer"
    );
    let final_body = bodies[5].to_string();
    assert!(final_body.contains("<compacted-summary>"));
    assert!(final_body.contains("NEW_SUMMARY_MARKER"));
    assert!(final_body.contains("[summary block 0–2]"));
    assert!(final_body.contains("threshold prompt"));
    assert!(
        final_body.contains("ZZZZ"),
        "retained newest block is replayed"
    );
    assert!(!final_body.contains("OLD_SUMMARY_MARKER"));
    assert!(!final_body.contains("b0-output"));
    assert!(!final_body.contains("b1-output"));
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn threshold_retains_live_summary_whole_when_it_fits_budget() -> HarnessResult<()> {
    let mut environment = HarnessEnvironment::new(small_window_options()).await?;
    configure_window(&mut environment, 1_000, 1_000)?;
    let policy = environment.config.compaction.policy()?;
    let huge = "Q".repeat(4_000);
    let huge_code = format!(r#"return "{huge}""#);
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse("resp_1", "call_1", "fc_1", &huge_code, 1000)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_2",
            "call_2",
            "fc_2",
            r#"return "b1-output""#,
            1000,
        )),
    );
    let compact_b1 = r#"await tools.context.compact(ranges=[{"from": "block 1", "to": "block 1", "remove_block": True, "summary": "KEEP_OLD_SUMMARY_MARKER"}])
return "compact-done""#;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse("resp_3", "call_3", "fc_3", compact_b1, 1000)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_4",
            "call_4",
            "fc_4",
            r#"return "b3-output""#,
            8_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_summary", "NEW_SUMMARY_MARKER", 2000)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_done", "Done.", 1000)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("budget prompt", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Complete]);
    assert_eq!(
        compaction_starts(&events),
        vec![CompactionTrigger::ModelBlocks, CompactionTrigger::Threshold]
    );
    assert_eq!(
        compaction_ends(&events),
        vec![CompactionStatus::Ok, CompactionStatus::Ok]
    );
    let rows = summaries(&events);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].text, "KEEP_OLD_SUMMARY_MARKER");
    assert_eq!(
        rows[0].block_range,
        BlockRange::new(BlockId::new(1), BlockId::new(1))?
    );
    let blocks = blocks_map(&events);
    let Some(b0) = blocks.get(&BlockId::new(0)) else {
        panic!("b0 must be completed");
    };
    let Some(b2) = blocks.get(&BlockId::new(2)) else {
        panic!("b2 must be completed");
    };
    let Some(b3) = blocks.get(&BlockId::new(3)) else {
        panic!("b3 must be completed");
    };
    let total_chars = b0.chars + rows[0].chars + b2.chars + b3.chars;
    let budget = policy.thresholds.retain_budget(total_chars);
    assert!(
        b0.chars > budget,
        "summarized block exceeds the retained-char budget"
    );
    let retained_chars = rows[0].chars + b2.chars + b3.chars;
    assert!(
        retained_chars <= budget,
        "retained live summary plus later blocks fit the exact char budget"
    );
    let new_row = &rows[1];
    assert_eq!(new_row.text, "NEW_SUMMARY_MARKER");
    assert_eq!(
        new_row.block_range,
        BlockRange::new(BlockId::new(0), BlockId::new(0))?
    );
    assert_eq!(new_row.anchor_seq, b0.first_seq);
    assert_eq!(new_row.chars_freed, Some(b0.chars - new_row.chars));
    assert_block_shadowed(BlockId::new(0), &new_row.shadowed_seqs, &blocks, &events);
    assert!(
        !new_row.shadowed_seqs.contains(&rows[0].event_seq),
        "retained live summary is not shadowed"
    );
    assert!(!new_row.shadowed_seqs.contains(&rows[0].anchor_seq));
    assert_block_unshadowed(BlockId::new(1), &new_row.shadowed_seqs, &blocks);
    assert_block_unshadowed(BlockId::new(2), &new_row.shadowed_seqs, &blocks);
    assert_block_unshadowed(BlockId::new(3), &new_row.shadowed_seqs, &blocks);
    let user_seqs = user_message_seqs(&events);
    assert!(!new_row.shadowed_seqs.contains(&user_seqs[0]));
    assert_eq!(usage_inputs(&events), vec![1000, 1000, 1000, 8000, 1000]);
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 6, "four steps, summarizer, final step");
    let summary_body = bodies[4].to_string();
    assert!(summary_body.contains("QQQQ"));
    assert!(!summary_body.contains("KEEP_OLD_SUMMARY_MARKER"));
    assert!(!summary_body.contains("b3-output"));
    let final_body = bodies[5].to_string();
    assert!(final_body.contains("<compacted-summary>"));
    assert!(final_body.contains("NEW_SUMMARY_MARKER"));
    assert!(final_body.contains("[summary block 0]"));
    assert!(final_body.contains("KEEP_OLD_SUMMARY_MARKER"));
    assert!(final_body.contains("[summary block 1]"));
    assert!(final_body.contains("b3-output"));
    assert!(!final_body.contains("QQQQ"));
    assert!(!final_body.contains("b1-output"));
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overflow_runs_complete_compaction_then_one_full_history_retry() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(stateful_options()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_1",
            "call_1",
            "fc_1",
            r#"return "b0-output""#,
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_2",
            "call_2",
            "fc_2",
            r#"return "b1-output""#,
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::json(
            400,
            json!({"error": {"message": "too long", "code": "context_length_exceeded"}}),
        ),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_summary", "S", 1000)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse(
            "resp_recovered",
            "Recovered after overflow.",
            1200,
        )),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("Do two steps", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Complete]);
    assert_eq!(
        compaction_starts(&events),
        vec![CompactionTrigger::Overflow]
    );
    assert_eq!(compaction_ends(&events), vec![CompactionStatus::Ok]);
    let rows = summaries(&events);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "S");
    assert_eq!(
        rows[0].block_range,
        BlockRange::new(BlockId::new(0), BlockId::new(0))?
    );
    let blocks = blocks_map(&events);
    let Some(b0) = blocks.get(&BlockId::new(0)) else {
        panic!("b0 must be completed");
    };
    assert_eq!(rows[0].anchor_seq, b0.first_seq);
    assert_block_shadowed(BlockId::new(0), &rows[0].shadowed_seqs, &blocks, &events);
    assert_block_unshadowed(BlockId::new(1), &rows[0].shadowed_seqs, &blocks);
    let resets = chain_resets(&events);
    assert_eq!(resets.len(), 1);
    assert_eq!(resets[0].0, ChainResetReason::Compaction);
    assert_eq!(resets[0].1.as_ref().map(ResponseId::as_ref), Some("resp_2"));
    let chains = chain_rows(&events);
    assert_eq!(chains.len(), 3);
    assert_eq!(chains[0].0, chains[1].0);
    assert_ne!(
        chains[1].0, chains[2].0,
        "overflow compaction starts a new chain"
    );
    assert_eq!(
        stateful_previous_ids(&events),
        vec![
            None,
            Some("resp_1".to_owned()),
            Some("resp_2".to_owned()),
            None,
        ]
    );
    let compaction_start_seq = events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::CompactionStart { .. } => Some(env.seq),
            _ => None,
        })
        .ok_or("overflow compaction start event")?;
    let headers = request_header_ids(&events);
    assert_eq!(
        headers.len(),
        4,
        "two steps, overflow, and retry requests; the summarizer emits no header"
    );
    let failures = request_failures(&events);
    assert_eq!(
        failures.len(),
        1,
        "the overflowed request is reported once before compaction"
    );
    assert_eq!(failures[0].1, headers[2].1);
    assert_eq!(failures[0].2, ProviderErrorKind::ContextOverflow);
    assert_eq!(failures[0].3, NonZeroU32::MIN);
    assert!(
        headers[2].0 < failures[0].0 && failures[0].0 < compaction_start_seq,
        "RequestFailed is logged before overflow compaction starts"
    );
    assert_ne!(
        headers[3].1, headers[2].1,
        "the retry uses a fresh request id"
    );
    assert_eq!(usage_inputs(&events), vec![1000, 1000, 1200]);
    let bodies = harness.request_json()?;
    assert_eq!(
        bodies.len(),
        5,
        "two steps, overflow, summarizer, one retry"
    );
    assert_eq!(bodies[2]["previous_response_id"], json!("resp_2"));
    assert!(bodies[3].get("tools").is_none(), "summarizer has no tools");
    assert_eq!(bodies[3]["store"], json!(false));
    assert!(bodies[3].get("previous_response_id").is_none());
    let summary_body = bodies[3].to_string();
    assert!(summary_body.contains("b0-output"));
    assert!(!summary_body.contains("b1-output"));
    assert!(bodies[4].get("previous_response_id").is_none());
    assert_eq!(bodies[4]["store"], json!(true));
    let full = bodies[4]["input"]
        .as_array()
        .ok_or("overflow retry full input")?;
    assert_eq!(
        full.len(),
        3,
        "retry coalesces user and summary, then assistant call and tool result"
    );
    let retry = bodies[4].to_string();
    assert!(retry.contains("Do two steps"));
    assert!(retry.contains("<compacted-summary>"));
    assert!(retry.contains("[summary block 0]"));
    assert!(retry.contains("b1-output"));
    assert!(!retry.contains("b0-output"));
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_overflow_fails_without_another_retry() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(stateful_options()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_1",
            "call_1",
            "fc_1",
            r#"return "b0-output""#,
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_2",
            "call_2",
            "fc_2",
            r#"return "b1-output""#,
            1000,
        )),
    );
    let overflow = MockResponse::json(
        400,
        json!({"error": {"message": "too long", "code": "context_length_exceeded"}}),
    );
    environment.server().push("/v1/responses", overflow.clone());
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_summary", "S", 1000)),
    );
    environment.server().push("/v1/responses", overflow);
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("Do two steps", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Error]);
    assert_eq!(
        compaction_starts(&events),
        vec![CompactionTrigger::Overflow]
    );
    assert_eq!(compaction_ends(&events), vec![CompactionStatus::Ok]);
    assert_eq!(summaries(&events).len(), 1);
    assert_eq!(
        chain_rows(&events).len(),
        2,
        "the failed retry never advances the chain"
    );
    let compaction_start_seq = events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::CompactionStart { .. } => Some(env.seq),
            _ => None,
        })
        .ok_or("overflow compaction start event")?;
    let headers = request_header_ids(&events);
    assert_eq!(headers.len(), 4, "two steps, overflow, and retry requests");
    let failures = request_failures(&events);
    assert_eq!(
        failures.len(),
        2,
        "the overflow and the failed retry are each reported once"
    );
    assert_eq!(failures[0].1, headers[2].1);
    assert_eq!(failures[1].1, headers[3].1);
    assert_ne!(failures[0].1, failures[1].1);
    assert!(failures.iter().all(|(_, _, kind, attempts)| {
        *kind == ProviderErrorKind::ContextOverflow && *attempts == NonZeroU32::MIN
    }));
    assert!(
        headers[2].0 < failures[0].0
            && failures[0].0 < compaction_start_seq
            && compaction_start_seq < headers[3].0
            && headers[3].0 < failures[1].0,
        "the first failure precedes compaction and the retry failure follows it"
    );
    let resets = chain_resets(&events);
    assert_eq!(resets.len(), 1);
    assert_eq!(resets[0].0, ChainResetReason::Compaction);
    assert_eq!(resets[0].1.as_ref().map(ResponseId::as_ref), Some("resp_2"));
    assert_eq!(usage_inputs(&events), vec![1000, 1000]);
    let bodies = harness.request_json()?;
    assert_eq!(
        bodies.len(),
        5,
        "two steps, overflow, summarizer, one retry"
    );
    assert!(bodies[4].get("previous_response_id").is_none());
    let full = bodies[4]["input"]
        .as_array()
        .ok_or("second overflow retry input")?;
    assert_eq!(full.len(), 3);
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn option_a_escalation_keeps_output_and_triggers_complete_after_two_failures()
-> HarnessResult<()> {
    let mut environment = HarnessEnvironment::new(small_window_options()).await?;
    configure_window(&mut environment, 1_000, 1_000)?;
    let policy = environment.config.compaction.policy()?;
    let thresholds = policy.thresholds.tier_thresholds(10_000, 8_000);
    assert_eq!(thresholds.enforce, 6_000);
    assert_eq!(thresholds.complete, 8_000);
    let oversized_summary = "X".repeat(400);
    let invalid_compact = format!(
        r#"caught = ""
try:
    await tools.context.compact(ranges=[{{"from": "block 0", "to": "block 0", "remove_block": True, "summary": "{oversized_summary}"}}])
except Exception as err:
    caught = str(err)
return "second-output:" + caught"#
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_0",
            "call_0",
            "fc_0",
            r#"return "first-output""#,
            6_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_1",
            "call_1",
            "fc_1",
            &invalid_compact,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_2",
            "call_2",
            "fc_2",
            r#"return "third-output""#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse(
            "resp_summary",
            "ENFORCED_SUMMARY_MARKER",
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_done", "All done.", 1_000)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let ui_events = harness.send_message("Keep working", Vec::new()).await?;
    assert!(
        ui_events.iter().any(|event| matches!(
            event,
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::TurnEnd {
                    reason: TurnEndReason::Complete,
                    ..
                },
                ..
            })
        )),
        "turn completes after escalation"
    );
    assert!(
        !ui_events
            .iter()
            .any(|event| matches!(event, UiEvent::Error(_))),
        "no turn error is reported"
    );
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Complete]);
    let reminders: Vec<(ReminderTier, u64, u64)> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionReminder {
                tier,
                input_tokens,
                effective_input_tokens,
                ..
            } => Some((*tier, *input_tokens, *effective_input_tokens)),
            _ => None,
        })
        .collect();
    assert_eq!(reminders, vec![(ReminderTier::Enforced, 6_000, 8_000)]);
    assert_eq!(reminder_tiers(&events), vec![ReminderTier::Enforced]);
    assert_eq!(
        violation_reasons(&events),
        vec![
            ViolationReason::InvalidCompaction,
            ViolationReason::NoCompaction
        ]
    );
    assert_eq!(
        compaction_starts(&events),
        vec![CompactionTrigger::Threshold]
    );
    assert_eq!(compaction_ends(&events), vec![CompactionStatus::Ok]);
    let rows = summaries(&events);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "ENFORCED_SUMMARY_MARKER");
    let blocks = blocks_map(&events);
    assert_eq!(
        blocks.len(),
        4,
        "every step including failing ones completed a block"
    );
    assert!(
        events.iter().any(|env| matches!(
            &env.event,
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Err(ToolError::Compaction(
                    CompactionError::SummaryNotSmaller { .. }
                )),
                ..
            }
        )),
        "rejected compaction is logged as a typed error"
    );
    let retained_output = events.iter().find_map(|env| match &env.event {
        SessionEvent::ToolResult {
            outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { text }),
            ..
        } if text.contains("second-output") => Some(text.clone()),
        _ => None,
    });
    let Some(retained_output) = retained_output else {
        panic!("failing step output is committed");
    };
    assert!(
        retained_output.contains("SUMMARY_NOT_SMALLER"),
        "caught tool error is retained in the output"
    );
    assert_eq!(usage_inputs(&events), vec![6_000, 1_000, 1_000, 1_000]);
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 5, "three steps, summarizer, final step");
    assert!(
        bodies[1]
            .to_string()
            .contains("Compaction enforcement is active"),
        "enforced reminder is delivered on the next request"
    );
    let third_request = bodies[2].to_string();
    assert!(
        third_request.contains("second-output"),
        "failing step output is delivered to the next model request"
    );
    assert!(third_request.contains("SUMMARY_NOT_SMALLER"));
    assert!(
        third_request.contains("The previous step did not commit a valid context.compact"),
        "enforced violation notice is appended"
    );
    assert!(
        bodies[3].get("tools").is_none(),
        "complete summarizer has no tools"
    );
    let summary_body = bodies[3].to_string();
    assert!(summary_body.contains("first-output"));
    assert!(summary_body.contains("second-output"));
    assert!(!summary_body.contains("third-output"));
    let final_body = bodies[4].to_string();
    assert!(final_body.contains("<compacted-summary>"));
    assert!(final_body.contains("ENFORCED_SUMMARY_MARKER"));
    assert!(
        final_body.contains("third-output"),
        "newest block is retained"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_full_retains_current_prompt_and_newest_block() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_0",
            "call_0",
            "fc_0",
            r#"return "b0-output""#,
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_1",
            "call_1",
            "fc_1",
            r#"return "b1-output""#,
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_2",
            "call_2",
            "fc_2",
            r#"return "b2-output""#,
            1000,
        )),
    );
    let compact_b0_b1 = r#"await tools.context.compact(ranges=[{"from": "block 0", "to": "block 1", "remove_block": True, "summary": "OLD_SUMMARY_MARKER"}])
return "compact-done""#;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_3",
            "call_3",
            "fc_3",
            compact_b0_b1,
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_4", "Turn one done.", 1000)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_5",
            "call_5",
            "fc_5",
            r#"return "b5-output""#,
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_6",
            "call_6",
            "fc_6",
            r#"return "b6-output""#,
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_7", "Turn two done.", 1000)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_s1", "S1_SUMMARY_MARKER", 1000)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_s2", "S2_SUMMARY_MARKER", 1000)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_8", "Turn three done.", 1000)),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("first prompt", Vec::new()).await?;
    harness.send_message("second prompt", Vec::new()).await?;
    let turns_before = harness
        .events()?
        .iter()
        .filter(|env| matches!(env.event, SessionEvent::TurnStart { .. }))
        .count();
    let full_events = harness.full_compaction().await?;
    assert!(
        full_events.iter().any(|event| matches!(
            event,
            UiEvent::CompactionProgress {
                status: CompactionStatus::Ok
            }
        )),
        "manual full reports ok"
    );
    let turns_after_full = harness
        .events()?
        .iter()
        .filter(|env| matches!(env.event, SessionEvent::TurnStart { .. }))
        .count();
    assert_eq!(
        turns_after_full, turns_before,
        "idle full compaction starts no turn"
    );
    harness.send_message("third prompt", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Complete; 3]);
    assert_eq!(
        compaction_starts(&events),
        vec![
            CompactionTrigger::ModelBlocks,
            CompactionTrigger::ManualComplete
        ]
    );
    assert_eq!(
        compaction_ends(&events),
        vec![CompactionStatus::Ok, CompactionStatus::Ok]
    );
    let rows = summaries(&events);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].text, "OLD_SUMMARY_MARKER");
    assert_eq!(
        rows[0].block_range,
        BlockRange::new(BlockId::new(0), BlockId::new(1))?
    );
    let blocks = blocks_map(&events);
    let Some(b0) = blocks.get(&BlockId::new(0)) else {
        panic!("b0 must be completed");
    };
    assert_eq!(rows[0].anchor_seq, b0.first_seq);
    let Some(b2) = blocks.get(&BlockId::new(2)) else {
        panic!("b2 must be completed");
    };
    let Some(b3) = blocks.get(&BlockId::new(3)) else {
        panic!("b3 must be completed");
    };
    let Some(b4) = blocks.get(&BlockId::new(4)) else {
        panic!("b4 must be completed");
    };
    let Some(b5) = blocks.get(&BlockId::new(5)) else {
        panic!("b5 must be completed");
    };
    let Some(b6) = blocks.get(&BlockId::new(6)) else {
        panic!("b6 must be completed");
    };
    let user_seqs = user_message_seqs(&events);
    assert_eq!(user_seqs.len(), 3);
    let first_prompt_seq = user_seqs[0];
    let second_prompt_seq = user_seqs[1];
    let s1 = &rows[1];
    assert_eq!(s1.text, "S1_SUMMARY_MARKER");
    assert_eq!(
        s1.block_range,
        BlockRange::new(BlockId::new(0), BlockId::new(4))?
    );
    assert_eq!(s1.anchor_seq, first_prompt_seq);
    assert_block_shadowed(BlockId::new(0), &s1.shadowed_seqs, &blocks, &events);
    assert_block_shadowed(BlockId::new(1), &s1.shadowed_seqs, &blocks, &events);
    assert_block_shadowed(BlockId::new(2), &s1.shadowed_seqs, &blocks, &events);
    assert_block_shadowed(BlockId::new(3), &s1.shadowed_seqs, &blocks, &events);
    assert_block_shadowed(BlockId::new(4), &s1.shadowed_seqs, &blocks, &events);
    assert_block_unshadowed(BlockId::new(5), &s1.shadowed_seqs, &blocks);
    assert_block_unshadowed(BlockId::new(6), &s1.shadowed_seqs, &blocks);
    assert_block_unshadowed(BlockId::new(7), &s1.shadowed_seqs, &blocks);
    assert!(s1.shadowed_seqs.contains(&first_prompt_seq));
    assert!(s1.shadowed_seqs.contains(&rows[0].event_seq));
    assert!(s1.shadowed_seqs.contains(&rows[0].anchor_seq));
    assert!(!s1.shadowed_seqs.contains(&second_prompt_seq));
    let first_prompt_chars = u64::try_from("first prompt".chars().count())?;
    let s1_removed = rows[0].chars + b2.chars + b3.chars + b4.chars + first_prompt_chars;
    assert_eq!(s1.chars_freed, Some(s1_removed - s1.chars));
    let s2 = &rows[2];
    assert_eq!(s2.text, "S2_SUMMARY_MARKER");
    assert_eq!(
        s2.block_range,
        BlockRange::new(BlockId::new(5), BlockId::new(6))?
    );
    assert_eq!(s2.anchor_seq, b5.first_seq);
    assert!(
        s2.anchor_seq > second_prompt_seq,
        "second span anchors after the current prompt"
    );
    assert_block_shadowed(BlockId::new(5), &s2.shadowed_seqs, &blocks, &events);
    assert_block_shadowed(BlockId::new(6), &s2.shadowed_seqs, &blocks, &events);
    assert_block_unshadowed(BlockId::new(0), &s2.shadowed_seqs, &blocks);
    assert_block_unshadowed(BlockId::new(4), &s2.shadowed_seqs, &blocks);
    assert_block_unshadowed(BlockId::new(7), &s2.shadowed_seqs, &blocks);
    assert!(!s2.shadowed_seqs.contains(&second_prompt_seq));
    assert!(!s2.shadowed_seqs.contains(&rows[0].event_seq));
    let s2_removed = b5.chars + b6.chars;
    assert_eq!(s2.chars_freed, Some(s2_removed - s2.chars));
    assert_eq!(usage_inputs(&events), vec![1000; 9]);
    let bodies = harness.request_json()?;
    assert_eq!(
        bodies.len(),
        11,
        "eight model steps, two summarizers, follow-up step"
    );
    let s1_body = bodies[8].to_string();
    assert!(s1_body.contains("OLD_SUMMARY_MARKER"));
    assert!(s1_body.contains("first prompt"));
    assert!(s1_body.contains("b2-output"));
    assert!(s1_body.contains("Turn one done."));
    assert!(!s1_body.contains("second prompt"));
    assert!(!s1_body.contains("b5-output"));
    assert!(!s1_body.contains("b6-output"));
    let s2_body = bodies[9].to_string();
    assert!(s2_body.contains("b5-output"));
    assert!(s2_body.contains("b6-output"));
    assert!(!s2_body.contains("second prompt"));
    assert!(!s2_body.contains("first prompt"));
    assert!(!s2_body.contains("OLD_SUMMARY_MARKER"));
    assert!(!s2_body.contains("b2-output"));
    assert!(!s2_body.contains("Turn one done."));
    let follow_up = bodies[10].to_string();
    assert!(follow_up.contains("[summary block 0–4]"));
    assert!(follow_up.contains("[summary block 5–6]"));
    assert!(follow_up.contains("second prompt"));
    assert!(follow_up.contains("Turn two done."));
    assert!(follow_up.contains("third prompt"));
    assert!(!follow_up.contains("first prompt"));
    assert!(!follow_up.contains("OLD_SUMMARY_MARKER"));
    assert!(!follow_up.contains("b2-output"));
    assert!(!follow_up.contains("Turn one done."));
    assert!(!follow_up.contains("b5-output"));
    assert!(!follow_up.contains("b6-output"));
    let s1_pos = follow_up
        .find("S1_SUMMARY_MARKER")
        .ok_or("S1 in follow-up")?;
    let prompt_pos = follow_up
        .find("second prompt")
        .ok_or("current prompt in follow-up")?;
    let s2_pos = follow_up
        .find("S2_SUMMARY_MARKER")
        .ok_or("S2 in follow-up")?;
    let newest_pos = follow_up
        .find("Turn two done.")
        .ok_or("newest block in follow-up")?;
    let third_pos = follow_up
        .find("third prompt")
        .ok_or("third prompt in follow-up")?;
    assert!(
        s1_pos < prompt_pos && prompt_pos < s2_pos && s2_pos < newest_pos && newest_pos < third_pos,
        "summary spans stay on their side of the current prompt"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_full_with_no_eligible_content_is_noop_with_no_events() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let initial_events = harness.events()?;
    let empty_result = harness.full_compaction().await;
    assert!(
        matches!(
            empty_result,
            Err(AgentError::Tool(ToolError::Compaction(
                CompactionError::Noop { .. }
            )))
        ),
        "empty session full compaction is a typed noop"
    );
    assert_eq!(harness.events()?, initial_events, "noop appends no events");
    assert!(
        harness.captured_requests().is_empty(),
        "noop makes no provider request"
    );
    harness.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_one", "Only answer.", 1000)),
    );
    let ui_events = harness.send_message("Just answer", Vec::new()).await?;
    assert!(
        ui_events.iter().any(|event| matches!(
            event,
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::TurnEnd {
                    reason: TurnEndReason::Complete,
                    ..
                },
                ..
            })
        )),
        "single final-text turn completes"
    );
    let before_second = harness.events()?;
    assert_eq!(
        blocks_map(&before_second).len(),
        1,
        "single final-text block exists"
    );
    let second_result = harness.full_compaction().await;
    assert!(
        matches!(
            second_result,
            Err(AgentError::Tool(ToolError::Compaction(
                CompactionError::Noop { .. }
            )))
        ),
        "single newest block has no eligible prefix"
    );
    let after_second = harness.events()?;
    assert_eq!(after_second, before_second, "noop appends no events");
    assert!(
        !after_second.iter().any(|env| matches!(
            env.event,
            SessionEvent::CompactionStart { .. }
                | SessionEvent::CompactionEnd { .. }
                | SessionEvent::CompactionSummary { .. }
                | SessionEvent::CompactionPrune { .. }
                | SessionEvent::ResponseChainReset { .. }
        )),
        "noop emits no compaction or chain events"
    );
    assert_eq!(
        harness.captured_requests().len(),
        1,
        "noop makes no summarizer request"
    );
    harness.close().await?;
    Ok(())
}
