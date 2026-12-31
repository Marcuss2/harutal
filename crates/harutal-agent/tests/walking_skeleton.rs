//! Wave 1 walking skeleton: strict mock -> `run_code` -> `fs.edit` + approval-gated `shell.exec`
//! -> events.jsonl assertions -> close & reopen replay.

#[expect(
    dead_code,
    reason = "shared Wave 0 harness exposes helpers used by later behavioral suites"
)]
mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{ActorHarness, HarnessEnvironment, HarnessOptions, HarnessResult};
use harutal_agent::SessionActor;
use harutal_agent::protocol::{SessionCommand, SessionCommandHandler as _, SessionStatus, UiEvent};
use harutal_agent::tools::pipeline::EventSink;
use harutal_core::error::{DiagnosticWarning, SessionDiagnostic};
use harutal_core::events::{
    EventEnvelope, ResetReason, SessionEvent, ToolCallPayload, ToolOutcome, ToolResultPayload,
    TurnEndReason,
};
use harutal_core::ids::{BlockId, ToolName};
use harutal_core::llm::HistoryItem;
use harutal_core::policy::ApprovalDecision;
use harutal_core::tools::HostToolOutput;
use harutal_llm::test_support::MockResponse;
use harutal_store::StoreError;
use harutal_store::jsonl::JsonlLog;
use harutal_store::lock::SessionLock;
use harutal_store::projection::ProjectionEngine;
use serde_json::{Value, json};

