//! Wave 2 turn-loop sync wiring: stateful delta/reset/expiry, overflow retry, Option A enforcement,
//! manual Full compaction, and Stop during complete compaction.

#[expect(
    dead_code,
    reason = "shared Wave 0 harness exposes helpers used by later behavioral suites"
)]
mod common;

use std::time::Duration;

use common::{ActorHarness, HarnessEnvironment, HarnessOptions, HarnessResult};
use harutal_agent::SessionActor;
use harutal_agent::SessionCommandHandler as _;
use harutal_agent::protocol::{
    AgentError, SessionCommand, SessionStatus, UiEvent, UserImageAttachment,
};
use harutal_config::schema::{ConfigV1, ResponseState};
use harutal_core::events::{
    ChainResetReason, CompactionStatus, CompactionTrigger, EventEnvelope, ReminderTier,
    SessionEvent, TurnEndReason, ViolationReason,
};
use std::num::{NonZeroU32, NonZeroU64};

use harutal_core::error::{DiagnosticWarning, ImageError, SessionDiagnostic};
use harutal_core::ids::{
    ApiProtocol, BlockId, BlockRange, ChainId, ModelId, ProviderId, RequestId, ResponseId,
};
use harutal_core::llm::ProviderErrorKind;
use harutal_core::policy::ApprovalDecision;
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

