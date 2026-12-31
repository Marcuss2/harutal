//! M6 Wave 1B long-session compaction and stateful Responses stress audit.
//!
//! Drives a 200-block, multi-turn, image-heavy coding session through the real actor, Monty
//! runtime, strict loopback provider, and append-only store. The session crosses every
//! compaction tier (0.40 soft, 0.50 hard, 0.60 Option A violation + recovery, 0.80 complete),
//! performs multiple summary merges, exercises `from == "block 0"` head absorption with an
//! `AGENTS.md` edit/refresh, finishes with idle Full compaction, verifies exact replay parity
//! after close/reopen, and measures events.jsonl replay and sidebar scan latency.

#[expect(
    dead_code,
    reason = "shared Wave 0 harness exposes helpers used by later behavioral suites"
)]
mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::time::{Duration, Instant};

use common::{HarnessEnvironment, HarnessOptions, HarnessResult};
use harutal_agent::SessionActor;
use harutal_agent::protocol::{
    SessionCommand, SessionCommandHandler as _, UiEvent, UserImageAttachment,
};
use harutal_config::schema::ResponseState;
use harutal_core::content::{OriginIdentity, UserContentPart};
use harutal_core::events::{
    ChainResetReason, CompactionStatus, CompactionTrigger, EventEnvelope, ReminderTier,
    ResetReason, SessionEvent, ToolOutcome, ToolResultPayload, TurnEndReason, ViolationReason,
};
use harutal_core::ids::{ApiProtocol, BlockId, BlockRange, Seq};
use harutal_core::llm::HistoryItem;
use harutal_llm::test_support::{CapturedRequest, MockOpenAiServer, MockResponse};
use harutal_store::jsonl::JsonlLog;
use harutal_store::projection::{
    ProjectedHistory, ProjectionEngine, UiProjection, UiTimelineItem, read_session_summary,
    runtime_notice_text,
};
use serde_json::{Value, json};

const CHAT_PATH: &str = "/v1/chat/completions";
const RESPONSES_PATH: &str = "/v1/responses";

/// Effective input budget for the default 1,000,000 window, 128,000 output reserve, 2,048 margin.
const EFFECTIVE_INPUT_TOKENS: u64 = 869_952;
const SOFT_INPUT: u64 = 400_000;
const HARD_INPUT: u64 = 510_000;
const ENFORCED_INPUT: u64 = 610_000;
const COMPLETE_INPUT: u64 = 810_000;
const LOW_INPUT: u64 = 2_000;
const SUMMARY_USAGE: u64 = 10;

/// Requests that carry the full projected history in stateful Responses mode: initial request
/// plus one after each of the six committed compactions.
const FULL_HISTORY_REQUESTS: [usize; 7] = [0, 5, 7, 9, 59, 129, 203];
/// Complete-compaction summarizer requests (stateless on both protocols).
const SUMMARIZER_REQUESTS: [usize; 3] = [6, 201, 202];

const TOTAL_REQUESTS: usize = 204;
const REOPEN_BLOCK_COUNT: usize = 200;
const FINAL_BLOCK_COUNT: usize = 201;

const COMPACT_B0_B3: &str = r#"res = await tools.context.compact(ranges=[{"from": "block 0", "to": "block 3", "remove_block": True, "summary": "S0"}])
return res"#;
const COMPACT_B5_B6: &str = r#"res = await tools.context.compact(ranges=[{"from": "block 5", "to": "block 6", "remove_block": True, "summary": "S1"}])
return res"#;
const COMPACT_B0_B7: &str = r#"res = await tools.context.compact(ranges=[{"from": "block 0", "to": "block 7", "remove_block": True, "summary": "M1"}])
return res"#;
const COMPACT_B0_B57: &str = r#"res = await tools.context.compact(ranges=[{"from": "block 0", "to": "block 57", "remove_block": True, "summary": "M2"}])
return res"#;

struct StressSession {
    environment: HarnessEnvironment,
    actor: tokio::sync::Mutex<SessionActor>,
}

impl StressSession {
    fn new(environment: HarnessEnvironment) -> HarnessResult<Self> {
        let actor = SessionActor::new(environment.actor_config())?;
        Ok(Self {
            environment,
            actor: tokio::sync::Mutex::new(actor),
        })
    }

    fn environment(&self) -> &HarnessEnvironment {
        &self.environment
    }

    fn server(&self) -> &MockOpenAiServer {
        self.environment.server()
    }