fn sse_frame(event: &str, data: &Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn walking_skeleton_runs_code_edit_and_approved_shell_then_replays() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let source_path = environment.workspace.join("src/lib.rs");
    std::fs::create_dir_all(environment.workspace.join("src"))?;
    std::fs::write(&source_path, "pub fn answer() -> i32 {\n    41\n}\n")?;

    let program = concat!(
        "edit = await tools.fs.edit(path=\"src/lib.rs\", old_string=\"41\", new_string=\"42\")\n",
        "proc = await tools.shell.exec(command=\"cat src/lib.rs\")\n",
        "return {\"replacements\": edit[\"replacements\"], \"stdout\": proc[\"stdout\"]}"
    );
    let arguments = serde_json::to_string(&json!({"code": program}))?;
    let mut first_sse = String::new();
    first_sse.push_str(&sse_frame(
        "response.output_item.done",
        &json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "fc_1",
                "type": "function_call",
                "call_id": "call_run_1",
                "name": "run_code",
                "arguments": arguments,
            }
        }),
    ));
    first_sse.push_str(&sse_frame(
        "response.completed",
        &json!({
            "type": "response.completed",
            "response": {
                "id": "resp_step_1",
                "status": "completed",
                "usage": {"input_tokens": 120, "output_tokens": 30, "total_tokens": 150},
            }
        }),
    ));
    environment
        .server()
        .push("/v1/responses", MockResponse::sse(&first_sse));

    let mut second_sse = String::new();
    second_sse.push_str(&sse_frame(
        "response.output_text.delta",
        &json!({
            "type": "response.output_text.delta",
            "item_id": "msg_1",
            "output_index": 0,
            "delta": "Done."
        }),
    ));
    second_sse.push_str(&sse_frame(
        "response.output_item.done",
        &json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": "Done."}],
            }
        }),
    ));
    second_sse.push_str(&sse_frame(
        "response.completed",
        &json!({
            "type": "response.completed",
            "response": {
                "id": "resp_step_2",
                "status": "completed",
                "usage": {"input_tokens": 200, "output_tokens": 5, "total_tokens": 205},
            }
        }),
    ));
    environment
        .server()
        .push("/v1/responses", MockResponse::sse(&second_sse));

    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);

    let first_events = harness
        .send_message("Edit the file and inspect it", Vec::new())
        .await?;
    let approval_id = first_events
        .iter()
        .find_map(|event| match event {
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event:
                    SessionEvent::ApprovalRequested {
                        approval_id, call, ..
                    },
                ..
            }) => {
                assert_eq!(call.tool_name().as_ref(), "shell.exec");
                Some(*approval_id)
            }
            _ => None,
        })
        .ok_or("first command result must contain the approval request")?;
    assert!(first_events.iter().any(|event| matches!(
        event,
        UiEvent::ApprovalRequired { prompt, .. } if prompt.tool.as_ref() == "shell.exec"
    )));
    assert!(first_events.iter().any(|event| matches!(
        event,
        UiEvent::StatusChanged(SessionStatus::AwaitingApproval)
    )));

    let events_at_approval = harness.events()?;
    assert!(
        events_at_approval
            .iter()
            .any(|env| matches!(&env.event, SessionEvent::AssistantMessage { .. }))
    );
    assert!(events_at_approval.iter().any(|env| matches!(
        &env.event,
        SessionEvent::ToolCall {
            payload: ToolCallPayload::RunCode(_),
            ..
        }
    )));
    assert!(
        events_at_approval
            .iter()
            .any(|env| matches!(&env.event, SessionEvent::ApprovalRequested { .. }))
    );
    assert!(
        !events_at_approval
            .iter()
            .any(|env| matches!(&env.event, SessionEvent::BlockCompleted { .. }))
    );

    let second_events = harness
        .decide_approval(approval_id, ApprovalDecision::Once)
        .await?;
    assert!(
        second_events
            .iter()
            .any(|event| matches!(event, UiEvent::StatusChanged(SessionStatus::Idle)))
    );
    assert!(second_events.iter().any(|event| matches!(
        event,
        UiEvent::EventAppended(harutal_core::events::EventEnvelope {
            event: SessionEvent::TurnEnd {
                reason: TurnEndReason::Complete,
                ..
            },
            ..
        })
    )));

    let edited = std::fs::read_to_string(&source_path)?;
    assert_eq!(edited, "pub fn answer() -> i32 {\n    42\n}\n");

    harness.assert_gap_free()?;
    let events = harness.events()?;
    let types: Vec<&str> = events.iter().map(|env| env.event.event_type()).collect();
    assert_eq!(
        types,
        vec![
            "system/message",
            "turn/start",
            "user/message",
            "session/route",
            "request/header",
            "request/attempt",
            "usage",
            "assistant/message",
            "tool/call",
            "program/start",
            "tool/call",
            "tool/result",
            "approval/requested",
            "approval/decided",
            "tool/call",
            "tool/result",
            "program/end",
            "tool/result",
            "block/completed",
            "request/header",
            "request/attempt",
            "usage",
            "assistant/message",
            "block/completed",
            "turn/end",
        ]
    );

    let approval_requested = events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::ApprovalRequested { call, .. } => Some(call.clone()),
            _ => None,
        })
        .ok_or("approval requested event present")?;
    assert_eq!(approval_requested.tool_name().as_ref(), "shell.exec");

    let blocks: Vec<_> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::BlockCompleted {
                block_id,
                tool_results,
                tools,
                ..
            } => Some((*block_id, *tool_results, tools.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0].0, BlockId::new(0));
    assert_eq!(blocks[0].1, 1);
    let fs_edit = ToolName::try_new("fs.edit".to_owned())?;
    let shell_exec = ToolName::try_new("shell.exec".to_owned())?;
    assert_eq!(blocks[0].2.get(&fs_edit), Some(&1));
    assert_eq!(blocks[0].2.get(&shell_exec), Some(&1));
    assert_eq!(blocks[1].0, BlockId::new(1));
    assert_eq!(blocks[1].1, 0);
    assert!(blocks[1].2.is_empty());

    let outer_result = events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { text }),
                ..
            } => Some(text.clone()),
            _ => None,
        })
        .ok_or("outer run_code result present")?;
    assert!(outer_result.contains("\"stdout\""));
    assert!(outer_result.contains("42"));

    let requests = harness.captured_requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|request| request.path == "/v1/responses")
    );
    let bodies = harness.request_json()?;
    assert_eq!(bodies[0]["parallel_tool_calls"], Value::Bool(false));
    assert_eq!(bodies[0]["store"], Value::Bool(false));

    harness.close().await?;
    let mut reopened = SessionActor::new(harness.environment().actor_config())?;
    let reopened_events = harness.events()?;
    // Reopening after prior program state appends exactly one `runtime/reset { app_restart }`;
    // every pre-existing event is preserved byte-for-byte and no initial event is duplicated.
    assert_eq!(reopened_events.len(), events.len() + 1);
    for (index, (left, right)) in reopened_events.iter().zip(events.iter()).enumerate() {
        assert_eq!(left, right, "event {index} differs after reopen");
    }
    assert!(matches!(
        &reopened_events[events.len()].event,
        SessionEvent::RuntimeReset {
            reason: ResetReason::AppRestart
        }
    ));
    let lock_attempt = SessionLock::acquire_writer(&harness.environment().session_dir);
    assert!(matches!(lock_attempt, Err(StoreError::Locked { .. })));

    let origin = events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::RequestHeader { origin, .. } => Some(origin.clone()),
            _ => None,
        })
        .ok_or("request header origin present")?;
    let projected = ProjectionEngine::derive_model_history(&reopened_events, &origin, None);
    let kinds: Vec<&str> = projected
        .items
        .iter()
        .map(|item| match item {
            HistoryItem::User { .. } => "user",
            HistoryItem::Assistant { .. } => "assistant",
            HistoryItem::ToolResult { .. } => "tool-result",
            HistoryItem::ProjectInstructions { .. } => "instructions",
            HistoryItem::CompactedSummary { .. } => "summary",
            HistoryItem::RuntimeNotice { .. } => "runtime-notice",
        })
        .collect();
    assert_eq!(
        kinds,
        vec![
            "user",
            "assistant",
            "tool-result",
            "assistant",
            "runtime-notice"
        ]
    );
    assert_eq!(projected.live_blocks.len(), 2);

    reopened.close().await?;
    let lock_after = SessionLock::acquire_writer(&harness.environment().session_dir);
    assert!(lock_after.is_ok());
    Ok(())
}

