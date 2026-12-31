//! Wave 2 compaction + recall vertical proof over the real actor, runtime, store, and strict
//! loopback provider: multi-step coding work -> `context.compact(remove_block b0..b4)` ->
//! `context.recall(block_id="block 1")` -> continue -> merge `[summary block 0–4]` with `b5..b9`.

#[expect(
    dead_code,
    reason = "shared Wave 0 harness exposes helpers used by later behavioral suites"
)]
mod common;

use std::collections::BTreeMap;

use common::{HarnessEnvironment, HarnessOptions, HarnessResult};
use harutal_agent::SessionActor;
use harutal_agent::protocol::{SessionStatus, UiEvent};
use harutal_core::events::{
    CompactionStatus, CompactionTrigger, EventEnvelope, SessionEvent, ToolOutcome,
    ToolResultPayload, TurnEndReason,
};
use harutal_core::ids::{BlockId, Seq};
use harutal_core::tools::HostToolOutput;
use harutal_llm::test_support::MockResponse;
use serde_json::{Value, json};

const MARKER: &str = "b1-exact-line-8f3c2a";
const FIRST_SUMMARY: &str = "Summary of b0-b4: exploration complete.";
const SECOND_SUMMARY: &str = "Merged b0-b9 summary after recall.";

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

fn final_text_sse(response_id: &str, text: &str) -> String {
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
                "usage": {"input_tokens": 2000, "output_tokens": 8, "total_tokens": 2008},
            },
        }),
    ));
    sse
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

