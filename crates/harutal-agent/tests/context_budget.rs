//! Finding 08 fixtures: effective input budgets, zero-budget warnings, missing usage, and
//! live setting correction without restart.

#[expect(
    dead_code,
    reason = "shared Wave 0 harness exposes helpers used by later behavioral suites"
)]
mod common;

use std::num::NonZeroU64;

use common::{HarnessEnvironment, HarnessOptions, HarnessResult};
use harutal_agent::SessionActor;
use harutal_agent::SessionCommandHandler as _;
use harutal_agent::protocol::SessionCommand;
use harutal_config::schema::ResponseState;
use harutal_core::error::{DiagnosticWarning, SessionDiagnostic};
use harutal_core::events::{EventEnvelope, SessionEvent, TurnEndReason};
use harutal_core::ids::ApiProtocol;
use harutal_llm::test_support::MockResponse;
use serde_json::{Value, json};

fn sse_frame(event: &str, data: &Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

fn final_text_sse(response_id: &str, text: &str, usage: Option<(u64, u64)>) -> String {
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
    let mut response = json!({
        "id": response_id,
        "status": "completed",
    });
    if let Some((input, output)) = usage {
        response["usage"] = json!({
            "input_tokens": input,
            "output_tokens": output,
            "total_tokens": input + output,
        });
    }
    sse.push_str(&sse_frame(
        "response.completed",
        &json!({
            "type": "response.completed",
            "response": response,
        }),
    ));
    sse
}

fn options(context_window: u64) -> HarnessOptions {
    HarnessOptions {
        protocol: ApiProtocol::Responses,
        response_state: ResponseState::Stateless,
        strict: true,
        max_retries: 0,
        image_input: true,
        context_window: NonZeroU64::new(context_window).unwrap_or(NonZeroU64::MIN),
    }
}

fn read_events(environment: &HarnessEnvironment) -> HarnessResult<Vec<EventEnvelope>> {
    Ok(
        harutal_store::jsonl::JsonlLog::for_session(&environment.session_dir)
            .read_valid_prefix()?
            .events,
    )
}

fn output_limit_warnings(events: &[EventEnvelope]) -> Vec<u64> {
    events
        .iter()
        .filter_map(|envelope| match &envelope.event {
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::OutputLimitExceedsBudget { .. },
            )) => Some(envelope.seq.0),
            _ => None,
        })
        .collect()
}

fn request_header_seqs(events: &[EventEnvelope]) -> Vec<u64> {
    events
        .iter()
        .filter_map(|envelope| match &envelope.event {
            SessionEvent::RequestHeader { .. } => Some(envelope.seq.0),
            _ => None,
        })
        .collect()
}

fn request_bodies(environment: &HarnessEnvironment) -> HarnessResult<Vec<Value>> {
    Ok(environment
        .server()
        .captured_requests()
        .iter()
        .map(harutal_llm::test_support::CapturedRequest::json)
        .collect::<Result<_, _>>()?)
}