fn tool_call_frame(call_id: &str, item_id: &str, output_index: u64, code: &str) -> String {
    let arguments = serde_json::to_string(&json!({"code": code})).unwrap_or_default();
    sse_frame(
        "response.output_item.done",
        &json!({
            "type": "response.output_item.done",
            "output_index": output_index,
            "item": {
                "id": item_id,
                "type": "function_call",
                "call_id": call_id,
                "name": "run_code",
                "arguments": arguments,
            }
        }),
    )
}

fn completed_frame(response_id: &str, input_tokens: u64, output_tokens: u64) -> String {
    sse_frame(
        "response.completed",
        &json!({
            "type": "response.completed",
            "response": {
                "id": response_id,
                "status": "completed",
                "usage": {
                    "input_tokens": input_tokens,
                    "output_tokens": output_tokens,
                    "total_tokens": input_tokens + output_tokens,
                },
            }
        }),
    )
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
            }
        }),
    ));
    sse.push_str(&completed_frame(response_id, 50, 4));
    sse
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_settles_committed_outer_calls_as_cancelled_and_returns_idle() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let mut first_sse = String::new();
    first_sse.push_str(&tool_call_frame(
        "call_run_a",
        "fc_a",
        0,
        "await tools.shell.exec(command=\"echo first\")\nreturn 1",
    ));
    first_sse.push_str(&tool_call_frame("call_run_b", "fc_b", 1, "return 2"));
    first_sse.push_str(&completed_frame("resp_stop_1", 80, 20));
    environment
        .server()
        .push("/v1/responses", MockResponse::sse(&first_sse));
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_stop_2", "Recovered.")),
    );

    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);

    let idle_stop = harness.stop().await?;
    assert!(idle_stop.is_empty());

    let first_events = harness.send_message("Run two programs", Vec::new()).await?;
    assert!(first_events.iter().any(|event| matches!(
        event,
        UiEvent::StatusChanged(SessionStatus::AwaitingApproval)
    )));

    // The harness Stop cancels the shared token; the suspended turn task settles in the
    // background, so wait for its durable turn end.
    let stop_events = harness.stop().await?;
    assert!(stop_events.is_empty());
    let events = wait_for_turn_end(&harness).await?;
    harness.assert_gap_free()?;
    let types: Vec<&str> = events.iter().map(|env| env.event.event_type()).collect();
    assert_eq!(
        types,
        vec![
            "system/message",
            "turn/start",
            "user/message",
            "session/route",
            "request/header",
            "request/attempt",
            "usage",
            "assistant/message",
            "tool/call",
            "tool/call",
            "program/start",
            "approval/requested",
            "approval/decided",
            "tool/call",
            "tool/result",
            "runtime/reset",
            "program/end",
            "tool/result",
            "tool/result",
            "block/completed",
            "turn/end",
        ]
    );

    let runtime_reset = events.iter().find_map(|env| match &env.event {
        SessionEvent::RuntimeReset { reason } => Some(*reason),
        _ => None,
    });
    assert_eq!(runtime_reset, Some(ResetReason::Stop));

    let approval_decided = events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::ApprovalDecided {
                decision,
                decided_by,
                ..
            } => Some((*decision, *decided_by)),
            _ => None,
        })
        .ok_or("approval decision present")?;
    assert_eq!(approval_decided.0, ApprovalDecision::Deny);
    assert_eq!(
        approval_decided.1,
        harutal_core::events::ApprovalActor::Cancelled
    );

    let outer_results: Vec<_> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::ToolResult {
                call_id,
                outcome: ToolOutcome::Err(error),
                ..
            } if call_id.as_ref() == "call_run_a" || call_id.as_ref() == "call_run_b" => {
                Some((call_id.clone(), error.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(outer_results.len(), 2);
    assert_eq!(outer_results[0].0.as_ref(), "call_run_a");
    assert_eq!(outer_results[1].0.as_ref(), "call_run_b");
    assert!(
        outer_results
            .iter()
            .all(|(_, error)| matches!(error, harutal_core::error::ToolError::Cancelled))
    );

    let block = events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::BlockCompleted {
                block_id,
                tool_results,
                ..
            } => Some((*block_id, *tool_results)),
            _ => None,
        })
        .ok_or("cancelled block completion present")?;
    assert_eq!(block, (BlockId::new(0), 2));
    let turn_end = events.iter().find_map(|env| match &env.event {
        SessionEvent::TurnEnd { reason, .. } => Some(*reason),
        _ => None,
    });
    assert_eq!(turn_end, Some(TurnEndReason::Cancelled));

    // The actor returns to idle and accepts the next turn after Stop.
    let next_events = harness.send_message("Continue", Vec::new()).await?;
    assert!(next_events.iter().any(|event| matches!(
        event,
        UiEvent::EventAppended(harutal_core::events::EventEnvelope {
            event: SessionEvent::TurnEnd {
                reason: TurnEndReason::Complete,
                ..
            },
            ..
        })
    )));
    assert!(next_events.iter().any(|event| matches!(
        event,
        UiEvent::EventAppended(harutal_core::events::EventEnvelope {
            event: SessionEvent::RuntimeReset {
                reason: ResetReason::Stop
            },
            ..
        })
    )));
    let events_after = harness.events()?;
    assert_eq!(
        events_after
            .iter()
            .filter(|env| matches!(env.event, SessionEvent::BlockCompleted { .. }))
            .count(),
        2
    );

    harness.close().await?;
    Ok(())
}