    async fn send(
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

    async fn full_compaction(&self) -> HarnessResult<Vec<UiEvent>> {
        let mut actor = self.actor.lock().await;
        let events = actor.handle(SessionCommand::FullCompaction).await?;
        Ok(events)
    }

    fn events(&self) -> HarnessResult<Vec<EventEnvelope>> {
        Ok(JsonlLog::for_session(&self.environment.session_dir)
            .read_valid_prefix()?
            .events)
    }

    fn assert_gap_free(&self) -> HarnessResult<()> {
        for (index, event) in self.events()?.iter().enumerate() {
            if event.seq.0 != u64::try_from(index)? {
                return Err(
                    io::Error::other(format!("sequence gap at {index}: {}", event.seq.0)).into(),
                );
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
            .map(CapturedRequest::json)
            .collect::<Result<Vec<_>, _>>()?)
    }

    async fn reopen(&self) -> HarnessResult<()> {
        let mut actor = self.actor.lock().await;
        actor.close().await?;
        let replacement = SessionActor::new(self.environment.actor_config())?;
        *actor = replacement;
        Ok(())
    }

    async fn shutdown(self) -> HarnessResult<()> {
        {
            let mut actor = self.actor.lock().await;
            actor.close().await?;
        }
        self.environment.runtime.close().await;
        Ok(())
    }
}

struct Script {
    protocol: ApiProtocol,
    next_id: u64,
}

impl Script {
    fn new(protocol: ApiProtocol) -> Self {
        Self {
            protocol,
            next_id: 0,
        }
    }

    fn path(&self) -> &'static str {
        match self.protocol {
            ApiProtocol::ChatCompletions => CHAT_PATH,
            ApiProtocol::Responses => RESPONSES_PATH,
        }
    }

    fn next_id(&mut self) -> u64 {
        let value = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        value
    }

    fn push_tool(&mut self, server: &MockOpenAiServer, code: &str, input_tokens: u64) {
        let id = self.next_id();
        let call_id = format!("call_{id}");
        let sse = match self.protocol {
            ApiProtocol::ChatCompletions => chat_tool_call(&call_id, code, input_tokens),
            ApiProtocol::Responses => responses_tool_call(
                &format!("resp_{id}"),
                &call_id,
                &format!("item_{id}"),
                code,
                input_tokens,
            ),
        };
        server.push(self.path(), MockResponse::sse(&sse));
    }

    fn push_final(&mut self, server: &MockOpenAiServer, text: &str, input_tokens: u64) {
        let id = self.next_id();
        let sse = match self.protocol {
            ApiProtocol::ChatCompletions => chat_final_text(text, input_tokens),
            ApiProtocol::Responses => responses_final_text(
                &format!("resp_{id}"),
                &format!("msg_{id}"),
                text,
                input_tokens,
            ),
        };
        server.push(self.path(), MockResponse::sse(&sse));
    }

    fn push_summary(&mut self, server: &MockOpenAiServer, text: &str) {
        self.push_final(server, text, SUMMARY_USAGE);
    }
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

fn responses_final_text(response_id: &str, item_id: &str, text: &str, input_tokens: u64) -> String {
    let mut sse = String::new();
    sse.push_str(&sse_frame(
        "response.output_text.delta",
        &json!({
            "type": "response.output_text.delta",
            "item_id": item_id,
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
                "id": item_id,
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

fn responses_tool_call(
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
    sse.push_str(&responses_completed(response_id, input_tokens));
    sse
}

fn chat_usage_chunk(input_tokens: u64) -> String {
    let chunk = json!({
        "id": "chatcmpl-stress",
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
            "id": "chatcmpl-stress",
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": null}],
        }),
    ));
    sse.push_str(&format!(
        "data: {}\n\n",
        json!({
            "id": "chatcmpl-stress",
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        }),
    ));
    sse.push_str(&chat_usage_chunk(input_tokens));
    sse.push_str("data: [DONE]\n\n");
    sse
}

fn chat_tool_call(call_id: &str, code: &str, input_tokens: u64) -> String {
    let arguments = serde_json::to_string(&json!({"code": code})).unwrap_or_default();
    let mut sse = String::new();
    sse.push_str(&format!(
        "data: {}\n\n",
        json!({
            "id": "chatcmpl-stress",
            "object": "chat.completion.chunk",
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "tool_calls": [{
                        "index": 0,
                        "id": call_id,
                        "type": "function",
                        "function": {"name": "run_code", "arguments": arguments},
                    }],
                },
                "finish_reason": null,
            }],
        }),
    ));
    sse.push_str(&format!(
        "data: {}\n\n",
        json!({
            "id": "chatcmpl-stress",
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
        }),
    ));
    sse.push_str(&chat_usage_chunk(input_tokens));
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

fn turn_images(label: &str) -> Vec<UserImageAttachment> {
    vec![
        image_attachment(
            &format!("{label}-a.png"),
            png_bytes(2, 2, &format!("{label}-a")),
        ),
        image_attachment(
            &format!("{label}-b.png"),
            png_bytes(3, 3, &format!("{label}-b")),
        ),
    ]
}

fn options(protocol: ApiProtocol, response_state: ResponseState) -> HarnessOptions {
    HarnessOptions {
        protocol,
        response_state,
        ..HarnessOptions::default()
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
        "{label} completed"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, UiEvent::Error(_))),
        "{label} reported no UI error"
    );
}

fn assert_capture(
    session: &StressSession,
    expected_requests: usize,
    expected_path: &str,
) -> HarnessResult<()> {
    assert!(
        session.server().strict(),
        "strict mock validation must be enabled"
    );
    let requests = session.environment().server().captured_requests();
    assert_eq!(requests.len(), expected_requests, "captured request count");
    assert!(
        requests.iter().all(|request| request.path == expected_path),
        "every request uses {expected_path}"
    );
    let events = session.events()?;
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::RequestFailed { .. })),
        "strict mock accepted every request with HTTP 200"
    );
    Ok(())
}

fn block_seqs(events: &[EventEnvelope]) -> BTreeMap<BlockId, (Seq, Seq)> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::BlockCompleted {
                block_id,
                first_seq,
                last_seq,
                ..
            } => Some((*block_id, (*first_seq, *last_seq))),
            _ => None,
        })
        .collect()
}

fn block_seq_set(block_ids: &[u64], blocks: &BTreeMap<BlockId, (Seq, Seq)>) -> BTreeSet<Seq> {
    let mut seqs = BTreeSet::new();
    for id in block_ids {
        let (first, last) = blocks[&BlockId::new(*id)];
        for value in first.0..=last.0 {
            seqs.insert(Seq(value));
        }
    }
    seqs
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
                shadowed: shadowed_seqs.iter().copied().collect(),
                text: text.clone(),
                chars: *chars,
            }),
            _ => None,
        })
        .collect()
}

struct SummaryRecord {
    event_seq: Seq,
    block_range: BlockRange,
    anchor_seq: Seq,
    shadowed: BTreeSet<Seq>,
    text: String,
    chars: u64,
}

fn assert_shadowed_contains_blocks(
    record: &SummaryRecord,
    block_ids: &[u64],
    blocks: &BTreeMap<BlockId, (Seq, Seq)>,
    events: &[EventEnvelope],
) {
    for seq in block_seq_set(block_ids, blocks) {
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
            record.shadowed.contains(&seq),
            "summary {} shadows block seq {}",
            record.event_seq.0,
            seq.0
        );
    }
}

fn assert_shadowed_contains_closure(record: &SummaryRecord, inner: &SummaryRecord, label: &str) {
    assert!(
        record.shadowed.contains(&inner.event_seq),
        "{label} shadows inner summary event seq"
    );
    assert!(
        record.shadowed.contains(&inner.anchor_seq),
        "{label} shadows inner summary anchor seq"
    );
    for seq in &inner.shadowed {
        assert!(
            record.shadowed.contains(seq),
            "{label} shadows inner closure seq {}",
            seq.0
        );
    }
}

fn user_message_seq(events: &[EventEnvelope], marker: &str) -> Option<Seq> {
    events.iter().find_map(|env| match &env.event {
        SessionEvent::UserMessage { content, .. }
            if content.iter().any(
                |part| matches!(part, UserContentPart::Text { text } if text.contains(marker)),
            ) =>
        {
            Some(env.seq)
        }
        _ => None,
    })
}

fn origin_of(events: &[EventEnvelope]) -> HarnessResult<OriginIdentity> {
    events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::RequestHeader { origin, .. } => Some(origin.clone()),
            _ => None,
        })
        .ok_or_else(|| io::Error::other("request header origin present").into())
}

