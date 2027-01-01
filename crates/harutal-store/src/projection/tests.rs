//! Unit tests for `projection`.

use std::collections::BTreeMap;
use std::time::Duration;

use harutal_core::content::OpaqueProviderPayload;
use harutal_core::error::DiagnosticWarning;
use harutal_core::events::{
    ChainResetReason, CompactionStatus, CompactionTrigger, SessionHeader, TurnEndReason,
};
use harutal_core::ids::BaseUrl;
use harutal_core::llm::{ProviderErrorKind, ResponsesRequestState};
use harutal_core::policy::ApprovalDecision;
use serde_json::json;

use super::*;
use crate::fs::SessionDir;

const TS: &str = "2026-01-02T03:04:05.006Z";
const SESSION_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11";
const TURN_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c12";
const TURN2_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c22";
const STEP_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c13";
const STEP2_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c23";
const REQUEST_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c14";
const APPROVAL_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c15";
const COMPACTION_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c16";
const COMPACTION2_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c26";
const CHAIN_ID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c17";

fn ts() -> jiff::Timestamp {
    TS.parse().unwrap()
}

fn session_id() -> harutal_core::ids::SessionId {
    SESSION_ID.parse().unwrap()
}

fn turn_id() -> TurnId {
    TURN_ID.parse().unwrap()
}

fn turn2_id() -> TurnId {
    TURN2_ID.parse().unwrap()
}

fn step_id() -> StepId {
    STEP_ID.parse().unwrap()
}

fn step2_id() -> StepId {
    STEP2_ID.parse().unwrap()
}

fn request_id() -> RequestId {
    REQUEST_ID.parse().unwrap()
}

fn approval_id() -> ApprovalId {
    APPROVAL_ID.parse().unwrap()
}

fn compaction_id() -> CompactionId {
    COMPACTION_ID.parse().unwrap()
}

fn compaction2_id() -> CompactionId {
    COMPACTION2_ID.parse().unwrap()
}

fn chain_id() -> ChainId {
    CHAIN_ID.parse().unwrap()
}

fn call_id(value: &str) -> CallId {
    CallId::try_new(value.to_owned()).unwrap()
}

fn response_id(value: &str) -> ResponseId {
    ResponseId::try_new(value.to_owned()).unwrap()
}

fn provider_id() -> ProviderId {
    ProviderId::try_new("deepseek".to_owned()).unwrap()
}

fn model_id() -> ModelId {
    ModelId::try_new("deepseek-v4".to_owned()).unwrap()
}

fn origin() -> OriginIdentity {
    OriginIdentity {
        provider: provider_id(),
        base_url: BaseUrl::parse("https://api.deepseek.com/v1").unwrap(),
        model: model_id(),
        api: ApiProtocol::Responses,
        prompt_sha256: Sha256Digest::from_array([0xab; 32]),
        sdk_sha256: Sha256Digest::from_array([0xcd; 32]),
    }
}

fn provider_item() -> ProviderItem {
    ProviderItem {
        origin: origin(),
        payload: OpaqueProviderPayload::from(json!({"type": "reasoning", "id": "r1"})),
    }
}

struct LogBuilder {
    events: Vec<SessionEvent>,
}

impl LogBuilder {
    fn new() -> Self {
        Self { events: Vec::new() }
    }

    fn push(&mut self, event: SessionEvent) -> Seq {
        let seq = Seq(self.events.len() as u64);
        self.events.push(event);
        seq
    }

    fn envelopes(&self) -> Vec<EventEnvelope> {
        self.events
            .iter()
            .enumerate()
            .map(|(index, event)| EventEnvelope::new(Seq(index as u64), ts(), event.clone()))
            .collect()
    }
}

fn user_message(turn_id: TurnId, text: &str) -> SessionEvent {
    SessionEvent::UserMessage {
        turn_id,
        content: vec![UserContentPart::Text {
            text: text.to_owned(),
        }],
    }
}

fn assistant_message(
    turn_id: TurnId,
    step_id: StepId,
    text: &str,
    items: Vec<ProviderItem>,
) -> SessionEvent {
    SessionEvent::AssistantMessage {
        turn_id,
        step_id,
        content: vec![AssistantPart::Text {
            text: text.to_owned(),
        }],
        provider_items: items,
        finish_reason: None,
    }
}

fn run_code_call(call: &str, turn_id: TurnId, step_id: StepId, code: &str) -> SessionEvent {
    SessionEvent::ToolCall {
        call_id: call_id(call),
        turn_id,
        step_id,
        payload: ToolCallPayload::RunCode(harutal_core::tools::RunCodeArgs {
            code: code.to_owned(),
            timeout: None,
        }),
    }
}

fn tool_result_ok(call: &str, text: &str) -> SessionEvent {
    SessionEvent::ToolResult {
        call_id: call_id(call),
        outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
            text: text.to_owned(),
        }),
        duration: Duration::ZERO,
    }
}

fn tool_result_err(call: &str, error: ToolError) -> SessionEvent {
    SessionEvent::ToolResult {
        call_id: call_id(call),
        outcome: ToolOutcome::Err(error),
        duration: Duration::ZERO,
    }
}

fn block_completed(
    block_id: u64,
    first: Seq,
    last: Seq,
    tool_results: u32,
    preview: &str,
) -> SessionEvent {
    SessionEvent::BlockCompleted {
        block_id: BlockId::new(block_id),
        first_seq: first,
        last_seq: last,
        chars: 0,
        tool_results,
        tools: BTreeMap::new(),
        preview: preview.to_owned(),
    }
}

fn compaction_start(id: CompactionId, trigger: CompactionTrigger) -> SessionEvent {
    SessionEvent::CompactionStart {
        compaction_id: id,
        trigger,
    }
}

fn compaction_end(id: CompactionId, status: CompactionStatus) -> SessionEvent {
    SessionEvent::CompactionEnd {
        compaction_id: id,
        status,
    }
}

fn summary_event(
    id: CompactionId,
    from: u64,
    to: u64,
    anchor: Seq,
    shadowed: Vec<Seq>,
    text: &str,
) -> SessionEvent {
    SessionEvent::CompactionSummary {
        compaction_id: id,
        block_range: BlockRange {
            from: BlockId::new(from),
            to: BlockId::new(to),
        },
        anchor_seq: anchor,
        shadowed_seqs: shadowed,
        text: text.to_owned(),
        chars: text.chars().count() as u64,
        chars_freed: None,
        model: None,
    }
}

fn prune_event(id: CompactionId, target: Seq, block_id: u64, replacement: &str) -> SessionEvent {
    SessionEvent::CompactionPrune {
        compaction_id: id,
        target_seq: target,
        action: PruneAction::ToolResultsDropped {
            block_id: BlockId::new(block_id),
            replacement_text: replacement.to_owned(),
        },
    }
}

#[test]
fn truncation_respects_cap_lines_and_utf8() {
    assert_eq!(truncate_tool_result("short"), "short");
    let mut text = String::new();
    for index in 0..5000 {
        text.push_str(&format!("line {index} with some payload\n"));
    }
    let truncated = truncate_tool_result(&text);
    assert!(truncated.len() <= MODEL_VISIBLE_TOOL_RESULT_CAP_BYTES);
    assert!(truncated.contains("[truncated:"));
    assert!(truncated.ends_with("line 4999 with some payload\n"));
    let marker = truncated.find("[truncated:").unwrap();
    assert!(truncated[..marker].ends_with('\n'));
    assert!(truncated[marker..].contains("lines /"));
    let giant = "é".repeat(MODEL_VISIBLE_TOOL_RESULT_CAP_BYTES);
    let truncated = truncate_tool_result(&giant);
    assert!(truncated.len() <= MODEL_VISIBLE_TOOL_RESULT_CAP_BYTES);
    assert!(truncated.contains("[truncated:"));
    assert!(truncated.chars().all(|ch| ch == 'é' || ch.is_ascii()));
}

#[test]
fn footer_follows_truncation_and_only_last_outer_result_gets_it() {
    let mut log = LogBuilder::new();
    log.push(user_message(turn_id(), "hello"));
    let assistant_seq = log.push(assistant_message(
        turn_id(),
        step_id(),
        "working",
        Vec::new(),
    ));
    log.push(run_code_call("call_1", turn_id(), step_id(), "print('a')"));
    log.push(run_code_call("call_2", turn_id(), step_id(), "print('b')"));
    log.push(tool_result_ok("call_1", "small result"));
    let big = "x".repeat(MODEL_VISIBLE_TOOL_RESULT_CAP_BYTES + 2048);
    let last_result = log.push(tool_result_ok("call_2", &big));
    log.push(block_completed(0, assistant_seq, last_result, 2, "preview"));
    let events = log.envelopes();
    let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
    assert_eq!(history.items.len(), 4);
    let HistoryItem::Assistant { tool_calls, .. } = &history.items[1] else {
        panic!("expected assistant item");
    };
    assert_eq!(tool_calls.len(), 2);
    let HistoryItem::ToolResult { content: first, .. } = &history.items[2] else {
        panic!("expected first tool result");
    };
    assert_eq!(first, "small result");
    let HistoryItem::ToolResult {
        content: second, ..
    } = &history.items[3]
    else {
        panic!("expected second tool result");
    };
    assert!(second.ends_with("\n[block 0]"));
    assert!(second.contains("[truncated:"));
    let body = second.strip_suffix("\n[block 0]").unwrap();
    assert!(body.len() <= MODEL_VISIBLE_TOOL_RESULT_CAP_BYTES);
    let SessionEvent::ToolResult {
        outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { text }),
        ..
    } = &events[5].event
    else {
        panic!("expected original result event");
    };
    assert_eq!(text, &big);
    assert_eq!(history.live_blocks.len(), 1);
    assert_eq!(history.live_blocks[0].tool_results, 2);
    let expected_chars = projected_chars_of_item(&history.items[1])
        + projected_chars_of_item(&history.items[2])
        + projected_chars_of_item(&history.items[3]);
    assert_eq!(history.live_blocks[0].chars, expected_chars);
    assert_eq!(
        history.current_projected_chars,
        history
            .items
            .iter()
            .map(projected_chars_of_item)
            .sum::<u64>()
    );
}

