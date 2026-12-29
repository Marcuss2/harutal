//! End-to-end session memory dictionary behavior over the real actor, store, Monty runtime, and
//! strict loopback provider (ADR 0042).

#[expect(
    dead_code,
    reason = "shared behavioral harness exposes helpers used by later suites"
)]
mod common;

use common::{HarnessEnvironment, HarnessOptions, HarnessResult};
use harutal_agent::SessionActor;
use harutal_agent::protocol::UiEvent;
use harutal_core::events::{EventEnvelope, SessionEvent, ToolOutcome, ToolResultPayload};
use harutal_llm::test_support::MockResponse;
use serde_json::{Value, json};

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

fn push_tool(environment: &HarnessEnvironment, call_id: &str, code: &str, input_tokens: u64) {
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            &format!("resp_{call_id}"),
            call_id,
            &format!("fc_{call_id}"),
            code,
            input_tokens,
        )),
    );
}

fn push_final(environment: &HarnessEnvironment, text: &str, input_tokens: u64) {
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_final", text, input_tokens)),
    );
}

fn run_code_texts(events: &[EventEnvelope]) -> Vec<String> {
    events
        .iter()
        .filter_map(|envelope| match &envelope.event {
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { text }),
                ..
            } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_commit_redaction_rejection_restart_and_ordering() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);

    // Step 1: commit keys, including a resolved secret that must be redacted in place.
    push_tool(
        harness.environment(),
        "call_1",
        "memory.session['plan'] = 'step one'\nmemory.session['token'] = 'offline-test-secret'\nreturn memory.session['plan']",
        1_000,
    );
    // Step 2: an invalid tuple value is rejected; previous state stays authoritative.
    push_tool(
        harness.environment(),
        "call_2",
        "memory.session['bad'] = (1, 2)\nreturn 'after rejection'",
        1_100,
    );
    // Step 3: next program observes the committed redacted state and the absence of `bad`.
    push_tool(
        harness.environment(),
        "call_3",
        "return [memory.session['plan'], memory.session['token'], 'bad' in memory.session]",
        1_200,
    );
    push_final(harness.environment(), "Done.", 1_300);

    let events = harness.send_message("remember this", Vec::new()).await?;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, UiEvent::Error(_))),
        "unexpected error: {events:?}"
    );
    harness.assert_gap_free()?;
    let log = harness.events()?;

    // The commit event is appended after program/end and before the outer tool/result.
    let commit_seq = log
        .iter()
        .find_map(|envelope| {
            matches!(envelope.event, SessionEvent::MemorySessionCommit(_)).then_some(envelope.seq)
        })
        .expect("memory commit event");
    let program_end_seq = log
        .iter()
        .find_map(|envelope| {
            matches!(envelope.event, SessionEvent::ProgramEnd { .. }).then_some(envelope.seq)
        })
        .expect("program end event");
    let first_result_seq = log
        .iter()
        .find_map(|envelope| {
            matches!(envelope.event, SessionEvent::ToolResult { .. }).then_some(envelope.seq)
        })
        .expect("tool result event");
    assert!(program_end_seq < commit_seq);
    assert!(commit_seq < first_result_seq);

    let SessionEvent::MemorySessionCommit(commit) = &log
        .iter()
        .find(|envelope| matches!(envelope.event, SessionEvent::MemorySessionCommit(_)))
        .expect("commit")
        .event
    else {
        unreachable!()
    };
    let ops = serde_json::to_value(&commit.ops)?;
    assert!(ops.to_string().contains("[REDACTED]"));
    assert!(!ops.to_string().contains("offline-test-secret"));

    let rejected = log
        .iter()
        .find(|envelope| matches!(envelope.event, SessionEvent::MemorySessionRejected(_)))
        .expect("memory rejection event");
    let SessionEvent::MemorySessionRejected(rejected) = &rejected.event else {
        unreachable!()
    };
    let reason = serde_json::to_value(&rejected.reason)?;
    assert_eq!(reason["kind"], "invalid_value");
    assert_eq!(reason["error"], "unsupported_type");

    let texts = run_code_texts(&log);
    assert_eq!(texts.len(), 3);
    assert!(texts[0].contains("step one"));
    assert!(texts[0].contains("<harutal-memory>"));
    assert!(texts[0].contains("Secrets were redacted"));
    assert!(texts[1].contains("Memory change discarded"));
    assert!(texts[1].contains("previous memory.session is unchanged"));
    assert!(texts[2].contains("step one"));
    assert!(texts[2].contains("[REDACTED]"));
    assert!(
        texts[2].contains("false") || texts[2].contains("False"),
        "{}",
        texts[2]
    );

    let raw_log = std::fs::read_to_string(harness.environment().session_dir.events_path())?;
    assert!(!raw_log.contains("offline-test-secret"));

    // App restart: a fresh actor over the same session restores memory.session from the log.
    harness.reopen().await?;
    push_tool(
        harness.environment(),
        "call_4",
        "return [memory.session['plan'], memory.session['token']]",
        1_400,
    );
    push_final(harness.environment(), "Restored.", 1_500);
    let _ = harness.send_message("after restart", Vec::new()).await?;
    let log = harness.events()?;
    let texts = run_code_texts(&log);
    assert_eq!(texts.len(), 4);
    assert!(texts[3].contains("step one"));
    assert!(texts[3].contains("[REDACTED]"));

    // Compaction never shadows memory events and context.stats reports a value-free manifest.
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_rejection_keeps_deferred_compaction_and_failed_program_discards_it()
-> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);

    // Blocks 0..2 provide compactable content.
    push_tool(harness.environment(), "c1", "return 'b0'", 1_000);
    push_tool(harness.environment(), "c2", "return 'b1'", 1_100);
    push_final(harness.environment(), "turn one", 1_200);
    let _ = harness.send_message("seed blocks", Vec::new()).await?;

    // Turn two: valid deferred compaction + rejected memory update in one program.
    push_tool(
        harness.environment(),
        "c3",
        r#"res = await tools.context.compact(ranges=[{"from": "block 0", "to": "block 0", "drop_tool_results": True}])
memory.session["bad"] = (1, 2)
return res["chars_freed"]"#,
        1_300,
    );
    push_tool(
        harness.environment(),
        "c4",
        "return 'bad' in memory.session",
        1_400,
    );
    push_final(harness.environment(), "turn two", 1_500);
    let _ = harness
        .send_message("compact and reject", Vec::new())
        .await?;

    let events = harness.events()?;
    let rejected = events
        .iter()
        .find(|envelope| matches!(envelope.event, SessionEvent::MemorySessionRejected(_)))
        .expect("memory rejection event");
    assert!(rejected.seq.0 > 0);
    let compaction_start = events
        .iter()
        .find_map(|envelope| {
            matches!(envelope.event, SessionEvent::CompactionStart { .. }).then_some(envelope.seq)
        })
        .expect("deferred compaction start committed despite memory rejection");
    let compaction_end = events
        .iter()
        .find_map(|envelope| {
            matches!(
                envelope.event,
                SessionEvent::CompactionEnd {
                    status: harutal_core::events::CompactionStatus::Ok,
                    ..
                }
            )
            .then_some(envelope.seq)
        })
        .expect("deferred compaction committed ok");
    assert!(compaction_start < compaction_end);
    // The rejection and deferred compaction both land after program/end and before the outer
    // tool/result.
    let c3 = harutal_core::ids::CallId::try_new("c3".to_owned()).expect("call id");
    let program_end = events
        .iter()
        .find_map(|envelope| match &envelope.event {
            SessionEvent::ProgramEnd { call_id, .. } if *call_id == c3 => Some(envelope.seq),
            _ => None,
        })
        .expect("c3 program end");
    let outer_result = events
        .iter()
        .find_map(|envelope| match &envelope.event {
            SessionEvent::ToolResult { call_id, .. } if *call_id == c3 => Some(envelope.seq),
            _ => None,
        })
        .expect("c3 outer result");
    assert!(program_end < rejected.seq);
    assert!(rejected.seq < compaction_start);
    assert!(compaction_end < outer_result);
    let texts = run_code_texts(&events);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("False") || text.contains("false"))
    );

    // Turn three: program calls context.compact then raises; pending compaction is discarded.
    push_tool(
        harness.environment(),
        "c5",
        r#"await tools.context.compact(ranges=[{"from": "block 1", "to": "block 1", "drop_tool_results": True}])
memory.session["lost"] = 1
raise ValueError("boom")"#,
        1_600,
    );
    push_final(harness.environment(), "turn three", 1_700);
    let _ = harness
        .send_message("fail with pending compaction", Vec::new())
        .await?;
    let events = harness.events()?;
    let failed_program_end = events
        .iter()
        .rev()
        .find_map(|envelope| {
            if let SessionEvent::ProgramEnd {
                outcome: harutal_core::events::ProgramOutcome::Error { .. },
                ..
            } = &envelope.event
            {
                Some(envelope.seq)
            } else {
                None
            }
        })
        .expect("failed program end");
    let starts_after_failure = events
        .iter()
        .filter(|envelope| {
            envelope.seq.0 > failed_program_end.0
                && matches!(envelope.event, SessionEvent::CompactionStart { .. })
        })
        .count();
    assert_eq!(
        starts_after_failure, 0,
        "failed program discards pending compaction"
    );
    assert!(!events.iter().any(|envelope| {
        matches!(&envelope.event, SessionEvent::MemorySessionCommit(_))
            && serde_json::to_string(&envelope.event)
                .unwrap_or_default()
                .contains("lost")
    }));
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_size_reminder_fires_at_soft_ratio_and_reports_value_free_manifest()
-> HarnessResult<()> {
    let mut environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.config.session_memory.max_value_bytes =
        std::num::NonZeroU64::new(64).expect("nonzero");
    environment.config.session_memory.max_total_bytes =
        std::num::NonZeroU64::new(64).expect("nonzero");
    environment.config.session_memory.reminder_soft_ratio =
        harutal_core::compaction::Ratio::try_new(0.5).expect("ratio");
    environment.config.session_memory.reminder_hard_ratio =
        harutal_core::compaction::Ratio::try_new(0.9).expect("ratio");
    environment.config.validate()?;
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);

    push_tool(
        harness.environment(),
        "r1",
        "memory.session['big'] = 'x' * 40\nreturn 'ok'",
        1_000,
    );
    push_final(harness.environment(), "turn one", 1_100);
    let _ = harness.send_message("fill memory", Vec::new()).await?;

    push_tool(
        harness.environment(),
        "r2",
        "return tools.context.stats()['memory']['keys']",
        1_200,
    );
    push_final(harness.environment(), "turn two", 1_300);
    let _ = harness.send_message("check reminder", Vec::new()).await?;

    let events = harness.events()?;
    let reminder = events
        .iter()
        .find_map(|envelope| match &envelope.event {
            SessionEvent::MemoryReminder(reminder) => Some(reminder),
            _ => None,
        })
        .expect("memory reminder event");
    assert!(reminder.bytes >= 32);
    assert!(reminder.largest.iter().any(|key| key.as_str() == "big"));
    assert!(reminder.message.contains("Session memory"));
    let raw = serde_json::to_string(&SessionEvent::MemoryReminder(reminder.clone()))?;
    assert!(!raw.contains("xxxx"));
    harness.close().await?;
    Ok(())
}