async fn wait_for_turn_end(
    harness: &ActorHarness<SessionActor>,
) -> HarnessResult<Vec<EventEnvelope>> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let events = harness.events()?;
        if events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::TurnEnd { .. }))
        {
            return Ok(events);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out waiting for the cancelled turn to settle",
            )
            .into());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_mid_stream_discards_partial_output_and_next_turn_uses_a_fresh_token()
-> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let partial = sse_frame(
        "response.output_text.delta",
        &json!({
            "type": "response.output_text.delta",
            "item_id": "msg_slow",
            "output_index": 0,
            "delta": "Partial"
        }),
    );
    let completed = sse_frame(
        "response.completed",
        &json!({
            "type": "response.completed",
            "response": {"id": "resp_slow", "status": "completed"}
        }),
    );
    let mut slow = MockResponse::sse(&format!("{partial}{completed}"));
    slow.chunk_delay = Duration::from_millis(500);
    environment.server().push("/v1/responses", slow);
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_after_stop", "Fresh.")),
    );

    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);

    let stop_future = async {
        loop {
            if !harness.captured_requests().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // After the first streamed delta arrives but before the delayed completed frame.
        tokio::time::sleep(Duration::from_millis(600)).await;
        harness.stop().await
    };
    let (send_result, stop_result) = tokio::join!(
        harness.send_message("Stream a reply", Vec::new()),
        stop_future
    );
    let send_events = send_result?;
    assert!(stop_result?.is_empty());
    assert!(send_events.iter().any(|event| matches!(
        event,
        UiEvent::EventAppended(harutal_core::events::EventEnvelope {
            event: SessionEvent::TurnEnd {
                reason: TurnEndReason::Cancelled,
                ..
            },
            ..
        })
    )));
    assert!(
        send_events
            .iter()
            .any(|event| matches!(event, UiEvent::StatusChanged(SessionStatus::Idle)))
    );

    harness.assert_gap_free()?;
    let events = harness.events()?;
    let types: Vec<&str> = events.iter().map(|env| env.event.event_type()).collect();
    assert_eq!(
        types,
        vec![
            "system/message",
            "turn/start",
            "user/message",
            "session/route",
            "request/header",
            "request/attempt",
            "turn/end",
        ]
    );
    assert!(!events.iter().any(|env| matches!(
        env.event,
        SessionEvent::AssistantMessage { .. }
            | SessionEvent::BlockCompleted { .. }
            | SessionEvent::ToolResult { .. }
    )));
    let turn_end = events.iter().find_map(|env| match &env.event {
        SessionEvent::TurnEnd { reason, .. } => Some(*reason),
        _ => None,
    });
    assert_eq!(turn_end, Some(TurnEndReason::Cancelled));

    // A later turn replaces the shared token and is not pre-cancelled.
    let next_events = harness.send_message("Continue", Vec::new()).await?;
    assert!(next_events.iter().any(|event| matches!(
        event,
        UiEvent::EventAppended(harutal_core::events::EventEnvelope {
            event: SessionEvent::TurnEnd {
                reason: TurnEndReason::Complete,
                ..
            },
            ..
        })
    )));
    harness.assert_gap_free()?;
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resolved_provider_credential_is_redacted_from_tool_output_and_events() -> HarnessResult<()>
{
    const CANARY: &str = "offline-test-secret";
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    std::fs::write(environment.workspace.join("secret.txt"), CANARY)?;
    let program = "res = await tools.fs.read(path=\"secret.txt\")\nreturn res[\"content\"]";
    let mut first_sse = String::new();
    first_sse.push_str(&tool_call_frame("call_read_secret", "fc_read", 0, program));
    first_sse.push_str(&completed_frame("resp_redact_1", 60, 10));
    environment
        .server()
        .push("/v1/responses", MockResponse::sse(&first_sse));
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_redact_2", "Redacted.")),
    );

    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let ui_events = harness
        .send_message("Read the secret file", Vec::new())
        .await?;
    assert!(ui_events.iter().any(|event| matches!(
        event,
        UiEvent::EventAppended(harutal_core::events::EventEnvelope {
            event: SessionEvent::TurnEnd {
                reason: TurnEndReason::Complete,
                ..
            },
            ..
        })
    )));
    harness.assert_gap_free()?;
    let events = harness.events()?;
    for envelope in &events {
        let serialized = serde_json::to_string(&envelope.event)?;
        assert!(
            !serialized.contains(CANARY),
            "secret canary leaked into {} event",
            envelope.event.event_type()
        );
    }
    let nested_content = events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::ToolResult {
                outcome:
                    ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsRead(output))),
                ..
            } => Some(output.content.clone()),
            _ => None,
        })
        .ok_or("fs.read tool result present")?;
    assert_eq!(nested_content, harutal_agent::redactor::REDACTED);
    let outer_result = events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { text }),
                ..
            } => Some(text.clone()),
            _ => None,
        })
        .ok_or("outer run_code result present")?;
    assert!(outer_result.contains(harutal_agent::redactor::REDACTED));
    assert!(!outer_result.contains(CANARY));
    for body in harness.request_json()? {
        assert!(!body.to_string().contains(CANARY));
    }
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_running_actor_without_close_preserves_writer_lock_and_log() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let mut first_sse = tool_call_frame(
        "call_drop",
        "fc_drop",
        0,
        "await tools.shell.exec(command=\"echo drop\")\nreturn 1",
    );
    first_sse.push_str(&completed_frame("resp_drop", 100, 10));
    environment
        .server()
        .push("/v1/responses", MockResponse::sse(&first_sse));
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_after_drop", "Reopened.")),
    );
    let mut actor = SessionActor::new(environment.actor_config())?;
    let first = actor
        .handle(SessionCommand::SendMessage {
            text: "Run a command".to_owned(),
            images: Vec::new(),
        })
        .await?;
    assert!(first.iter().any(|event| matches!(
        event,
        UiEvent::StatusChanged(SessionStatus::AwaitingApproval)
    )));
    assert!(matches!(
        SessionLock::acquire_writer(&environment.session_dir),
        Err(StoreError::Locked { .. })
    ));
    drop(actor);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut reopened = loop {
        match SessionActor::new(environment.actor_config()) {
            Ok(actor) => break actor,
            Err(harutal_agent::protocol::AgentError::Store(StoreError::Locked { .. })) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "writer lock was not released after dropping the actor",
                    )
                    .into());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(error) => return Err(error.into()),
        }
    };
    let events = JsonlLog::for_session(&environment.session_dir)
        .read_valid_prefix()?
        .events;
    for (index, envelope) in events.iter().enumerate() {
        assert_eq!(envelope.seq.0, index as u64, "gap or duplicate after drop");
    }
    let second = reopened
        .handle(SessionCommand::SendMessage {
            text: "Continue".to_owned(),
            images: Vec::new(),
        })
        .await?;
    assert!(second.iter().any(|event| matches!(
        event,
        UiEvent::EventAppended(harutal_core::events::EventEnvelope {
            event: SessionEvent::TurnEnd {
                reason: TurnEndReason::Complete,
                ..
            },
            ..
        })
    )));
    let events = JsonlLog::for_session(&environment.session_dir)
        .read_valid_prefix()?
        .events;
    for (index, envelope) in events.iter().enumerate() {
        assert_eq!(
            envelope.seq.0, index as u64,
            "sequence corruption after reopen"
        );
    }
    reopened.close().await?;
    environment.runtime.close().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_sink_appends_stay_gap_free() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let actor = SessionActor::new(environment.actor_config())?;
    drop(actor);
    let sink_ref: Arc<_> = Arc::clone(&environment.sink);
    let sink: Arc<dyn EventSink> = sink_ref;
    let mut tasks = Vec::new();
    for worker in 0..8u32 {
        let sink = Arc::clone(&sink);
        tasks.push(tokio::spawn(async move {
            for index in 0..25u32 {
                sink.append_batch(&[SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                    DiagnosticWarning::RuntimeNotice {
                        message: format!("worker {worker} item {index}"),
                    },
                ))])?;
            }
            Ok::<(), harutal_core::error::ToolError>(())
        }));
    }
    for task in tasks {
        task.await
            .map_err(|error| std::io::Error::other(error.to_string()))??;
    }
    let events = JsonlLog::for_session(&environment.session_dir)
        .read_valid_prefix()?
        .events;
    for (index, envelope) in events.iter().enumerate() {
        assert_eq!(envelope.seq.0, index as u64, "gap or duplicate at {index}");
    }
    assert!(events.len() >= 200);
    environment.runtime.close().await;
    Ok(())
}