fn assert_no_orphaned_user_messages(items: &[HistoryItem]) {
    for (index, item) in items.iter().enumerate() {
        if !matches!(item, HistoryItem::User { .. }) {
            continue;
        }
        let mut cursor = index + 1;
        let mut has_response = false;
        while cursor < items.len() {
            match &items[cursor] {
                HistoryItem::User { .. } => break,
                HistoryItem::Assistant { .. }
                | HistoryItem::ToolResult { .. }
                | HistoryItem::CompactedSummary { .. } => {
                    has_response = true;
                    break;
                }
                HistoryItem::ProjectInstructions { .. } | HistoryItem::RuntimeNotice { .. } => {
                    cursor += 1;
                }
            }
        }
        assert!(
            has_response,
            "user message at projected item {index} must be followed by model-visible content"
        );
    }
}

fn image_data_urls(body: &Value) -> usize {
    body.to_string().matches("data:image/png;base64,").count()
}

fn compaction_pairs(events: &[EventEnvelope]) -> HarnessResult<Vec<(Seq, Seq)>> {
    let mut pairs = Vec::new();
    let mut open = None;
    for env in events {
        match &env.event {
            SessionEvent::CompactionStart { .. } => open = Some(env.seq),
            SessionEvent::CompactionEnd { .. } => {
                let start = open
                    .take()
                    .ok_or_else(|| io::Error::other("compaction end without start"))?;
                pairs.push((start, env.seq));
            }
            _ => {}
        }
    }
    Ok(pairs)
}

fn derive_at(events: &[EventEnvelope], origin: &OriginIdentity, upto: usize) -> ProjectedHistory {
    ProjectionEngine::derive_model_history(&events[..=upto], origin, None)
}

struct ReplayMeasurement {
    scan: Duration,
    projection: Duration,
    ui: Duration,
    sidebar: Duration,
    log_bytes: u64,
    events: usize,
}

fn measure_replay(
    log: &JsonlLog,
    origin: &OriginIdentity,
    expected_blocks: usize,
) -> HarnessResult<ReplayMeasurement> {
    let log_bytes = std::fs::metadata(log.path())?.len();
    let started = Instant::now();
    let prefix = log.scan()?;
    let scan = started.elapsed();
    assert_eq!(
        block_seqs(&prefix.events).len(),
        expected_blocks,
        "measured session block count"
    );
    let started = Instant::now();
    let history = ProjectionEngine::derive_model_history(&prefix.events, origin, None);
    let projection = started.elapsed();
    let started = Instant::now();
    let ui = ProjectionEngine::derive_ui_state(&prefix.events);
    let ui_elapsed = started.elapsed();
    let started = Instant::now();
    let sidebar = read_session_summary(log)?;
    let sidebar_elapsed = started.elapsed();
    assert!(sidebar.last_seq.is_some(), "sidebar summary has last_seq");
    assert!(!history.items.is_empty(), "replayed history is non-empty");
    assert!(!ui.timeline.is_empty(), "replayed UI timeline is non-empty");
    Ok(ReplayMeasurement {
        scan,
        projection,
        ui: ui_elapsed,
        sidebar: sidebar_elapsed,
        log_bytes,
        events: prefix.events.len(),
    })
}