fn final_text_sse_with_usage(response_id: &str, text: &str, input_tokens: u64) -> String {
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

fn model_switches(events: &[EventEnvelope]) -> Vec<(ProviderId, ModelId, ProviderId, ModelId)> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::ModelSwitch {
                from_provider,
                from_model,
                to_provider,
                to_model,
                ..
            } => Some((
                from_provider.clone(),
                from_model.clone(),
                to_provider.clone(),
                to_model.clone(),
            )),
            _ => None,
        })
        .collect()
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
                "timed out waiting for the turn to settle",
            )
            .into());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn stateful_options() -> HarnessOptions {
    HarnessOptions {
        protocol: ApiProtocol::Responses,
        response_state: ResponseState::Stateful,
        ..HarnessOptions::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stateful_delta_continuation_reset_and_one_expiry_recovery() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(stateful_options()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_one", "First answer.")),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_two", "Second answer.")),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::json(
            400,
            json!({"error": {"message": "invalid value", "param": "previous_response_id"}}),
        ),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_three", "Recovered after expiry.")),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_four", "After reset.")),
    );

    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    for text in ["one", "two", "three"] {
        let events = harness.send_message(text, Vec::new()).await?;
        assert!(events.iter().any(|event| matches!(
            event,
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::TurnEnd {
                    reason: TurnEndReason::Complete,
                    ..
                },
                ..
            })
        )));
    }
    let mut updated = harness.environment().config.clone();
    updated.agent.system_prompt = "Updated system prompt.".to_owned();
    updated.validate()?;
    harness.update_settings(updated).await?;
    let events = harness.send_message("four", Vec::new()).await?;
    assert!(events.iter().any(|event| matches!(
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
    let failures: Vec<(ProviderErrorKind, NonZeroU32)> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::RequestFailed {
                error, attempts, ..
            } => Some((error.kind.clone(), *attempts)),
            _ => None,
        })
        .collect();
    assert_eq!(
        failures,
        vec![(
            ProviderErrorKind::ExpiredPreviousResponseId,
            NonZeroU32::MIN
        )]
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
        vec![
            TurnEndReason::Complete,
            TurnEndReason::Complete,
            TurnEndReason::Complete,
            TurnEndReason::Complete,
        ]
    );

    let chains: Vec<(ChainId, ResponseId)> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::ResponseChain {
                chain_id,
                response_id,
                ..
            } => Some((*chain_id, response_id.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(chains.len(), 4);
    assert_eq!(chains[0].1.as_ref(), "resp_one");
    assert_eq!(chains[1].1.as_ref(), "resp_two");
    assert_eq!(chains[2].1.as_ref(), "resp_three");
    assert_eq!(chains[3].1.as_ref(), "resp_four");
    assert_eq!(chains[0].0, chains[1].0, "continuation keeps the chain id");
    assert_ne!(
        chains[1].0, chains[2].0,
        "expiry recovery starts a new chain"
    );
    assert_ne!(chains[2].0, chains[3].0, "prompt reset starts a new chain");

    let resets: Vec<(ChainResetReason, Option<ResponseId>)> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::ResponseChainReset {
                reason,
                previous_response_id,
            } => Some((*reason, previous_response_id.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(resets.len(), 2);
    assert_eq!(resets[0].0, ChainResetReason::ExpiryRecovery);
    assert_eq!(
        resets[0].1.as_ref().map(ResponseId::as_ref),
        Some("resp_two")
    );
    assert_eq!(resets[1].0, ChainResetReason::SystemPromptChange);
    assert_eq!(
        resets[1].1.as_ref().map(ResponseId::as_ref),
        Some("resp_three")
    );

    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 5);
    assert!(bodies[0].get("previous_response_id").is_none());
    assert_eq!(bodies[0]["input"].as_array().map(Vec::len), Some(1));
    assert!(bodies[0].to_string().contains("one"));

    assert_eq!(bodies[1]["previous_response_id"], json!("resp_one"));
    let input_one = bodies[1]["input"].as_array().ok_or("input array")?;
    assert_eq!(input_one.len(), 1, "continuation sends only the new delta");
    assert!(input_one[0].to_string().contains("two"));
    assert!(!bodies[1].to_string().contains("First answer."));

    assert_eq!(bodies[2]["previous_response_id"], json!("resp_two"));
    let input_two = bodies[2]["input"].as_array().ok_or("input array")?;
    assert_eq!(input_two.len(), 1);
    assert!(input_two[0].to_string().contains("three"));

    assert!(bodies[3].get("previous_response_id").is_none());
    let input_three = bodies[3]["input"].as_array().ok_or("input array")?;
    assert_eq!(input_three.len(), 5, "expiry recovery sends full history");
    assert!(bodies[3].to_string().contains("one"));
    assert!(bodies[3].to_string().contains("three"));

    assert!(bodies[4].get("previous_response_id").is_none());
    let input_four = bodies[4]["input"].as_array().ok_or("input array")?;
    assert_eq!(input_four.len(), 7, "prompt reset sends full history");
    assert!(bodies[4].to_string().contains("four"));
    assert!(
        bodies[4]["instructions"]
            .as_str()
            .is_some_and(|text| text.contains("Updated system prompt."))
    );

    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overflow_runs_complete_compaction_and_retries_once() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a",
            "call_a",
            "fc_a",
            "return \"a\"",
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_b",
            "call_b",
            "fc_b",
            "return \"b\"",
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::json(
            400,
            json!({
                "error": {
                    "message": "too long",
                    "type": "invalid_request_error",
                    "code": "context_length_exceeded",
                }
            }),
        ),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_summary", "S")),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse(
            "resp_recovered",
            "Recovered after overflow.",
        )),
    );

    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let events = harness.send_message("Do two steps", Vec::new()).await?;
    assert!(events.iter().any(|event| matches!(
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
    assert_eq!(
        compaction_starts(&events),
        vec![CompactionTrigger::Overflow]
    );
    assert_eq!(compaction_ends(&events), vec![CompactionStatus::Ok]);
    let failures: Vec<(ProviderErrorKind, NonZeroU32, RequestId)> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::RequestFailed {
                request_id,
                error,
                attempts,
                ..
            } => Some((error.kind.clone(), *attempts, *request_id)),
            _ => None,
        })
        .collect();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].0, ProviderErrorKind::ContextOverflow);
    assert_eq!(failures[0].1, NonZeroU32::MIN);
    let header_ids: Vec<RequestId> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::RequestHeader { request_id, .. } => Some(*request_id),
            _ => None,
        })
        .collect();
    assert_eq!(header_ids.len(), 4);
    assert_eq!(failures[0].2, header_ids[2]);
    assert_ne!(header_ids[2], header_ids[3]);
    let attempts: Vec<NonZeroU32> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::RequestAttempt { attempt, .. } => Some(*attempt),
            _ => None,
        })
        .collect();
    assert_eq!(attempts, vec![NonZeroU32::MIN; 4]);
    let summaries: Vec<BlockRange> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionSummary { block_range, .. } => Some(*block_range),
            _ => None,
        })
        .collect();
    assert_eq!(
        summaries,
        vec![BlockRange::new(BlockId::new(0), BlockId::new(0))?]
    );
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 5, "two steps, overflow, summary, retry");
    assert!(
        !bodies[2]["input"]
            .to_string()
            .contains("<compacted-summary>")
    );
    let retry = bodies[4]["input"].to_string();
    assert!(retry.contains("<compacted-summary>"));
    assert!(retry.contains("[summary block 0]"));
    assert!(bodies[4].to_string().contains("Do two steps"));
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_overflow_fails_the_turn() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a",
            "call_a",
            "fc_a",
            "return \"a\"",
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_b",
            "call_b",
            "fc_b",
            "return \"b\"",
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
        MockResponse::sse(&final_text_sse("resp_summary", "S")),
    );
    environment.server().push("/v1/responses", overflow);

    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let events = harness.send_message("Do two steps", Vec::new()).await?;
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::EventAppended(harutal_core::events::EventEnvelope {
            event: SessionEvent::TurnEnd {
                reason: TurnEndReason::Error,
                ..
            },
            ..
        })
    )));
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(
        compaction_starts(&events),
        vec![CompactionTrigger::Overflow]
    );
    assert_eq!(compaction_ends(&events), vec![CompactionStatus::Ok]);
    let failures: Vec<(ProviderErrorKind, NonZeroU32, RequestId)> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::RequestFailed {
                request_id,
                error,
                attempts,
                ..
            } => Some((error.kind.clone(), *attempts, *request_id)),
            _ => None,
        })
        .collect();
    assert_eq!(failures.len(), 2);
    assert!(failures.iter().all(
        |(kind, attempts, _)| *kind == ProviderErrorKind::ContextOverflow
            && *attempts == NonZeroU32::MIN
    ));
    let header_ids: Vec<RequestId> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::RequestHeader { request_id, .. } => Some(*request_id),
            _ => None,
        })
        .collect();
    assert_eq!(header_ids.len(), 4);
    assert_eq!(failures[0].2, header_ids[2]);
    assert_eq!(failures[1].2, header_ids[3]);
    assert_eq!(harness.request_json()?.len(), 5);
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enforcement_escalates_after_two_failing_steps() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_0",
            "call_0",
            "fc_0",
            "return \"a\"",
            600_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_1",
            "call_1",
            "fc_1",
            "return \"b\"",
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_2",
            "call_2",
            "fc_2",
            "return \"c\"",
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_summary", "S")),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_done", "Done.")),
    );

    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let events = harness.send_message("Keep working", Vec::new()).await?;
    assert!(events.iter().any(|event| matches!(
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
    let reminders: Vec<ReminderTier> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionReminder { tier, .. } => Some(*tier),
            _ => None,
        })
        .collect();
    assert_eq!(reminders, vec![ReminderTier::Enforced]);
    let violations: Vec<ViolationReason> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionViolation { reason, .. } => Some(*reason),
            _ => None,
        })
        .collect();
    assert_eq!(
        violations,
        vec![ViolationReason::NoCompaction, ViolationReason::NoCompaction]
    );
    assert_eq!(
        compaction_starts(&events),
        vec![CompactionTrigger::Threshold]
    );
    assert_eq!(compaction_ends(&events), vec![CompactionStatus::Ok]);
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 5, "three steps, summary, final");
    assert!(
        bodies[1]
            .to_string()
            .contains("Compaction enforcement is active")
    );
    assert!(
        bodies[2]
            .to_string()
            .contains("The previous step did not commit a valid context.compact")
    );
    assert!(
        bodies[4]["input"]
            .to_string()
            .contains("<compacted-summary>")
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn final_text_step_under_enforcement_is_exempt() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_0",
            "call_0",
            "fc_0",
            "return \"a\"",
            600_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_final", "All done.")),
    );

    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let events = harness.send_message("Finish now", Vec::new()).await?;
    assert!(events.iter().any(|event| matches!(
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
    assert!(compaction_starts(&events).is_empty());
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::CompactionViolation { .. }))
    );
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 2);
    assert!(
        bodies[1]
            .to_string()
            .contains("Compaction enforcement is active")
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_full_compaction_while_idle() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a",
            "call_a",
            "fc_a",
            "return \"a\"",
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_b",
            "call_b",
            "fc_b",
            "return \"b\"",
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_done", "Done.")),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_manual", "M")),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_after", "After full.")),
    );

    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("Build two blocks", Vec::new()).await?;
    let turns_before = harness
        .events()?
        .iter()
        .filter(|env| matches!(env.event, SessionEvent::TurnStart { .. }))
        .count();
    let full_events = harness.full_compaction().await?;
    assert!(full_events.iter().any(|event| matches!(
        event,
        UiEvent::CompactionProgress {
            status: CompactionStatus::Ok
        }
    )));
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(
        compaction_starts(&events),
        vec![CompactionTrigger::ManualComplete]
    );
    assert_eq!(compaction_ends(&events), vec![CompactionStatus::Ok]);
    let summaries: Vec<BlockRange> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionSummary {
                block_range, text, ..
            } => {
                assert_eq!(text, "M");
                Some(*block_range)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        summaries,
        vec![BlockRange::new(BlockId::new(0), BlockId::new(1))?]
    );
    assert_eq!(
        events
            .iter()
            .filter(|env| matches!(env.event, SessionEvent::TurnStart { .. }))
            .count(),
        turns_before,
        "idle full compaction starts no turn"
    );

    let follow_up = harness.send_message("Continue", Vec::new()).await?;
    assert!(follow_up.iter().any(|event| matches!(
        event,
        UiEvent::EventAppended(harutal_core::events::EventEnvelope {
            event: SessionEvent::TurnEnd {
                reason: TurnEndReason::Complete,
                ..
            },
            ..
        })
    )));
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 5);
    let follow_up_input = bodies[4]["input"].to_string();
    assert!(follow_up_input.contains("<compacted-summary>"));
    assert!(follow_up_input.contains("[summary block 0–1]"));
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_full_rejected_while_turn_is_active() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_wait",
            "call_wait",
            "fc_wait",
            "await tools.shell.exec(command=\"echo x\")\nreturn 1",
            1000,
        )),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let first = harness.send_message("Run a command", Vec::new()).await?;
    assert!(first.iter().any(|event| matches!(
        event,
        UiEvent::StatusChanged(SessionStatus::AwaitingApproval)
    )));
    let full = harness.full_compaction().await;
    assert!(matches!(full, Err(AgentError::InvalidState(_))));
    harness.stop().await?;
    let events = wait_for_turn_end(&harness).await?;
    assert!(events.iter().any(|env| matches!(
        &env.event,
        SessionEvent::TurnEnd {
            reason: TurnEndReason::Cancelled,
            ..
        }
    )));
    harness.assert_gap_free()?;
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_during_complete_compaction_settles_cancelled() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a",
            "call_a",
            "fc_a",
            "return \"a\"",
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_b",
            "call_b",
            "fc_b",
            "return \"b\"",
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_done", "Done.")),
    );
    let slow_body = format!(
        "{}{}",
        sse_frame(
            "response.output_text.delta",
            &json!({
                "type": "response.output_text.delta",
                "item_id": "msg_slow",
                "output_index": 0,
                "delta": "Slow"
            }),
        ),
        sse_frame(
            "response.completed",
            &json!({
                "type": "response.completed",
                "response": {"id": "resp_slow", "status": "completed"}
            }),
        ),
    );
    let mut slow = MockResponse::sse(&slow_body);
    slow.chunk_delay = Duration::from_millis(500);
    environment.server().push("/v1/responses", slow);

    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("Build two blocks", Vec::new()).await?;
    let stop_future = async {
        loop {
            if harness.captured_requests().len() >= 4 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        harness.stop_command().await
    };
    let (full_result, stop_result) = tokio::join!(harness.full_compaction(), stop_future);
    let full_events = full_result?;
    assert!(stop_result?.is_empty());
    assert!(full_events.iter().any(|event| matches!(
        event,
        UiEvent::CompactionProgress {
            status: CompactionStatus::Cancelled
        }
    )));
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(
        compaction_starts(&events),
        vec![CompactionTrigger::ManualComplete]
    );
    assert_eq!(compaction_ends(&events), vec![CompactionStatus::Cancelled]);
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::CompactionSummary { .. }))
    );
    assert!(!events.iter().any(|env| matches!(
        env.event,
        SessionEvent::TurnEnd {
            reason: TurnEndReason::Cancelled,
            ..
        }
    )));
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_during_in_turn_complete_compaction_cancels_the_turn() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    // Two tool steps; the second reports exact provider usage at `complete_ratio`
    // (0.80 of W = 1,000,000), so the after-step evaluation runs a threshold complete compaction
    // before the next step. Block 0 is eligible because the newest block is retained.
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a",
            "call_a",
            "fc_a",
            "return \"a\"",
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_b",
            "call_b",
            "fc_b",
            "return \"b\"",
            800_000,
        )),
    );
    let mut slow_summary = MockResponse::sse(&final_text_sse("resp_summary", "S"));
    slow_summary.chunk_delay = Duration::from_secs(30);
    environment.server().push("/v1/responses", slow_summary);
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_after", "After.")),
    );

    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let stop_future = async {
        loop {
            if harness.captured_requests().len() >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        harness.stop_command().await
    };
    let (turn_result, stop_result) =
        tokio::join!(harness.send_message("Compact now", Vec::new()), stop_future);
    let turn_events = turn_result?;
    let _ignored = stop_result?;
    assert!(
        turn_events.iter().any(|event| matches!(
            event,
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::TurnEnd {
                    reason: TurnEndReason::Cancelled,
                    ..
                },
                ..
            })
        )),
        "Stop during an in-turn complete compaction cancels the turn"
    );
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(
        compaction_starts(&events),
        vec![CompactionTrigger::Threshold],
        "the threshold trigger started the summarization"
    );
    assert_eq!(compaction_ends(&events), vec![CompactionStatus::Cancelled]);
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::CompactionSummary { .. })),
        "a cancelled summarization commits no summary"
    );

    let follow_up = harness.send_message("Continue", Vec::new()).await?;
    assert!(follow_up.iter().any(|event| matches!(
        event,
        UiEvent::EventAppended(harutal_core::events::EventEnvelope {
            event: SessionEvent::TurnEnd {
                reason: TurnEndReason::Complete,
                ..
            },
            ..
        })
    )));
    let bodies = harness.request_json()?;
    assert_eq!(
        bodies.len(),
        4,
        "two tool steps, cancelled summary, follow-up"
    );
    let follow_up_input = bodies[3]["input"].to_string();
    assert!(
        !follow_up_input.contains("<compacted-summary>"),
        "the cancelled compaction left no summary in the projection"
    );
    assert!(
        follow_up_input.contains("Compact now"),
        "the follow-up request still carries the uncompacted history"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_full_compaction_returns_to_idle_and_keeps_the_history() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a",
            "call_a",
            "fc_a",
            "return \"a\"",
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_b",
            "call_b",
            "fc_b",
            "return \"b\"",
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_done", "Done.")),
    );
    let mut slow_summary = MockResponse::sse(&final_text_sse("resp_slow", "S"));
    slow_summary.chunk_delay = Duration::from_secs(30);
    environment.server().push("/v1/responses", slow_summary);
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_ok", "M2")),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_after", "After.")),
    );

    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("Build two blocks", Vec::new()).await?;
    let stop_future = async {
        loop {
            if harness.captured_requests().len() >= 4 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        harness.stop_command().await
    };
    let (full_result, stop_result) = tokio::join!(harness.full_compaction(), stop_future);
    let full_events = full_result?;
    let _ignored = stop_result?;
    assert!(full_events.iter().any(|event| matches!(
        event,
        UiEvent::CompactionProgress {
            status: CompactionStatus::Cancelled
        }
    )));
    assert!(
        full_events
            .iter()
            .any(|event| matches!(event, UiEvent::StatusChanged(SessionStatus::Idle))),
        "a cancelled Full compaction returns the session to idle"
    );

    let ok_events = harness.full_compaction().await?;
    assert!(ok_events.iter().any(|event| matches!(
        event,
        UiEvent::CompactionProgress {
            status: CompactionStatus::Ok
        }
    )));
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(
        compaction_starts(&events),
        vec![
            CompactionTrigger::ManualComplete,
            CompactionTrigger::ManualComplete
        ],
        "the session can run Full compaction again after a cancelled one"
    );
    assert_eq!(
        compaction_ends(&events),
        vec![CompactionStatus::Cancelled, CompactionStatus::Ok]
    );
    let summaries: Vec<BlockRange> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionSummary {
                block_range, text, ..
            } => {
                assert_eq!(text, "M2");
                Some(*block_range)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        summaries,
        vec![BlockRange::new(BlockId::new(0), BlockId::new(1))?]
    );

    let follow_up = harness.send_message("Continue", Vec::new()).await?;
    assert!(follow_up.iter().any(|event| matches!(
        event,
        UiEvent::EventAppended(harutal_core::events::EventEnvelope {
            event: SessionEvent::TurnEnd {
                reason: TurnEndReason::Complete,
                ..
            },
            ..
        })
    )));
    let bodies = harness.request_json()?;
    assert_eq!(
        bodies.len(),
        6,
        "three steps, cancelled summary, summary, follow-up"
    );
    assert!(
        !bodies[4]["input"]
            .to_string()
            .contains("<compacted-summary>"),
        "the cancelled compaction left no summary in the projection"
    );
    assert!(
        bodies[5]["input"]
            .to_string()
            .contains("<compacted-summary>")
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn threshold_complete_compaction_with_a_single_block_continues_the_turn() -> HarnessResult<()>
{
    // A 200k window with the default 128k output reserve gives E = 69,952, so `complete_ratio`
    // (0.80 * 200k = 160k) caps cleanly to E = 69,952; reporting 70,000 crosses it on step 1.
    let options = HarnessOptions {
        context_window: std::num::NonZeroU64::new(200_000).unwrap_or(std::num::NonZeroU64::MIN),
        ..HarnessOptions::default()
    };
    let environment = HarnessEnvironment::new(options).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a",
            "call_a",
            "fc_a",
            "return \"a\"",
            70_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_b",
            "call_b",
            "fc_b",
            "return \"b\"",
            70_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_summary", "S")),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_done", "Done.")),
    );

    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let events = harness.send_message("Work", Vec::new()).await?;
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
        "a threshold complete compaction with nothing eligible does not fail the turn"
    );
    assert!(
        events.iter().any(|event| match event {
            UiEvent::Warning(message) => message.contains("nothing eligible to summarize"),
            _ => false,
        }),
        "the user is told why nothing was compacted"
    );
    harness.assert_gap_free()?;
    let log = harness.events()?;
    assert_eq!(
        compaction_starts(&log),
        vec![CompactionTrigger::Threshold, CompactionTrigger::Threshold],
        "the first trigger found nothing eligible; the second had two blocks"
    );
    let ends = compaction_ends(&log);
    assert!(
        matches!(ends.first(), Some(CompactionStatus::Failed { .. })),
        "the audited no-op is a failed transaction: {ends:?}"
    );
    assert_eq!(ends.get(1), Some(&CompactionStatus::Ok));
    let summaries: Vec<BlockRange> = log
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionSummary {
                block_range, text, ..
            } => {
                assert_eq!(text, "S");
                Some(*block_range)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        summaries,
        vec![BlockRange::new(BlockId::new(0), BlockId::new(0))?],
        "only the earlier block is summarized"
    );
    let bodies = harness.request_json()?;
    assert_eq!(
        bodies.len(),
        4,
        "two tool steps, one summary request, the final text step"
    );
    assert!(
        bodies[3]["input"]
            .to_string()
            .contains("<compacted-summary>"),
        "the turn finishes on the compacted history"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stateful_tool_step_continuation_sends_function_call_output_delta() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(stateful_options()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_tool",
            "call_tool",
            "fc_tool",
            "return \"x\"",
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_final", "Done after tool.")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let events = harness.send_message("Run a tool", Vec::new()).await?;
    assert!(events.iter().any(|event| matches!(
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
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::RequestFailed { .. }))
    );
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::ResponseChainReset { .. }))
    );
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 2);
    assert!(bodies[0].get("previous_response_id").is_none());
    assert_eq!(bodies[1]["previous_response_id"], json!("resp_tool"));
    let input = bodies[1]["input"].as_array().ok_or("input array")?;
    assert_eq!(
        input.len(),
        1,
        "tool-step continuation sends only the function_call_output delta"
    );
    assert_eq!(input[0]["type"], json!("function_call_output"));
    assert_eq!(input[0]["call_id"], json!("call_tool"));
    let output = input[0]["output"]
        .as_str()
        .ok_or("function_call_output output")?;
    assert!(output.contains("[block 0]"));
    assert!(output.contains('x'));
    assert!(!bodies[1]["input"].to_string().contains("Run a tool"));
    assert_eq!(
        bodies
            .iter()
            .filter(|body| body.get("previous_response_id").is_some())
            .count(),
        1,
        "exactly one previous_response_id request"
    );
    let chains: Vec<ChainId> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::ResponseChain { chain_id, .. } => Some(*chain_id),
            _ => None,
        })
        .collect();
    assert_eq!(chains.len(), 2);
    assert_eq!(chains[0], chains[1], "continuation keeps the chain id");
    harness.close().await?;
    Ok(())
}

