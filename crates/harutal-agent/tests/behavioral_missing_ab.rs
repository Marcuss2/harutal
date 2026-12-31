//! Behavioral coverage for reviewer-identified compaction gaps in cases A1, A3(a), A3(c),
//! A4, A6(a), A6(b), A7, B2, and B5 over the real actor, append-only log, Monty runtime, and
//! strict loopback provider.

#[expect(
    dead_code,
    reason = "shared Wave 0 harness exposes helpers used by later behavioral suites"
)]
mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::io;

use common::{ActorHarness, HarnessEnvironment, HarnessOptions, HarnessResult};
use harutal_agent::{
    SessionActor, SessionCommand, SessionCommandHandler as _, UiEvent, UserImageAttachment,
};
use harutal_core::compaction::{ContextStats, SummaryStatsRow};
use harutal_core::content::UserContentPart;
use harutal_core::error::{CompactionError, ToolError};
use harutal_core::events::{
    CompactionStatus, CompactionTrigger, EventEnvelope, ResetReason, SessionEvent, ToolOutcome,
    ToolResultPayload, TurnEndReason,
};
use harutal_core::ids::{BlockId, BlockRange, Seq};
use harutal_core::tools::{ContextRecallOutput, HostToolOutput};
use harutal_llm::test_support::MockResponse;
use harutal_store::jsonl::JsonlLog;
use serde_json::{Value, json};

const APP_RESTART_NOTICE_FRAGMENT: &str = "Python program state was lost (reason: app_restart)";

fn sse_frame(event: &str, data: &Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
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
    sse.push_str(&sse_frame(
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
    ));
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
    sse.push_str(&sse_frame(
        "response.completed",
        &json!({
            "type": "response.completed",
            "response": {
                "id": response_id,
                "status": "completed",
                "usage": {
                    "input_tokens": input_tokens,
                    "output_tokens": 8,
                    "total_tokens": input_tokens + 8,
                },
            },
        }),
    ));
    sse
}

fn png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
    bytes.extend_from_slice(&13u32.to_be_bytes());
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
    bytes.extend_from_slice(&[0, 0, 0, 0]);
    bytes.extend_from_slice(b"IDAT-PAYLOAD");
    bytes
}

fn image_attachment(name: &str, bytes: Vec<u8>) -> UserImageAttachment {
    UserImageAttachment {
        name: Some(name.to_owned()),
        bytes,
    }
}

fn push_tool(environment: &HarnessEnvironment, name: &str, code: &str, input_tokens: u64) {
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            &format!("resp_{name}"),
            &format!("call_{name}"),
            &format!("fc_{name}"),
            code,
            input_tokens,
        )),
    );
}

fn push_final(environment: &HarnessEnvironment, name: &str, text: &str, input_tokens: u64) {
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse(&format!("resp_{name}"), text, input_tokens)),
    );
}

fn push_error(environment: &HarnessEnvironment) {
    environment.server().push(
        "/v1/responses",
        MockResponse::json(
            500,
            json!({"error": {"message": "scripted provider failure", "type": "server_error"}}),
        ),
    );
}

struct BlockRow {
    first_seq: Seq,
    last_seq: Seq,
    chars: u64,
    tool_results: u32,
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
                tool_results,
                ..
            } => Some((
                *block_id,
                BlockRow {
                    first_seq: *first_seq,
                    last_seq: *last_seq,
                    chars: *chars,
                    tool_results: *tool_results,
                },
            )),
            _ => None,
        })
        .collect()
}

struct SummaryRecord {
    event_seq: Seq,
    block_range: BlockRange,
    anchor_seq: Seq,
    shadowed_seqs: Vec<Seq>,
    text: String,
    chars: u64,
}

fn summary_records(events: &[EventEnvelope]) -> Vec<SummaryRecord> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionSummary {
                block_range,
                anchor_seq,
                shadowed_seqs,
                text,
                chars,
                ..
            } => Some(SummaryRecord {
                event_seq: env.seq,
                block_range: *block_range,
                anchor_seq: *anchor_seq,
                shadowed_seqs: shadowed_seqs.clone(),
                text: text.clone(),
                chars: *chars,
            }),
            _ => None,
        })
        .collect()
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

fn compaction_prune_targets(events: &[EventEnvelope]) -> Vec<Seq> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionPrune { target_seq, .. } => Some(*target_seq),
            _ => None,
        })
        .collect()
}

fn compaction_error_events(events: &[EventEnvelope]) -> Vec<(Seq, CompactionError)> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Err(ToolError::Compaction(error)),
                ..
            } => Some((env.seq, error.clone())),
            _ => None,
        })
        .collect()
}

fn context_stats_outputs(events: &[EventEnvelope]) -> Vec<ContextStats> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::ToolResult {
                outcome:
                    ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::ContextStats(
                        stats,
                    ))),
                ..
            } => Some((**stats).clone()),
            _ => None,
        })
        .collect()
}

fn context_compact_stats(events: &[EventEnvelope]) -> Vec<ContextStats> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::ToolResult {
                outcome:
                    ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::ContextCompact(
                        stats,
                    ))),
                ..
            } => Some((**stats).clone()),
            _ => None,
        })
        .collect()
}

fn context_recall_outputs(events: &[EventEnvelope]) -> Vec<ContextRecallOutput> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::ToolResult {
                outcome:
                    ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::ContextRecall(
                        output,
                    ))),
                ..
            } => Some(output.clone()),
            _ => None,
        })
        .collect()
}

fn outer_run_code_result(events: &[EventEnvelope], call_id: &str) -> Option<String> {
    events.iter().find_map(|env| match &env.event {
        SessionEvent::ToolResult {
            call_id: event_call_id,
            outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { text }),
            ..
        } if event_call_id.as_ref() == call_id => Some(text.clone()),
        _ => None,
    })
}