#[tokio::test]
async fn zero_budget_warns_before_network_work_and_correction_applies_without_restart()
-> HarnessResult<()> {
    let mut environment = HarnessEnvironment::new(options(32_768)).await?;
    environment.config.agent.output_limit_tokens = NonZeroU64::new(8_192).unwrap();
    environment.config.validate()?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_1", "First.", Some((20, 5)))),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_2", "Second.", Some((20, 5)))),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_3", "Third.", Some((20, 5)))),
    );

    // Healthy budget first: E = 32,768 - 8,192 - 2,048 = 22,528.
    let mut actor = SessionActor::new(environment.actor_config())?;
    actor
        .handle(SessionCommand::SendMessage {
            text: "first".to_owned(),
            images: Vec::new(),
        })
        .await?;
    let events = read_events(&environment)?;
    assert!(
        output_limit_warnings(&events).is_empty(),
        "healthy budget must not emit a zero-budget warning"
    );
    actor.close().await?;

    // Reopen the existing session with the deliberate zero-budget setting (E = 0).
    environment.config.agent.output_limit_tokens = NonZeroU64::new(128_000).unwrap();
    environment.config.validate()?;
    let mut actor = SessionActor::new(environment.actor_config())?;
    actor
        .handle(SessionCommand::SendMessage {
            text: "second".to_owned(),
            images: Vec::new(),
        })
        .await?;
    let events = read_events(&environment)?;
    let warnings = output_limit_warnings(&events);
    assert_eq!(
        warnings.len(),
        1,
        "zero budget must warn once before network work"
    );
    let headers = request_header_seqs(&events);
    assert_eq!(headers.len(), 2, "one request per turn");
    assert!(
        warnings[0] < headers[1],
        "zero-budget warning {} must precede the second request header {}",
        warnings[0],
        headers[1]
    );
    assert!(
        !events.iter().any(|envelope| matches!(
            envelope.event,
            SessionEvent::CompactionStart { .. } | SessionEvent::CompactionEnd { .. }
        )),
        "a deliberate zero-budget setting must not loop compaction"
    );
    let bodies = request_bodies(&environment)?;
    assert_eq!(bodies[0]["max_output_tokens"], json!(8_192));
    assert_eq!(
        bodies[1]["max_output_tokens"],
        json!(128_000),
        "deliberate settings are preserved; requests are not clamped or blocked automatically"
    );

    // Correcting the reserve applies to the next request without restarting the session.
    let mut corrected = environment.config.clone();
    corrected.agent.output_limit_tokens = NonZeroU64::new(8_192).unwrap();
    let update_events = actor
        .handle(SessionCommand::UpdateSettings(Box::new(corrected)))
        .await?;
    assert!(
        update_events.iter().all(|event| match event {
            harutal_agent::protocol::UiEvent::Warning(text) => {
                !text.contains("no effective input budget")
            }
            _ => true,
        }),
        "corrected settings must not warn about zero input"
    );
    actor
        .handle(SessionCommand::SendMessage {
            text: "third".to_owned(),
            images: Vec::new(),
        })
        .await?;
    let events = read_events(&environment)?;
    assert_eq!(
        output_limit_warnings(&events).len(),
        1,
        "correction must not append another zero-budget warning"
    );
    assert_eq!(
        request_header_seqs(&events).len(),
        3,
        "no retry loop after correcting the setting"
    );
    let bodies = request_bodies(&environment)?;
    assert_eq!(bodies[2]["max_output_tokens"], json!(8_192));
    let last_turn_end = events
        .iter()
        .rev()
        .find_map(|envelope| match &envelope.event {
            SessionEvent::TurnEnd { reason, .. } => Some(*reason),
            _ => None,
        });
    assert_eq!(last_turn_end, Some(TurnEndReason::Complete));

    actor.close().await?;
    environment.runtime.close().await;
    Ok(())
}

#[tokio::test]
async fn missing_usage_does_not_invent_tokens_or_trigger_compaction() -> HarnessResult<()> {
    let mut environment = HarnessEnvironment::new(options(32_768)).await?;
    environment.config.agent.output_limit_tokens = NonZeroU64::new(8_192).unwrap();
    environment.config.validate()?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_1", "No usage.", None)),
    );

    let mut actor = SessionActor::new(environment.actor_config())?;
    actor
        .handle(SessionCommand::SendMessage {
            text: "answer without usage".to_owned(),
            images: Vec::new(),
        })
        .await?;
    let events = read_events(&environment)?;
    assert_eq!(request_header_seqs(&events).len(), 1, "one request only");
    assert!(
        !events
            .iter()
            .any(|envelope| matches!(envelope.event, SessionEvent::Usage { .. })),
        "missing usage must not be invented"
    );
    assert!(
        !events.iter().any(|envelope| matches!(
            envelope.event,
            SessionEvent::CompactionStart { .. }
                | SessionEvent::CompactionEnd { .. }
                | SessionEvent::CompactionReminder { .. }
        )),
        "missing usage must not trigger a tier or compaction"
    );
    let turn_end = events
        .iter()
        .rev()
        .find_map(|envelope| match &envelope.event {
            SessionEvent::TurnEnd { reason, .. } => Some(*reason),
            _ => None,
        });
    assert_eq!(turn_end, Some(TurnEndReason::Complete));
    assert_eq!(request_bodies(&environment)?.len(), 1);

    actor.close().await?;
    environment.runtime.close().await;
    Ok(())
}