fn assert_shadowed_contains_block(
    block_id: u64,
    shadowed: &[Seq],
    blocks: &BTreeMap<BlockId, (Seq, Seq)>,
    events: &[EventEnvelope],
) {
    let (first, last) = blocks[&BlockId::new(block_id)];
    for value in first.0..=last.0 {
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
            "summary shadow closure must contain block b{block_id} seq {value}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compaction_recall_and_merge_loop_keeps_strict_http_200() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    assert!(
        environment.server().strict(),
        "strict mock validation is enabled"
    );
    let first_compact_program = format!(
        "res = await tools.context.compact(ranges=[{{\"from\": \"b0\", \"to\": \"b4\", \"remove_block\": True, \"summary\": \"{FIRST_SUMMARY}\"}}])\nreturn res"
    );
    let recall_program =
        "recalled = await tools.context.recall(block_id=\"b1\")\nreturn recalled[\"text\"]"
            .to_owned();
    let merge_program = format!(
        "res = await tools.context.compact(ranges=[{{\"from\": \"b0\", \"to\": \"b9\", \"remove_block\": True, \"summary\": \"{SECOND_SUMMARY}\"}}])\nreturn res"
    );
    let programs: Vec<String> = vec![
        "return \"step-b0\"".to_owned(),
        format!("return \"{MARKER}\""),
        "return \"step-b2\"".to_owned(),
        "return \"step-b3\"".to_owned(),
        "return \"step-b4\"".to_owned(),
        first_compact_program,
        recall_program,
        "return \"continued after recall\"".to_owned(),
        "return \"step-b8\"".to_owned(),
        "return \"step-b9\"".to_owned(),
        merge_program,
    ];
    for (index, program) in programs.iter().enumerate() {
        let call_id = format!("call_run_{index}");
        let item_id = format!("fc_{index}");
        let response_id = format!("resp_step_{index}");
        let input_tokens = 1_000 + 100 * u64::try_from(index).unwrap_or(0);
        environment.server().push(
            "/v1/responses",
            MockResponse::sse(&tool_call_sse(
                &response_id,
                &call_id,
                &item_id,
                program,
                input_tokens,
            )),
        );
    }
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse(
            "resp_final",
            "Finished after recall and merge.",
        )),
    );

    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let ui_events = harness
        .send_message("Implement the feature", Vec::new())
        .await?;
    assert!(
        !ui_events
            .iter()
            .any(|event| matches!(event, UiEvent::Error(_))),
        "no turn error was reported"
    );
    assert!(
        ui_events
            .iter()
            .any(|event| matches!(event, UiEvent::StatusChanged(SessionStatus::Idle)))
    );

    harness.assert_gap_free()?;
    let events = harness.events()?;
    let turn_end = events.iter().rev().find_map(|env| match &env.event {
        SessionEvent::TurnEnd { reason, .. } => Some(*reason),
        _ => None,
    });
    assert_eq!(turn_end, Some(TurnEndReason::Complete));
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::RequestFailed { .. }))
    );
    let requests = harness.captured_requests();
    assert_eq!(
        requests.len(),
        12,
        "one request per step and the final answer"
    );
    assert!(
        requests
            .iter()
            .all(|request| request.path == "/v1/responses")
    );
    assert_eq!(
        events
            .iter()
            .filter(|env| matches!(env.event, SessionEvent::BlockCompleted { .. }))
            .count(),
        12,
        "blocks b0..b10 plus the final-text block b11"
    );
    let blocks = block_seqs(&events);
    assert_eq!(blocks.len(), 12);

    let starts: Vec<_> = events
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
            CompactionTrigger::ModelBlocks
        ]
    );
    let ends: Vec<_> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionEnd { status, .. } => Some(status.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(ends, vec![CompactionStatus::Ok, CompactionStatus::Ok]);
    let summaries: Vec<_> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionSummary {
                block_range,
                anchor_seq,
                shadowed_seqs,
                text,
                chars,
                ..
            } => Some((
                env.seq,
                *block_range,
                *anchor_seq,
                shadowed_seqs.clone(),
                text.clone(),
                *chars,
            )),
            _ => None,
        })
        .collect();
    assert_eq!(summaries.len(), 2);
    let (s1_event_seq, s1_range, s1_anchor, s1_shadowed, s1_text, s1_chars) = &summaries[0];
    assert_eq!(
        *s1_range,
        harutal_core::ids::BlockRange::new(BlockId::new(0), BlockId::new(4)).unwrap()
    );
    assert_eq!(*s1_anchor, blocks[&BlockId::new(0)].0);
    assert_eq!(s1_text, FIRST_SUMMARY);
    assert_eq!(
        *s1_chars,
        u64::try_from(FIRST_SUMMARY.chars().count()).unwrap()
    );
    for block_id in 0..=4 {
        assert_shadowed_contains_block(block_id, s1_shadowed, &blocks, &events);
    }
    let (s2_event_seq, s2_range, s2_anchor, s2_shadowed, s2_text, s2_chars) = &summaries[1];
    assert_eq!(
        *s2_range,
        harutal_core::ids::BlockRange::new(BlockId::new(0), BlockId::new(9)).unwrap()
    );
    assert_eq!(*s2_anchor, blocks[&BlockId::new(0)].0);
    assert_eq!(s2_text, SECOND_SUMMARY);
    assert_eq!(
        *s2_chars,
        u64::try_from(SECOND_SUMMARY.chars().count()).unwrap()
    );
    assert!(
        s2_shadowed.contains(s1_event_seq),
        "merged summary shadows the previous summary event seq"
    );
    assert!(s2_shadowed.contains(s1_anchor));
    for seq in s1_shadowed {
        assert!(
            s2_shadowed.contains(seq),
            "merged summary shadows the previous summary closure seq {}",
            seq.0
        );
    }
    for block_id in 5..=9 {
        assert_shadowed_contains_block(block_id, s2_shadowed, &blocks, &events);
    }
    assert!(
        s2_event_seq.0 > s1_event_seq.0,
        "second transaction commits after the first"
    );

    // Originals stay in the log even after both summaries shadow them.
    assert!(
        events.iter().any(|env| matches!(
            &env.event,
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { text }),
                ..
            } if text.contains(MARKER)
        )),
        "original b1 result remains in events.jsonl"
    );
    let compact_stats: Vec<_> =
        events
            .iter()
            .filter_map(|env| match &env.event {
                SessionEvent::ToolResult {
                    outcome:
                        ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::ContextCompact(
                            stats,
                        ))),
                    ..
                } => Some(stats.clone()),
                _ => None,
            })
            .collect();
    assert_eq!(
        compact_stats.len(),
        2,
        "both model context.compact calls succeeded"
    );
    assert_eq!(compact_stats[0].summaries.count, 1);
    assert_eq!(compact_stats[0].summaries.chars, *s1_chars);
    assert_eq!(compact_stats[0].last_input_tokens, None);
    assert_eq!(compact_stats[0].compactable.count, 0);
    assert_eq!(compact_stats[1].summaries.count, 1);
    assert_eq!(compact_stats[1].summaries.chars, *s2_chars);
    assert_eq!(compact_stats[1].last_input_tokens, None);
    assert_eq!(compact_stats[1].compactable.count, 0);
    let recall = events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::ToolResult {
                outcome:
                    ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::ContextRecall(
                        out,
                    ))),
                ..
            } => Some(out.clone()),
            _ => None,
        })
        .expect("context.recall host result present");
    assert_eq!(recall.block_id, BlockId::new(1));
    assert!(recall.text.contains(MARKER));
    let recall_outer = events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { text }),
                ..
            } if env.seq.0 >= blocks[&BlockId::new(6)].0.0
                && env.seq.0 <= blocks[&BlockId::new(6)].1.0
                && text.contains(MARKER) =>
            {
                Some(text.clone())
            }
            _ => None,
        })
        .expect("recall step outer result carries the recalled marker");
    assert!(recall_outer.contains(MARKER));

    let bodies: Vec<String> = harness
        .request_json()?
        .iter()
        .map(Value::to_string)
        .collect();
    assert_eq!(bodies.len(), 12);
    assert!(
        bodies[2].contains(MARKER),
        "b1 marker visible before compaction"
    );
    assert!(
        bodies[5].contains(MARKER),
        "b1 marker visible in the compact step request"
    );
    assert!(
        !bodies[6].contains(MARKER),
        "after compacting b0..b4 the next request no longer carries b1 content"
    );
    assert!(bodies[6].contains("<compacted-summary>"));
    assert!(bodies[6].contains(FIRST_SUMMARY));
    assert!(bodies[6].contains("[summary block 0–4]"));
    assert!(
        bodies[6].contains("Implement the feature"),
        "the protected active user message remains"
    );
    assert!(
        bodies[7].contains(MARKER),
        "the recall result is delivered to the model in the next request"
    );
    assert!(
        bodies[11].contains(SECOND_SUMMARY),
        "the merged summary replaces the first summary in the next request"
    );
    assert!(bodies[11].contains("[summary block 0–9]"));
    assert!(!bodies[11].contains("[summary block 0–4]"));
    assert!(bodies[11].contains("Implement the feature"));
    assert!(
        !bodies[11].contains(MARKER),
        "b5..b9 (including the recall block) are folded into the merged summary"
    );

    harness.close().await?;
    Ok(())
}