fn user_text(content: &[UserContentPart]) -> String {
    content
        .iter()
        .filter_map(|part| match part {
            UserContentPart::Text { text } => Some(text.as_str()),
            UserContentPart::Image(_) => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn user_message_seq(events: &[EventEnvelope], text: &str) -> Option<Seq> {
    events.iter().find_map(|env| match &env.event {
        SessionEvent::UserMessage { content, .. } if user_text(content) == text => Some(env.seq),
        _ => None,
    })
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

fn input_json(body: &Value) -> String {
    body.get("input").map(Value::to_string).unwrap_or_default()
}

fn count_input_images(value: &Value) -> usize {
    match value {
        Value::Object(fields) => {
            let here =
                usize::from(fields.get("type").and_then(Value::as_str) == Some("input_image"));
            here + fields.values().map(count_input_images).sum::<usize>()
        }
        Value::Array(items) => items.iter().map(count_input_images).sum(),
        _ => 0,
    }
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

fn assert_block_shadowed(
    block_id: BlockId,
    shadowed: &[Seq],
    blocks: &BTreeMap<BlockId, BlockRow>,
    events: &[EventEnvelope],
) {
    let Some(row) = blocks.get(&block_id) else {
        panic!("block {block_id} was not completed");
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
            "shadow closure must include block {block_id} seq {value}"
        );
    }
}

fn assert_block_unshadowed(
    block_id: BlockId,
    shadowed: &[Seq],
    blocks: &BTreeMap<BlockId, BlockRow>,
) {
    let Some(row) = blocks.get(&block_id) else {
        panic!("block {block_id} was not completed");
    };
    for value in row.first_seq.0..=row.last_seq.0 {
        assert!(
            !shadowed.contains(&Seq(value)),
            "shadow closure must not include block {block_id} seq {value}"
        );
    }
}

fn block_seq_set(block_ids: &[u64], blocks: &BTreeMap<BlockId, BlockRow>) -> BTreeSet<Seq> {
    let mut set = BTreeSet::new();
    for block_id in block_ids {
        let id = BlockId::new(*block_id);
        let Some(row) = blocks.get(&id) else {
            panic!("block {id} was not completed");
        };
        for value in row.first_seq.0..=row.last_seq.0 {
            set.insert(Seq(value));
        }
    }
    set
}

fn assert_strict_requests(
    harness: &ActorHarness<SessionActor>,
    expected_requests: usize,
    expected_failures: usize,
) -> HarnessResult<Vec<Value>> {
    assert!(
        harness.server().strict(),
        "strict mock validation must be enabled"
    );
    let requests = harness.captured_requests();
    assert_eq!(
        requests.len(),
        expected_requests,
        "expected one captured request per model step"
    );
    assert!(
        requests
            .iter()
            .all(|request| request.path == "/v1/responses"),
        "all requests use the Responses endpoint"
    );
    let events = harness.events()?;
    let failures = events
        .iter()
        .filter(|env| matches!(env.event, SessionEvent::RequestFailed { .. }))
        .count();
    assert_eq!(
        failures, expected_failures,
        "only scripted provider failures are logged"
    );
    harness.request_json()
}

struct ReopenableHarness {
    environment: HarnessEnvironment,
    actor: tokio::sync::Mutex<SessionActor>,
}

impl ReopenableHarness {
    fn new(environment: HarnessEnvironment) -> HarnessResult<Self> {
        let actor = SessionActor::new(environment.actor_config())?;
        Ok(Self {
            environment,
            actor: tokio::sync::Mutex::new(actor),
        })
    }

    async fn send_message(
        &self,
        text: &str,
        images: Vec<UserImageAttachment>,
    ) -> HarnessResult<Vec<UiEvent>> {
        let mut actor = self.actor.lock().await;
        let events = actor
            .handle(SessionCommand::SendMessage {
                text: text.to_owned(),
                images,
            })
            .await?;
        Ok(events)
    }

    async fn reopen(&self) -> HarnessResult<()> {
        let mut actor = self.actor.lock().await;
        let _closed = actor.handle(SessionCommand::Close).await?;
        let replacement = SessionActor::new(self.environment.actor_config())?;
        *actor = replacement;
        Ok(())
    }

    fn events(&self) -> HarnessResult<Vec<EventEnvelope>> {
        Ok(JsonlLog::for_session(&self.environment.session_dir)
            .read_valid_prefix()?
            .events)
    }

    fn assert_gap_free(&self) -> HarnessResult<()> {
        for (index, event) in self.events()?.iter().enumerate() {
            if event.seq.0 != index as u64 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("sequence gap at {index}: {}", event.seq.0),
                )
                .into());
            }
        }
        Ok(())
    }

    fn request_json(&self) -> HarnessResult<Vec<Value>> {
        Ok(self
            .environment
            .server()
            .captured_requests()
            .iter()
            .map(harutal_llm::test_support::CapturedRequest::json)
            .collect::<Result<Vec<_>, _>>()?)
    }

    fn captured_request_count(&self) -> usize {
        self.environment.server().captured_requests().len()
    }

    async fn close(self) -> HarnessResult<()> {
        {
            let mut actor = self.actor.lock().await;
            let _closed = actor.handle(SessionCommand::Close).await?;
        }
        self.environment.runtime.close().await;
        Ok(())
    }
}

fn assert_reopen_strict_requests(
    harness: &ReopenableHarness,
    expected_requests: usize,
) -> HarnessResult<Vec<Value>> {
    assert!(
        harness.environment.server().strict(),
        "strict mock validation must be enabled"
    );
    assert_eq!(
        harness.captured_request_count(),
        expected_requests,
        "expected one captured request per model step"
    );
    let requests = harness.environment.server().captured_requests();
    assert!(
        requests
            .iter()
            .all(|request| request.path == "/v1/responses"),
        "all requests use the Responses endpoint"
    );
    let events = harness.events()?;
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::RequestFailed { .. })),
        "strict mock accepted every request with HTTP 200"
    );
    harness.request_json()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a1_interior_user_and_runtime_reset_folded_into_summary() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    push_tool(&environment, "a1_0", r#"return "A1-B0-CONTENT""#, 1_000);
    push_tool(&environment, "a1_1", r#"return "A1-B1-CONTENT""#, 1_000);
    push_final(&environment, "a1_2", "A1 turn one done", 1_000);
    push_tool(&environment, "a1_3", r#"return "A1-B3-CONTENT""#, 1_000);
    push_final(&environment, "a1_4", "A1 turn two done", 1_000);
    push_tool(
        &environment,
        "a1_5",
        r#"res = await tools.context.compact(ranges=[{"from": "block 1", "to": "block 3", "remove_block": True, "summary": "A1-S1"}])
return res"#,
        1_000,
    );
    push_final(&environment, "a1_6", "A1 turn three done", 1_000);
    push_final(&environment, "a1_7", "A1 turn four done", 1_000);
    let harness = ReopenableHarness::new(environment)?;
    let turn1 = harness.send_message("U1-A1-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn1, "a1 turn one");
    harness.reopen().await?;
    let turn2 = harness.send_message("U2-A1-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn2, "a1 turn two");
    let turn3 = harness.send_message("U3-A1-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn3, "a1 turn three");
    harness.assert_gap_free()?;
    let bodies = assert_reopen_strict_requests(&harness, 7)?;
    let events = harness.events()?;
    let blocks = blocks_map(&events);
    assert_eq!(blocks.len(), 7, "blocks b0 through b6 after turn three");
    let u1 = user_message_seq(&events, "U1-A1-MARKER")
        .ok_or_else(|| io::Error::other("u1 message present"))?;
    let u2 = user_message_seq(&events, "U2-A1-MARKER")
        .ok_or_else(|| io::Error::other("u2 message present"))?;
    let u3 = user_message_seq(&events, "U3-A1-MARKER")
        .ok_or_else(|| io::Error::other("u3 message present"))?;
    let resets: Vec<Seq> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::RuntimeReset {
                reason: ResetReason::AppRestart,
            } => Some(env.seq),
            _ => None,
        })
        .collect();
    assert_eq!(resets.len(), 1, "one app_restart reset from the reopen");
    let reset_seq = resets[0];
    assert!(
        blocks[&BlockId::new(2)].last_seq < reset_seq,
        "reset follows the turn-one final block"
    );
    assert!(reset_seq < u2, "reset precedes the second user message");
    let summaries = summary_records(&events);
    assert_eq!(summaries.len(), 1, "one compaction summary");
    let summary = &summaries[0];
    assert_eq!(
        summary.block_range,
        BlockRange::new(BlockId::new(1), BlockId::new(3))?,
        "summary covers b1..b3"
    );
    assert_eq!(
        summary.anchor_seq,
        blocks[&BlockId::new(1)].first_seq,
        "summary anchors at the first shadowed event"
    );
    let mut expected = block_seq_set(&[1, 2, 3], &blocks);
    expected.insert(u2);
    expected.insert(reset_seq);
    let expected: Vec<Seq> = expected.into_iter().collect();
    assert_eq!(
        summary.shadowed_seqs, expected,
        "exact closure covers selected blocks, interior user, and reset"
    );
    assert_eq!(
        summary.anchor_seq, expected[0],
        "anchor is the first shadowed event"
    );
    assert!(
        !summary.shadowed_seqs.contains(&u1),
        "first user message is not shadowed"
    );
    assert!(
        !summary.shadowed_seqs.contains(&u3),
        "active user message is not shadowed"
    );
    assert_eq!(
        summary.chars,
        u64::try_from("A1-S1".chars().count())?,
        "summary char count is exact"
    );
    let after = input_json(&bodies[6]);
    assert!(after.contains("U1-A1-MARKER"), "first user message remains");
    assert!(
        after.contains("U3-A1-MARKER"),
        "active user message remains"
    );
    assert!(
        after.contains("[summary block 1–3]"),
        "summary tag appears at the anchor"
    );
    assert!(
        !after.contains("U2-A1-MARKER"),
        "interior user message is not standalone"
    );
    assert!(
        !after.contains(APP_RESTART_NOTICE_FRAGMENT),
        "shadowed reset notice is not projected"
    );
    assert!(after.contains("A1-B0-CONTENT"), "live b0 remains");
    let u1_at = after
        .find("U1-A1-MARKER")
        .ok_or_else(|| io::Error::other("u1 position present"))?;
    let summary_at = after
        .find("A1-S1")
        .ok_or_else(|| io::Error::other("summary position present"))?;
    let u3_at = after
        .find("U3-A1-MARKER")
        .ok_or_else(|| io::Error::other("u3 position present"))?;
    assert!(
        u1_at < summary_at && summary_at < u3_at,
        "summary appears in order between the first and active user messages"
    );
    harness.reopen().await?;
    let turn4 = harness.send_message("U4-A1-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn4, "a1 turn four");
    harness.assert_gap_free()?;
    let bodies = assert_reopen_strict_requests(&harness, 8)?;
    let rebuilt = input_json(&bodies[7]);
    assert!(
        rebuilt.contains("[summary block 1–3]"),
        "rebuilt projection keeps the summary tag"
    );
    assert!(
        !rebuilt.contains("U2-A1-MARKER"),
        "rebuilt projection keeps the interior user shadowed"
    );
    let rebuilt_u1 = rebuilt
        .find("U1-A1-MARKER")
        .ok_or_else(|| io::Error::other("rebuilt u1 position present"))?;
    let rebuilt_summary = rebuilt
        .find("A1-S1")
        .ok_or_else(|| io::Error::other("rebuilt summary position present"))?;
    let rebuilt_u3 = rebuilt
        .find("U3-A1-MARKER")
        .ok_or_else(|| io::Error::other("rebuilt u3 position present"))?;
    let rebuilt_u4 = rebuilt
        .find("U4-A1-MARKER")
        .ok_or_else(|| io::Error::other("rebuilt u4 position present"))?;
    assert!(
        rebuilt_u1 < rebuilt_summary && rebuilt_summary < rebuilt_u3 && rebuilt_u3 < rebuilt_u4,
        "rebuilt projection preserves summary and user ordering"
    );
    let final_events = harness.events()?;
    assert_eq!(
        summary_records(&final_events).len(),
        1,
        "reopen adds no compaction summary"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a3a_leading_summary_not_swallowed_by_later_remove_block() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    push_tool(&environment, "a3a_0", r#"return "A3A-B0-CONTENT""#, 1_000);
    push_tool(&environment, "a3a_1", r#"return "A3A-B1-CONTENT""#, 1_000);
    push_tool(
        &environment,
        "a3a_2",
        r#"res = await tools.context.compact(ranges=[{"from": "block 0", "to": "block 1", "remove_block": True, "summary": "A3A-S1"}])
return res"#,
        1_000,
    );
    push_tool(&environment, "a3a_3", r#"return "A3A-B3-CONTENT""#, 1_000);
    push_tool(&environment, "a3a_4", r#"return "A3A-B4-CONTENT""#, 1_000);
    push_final(&environment, "a3a_5", "A3A turn one done", 1_000);
    push_tool(
        &environment,
        "a3a_6",
        r#"res = await tools.context.compact(ranges=[{"from": "block 3", "to": "block 4", "remove_block": True, "summary": "A3A-S2"}])
return res"#,
        1_000,
    );
    push_final(&environment, "a3a_7", "A3A turn two done", 1_000);
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let turn1 = harness.send_message("U1-A3A-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn1, "a3a turn one");
    let turn2 = harness.send_message("U2-A3A-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn2, "a3a turn two");
    harness.assert_gap_free()?;
    let bodies = assert_strict_requests(&harness, 8, 0)?;
    let events = harness.events()?;
    let blocks = blocks_map(&events);
    assert_eq!(blocks.len(), 8, "blocks b0 through b7");
    let u1 = user_message_seq(&events, "U1-A3A-MARKER")
        .ok_or_else(|| io::Error::other("u1 message present"))?;
    let u2 = user_message_seq(&events, "U2-A3A-MARKER")
        .ok_or_else(|| io::Error::other("u2 message present"))?;
    let summaries = summary_records(&events);
    assert_eq!(summaries.len(), 2, "S1 and S2");
    let s1 = &summaries[0];
    assert_eq!(
        s1.block_range,
        BlockRange::new(BlockId::new(0), BlockId::new(1))?,
        "S1 covers b0..b1"
    );
    assert_eq!(
        s1.anchor_seq,
        blocks[&BlockId::new(0)].first_seq,
        "S1 anchors at b0 while U1 is protected"
    );
    assert!(
        !s1.shadowed_seqs.contains(&u1),
        "protected U1 is not shadowed by S1"
    );
    let s2 = &summaries[1];
    assert_eq!(
        s2.block_range,
        BlockRange::new(BlockId::new(3), BlockId::new(4))?,
        "S2 covers only b3..b4"
    );
    assert_eq!(
        s2.anchor_seq,
        blocks[&BlockId::new(3)].first_seq,
        "S2 anchors at b3"
    );
    let expected_s2: Vec<Seq> = block_seq_set(&[3, 4], &blocks).into_iter().collect();
    assert_eq!(
        s2.shadowed_seqs, expected_s2,
        "S2 shadow closure covers only b3..b4"
    );
    assert!(!s2.shadowed_seqs.contains(&u1), "S2 does not shadow U1");
    assert!(
        !s2.shadowed_seqs.contains(&s1.event_seq),
        "S2 does not shadow the S1 event"
    );
    assert!(
        !s2.shadowed_seqs.contains(&s1.anchor_seq),
        "S2 does not shadow the S1 anchor"
    );
    for seq in &s1.shadowed_seqs {
        assert!(
            !s2.shadowed_seqs.contains(seq),
            "S2 does not shadow S1 closure seq {}",
            seq.0
        );
    }
    assert!(
        !s2.shadowed_seqs.contains(&u2),
        "S2 does not shadow active U2"
    );
    let after = input_json(&bodies[7]);
    assert!(after.contains("U1-A3A-MARKER"), "U1 remains intact");
    assert!(
        after.contains("[summary block 0–1]"),
        "S1 tag remains intact"
    );
    assert!(after.contains("[summary block 3–4]"), "S2 tag appears");
    assert!(after.contains("U2-A3A-MARKER"), "active U2 remains");
    assert!(
        !after.contains("A3A-B3-CONTENT"),
        "b3 content is folded by S2"
    );
    assert!(
        !after.contains("A3A-B4-CONTENT"),
        "b4 content is folded by S2"
    );
    let u1_at = after
        .find("U1-A3A-MARKER")
        .ok_or_else(|| io::Error::other("u1 position present"))?;
    let s1_at = after
        .find("A3A-S1")
        .ok_or_else(|| io::Error::other("s1 position present"))?;
    let s2_at = after
        .find("A3A-S2")
        .ok_or_else(|| io::Error::other("s2 position present"))?;
    assert!(
        u1_at < s1_at && s1_at < s2_at,
        "U1 and S1 appear intact before the new summary"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a3a_steady_state_absorbed_u1_survives_later_remove_block() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    push_tool(&environment, "a3as_0", r#"return "A3AS-B0-CONTENT""#, 1_000);
    push_tool(&environment, "a3as_1", r#"return "A3AS-B1-CONTENT""#, 1_000);
    push_final(&environment, "a3as_2", "A3AS turn one done", 1_000);
    push_tool(
        &environment,
        "a3as_3",
        r#"res = await tools.context.compact(ranges=[{"from": "block 0", "to": "block 1", "remove_block": True, "summary": "A3AS-S1"}])
return res"#,
        1_000,
    );
    push_tool(&environment, "a3as_4", r#"return "A3AS-B4-CONTENT""#, 1_000);
    push_tool(
        &environment,
        "a3as_5",
        r#"res = await tools.context.compact(ranges=[{"from": "block 4", "to": "block 4", "remove_block": True, "summary": "A3AS-S2"}])
return res"#,
        1_000,
    );
    push_final(&environment, "a3as_6", "A3AS turn two done", 1_000);
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let turn1 = harness.send_message("U1-A3AS-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn1, "a3as turn one");
    let turn2 = harness.send_message("U2-A3AS-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn2, "a3as turn two");
    harness.assert_gap_free()?;
    let bodies = assert_strict_requests(&harness, 7, 0)?;
    let events = harness.events()?;
    let blocks = blocks_map(&events);
    assert_eq!(blocks.len(), 7, "blocks b0 through b6");
    let u1 = user_message_seq(&events, "U1-A3AS-MARKER")
        .ok_or_else(|| io::Error::other("u1 message present"))?;
    let u2 = user_message_seq(&events, "U2-A3AS-MARKER")
        .ok_or_else(|| io::Error::other("u2 message present"))?;
    let summaries = summary_records(&events);
    assert_eq!(summaries.len(), 2, "S1 and S2");
    let s1 = &summaries[0];
    assert_eq!(
        s1.block_range,
        BlockRange::new(BlockId::new(0), BlockId::new(1))?,
        "S1 covers b0..b1"
    );
    assert_eq!(s1.anchor_seq, u1, "S1 absorbed U1 and anchors at it");
    let mut expected_s1 = block_seq_set(&[0, 1], &blocks);
    expected_s1.insert(u1);
    assert_eq!(
        s1.shadowed_seqs,
        expected_s1.into_iter().collect::<Vec<_>>(),
        "S1 absorbs U1 with its blocks"
    );
    let s2 = &summaries[1];
    assert_eq!(
        s2.block_range,
        BlockRange::new(BlockId::new(4), BlockId::new(4))?,
        "S2 covers only b4"
    );
    assert_eq!(
        s2.anchor_seq,
        blocks[&BlockId::new(4)].first_seq,
        "S2 anchors at b4"
    );
    let expected_s2: Vec<Seq> = block_seq_set(&[4], &blocks).into_iter().collect();
    assert_eq!(
        s2.shadowed_seqs, expected_s2,
        "S2 shadow closure covers only b4"
    );
    assert!(
        !s2.shadowed_seqs.contains(&u1),
        "S2 does not shadow absorbed U1"
    );
    assert!(
        !s2.shadowed_seqs.contains(&s1.event_seq),
        "S2 does not shadow the live S1 event"
    );
    assert!(
        !s2.shadowed_seqs.contains(&s1.anchor_seq),
        "S2 does not shadow the live S1 anchor"
    );
    for seq in &s1.shadowed_seqs {
        assert!(
            !s2.shadowed_seqs.contains(seq),
            "S2 does not shadow S1 closure seq {}",
            seq.0
        );
    }
    assert!(
        !s1.shadowed_seqs.contains(&u2),
        "S1 does not shadow active U2"
    );
    assert!(
        !s2.shadowed_seqs.contains(&u2),
        "S2 does not shadow active U2"
    );
    let after = input_json(&bodies[6]);
    assert!(
        after.contains("[summary block 0–1]"),
        "S1 remains intact in the steady state"
    );
    assert!(after.contains("[summary block 4]"), "S2 tag appears");
    assert!(
        !after.contains("U1-A3AS-MARKER"),
        "absorbed U1 stays folded"
    );
    assert!(after.contains("U2-A3AS-MARKER"), "active U2 remains");
    let s1_at = after
        .find("A3AS-S1")
        .ok_or_else(|| io::Error::other("s1 position present"))?;
    let s2_at = after
        .find("A3AS-S2")
        .ok_or_else(|| io::Error::other("s2 position present"))?;
    let u2_at = after
        .find("U2-A3AS-MARKER")
        .ok_or_else(|| io::Error::other("u2 position present"))?;
    assert!(
        s1_at < u2_at && u2_at < s2_at,
        "S1 stays before U2 and S2 after it"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a3c_multiple_leading_non_active_user_messages_absorbed_from_b0() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    push_error(&environment);
    push_error(&environment);
    push_tool(&environment, "a3c_0", r#"return "A3C-B0-CONTENT""#, 1_000);
    push_tool(&environment, "a3c_1", r#"return "A3C-B1-CONTENT""#, 1_000);
    push_final(&environment, "a3c_2", "A3C turn three done", 1_000);
    push_tool(
        &environment,
        "a3c_3",
        r#"res = await tools.context.compact(ranges=[{"from": "block 0", "to": "block 1", "remove_block": True, "summary": "A3C-S1"}])
rec = await tools.context.recall(block_id="block 0")
return rec["total_chars"]"#,
        1_000,
    );
    push_final(&environment, "a3c_4", "A3C turn four done", 1_000);
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let _turn1 = harness.send_message("U1-A3C-MARKER", Vec::new()).await?;
    let _turn2 = harness.send_message("U2-A3C-MARKER", Vec::new()).await?;
    let turn3 = harness.send_message("U3-A3C-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn3, "a3c turn three");
    let turn4 = harness.send_message("U4-A3C-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn4, "a3c turn four");
    harness.assert_gap_free()?;
    let bodies = assert_strict_requests(&harness, 7, 2)?;
    let events = harness.events()?;
    assert_eq!(
        turn_end_reasons(&events),
        vec![
            TurnEndReason::Error,
            TurnEndReason::Error,
            TurnEndReason::Complete,
            TurnEndReason::Complete,
        ],
        "two error turns then two complete turns"
    );
    let blocks = blocks_map(&events);
    assert_eq!(blocks.len(), 5, "blocks b0 through b4");
    let u1 = user_message_seq(&events, "U1-A3C-MARKER")
        .ok_or_else(|| io::Error::other("u1 message present"))?;
    let u2 = user_message_seq(&events, "U2-A3C-MARKER")
        .ok_or_else(|| io::Error::other("u2 message present"))?;
    let u3 = user_message_seq(&events, "U3-A3C-MARKER")
        .ok_or_else(|| io::Error::other("u3 message present"))?;
    let u4 = user_message_seq(&events, "U4-A3C-MARKER")
        .ok_or_else(|| io::Error::other("u4 message present"))?;
    let summaries = summary_records(&events);
    assert_eq!(summaries.len(), 1, "one head-absorbing summary");
    let summary = &summaries[0];
    assert_eq!(
        summary.block_range,
        BlockRange::new(BlockId::new(0), BlockId::new(1))?,
        "summary covers b0..b1"
    );
    assert_eq!(summary.anchor_seq, u1, "summary anchors at the earliest U1");
    let mut expected = block_seq_set(&[0, 1], &blocks);
    expected.insert(u1);
    expected.insert(u2);
    expected.insert(u3);
    assert_eq!(
        summary.shadowed_seqs,
        expected.into_iter().collect::<Vec<_>>(),
        "exact closure absorbs every leading non-active user message"
    );
    assert!(
        !summary.shadowed_seqs.contains(&u4),
        "active U4 is not shadowed"
    );
    for text in ["U1-A3C-MARKER", "U2-A3C-MARKER", "U3-A3C-MARKER"] {
        assert!(
            events.iter().any(|env| matches!(&env.event, SessionEvent::UserMessage { content, .. } if user_text(content) == text)),
            "original user message {text} remains in the log"
        );
    }
    assert!(
        events.iter().any(|env| matches!(
            &env.event,
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { text }),
                ..
            } if text.contains("A3C-B0-CONTENT")
        )),
        "original b0 result remains in the log"
    );
    let recalls = context_recall_outputs(&events);
    assert_eq!(recalls.len(), 1, "one context.recall result");
    assert_eq!(recalls[0].block_id, BlockId::new(0), "recall targets b0");
    assert!(
        recalls[0].text.contains("A3C-B0-CONTENT"),
        "recall returns original block text"
    );
    assert!(!recalls[0].truncated, "recall returns the whole block");
    let step_result = outer_run_code_result(&events, "call_a3c_3")
        .ok_or_else(|| io::Error::other("recall step outer result present"))?;
    assert!(
        step_result.contains(&recalls[0].total_chars.to_string()),
        "outer result reports the recalled character count"
    );
    let after = input_json(&bodies[6]);
    assert!(
        after.contains("[summary block 0–1]"),
        "consolidated summary tag appears"
    );
    assert!(after.contains("U4-A3C-MARKER"), "active U4 remains");
    assert!(!after.contains("U1-A3C-MARKER"), "U1 is absorbed");
    assert!(!after.contains("U2-A3C-MARKER"), "U2 is absorbed");
    assert!(!after.contains("U3-A3C-MARKER"), "U3 is absorbed");
    assert!(
        !after.contains("A3C-B0-CONTENT"),
        "b0 content is folded out of the request"
    );
    assert!(
        !after.contains("A3C-B1-CONTENT"),
        "b1 content is folded out of the request"
    );
    assert!(
        after.contains("A3C turn three done"),
        "later live b2 remains"
    );
    let summary_at = after
        .find("A3C-S1")
        .ok_or_else(|| io::Error::other("summary position present"))?;
    let u4_at = after
        .find("U4-A3C-MARKER")
        .ok_or_else(|| io::Error::other("u4 position present"))?;
    assert!(
        summary_at < u4_at,
        "summary precedes the active user message"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a4_head_absorption_includes_leading_final_text_block_and_interior_user()
-> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    push_final(&environment, "a4_0", "A4-B0-FINAL-MARKER", 1_000);
    push_tool(&environment, "a4_1", r#"return "A4-B1-CONTENT""#, 1_000);
    push_final(&environment, "a4_2", "A4-B2-FINAL", 1_000);
    push_tool(
        &environment,
        "a4_3",
        r#"res = await tools.context.compact(ranges=[{"from": "block 0", "to": "block 1", "remove_block": True, "summary": "A4-S1"}])
return res"#,
        1_000,
    );
    push_final(&environment, "a4_4", "A4-B4-FINAL", 1_000);
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let turn1 = harness.send_message("U1-A4-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn1, "a4 turn one");
    let turn2 = harness.send_message("U2-A4-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn2, "a4 turn two");
    let turn3 = harness.send_message("U3-A4-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn3, "a4 turn three");
    harness.assert_gap_free()?;
    let bodies = assert_strict_requests(&harness, 5, 0)?;
    let events = harness.events()?;
    let blocks = blocks_map(&events);
    assert_eq!(blocks.len(), 5, "blocks b0 through b4");
    let u1 = user_message_seq(&events, "U1-A4-MARKER")
        .ok_or_else(|| io::Error::other("u1 message present"))?;
    let u2 = user_message_seq(&events, "U2-A4-MARKER")
        .ok_or_else(|| io::Error::other("u2 message present"))?;
    let u3 = user_message_seq(&events, "U3-A4-MARKER")
        .ok_or_else(|| io::Error::other("u3 message present"))?;
    let summaries = summary_records(&events);
    assert_eq!(summaries.len(), 1, "one head-absorbing summary");
    let summary = &summaries[0];
    assert_eq!(
        summary.block_range,
        BlockRange::new(BlockId::new(0), BlockId::new(1))?,
        "summary covers b0..b1"
    );
    assert_eq!(summary.anchor_seq, u1, "head summary anchors at U1");
    let mut expected = block_seq_set(&[0, 1], &blocks);
    expected.insert(u1);
    expected.insert(u2);
    assert_eq!(
        summary.shadowed_seqs,
        expected.into_iter().collect::<Vec<_>>(),
        "exact closure covers U1, b0, U2, and b1"
    );
    assert!(
        summary
            .shadowed_seqs
            .contains(&blocks[&BlockId::new(0)].first_seq),
        "leading final-text block b0 is shadowed"
    );
    assert!(
        !summary.shadowed_seqs.contains(&u3),
        "active U3 is protected"
    );
    let after = input_json(&bodies[4]);
    assert!(
        after.contains("[summary block 0–1]"),
        "consolidated summary tag appears"
    );
    assert!(after.contains("U3-A4-MARKER"), "active U3 remains");
    assert!(!after.contains("U1-A4-MARKER"), "leading U1 is absorbed");
    assert!(!after.contains("U2-A4-MARKER"), "interior U2 is shadowed");
    assert!(
        !after.contains("A4-B0-FINAL-MARKER"),
        "b0 final text is folded"
    );
    assert!(!after.contains("A4-B1-CONTENT"), "b1 content is folded");
    assert!(after.contains("A4-B2-FINAL"), "b2 remains live");
    let summary_at = after
        .find("A4-S1")
        .ok_or_else(|| io::Error::other("summary position present"))?;
    let u3_at = after
        .find("U3-A4-MARKER")
        .ok_or_else(|| io::Error::other("u3 position present"))?;
    assert!(
        summary_at < u3_at,
        "consolidated summary precedes the active message"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a6a_active_user_immediately_before_b0_stays_unshadowed() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    push_error(&environment);
    push_tool(&environment, "a6a_0", r#"return "A6A-B0-CONTENT""#, 1_000);
    push_tool(&environment, "a6a_1", r#"return "A6A-B1-CONTENT""#, 1_000);
    push_tool(
        &environment,
        "a6a_2",
        r#"res = await tools.context.compact(ranges=[{"from": "block 0", "to": "block 1", "remove_block": True, "summary": "A6A-S1"}])
return res"#,
        1_000,
    );
    push_final(&environment, "a6a_3", "A6A turn two done", 1_000);
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let _turn1 = harness.send_message("U1-A6A-MARKER", Vec::new()).await?;
    let turn2 = harness.send_message("U2-A6A-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn2, "a6a turn two");
    harness.assert_gap_free()?;
    let bodies = assert_strict_requests(&harness, 5, 1)?;
    let events = harness.events()?;
    assert_eq!(
        turn_end_reasons(&events),
        vec![TurnEndReason::Error, TurnEndReason::Complete],
        "first turn errors and second completes"
    );
    let blocks = blocks_map(&events);
    assert_eq!(blocks.len(), 4, "blocks b0 through b3");
    let u1 = user_message_seq(&events, "U1-A6A-MARKER")
        .ok_or_else(|| io::Error::other("u1 message present"))?;
    let u2 = user_message_seq(&events, "U2-A6A-MARKER")
        .ok_or_else(|| io::Error::other("u2 message present"))?;
    let summaries = summary_records(&events);
    assert_eq!(summaries.len(), 1, "one summary");
    let summary = &summaries[0];
    assert_eq!(
        summary.block_range,
        BlockRange::new(BlockId::new(0), BlockId::new(1))?,
        "summary covers b0..b1"
    );
    assert_eq!(
        summary.anchor_seq,
        blocks[&BlockId::new(0)].first_seq,
        "summary starts at b0 after the active user message"
    );
    let expected: Vec<Seq> = block_seq_set(&[0, 1], &blocks).into_iter().collect();
    assert_eq!(
        summary.shadowed_seqs, expected,
        "exact closure covers only b0 and b1"
    );
    assert!(
        !summary.shadowed_seqs.contains(&u2),
        "active U2 immediately before b0 is not shadowed"
    );
    assert!(
        !summary.shadowed_seqs.contains(&u1),
        "errored-turn U1 before protected U2 is not shadowed"
    );
    let after = input_json(&bodies[4]);
    assert!(after.contains("U2-A6A-MARKER"), "active U2 remains");
    assert!(after.contains("[summary block 0–1]"), "summary tag appears");
    assert!(!after.contains("A6A-B0-CONTENT"), "b0 content is folded");
    assert!(!after.contains("A6A-B1-CONTENT"), "b1 content is folded");
    let u2_at = after
        .find("U2-A6A-MARKER")
        .ok_or_else(|| io::Error::other("u2 position present"))?;
    let summary_at = after
        .find("A6A-S1")
        .ok_or_else(|| io::Error::other("summary position present"))?;
    assert!(
        u2_at < summary_at,
        "summary starts after the active user message"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a6b_range_crossing_active_user_rejected_protected_boundary() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    push_tool(&environment, "a6b_0", r#"return "A6B-B0-CONTENT""#, 1_000);
    push_tool(&environment, "a6b_1", r#"return "A6B-B1-CONTENT""#, 1_000);
    push_final(&environment, "a6b_2", "A6B turn one done", 1_000);
    push_tool(&environment, "a6b_3", r#"return "A6B-B3-CONTENT""#, 1_000);
    push_tool(
        &environment,
        "a6b_4",
        r#"out = []
try:
    await tools.context.compact(ranges=[{"from": "block 1", "to": "block 3", "remove_block": True, "summary": "A6B-BAD"}])
except Exception as err:
    out.append(str(err))
return out"#,
        1_000,
    );
    push_final(&environment, "a6b_5", "A6B turn two done", 1_000);
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let turn1 = harness.send_message("U1-A6B-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn1, "a6b turn one");
    let turn2 = harness.send_message("U2-A6B-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn2, "a6b turn two");
    harness.assert_gap_free()?;
    let bodies = assert_strict_requests(&harness, 6, 0)?;
    let events = harness.events()?;
    assert_eq!(
        turn_end_reasons(&events),
        vec![TurnEndReason::Complete, TurnEndReason::Complete],
        "both turns complete"
    );
    let blocks = blocks_map(&events);
    assert_eq!(blocks.len(), 6, "blocks b0 through b5");
    let u2 = user_message_seq(&events, "U2-A6B-MARKER")
        .ok_or_else(|| io::Error::other("u2 message present"))?;
    let errors = compaction_error_events(&events);
    assert_eq!(errors.len(), 1, "one rejected compaction call");
    match &errors[0].1 {
        CompactionError::ProtectedBoundary { protected_seq } => {
            assert_eq!(
                *protected_seq, u2,
                "rejection names the active user message seq"
            );
        }
        other => panic!("expected ProtectedBoundary, got {other:?}"),
    }
    assert!(
        compaction_starts(&events).is_empty(),
        "no compaction/start is appended"
    );
    assert!(
        compaction_ends(&events).is_empty(),
        "no compaction/end is appended"
    );
    assert!(
        summary_records(&events).is_empty(),
        "no compaction/summary is appended"
    );
    assert!(
        compaction_prune_targets(&events).is_empty(),
        "no compaction/prune is appended"
    );
    let step_result = outer_run_code_result(&events, "call_a6b_4")
        .ok_or_else(|| io::Error::other("rejected step outer result present"))?;
    assert!(
        step_result.contains("PROTECTED_BOUNDARY"),
        "program catches the typed PROTECTED_BOUNDARY error"
    );
    let after = input_json(&bodies[5]);
    assert!(after.contains("A6B-B0-CONTENT"), "b0 remains live");
    assert!(after.contains("A6B-B1-CONTENT"), "b1 remains live");
    assert!(after.contains("A6B-B3-CONTENT"), "b3 remains live");
    assert!(after.contains("U2-A6B-MARKER"), "active U2 remains");
    assert!(
        !after.contains("[summary "),
        "rejected compaction projects no summary"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a7_complete_compaction_folds_old_user_images_retains_current_prompt() -> HarnessResult<()>
{
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    push_tool(&environment, "a7_0", r#"return "A7-B0-CONTENT""#, 1_000);
    push_tool(&environment, "a7_1", r#"return "A7-B1-CONTENT""#, 1_000);
    push_tool(
        &environment,
        "a7_2",
        r#"res = await tools.context.compact(ranges=[{"from": "block 0", "to": "block 0", "remove_block": True, "summary": "A7-OLD-SUMMARY"}])
return res"#,
        1_000,
    );
    push_final(&environment, "a7_3", "A7 turn one done", 1_000);
    push_tool(&environment, "a7_4", r#"return "A7-B4-CONTENT""#, 1_000);
    push_tool(&environment, "a7_5", r#"return "A7-B5-CONTENT""#, 1_000);
    push_final(&environment, "a7_6", "A7 turn two done", 1_000);
    push_final(&environment, "a7_summary_a", "A7-NEW-SUMMARY-A", 2_000);
    push_final(&environment, "a7_summary_b", "A7-NEW-SUMMARY-B", 2_000);
    push_final(&environment, "a7_7", "A7 turn three done", 1_000);
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let turn1 = harness
        .send_message(
            "A7-U1-MARKER",
            vec![image_attachment("a7-a.png", png(2, 2))],
        )
        .await?;
    assert_turn_complete(&turn1, "a7 turn one");
    let turn2 = harness
        .send_message(
            "A7-U2-MARKER",
            vec![image_attachment("a7-b.png", png(3, 3))],
        )
        .await?;
    assert_turn_complete(&turn2, "a7 turn two");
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
    let turn3 = harness.send_message("A7-U3-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn3, "a7 turn three");
    harness.assert_gap_free()?;
    let bodies = assert_strict_requests(&harness, 10, 0)?;
    let events = harness.events()?;
    assert_eq!(
        turn_end_reasons(&events),
        vec![TurnEndReason::Complete; 3],
        "three complete turns"
    );
    assert_eq!(
        compaction_starts(&events),
        vec![
            CompactionTrigger::ModelBlocks,
            CompactionTrigger::ManualComplete
        ],
        "model blocks then manual complete compaction"
    );
    assert_eq!(
        compaction_ends(&events),
        vec![CompactionStatus::Ok, CompactionStatus::Ok],
        "both compaction transactions commit ok"
    );
    assert!(
        compaction_prune_targets(&events).is_empty(),
        "folded user images need no separate prune events"
    );
    let blocks = blocks_map(&events);
    assert_eq!(blocks.len(), 8, "blocks b0 through b7");
    let u1 = user_message_seq(&events, "A7-U1-MARKER")
        .ok_or_else(|| io::Error::other("u1 message present"))?;
    let u2 = user_message_seq(&events, "A7-U2-MARKER")
        .ok_or_else(|| io::Error::other("u2 message present"))?;
    let u3 = user_message_seq(&events, "A7-U3-MARKER")
        .ok_or_else(|| io::Error::other("u3 message present"))?;
    let summaries = summary_records(&events);
    assert_eq!(
        summaries.len(),
        3,
        "old summary plus two protected-free spans"
    );
    let old = &summaries[0];
    assert_eq!(old.text, "A7-OLD-SUMMARY", "old summary text");
    assert_eq!(
        old.block_range,
        BlockRange::new(BlockId::new(0), BlockId::new(0))?,
        "old summary covers b0"
    );
    assert_eq!(
        old.anchor_seq,
        blocks[&BlockId::new(0)].first_seq,
        "old summary anchors at b0 while U1 is protected"
    );
    let new_a = &summaries[1];
    assert_eq!(new_a.text, "A7-NEW-SUMMARY-A", "first new summary text");
    assert_eq!(
        new_a.block_range,
        BlockRange::new(BlockId::new(0), BlockId::new(3))?,
        "first new summary covers b0..b3"
    );
    assert_eq!(
        new_a.anchor_seq, u1,
        "first new summary absorbs U1 and anchors at it"
    );
    let mut expected_a: BTreeSet<Seq> = block_seq_set(&[0, 1, 2, 3], &blocks)
        .into_iter()
        .filter(|seq| {
            !events.iter().any(|env| {
                env.seq == *seq
                    && matches!(
                        env.event,
                        SessionEvent::CompactionStart { .. }
                            | SessionEvent::CompactionPrune { .. }
                            | SessionEvent::CompactionSummary { .. }
                            | SessionEvent::CompactionEnd { .. }
                            | SessionEvent::CompactionSummarizer { .. }
                            | SessionEvent::InstructionsSnapshot { .. }
                    )
            })
        })
        .collect();
    expected_a.insert(u1);
    expected_a.insert(old.event_seq);
    expected_a.insert(old.anchor_seq);
    expected_a.extend(old.shadowed_seqs.iter().copied());
    assert_eq!(
        new_a.shadowed_seqs,
        expected_a.into_iter().collect::<Vec<_>>(),
        "first new summary subsumes the old summary and U1"
    );
    assert!(
        !new_a.shadowed_seqs.contains(&u2),
        "first new summary does not shadow the current prompt U2"
    );
    let new_b = &summaries[2];
    assert_eq!(new_b.text, "A7-NEW-SUMMARY-B", "second new summary text");
    assert_eq!(
        new_b.block_range,
        BlockRange::new(BlockId::new(4), BlockId::new(5))?,
        "second new summary covers b4..b5"
    );
    assert_eq!(
        new_b.anchor_seq,
        blocks[&BlockId::new(4)].first_seq,
        "second new summary anchors after the current prompt"
    );
    let expected_b: Vec<Seq> = block_seq_set(&[4, 5], &blocks).into_iter().collect();
    assert_eq!(
        new_b.shadowed_seqs, expected_b,
        "second new summary shadows only b4 and b5"
    );
    assert!(
        !new_b.shadowed_seqs.contains(&u2),
        "second new summary does not shadow the current prompt U2"
    );
    assert_block_unshadowed(BlockId::new(6), &new_b.shadowed_seqs, &blocks);
    assert_block_shadowed(BlockId::new(0), &new_a.shadowed_seqs, &blocks, &events);
    assert_block_shadowed(BlockId::new(1), &new_a.shadowed_seqs, &blocks, &events);
    assert_block_shadowed(BlockId::new(2), &new_a.shadowed_seqs, &blocks, &events);
    assert_block_shadowed(BlockId::new(3), &new_a.shadowed_seqs, &blocks, &events);
    assert_block_shadowed(BlockId::new(4), &new_b.shadowed_seqs, &blocks, &events);
    assert_block_shadowed(BlockId::new(5), &new_b.shadowed_seqs, &blocks, &events);
    let first_summary_body = bodies[7].to_string();
    assert!(
        first_summary_body.contains("A7-U1-MARKER"),
        "first span summarizer input includes U1"
    );
    assert!(
        first_summary_body.contains("A7-B1-CONTENT"),
        "first span summarizer input includes b1"
    );
    assert!(
        !first_summary_body.contains("A7-B4-CONTENT"),
        "first span summarizer input excludes later turn blocks"
    );
    let second_summary_body = bodies[8].to_string();
    assert!(
        second_summary_body.contains("A7-B4-CONTENT"),
        "second span summarizer input includes b4"
    );
    assert!(
        second_summary_body.contains("A7-B5-CONTENT"),
        "second span summarizer input includes b5"
    );
    assert!(
        !second_summary_body.contains("A7-U2-MARKER"),
        "second span summarizer input excludes the protected current prompt"
    );
    let after = input_json(&bodies[9]);
    assert_eq!(
        count_input_images(&bodies[9]),
        1,
        "old user image is folded while the current prompt image remains"
    );
    assert!(after.contains("A7-U2-MARKER"), "current prompt U2 remains");
    assert!(!after.contains("A7-U1-MARKER"), "old U1 message is folded");
    assert!(
        after.contains("[summary block 0–3]"),
        "first consolidated summary tag appears"
    );
    assert!(
        after.contains("[summary block 4–5]"),
        "second consolidated summary tag appears"
    );
    assert!(
        !after.contains("[summary block 0]"),
        "old live summary tag is subsumed"
    );
    assert!(
        !after.contains("A7-OLD-SUMMARY"),
        "old live summary text is subsumed"
    );
    assert!(!after.contains("A7-B0-CONTENT"), "b0 content is folded");
    assert!(!after.contains("A7-B1-CONTENT"), "b1 content is folded");
    assert!(!after.contains("A7-B4-CONTENT"), "b4 content is folded");
    assert!(!after.contains("A7-B5-CONTENT"), "b5 content is folded");
    assert!(
        after.contains("A7 turn two done"),
        "newest complete block b6 is retained"
    );
    assert!(after.contains("A7-U3-MARKER"), "new active U3 appears");
    let summary_a_at = after
        .find("A7-NEW-SUMMARY-A")
        .ok_or_else(|| io::Error::other("summary A position present"))?;
    let u2_at = after
        .find("A7-U2-MARKER")
        .ok_or_else(|| io::Error::other("u2 position present"))?;
    let summary_b_at = after
        .find("A7-NEW-SUMMARY-B")
        .ok_or_else(|| io::Error::other("summary B position present"))?;
    let newest_at = after
        .find("A7 turn two done")
        .ok_or_else(|| io::Error::other("newest block position present"))?;
    let u3_at = after
        .find("A7-U3-MARKER")
        .ok_or_else(|| io::Error::other("u3 position present"))?;
    assert!(
        summary_a_at < u2_at
            && u2_at < summary_b_at
            && summary_b_at < newest_at
            && newest_at < u3_at,
        "spans stay on their side of the current prompt and keep the newest block"
    );
    assert!(
        !new_a.shadowed_seqs.contains(&u3) && !new_b.shadowed_seqs.contains(&u3),
        "active U3 is not shadowed by complete compaction"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b2_summaries_only_merge_has_no_live_block_selected() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    for i in 0..20u64 {
        push_tool(
            &environment,
            &format!("b2_{i}"),
            &format!(r#"return "B2-B{i}-CONTENT""#),
            1_000,
        );
    }
    push_tool(
        &environment,
        "b2_summaries",
        r#"await tools.context.compact(ranges=[{"from": "block 0", "to": "block 9", "remove_block": True, "summary": "S1-B2-MARKER"}])
await tools.context.compact(ranges=[{"from": "block 10", "to": "block 19", "remove_block": True, "summary": "S2-B2-MARKER"}])
return "created""#,
        1_000,
    );
    push_tool(&environment, "b2_late", r#"return "B2-B21-CONTENT""#, 1_000);
    push_final(&environment, "b2_t1", "B2 turn one done", 1_000);
    push_tool(
        &environment,
        "b2_merge",
        r#"await tools.context.compact(ranges=[{"from": "block 0", "to": "block 19", "remove_block": True, "summary": "MERGED-B2"}])
await tools.context.stats(range={"from": "block 0", "to": "block 19"})
return "merged""#,
        1_000,
    );
    push_final(&environment, "b2_t2", "B2 turn two done", 1_000);
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let turn1 = harness.send_message("B2-U1-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn1, "b2 turn one");
    let turn2 = harness.send_message("B2-U2-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn2, "b2 turn two");
    harness.assert_gap_free()?;
    let bodies = assert_strict_requests(&harness, 25, 0)?;
    let events = harness.events()?;
    let blocks = blocks_map(&events);
    assert_eq!(blocks.len(), 25, "blocks b0 through b24");
    let u1 = user_message_seq(&events, "B2-U1-MARKER")
        .ok_or_else(|| io::Error::other("u1 message present"))?;
    let u2 = user_message_seq(&events, "B2-U2-MARKER")
        .ok_or_else(|| io::Error::other("u2 message present"))?;
    let summaries = summary_records(&events);
    assert_eq!(summaries.len(), 3, "S1, S2, and the summaries-only merge");
    let s1 = &summaries[0];
    assert_eq!(s1.text, "S1-B2-MARKER", "S1 text");
    assert_eq!(
        s1.block_range,
        BlockRange::new(BlockId::new(0), BlockId::new(9))?,
        "S1 covers b0..b9"
    );
    assert_eq!(
        s1.anchor_seq,
        blocks[&BlockId::new(0)].first_seq,
        "S1 anchors at b0"
    );
    let expected_s1: Vec<Seq> = block_seq_set(&(0..10).collect::<Vec<_>>(), &blocks)
        .into_iter()
        .collect();
    assert_eq!(s1.shadowed_seqs, expected_s1, "S1 shadows b0..b9");
    assert!(
        !s1.shadowed_seqs.contains(&u1),
        "S1 does not shadow protected U1"
    );
    let s2 = &summaries[1];
    assert_eq!(s2.text, "S2-B2-MARKER", "S2 text");
    assert_eq!(
        s2.block_range,
        BlockRange::new(BlockId::new(10), BlockId::new(19))?,
        "S2 covers b10..b19"
    );
    assert_eq!(
        s2.anchor_seq,
        blocks[&BlockId::new(10)].first_seq,
        "S2 anchors at b10"
    );
    let expected_s2: Vec<Seq> = block_seq_set(&(10..20).collect::<Vec<_>>(), &blocks)
        .into_iter()
        .collect();
    assert_eq!(s2.shadowed_seqs, expected_s2, "S2 shadows b10..b19");
    let merged = &summaries[2];
    assert_eq!(merged.text, "MERGED-B2", "merged summary text");
    assert_eq!(
        merged.block_range,
        BlockRange::new(BlockId::new(0), BlockId::new(19))?,
        "merged summary covers b0..b19"
    );
    assert_eq!(
        merged.anchor_seq, u1,
        "head prefix absorption anchors the merge at U1"
    );
    let mut expected_merged = block_seq_set(&(0..20).collect::<Vec<_>>(), &blocks);
    expected_merged.insert(u1);
    expected_merged.insert(s1.event_seq);
    expected_merged.insert(s2.event_seq);
    assert_eq!(
        merged.shadowed_seqs,
        expected_merged.into_iter().collect::<Vec<_>>(),
        "merge shadows both summaries and their closures"
    );
    assert!(
        !merged.shadowed_seqs.contains(&u2),
        "merge does not shadow active U2"
    );
    assert!(
        merged.shadowed_seqs.contains(&s1.event_seq),
        "S1 event seq is shadowed"
    );
    assert!(
        merged.shadowed_seqs.contains(&s2.event_seq),
        "S2 event seq is shadowed"
    );
    for seq in s1.shadowed_seqs.iter().chain(s2.shadowed_seqs.iter()) {
        assert!(
            merged.shadowed_seqs.contains(seq),
            "merge shadows folded closure seq {}",
            seq.0
        );
    }
    let compact_stats = context_compact_stats(&events);
    assert_eq!(compact_stats.len(), 3, "three context.compact results");
    let merge_stats = &compact_stats[2];
    assert_eq!(
        merge_stats.summaries.count, 1,
        "one live summary after merge"
    );
    assert_eq!(
        merge_stats.summaries.chars, 9,
        "merged summary char total is exact"
    );
    // The block that created S1 and S2 contains their compaction/summary event seqs, but a
    // nested compaction summary event being shadowed does not shadow its creating block. That
    // block (b20) remains live alongside b21 and b22.
    assert_eq!(
        merge_stats.compactable.count, 3,
        "the summary-creating block and later live blocks remain compactable"
    );
    assert_eq!(
        merge_stats.compactable.from(),
        Some(BlockId::new(20)),
        "first live block is b20"
    );
    assert_eq!(
        merge_stats.compactable.to(),
        Some(BlockId::new(22)),
        "last live block is b22"
    );
    assert_eq!(
        merge_stats.last_input_tokens, None,
        "merge invalidates last input tokens"
    );
    let stats_outputs = context_stats_outputs(&events);
    assert_eq!(stats_outputs.len(), 1, "one context.stats result");
    let range = stats_outputs[0]
        .range
        .as_ref()
        .ok_or_else(|| io::Error::other("range stats present"))?;
    assert_eq!(range.from, BlockId::new(0), "range starts at b0");
    assert_eq!(range.to, BlockId::new(19), "range ends at b19");
    assert!(range.blocks.is_empty(), "no live blocks inside b0..b19");
    assert_eq!(range.chars, 0, "range has zero live block chars");
    assert_eq!(
        range.summaries,
        vec![SummaryStatsRow {
            block_range: BlockRange::new(BlockId::new(0), BlockId::new(19))?,
            chars: 9,
            user_sources: vec![u1],
            user_source_count: 1,
            user_sources_truncated: false,
        }],
        "range stats expose the single combined summary row"
    );
    assert_eq!(
        stats_outputs[0].last_input_tokens, None,
        "stats after compaction report null last input tokens"
    );
    let after = input_json(&bodies[24]);
    assert!(
        after.contains("[summary block 0–19]"),
        "merged summary tag appears"
    );
    assert_eq!(
        after.matches("[summary ").count(),
        1,
        "only the merged summary tag is projected"
    );
    assert!(
        !after.contains("[summary block 0–9]"),
        "S1 tag is superseded"
    );
    assert!(
        !after.contains("[summary block 10–19]"),
        "S2 tag is superseded"
    );
    assert!(!after.contains("B2-B0-CONTENT"), "b0 content is folded");
    assert!(!after.contains("B2-B5-CONTENT"), "b5 content is folded");
    assert!(!after.contains("B2-B11-CONTENT"), "b11 content is folded");
    assert!(!after.contains("B2-B19-CONTENT"), "b19 content is folded");
    assert!(after.contains("B2-B21-CONTENT"), "later live block remains");
    assert!(after.contains("B2-U2-MARKER"), "active U2 remains");
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b5_context_stats_range_rows_compactable_null_and_last_input_tokens() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    for i in 0..8u64 {
        push_tool(
            &environment,
            &format!("b5_{i}"),
            &format!(r#"return "B5-B{i}-CONTENT""#),
            1_000,
        );
    }
    push_error(&environment);
    push_tool(
        &environment,
        "b5_stats1",
        r#"st1 = await tools.context.stats()
c1 = await tools.context.compact(ranges=[{"from": "block 0", "to": "block 1", "remove_block": True, "summary": "B5-S1"}])
st2 = await tools.context.stats(range={"from": "block 1", "to": "block 4"})
c2 = await tools.context.compact(ranges=[{"from": "block 2", "to": "block 7", "remove_block": True, "summary": "B5-S2"}])
st3 = await tools.context.stats(range={"from": "block 0", "to": "block 7"})
return "done""#,
        777,
    );
    push_tool(
        &environment,
        "b5_stats2",
        r#"st = await tools.context.stats()
return "done""#,
        1_234,
    );
    push_final(&environment, "b5_t2", "B5 turn two done", 1_000);
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let _turn1 = harness.send_message("B5-U1-MARKER", Vec::new()).await?;
    let turn2 = harness.send_message("B5-U2-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn2, "b5 turn two");
    harness.assert_gap_free()?;
    let bodies = assert_strict_requests(&harness, 12, 1)?;
    let events = harness.events()?;
    assert_eq!(
        turn_end_reasons(&events),
        vec![TurnEndReason::Error, TurnEndReason::Complete],
        "first turn errors and second completes"
    );
    let blocks = blocks_map(&events);
    assert_eq!(blocks.len(), 11, "blocks b0 through b10");
    let u1 = user_message_seq(&events, "B5-U1-MARKER")
        .ok_or_else(|| io::Error::other("u1 message present"))?;
    let summaries = summary_records(&events);
    assert_eq!(summaries.len(), 2, "S1 and S2 remain in the log");
    assert_eq!(summaries[0].text, "B5-S1", "S1 text");
    assert_eq!(
        summaries[0].block_range,
        BlockRange::new(BlockId::new(0), BlockId::new(1))?,
        "S1 covers b0..b1"
    );
    assert_eq!(
        summaries[0].anchor_seq, u1,
        "S1 absorbs the leading non-active U1 and anchors at it"
    );
    assert_eq!(summaries[0].chars, 5, "S1 exact char count");
    let mut expected_s1 = block_seq_set(&[0, 1], &blocks);
    expected_s1.insert(u1);
    assert_eq!(
        summaries[0].shadowed_seqs,
        expected_s1.into_iter().collect::<Vec<_>>(),
        "S1 shadows U1 and b0..b1"
    );
    assert_eq!(summaries[1].text, "B5-S2", "S2 text");
    assert_eq!(
        summaries[1].block_range,
        BlockRange::new(BlockId::new(2), BlockId::new(7))?,
        "S2 covers b2..b7"
    );
    assert_eq!(
        summaries[1].anchor_seq,
        blocks[&BlockId::new(2)].first_seq,
        "S2 anchors at b2"
    );
    assert_eq!(summaries[1].chars, 5, "S2 exact char count");
    let expected_s2: Vec<Seq> = block_seq_set(&[2, 3, 4, 5, 6, 7], &blocks)
        .into_iter()
        .collect();
    assert_eq!(summaries[1].shadowed_seqs, expected_s2, "S2 shadows b2..b7");
    assert!(
        !summaries[1].shadowed_seqs.contains(&summaries[0].event_seq),
        "S2 does not shadow the live S1 event"
    );
    let compact_stats = context_compact_stats(&events);
    assert_eq!(compact_stats.len(), 2, "two context.compact results");
    let first_compact = &compact_stats[0];
    assert_eq!(
        first_compact.last_input_tokens, None,
        "first compaction invalidates last input tokens"
    );
    assert_eq!(
        first_compact.summaries.count, 1,
        "one live summary after S1"
    );
    assert_eq!(first_compact.summaries.chars, 5, "S1 char total");
    assert_eq!(first_compact.compactable.count, 6, "b2..b7 remain live");
    assert_eq!(
        first_compact.compactable.from(),
        Some(BlockId::new(2)),
        "first compactable block is b2"
    );
    assert_eq!(
        first_compact.compactable.to(),
        Some(BlockId::new(7)),
        "last compactable block is b7"
    );
    let second_compact = &compact_stats[1];
    assert_eq!(
        second_compact.last_input_tokens, None,
        "second compaction invalidates last input tokens"
    );
    assert_eq!(
        second_compact.compactable.count, 0,
        "zero live blocks remain inside the compaction call"
    );
    assert_eq!(
        second_compact.compactable.from(),
        None,
        "compactable.from is null with zero live blocks"
    );
    assert_eq!(
        second_compact.compactable.to(),
        None,
        "compactable.to is null with zero live blocks"
    );
    assert_eq!(second_compact.summaries.count, 2, "two live summaries");
    assert_eq!(second_compact.summaries.chars, 10, "combined summary chars");
    let stats_outputs = context_stats_outputs(&events);
    assert_eq!(stats_outputs.len(), 4, "four context.stats results");
    let st1 = &stats_outputs[0];
    assert_eq!(
        st1.last_input_tokens,
        Some(777),
        "exact provider input tokens before compaction"
    );
    assert!(st1.range.is_none(), "no range rows without a range");
    assert_eq!(st1.summaries.count, 0, "no live summary before S1");
    assert_eq!(st1.summaries.chars, 0, "zero summary chars before S1");
    assert_eq!(st1.compactable.count, 8, "eight live blocks before S1");
    assert_eq!(st1.compactable.from(), Some(BlockId::new(0)), "from b0");
    assert_eq!(st1.compactable.to(), Some(BlockId::new(7)), "to b7");
    let st2 = &stats_outputs[1];
    assert_eq!(
        st2.last_input_tokens, None,
        "stats after committed S1 report null last input tokens"
    );
    assert_eq!(st2.summaries.count, 1, "one live summary in range stats");
    assert_eq!(st2.summaries.chars, 5, "S1 char total in range stats");
    assert_eq!(st2.compactable.count, 6, "six live blocks after S1");
    let range = st2
        .range
        .as_ref()
        .ok_or_else(|| io::Error::other("first range stats present"))?;
    assert_eq!(range.from, BlockId::new(1), "range starts at b1");
    assert_eq!(range.to, BlockId::new(4), "range ends at b4");
    let block_ids: Vec<BlockId> = range.blocks.iter().map(|row| row.id).collect();
    assert_eq!(
        block_ids,
        vec![BlockId::new(2), BlockId::new(3), BlockId::new(4)],
        "range block rows cover live blocks b2..b4"
    );
    assert_eq!(
        range.summaries,
        vec![SummaryStatsRow {
            block_range: BlockRange::new(BlockId::new(0), BlockId::new(1))?,
            chars: 5,
            user_sources: vec![u1],
            user_source_count: 1,
            user_sources_truncated: false,
        }],
        "range exposes the intersecting summary row"
    );
    let expected_range_chars = blocks[&BlockId::new(2)].chars
        + blocks[&BlockId::new(3)].chars
        + blocks[&BlockId::new(4)].chars;
    assert_eq!(
        range.chars, expected_range_chars,
        "range char total is exact"
    );
    let expected_range_results = blocks[&BlockId::new(2)].tool_results
        + blocks[&BlockId::new(3)].tool_results
        + blocks[&BlockId::new(4)].tool_results;
    assert_eq!(
        range.tool_results, expected_range_results,
        "range tool result count is exact"
    );
    let st3 = &stats_outputs[2];
    assert_eq!(
        st3.last_input_tokens, None,
        "stats immediately after compaction report null last input tokens"
    );
    assert_eq!(
        st3.compactable.count, 0,
        "zero live blocks remain in post-compaction stats"
    );
    assert_eq!(
        st3.compactable.from(),
        None,
        "post-compaction compactable.from is null"
    );
    assert_eq!(
        st3.compactable.to(),
        None,
        "post-compaction compactable.to is null"
    );
    assert_eq!(st3.summaries.count, 2, "two live summaries after S2");
    assert_eq!(st3.summaries.chars, 10, "combined summary chars after S2");
    let range3 = st3
        .range
        .as_ref()
        .ok_or_else(|| io::Error::other("post-compaction range stats present"))?;
    assert!(range3.blocks.is_empty(), "no live blocks in b0..b7");
    assert_eq!(range3.chars, 0, "range has zero live block chars");
    assert_eq!(range3.tool_results, 0, "range has zero tool results");
    assert_eq!(
        range3.summaries,
        vec![
            SummaryStatsRow {
                block_range: BlockRange::new(BlockId::new(0), BlockId::new(1))?,
                chars: 5,
                user_sources: vec![u1],
                user_source_count: 1,
                user_sources_truncated: false,
            },
            SummaryStatsRow {
                block_range: BlockRange::new(BlockId::new(2), BlockId::new(7))?,
                chars: 5,
                user_sources: Vec::new(),
                user_source_count: 0,
                user_sources_truncated: false,
            },
        ],
        "post-compaction range exposes both summary rows"
    );
    let st4 = &stats_outputs[3];
    assert_eq!(
        st4.last_input_tokens,
        Some(1_234),
        "fresh provider response restores exact input tokens"
    );
    assert_eq!(st4.summaries.count, 2, "two live summaries after S2");
    assert_eq!(st4.summaries.chars, 10, "combined summary chars");
    assert_eq!(
        st4.compactable.count, 1,
        "only the previous step block is live"
    );
    assert_eq!(st4.compactable.from(), Some(BlockId::new(8)), "from b8");
    assert_eq!(st4.compactable.to(), Some(BlockId::new(8)), "to b8");
    let after = input_json(&bodies[10]);
    assert!(
        after.contains("[summary block 0–1]"),
        "S1 tag remains after S2"
    );
    assert!(
        after.contains("[summary block 2–7]"),
        "S2 tag appears after compaction"
    );
    assert!(after.contains("B5-U2-MARKER"), "active U2 remains");
    assert!(!after.contains("B5-B0-CONTENT"), "b0 content is folded");
    assert!(!after.contains("B5-B2-CONTENT"), "b2 content is folded");
    assert!(!after.contains("B5-B7-CONTENT"), "b7 content is folded");
    harness.close().await?;
    Ok(())
}