#[test]
fn provider_items_are_block_scoped_and_origin_filtered() {
    let mut log = LogBuilder::new();
    log.push(user_message(turn_id(), "turn one"));
    let b0_assistant = log.push(assistant_message(
        turn_id(),
        step_id(),
        "a0",
        vec![provider_item()],
    ));
    let b0_call = log.push(run_code_call("call_0", turn_id(), step_id(), "print(0)"));
    let b0_result = log.push(tool_result_ok("call_0", "r0"));
    let b0_block = log.push(block_completed(0, b0_assistant, b0_result, 1, "block 0"));
    let b1_assistant = log.push(assistant_message(
        turn_id(),
        step2_id(),
        "a1",
        vec![provider_item()],
    ));
    let _b1_call = log.push(run_code_call("call_1", turn_id(), step2_id(), "print(1)"));
    let b1_result = log.push(tool_result_ok("call_1", "r1"));
    let _b1_block = log.push(block_completed(1, b1_assistant, b1_result, 1, "block 1"));
    let summary_event_seq = log.push(compaction_start(
        compaction_id(),
        CompactionTrigger::ModelBlocks,
    ));
    let summary_seq = log.push(summary_event(
        compaction_id(),
        0,
        0,
        b0_assistant,
        vec![b0_assistant, b0_call, b0_result, b0_block],
        "sum b0",
    ));
    log.push(compaction_end(compaction_id(), CompactionStatus::Ok));
    let events = log.envelopes();
    let _ = summary_event_seq;
    let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
    let assistant_items: Vec<_> = history
        .items
        .iter()
        .filter_map(|item| match item {
            HistoryItem::Assistant { provider_items, .. } => Some(provider_items),
            _ => None,
        })
        .collect();
    assert_eq!(assistant_items.len(), 1);
    assert_eq!(assistant_items[0].len(), 1);
    assert_eq!(history.live_blocks.len(), 1);
    assert_eq!(history.live_blocks[0].block_id, BlockId::new(1));
    assert_eq!(history.live_summaries.len(), 1);
    assert_eq!(history.live_summaries[0].event_seq, summary_seq);
    let summary_item = history
        .items
        .iter()
        .find_map(|item| match item {
            HistoryItem::CompactedSummary { tag, .. } => Some(tag.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(summary_item, "[summary block 0]");

    let changed_origin = OriginIdentity {
        model: ModelId::try_new("other-model".to_owned()).unwrap(),
        ..origin()
    };
    let history = ProjectionEngine::derive_model_history(&events, &changed_origin, Some(turn_id()));
    for item in &history.items {
        if let HistoryItem::Assistant { provider_items, .. } = item {
            assert!(provider_items.is_empty());
        }
    }

    // A committed prune of b1's outer result drops b1's own provider items.
    let mut pruned_log = LogBuilder::new();
    pruned_log.events = log.events.clone();
    pruned_log.push(compaction_start(
        compaction2_id(),
        CompactionTrigger::ModelBlocks,
    ));
    pruned_log.push(prune_event(
        compaction2_id(),
        b1_result,
        1,
        "[block 1 · tool result dropped (call call_1, seq 7); use context.recall(block_id=\"b1\")]",
    ));
    pruned_log.push(compaction_end(compaction2_id(), CompactionStatus::Ok));
    let pruned_events = pruned_log.envelopes();
    let history =
        ProjectionEngine::derive_model_history(&pruned_events, &origin(), Some(turn_id()));
    let b1 = history
        .live_blocks
        .iter()
        .find(|block| block.block_id == BlockId::new(1))
        .unwrap();
    assert_eq!(b1.tool_results, 0);
    for item in &history.items {
        if let HistoryItem::Assistant { provider_items, .. } = item {
            assert!(provider_items.is_empty());
        }
    }
    let dropped = history
        .items
        .iter()
        .find_map(|item| match item {
            HistoryItem::ToolResult { content, .. } if content.contains("tool result dropped") => {
                Some(content.clone())
            }
            _ => None,
        })
        .unwrap();
    assert!(dropped.contains("call_1"));
    assert!(!dropped.contains("[block 1]"));
}

#[test]
fn crash_recovered_block_drops_provider_items() {
    let mut log = LogBuilder::new();
    log.push(user_message(turn_id(), "crash"));
    let assistant = log.push(assistant_message(
        turn_id(),
        step_id(),
        "partial",
        vec![provider_item()],
    ));
    let call = log.push(run_code_call("call_9", turn_id(), step_id(), "print(9)"));
    let result = log.push(tool_result_err("call_9", ToolError::Interrupted));
    log.push(block_completed(0, assistant, result, 1, "recovered"));
    log.push(SessionEvent::TurnEnd {
        turn_id: turn_id(),
        reason: TurnEndReason::Interrupted,
    });
    let events = log.envelopes();
    let _ = call;
    let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
    let assistant_item = history
        .items
        .iter()
        .find_map(|item| match item {
            HistoryItem::Assistant { provider_items, .. } => Some(provider_items),
            _ => None,
        })
        .unwrap();
    assert!(assistant_item.is_empty());
    let result_content = history
        .items
        .iter()
        .find_map(|item| match item {
            HistoryItem::ToolResult { content, .. } => Some(content.clone()),
            _ => None,
        })
        .unwrap();
    assert!(result_content.contains("INTERRUPTED"));
    assert!(result_content.ends_with("[block 0]"));
}

#[test]
fn normal_completed_block_before_open_next_request_retains_provider_items() {
    let mut log = LogBuilder::new();
    log.push(SessionEvent::TurnStart { turn_id: turn_id() });
    log.push(user_message(turn_id(), "crash"));
    let assistant = log.push(assistant_message(
        turn_id(),
        step_id(),
        "partial",
        vec![provider_item()],
    ));
    log.push(run_code_call("call_9", turn_id(), step_id(), "print(9)"));
    let result = log.push(tool_result_ok("call_9", "ok"));
    log.push(block_completed(0, assistant, result, 1, "block 0"));
    // The crash happened during the next request: only its header was committed, and
    // recovery appends only `turn/end { interrupted }` (no synthesized block).
    log.push(SessionEvent::RequestHeader {
        request_id: request_id(),
        turn_id: turn_id(),
        step_id: step2_id(),
        origin: origin(),
        protocol: RequestProtocol::Responses {
            state: ResponsesRequestState::Stateless,
        },
        reasoning: None,
        prompt_cache_key: None,
    });
    let mut events = log.envelopes();
    events.push(EventEnvelope::new(
        Seq(events.len() as u64),
        ts(),
        SessionEvent::TurnEnd {
            turn_id: turn_id(),
            reason: TurnEndReason::Interrupted,
        },
    ));
    let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
    let assistant_item = history
        .items
        .iter()
        .find_map(|item| match item {
            HistoryItem::Assistant { provider_items, .. } => Some(provider_items),
            _ => None,
        })
        .unwrap();
    assert_eq!(assistant_item.len(), 1);
}

#[test]
fn marked_crash_recovered_block_drops_provider_items() {
    let mut log = LogBuilder::new();
    log.push(user_message(turn_id(), "crash"));
    let assistant = log.push(assistant_message(
        turn_id(),
        step_id(),
        "partial",
        vec![provider_item()],
    ));
    log.push(run_code_call("call_9", turn_id(), step_id(), "print(9)"));
    let result = log.push(tool_result_ok("call_9", "ok"));
    log.push(block_completed(0, assistant, result, 1, "recovered"));
    log.push(SessionEvent::Diagnostic(SessionDiagnostic::Warning(
        DiagnosticWarning::CrashRecoveredBlock {
            block_id: BlockId::new(0),
        },
    )));
    log.push(SessionEvent::TurnEnd {
        turn_id: turn_id(),
        reason: TurnEndReason::Interrupted,
    });
    let events = log.envelopes();
    let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
    let assistant_item = history
        .items
        .iter()
        .find_map(|item| match item {
            HistoryItem::Assistant { provider_items, .. } => Some(provider_items),
            _ => None,
        })
        .unwrap();
    assert!(assistant_item.is_empty());
}

#[test]
fn provider_item_drops_record_origin_mismatch_with_exact_count() {
    let mut log = LogBuilder::new();
    log.push(user_message(turn_id(), "hi"));
    let assistant = log.push(assistant_message(
        turn_id(),
        step_id(),
        "answer",
        vec![provider_item(), provider_item()],
    ));
    log.push(block_completed(0, assistant, assistant, 0, "answer"));
    let events = log.envelopes();

    let matching = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
    assert!(matching.provider_item_drops.is_empty());
    let assistant_items = matching
        .items
        .iter()
        .filter_map(|item| match item {
            HistoryItem::Assistant { provider_items, .. } => Some(provider_items.len()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(assistant_items, vec![2]);

    let changed_origin = OriginIdentity {
        model: ModelId::try_new("other-model".to_owned()).unwrap(),
        ..origin()
    };
    let mismatched =
        ProjectionEngine::derive_model_history(&events, &changed_origin, Some(turn_id()));
    assert_eq!(
        mismatched.provider_item_drops,
        vec![ProviderItemDrop {
            seq: assistant,
            block_id: Some(BlockId(0)),
            reason: "origin_mismatch".to_owned(),
            count: 2,
            kinds: BTreeMap::from([("reasoning".to_owned(), 2)]),
        }]
    );
    for item in &mismatched.items {
        if let HistoryItem::Assistant { provider_items, .. } = item {
            assert!(provider_items.is_empty());
        }
    }
}

#[test]
fn provider_item_drops_record_crash_recovered_and_altered_blocks() {
    let mut log = LogBuilder::new();
    log.push(user_message(turn_id(), "turn"));
    let b0_assistant = log.push(assistant_message(
        turn_id(),
        step_id(),
        "recovered",
        vec![provider_item(), provider_item()],
    ));
    log.push(run_code_call("call_0", turn_id(), step_id(), "print(0)"));
    let b0_result = log.push(tool_result_err("call_0", ToolError::Interrupted));
    log.push(block_completed(0, b0_assistant, b0_result, 1, "recovered"));

    let b1_assistant = log.push(assistant_message(
        turn_id(),
        step2_id(),
        "altered",
        vec![provider_item(), provider_item()],
    ));
    log.push(run_code_call("call_1", turn_id(), step2_id(), "print(1)"));
    let b1_result = log.push(tool_result_ok("call_1", "r1"));
    log.push(block_completed(1, b1_assistant, b1_result, 1, "altered"));

    log.push(compaction_start(
        compaction2_id(),
        CompactionTrigger::ModelBlocks,
    ));
    log.push(prune_event(
        compaction2_id(),
        b1_result,
        1,
        "[block 1 · tool result dropped]",
    ));
    log.push(compaction_end(compaction2_id(), CompactionStatus::Ok));

    let events = log.envelopes();
    let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
    assert_eq!(
        history.provider_item_drops,
        vec![
            ProviderItemDrop {
                seq: b0_assistant,
                block_id: Some(BlockId(0)),
                reason: "crash_recovered".to_owned(),
                count: 2,
                kinds: BTreeMap::from([("reasoning".to_owned(), 2)]),
            },
            ProviderItemDrop {
                seq: b1_assistant,
                block_id: Some(BlockId(1)),
                reason: "altered".to_owned(),
                count: 2,
                kinds: BTreeMap::from([("reasoning".to_owned(), 2)]),
            },
        ]
    );
    for item in &history.items {
        if let HistoryItem::Assistant { provider_items, .. } = item {
            assert!(provider_items.is_empty());
        }
    }
}

#[test]
fn provider_item_drops_record_shadowed_block_and_match_delta() {
    let mut log = LogBuilder::new();
    log.push(user_message(turn_id(), "turn one"));
    let b0_assistant = log.push(assistant_message(
        turn_id(),
        step_id(),
        "a0",
        vec![provider_item(), provider_item()],
    ));
    let b0_call = log.push(run_code_call("call_0", turn_id(), step_id(), "print(0)"));
    let b0_result = log.push(tool_result_ok("call_0", "r0"));
    let b0_block = log.push(block_completed(0, b0_assistant, b0_result, 1, "block 0"));
    let b1_assistant = log.push(assistant_message(
        turn_id(),
        step2_id(),
        "a1",
        vec![provider_item()],
    ));
    log.push(run_code_call("call_1", turn_id(), step2_id(), "print(1)"));
    let b1_result = log.push(tool_result_ok("call_1", "r1"));
    log.push(block_completed(1, b1_assistant, b1_result, 1, "block 1"));
    log.push(compaction_start(
        compaction_id(),
        CompactionTrigger::ModelBlocks,
    ));
    log.push(summary_event(
        compaction_id(),
        0,
        0,
        b0_assistant,
        vec![b0_assistant, b0_call, b0_result, b0_block],
        "sum b0",
    ));
    let end_seq = log.push(compaction_end(compaction_id(), CompactionStatus::Ok));
    let events = log.envelopes();
    let full = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
    assert_eq!(
        full.provider_item_drops,
        vec![ProviderItemDrop {
            seq: b0_assistant,
            block_id: Some(BlockId(0)),
            reason: "shadowed".to_owned(),
            count: 2,
            kinds: BTreeMap::from([("reasoning".to_owned(), 2)]),
        }]
    );
    let delta =
        ProjectionEngine::derive_model_history_delta(&events, &origin(), Some(turn_id()), end_seq);
    assert_eq!(delta.provider_item_drops, full.provider_item_drops);
}

#[test]
fn provider_item_drops_record_missing_block() {
    let mut log = LogBuilder::new();
    log.push(user_message(turn_id(), "tail"));
    let assistant = log.push(assistant_message(
        turn_id(),
        step_id(),
        "partial",
        vec![provider_item()],
    ));
    let events = log.envelopes();
    let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
    assert_eq!(
        history.provider_item_drops,
        vec![ProviderItemDrop {
            seq: assistant,
            block_id: None,
            reason: "block_missing".to_owned(),
            count: 1,
            kinds: BTreeMap::from([("reasoning".to_owned(), 1)]),
        }]
    );
}

#[test]
fn shared_anchor_summaries_supersede_with_transitive_closure() {
    let mut log = LogBuilder::new();
    log.push(user_message(turn_id(), "turns"));
    let b0_assistant = log.push(assistant_message(turn_id(), step_id(), "a0", Vec::new()));
    let b0_call = log.push(run_code_call("call_0", turn_id(), step_id(), "print(0)"));
    let b0_result = log.push(tool_result_ok("call_0", "r0"));
    let b0_block = log.push(block_completed(0, b0_assistant, b0_result, 1, "block 0"));
    let b1_assistant = log.push(assistant_message(turn_id(), step2_id(), "a1", Vec::new()));
    let b1_call = log.push(run_code_call("call_1", turn_id(), step2_id(), "print(1)"));
    let b1_result = log.push(tool_result_ok("call_1", "r1"));
    let b1_block = log.push(block_completed(1, b1_assistant, b1_result, 1, "block 1"));
    let b2_assistant = log.push(assistant_message(
        turn2_id(),
        step2_id(),
        "final",
        Vec::new(),
    ));
    let b2_block = log.push(block_completed(2, b2_assistant, b2_assistant, 0, "block 2"));
    log.push(compaction_start(
        compaction_id(),
        CompactionTrigger::ModelBlocks,
    ));
    let s1 = log.push(summary_event(
        compaction_id(),
        0,
        0,
        b0_assistant,
        vec![b0_assistant, b0_call, b0_result, b0_block],
        "first summary",
    ));
    log.push(compaction_end(compaction_id(), CompactionStatus::Ok));
    log.push(compaction_start(
        compaction2_id(),
        CompactionTrigger::ModelBlocks,
    ));
    // The newer summary only names S1's event seq; closure must add S1's anchor and shadowed seqs.
    log.push(summary_event(
        compaction2_id(),
        0,
        1,
        b0_assistant,
        vec![s1, b1_assistant, b1_call, b1_result, b1_block],
        "merged summary",
    ));
    log.push(compaction_end(compaction2_id(), CompactionStatus::Ok));
    let events = log.envelopes();
    let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
    let summaries: Vec<_> = history
        .items
        .iter()
        .filter_map(|item| match item {
            HistoryItem::CompactedSummary { text, tag, .. } => Some((text.clone(), tag.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].0, "merged summary");
    assert_eq!(summaries[0].1, "[summary block 0–1]");
    assert_eq!(history.live_summaries.len(), 1);
    assert_eq!(history.live_blocks.len(), 1);
    assert_eq!(history.live_blocks[0].block_id, BlockId::new(2));
    assert_eq!(history.compactable_units.len(), 2);
    assert!(matches!(
        history.compactable_units[0],
        CompactableUnit::LiveSummary(_)
    ));
    assert!(matches!(
        history.compactable_units[1],
        CompactableUnit::LiveBlock(_)
    ));
    let _ = b2_block;
}

#[test]
fn merging_summary_does_not_shadow_creating_block_outside_range() {
    let mut log = LogBuilder::new();
    log.push(user_message(turn_id(), "turns"));
    let b0_assistant = log.push(assistant_message(turn_id(), step_id(), "a0", Vec::new()));
    let b0_call = log.push(run_code_call("call_0", turn_id(), step_id(), "print(0)"));
    let b0_result = log.push(tool_result_ok("call_0", "r0"));
    log.push(block_completed(0, b0_assistant, b0_result, 1, "block 0"));
    let b1_assistant = log.push(assistant_message(turn_id(), step2_id(), "a1", Vec::new()));
    let b1_call = log.push(run_code_call("call_1", turn_id(), step2_id(), "print(1)"));
    let b1_result = log.push(tool_result_ok("call_1", "r1"));
    log.push(block_completed(1, b1_assistant, b1_result, 1, "block 1"));

    let step3: StepId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c33".parse().unwrap();
    let b2_assistant = log.push(assistant_message(
        turn_id(),
        step3,
        "compacting",
        Vec::new(),
    ));
    log.push(run_code_call("call_2", turn_id(), step3, "compact()"));
    log.push(compaction_start(
        compaction_id(),
        CompactionTrigger::ModelBlocks,
    ));
    let s1 = log.push(summary_event(
        compaction_id(),
        0,
        1,
        b0_assistant,
        vec![
            b0_assistant,
            b0_call,
            b0_result,
            b1_assistant,
            b1_call,
            b1_result,
        ],
        "first summary",
    ));
    log.push(compaction_end(compaction_id(), CompactionStatus::Ok));
    let b2_result = log.push(tool_result_ok("call_2", "B2-RESULT"));
    log.push(block_completed(2, b2_assistant, b2_result, 1, "block 2"));

    let step4: StepId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c43".parse().unwrap();
    let b3_assistant = log.push(assistant_message(turn_id(), step4, "merging", Vec::new()));
    log.push(run_code_call("call_3", turn_id(), step4, "merge()"));
    log.push(compaction_start(
        compaction2_id(),
        CompactionTrigger::ModelBlocks,
    ));
    // The merged summary names S1's own event seq, which lies inside b2's seq range.
    let s2 = log.push(summary_event(
        compaction2_id(),
        0,
        1,
        b0_assistant,
        vec![s1],
        "merged summary",
    ));
    log.push(compaction_end(compaction2_id(), CompactionStatus::Ok));
    let b3_result = log.push(tool_result_ok("call_3", "B3-RESULT"));
    log.push(block_completed(3, b3_assistant, b3_result, 1, "block 3"));

    let step5: StepId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c53".parse().unwrap();
    let compaction3: CompactionId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c36".parse().unwrap();
    let b4_assistant = log.push(assistant_message(
        turn_id(),
        step5,
        "merging again",
        Vec::new(),
    ));
    log.push(run_code_call("call_4", turn_id(), step5, "merge2()"));
    log.push(compaction_start(
        compaction3,
        CompactionTrigger::ModelBlocks,
    ));
    // The second merge names S2's event seq, inside b3's seq range.
    log.push(summary_event(
        compaction3,
        0,
        1,
        b0_assistant,
        vec![s2],
        "merged summary again",
    ));
    log.push(compaction_end(compaction3, CompactionStatus::Ok));
    let b4_result = log.push(tool_result_ok("call_4", "B4-RESULT"));
    log.push(block_completed(4, b4_assistant, b4_result, 1, "block 4"));

    let events = log.envelopes();
    let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
    let live_ids: Vec<BlockId> = history
        .live_blocks
        .iter()
        .map(|block| block.block_id)
        .collect();
    assert_eq!(
        live_ids,
        vec![BlockId::new(2), BlockId::new(3), BlockId::new(4)]
    );
    for marker in ["B2-RESULT", "B3-RESULT", "B4-RESULT"] {
        assert!(
            history.items.iter().any(|item| matches!(
                item,
                HistoryItem::ToolResult { content, .. } if content.starts_with(marker)
            )),
            "live block result {marker} stays projected"
        );
    }
    assert!(history.items.iter().any(|item| matches!(
        item,
        HistoryItem::Assistant { content, .. }
            if content.iter().any(|part| matches!(
                part,
                AssistantPart::Text { text } if text == "compacting"
            ))
    )));
}

#[test]
fn instructions_replace_in_place_without_historical_replay() {
    let mut log = LogBuilder::new();
    log.push(SessionEvent::SystemMessage {
        text: "old system".to_owned(),
        sha256: Sha256Digest::from_array([1; 32]),
    });
    log.push(SessionEvent::InstructionsSnapshot {
        sha256: Sha256Digest::from_array([2; 32]),
        files: vec![PathBuf::from("AGENTS.md")],
        text: "old instructions".to_owned(),
    });
    log.push(user_message(turn_id(), "hello"));
    log.push(SessionEvent::SystemMessage {
        text: "new system".to_owned(),
        sha256: Sha256Digest::from_array([3; 32]),
    });
    log.push(SessionEvent::InstructionsSnapshot {
        sha256: Sha256Digest::from_array([4; 32]),
        files: vec![PathBuf::from("AGENTS.md"), PathBuf::from("AGENTS.local.md")],
        text: "new instructions".to_owned(),
    });
    let events = log.envelopes();
    let history = ProjectionEngine::derive_model_history(&events, &origin(), None);
    assert_eq!(history.system_prompt.as_deref(), Some("new system"));
    let snapshot = history.instructions_snapshot.as_ref().unwrap();
    assert_eq!(snapshot.text, "new instructions");
    assert_eq!(snapshot.files.len(), 2);
    assert_eq!(
        history.items[0],
        HistoryItem::ProjectInstructions {
            text: "new instructions".to_owned()
        }
    );
    assert_eq!(
        history
            .items
            .iter()
            .filter(|item| matches!(item, HistoryItem::ProjectInstructions { .. }))
            .count(),
        1
    );
    // A newest empty snapshot removes the project-instructions item.
    let mut empty_log = LogBuilder::new();
    empty_log.events = log.events.clone();
    empty_log.push(SessionEvent::InstructionsSnapshot {
        sha256: Sha256Digest::from_array([5; 32]),
        files: Vec::new(),
        text: String::new(),
    });
    let events = empty_log.envelopes();
    let history = ProjectionEngine::derive_model_history(&events, &origin(), None);
    assert_eq!(history.instructions_snapshot.as_ref().unwrap().text, "");
    assert!(
        history
            .items
            .iter()
            .all(|item| !matches!(item, HistoryItem::ProjectInstructions { .. }))
    );
}

#[test]
fn compactable_partitions_reflect_prune_and_uncommitted_transactions_are_ignored() {
    let mut log = LogBuilder::new();
    log.push(user_message(turn_id(), "go"));
    let b0_assistant = log.push(assistant_message(turn_id(), step_id(), "a0", Vec::new()));
    let b0_call = log.push(run_code_call("call_0", turn_id(), step_id(), "print(0)"));
    let b0_result = log.push(tool_result_ok("call_0", "r0"));
    let b0_block = log.push(block_completed(0, b0_assistant, b0_result, 1, "block 0"));
    let b1_assistant = log.push(assistant_message(turn_id(), step2_id(), "a1", Vec::new()));
    let _b1_call = log.push(run_code_call("call_1", turn_id(), step2_id(), "print(1)"));
    let b1_result = log.push(tool_result_ok("call_1", "original result"));
    let b1_block = log.push(block_completed(1, b1_assistant, b1_result, 1, "block 1"));
    let b2_assistant = log.push(assistant_message(
        turn2_id(),
        step2_id(),
        "done",
        Vec::new(),
    ));
    log.push(block_completed(2, b2_assistant, b2_assistant, 0, "block 2"));
    log.push(compaction_start(
        compaction_id(),
        CompactionTrigger::ModelBlocks,
    ));
    log.push(summary_event(
        compaction_id(),
        0,
        0,
        b0_assistant,
        vec![b0_assistant, b0_call, b0_result, b0_block],
        "sum0",
    ));
    let placeholder =
        "[block 1 · tool result dropped (call call_1, seq 9); use context.recall(block_id=\"b1\")]";
    log.push(prune_event(compaction_id(), b1_result, 1, placeholder));
    log.push(compaction_end(compaction_id(), CompactionStatus::Ok));
    let events = log.envelopes();
    let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
    assert_eq!(history.live_blocks.len(), 2);
    assert_eq!(history.live_blocks[0].block_id, BlockId::new(1));
    assert_eq!(history.live_blocks[1].block_id, BlockId::new(2));
    assert_eq!(history.live_blocks[0].tool_results, 0);
    let expected_b1_chars = char_count("a1") + char_count("print(1)") + char_count(placeholder);
    assert_eq!(history.live_blocks[0].chars, expected_b1_chars);
    assert_eq!(history.live_summaries.len(), 1);
    assert_eq!(history.live_summaries[0].chars, char_count("sum0"));
    assert_eq!(history.compactable_units.len(), 3);
    assert!(matches!(
        history.compactable_units[0],
        CompactableUnit::LiveSummary(_)
    ));
    assert!(matches!(
        history.compactable_units[1],
        CompactableUnit::LiveBlock(_)
    ));
    assert!(matches!(
        history.compactable_units[2],
        CompactableUnit::LiveBlock(_)
    ));
    let aggregate = history.compactable_aggregate();
    assert_eq!(aggregate.count, 2);
    assert_eq!(aggregate.tool_results, 0);
    assert_eq!(aggregate.span.unwrap().from, BlockId::new(1));
    assert_eq!(aggregate.span.unwrap().to, BlockId::new(2));
    let _ = b1_block;

    // Unclosed transaction: prune/summary ignored entirely.
    let mut open_log = LogBuilder::new();
    open_log.events = log.events[..14].to_vec();
    open_log.push(compaction_start(
        compaction2_id(),
        CompactionTrigger::ModelBlocks,
    ));
    open_log.push(summary_event(
        compaction2_id(),
        0,
        0,
        b0_assistant,
        vec![b0_assistant, b0_call, b0_result, b0_block],
        "uncommitted",
    ));
    open_log.push(prune_event(compaction2_id(), b1_result, 1, "[dropped]"));
    let open_events = open_log.envelopes();
    let history = ProjectionEngine::derive_model_history(&open_events, &origin(), Some(turn_id()));
    assert_eq!(history.live_blocks.len(), 3);
    assert!(history.live_summaries.is_empty());
    let result_content = history.items.iter().find_map(|item| match item {
        HistoryItem::ToolResult { content, .. } if content.starts_with("original result") => {
            Some(())
        }
        _ => None,
    });
    assert!(result_content.is_some());

    // Failed transaction: same as unclosed.
    let mut failed_log = LogBuilder::new();
    failed_log.events = open_log.events.clone();
    failed_log.push(compaction_end(
        compaction2_id(),
        CompactionStatus::Failed {
            error: "boom".to_owned(),
        },
    ));
    let failed_events = failed_log.envelopes();
    let history =
        ProjectionEngine::derive_model_history(&failed_events, &origin(), Some(turn_id()));
    assert_eq!(history.live_blocks.len(), 3);
    assert!(history.live_summaries.is_empty());
}

#[test]
fn exact_usage_clears_on_committed_compaction_and_measured_tokens_are_exact() {
    let mut log = LogBuilder::new();
    log.push(user_message(turn_id(), "start"));
    log.push(SessionEvent::Usage {
        request_id: request_id(),
        attempt: NonZeroU32::MIN,
        input_tokens: 100,
        output_tokens: 10,
        reasoning_tokens: None,
        cached_input_tokens: None,
    });
    let b0_assistant = log.push(assistant_message(turn_id(), step_id(), "a0", Vec::new()));
    let b0_call = log.push(run_code_call("call_0", turn_id(), step_id(), "print(0)"));
    let b0_result = log.push(tool_result_ok("call_0", "r0"));
    let b0_block = log.push(block_completed(0, b0_assistant, b0_result, 1, "block 0"));
    log.push(SessionEvent::Usage {
        request_id: request_id(),
        attempt: NonZeroU32::MIN,
        input_tokens: 150,
        output_tokens: 10,
        reasoning_tokens: None,
        cached_input_tokens: None,
    });
    let b1_assistant = log.push(assistant_message(turn_id(), step2_id(), "a1", Vec::new()));
    let b1_result = log.push(tool_result_ok("call_1", "r1"));
    log.push(block_completed(1, b1_assistant, b1_result, 1, "block 1"));
    log.push(SessionEvent::Usage {
        request_id: request_id(),
        attempt: NonZeroU32::MIN,
        input_tokens: 220,
        output_tokens: 10,
        reasoning_tokens: None,
        cached_input_tokens: None,
    });
    log.push(SessionEvent::CompactionReminder {
        tier: ReminderTier::Soft,
        message: "remember to compact".to_owned(),
        input_tokens: 220,
        effective_input_tokens: 869_952,
        images: ImageAggregate::default(),
        compactable: CompactableAggregate::default(),
        summaries: SummaryAggregate::default(),
        memory: None,
    });
    let events = log.envelopes();
    let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
    assert_eq!(history.last_input_tokens, Some(220));
    assert_eq!(history.active_reminder_tier, Some(ReminderTier::Soft));
    let b0 = history
        .live_blocks
        .iter()
        .find(|block| block.block_id == BlockId::new(0))
        .unwrap();
    let b1 = history
        .live_blocks
        .iter()
        .find(|block| block.block_id == BlockId::new(1))
        .unwrap();
    assert_eq!(b0.measured_tokens, Some(50));
    assert_eq!(b1.measured_tokens, Some(70));

    // A committed compaction clears exact input tokens and the active reminder.
    let mut compacted = LogBuilder::new();
    compacted.events = log.events.clone();
    compacted.push(compaction_start(
        compaction_id(),
        CompactionTrigger::ModelBlocks,
    ));
    compacted.push(summary_event(
        compaction_id(),
        0,
        0,
        b0_assistant,
        vec![b0_assistant, b0_call, b0_result, b0_block],
        "sum0",
    ));
    compacted.push(compaction_end(compaction_id(), CompactionStatus::Ok));
    let compacted_events = compacted.envelopes();
    let history =
        ProjectionEngine::derive_model_history(&compacted_events, &origin(), Some(turn_id()));
    assert_eq!(history.last_input_tokens, None);
    assert_eq!(history.active_reminder_tier, None);
    assert_eq!(history.live_blocks.len(), 1);
    assert_eq!(history.live_blocks[0].block_id, BlockId::new(1));
    assert_eq!(history.live_blocks[0].measured_tokens, Some(70));
}

#[test]
fn chain_tip_and_reset_reasons_are_derived_from_the_log() {
    let mut log = LogBuilder::new();
    log.push(user_message(turn_id(), "hi"));
    log.push(SessionEvent::RequestHeader {
        request_id: request_id(),
        turn_id: turn_id(),
        step_id: step_id(),
        origin: origin(),
        protocol: RequestProtocol::Responses {
            state: ResponsesRequestState::Stateless,
        },
        reasoning: None,
        prompt_cache_key: None,
    });
    log.push(SessionEvent::ResponseChain {
        chain_id: chain_id(),
        response_id: response_id("resp_1"),
        provider: provider_id(),
        model: model_id(),
        api: ApiProtocol::Responses,
        request_id: request_id(),
    });
    let events = log.envelopes();
    let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
    let tip = history.chain_tip.as_ref().unwrap();
    assert_eq!(tip.response_id, response_id("resp_1"));
    assert_eq!(history.chain_reset_needed, None);

    let changed_model = OriginIdentity {
        model: ModelId::try_new("other".to_owned()).unwrap(),
        ..origin()
    };
    let history = ProjectionEngine::derive_model_history(&events, &changed_model, Some(turn_id()));
    assert_eq!(
        history.chain_reset_needed,
        Some(ChainResetReason::ModelChange)
    );
    let changed_provider = OriginIdentity {
        base_url: BaseUrl::parse("https://other.example/v1").unwrap(),
        ..origin()
    };
    let history =
        ProjectionEngine::derive_model_history(&events, &changed_provider, Some(turn_id()));
    assert_eq!(
        history.chain_reset_needed,
        Some(ChainResetReason::ProviderChange)
    );
    let changed_prompt = OriginIdentity {
        prompt_sha256: Sha256Digest::from_array([9; 32]),
        ..origin()
    };
    let history = ProjectionEngine::derive_model_history(&events, &changed_prompt, Some(turn_id()));
    assert_eq!(
        history.chain_reset_needed,
        Some(ChainResetReason::SystemPromptChange)
    );
    let changed_sdk = OriginIdentity {
        sdk_sha256: Sha256Digest::from_array([8; 32]),
        ..origin()
    };
    let history = ProjectionEngine::derive_model_history(&events, &changed_sdk, Some(turn_id()));
    assert_eq!(
        history.chain_reset_needed,
        Some(ChainResetReason::ToolsChange)
    );
    let changed_api = OriginIdentity {
        api: ApiProtocol::ChatCompletions,
        ..origin()
    };
    let history = ProjectionEngine::derive_model_history(&events, &changed_api, Some(turn_id()));
    assert_eq!(
        history.chain_reset_needed,
        Some(ChainResetReason::ProtocolChange)
    );

    // Committed compaction after the chain tip resets the chain.
    let mut compacted = LogBuilder::new();
    compacted.events = log.events.clone();
    compacted.push(compaction_end(compaction_id(), CompactionStatus::Ok));
    let compacted_events = compacted.envelopes();
    let history =
        ProjectionEngine::derive_model_history(&compacted_events, &origin(), Some(turn_id()));
    assert_eq!(
        history.chain_reset_needed,
        Some(ChainResetReason::Compaction)
    );

    // A logged chain reset clears the tip and the pending reset.
    let mut reset = LogBuilder::new();
    reset.events = log.events.clone();
    reset.push(SessionEvent::ResponseChainReset {
        reason: ChainResetReason::ManualReset,
        previous_response_id: Some(response_id("resp_1")),
    });
    let reset_events = reset.envelopes();
    let history = ProjectionEngine::derive_model_history(&reset_events, &origin(), Some(turn_id()));
    assert!(history.chain_tip.is_none());
    assert_eq!(history.chain_reset_needed, None);

    // A protocol state change on a later request header resets the chain.
    let mut state_changed = LogBuilder::new();
    state_changed.events = log.events.clone();
    state_changed.push(SessionEvent::RequestHeader {
        request_id: "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c99".parse().unwrap(),
        turn_id: turn_id(),
        step_id: step_id(),
        origin: origin(),
        protocol: RequestProtocol::Responses {
            state: ResponsesRequestState::Stateful {
                previous_response_id: None,
            },
        },
        reasoning: None,
        prompt_cache_key: None,
    });
    let state_events = state_changed.envelopes();
    let history = ProjectionEngine::derive_model_history(&state_events, &origin(), Some(turn_id()));
    assert_eq!(
        history.chain_reset_needed,
        Some(ChainResetReason::ResponseStateChange)
    );

    // A chain link without its request header is unusable.
    let mut orphan = LogBuilder::new();
    orphan.push(SessionEvent::ResponseChain {
        chain_id: chain_id(),
        response_id: response_id("resp_1"),
        provider: provider_id(),
        model: model_id(),
        api: ApiProtocol::Responses,
        request_id: request_id(),
    });
    let orphan_events = orphan.envelopes();
    let history =
        ProjectionEngine::derive_model_history(&orphan_events, &origin(), Some(turn_id()));
    assert_eq!(
        history.chain_reset_needed,
        Some(ChainResetReason::StateUnavailable)
    );
}

#[test]
fn failed_or_cancelled_stateful_continuation_does_not_reset_chain() {
    let first_request: RequestId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c98".parse().unwrap();
    let second_request: RequestId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c99".parse().unwrap();
    let third_request: RequestId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c9a".parse().unwrap();
    let mut log = LogBuilder::new();
    log.push(user_message(turn_id(), "hi"));
    log.push(SessionEvent::RequestHeader {
        request_id: first_request,
        turn_id: turn_id(),
        step_id: step_id(),
        origin: origin(),
        protocol: RequestProtocol::Responses {
            state: ResponsesRequestState::Stateful {
                previous_response_id: None,
            },
        },
        reasoning: None,
        prompt_cache_key: None,
    });
    log.push(SessionEvent::ResponseChain {
        chain_id: chain_id(),
        response_id: response_id("resp_1"),
        provider: provider_id(),
        model: model_id(),
        api: ApiProtocol::Responses,
        request_id: first_request,
    });
    // A failed/cancelled stateful continuation logs its request header (with a different
    // previous_response_id) and a failure, but never a ResponseChain. It must neither reset
    // the chain nor advance the tip.
    log.push(SessionEvent::RequestHeader {
        request_id: second_request,
        turn_id: turn_id(),
        step_id: step2_id(),
        origin: origin(),
        protocol: RequestProtocol::Responses {
            state: ResponsesRequestState::Stateful {
                previous_response_id: Some(response_id("resp_1")),
            },
        },
        reasoning: None,
        prompt_cache_key: None,
    });
    log.push(SessionEvent::RequestFailed {
        request_id: second_request,
        turn_id: turn_id(),
        step_id: step2_id(),
        attempts: NonZeroU32::new(1).unwrap(),
        error: ProviderErrorSummary {
            kind: ProviderErrorKind::Cancelled,
            message: "cancelled".to_owned(),
            status_code: None,
            provider_request_id: None,
        },
    });
    let events = log.envelopes();
    let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
    assert_eq!(
        history.chain_tip.as_ref().unwrap().response_id,
        response_id("resp_1")
    );
    assert_eq!(history.chain_reset_needed, None);

    // Only a committed ResponseChain advances the tip.
    let mut advanced = LogBuilder::new();
    advanced.events = log.events.clone();
    advanced.push(SessionEvent::RequestHeader {
        request_id: third_request,
        turn_id: turn_id(),
        step_id: step2_id(),
        origin: origin(),
        protocol: RequestProtocol::Responses {
            state: ResponsesRequestState::Stateful {
                previous_response_id: Some(response_id("resp_1")),
            },
        },
        reasoning: None,
        prompt_cache_key: None,
    });
    advanced.push(SessionEvent::ResponseChain {
        chain_id: chain_id(),
        response_id: response_id("resp_2"),
        provider: provider_id(),
        model: model_id(),
        api: ApiProtocol::Responses,
        request_id: third_request,
    });
    let advanced_events = advanced.envelopes();
    let history =
        ProjectionEngine::derive_model_history(&advanced_events, &origin(), Some(turn_id()));
    assert_eq!(
        history.chain_tip.as_ref().unwrap().response_id,
        response_id("resp_2")
    );
    assert_eq!(history.chain_reset_needed, None);
}

#[test]
fn real_protocol_state_changes_still_reset_the_chain() {
    let first_request: RequestId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c98".parse().unwrap();
    let later_request: RequestId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c99".parse().unwrap();
    // A stateful chain followed by a stateless request header resets as a state change.
    let mut log = LogBuilder::new();
    log.push(user_message(turn_id(), "hi"));
    log.push(SessionEvent::RequestHeader {
        request_id: first_request,
        turn_id: turn_id(),
        step_id: step_id(),
        origin: origin(),
        protocol: RequestProtocol::Responses {
            state: ResponsesRequestState::Stateful {
                previous_response_id: None,
            },
        },
        reasoning: None,
        prompt_cache_key: None,
    });
    log.push(SessionEvent::ResponseChain {
        chain_id: chain_id(),
        response_id: response_id("resp_1"),
        provider: provider_id(),
        model: model_id(),
        api: ApiProtocol::Responses,
        request_id: first_request,
    });
    log.push(SessionEvent::RequestHeader {
        request_id: later_request,
        turn_id: turn_id(),
        step_id: step2_id(),
        origin: origin(),
        protocol: RequestProtocol::Responses {
            state: ResponsesRequestState::Stateless,
        },
        reasoning: None,
        prompt_cache_key: None,
    });
    let events = log.envelopes();
    let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
    assert_eq!(
        history.chain_reset_needed,
        Some(ChainResetReason::ResponseStateChange)
    );
    // A Chat Completions chain followed by a Responses header resets as a protocol change.
    let mut chat = LogBuilder::new();
    chat.push(user_message(turn_id(), "hi"));
    let chat_origin = OriginIdentity {
        api: ApiProtocol::ChatCompletions,
        ..origin()
    };
    chat.push(SessionEvent::RequestHeader {
        request_id: first_request,
        turn_id: turn_id(),
        step_id: step_id(),
        origin: chat_origin,
        protocol: RequestProtocol::ChatCompletions,
        reasoning: None,
        prompt_cache_key: None,
    });
    chat.push(SessionEvent::ResponseChain {
        chain_id: chain_id(),
        response_id: response_id("resp_chat"),
        provider: provider_id(),
        model: model_id(),
        api: ApiProtocol::ChatCompletions,
        request_id: first_request,
    });
    chat.push(SessionEvent::RequestHeader {
        request_id: later_request,
        turn_id: turn_id(),
        step_id: step2_id(),
        origin: origin(),
        protocol: RequestProtocol::Responses {
            state: ResponsesRequestState::Stateless,
        },
        reasoning: None,
        prompt_cache_key: None,
    });
    let chat_events = chat.envelopes();
    let history = ProjectionEngine::derive_model_history(&chat_events, &origin(), Some(turn_id()));
    assert_eq!(
        history.chain_reset_needed,
        Some(ChainResetReason::ProtocolChange)
    );
    // Direct kind comparisons ignore only previous_response_id.
    assert_eq!(
        protocol_change_reason(
            &RequestProtocol::ChatCompletions,
            &RequestProtocol::Responses {
                state: ResponsesRequestState::Stateless,
            },
        ),
        Some(ChainResetReason::ProtocolChange)
    );
    assert_eq!(
        protocol_change_reason(
            &RequestProtocol::Responses {
                state: ResponsesRequestState::Stateless,
            },
            &RequestProtocol::Responses {
                state: ResponsesRequestState::Stateful {
                    previous_response_id: Some(response_id("resp_1")),
                },
            },
        ),
        Some(ChainResetReason::ResponseStateChange)
    );
    assert_eq!(
        protocol_change_reason(
            &RequestProtocol::Responses {
                state: ResponsesRequestState::Stateful {
                    previous_response_id: None,
                },
            },
            &RequestProtocol::Responses {
                state: ResponsesRequestState::Stateful {
                    previous_response_id: Some(response_id("resp_2")),
                },
            },
        ),
        None
    );
}

#[test]
fn runtime_notices_attach_to_adjacent_tool_result_or_emit_in_place() {
    let mut log = LogBuilder::new();
    log.push(user_message(turn_id(), "go"));
    let assistant = log.push(assistant_message(turn_id(), step_id(), "a", Vec::new()));
    log.push(run_code_call("call_0", turn_id(), step_id(), "print(0)"));
    let result = log.push(tool_result_ok("call_0", "r0"));
    log.push(block_completed(0, assistant, result, 1, "block 0"));
    log.push(SessionEvent::RuntimeReset {
        reason: ResetReason::AppRestart,
    });
    let events = log.envelopes();
    let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
    let last = history.items.last().unwrap();
    let HistoryItem::ToolResult { suffix_notices, .. } = last else {
        panic!("expected trailing tool result");
    };
    assert_eq!(suffix_notices.len(), 1);
    assert!(suffix_notices[0].contains("app_restart"));
    assert!(
        history
            .items
            .iter()
            .all(|item| !matches!(item, HistoryItem::RuntimeNotice { .. }))
    );

    // A reset without an adjacent tool result is emitted as a runtime notice item.
    let mut in_place = LogBuilder::new();
    in_place.push(user_message(turn_id(), "go"));
    in_place.push(SessionEvent::RuntimeReset {
        reason: ResetReason::Timeout,
    });
    let events = in_place.envelopes();
    let history = ProjectionEngine::derive_model_history(&events, &origin(), None);
    assert!(history.items.iter().any(
        |item| matches!(item, HistoryItem::RuntimeNotice { text } if text.contains("timeout"))
    ));
}

#[test]
fn ui_projection_exposes_timeline_approvals_compaction_and_context() {
    let mut log = LogBuilder::new();
    let turn = turn_id();
    log.push(SessionEvent::TurnStart { turn_id: turn });
    log.push(user_message(turn, "hello"));
    let assistant = log.push(assistant_message(turn, step_id(), "answer", Vec::new()));
    let call = call_id("call_1");
    log.push(SessionEvent::ToolCall {
        call_id: call.clone(),
        turn_id: turn,
        step_id: step_id(),
        payload: ToolCallPayload::RunCode(harutal_core::tools::RunCodeArgs {
            code: "print(1)".to_owned(),
            timeout: None,
        }),
    });
    log.push(SessionEvent::ProgramStart {
        call_id: call.clone(),
        code: "print(1)".to_owned(),
        timeout: Duration::from_secs(30),
    });
    log.push(SessionEvent::ProgramOutput {
        call_id: call.clone(),
        stream: OutputStream::Stdout,
        text: "1\n".to_owned(),
    });
    log.push(SessionEvent::ProgramEnd {
        call_id: call.clone(),
        outcome: ProgramOutcome::Ok { value: None },
        duration: Duration::from_millis(5),
    });
    let result = log.push(tool_result_ok("call_1", "ok"));
    log.push(block_completed(0, assistant, result, 1, "block 0"));
    log.push(SessionEvent::TurnEnd {
        turn_id: turn,
        reason: TurnEndReason::Complete,
    });
    log.push(SessionEvent::ApprovalRequested {
        approval_id: approval_id(),
        call_id: call_id("nested_1"),
        call: harutal_core::tools::HostToolCall::FsList(harutal_core::tools::FsListArgs {
            path: None,
        }),
        grant_key: SessionGrantKey::ShellExec {
            command: "ls".to_owned(),
            resolved_cwd: PathBuf::from("/workspace"),
        },
        reason: Some("list files".to_owned()),
    });
    log.push(SessionEvent::ApprovalDecided {
        approval_id: approval_id(),
        decision: ApprovalDecision::Once,
        decided_by: ApprovalActor::User,
    });
    log.push(compaction_start(
        compaction_id(),
        CompactionTrigger::ModelBlocks,
    ));
    log.push(summary_event(
        compaction_id(),
        0,
        0,
        assistant,
        vec![assistant, result],
        "sum",
    ));
    log.push(compaction_end(compaction_id(), CompactionStatus::Ok));
    log.push(SessionEvent::CompactionReminder {
        tier: ReminderTier::Hard,
        message: "compact".to_owned(),
        input_tokens: 500,
        effective_input_tokens: 869_952,
        images: ImageAggregate::default(),
        compactable: CompactableAggregate::default(),
        summaries: SummaryAggregate::default(),
        memory: None,
    });
    log.push(SessionEvent::Diagnostic(SessionDiagnostic::Warning(
        DiagnosticWarning::ContextWindowBelowBaseline {
            context_window: 100_000,
            baseline: 1_000_000,
        },
    )));
    log.push(SessionEvent::RuntimeReset {
        reason: ResetReason::Stop,
    });
    let events = log.envelopes();
    let ui = ProjectionEngine::derive_ui_state(&events);
    assert!(ui.pending_approvals.is_empty());
    assert_eq!(ui.status, UiStatus::Idle);
    assert_eq!(ui.protected_user_seq, Some(Seq(1)));
    let program = ui
        .timeline
        .iter()
        .find_map(|item| match item {
            UiTimelineItem::Program {
                output,
                outcome,
                result,
                ..
            } => Some((output.len(), outcome.is_some(), result.is_some())),
            _ => None,
        })
        .unwrap();
    assert_eq!(program, (1, true, true));
    let approval = ui
        .timeline
        .iter()
        .find_map(|item| match item {
            UiTimelineItem::Approval { decision, .. } => Some(decision.is_some()),
            _ => None,
        })
        .unwrap();
    assert!(approval);
    let compaction = ui
        .timeline
        .iter()
        .find_map(|item| match item {
            UiTimelineItem::Compaction(card) => Some(card.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(compaction.status, UiCompactionStatus::Committed);
    assert_eq!(compaction.summaries.len(), 1);
    assert!(compaction.summaries[0].active);
    assert_eq!(compaction.summaries[0].tag, "[summary block 0]");
    assert!(ui.open_compactions.is_empty());
    assert!(ui.failed_compactions.is_empty());
    assert_eq!(ui.context.active_reminder_tier, Some(ReminderTier::Hard));
    assert_eq!(ui.context.summaries.count, 1);
    assert!(ui.timeline.iter().any(|item| matches!(
        item,
        UiTimelineItem::Reminder {
            tier: ReminderTier::Hard,
            ..
        }
    )));
    assert!(ui.timeline.iter().any(|item| matches!(
        item,
        UiTimelineItem::RuntimeReset {
            reason: ResetReason::Stop,
            ..
        }
    )));
    assert!(
        ui.timeline
            .iter()
            .any(|item| matches!(item, UiTimelineItem::Diagnostic { .. }))
    );
}

#[test]
fn sidebar_summary_reads_header_tail_and_tolerates_trailing_corruption() {
    let temp = tempfile::tempdir().unwrap();
    let dir = SessionDir::new(temp.path());
    let log = JsonlLog::for_session(&dir);
    let header = SessionHeader::new(session_id(), ts(), PathBuf::from("/workspace"), "0.0.0");
    log.create(&header).unwrap();
    let mut events = LogBuilder::new();
    events.push(SessionEvent::TurnStart { turn_id: turn_id() });
    events.push(user_message(turn_id(), "hello\nworld"));
    events.push(assistant_message(
        turn_id(),
        step_id(),
        "the answer is 42",
        Vec::new(),
    ));
    log.append_batch(&events.envelopes()).unwrap();
    let summary = read_session_summary(&log).unwrap();
    assert_eq!(summary.session_id, session_id());
    assert_eq!(summary.workspace, PathBuf::from("/workspace"));
    assert_eq!(summary.updated_at, ts());
    assert_eq!(summary.last_seq, Some(Seq(2)));
    assert!(summary.running);
    let first = summary.last_message.unwrap();
    assert_eq!(first.role, SummaryMessageRole::User);
    assert_eq!(first.preview, "hello world");

    // Close the turn and append trailing crash garbage; the summary still reads cleanly.
    let mut closing = LogBuilder::new();
    closing.push(SessionEvent::TurnEnd {
        turn_id: turn_id(),
        reason: TurnEndReason::Complete,
    });
    let mut envelopes = closing.envelopes();
    for (index, envelope) in envelopes.iter_mut().enumerate() {
        envelope.seq = Seq(3 + index as u64);
    }

    log.append_batch(&envelopes).unwrap();
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(log.path())
        .unwrap();
    use std::io::Write as _;
    file.write_all(b"{malformed trailing line").unwrap();
    let summary = read_session_summary(&log).unwrap();
    assert!(!summary.running);
    assert_eq!(summary.last_seq, Some(Seq(3)));
}

#[test]
fn cache_usage_tracks_token_weighted_session_and_since_compaction_rates() {
    let mut log = LogBuilder::new();
    log.push(SessionEvent::Usage {
        request_id: request_id(),
        attempt: NonZeroU32::MIN,
        input_tokens: 100,
        output_tokens: 1,
        reasoning_tokens: None,
        cached_input_tokens: Some(80),
    });
    log.push(SessionEvent::Usage {
        request_id: request_id(),
        attempt: NonZeroU32::MIN,
        input_tokens: 300,
        output_tokens: 1,
        reasoning_tokens: None,
        cached_input_tokens: Some(300),
    });
    // No cache telemetry: excluded from the denominator, not counted as a miss.
    log.push(SessionEvent::Usage {
        request_id: request_id(),
        attempt: NonZeroU32::MIN,
        input_tokens: 1_000,
        output_tokens: 1,
        reasoning_tokens: None,
        cached_input_tokens: None,
    });
    log.push(compaction_start(
        compaction_id(),
        CompactionTrigger::ModelBlocks,
    ));
    log.push(compaction_end(
        compaction_id(),
        CompactionStatus::Failed {
            error: "failed".to_owned(),
        },
    ));
    log.push(SessionEvent::Usage {
        request_id: request_id(),
        attempt: NonZeroU32::MIN,
        input_tokens: 200,
        output_tokens: 1,
        reasoning_tokens: None,
        cached_input_tokens: Some(150),
    });
    let events = log.envelopes();
    let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
    assert_eq!(history.session_cache.input_tokens, 600);
    assert_eq!(history.session_cache.cached_input_tokens, 530);
    assert_eq!(history.session_cache.requests, 3);
    // A failed compaction does not reset the since-compaction epoch.
    assert_eq!(history.since_compaction_cache.input_tokens, 600);
    assert_eq!(history.since_compaction_cache.cached_input_tokens, 530);

    log.push(compaction_end(compaction_id(), CompactionStatus::Ok));
    log.push(SessionEvent::Usage {
        request_id: request_id(),
        attempt: NonZeroU32::MIN,
        input_tokens: 400,
        output_tokens: 1,
        reasoning_tokens: None,
        cached_input_tokens: Some(390),
    });
    let events = log.envelopes();
    let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
    assert_eq!(history.session_cache.input_tokens, 1_000);
    assert_eq!(history.session_cache.cached_input_tokens, 920);
    assert_eq!(history.session_cache.requests, 4);
    assert_eq!(history.since_compaction_cache.input_tokens, 400);
    assert_eq!(history.since_compaction_cache.cached_input_tokens, 390);
    assert_eq!(history.since_compaction_cache.requests, 1);

    // A committed compaction with no later usage leaves the since-compaction rate empty.
    log.push(compaction_end(compaction2_id(), CompactionStatus::Ok));
    let events = log.envelopes();
    let history = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
    assert_eq!(history.session_cache.input_tokens, 1_000);
    assert!(!history.since_compaction_cache.has_rate());
    assert_eq!(history.since_compaction_cache.requests, 0);
}

#[test]
fn cache_usage_clamps_cached_tokens_to_reported_input() {
    let mut log = LogBuilder::new();
    log.push(SessionEvent::Usage {
        request_id: request_id(),
        attempt: NonZeroU32::MIN,
        input_tokens: 100,
        output_tokens: 1,
        reasoning_tokens: None,
        cached_input_tokens: Some(120),
    });
    let history =
        ProjectionEngine::derive_model_history(&log.envelopes(), &origin(), Some(turn_id()));
    assert_eq!(history.session_cache.cached_input_tokens, 100);
    assert_eq!(history.session_cache.input_tokens, 100);
}

#[test]
fn sidebar_summary_reads_renamed_title_event_and_title_cache() {
    let temp = tempfile::tempdir().unwrap();
    let dir = SessionDir::new(temp.path());
    let log = JsonlLog::for_session(&dir);
    let header = SessionHeader::new(session_id(), ts(), PathBuf::from("/workspace"), "0.0.0");
    log.create(&header).unwrap();
    let mut events = LogBuilder::new();
    events.push(SessionEvent::SessionRenamed {
        title: "First name".to_owned(),
    });
    events.push(SessionEvent::SessionRenamed {
        title: "Second name".to_owned(),
    });
    log.append_batch(&events.envelopes()).unwrap();
    let summary = read_session_summary(&log).unwrap();
    assert_eq!(summary.title.as_deref(), Some("Second name"));

    dir.write_title("Cached name").unwrap();
    let summary = read_session_summary(&log).unwrap();
    assert_eq!(summary.title.as_deref(), Some("Cached name"));

    dir.write_title("").unwrap();
    let summary = read_session_summary(&log).unwrap();
    assert_eq!(summary.title, None);
}

#[test]
fn sidebar_summary_falls_back_for_long_logs_beyond_tail_window() {
    let temp = tempfile::tempdir().unwrap();
    let dir = SessionDir::new(temp.path());
    let log = JsonlLog::for_session(&dir);
    let header = SessionHeader::new(session_id(), ts(), PathBuf::from("/workspace"), "0.0.0");
    log.create(&header).unwrap();
    let mut events = LogBuilder::new();
    events.push(SessionEvent::TurnStart { turn_id: turn_id() });
    events.push(user_message(turn_id(), "first prompt"));
    let big = "z".repeat(1500);
    for index in 0..300 {
        events.push(SessionEvent::ProgramOutput {
            call_id: call_id("call_big"),
            stream: OutputStream::Stdout,
            text: format!("{index}:{big}"),
        });
    }
    log.append_batch(&events.envelopes()).unwrap();
    let summary = read_session_summary(&log).unwrap();
    assert!(summary.running);
    let last = summary.last_message.unwrap();
    assert_eq!(last.role, SummaryMessageRole::User);
    assert_eq!(last.preview, "first prompt");
    assert_eq!(summary.last_seq, Some(Seq(301)));
}

#[test]
fn sidebar_summary_stays_bounded_for_logs_far_larger_than_the_scan_windows() {
    let temp = tempfile::tempdir().unwrap();
    let dir = SessionDir::new(temp.path());
    let log = JsonlLog::for_session(&dir);
    let header = SessionHeader::new(session_id(), ts(), PathBuf::from("/workspace"), "0.0.0");
    log.create(&header).unwrap();
    let mut events = LogBuilder::new();
    events.push(SessionEvent::TurnStart { turn_id: turn_id() });
    events.push(user_message(turn_id(), "first prompt"));
    events.push(SessionEvent::TurnEnd {
        turn_id: turn_id(),
        reason: TurnEndReason::Complete,
    });
    // Over 1 MiB of mid-session output: the opener sits far outside the tail window and the
    // bounded prefix scan must still recover it without replaying the whole log.
    let big = "y".repeat(1_500);
    for index in 0..900 {
        events.push(SessionEvent::ProgramOutput {
            call_id: call_id("call_big"),
            stream: OutputStream::Stdout,
            text: format!("{index}:{big}"),
        });
    }
    log.append_batch(&events.envelopes()).unwrap();
    assert!(
        std::fs::metadata(log.path()).unwrap().len() > 1_000_000,
        "test log is far larger than the bounded scan windows"
    );
    let summary = read_session_summary(&log).unwrap();
    assert!(!summary.running, "the turn closed before the long output");
    let first = summary.last_message.unwrap();
    assert_eq!(first.role, SummaryMessageRole::User);
    assert_eq!(first.preview, "first prompt");
    assert_eq!(summary.last_seq, Some(Seq(902)));
}

#[test]
fn sidebar_summary_uses_first_user_message_and_falls_back_to_assistant() {
    let temp = tempfile::tempdir().unwrap();
    let dir = SessionDir::new(temp.path());
    let log = JsonlLog::for_session(&dir);
    let header = SessionHeader::new(session_id(), ts(), PathBuf::from("/workspace"), "0.0.0");
    log.create(&header).unwrap();
    let mut events = LogBuilder::new();
    events.push(SessionEvent::TurnStart { turn_id: turn_id() });
    events.push(user_message(turn_id(), "first prompt"));
    events.push(assistant_message(
        turn_id(),
        step_id(),
        "first answer",
        Vec::new(),
    ));
    events.push(user_message(turn_id(), "second prompt"));
    events.push(assistant_message(
        turn_id(),
        step_id(),
        "second answer",
        Vec::new(),
    ));
    log.append_batch(&events.envelopes()).unwrap();
    let summary = read_session_summary(&log).unwrap();
    let first = summary.last_message.unwrap();
    assert_eq!(first.role, SummaryMessageRole::User);
    assert_eq!(first.preview, "first prompt");

    // With no user message at all, the first assistant message seeds the sidebar title.
    let temp = tempfile::tempdir().unwrap();
    let dir = SessionDir::new(temp.path());
    let log = JsonlLog::for_session(&dir);
    log.create(&header).unwrap();
    let mut events = LogBuilder::new();
    events.push(SessionEvent::TurnStart { turn_id: turn_id() });
    events.push(assistant_message(
        turn_id(),
        step_id(),
        "assistant only",
        Vec::new(),
    ));
    log.append_batch(&events.envelopes()).unwrap();
    let summary = read_session_summary(&log).unwrap();
    let fallback = summary.last_message.unwrap();
    assert_eq!(fallback.role, SummaryMessageRole::Assistant);
    assert_eq!(fallback.preview, "assistant only");
}

#[test]
fn replay_is_deterministic_and_empty_recovered_assistant_is_omitted() {
    use std::num::{NonZeroU32, NonZeroU64};

    use harutal_core::content::{ImageMediaType, ImageRef};

    let mut log = LogBuilder::new();
    log.push(user_message(turn_id(), "look"));
    let empty_assistant = log.push(SessionEvent::AssistantMessage {
        turn_id: turn_id(),
        step_id: step_id(),
        content: Vec::new(),
        provider_items: vec![provider_item()],
        finish_reason: None,
    });
    log.push(block_completed(
        0,
        empty_assistant,
        empty_assistant,
        0,
        "empty",
    ));
    let empty_with_call = log.push(SessionEvent::AssistantMessage {
        turn_id: turn_id(),
        step_id: step2_id(),
        content: Vec::new(),
        provider_items: Vec::new(),
        finish_reason: None,
    });
    log.push(run_code_call("call_1", turn_id(), step2_id(), "print(1)"));
    let call_result = log.push(tool_result_ok("call_1", "ok"));
    log.push(block_completed(1, empty_with_call, call_result, 1, "call"));
    let events = log.envelopes();
    let first = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
    let second = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
    assert_eq!(first, second);
    let assistants: Vec<_> = first
        .items
        .iter()
        .filter_map(|item| match item {
            HistoryItem::Assistant { tool_calls, .. } => Some(tool_calls.len()),
            _ => None,
        })
        .collect();
    // The empty content-less/call-less recovered assistant is omitted; the call-bearing one stays.
    assert_eq!(assistants, vec![1]);
    assert_eq!(first.live_blocks.len(), 2);
    assert_eq!(first.live_blocks[0].chars, 0);
    assert!(first.live_blocks[1].chars > 0);

    // ImagesDropped replaces user parts and updates the projected image aggregate.
    let image = UserContentPart::Image(ImageRef {
        sha256: Sha256Digest::from_array([7; 32]),
        media_type: ImageMediaType::Png,
        bytes: NonZeroU64::new(100).unwrap(),
        width: NonZeroU32::new(10).unwrap(),
        height: NonZeroU32::new(10).unwrap(),
        name: None,
    });
    let mut image_log = LogBuilder::new();
    image_log.push(SessionEvent::UserMessage {
        turn_id: turn_id(),
        content: vec![
            UserContentPart::Text {
                text: "see".to_owned(),
            },
            image,
        ],
    });
    let events = image_log.envelopes();
    let history = ProjectionEngine::derive_model_history(&events, &origin(), None);
    assert_eq!(history.images.count, 1);
    assert_eq!(history.images.bytes, 100);
    image_log.push(compaction_start(
        compaction_id(),
        CompactionTrigger::ModelBlocks,
    ));
    image_log.push(SessionEvent::CompactionPrune {
        compaction_id: compaction_id(),
        target_seq: Seq(0),
        action: PruneAction::ImagesDropped {
            replacement: vec![UserContentPart::Text {
                text: "[image omitted]".to_owned(),
            }],
        },
    });
    image_log.push(compaction_end(compaction_id(), CompactionStatus::Ok));
    let events = image_log.envelopes();
    let history = ProjectionEngine::derive_model_history(&events, &origin(), None);
    assert_eq!(history.images.count, 0);
    assert_eq!(history.images.bytes, 0);
    assert_eq!(
        history.items[0],
        HistoryItem::User {
            content: vec![UserContentPart::Text {
                text: "[image omitted]".to_owned(),
            }]
        }
    );
}

#[test]
fn delta_projection_emits_tool_result_after_chain_from_full_indices() {
    let mut log = LogBuilder::new();
    log.push(user_message(turn_id(), "hi"));
    log.push(assistant_message(turn_id(), step_id(), "", Vec::new()));
    log.push(run_code_call("call_1", turn_id(), step_id(), "return 1"));
    let chain_seq = log.push(SessionEvent::ResponseChain {
        chain_id: chain_id(),
        response_id: response_id("resp_1"),
        provider: provider_id(),
        model: model_id(),
        api: ApiProtocol::Responses,
        request_id: request_id(),
    });
    log.push(tool_result_ok("call_1", "result-text"));
    log.push(block_completed(0, Seq(1), Seq(4), 1, "preview"));
    log.push(user_message(turn_id(), "follow-up"));
    let events = log.envelopes();
    let full = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
    let delta = ProjectionEngine::derive_model_history_delta(
        &events,
        &origin(),
        Some(turn_id()),
        chain_seq,
    );
    assert_eq!(
        delta.items,
        vec![
            HistoryItem::ToolResult {
                call_id: call_id("call_1"),
                content: "result-text\n[block 0]".to_owned(),
                suffix_notices: Vec::new(),
            },
            HistoryItem::User {
                content: vec![UserContentPart::Text {
                    text: "follow-up".to_owned(),
                }],
            },
        ]
    );
    assert_eq!(delta.items, full.items[2..]);
    assert_eq!(delta.chain_tip, full.chain_tip);
    assert_eq!(delta.chain_reset_needed, full.chain_reset_needed);
    assert_eq!(delta.last_input_tokens, full.last_input_tokens);
    assert_eq!(delta.protected_user_seq, full.protected_user_seq);
    assert_eq!(delta.open_turn, full.open_turn);
    assert_eq!(delta.instructions_snapshot, full.instructions_snapshot);
    assert_eq!(delta.live_blocks, full.live_blocks);
    assert_eq!(delta.live_summaries, full.live_summaries);
    assert_eq!(delta.current_projected_chars, full.current_projected_chars);
}

#[test]
fn delta_projection_skips_old_instructions_and_summaries_by_event_seq() {
    let build = |extra_new_snapshot: bool| -> (Vec<EventEnvelope>, Seq) {
        let mut log = LogBuilder::new();
        log.push(SessionEvent::InstructionsSnapshot {
            sha256: Sha256Digest::from_array([0x11; 32]),
            files: Vec::new(),
            text: "old instructions".to_owned(),
        });
        log.push(user_message(turn_id(), "hello"));
        log.push(assistant_message(
            turn_id(),
            step_id(),
            "answer",
            Vec::new(),
        ));
        log.push(block_completed(0, Seq(2), Seq(2), 0, "answer"));
        log.push(compaction_start(
            compaction_id(),
            CompactionTrigger::ManualComplete,
        ));
        log.push(summary_event(
            compaction_id(),
            0,
            0,
            Seq(2),
            vec![Seq(2), Seq(3)],
            "old summary",
        ));
        let after_seq = log.push(compaction_end(compaction_id(), CompactionStatus::Ok));
        log.push(user_message(turn_id(), "new user"));
        if extra_new_snapshot {
            log.push(SessionEvent::InstructionsSnapshot {
                sha256: Sha256Digest::from_array([0x22; 32]),
                files: Vec::new(),
                text: "new instructions".to_owned(),
            });
            log.push(user_message(turn_id(), "latest"));
        }
        (log.envelopes(), after_seq)
    };

    let (events, after_seq) = build(false);
    let full = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));
    assert!(full.items.iter().any(|item| matches!(
        item,
        HistoryItem::ProjectInstructions { text } if text == "old instructions"
    )));
    assert!(full.items.iter().any(|item| matches!(
        item,
        HistoryItem::CompactedSummary { text, .. } if text == "old summary"
    )));
    let delta = ProjectionEngine::derive_model_history_delta(
        &events,
        &origin(),
        Some(turn_id()),
        after_seq,
    );
    assert_eq!(
        delta.items,
        vec![HistoryItem::User {
            content: vec![UserContentPart::Text {
                text: "new user".to_owned(),
            }],
        }]
    );

    let (events, after_seq) = build(true);
    let delta = ProjectionEngine::derive_model_history_delta(
        &events,
        &origin(),
        Some(turn_id()),
        after_seq,
    );
    assert_eq!(
        delta.items,
        vec![
            HistoryItem::ProjectInstructions {
                text: "new instructions".to_owned(),
            },
            HistoryItem::User {
                content: vec![UserContentPart::Text {
                    text: "new user".to_owned(),
                }],
            },
            HistoryItem::User {
                content: vec![UserContentPart::Text {
                    text: "latest".to_owned(),
                }],
            },
        ]
    );
}

#[test]
fn checkpoint_events_reconstruct_live_context_after_compaction() {
    let mut log = LogBuilder::new();
    log.push(SessionEvent::SystemMessage {
        text: "harness prompt".to_owned(),
        sha256: Sha256Digest::from_bytes(b"harness prompt"),
    });
    log.push(SessionEvent::InstructionsSnapshot {
        sha256: Sha256Digest::from_bytes(b"agents"),
        files: vec![PathBuf::from("/workspace/AGENTS.md")],
        text: "agents".to_owned(),
    });
    log.push(SessionEvent::TurnStart { turn_id: turn_id() });
    let old_user = log.push(user_message(turn_id(), "old question"));
    log.push(SessionEvent::Usage {
        request_id: request_id(),
        attempt: NonZeroU32::MIN,
        input_tokens: 500,
        output_tokens: 10,
        reasoning_tokens: None,
        cached_input_tokens: Some(400),
    });
    log.push(SessionEvent::Usage {
        request_id: request_id(),
        attempt: NonZeroU32::MIN,
        input_tokens: 1_000,
        output_tokens: 10,
        reasoning_tokens: None,
        cached_input_tokens: None,
    });
    let b0_assistant = log.push(assistant_message(turn_id(), step_id(), "a0", Vec::new()));
    let b0_call = log.push(run_code_call("call_0", turn_id(), step_id(), "print(0)"));
    let b0_result = log.push(tool_result_ok("call_0", "r0"));
    let b0_block = log.push(block_completed(0, b0_assistant, b0_result, 1, "block 0"));
    let _current_user = log.push(user_message(turn_id(), "current question"));
    let b1_assistant = log.push(assistant_message(turn_id(), step2_id(), "a1", Vec::new()));
    let b1_call = log.push(run_code_call("call_1", turn_id(), step2_id(), "print(1)"));
    let b1_result = log.push(tool_result_ok("call_1", "r1"));
    let b1_block = log.push(block_completed(1, b1_assistant, b1_result, 1, "block 1"));
    log.push(compaction_start(
        compaction_id(),
        CompactionTrigger::ModelBlocks,
    ));
    let summary_seq = log.push(summary_event(
        compaction_id(),
        0,
        0,
        b0_assistant,
        vec![old_user, b0_assistant, b0_call, b0_result, b0_block],
        "sum b0",
    ));
    log.push(compaction_end(compaction_id(), CompactionStatus::Ok));
    let _ = (b1_call, b1_block);
    let events = log.envelopes();
    let full = ProjectionEngine::derive_model_history(&events, &origin(), Some(turn_id()));

    let live = live_events_for_checkpoint(&events);
    assert!(
        live.iter()
            .all(|event| event.seq != old_user && event.seq != b0_assistant)
    );
    assert!(live.iter().any(|event| event.seq == summary_seq));
    let checkpoint = EventEnvelope::new(
        Seq(events.len() as u64),
        ts(),
        SessionEvent::ContextCheckpoint {
            source_seq: Seq(events.len() as u64 - 1),
            events: live,
            memory: None,
        },
    );
    let reconstructed =
        ProjectionEngine::derive_model_history(&[checkpoint], &origin(), Some(turn_id()));
    assert_eq!(reconstructed.system_prompt, full.system_prompt);
    assert_eq!(
        reconstructed.instructions_snapshot,
        full.instructions_snapshot
    );
    assert_eq!(reconstructed.items, full.items);
    assert_eq!(reconstructed.live_blocks, full.live_blocks);
    assert_eq!(reconstructed.live_summaries, full.live_summaries);
    assert_eq!(reconstructed.compactable_units, full.compactable_units);
    assert_eq!(reconstructed.protected_user_seq, full.protected_user_seq);
    assert_eq!(
        reconstructed.current_projected_chars,
        full.current_projected_chars
    );
    assert_eq!(reconstructed.provider_item_drops, full.provider_item_drops);
    assert_eq!(reconstructed.images, full.images);
    assert_eq!(reconstructed.chain_tip, full.chain_tip);
    assert_eq!(reconstructed.chain_reset_needed, full.chain_reset_needed);
    assert_eq!(reconstructed.last_input_tokens, full.last_input_tokens);
    assert_eq!(reconstructed.session_cache, full.session_cache);
    assert_eq!(
        reconstructed.since_compaction_cache,
        full.since_compaction_cache
    );
    assert_eq!(
        reconstructed.active_reminder_tier,
        full.active_reminder_tier
    );
    assert_eq!(reconstructed.open_turn, full.open_turn);
    assert_eq!(full.system_prompt.as_deref(), Some("harness prompt"));
    assert_eq!(
        full.instructions_snapshot
            .as_ref()
            .map(|data| data.text.as_str()),
        Some("agents")
    );
}

#[test]
fn swarm_post_reply_to_projects_into_ui_timeline() {
    use harutal_core::ids::SwarmPostId;
    use harutal_core::subagent::{SwarmAuthor, SwarmMention};

    let root_id = harutal_core::ids::SessionId::from_u128(500);
    let post_id = SwarmPostId::from_u128(501);
    let reply_id = SwarmPostId::from_u128(502);
    let mut log = LogBuilder::new();
    log.push(SessionEvent::SwarmPost {
        post_id,
        author_session_id: root_id,
        author: SwarmAuthor::Lead,
        body: "start".to_owned(),
        mentions: Vec::new(),
        reply_to: None,
    });
    log.push(SessionEvent::SwarmPost {
        post_id: reply_id,
        author_session_id: root_id,
        author: SwarmAuthor::Lead,
        body: "reply".to_owned(),
        mentions: vec![SwarmMention::Lead],
        reply_to: Some(post_id),
    });
    let ui = ProjectionEngine::derive_ui_state(&log.envelopes());
    let posts: Vec<_> = ui
        .timeline
        .iter()
        .filter_map(|item| match item {
            UiTimelineItem::SwarmPost {
                post_id, reply_to, ..
            } => Some((*post_id, *reply_to)),
            _ => None,
        })
        .collect();
    assert_eq!(posts, vec![(post_id, None), (reply_id, Some(post_id))]);
}

#[test]
fn runtime_reset_notice_does_not_tell_model_to_reread_files() {
    let notice = runtime_notice_text(ResetReason::AppRestart);
    assert!(
        notice.contains("Python program state was lost (reason: app_restart)"),
        "{notice}"
    );
    assert!(notice.contains("no need to re-read files"), "{notice}");
    assert!(
        !notice.contains("Re-read files or recreate state"),
        "{notice}"
    );
}