fn rate_limited_response() -> MockResponse {
    let mut response = MockResponse::json(
        429,
        json!({"error": {"message": "rate limited", "type": "rate_limit_error"}}),
    );
    response
        .headers
        .push(("retry-after".to_owned(), "0".to_owned()));
    response
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transient_retry_stays_live_only_and_logs_attempts_and_usage() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions {
        max_retries: 1,
        ..HarnessOptions::default()
    })
    .await?;
    environment
        .server()
        .push("/v1/responses", rate_limited_response());
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_ok", "Retried.")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let ui_events = harness.send_message("Retry me", Vec::new()).await?;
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
    let two = NonZeroU32::new(2).unwrap();
    let live_retries: Vec<(NonZeroU32, NonZeroU32, Duration, ProviderErrorKind)> = ui_events
        .iter()
        .filter_map(|event| match event {
            UiEvent::RetryScheduled {
                attempt,
                max_attempts,
                delay,
                error,
                ..
            } => Some((*attempt, *max_attempts, *delay, error.kind.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        live_retries,
        vec![(
            NonZeroU32::MIN,
            two,
            Duration::ZERO,
            ProviderErrorKind::RateLimit {
                retry_after: Some(Duration::ZERO),
            }
        )],
        "transient retry is reported live with attempt, delay, and error"
    );
    assert!(
        !ui_events.iter().any(|event| matches!(
            event,
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::RequestRetry { .. },
                ..
            })
        )),
        "transient retry is never appended as a durable event"
    );
    harness.assert_gap_free()?;
    let events = harness.events()?;
    let attempts: Vec<(NonZeroU32, NonZeroU32, String, String)> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::RequestAttempt {
                attempt,
                max_attempts,
                provider,
                model,
                api,
                reasoning,
                ..
            } => {
                assert_eq!(*api, ApiProtocol::Responses);
                assert!(reasoning.is_none());
                Some((
                    *attempt,
                    *max_attempts,
                    provider.as_ref().to_owned(),
                    model.as_ref().to_owned(),
                ))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        attempts,
        vec![
            (
                NonZeroU32::MIN,
                two,
                "mock".to_owned(),
                "mock-model".to_owned()
            ),
            (two, two, "mock".to_owned(), "mock-model".to_owned()),
        ]
    );
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::RequestRetry { .. })),
        "low-information transient retry warnings stay out of the events log"
    );
    let usage_attempts: Vec<NonZeroU32> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::Usage { attempt, .. } => Some(*attempt),
            _ => None,
        })
        .collect();
    assert_eq!(usage_attempts, vec![two]);
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::RequestFailed { .. }))
    );
    assert_eq!(harness.request_json()?.len(), 2);
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exhausted_transient_retry_reports_final_attempt_count() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions {
        max_retries: 1,
        ..HarnessOptions::default()
    })
    .await?;
    environment
        .server()
        .push("/v1/responses", rate_limited_response());
    environment
        .server()
        .push("/v1/responses", rate_limited_response());
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let events = harness.send_message("Retry me", Vec::new()).await?;
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::EventAppended(harutal_core::events::EventEnvelope {
            event: SessionEvent::TurnEnd {
                reason: TurnEndReason::Error,
                ..
            },
            ..
        })
    )));
    harness.assert_gap_free()?;
    let events = harness.events()?;
    let two = NonZeroU32::new(2).unwrap();
    let attempts: Vec<NonZeroU32> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::RequestAttempt { attempt, .. } => Some(*attempt),
            _ => None,
        })
        .collect();
    assert_eq!(attempts, vec![NonZeroU32::MIN, two]);
    let failures: Vec<(NonZeroU32, ProviderErrorKind)> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::RequestFailed {
                attempts, error, ..
            } => Some((*attempts, error.kind.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        failures,
        vec![(
            two,
            ProviderErrorKind::RateLimit {
                retry_after: Some(Duration::ZERO),
            }
        )]
    );
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::RequestRetry { .. })),
        "even exhausted retries do not append per-attempt retry warnings"
    );
    assert_eq!(harness.request_json()?.len(), 2);
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enforcement_cancel_after_block_completion_logs_no_violation() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_0",
            "call_0",
            "fc_0",
            "return \"a\"",
            600_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_1",
            "call_1",
            "fc_1",
            "await tools.shell.exec(command=\"echo cancel\")\nreturn 1",
            1000,
        )),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let first = harness.send_message("Keep working", Vec::new()).await?;
    assert!(first.iter().any(|event| matches!(
        event,
        UiEvent::StatusChanged(SessionStatus::AwaitingApproval)
    )));
    harness.stop().await?;
    let events = wait_for_turn_end(&harness).await?;
    harness.assert_gap_free()?;
    let reminders: Vec<ReminderTier> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionReminder { tier, .. } => Some(*tier),
            _ => None,
        })
        .collect();
    assert_eq!(reminders, vec![ReminderTier::Enforced]);
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::CompactionViolation { .. }))
    );
    assert!(compaction_starts(&events).is_empty());
    assert!(compaction_ends(&events).is_empty());
    assert_eq!(
        events
            .iter()
            .filter(|env| matches!(env.event, SessionEvent::BlockCompleted { .. }))
            .count(),
        2
    );
    assert!(events.iter().any(|env| matches!(
        &env.event,
        SessionEvent::TurnEnd {
            reason: TurnEndReason::Cancelled,
            ..
        }
    )));
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stateful_final_text_step_delivers_due_tier_on_next_turn() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(stateful_options()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_0",
            "call_0",
            "fc_0",
            "return \"a\"",
            400_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse_with_usage("resp_1", "First done.", 600_000)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_2", "Second done.")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("Start", Vec::new()).await?;
    harness.send_message("Continue", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    let reminders: Vec<ReminderTier> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionReminder { tier, .. } => Some(*tier),
            _ => None,
        })
        .collect();
    assert_eq!(reminders, vec![ReminderTier::Soft, ReminderTier::Enforced]);
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::CompactionViolation { .. }))
    );
    assert!(compaction_starts(&events).is_empty());
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 3);
    assert!(bodies[1].to_string().contains("Context usage is"));
    assert!(
        bodies[2]
            .to_string()
            .contains("Compaction enforcement is active")
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stateful_new_chain_request_delivers_due_reminder() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(stateful_options()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_0",
            "call_0",
            "fc_0",
            "return \"a\"",
            400_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse_with_usage("resp_1", "Done.", 400_000)),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_2", "After reset.")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("Start", Vec::new()).await?;
    let mut updated = harness.environment().config.clone();
    updated.agent.system_prompt = "Updated prompt.".to_owned();
    updated.validate()?;
    let update_events = harness.update_settings(updated).await?;
    assert!(update_events.iter().any(
        |event| matches!(event, UiEvent::Warning(message) if message.contains("Settings updated"))
    ));
    harness.send_message("Continue", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    let resets: Vec<ChainResetReason> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::ResponseChainReset { reason, .. } => Some(*reason),
            _ => None,
        })
        .collect();
    assert_eq!(resets, vec![ChainResetReason::SystemPromptChange]);
    let reminders: Vec<ReminderTier> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionReminder { tier, .. } => Some(*tier),
            _ => None,
        })
        .collect();
    assert_eq!(reminders, vec![ReminderTier::Soft, ReminderTier::Soft]);
    assert!(events.iter().any(|env| matches!(
        &env.event,
        SessionEvent::Diagnostic(SessionDiagnostic::Warning(DiagnosticWarning::RuntimeNotice { message }))
        if message.contains("Settings updated")
    )));
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 3);
    assert!(bodies[2].get("previous_response_id").is_none());
    assert!(bodies[2].to_string().contains("Context usage is"));
    assert!(
        bodies[2]
            .to_string()
            .contains("You may compact closed work")
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn policy_and_prompt_warnings_are_logged_as_diagnostics() -> HarnessResult<()> {
    let options = HarnessOptions {
        context_window: NonZeroU64::new(500_000).unwrap(),
        ..HarnessOptions::default()
    };
    let environment = HarnessEnvironment::new(options).await?;
    std::fs::write(
        environment.workspace.join("AGENTS.md"),
        [0xff_u8, 0xfe, 0xfd],
    )?;
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let events = harness.events()?;
    assert!(events.iter().any(|env| matches!(
        &env.event,
        SessionEvent::Diagnostic(SessionDiagnostic::Warning(
            DiagnosticWarning::ContextWindowBelowBaseline {
                context_window: 500_000,
                ..
            }
        ))
    )));
    assert!(events.iter().any(|env| matches!(
        &env.event,
        SessionEvent::Diagnostic(SessionDiagnostic::Warning(
            DiagnosticWarning::AgentsMdInvalidUtf8 { .. }
        ))
    )));
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_item_drops_are_diagnosed_once_and_update_settings_warns() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_one", "First.")),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_two", "Second.")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("One", Vec::new()).await?;
    let mut updated = harness.environment().config.clone();
    updated.agent.system_prompt = "Changed prompt.".to_owned();
    updated.validate()?;
    let update_events = harness.update_settings(updated).await?;
    assert!(update_events.iter().any(|event| matches!(
        event,
        UiEvent::Warning(message) if message.contains("Settings updated")
    )));
    let second_events = harness.send_message("Two", Vec::new()).await?;
    assert!(second_events.iter().any(|event| matches!(
        event,
        UiEvent::Warning(message) if message.contains("provider replay item")
    )));
    harness.assert_gap_free()?;
    let events = harness.events()?;
    let drops: Vec<(usize, String)> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::ProviderItemsDropped { count, reason, .. },
            )) => Some((*count, reason.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(drops, vec![(1, "origin_mismatch".to_owned())]);
    let details: Vec<_> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::ProviderItemsDropped { details, .. },
            )) => Some(details),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(
        details.len(),
        1,
        "one detail record per dropped assistant message"
    );
    assert_eq!(details[0].block_id, Some(BlockId(0)));
    assert_eq!(details[0].count, 1);
    assert_eq!(details[0].kinds.values().sum::<usize>(), 1);
    assert!(events.iter().any(|env| matches!(
        &env.event,
        SessionEvent::Diagnostic(SessionDiagnostic::Warning(DiagnosticWarning::RuntimeNotice { message }))
        if message.contains("Settings updated")
    )));
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_item_drops_aggregate_and_do_not_repeat_after_reopen() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    for (index, text) in [
        "First answer.",
        "Second answer.",
        "Third answer.",
        "Fourth answer.",
    ]
    .into_iter()
    .enumerate()
    {
        environment.server().push(
            "/v1/responses",
            MockResponse::sse(&final_text_sse(&format!("resp_agg_{index}"), text)),
        );
    }
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("One", Vec::new()).await?;
    harness.send_message("Two", Vec::new()).await?;
    let mut updated = harness.environment().config.clone();
    updated.agent.system_prompt = "Changed prompt for aggregation.".to_owned();
    updated.validate()?;
    harness.update_settings(updated).await?;
    harness.send_message("Three", Vec::new()).await?;
    let events = harness.events()?;
    let drops: Vec<(usize, String)> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::ProviderItemsDropped { count, reason, .. },
            )) => Some((*count, reason.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        drops,
        vec![(2, "origin_mismatch".to_owned())],
        "two prior assistant messages must be summarized in one warning"
    );
    harness.reopen().await?;
    harness.send_message("Four", Vec::new()).await?;
    let events = harness.events()?;
    let drops = events
        .iter()
        .filter(|env| {
            matches!(
                &env.event,
                SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                    DiagnosticWarning::ProviderItemsDropped { .. }
                ))
            )
        })
        .count();
    assert_eq!(
        drops, 1,
        "reopening must not repeat already diagnosed drops"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warning_storm_watchdog_stops_turn_and_suppresses_log_clutter() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let mut response = MockResponse::sse(&final_text_sse("resp_storm", "never finishes"));
    response.chunk_delay = Duration::from_millis(500);
    environment.server().push("/v1/responses", response);
    let mut actor = SessionActor::new(environment.actor_config())?;
    let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
    let (settings_tx, settings_rx) = tokio::sync::mpsc::unbounded_channel();
    let settings_rx = std::sync::Arc::new(std::sync::Mutex::new(settings_rx));
    let task = tokio::spawn(async move {
        actor
            .handle_with_events(
                SessionCommand::SendMessage {
                    text: "warning storm".to_owned(),
                    images: Vec::new(),
                },
                events_tx,
                Some(settings_rx),
            )
            .await
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let event = tokio::time::timeout(Duration::from_secs(2), events_rx.recv())
            .await
            .map_err(|error| AgentError::InvalidState(format!("stream event timeout: {error}")))?
            .ok_or_else(|| AgentError::InvalidState("event channel closed".to_owned()))?;
        if matches!(event, UiEvent::StreamDelta { .. }) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for stream"
        );
    }
    for index in 0..9 {
        let mut updated: ConfigV1 = environment.actor_config().config;
        updated.agent.system_prompt = format!("storm prompt {index}");
        updated.validate()?;
        settings_tx.send(updated).unwrap();
    }
    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .map_err(|error| AgentError::InvalidState(format!("watchdog turn timeout: {error}")))?
        .map_err(|error| AgentError::InvalidState(format!("watchdog task failed: {error}")))?;
    assert!(result.is_ok(), "watchdog turn failed: {result:?}");
    let events = harutal_store::jsonl::JsonlLog::for_session(&environment.session_dir)
        .read_valid_prefix()?
        .events;
    let warnings: Vec<&DiagnosticWarning> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(warning)) => Some(warning),
            _ => None,
        })
        .collect();
    assert!(
        warnings.iter().any(|warning| matches!(
            warning,
            DiagnosticWarning::RuntimeNotice { message } if message.contains("Warning storm")
        )),
        "storm summary must be recorded: {warnings:?}"
    );
    let settings_warnings = warnings
        .iter()
        .filter(|warning| {
            matches!(
                warning,
                DiagnosticWarning::RuntimeNotice { message }
                    if message == "Settings updated; changes apply to the next request."
            )
        })
        .count();
    assert_eq!(settings_warnings, 8, "only the budgeted warnings are kept");
    assert!(
        events.iter().any(|env| matches!(
            &env.event,
            SessionEvent::TurnEnd {
                reason: TurnEndReason::Error,
                ..
            }
        )),
        "watchdog stop must end the turn as an error"
    );
    environment.runtime.close().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_compaction_reaps_finished_active_task_before_check() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_0",
            "call_0",
            "fc_0",
            "return \"a\"",
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_1",
            "call_1",
            "fc_1",
            "await tools.shell.exec(command=\"echo x\")\nreturn 1",
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_summary", "S")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let first = harness.send_message("Run two steps", Vec::new()).await?;
    assert!(first.iter().any(|event| matches!(
        event,
        UiEvent::StatusChanged(SessionStatus::AwaitingApproval)
    )));
    harness.stop().await?;
    let _events = wait_for_turn_end(&harness).await?;
    let full_events = harness.full_compaction().await?;
    assert!(full_events.iter().any(|event| matches!(
        event,
        UiEvent::CompactionProgress {
            status: CompactionStatus::Ok
        }
    )));
    harness.assert_gap_free()?;
    let events = harness.events()?;
    assert_eq!(
        compaction_starts(&events),
        vec![CompactionTrigger::ManualComplete]
    );
    assert_eq!(compaction_ends(&events), vec![CompactionStatus::Ok]);
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_settings_rebuilds_blob_store_limits() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let mut updated = harness.environment().config.clone();
    updated.limits.max_image_bytes = 10;
    updated.validate()?;
    harness.update_settings(updated).await?;
    let error = harness
        .send_message(
            "With image",
            vec![UserImageAttachment {
                name: Some("x.png".to_owned()),
                bytes: vec![0u8; 20],
            }],
        )
        .await;
    assert!(matches!(
        error,
        Err(AgentError::Image(ImageError::TooLarge {
            bytes: 20,
            max_bytes: 10,
        }))
    ));
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_settings_mid_turn_keeps_log_gap_free() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_wait",
            "call_wait",
            "fc_wait",
            "await tools.shell.exec(command=\"echo wait\")\nreturn 1",
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_done", "Done.")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let first = harness.send_message("Run a command", Vec::new()).await?;
    assert!(first.iter().any(|event| matches!(
        event,
        UiEvent::StatusChanged(SessionStatus::AwaitingApproval)
    )));
    let approval_id = first
        .iter()
        .find_map(|event| match event {
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::ApprovalRequested { approval_id, .. },
                ..
            }) => Some(*approval_id),
            _ => None,
        })
        .ok_or("approval request present")?;
    let mut updated = harness.environment().config.clone();
    updated.agent.system_prompt = "Updated while waiting.".to_owned();
    updated.validate()?;
    let update_events = harness.update_settings(updated).await?;
    assert!(
        update_events
            .iter()
            .any(|event| matches!(event, UiEvent::Warning(_)))
    );
    let resumed = harness
        .decide_approval(approval_id, ApprovalDecision::Once)
        .await?;
    assert!(resumed.iter().any(|event| matches!(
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
async fn agents_change_before_first_block_refreshes_before_next_request() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    std::fs::write(
        environment.workspace.join("AGENTS.md"),
        "v1 instruction sentinel",
    )?;
    environment.server().push(
        "/v1/responses",
        MockResponse::json(
            500,
            json!({"error": {"message": "boom", "type": "server_error"}}),
        ),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_after_refresh", "Done.")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let first = harness.send_message("First", Vec::new()).await?;
    assert!(first.iter().any(|event| matches!(
        event,
        UiEvent::EventAppended(harutal_core::events::EventEnvelope {
            event: SessionEvent::TurnEnd {
                reason: TurnEndReason::Error,
                ..
            },
            ..
        })
    )));
    assert!(
        !harness
            .events()?
            .iter()
            .any(|env| matches!(env.event, SessionEvent::BlockCompleted { .. }))
    );
    std::fs::write(
        harness.environment().workspace.join("AGENTS.md"),
        "v2 instruction sentinel",
    )?;
    let second = harness.send_message("Second", Vec::new()).await?;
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
    harness.assert_gap_free()?;
    let events = harness.events()?;
    let snapshots: Vec<(usize, String)> = events
        .iter()
        .enumerate()
        .filter_map(|(index, env)| match &env.event {
            SessionEvent::InstructionsSnapshot { text, .. } => Some((index, text.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(snapshots.len(), 2);
    assert_eq!(snapshots[0].1.trim(), "v1 instruction sentinel");
    assert_eq!(snapshots[1].1.trim(), "v2 instruction sentinel");
    let headers: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(index, env)| match &env.event {
            SessionEvent::RequestHeader { .. } => Some(index),
            _ => None,
        })
        .collect();
    assert_eq!(headers.len(), 2);
    assert!(snapshots[1].0 > headers[0] && snapshots[1].0 < headers[1]);
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 2);
    assert!(bodies[0].to_string().contains("v1 instruction sentinel"));
    assert!(bodies[1].to_string().contains("v2 instruction sentinel"));
    assert!(!bodies[1].to_string().contains("v1 instruction sentinel"));
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_refresh_before_first_block_after_update_settings_uses_old_pin() -> HarnessResult<()>
{
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    std::fs::write(environment.workspace.join("AGENTS.md"), "v1 pin sentinel")?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_v2", "Done.")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    std::fs::write(
        harness.environment().workspace.join("AGENTS.md"),
        "v2 pin sentinel",
    )?;
    let mut updated = harness.environment().config.clone();
    updated.agent.system_prompt = "Updated prompt.".to_owned();
    updated.validate()?;
    harness.update_settings(updated).await?;
    let events = harness.send_message("Run", Vec::new()).await?;
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::EventAppended(harutal_core::events::EventEnvelope {
            event: SessionEvent::TurnEnd {
                reason: TurnEndReason::Complete,
                ..
            },
            ..
        })
    )));
    let log = harness.events()?;
    let snapshots: Vec<String> = log
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::InstructionsSnapshot { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        snapshots
            .iter()
            .map(|text| text.trim().to_owned())
            .collect::<Vec<_>>(),
        vec!["v1 pin sentinel".to_owned(), "v2 pin sentinel".to_owned()]
    );
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 1);
    assert!(bodies[0].to_string().contains("v2 pin sentinel"));
    assert!(!bodies[0].to_string().contains("v1 pin sentinel"));
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_reminder_between_violations_still_triggers_complete() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(stateful_options()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_0",
            "call_0",
            "fc_0",
            "return \"a\"",
            600_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_1",
            "call_1",
            "fc_1",
            "return \"b\"",
            600_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::json(
            400,
            json!({"error": {"message": "invalid value", "param": "previous_response_id"}}),
        ),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_2",
            "call_2",
            "fc_2",
            "return \"c\"",
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_summary", "S")),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_final", "Done.")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let events = harness.send_message("Keep working", Vec::new()).await?;
    assert!(events.iter().any(|event| matches!(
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
    assert_eq!(
        events
            .iter()
            .filter(|env| matches!(env.event, SessionEvent::CompactionViolation { .. }))
            .count(),
        2
    );
    let reminders: Vec<ReminderTier> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionReminder { tier, .. } => Some(*tier),
            _ => None,
        })
        .collect();
    assert_eq!(
        reminders,
        vec![ReminderTier::Enforced, ReminderTier::Enforced]
    );
    assert_eq!(
        compaction_starts(&events),
        vec![CompactionTrigger::Threshold]
    );
    assert_eq!(compaction_ends(&events), vec![CompactionStatus::Ok]);
    assert_eq!(
        events
            .iter()
            .filter(|env| matches!(env.event, SessionEvent::RequestFailed { .. }))
            .count(),
        1
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_step_with_committed_compaction_resets_enforcement() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_0",
            "call_0",
            "fc_0",
            "return \"a\"",
            600_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_1",
            "call_1",
            "fc_1",
            "res = await tools.context.compact(ranges=[{\"from\": \"b0\", \"to\": \"b0\", \"remove_block\": True, \"summary\": \"S\"}])\nreturn res[\"chars_freed\"]",
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_2",
            "call_2",
            "fc_2",
            "await tools.shell.exec(command=\"echo wait\")\nreturn \"waited\"",
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_3",
            "call_3",
            "fc_3",
            "return \"b\"",
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_done", "Done.")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let first = harness.send_message("Keep working", Vec::new()).await?;
    assert!(first.iter().any(|event| matches!(
        event,
        UiEvent::StatusChanged(SessionStatus::AwaitingApproval)
    )));
    harness.stop().await?;
    let _events = wait_for_turn_end(&harness).await?;
    let next = harness.send_message("Continue", Vec::new()).await?;
    assert!(next.iter().any(|event| matches!(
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
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::CompactionViolation { .. }))
    );
    assert_eq!(compaction_ends(&events), vec![CompactionStatus::Ok]);
    let turn_ends: Vec<TurnEndReason> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::TurnEnd { reason, .. } => Some(*reason),
            _ => None,
        })
        .collect();
    assert_eq!(
        turn_ends,
        vec![TurnEndReason::Cancelled, TurnEndReason::Complete]
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_aware_handle_streams_deltas_before_turn_completion() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let mut response = MockResponse::sse(&final_text_sse("resp_live", "Live incremental text"));
    response.chunk_delay = Duration::from_millis(100);
    environment.server().push("/v1/responses", response);
    let mut actor = SessionActor::new(environment.actor_config())?;
    let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        actor
            .handle_with_events(
                SessionCommand::SendMessage {
                    text: "stream live".to_owned(),
                    images: Vec::new(),
                },
                events_tx,
                None,
            )
            .await
    });
    let mut saw_delta = false;
    while !saw_delta {
        let event = tokio::time::timeout(Duration::from_secs(2), events_rx.recv())
            .await
            .map_err(|error| {
                AgentError::InvalidState(format!("timed out waiting for a live delta: {error}"))
            })?
            .ok_or_else(|| {
                AgentError::InvalidState("live event channel closed early".to_owned())
            })?;
        saw_delta = matches!(event, UiEvent::StreamDelta { .. });
    }
    assert!(
        !task.is_finished(),
        "delta arrived only after the command completed"
    );
    let result = task
        .await
        .map_err(|error| AgentError::InvalidState(format!("live actor task failed: {error}")))?;
    assert!(result.is_ok(), "live turn failed: {result:?}");
    environment.runtime.close().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_channel_applies_during_active_turn() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let mut response = MockResponse::sse(&final_text_sse("resp_settings_live", "settings live"));
    response.chunk_delay = Duration::from_millis(100);
    environment.server().push("/v1/responses", response);
    let mut actor = SessionActor::new(environment.actor_config())?;
    let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
    let (settings_tx, settings_rx) = tokio::sync::mpsc::unbounded_channel();
    let settings_rx = std::sync::Arc::new(std::sync::Mutex::new(settings_rx));
    let task = tokio::spawn(async move {
        actor
            .handle_with_events(
                SessionCommand::SendMessage {
                    text: "change settings mid-turn".to_owned(),
                    images: Vec::new(),
                },
                events_tx,
                Some(settings_rx),
            )
            .await
    });
    let mut updated: ConfigV1 = environment.actor_config().config;
    updated.agent.system_prompt = "updated during the active turn".to_owned();
    let mut sent_update = false;
    let mut saw_warning = false;
    while !saw_warning {
        let event = tokio::time::timeout(Duration::from_secs(2), events_rx.recv())
            .await
            .map_err(|error| AgentError::InvalidState(format!("settings event timeout: {error}")))?
            .ok_or_else(|| AgentError::InvalidState("settings event channel closed".to_owned()))?;
        if matches!(event, UiEvent::StreamDelta { .. }) && !sent_update {
            settings_tx.send(updated.clone()).unwrap();
            sent_update = true;
        }
        saw_warning =
            matches!(event, UiEvent::Warning(message) if message.contains("Settings updated"));
    }
    assert!(
        !task.is_finished(),
        "settings warning arrived after the turn completed"
    );
    let result = task.await.map_err(|error| {
        AgentError::InvalidState(format!("settings actor task failed: {error}"))
    })?;
    assert!(result.is_ok(), "settings-aware turn failed: {result:?}");
    let events = harutal_store::jsonl::JsonlLog::for_session(&environment.session_dir)
        .read_valid_prefix()?
        .events;
    assert!(events.iter().any(|envelope| matches!(
        envelope.event,
        SessionEvent::Diagnostic(SessionDiagnostic::Warning(
            DiagnosticWarning::RuntimeNotice { .. }
        ))
    )));
    environment.runtime.close().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_channel_applies_before_next_turn_first_request() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_idle_one", "first turn")),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_idle_two", "second turn")),
    );
    let mut actor = SessionActor::new(environment.actor_config())?;
    let (events_tx, _events_rx) = tokio::sync::mpsc::unbounded_channel();
    let (settings_tx, settings_rx) = tokio::sync::mpsc::unbounded_channel();
    let settings_rx = std::sync::Arc::new(std::sync::Mutex::new(settings_rx));
    actor
        .handle_with_events(
            SessionCommand::SendMessage {
                text: "first turn".to_owned(),
                images: Vec::new(),
            },
            events_tx.clone(),
            Some(std::sync::Arc::clone(&settings_rx)),
        )
        .await?;
    let mut updated: ConfigV1 = environment.actor_config().config;
    updated.agent.system_prompt = "IDLE_SETTINGS_MARKER".to_owned();
    settings_tx.send(updated).unwrap();
    actor
        .handle_with_events(
            SessionCommand::SendMessage {
                text: "second turn".to_owned(),
                images: Vec::new(),
            },
            events_tx,
            Some(std::sync::Arc::clone(&settings_rx)),
        )
        .await?;
    let requests = environment.server().captured_requests();
    assert_eq!(requests.len(), 2);
    let first = String::from_utf8_lossy(&requests[0].body);
    let second = String::from_utf8_lossy(&requests[1].body);
    assert!(!first.contains("IDLE_SETTINGS_MARKER"));
    assert!(second.contains("IDLE_SETTINGS_MARKER"));
    let events = harutal_store::jsonl::JsonlLog::for_session(&environment.session_dir)
        .read_valid_prefix()?
        .events;
    let notice = events.iter().position(|envelope| {
        matches!(
            envelope.event,
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::RuntimeNotice { .. }
            ))
        )
    });
    let second_turn_start = events
        .iter()
        .enumerate()
        .filter(|(_, envelope)| matches!(envelope.event, SessionEvent::TurnStart { .. }))
        .nth(1)
        .map(|(index, _)| index);
    assert!(notice.is_some(), "settings notice missing");
    assert!(second_turn_start.is_some(), "second turn start missing");
    assert!(
        notice.unwrap() < second_turn_start.unwrap(),
        "settings notice must precede the next turn's first request"
    );
    actor.close().await?;
    environment.runtime.close().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_aware_handle_forwards_awaiting_approval_status() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_approval_live",
            "call_approval_live",
            "fc_approval_live",
            "return await tools.shell.exec(command=\"sleep 1\")",
            1000,
        )),
    );
    let mut actor = SessionActor::new(environment.actor_config())?;
    let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        let result = actor
            .handle_with_events(
                SessionCommand::SendMessage {
                    text: "wait for approval".to_owned(),
                    images: Vec::new(),
                },
                events_tx,
                None,
            )
            .await;
        (actor, result)
    });
    let mut saw_prompt = false;
    let mut saw_status = false;
    while !(saw_prompt && saw_status) {
        let event = tokio::time::timeout(Duration::from_secs(2), events_rx.recv())
            .await
            .map_err(|error| AgentError::InvalidState(format!("approval event timeout: {error}")))?
            .ok_or_else(|| AgentError::InvalidState("approval event channel closed".to_owned()))?;
        saw_prompt |= matches!(event, UiEvent::ApprovalRequired { .. });
        saw_status |= matches!(
            event,
            UiEvent::StatusChanged(SessionStatus::AwaitingApproval)
        );
    }
    let (mut actor, result) = task.await.map_err(|error| {
        AgentError::InvalidState(format!("approval actor task failed: {error}"))
    })?;
    assert!(result.is_ok(), "approval turn failed: {result:?}");
    let _settled = actor.handle(SessionCommand::Stop).await?;
    actor.close().await?;
    environment.runtime.close().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_switch_is_logged_only_when_a_request_uses_the_new_model() -> HarnessResult<()> {
    let mut environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let provider = environment.config.agent.provider.clone();
    let original_model = environment
        .config
        .agent
        .model
        .clone()
        .ok_or("missing mock model")?;
    let alternate_model = ModelId::try_new("mock-model-alt".to_owned())?;
    let alternate_model_config = environment
        .config
        .providers
        .get(&provider)
        .ok_or("missing mock provider")?
        .models
        .get(&original_model)
        .cloned()
        .ok_or("missing mock model")?;
    environment
        .config
        .providers
        .get_mut(&provider)
        .ok_or("missing mock provider")?
        .models
        .insert(alternate_model.clone(), alternate_model_config);
    environment.config.validate()?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_switch_one", "First.")),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::json(
            404,
            json!({"error": {"message": "Model not found.", "code": "model_not_found"}}),
        ),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_switch_three", "Third.")),
    );

    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);

    harness.send_message("one", Vec::new()).await?;
    assert!(
        model_switches(&harness.events()?).is_empty(),
        "the first request has no previous model to switch from"
    );

    let mut alternate = harness.environment().config.clone();
    alternate.agent.model = Some(alternate_model.clone());
    alternate.validate()?;
    let original = harness.environment().config.clone();

    harness.update_settings(alternate.clone()).await?;
    harness.update_settings(original.clone()).await?;
    harness.update_settings(alternate.clone()).await?;
    assert!(
        model_switches(&harness.events()?).is_empty(),
        "switching settings back and forth without a request must not record a switch"
    );

    harness.send_message("two", Vec::new()).await?;
    let events = harness.events()?;
    assert_eq!(
        model_switches(&events),
        vec![(
            provider.clone(),
            original_model.clone(),
            provider.clone(),
            alternate_model.clone(),
        )]
    );
    let (switch_position, switch_seq, switch_request_id) = events
        .iter()
        .enumerate()
        .find_map(|(index, env)| match &env.event {
            SessionEvent::ModelSwitch { request_id, .. } => Some((index, env.seq, *request_id)),
            _ => None,
        })
        .ok_or("missing model/switch event")?;
    let header_position = events
        .iter()
        .position(|env| {
            matches!(
                &env.event,
                SessionEvent::RequestHeader { request_id, .. } if *request_id == switch_request_id
            )
        })
        .ok_or("missing request/header for switched request")?;
    assert_eq!(
        switch_position + 1,
        header_position,
        "model/switch must immediately precede the request/header it describes"
    );
    assert!(
        events.iter().any(|env| {
            env.seq > switch_seq
                && matches!(
                    &env.event,
                    SessionEvent::RequestFailed { request_id, .. }
                        if *request_id == switch_request_id
                )
        }),
        "a switched request that fails still records the switch"
    );

    harness.update_settings(original.clone()).await?;
    harness.send_message("three", Vec::new()).await?;
    let events = harness.events()?;
    assert_eq!(
        model_switches(&events),
        vec![
            (
                provider.clone(),
                original_model.clone(),
                provider.clone(),
                alternate_model.clone(),
            ),
            (
                provider.clone(),
                alternate_model.clone(),
                provider.clone(),
                original_model.clone(),
            ),
        ]
    );
    harness.assert_gap_free()?;
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stateful_continuation_missing_model_404_recovers_once_with_full_history()
-> HarnessResult<()> {
    let environment = HarnessEnvironment::new(stateful_options()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_tool",
            "call_missing_model",
            "fc_missing_model",
            "value = 1\nvalue",
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::json(
            404,
            json!({"error": {"message": "Model not found.", "code": "model_not_found"}}),
        ),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_recovered", "Recovered.")),
    );

    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let events = harness.send_message("run tool", Vec::new()).await?;
    assert!(events.iter().any(|event| matches!(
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
    let resets: Vec<ChainResetReason> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::ResponseChainReset { reason, .. } => Some(*reason),
            _ => None,
        })
        .collect();
    assert_eq!(resets, vec![ChainResetReason::ExpiryRecovery]);
    let failures: Vec<ProviderErrorKind> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::RequestFailed { error, .. } => Some(error.kind.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        failures,
        vec![ProviderErrorKind::ExpiredPreviousResponseId],
        "a missing-model 404 on a continuation is treated as a stale previous_response_id"
    );
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 3);
    assert_eq!(bodies[1]["previous_response_id"], json!("resp_tool"));
    assert!(bodies[2].get("previous_response_id").is_none());
    assert_eq!(bodies[2]["store"], json!(true));
    assert!(bodies[2]["input"].to_string().contains("run tool"));
    harness.close().await?;
    Ok(())
}