async fn run_long_session_stress(
    protocol: ApiProtocol,
    response_state: ResponseState,
) -> HarnessResult<()> {
    let stateful = protocol == ApiProtocol::Responses && response_state == ResponseState::Stateful;
    let expected_path = match protocol {
        ApiProtocol::ChatCompletions => CHAT_PATH,
        ApiProtocol::Responses => RESPONSES_PATH,
    };
    let environment = HarnessEnvironment::new(options(protocol, response_state)).await?;
    std::fs::write(
        environment.workspace.join("AGENTS.md"),
        "AGENTS-V1-MARKER: follow repository rules.",
    )?;
    let session = StressSession::new(environment)?;
    let mut script = Script::new(protocol);

    // Turn 1: soft -> hard -> enforced -> Option A violation -> recovery -> complete (0.80).
    script.push_tool(session.server(), "return \"B0-CONTENT\"", SOFT_INPUT);
    script.push_tool(session.server(), "return \"B1-CONTENT\"", HARD_INPUT);
    script.push_tool(session.server(), "return \"B2-CONTENT\"", ENFORCED_INPUT);
    script.push_tool(
        session.server(),
        "return \"B3-OPTION-A-VISIBLE\"",
        ENFORCED_INPUT,
    );
    script.push_tool(session.server(), COMPACT_B0_B3, ENFORCED_INPUT);
    script.push_tool(
        session.server(),
        "return \"B5-AFTER-RECOVERY\"",
        COMPLETE_INPUT,
    );
    script.push_summary(session.server(), "C0");
    script.push_final(session.server(), "Turn one complete", LOW_INPUT);
    let turn_one = session
        .send(
            "USER-ONE-MARKER inspect the image-heavy session",
            turn_images("u1"),
        )
        .await?;
    assert_turn_complete(&turn_one, "turn one");
    assert_capture(&session, 8, expected_path)?;

    // Turn 2: edit AGENTS.md (pinned until head replacement), then compact b5..b6 into a summary
    // after the leading C0 summary without swallowing it.
    std::fs::write(
        session.environment().workspace.join("AGENTS.md"),
        "AGENTS-V2-MARKER: updated repository rules.",
    )?;
    script.push_tool(session.server(), COMPACT_B5_B6, LOW_INPUT);
    for index in 8..=55 {
        script.push_tool(
            session.server(),
            &format!("return \"B{index}-CONTENT\""),
            LOW_INPUT,
        );
    }
    script.push_final(session.server(), "Turn two complete", LOW_INPUT);
    let turn_two = session
        .send(
            "USER-TWO-MARKER continue with the images",
            turn_images("u2"),
        )
        .await?;
    assert_turn_complete(&turn_two, "turn two");
    assert_capture(&session, 58, expected_path)?;

    // Turn 3: head-absorb U1 and merge C0 with S1 and the S1-creating block b7.
    script.push_tool(session.server(), COMPACT_B0_B7, LOW_INPUT);
    for index in 58..=125 {
        script.push_tool(
            session.server(),
            &format!("return \"B{index}-CONTENT\""),
            LOW_INPUT,
        );
    }
    script.push_final(session.server(), "Turn three complete", LOW_INPUT);
    let turn_three = session
        .send("USER-THREE-MARKER more image-heavy work", turn_images("u3"))
        .await?;
    assert_turn_complete(&turn_three, "turn three");
    assert_capture(&session, 128, expected_path)?;

    // Turn 4: merge M1 with the live blocks through b57, then a long stretch to 200 blocks.
    script.push_tool(session.server(), COMPACT_B0_B57, LOW_INPUT);
    for index in 128..=198 {
        script.push_tool(
            session.server(),
            &format!("return \"B{index}-CONTENT\""),
            LOW_INPUT,
        );
    }
    script.push_final(session.server(), "Turn four complete", LOW_INPUT);
    let turn_four = session
        .send(
            "USER-FOUR-MARKER finish the long session",
            turn_images("u4"),
        )
        .await?;
    assert_turn_complete(&turn_four, "turn four");
    assert_capture(&session, 201, expected_path)?;

    // Idle Full compaction: two protected-free spans around the current user message.
    script.push_summary(session.server(), "F1");
    script.push_summary(session.server(), "F2");
    let full_events = session.full_compaction().await?;
    assert!(
        full_events.iter().any(|event| matches!(
            event,
            UiEvent::CompactionProgress {
                status: CompactionStatus::Ok
            }
        )),
        "idle Full compaction reports Ok"
    );
    assert_capture(&session, 203, expected_path)?;

    // Replay parity across close/reopen at exactly 200 blocks.
    session.assert_gap_free()?;
    let events_pre = session.events()?;
    assert_eq!(
        block_seqs(&events_pre).len(),
        REOPEN_BLOCK_COUNT,
        "200 blocks exist before reopen"
    );
    let origin = origin_of(&events_pre)?;
    let projected_pre = ProjectionEngine::derive_model_history(&events_pre, &origin, None);
    let ui_pre = ProjectionEngine::derive_ui_state(&events_pre);
    let log = JsonlLog::for_session(&session.environment().session_dir);
    let summary_pre = read_session_summary(&log)?;

    let idle_history = &projected_pre;
    assert_eq!(
        idle_history.live_blocks.len(),
        1,
        "idle Full retains one block"
    );
    assert_eq!(
        idle_history.live_summaries.len(),
        2,
        "idle Full emits two spans"
    );
    assert_eq!(idle_history.images.count, 2, "current user images remain");
    assert_eq!(
        idle_history
            .items
            .iter()
            .filter(|item| matches!(item, HistoryItem::User { .. }))
            .count(),
        1,
        "idle Full leaves only the current user message"
    );
    assert_no_orphaned_user_messages(&idle_history.items);

    session.reopen().await?;
    let events_post = session.events()?;
    assert_eq!(
        events_post.len(),
        events_pre.len() + 1,
        "reopen appends exactly one recovery reset"
    );
    for (index, (left, right)) in events_post.iter().zip(events_pre.iter()).enumerate() {
        assert_eq!(
            left, right,
            "event {index} preserved byte-for-byte across reopen"
        );
    }
    let reset_env = events_post
        .last()
        .ok_or_else(|| io::Error::other("reopened log contains events"))?;
    assert_eq!(
        reset_env.seq,
        Seq(u64::try_from(events_pre.len())?),
        "recovery reset is the next gap-free sequence"
    );
    assert!(
        matches!(
            &reset_env.event,
            SessionEvent::RuntimeReset {
                reason: ResetReason::AppRestart
            }
        ),
        "reopen appends app_restart runtime reset"
    );
    let projected_post = ProjectionEngine::derive_model_history(&events_post, &origin, None);
    let notice = runtime_notice_text(ResetReason::AppRestart);
    let mut expected_projected = projected_pre.clone();
    expected_projected.items.push(HistoryItem::RuntimeNotice {
        text: notice.clone(),
    });
    expected_projected.current_projected_chars = projected_pre
        .current_projected_chars
        .saturating_add(u64::try_from(notice.chars().count())?);
    assert_eq!(
        projected_post, expected_projected,
        "exact replay parity after close and reopen (modulo the recovery reset)"
    );
    let ui_post = ProjectionEngine::derive_ui_state(&events_post);
    let mut expected_ui: UiProjection = ui_pre.clone();
    expected_ui.timeline.push(UiTimelineItem::RuntimeReset {
        seq: reset_env.seq,
        reason: ResetReason::AppRestart,
        shadowed: false,
    });
    assert_eq!(ui_post, expected_ui, "exact UI replay parity after reopen");
    let summary_post = read_session_summary(&log)?;
    assert_eq!(
        summary_post.last_message, summary_pre.last_message,
        "sidebar last message unchanged by reopen"
    );
    assert_eq!(
        summary_post.running, summary_pre.running,
        "sidebar running marker unchanged by reopen"
    );
    assert_eq!(
        summary_post.last_seq,
        Some(reset_env.seq),
        "sidebar scan sees the recovery reset as the last event"
    );

    // Measure replay and sidebar scan latency on the 200-block session.
    let measurement = measure_replay(&log, &origin, REOPEN_BLOCK_COUNT)?;
    assert!(
        measurement.scan <= Duration::from_secs(5),
        "events.jsonl scan took {:?}",
        measurement.scan
    );
    assert!(
        measurement.projection <= Duration::from_secs(2),
        "projection replay took {:?}",
        measurement.projection
    );
    assert!(
        measurement.ui <= Duration::from_secs(2),
        "UI replay took {:?}",
        measurement.ui
    );
    assert!(
        measurement.sidebar <= Duration::from_secs(1),
        "sidebar scan took {:?}",
        measurement.sidebar
    );
    assert!(
        measurement.log_bytes > 0 && measurement.events > REOPEN_BLOCK_COUNT,
        "measured log has bytes and events"
    );

    // Follow-up turn after reopen: strict mock must accept the rebuilt history, adding block b200.
    script.push_final(session.server(), "Follow-up complete", LOW_INPUT);
    let follow_up = session
        .send("USER-FIVE-MARKER follow-up after reopen", Vec::new())
        .await?;
    assert_turn_complete(&follow_up, "follow-up");
    assert_capture(&session, TOTAL_REQUESTS, expected_path)?;
    session.assert_gap_free()?;

    let events = session.events()?;
    let blocks = block_seqs(&events);
    assert_eq!(blocks.len(), FINAL_BLOCK_COUNT, "final block count");
    for id in 0..u64::try_from(FINAL_BLOCK_COUNT)? {
        assert!(
            blocks.contains_key(&BlockId::new(id)),
            "block b{id} exists in the final log"
        );
    }

    let bodies = session.request_json()?;
    assert_eq!(bodies.len(), TOTAL_REQUESTS, "request count");
    let texts: Vec<String> = bodies.iter().map(Value::to_string).collect();
    for (index, body) in bodies.iter().enumerate() {
        assert_eq!(
            body["parallel_tool_calls"],
            Value::Bool(false),
            "request {index} sets parallel_tool_calls false"
        );
        assert_eq!(
            body["stream"],
            Value::Bool(true),
            "request {index} requests streaming"
        );
        if protocol == ApiProtocol::ChatCompletions {
            assert_eq!(
                body["store"],
                Value::Bool(false),
                "chat request {index} is stateless"
            );
            assert_eq!(
                body["stream_options"]["include_usage"],
                Value::Bool(true),
                "chat request {index} includes usage"
            );
        } else if stateful {
            let continuation =
                !FULL_HISTORY_REQUESTS.contains(&index) && !SUMMARIZER_REQUESTS.contains(&index);
            if continuation {
                assert!(
                    body.get("previous_response_id").is_some(),
                    "stateful request {index} continues the chain"
                );
                assert_eq!(
                    body["store"],
                    Value::Bool(true),
                    "stateful continuation {index} stores the response"
                );
            } else {
                assert!(
                    body.get("previous_response_id").is_none(),
                    "stateful request {index} starts a new chain"
                );
            }
        }
    }

    // Tier crossing, Option A visibility/recovery, and projection content across requests.
    assert!(
        texts[0].contains("AGENTS-V1-MARKER"),
        "v1 instructions pinned"
    );
    assert!(!texts[0].contains("AGENTS-V2-MARKER"), "v2 not yet present");
    assert!(texts[0].contains("USER-ONE-MARKER"), "U1 present");
    assert_eq!(image_data_urls(&bodies[0]), 2, "U1 images inline");
    assert!(
        texts[1].contains("You may compact closed work"),
        "soft reminder delivered"
    );
    assert!(
        texts[2].contains("Hard push: compact closed work now"),
        "hard push delivered"
    );
    assert!(
        texts[3].contains("Compaction enforcement is active"),
        "enforced reminder delivered"
    );
    assert!(
        texts[4].contains("The previous step did not commit a valid context.compact"),
        "violation notice delivered"
    );
    assert!(
        texts[4].contains("B3-OPTION-A-VISIBLE"),
        "Option A keeps the violating step visible"
    );
    assert!(
        texts[5].contains("[summary block 0–3]"),
        "recovery request shows the model summary"
    );
    for marker in [
        "B0-CONTENT",
        "B1-CONTENT",
        "B2-CONTENT",
        "B3-OPTION-A-VISIBLE",
        "Compaction enforcement is active",
        "The previous step did not commit a valid context.compact",
    ] {
        assert!(
            !texts[5].contains(marker),
            "recovery request must not contain {marker}"
        );
    }
    assert!(texts[5].contains("USER-ONE-MARKER"), "U1 stays protected");
    assert_eq!(image_data_urls(&bodies[5]), 2, "U1 images stay protected");
    assert!(
        texts[6].contains("You are the Harutal complete-compaction summarizer"),
        "complete compaction summarizer prompt"
    );
    assert!(
        texts[7].contains("[summary block 0–4]"),
        "complete compaction summary is active"
    );
    assert!(
        !texts[7].contains("[summary block 0–3]"),
        "complete compaction supersedes the model summary"
    );
    assert!(
        texts[7].contains("B5-AFTER-RECOVERY"),
        "retained tail remains"
    );
    assert!(
        texts[7].contains("USER-ONE-MARKER"),
        "U1 remains after complete compaction"
    );
    assert!(
        texts[9].contains("[summary block 0–4]") && texts[9].contains("[summary block 5–6]"),
        "leading summary survives compaction after it"
    );
    assert!(
        texts[9].contains("USER-ONE-MARKER"),
        "U1 not swallowed by later range"
    );
    assert!(texts[9].contains("USER-TWO-MARKER"), "U2 active");
    assert!(
        texts[9].contains("AGENTS-V1-MARKER"),
        "AGENTS stays pinned to v1"
    );
    assert!(
        !texts[9].contains("AGENTS-V2-MARKER"),
        "v2 not yet refreshed"
    );
    assert!(!texts[9].contains("B5-AFTER-RECOVERY"), "b5 folded into S1");
    assert!(!texts[9].contains("Turn one complete"), "b6 folded into S1");
    assert_eq!(image_data_urls(&bodies[9]), 4, "U1 and U2 images live");
    assert!(
        texts[59].contains("[summary block 0–7]"),
        "head-absorbing merge active"
    );
    assert!(
        !texts[59].contains("[summary block 0–4]"),
        "old C0 superseded"
    );
    assert!(
        !texts[59].contains("[summary block 5–6]"),
        "old S1 superseded"
    );
    assert!(
        !texts[59].contains("USER-ONE-MARKER"),
        "U1 absorbed into M1"
    );
    assert!(!texts[59].contains("USER-TWO-MARKER"), "U2 folded into M1");
    assert!(texts[59].contains("USER-THREE-MARKER"), "U3 active");
    assert!(
        texts[59].contains("AGENTS-V2-MARKER"),
        "AGENTS refreshed to v2"
    );
    assert!(
        !texts[59].contains("AGENTS-V1-MARKER"),
        "v1 no longer projected"
    );
    assert!(
        !texts[59].contains("B5-AFTER-RECOVERY"),
        "b5 folded into M1"
    );
    assert_eq!(image_data_urls(&bodies[59]), 2, "only U3 images remain");
    assert!(
        texts[129].contains("[summary block 0–57]"),
        "second merge active"
    );
    assert!(
        !texts[129].contains("[summary block 0–7]"),
        "M1 superseded by M2"
    );
    assert!(
        !texts[129].contains("USER-THREE-MARKER"),
        "U3 folded into M2"
    );
    assert!(texts[129].contains("USER-FOUR-MARKER"), "U4 active");
    assert!(texts[129].contains("AGENTS-V2-MARKER"), "AGENTS still v2");
    assert!(!texts[129].contains("B8-CONTENT"), "b8 folded into M2");
    assert!(texts[129].contains("B58-CONTENT"), "b58 remains live");
    assert_eq!(image_data_urls(&bodies[129]), 2, "only U4 images remain");
    assert!(
        texts[201].contains("B58-CONTENT") && !texts[201].contains("B128-CONTENT"),
        "first idle Full span covers the older segment"
    );
    assert!(
        texts[202].contains("B128-CONTENT") && !texts[202].contains("B58-CONTENT"),
        "second idle Full span covers the current-turn segment"
    );
    assert!(
        texts[203].contains("[summary block 0–126]")
            && texts[203].contains("[summary block 127–198]"),
        "follow-up request carries both idle Full summaries"
    );
    assert!(
        !texts[203].contains("[summary block 0–57]"),
        "M2 superseded by F1"
    );
    assert!(
        !texts[203].contains("USER-THREE-MARKER"),
        "U3 folded into F1"
    );
    assert!(texts[203].contains("USER-FOUR-MARKER"), "U4 retained");
    assert!(
        texts[203].contains("USER-FIVE-MARKER"),
        "U5 is the new prompt"
    );
    assert!(
        texts[203].contains("AGENTS-V2-MARKER"),
        "v2 remains projected"
    );
    assert!(!texts[203].contains("AGENTS-V1-MARKER"), "v1 never returns");
    assert!(
        texts[203].contains("Python program state was lost (reason: app_restart)"),
        "recovery reset is projected after reopen"
    );
    assert_eq!(image_data_urls(&bodies[203]), 2, "U4 images remain");

    // Log-level assertions: triggers, summaries, closures, reminders, violations, chains.
    let starts: Vec<CompactionTrigger> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionStart { trigger, .. } => Some(*trigger),
            _ => None,
        })
        .collect();
    assert_eq!(
        starts,
        vec![
            CompactionTrigger::ModelBlocks,
            CompactionTrigger::Threshold,
            CompactionTrigger::ModelBlocks,
            CompactionTrigger::ModelBlocks,
            CompactionTrigger::ModelBlocks,
            CompactionTrigger::ManualComplete,
        ],
        "every compaction trigger fires in order"
    );
    let ends: Vec<CompactionStatus> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionEnd { status, .. } => Some(status.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        ends,
        vec![CompactionStatus::Ok; 6],
        "all compactions commit"
    );
    let summaries = summary_records(&events);
    assert_eq!(summaries.len(), 7, "summary count");
    let expected_summaries = [
        (BlockRange::new(BlockId::new(0), BlockId::new(3))?, "S0"),
        (BlockRange::new(BlockId::new(0), BlockId::new(4))?, "C0"),
        (BlockRange::new(BlockId::new(5), BlockId::new(6))?, "S1"),
        (BlockRange::new(BlockId::new(0), BlockId::new(7))?, "M1"),
        (BlockRange::new(BlockId::new(0), BlockId::new(57))?, "M2"),
        (BlockRange::new(BlockId::new(0), BlockId::new(126))?, "F1"),
        (BlockRange::new(BlockId::new(127), BlockId::new(198))?, "F2"),
    ];
    for (record, (range, text)) in summaries.iter().zip(expected_summaries.iter()) {
        assert_eq!(record.block_range, *range, "summary range");
        assert_eq!(record.text, *text, "summary text");
        assert_eq!(
            record.chars,
            u64::try_from(text.chars().count())?,
            "summary chars"
        );
    }
    let u1 = user_message_seq(&events, "USER-ONE-MARKER")
        .ok_or_else(|| io::Error::other("U1 present"))?;
    let u2 = user_message_seq(&events, "USER-TWO-MARKER")
        .ok_or_else(|| io::Error::other("U2 present"))?;
    let u3 = user_message_seq(&events, "USER-THREE-MARKER")
        .ok_or_else(|| io::Error::other("U3 present"))?;
    let u4 = user_message_seq(&events, "USER-FOUR-MARKER")
        .ok_or_else(|| io::Error::other("U4 present"))?;
    assert_shadowed_contains_blocks(&summaries[0], &[0, 1, 2, 3], &blocks, &events);
    assert!(
        !summaries[0].shadowed.contains(&u1),
        "S0 cannot absorb protected U1"
    );
    assert_shadowed_contains_blocks(&summaries[1], &[4], &blocks, &events);
    assert_shadowed_contains_closure(&summaries[1], &summaries[0], "C0");
    assert_shadowed_contains_blocks(&summaries[2], &[5, 6], &blocks, &events);
    assert!(
        !summaries[2].shadowed.contains(&summaries[1].event_seq)
            && !summaries[2].shadowed.contains(&summaries[1].anchor_seq),
        "S1 must not swallow the leading C0 summary"
    );
    assert!(
        !summaries[2].shadowed.contains(&u1),
        "S1 must not swallow U1"
    );
    assert_shadowed_contains_blocks(&summaries[3], &[0, 1, 2, 3, 4, 5, 6, 7], &blocks, &events);
    assert_shadowed_contains_closure(&summaries[3], &summaries[1], "M1");
    assert_shadowed_contains_closure(&summaries[3], &summaries[2], "M1");
    assert!(summaries[3].shadowed.contains(&u1), "M1 head-absorbs U1");
    assert!(summaries[3].shadowed.contains(&u2), "M1 folds interior U2");
    assert_eq!(summaries[3].anchor_seq, u1, "M1 anchors at absorbed U1");
    assert!(!summaries[3].shadowed.contains(&u3), "M1 leaves active U3");
    let blocks_8_to_57: Vec<u64> = (8..=57).collect();
    assert_shadowed_contains_blocks(&summaries[4], &blocks_8_to_57, &blocks, &events);
    assert_shadowed_contains_closure(&summaries[4], &summaries[3], "M2");
    assert!(summaries[4].shadowed.contains(&u3), "M2 folds interior U3");
    assert_eq!(summaries[4].anchor_seq, u1, "M2 keeps the head anchor");
    assert!(!summaries[4].shadowed.contains(&u4), "M2 leaves active U4");
    let blocks_58_to_126: Vec<u64> = (58..=126).collect();
    assert_shadowed_contains_blocks(&summaries[5], &blocks_58_to_126, &blocks, &events);
    assert_shadowed_contains_closure(&summaries[5], &summaries[4], "F1");
    assert!(summaries[5].shadowed.contains(&u3), "F1 covers folded U3");
    assert_eq!(summaries[5].anchor_seq, u1, "F1 keeps the head anchor");
    assert!(
        !summaries[5].shadowed.contains(&u4),
        "F1 leaves protected U4"
    );
    let blocks_127_to_198: Vec<u64> = (127..=198).collect();
    assert_shadowed_contains_blocks(&summaries[6], &blocks_127_to_198, &blocks, &events);
    assert_eq!(
        summaries[6].anchor_seq,
        blocks[&BlockId::new(127)].0,
        "F2 anchors after the protected current prompt"
    );
    assert!(!summaries[6].shadowed.contains(&u4), "F2 never shadows U4");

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
    assert_eq!(
        reminders,
        vec![
            (ReminderTier::Soft, SOFT_INPUT, EFFECTIVE_INPUT_TOKENS),
            (ReminderTier::Hard, HARD_INPUT, EFFECTIVE_INPUT_TOKENS),
            (
                ReminderTier::Enforced,
                ENFORCED_INPUT,
                EFFECTIVE_INPUT_TOKENS
            ),
        ],
        "reminder tiers advance monotonically on exact usage"
    );
    let violations: Vec<ViolationReason> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionViolation { reason, .. } => Some(*reason),
            _ => None,
        })
        .collect();
    assert_eq!(
        violations,
        vec![ViolationReason::NoCompaction],
        "one Option A violation before recovery"
    );

    let snapshots: Vec<(Seq, String)> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::InstructionsSnapshot { text, .. } => Some((env.seq, text.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(snapshots.len(), 2, "initial plus head-replacement refresh");
    assert!(
        snapshots[0].1.contains("AGENTS-V1-MARKER"),
        "initial snapshot v1"
    );
    assert!(
        snapshots[1].1.contains("AGENTS-V2-MARKER"),
        "refreshed snapshot v2"
    );
    let headers: Vec<Seq> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::RequestHeader { .. } => Some(env.seq),
            _ => None,
        })
        .collect();
    assert_eq!(
        headers.len(),
        FINAL_BLOCK_COUNT,
        "one request header per step"
    );
    assert!(
        headers[57] < snapshots[1].0 && snapshots[1].0 < headers[58],
        "AGENTS refresh lands after the head-replacing step and before the next request"
    );
    assert!(
        snapshots[1].0 > summaries[3].event_seq,
        "refresh follows merge compaction"
    );

    let chains = events
        .iter()
        .filter(|env| matches!(env.event, SessionEvent::ResponseChain { .. }))
        .count();
    let chain_resets: Vec<ChainResetReason> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::ResponseChainReset { reason, .. } => Some(*reason),
            _ => None,
        })
        .collect();
    if stateful {
        assert_eq!(
            chains, FINAL_BLOCK_COUNT,
            "one response chain per completed step response"
        );
        assert_eq!(
            chain_resets,
            vec![ChainResetReason::Compaction; 6],
            "every committed compaction resets the stateful chain"
        );
    } else {
        assert_eq!(chains, 0, "non-stateful modes record no response chain");
        assert!(chain_resets.is_empty(), "non-stateful modes reset no chain");
    }
    let runtime_resets: Vec<ResetReason> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::RuntimeReset { reason } => Some(*reason),
            _ => None,
        })
        .collect();
    assert_eq!(
        runtime_resets,
        vec![ResetReason::AppRestart],
        "only the reopen appends a runtime reset"
    );
    let turn_ends: Vec<TurnEndReason> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::TurnEnd { reason, .. } => Some(*reason),
            _ => None,
        })
        .collect();
    assert_eq!(
        turn_ends,
        vec![TurnEndReason::Complete; 5],
        "all five turns complete"
    );
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::RequestFailed { .. })),
        "no provider request failed"
    );

    // Originals remain in the append-only log and image bytes never enter events.jsonl.
    assert!(
        events.iter().any(|env| matches!(
            &env.event,
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { text }),
                ..
            } if text.contains("B1-CONTENT")
        )),
        "shadowed b1 result remains in events.jsonl"
    );
    assert!(
        events.iter().any(|env| matches!(
            &env.event,
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { text }),
                ..
            } if text.contains("B128-CONTENT")
        )),
        "folded b128 result remains in events.jsonl"
    );
    let log_text = std::fs::read_to_string(log.path())?;
    assert!(
        !log_text.contains("data:image/"),
        "image bytes are stored in blobs, never in events.jsonl"
    );

    // Monotonic memory/token bounds at every compaction and turn boundary.
    let pairs = compaction_pairs(&events)?;
    assert_eq!(pairs.len(), 6, "six compaction transactions");
    for (start, end) in &pairs {
        let before = derive_at(&events, &origin, usize::try_from(start.0)?);
        let after = derive_at(&events, &origin, usize::try_from(end.0)?);
        assert!(
            after.current_projected_chars < before.current_projected_chars,
            "compaction at {}..{} shrinks projected chars ({} -> {})",
            start.0,
            end.0,
            before.current_projected_chars,
            after.current_projected_chars
        );
        assert!(
            after.compactable_units.len() < before.compactable_units.len(),
            "compaction at {}..{} reduces compactable units ({} -> {})",
            start.0,
            end.0,
            before.compactable_units.len(),
            after.compactable_units.len()
        );
        assert_eq!(
            after.last_input_tokens, None,
            "committed compaction invalidates stale provider usage"
        );
        assert!(
            after.live_summaries.len() <= 2,
            "live summary count stays bounded at compaction end"
        );
        assert!(
            after.live_blocks.len() <= FINAL_BLOCK_COUNT,
            "live block count stays bounded at compaction end"
        );
    }
    let turn_end_seqs: Vec<Seq> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::TurnEnd { .. } => Some(env.seq),
            _ => None,
        })
        .collect();
    assert_eq!(turn_end_seqs.len(), 5, "five turn ends");
    for seq in &turn_end_seqs {
        let history = derive_at(&events, &origin, usize::try_from(seq.0)?);
        assert!(
            history.current_projected_chars <= 100_000,
            "projected chars bounded at turn end: {}",
            history.current_projected_chars
        );
        assert!(
            history.live_blocks.len() <= FINAL_BLOCK_COUNT,
            "live blocks bounded at turn end"
        );
        assert!(
            history.images.count <= 4,
            "projected images bounded at turn end"
        );
        assert_no_orphaned_user_messages(&history.items);
    }
    let final_history = ProjectionEngine::derive_model_history(&events, &origin, None);
    assert_eq!(
        final_history
            .items
            .iter()
            .filter(|item| matches!(item, HistoryItem::User { .. }))
            .count(),
        2,
        "only U4 and the follow-up prompt remain as user messages"
    );
    assert_no_orphaned_user_messages(&final_history.items);

    session.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_session_stress_stateless_responses() -> HarnessResult<()> {
    run_long_session_stress(ApiProtocol::Responses, ResponseState::Stateless).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_session_stress_stateful_responses() -> HarnessResult<()> {
    run_long_session_stress(ApiProtocol::Responses, ResponseState::Stateful).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_session_stress_chat_completions() -> HarnessResult<()> {
    run_long_session_stress(ApiProtocol::ChatCompletions, ResponseState::Stateless).await
}

/// Reproducer for DEFECT M6-W1B-1 (high): selecting a live model summary in a later
/// `context.compact` adds the subsumed summary's own event seq to `shadowed_seqs`. That seq
/// lies inside the seq range of the block that executed the earlier compaction, so projection's
/// block-shadow test marks that entire block shadowed even though the block is outside the new
/// range and was never folded into any summary. Its assistant tool call and tool result vanish
/// from the projection and from the next request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn defect_summary_merge_drops_creating_block_outside_range() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let session = StressSession::new(environment)?;
    let mut script = Script::new(ApiProtocol::Responses);
    script.push_tool(session.server(), "return \"B0-MARKER\"", 1_000);
    script.push_tool(session.server(), "return \"B1-MARKER\"", 1_000);
    script.push_tool(
        session.server(),
        "res = await tools.context.compact(ranges=[{\"from\": \"b0\", \"to\": \"b1\", \"remove_block\": True, \"summary\": \"SUMMARY-ONE\"}])\nreturn \"B2-MARKER\"",
        1_000,
    );
    script.push_tool(
        session.server(),
        "res = await tools.context.compact(ranges=[{\"from\": \"b0\", \"to\": \"b1\", \"remove_block\": True, \"summary\": \"S2\"}])\nreturn \"B3-MARKER\"",
        1_000,
    );
    script.push_final(session.server(), "Reproducer complete", 1_000);
    let ui = session.send("USER-ONE-MARKER", Vec::new()).await?;
    assert_turn_complete(&ui, "reproducer turn");
    session.assert_gap_free()?;
    let events = session.events()?;
    let origin = origin_of(&events)?;
    let projected = ProjectionEngine::derive_model_history(&events, &origin, None);
    let live_ids: Vec<BlockId> = projected
        .live_blocks
        .iter()
        .map(|block| block.block_id)
        .collect();
    assert!(
        live_ids.contains(&BlockId::new(2)),
        "b2 is outside the compacted range b0..b1 and must stay live after S1 is merged (live={live_ids:?})"
    );
    let bodies = session.request_json()?;
    assert_eq!(bodies.len(), 5, "reproducer request count");
    assert!(
        bodies[4].to_string().contains("B2-MARKER"),
        "b2's tool result must remain visible in the next request"
    );
    session.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn defect_compacting_creating_block_preserves_earlier_summary_and_user_source()
-> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let session = StressSession::new(environment)?;
    let mut script = Script::new(ApiProtocol::Responses);
    script.push_tool(session.server(), "return \"B0-MARKER\"", 1_000);
    script.push_tool(session.server(), "return \"B1-MARKER\"", 1_000);
    script.push_tool(
        session.server(),
        "res = await tools.context.compact(ranges=[{\"from\": \"block 0\", \"to\": \"block 1\", \"remove_block\": True, \"summary\": \"SUMMARY-ONE\"}])\nreturn \"B2-MARKER\"",
        1_000,
    );
    script.push_tool(session.server(), "return \"B3-MARKER\"", 1_000);
    script.push_tool(
        session.server(),
        "res = await tools.context.compact(ranges=[{\"from\": \"block 2\", \"to\": \"block 3\", \"remove_block\": True, \"summary\": \"SUMMARY-TWO\"}])\nreturn \"B4-MARKER\"",
        1_000,
    );
    script.push_final(session.server(), "Both summaries preserved", 1_000);
    let ui = session.send("USER-ONE-MARKER", Vec::new()).await?;
    assert_turn_complete(&ui, "turn 1");
    script.push_final(session.server(), "Turn 2 complete", 1_000);
    let ui2 = session.send("USER-TWO-MARKER", Vec::new()).await?;
    assert_turn_complete(&ui2, "turn 2");

    session.assert_gap_free()?;
    let events = session.events()?;
    let origin = origin_of(&events)?;
    let projected = ProjectionEngine::derive_model_history(&events, &origin, None);
    let ranges: Vec<BlockRange> = projected
        .live_summaries
        .iter()
        .map(|s| s.block_range)
        .collect();
    assert_eq!(
        ranges,
        vec![
            BlockRange::new(BlockId::new(0), BlockId::new(1)).unwrap(),
            BlockRange::new(BlockId::new(2), BlockId::new(3)).unwrap(),
        ],
        "both disjoint summaries must remain live"
    );

    let bodies = session.request_json()?;
    let last_body = bodies.last().expect("final request body").to_string();
    assert!(
        last_body.contains("SUMMARY-ONE"),
        "SUMMARY-ONE missing from request"
    );
    assert!(
        last_body.contains("SUMMARY-TWO"),
        "SUMMARY-TWO missing from request"
    );

    let sessions_root = session
        .environment()
        .session_dir
        .events_path()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let session_id = session.environment().session_id;
    let ctx_tools = harutal_agent::tools::context_read::ContextTools::new(
        sessions_root,
        harutal_agent::redactor::SecretRedactor::empty(),
        harutal_agent::tools::context_read::ContextBudget::default(),
    );
    let user_one_seq = events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::UserMessage { content, .. }
                if content.iter().any(|part| {
                    matches!(part, UserContentPart::Text { text } if text.contains("USER-ONE-MARKER"))
                }) =>
            {
                Some(env.seq)
            }
            _ => None,
        })
        .expect("turn 1 user seq");
    // In turn 1 while USER-ONE-MARKER was active it was protected so it remained Live.
    let src = ctx_tools
        .source_for_session(
            session_id,
            &harutal_core::tools::ContextSourceArgs {
                seq: user_one_seq,
                offset: None,
                limit: None,
            },
        )
        .expect("context.source must succeed without SOURCE_UNAVAILABLE");
    assert_eq!(
        src.state,
        harutal_core::source::SourceState::Live,
        "protected turn 1 user message stays live"
    );
    assert!(src.text.contains("USER-ONE-MARKER"));

    // Now compact block 0..1 again in turn 2 (when turn 1 user is no longer protected)
    // and confirm context.source returns Summarized for block 0..1 (never SOURCE_UNAVAILABLE).
    script.push_tool(
        session.server(),
        "res = await tools.context.compact(ranges=[{\"from\": \"block 0\", \"to\": \"block 1\", \"remove_block\": True, \"summary\": \"S1-T3\"}])\nreturn \"ok\"",
        1_000,
    );
    script.push_final(session.server(), "Turn 3 complete", 1_000);
    let ui3 = session.send("USER-THREE-MARKER", Vec::new()).await?;
    assert_turn_complete(&ui3, "turn 3");
    let src2 = ctx_tools
        .source_for_session(
            session_id,
            &harutal_core::tools::ContextSourceArgs {
                seq: user_one_seq,
                offset: None,
                limit: None,
            },
        )
        .expect("summarized source must resolve cleanly");
    assert!(
        matches!(
            src2.state,
            harutal_core::source::SourceState::Summarized { block_range, .. }
                if block_range == BlockRange::new(BlockId::new(0), BlockId::new(1)).unwrap()
        ),
        "unexpected state: {:?}",
        src2.state
    );
    session.shutdown().await?;
    Ok(())
}
