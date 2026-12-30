//! End-to-end trace of live Python program output through success, failure, timeout, crash,
//! redaction, model projection, and replay.

#[expect(
    dead_code,
    reason = "shared behavioral harness exposes helpers used by later test suites"
)]
mod common;

use std::time::Duration;

use common::{ActorHarness, HarnessEnvironment, HarnessOptions, HarnessResult};
use harutal_agent::SessionActor;
use harutal_agent::SessionCommandHandler as _;
use harutal_agent::protocol::{AgentError, SessionCommand, UiEvent};
use harutal_core::events::{OutputStream, ProgramOutcome, SessionEvent, ToolOutcome};
use harutal_core::policy::ApprovalDecision;
use harutal_llm::test_support::MockResponse;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::{Value, json};

fn sse_frame(event: &str, data: &Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

fn tool_call_sse(
    response_id: &str,
    call_id: &str,
    item_id: &str,
    code: &str,
    timeout_ms: Option<u64>,
    input_tokens: u64,
) -> String {
    let mut arguments = json!({"code": code});
    if let Some(timeout_ms) = timeout_ms {
        arguments["timeout_ms"] = json!(timeout_ms);
    }
    let arguments = serde_json::to_string(&arguments).unwrap_or_default();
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

fn program_outputs(events: &[SessionEvent]) -> Vec<(OutputStream, String)> {
    events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::ProgramOutput { stream, text, .. } => Some((*stream, text.clone())),
            _ => None,
        })
        .collect()
}

fn joined_outputs(events: &[SessionEvent], stream: OutputStream) -> String {
    let mut out = String::new();
    for (actual, text) in program_outputs(events) {
        if actual == stream {
            out.push_str(&text);
        }
    }
    out
}

fn event_streams(events: &[UiEvent]) -> Vec<SessionEvent> {
    events
        .iter()
        .filter_map(|event| match event {
            UiEvent::EventAppended(inner) => Some(inner.event.clone()),
            _ => None,
        })
        .collect()
}

async fn run_streamed(
    environment: HarnessEnvironment,
) -> HarnessResult<(
    ActorHarness<SessionActor>,
    Vec<UiEvent>,
    Result<(), AgentError>,
)> {
    let mut actor = SessionActor::new(environment.actor_config())?;
    let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        let result = actor
            .handle_with_events(
                SessionCommand::SendMessage {
                    text: "stream".to_owned(),
                    images: Vec::new(),
                },
                events_tx,
                None,
            )
            .await;
        (actor, result)
    });
    let (actor, result) = tokio::time::timeout(Duration::from_secs(30), task)
        .await
        .map_err(|error| std::io::Error::other(format!("streamed turn timeout: {error}")))?
        .map_err(|error| std::io::Error::other(format!("streamed turn task: {error}")))?;
    let mut live = Vec::new();
    while let Ok(event) = events_rx.try_recv() {
        live.push(event);
    }
    Ok((environment.into_actor_harness(actor), live, result))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_program_output_streams_before_approval_and_is_not_duplicated_in_prompt()
-> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let program = "print(\"LIVE-\" + \"STDOUT-MARKER\")\nimport sys\nprint(\"LIVE-\" + \"STDERR-MARKER\", file=sys.stderr)\nawait tools.shell.exec(command=\"echo approved\")\nreturn \"done\"";
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_live_1",
            "call_live",
            "fc_live",
            program,
            None,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_live_2", "finished")),
    );
    let mut actor = SessionActor::new(environment.actor_config())?;
    let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        let result = actor
            .handle_with_events(
                SessionCommand::SendMessage {
                    text: "run live output".to_owned(),
                    images: Vec::new(),
                },
                events_tx,
                None,
            )
            .await;
        (actor, result)
    });
    let (actor, result) = tokio::time::timeout(Duration::from_secs(20), task)
        .await
        .map_err(|error| std::io::Error::other(format!("approval wait timeout: {error}")))?
        .map_err(|error| std::io::Error::other(format!("approval task failed: {error}")))?;
    result.map_err(|error| std::io::Error::other(format!("send failed: {error}")))?;
    let harness = environment.into_actor_harness(actor);
    let mut live = Vec::new();
    while let Ok(event) = events_rx.try_recv() {
        live.push(event);
    }
    let live_events = event_streams(&live);
    let live_stdout = joined_outputs(&live_events, OutputStream::Stdout);
    let live_stderr = joined_outputs(&live_events, OutputStream::Stderr);
    assert!(
        live_stdout.contains("LIVE-STDOUT-MARKER"),
        "stdout marker must arrive live before approval release: {live_stdout:?}"
    );
    assert!(
        live_stderr.contains("LIVE-STDERR-MARKER"),
        "stderr marker must arrive live before approval release: {live_stderr:?}"
    );
    assert!(
        live.iter().any(|event| matches!(
            event,
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::ApprovalRequested { .. },
                ..
            })
        )),
        "approval request is delivered after live output"
    );
    let approval_id = live_events
        .iter()
        .find_map(|event| match event {
            SessionEvent::ApprovalRequested { approval_id, .. } => Some(*approval_id),
            _ => None,
        })
        .ok_or_else(|| std::io::Error::other("missing approval request"))?;
    harness
        .decide_approval(approval_id, ApprovalDecision::Once)
        .await
        .map_err(|error| std::io::Error::other(format!("approval failed: {error}")))?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    let all_events: Vec<SessionEvent> = events.iter().map(|env| env.event.clone()).collect();
    let stdout = joined_outputs(&all_events, OutputStream::Stdout);
    let stderr = joined_outputs(&all_events, OutputStream::Stderr);
    assert!(stdout.contains("LIVE-STDOUT-MARKER"), "{stdout:?}");
    assert!(stderr.contains("LIVE-STDERR-MARKER"), "{stderr:?}");
    let output_seq = events
        .iter()
        .filter(|env| matches!(env.event, SessionEvent::ProgramOutput { .. }))
        .map(|env| env.seq)
        .max()
        .ok_or_else(|| std::io::Error::other("missing durable program/output"))?;
    let end_seq = events
        .iter()
        .find_map(|env| match env.event {
            SessionEvent::ProgramEnd { .. } => Some(env.seq),
            _ => None,
        })
        .ok_or_else(|| std::io::Error::other("missing program/end"))?;
    assert!(
        output_seq.0 < end_seq.0,
        "program/output precedes program/end in the durable log"
    );
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 2, "tool step plus final text step");
    let body = serde_json::to_string(&bodies[1])?;
    assert_eq!(
        body.matches("LIVE-STDOUT-MARKER").count(),
        1,
        "stdout marker appears once in the next model request"
    );
    assert_eq!(
        body.matches("LIVE-STDERR-MARKER").count(),
        1,
        "stderr marker appears once in the next model request"
    );
    let before_reopen = program_outputs(&all_events).len();
    harness.reopen().await?;
    let reopened: Vec<SessionEvent> = harness.events()?.into_iter().map(|env| env.event).collect();
    assert_eq!(
        program_outputs(&reopened).len(),
        before_reopen,
        "reopening replays the same durable program/output chunks once"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_program_output_reaches_log_and_next_request_once() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let program = "print(\"FAIL-\" + \"LIVE-MARKER\")\nraise RuntimeError(\"controlled boom\")";
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_fail_1",
            "call_fail",
            "fc_fail",
            program,
            None,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_fail_2", "saw failure")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("fail after print", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    let all_events: Vec<SessionEvent> = events.iter().map(|env| env.event.clone()).collect();
    let stdout = joined_outputs(&all_events, OutputStream::Stdout);
    assert!(
        stdout.contains("FAIL-LIVE-MARKER"),
        "failed program output is durable: {stdout:?}"
    );
    assert!(
        events.iter().any(|env| matches!(
            env.event,
            SessionEvent::ProgramEnd {
                outcome: ProgramOutcome::Error { .. },
                ..
            }
        )),
        "program ends with the exception outcome"
    );
    let failure_message = events.iter().find_map(|env| match &env.event {
        SessionEvent::ToolResult {
            outcome: ToolOutcome::Err(error),
            ..
        } => Some(error.to_string()),
        _ => None,
    });
    let failure_message =
        failure_message.ok_or_else(|| std::io::Error::other("missing failed tool result"))?;
    assert!(
        failure_message.contains("program failed (exception)"),
        "{failure_message}"
    );
    assert!(
        failure_message.contains("program output:"),
        "failure diagnostics label captured output: {failure_message}"
    );
    assert!(
        failure_message.contains("FAIL-LIVE-MARKER"),
        "failure result carries captured logs: {failure_message}"
    );
    let bodies = harness.request_json()?;
    assert_eq!(bodies.len(), 2, "tool step plus final text step");
    let body = serde_json::to_string(&bodies[1])?;
    assert_eq!(
        body.matches("FAIL-LIVE-MARKER").count(),
        1,
        "failure logs reach the next prompt once, not duplicated by program/output"
    );
    let output_count = program_outputs(&all_events).len();
    harness.reopen().await?;
    let reopened: Vec<SessionEvent> = harness.events()?.into_iter().map(|env| env.event).collect();
    assert_eq!(
        program_outputs(&reopened).len(),
        output_count,
        "reopen does not duplicate failed program output"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn split_secret_program_output_is_redacted_before_live_or_durable_events() -> HarnessResult<()>
{
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let program = "import sys\nprint(\"offline-test-\", end=\"\")\nprint(\"secret\")\nprint(\"offline-test-\", end=\"\", file=sys.stderr)\nprint(\"secret\", file=sys.stderr)";
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_secret_1",
            "call_secret",
            "fc_secret",
            program,
            None,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_secret_2", "redacted")),
    );
    let (harness, live, result) = run_streamed(environment).await?;
    result.map_err(|error| std::io::Error::other(format!("streamed turn failed: {error}")))?;
    let live_events = event_streams(&live);
    let live_stdout = joined_outputs(&live_events, OutputStream::Stdout);
    let live_stderr = joined_outputs(&live_events, OutputStream::Stderr);
    assert!(
        live_stdout.contains("[REDACTED]"),
        "split stdout secret is redacted live: {live_stdout:?}"
    );
    assert!(
        live_stderr.contains("[REDACTED]"),
        "split stderr secret is redacted live: {live_stderr:?}"
    );
    for (_, text) in program_outputs(&live_events) {
        assert!(
            !text.contains("offline-test-"),
            "live program output leaked a secret prefix: {text:?}"
        );
    }
    let events = harness.events()?;
    let all_events: Vec<SessionEvent> = events.iter().map(|env| env.event.clone()).collect();
    let durable_stdout = joined_outputs(&all_events, OutputStream::Stdout);
    let durable_stderr = joined_outputs(&all_events, OutputStream::Stderr);
    assert!(durable_stdout.contains("[REDACTED]"), "{durable_stdout:?}");
    assert!(durable_stderr.contains("[REDACTED]"), "{durable_stderr:?}");
    for (_, text) in program_outputs(&all_events) {
        assert!(
            !text.contains("offline-test-"),
            "durable program output leaked a secret prefix: {text:?}"
        );
    }
    let durable_debug = format!("{all_events:?}");
    assert!(
        !durable_debug.contains("offline-test-secret"),
        "durable events leaked the full secret"
    );
    let bodies = harness.request_json()?;
    let request_debug = serde_json::to_string(&bodies)?;
    assert!(
        !request_debug.contains("offline-test-secret"),
        "model request leaked the full secret"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timed_out_program_output_reaches_failure_result_and_prompt() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let program = "print(\"TIMEOUT-\" + \"MARKER\")\nwhile True:\n    pass";
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_timeout_1",
            "call_timeout",
            "fc_timeout",
            program,
            Some(400),
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_timeout_2", "saw timeout")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness
        .send_message("timeout after print", Vec::new())
        .await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    let all_events: Vec<SessionEvent> = events.iter().map(|env| env.event.clone()).collect();
    assert!(
        joined_outputs(&all_events, OutputStream::Stdout).contains("TIMEOUT-MARKER"),
        "timeout keeps live program output"
    );
    assert!(
        events.iter().any(|env| matches!(
            env.event,
            SessionEvent::ProgramEnd {
                outcome: ProgramOutcome::Timeout,
                ..
            }
        )),
        "program ends with timeout"
    );
    let failure_message = events.iter().find_map(|env| match &env.event {
        SessionEvent::ToolResult {
            outcome: ToolOutcome::Err(error),
            ..
        } => Some(error.to_string()),
        _ => None,
    });
    let failure_message =
        failure_message.ok_or_else(|| std::io::Error::other("missing timed-out tool result"))?;
    assert!(
        failure_message.contains("TIMEOUT-MARKER"),
        "timeout failure carries captured logs: {failure_message}"
    );
    let bodies = harness.request_json()?;
    let body = serde_json::to_string(&bodies[1])?;
    assert_eq!(
        body.matches("TIMEOUT-MARKER").count(),
        1,
        "timeout logs reach the next prompt once"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crashed_worker_output_is_durable_and_reported_as_worker_exit() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let program = "print(\"CRASH-MARKER\")\nwhile True:\n    pass";
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_crash_1",
            "call_crash",
            "fc_crash",
            program,
            None,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_crash_2", "saw crash")),
    );
    let runtime = std::sync::Arc::clone(&environment.runtime);
    let session_id = environment.session_id;
    let mut actor = SessionActor::new(environment.actor_config())?;
    let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        let result = actor
            .handle_with_events(
                SessionCommand::SendMessage {
                    text: "crash after print".to_owned(),
                    images: Vec::new(),
                },
                events_tx,
                None,
            )
            .await;
        (actor, result)
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), events_rx.recv())
            .await
            .map_err(|error| std::io::Error::other(format!("crash marker timeout: {error}")))?
            .ok_or_else(|| std::io::Error::other("event channel closed before marker"))?;
        if let UiEvent::EventAppended(harutal_core::events::EventEnvelope {
            event: SessionEvent::ProgramOutput { text, .. },
            ..
        }) = &event
            && text.contains("CRASH-MARKER")
        {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("timed out waiting for live crash marker".into());
        }
    }
    let pid = runtime
        .worker_pid(session_id)
        .ok_or_else(|| std::io::Error::other("worker pid not visible before crash"))?;
    kill(Pid::from_raw(i32::try_from(pid)?), Signal::SIGKILL)
        .map_err(|error| std::io::Error::other(format!("kill worker: {error}")))?;
    let (actor, result) = tokio::time::timeout(Duration::from_secs(20), task)
        .await
        .map_err(|error| std::io::Error::other(format!("crash turn timeout: {error}")))?
        .map_err(|error| std::io::Error::other(format!("crash turn task: {error}")))?;
    result.map_err(|error| std::io::Error::other(format!("crash turn failed: {error}")))?;
    let harness = environment.into_actor_harness(actor);
    harness.assert_gap_free()?;
    let events = harness.events()?;
    let all_events: Vec<SessionEvent> = events.iter().map(|env| env.event.clone()).collect();
    assert!(
        joined_outputs(&all_events, OutputStream::Stdout).contains("CRASH-MARKER"),
        "crash preserves already-emitted live output"
    );
    assert!(
        events.iter().any(|env| matches!(
            env.event,
            SessionEvent::ProgramEnd {
                outcome: ProgramOutcome::WorkerExit { .. },
                ..
            }
        )),
        "program ends with worker_exit"
    );
    let failure_message = events.iter().find_map(|env| match &env.event {
        SessionEvent::ToolResult {
            outcome: ToolOutcome::Err(error),
            ..
        } => Some(error.to_string()),
        _ => None,
    });
    let failure_message =
        failure_message.ok_or_else(|| std::io::Error::other("missing crashed tool result"))?;
    assert!(
        failure_message.contains("CRASH-MARKER"),
        "worker_exit failure carries captured logs: {failure_message}"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_and_large_output_is_chunk_bounded_without_duplication() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let program =
        "for i in range(40):\n    print(\"REPEAT-\" + \"MARKER\", i)\nprint(\"L\" * 200000)";
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_large_1",
            "call_large",
            "fc_large",
            program,
            None,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_large_2", "large done")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("large output", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    let all_events: Vec<SessionEvent> = events.iter().map(|env| env.event.clone()).collect();
    let chunks = program_outputs(&all_events);
    assert!(
        chunks.len() >= 4,
        "large output is split into chunks: {}",
        chunks.len()
    );
    for (stream, text) in &chunks {
        assert_eq!(*stream, OutputStream::Stdout);
        assert!(
            text.len() <= 64 * 1024,
            "one program/output chunk stays bounded: {}",
            text.len()
        );
    }
    let stdout = joined_outputs(&all_events, OutputStream::Stdout);
    let mut expected = String::new();
    for index in 0..40 {
        expected.push_str(&format!("REPEAT-MARKER {index}\n"));
    }
    expected.push_str(&"L".repeat(200_000));
    expected.push('\n');
    assert_eq!(stdout, expected);
    let bodies = harness.request_json()?;
    let body = serde_json::to_string(&bodies[1])?;
    assert_eq!(body.matches("REPEAT-MARKER").count(), 40);
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_output_respects_the_program_output_cap() -> HarnessResult<()> {
    let mut environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.config.limits.max_output_bytes = 2_048;
    environment.config.validate()?;
    let program = "print(\"CAP-MARKER\")\nprint(\"x\" * 10000)";
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_cap_1",
            "call_cap",
            "fc_cap",
            program,
            None,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_cap_2", "cap done")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("cap output", Vec::new()).await?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    let all_events: Vec<SessionEvent> = events.iter().map(|env| env.event.clone()).collect();
    let stdout = joined_outputs(&all_events, OutputStream::Stdout);
    assert!(
        stdout.len() <= 2_048,
        "live output never exceeds the configured program output cap: {}",
        stdout.len()
    );
    assert!(stdout.contains("CAP-MARKER"), "{stdout:?}");
    assert!(
        events.iter().any(|env| matches!(
            env.event,
            SessionEvent::ProgramEnd {
                outcome: ProgramOutcome::OutputLimit,
                ..
            }
        )),
        "program ends with output_limit"
    );
    let failure_message = events.iter().find_map(|env| match &env.event {
        SessionEvent::ToolResult {
            outcome: ToolOutcome::Err(error),
            ..
        } => Some(error.to_string()),
        _ => None,
    });
    let failure_message =
        failure_message.ok_or_else(|| std::io::Error::other("missing capped tool result"))?;
    assert!(
        failure_message.contains("CAP-MARKER"),
        "output_limit failure carries captured logs: {failure_message}"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_after_print_keeps_live_output_and_settles_cancelled() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let program = "print(\"STOP-MARKER\")\nawait tools.shell.exec(command=\"echo never\")";
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_stop_1",
            "call_stop",
            "fc_stop",
            program,
            None,
            1_000,
        )),
    );
    let mut actor = SessionActor::new(environment.actor_config())?;
    let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        let result = actor
            .handle_with_events(
                SessionCommand::SendMessage {
                    text: "stop after print".to_owned(),
                    images: Vec::new(),
                },
                events_tx,
                None,
            )
            .await;
        (actor, result)
    });
    let (actor, result) = tokio::time::timeout(Duration::from_secs(20), task)
        .await
        .map_err(|error| std::io::Error::other(format!("stop approval timeout: {error}")))?
        .map_err(|error| std::io::Error::other(format!("stop approval task: {error}")))?;
    result.map_err(|error| std::io::Error::other(format!("send failed: {error}")))?;
    let harness = environment.into_actor_harness(actor);
    let mut live = Vec::new();
    while let Ok(event) = events_rx.try_recv() {
        live.push(event);
    }
    let live_events = event_streams(&live);
    assert!(
        joined_outputs(&live_events, OutputStream::Stdout).contains("STOP-MARKER"),
        "marker is visible before Stop"
    );
    harness
        .stop_command()
        .await
        .map_err(|error| std::io::Error::other(format!("stop failed: {error}")))?;
    harness.assert_gap_free()?;
    let events = harness.events()?;
    let all_events: Vec<SessionEvent> = events.iter().map(|env| env.event.clone()).collect();
    assert!(
        joined_outputs(&all_events, OutputStream::Stdout).contains("STOP-MARKER"),
        "Stop keeps already-emitted live output"
    );
    assert!(
        events.iter().any(|env| matches!(
            env.event,
            SessionEvent::ProgramEnd {
                outcome: ProgramOutcome::Abort,
                ..
            }
        )),
        "Stop ends the program as aborted"
    );
    assert!(
        events.iter().any(|env| matches!(
            env.event,
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Err(harutal_core::error::ToolError::Cancelled),
                ..
            }
        )),
        "Stop settles the outer call as cancelled"
    );
    let output_seq = events
        .iter()
        .filter(|env| matches!(env.event, SessionEvent::ProgramOutput { .. }))
        .map(|env| env.seq)
        .max()
        .ok_or_else(|| std::io::Error::other("missing stop program/output"))?;
    let end_seq = events
        .iter()
        .find_map(|env| match env.event {
            SessionEvent::ProgramEnd { .. } => Some(env.seq),
            _ => None,
        })
        .ok_or_else(|| std::io::Error::other("missing stop program/end"))?;
    assert!(
        output_seq.0 < end_seq.0,
        "no program/output is written after program/end settlement"
    );
    harness.close().await?;
    Ok(())
}
