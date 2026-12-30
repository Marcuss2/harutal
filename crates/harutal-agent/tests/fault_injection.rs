//! M6 fault injection: Stop latency across every active wait state and real SIGKILL crash
//! recovery across every write boundary.

#![expect(
    clippy::unwrap_used,
    reason = "integration test helpers treat panics as assertion failures"
)]

#[expect(
    dead_code,
    reason = "shared Wave 0 harness exposes helpers used by later behavioral suites"
)]
mod common;

use std::fs::OpenOptions;
use std::future::Future;
use std::io::{self, BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{ActorHarness, HarnessEnvironment, HarnessOptions, HarnessResult};
use harutal_agent::protocol::{AgentError, SessionCommand, SessionStatus, UiEvent};
use harutal_agent::tools::pipeline::EventSink;
use harutal_agent::{
    ProgramClockPause, SessionActor, SessionActorConfig, SessionCommandHandler as _,
    SessionEventSink, SessionResetSink,
};
use harutal_config::xdg::XdgRoots;
use harutal_core::SecretString;
use harutal_core::error::{DiagnosticWarning, SessionDiagnostic, ToolError};
use harutal_core::events::{
    ApprovalActor, CompactionStatus, CompactionTrigger, EventEnvelope, ProgramOutcome, ResetReason,
    SessionEvent, ToolCallPayload, ToolOutcome, TurnEndReason,
};
use harutal_core::ids::{ApiProtocol, BaseUrl, BlockId, ProviderId, Seq, SessionId};
use harutal_core::llm::{ModelDiscoveryRequest, ProviderErrorKind};
use harutal_core::policy::ApprovalDecision;
use harutal_core::traits::{CancelToken, CodeRuntime, LlmClient};
use harutal_llm::test_support::MockResponse;
use harutal_llm::{ModelDiscovery, ProviderResolver};
use harutal_store::fs::{SessionDir, StoreError};
use harutal_store::jsonl::{JsonlLog, TrailingCorruption};
use harutal_store::recovery::COMPACTION_RECOVERY_ERROR;
use nix::errno::Errno;
use nix::sys::signal::{Signal, kill, killpg};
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

fn log_contains(path: &Path, needle: &str) -> bool {
    std::fs::read_to_string(path).is_ok_and(|text| text.contains(needle))
}

async fn wait_for<F>(label: &str, timeout: Duration, mut ready: F) -> HarnessResult<()>
where
    F: FnMut() -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if ready() {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("timed out waiting for {label}"),
            )
            .into());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn within<T>(
    label: &str,
    future: impl Future<Output = HarnessResult<T>>,
) -> HarnessResult<T> {
    match tokio::time::timeout(Duration::from_secs(20), future).await {
        Ok(result) => result,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("{label} did not settle within 20s"),
        )
        .into()),
    }
}

async fn stop_now(harness: &ActorHarness<SessionActor>) -> HarnessResult<(Duration, Vec<UiEvent>)> {
    let started = Instant::now();
    let events = harness.stop_command().await?;
    Ok((started.elapsed(), events))
}

fn process_exists(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

async fn wait_process_gone(pid: u32, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if !process_exists(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    !process_exists(pid)
}

async fn wait_pid_file(path: &Path, timeout: Duration) -> HarnessResult<u32> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            return Ok(pid);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("timed out waiting for pid file {}", path.display()),
            )
            .into());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn process_group(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    rest.split_whitespace().nth(2)?.parse().ok()
}

async fn wait_process_group_gone(pgid: u32, timeout: Duration) -> bool {
    let group = Pid::from_raw(i32::try_from(pgid).unwrap());
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if matches!(killpg(group, None), Err(Errno::ESRCH)) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    matches!(killpg(group, None), Err(Errno::ESRCH))
}

async fn wait_for_worker_pid(environment: &HarnessEnvironment) -> HarnessResult<u32> {
    wait_for("live Monty worker", Duration::from_secs(10), || {
        environment
            .runtime
            .worker_pid(environment.session_id)
            .is_some()
    })
    .await?;
    environment
        .runtime
        .worker_pid(environment.session_id)
        .ok_or_else(|| io::Error::other("worker pid unavailable").into())
}

fn child_processes(pid: u32) -> Vec<u32> {
    let mut pids = Vec::new();
    let task_dir = format!("/proc/{pid}/task");
    let Ok(entries) = std::fs::read_dir(task_dir) else {
        return pids;
    };
    for entry in entries.flatten() {
        let path = entry.path().join("children");
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        for part in text.split_whitespace() {
            if let Ok(child) = part.parse::<u32>()
                && !pids.contains(&child)
            {
                pids.push(child);
            }
        }
    }
    pids
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_latency_streaming_unblocks_promptly() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let slow_body = format!(
        "{}{}",
        sse_frame(
            "response.output_text.delta",
            &json!({
                "type": "response.output_text.delta",
                "item_id": "msg_slow",
                "output_index": 0,
                "delta": "Partial"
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
    slow.chunk_delay = Duration::from_secs(30);
    environment.server().push("/v1/responses", slow);
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let events_path = harness.environment().session_dir.events_path();
    let stop_future = async {
        wait_for("request/attempt event", Duration::from_secs(10), || {
            log_contains(&events_path, "\"type\":\"request/attempt\"")
        })
        .await?;
        wait_for(
            "captured streaming request",
            Duration::from_secs(10),
            || !harness.captured_requests().is_empty(),
        )
        .await?;
        stop_now(&harness).await
    };
    let (send_result, stop_result) = within("streaming Stop", async {
        let (send, stop) = tokio::join!(
            harness.send_message("Stream a reply", Vec::new()),
            stop_future
        );
        Ok((send?, stop?))
    })
    .await?;
    let (elapsed, _stop_events) = stop_result;
    assert!(
        elapsed < Duration::from_secs(5),
        "Stop must unblock a streaming response promptly: {elapsed:?}"
    );
    assert!(
        send_result.iter().any(|event| matches!(
            event,
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::TurnEnd {
                    reason: TurnEndReason::Cancelled,
                    ..
                },
                ..
            })
        )),
        "stopped stream settles cancelled"
    );
    assert!(
        send_result
            .iter()
            .any(|event| matches!(event, UiEvent::StatusChanged(SessionStatus::Idle))),
        "stopped stream returns to idle"
    );
    let events = harness.events()?;
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::AssistantMessage { .. })),
        "cancelled stream commits no assistant message"
    );
    harness.assert_gap_free()?;
    assert!(
        harness
            .environment()
            .runtime
            .worker_pid(harness.environment().session_id)
            .is_none(),
        "streaming Stop spawns no worker process"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_latency_retry_backoff_unblocks_promptly() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions {
        max_retries: 1,
        ..HarnessOptions::default()
    })
    .await?;
    let mut rate_limited = MockResponse::json(
        429,
        json!({"error": {"message": "rate limited", "type": "rate_limit_error"}}),
    );
    rate_limited
        .headers
        .push(("retry-after".to_owned(), "60".to_owned()));
    environment.server().push("/v1/responses", rate_limited);
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_ok", "Retried.")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let stop_future = async {
        wait_for("single captured request", Duration::from_secs(10), || {
            harness.captured_requests().len() == 1
        })
        .await?;
        // Give the local mock response time to settle the first attempt and enter the
        // long 60 s retry backoff before issuing Stop.
        tokio::time::sleep(Duration::from_millis(150)).await;
        stop_now(&harness).await
    };
    let (send_result, stop_result) = within("retry backoff Stop", async {
        let (send, stop) = tokio::join!(harness.send_message("Retry me", Vec::new()), stop_future);
        Ok((send?, stop?))
    })
    .await?;
    let (elapsed, _stop_events) = stop_result;
    assert!(
        elapsed < Duration::from_secs(5),
        "Stop must unblock retry backoff promptly: {elapsed:?}"
    );
    assert!(
        send_result.iter().any(|event| matches!(
            event,
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::TurnEnd {
                    reason: TurnEndReason::Cancelled,
                    ..
                },
                ..
            })
        )),
        "stopped backoff settles cancelled"
    );
    let events = harness.events()?;
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::RequestRetry { .. })),
        "transient retry warnings are never written to the events log"
    );
    assert_eq!(
        harness.captured_requests().len(),
        1,
        "Stop during backoff must not issue another attempt"
    );
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::RequestFailed { .. })),
        "cancelled backoff logs no request failure"
    );
    assert!(
        harness
            .environment()
            .runtime
            .worker_pid(harness.environment().session_id)
            .is_none(),
        "retry Stop spawns no worker process"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_latency_monty_infinite_loop_kills_worker_promptly() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_loop",
            "call_loop",
            "fc_loop",
            "while True:\n    pass",
            1000,
        )),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let events_path = harness.environment().session_dir.events_path();
    let worker_slot = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&worker_slot);
    let harness_ref = &harness;
    let stop_future = async move {
        wait_for("program/start event", Duration::from_secs(10), || {
            log_contains(&events_path, "\"type\":\"program/start\"")
        })
        .await?;
        let pid = wait_for_worker_pid(harness_ref.environment()).await?;
        *slot.lock().unwrap() = Some(pid);
        stop_now(harness_ref).await
    };
    let (send_result, stop_result) = within("Monty infinite-loop Stop", async {
        let (send, stop) = tokio::join!(
            harness.send_message("Loop forever", Vec::new()),
            stop_future
        );
        Ok((send?, stop?))
    })
    .await?;
    let (elapsed, _stop_events) = stop_result;
    let worker_pid = worker_slot
        .lock()
        .unwrap()
        .expect("worker pid captured before Stop");
    assert!(
        elapsed < Duration::from_secs(5),
        "Stop must unblock a Monty infinite loop promptly: {elapsed:?}"
    );
    assert!(
        wait_process_gone(worker_pid, Duration::from_secs(5)).await,
        "Monty worker {worker_pid} must not survive Stop"
    );
    assert!(
        harness
            .environment()
            .runtime
            .worker_pid(harness.environment().session_id)
            .is_none(),
        "runtime clears the worker slot after Stop"
    );
    let events = harness.events()?;
    assert!(
        events.iter().any(|env| matches!(
            &env.event,
            SessionEvent::ProgramEnd {
                outcome: ProgramOutcome::Abort,
                ..
            }
        )),
        "infinite loop aborts on Stop"
    );
    assert!(
        events.iter().any(|env| matches!(
            &env.event,
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Err(ToolError::Cancelled),
                ..
            }
        )),
        "outer run_code result is cancelled"
    );
    assert!(
        send_result.iter().any(|event| matches!(
            event,
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::TurnEnd {
                    reason: TurnEndReason::Cancelled,
                    ..
                },
                ..
            })
        )),
        "Monty Stop settles cancelled"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_latency_nested_shell_kills_grandchild_process_group() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let program = "return await tools.shell.exec(command=\"echo $$ > shell.pid; sleep 60 & echo $! > grandchild.pid; wait\")";
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_shell",
            "call_shell",
            "fc_shell",
            program,
            1000,
        )),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let first_events = harness
        .send_message("Run a shell command", Vec::new())
        .await?;
    let approval_id = first_events
        .iter()
        .find_map(|event| match event {
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::ApprovalRequested { approval_id, .. },
                ..
            }) => Some(*approval_id),
            _ => None,
        })
        .ok_or_else(|| io::Error::other("expected shell approval request"))?;
    assert!(
        first_events.iter().any(|event| matches!(
            event,
            UiEvent::StatusChanged(SessionStatus::AwaitingApproval)
        )),
        "shell approval wait is reported"
    );
    let workspace = harness.environment().workspace.clone();
    let pids_slot = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&pids_slot);
    let harness_ref = &harness;
    let stop_future = async move {
        let shell_pid =
            wait_pid_file(&workspace.join("shell.pid"), Duration::from_secs(20)).await?;
        let grandchild_pid =
            wait_pid_file(&workspace.join("grandchild.pid"), Duration::from_secs(20)).await?;
        let worker_pid = wait_for_worker_pid(harness_ref.environment()).await?;
        assert!(
            process_exists(shell_pid),
            "shell process {shell_pid} is live before Stop"
        );
        assert!(
            process_exists(grandchild_pid),
            "grandchild process {grandchild_pid} is live before Stop"
        );
        assert_eq!(
            process_group(shell_pid),
            Some(shell_pid),
            "shell child leads its own process group"
        );
        assert_eq!(
            process_group(grandchild_pid),
            Some(shell_pid),
            "grandchild stays in the shell process group"
        );
        *slot.lock().unwrap() = Some((worker_pid, shell_pid, grandchild_pid));
        stop_now(harness_ref).await
    };
    let (approve_result, stop_result) = within("nested shell Stop", async {
        let (approve, stop) = tokio::join!(
            harness.decide_approval(approval_id, ApprovalDecision::Once),
            stop_future
        );
        Ok((approve?, stop?))
    })
    .await?;
    let (elapsed, _stop_events) = stop_result;
    let (worker_pid, shell_pid, grandchild_pid) = pids_slot
        .lock()
        .unwrap()
        .expect("process ids captured before Stop");
    assert!(
        elapsed < Duration::from_secs(5),
        "Stop must unblock nested shell.exec promptly: {elapsed:?}"
    );
    assert!(
        wait_process_gone(worker_pid, Duration::from_secs(5)).await,
        "Monty worker {worker_pid} must not survive Stop"
    );
    assert!(
        wait_process_gone(shell_pid, Duration::from_secs(5)).await,
        "shell process {shell_pid} must not survive Stop"
    );
    assert!(
        wait_process_gone(grandchild_pid, Duration::from_secs(5)).await,
        "grandchild process {grandchild_pid} must not survive Stop"
    );
    assert!(
        wait_process_group_gone(shell_pid, Duration::from_secs(5)).await,
        "shell process group {shell_pid} must be empty after Stop"
    );
    let events = harness.events()?;
    assert!(
        events.iter().any(|env| matches!(
            &env.event,
            SessionEvent::ProgramEnd {
                outcome: ProgramOutcome::Abort,
                ..
            }
        )),
        "nested shell program aborts on Stop"
    );
    let cancelled_results = events
        .iter()
        .filter(|env| {
            matches!(
                &env.event,
                SessionEvent::ToolResult {
                    outcome: ToolOutcome::Err(ToolError::Cancelled),
                    ..
                }
            )
        })
        .count();
    assert!(
        cancelled_results >= 2,
        "both nested shell and outer run_code results settle cancelled: {cancelled_results}"
    );
    assert!(
        approve_result.iter().any(|event| matches!(
            event,
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::TurnEnd {
                    reason: TurnEndReason::Cancelled,
                    ..
                },
                ..
            })
        )),
        "approved-then-stopped shell turn settles cancelled"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_latency_approval_wait_unblocks_promptly() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_approval",
            "call_approval",
            "fc_approval",
            "return await tools.shell.exec(command=\"echo ran > shell-started.txt; sleep 60\")",
            1000,
        )),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let first_events = harness
        .send_message("Wait for approval", Vec::new())
        .await?;
    assert!(
        first_events.iter().any(|event| matches!(
            event,
            UiEvent::StatusChanged(SessionStatus::AwaitingApproval)
        )),
        "turn reports awaiting approval"
    );
    assert!(
        first_events
            .iter()
            .any(|event| matches!(event, UiEvent::ApprovalRequired { .. })),
        "approval prompt is delivered"
    );
    let worker_pid = wait_for_worker_pid(harness.environment()).await?;
    let events_path = harness.environment().session_dir.events_path();
    wait_for("approval/requested event", Duration::from_secs(10), || {
        log_contains(&events_path, "\"type\":\"approval/requested\"")
    })
    .await?;
    let (elapsed, _stop_events) = stop_now(&harness).await?;
    assert!(
        elapsed < Duration::from_secs(5),
        "Stop must unblock an approval wait promptly: {elapsed:?}"
    );
    assert!(
        wait_process_gone(worker_pid, Duration::from_secs(5)).await,
        "Monty worker {worker_pid} must not survive approval Stop"
    );
    assert!(
        !harness
            .environment()
            .workspace
            .join("shell-started.txt")
            .exists(),
        "cancelled approval never executes the shell command"
    );
    let events = harness.events()?;
    assert!(
        events.iter().any(|env| matches!(
            &env.event,
            SessionEvent::ApprovalDecided {
                decided_by: ApprovalActor::Cancelled,
                ..
            }
        )),
        "Stop records a cancelled approval decision"
    );
    assert!(
        events.iter().any(|env| matches!(
            &env.event,
            SessionEvent::TurnEnd {
                reason: TurnEndReason::Cancelled,
                ..
            }
        )),
        "approval wait settles cancelled"
    );
    let cancelled_results = events
        .iter()
        .filter(|env| {
            matches!(
                &env.event,
                SessionEvent::ToolResult {
                    outcome: ToolOutcome::Err(ToolError::Cancelled),
                    ..
                }
            )
        })
        .count();
    assert!(
        cancelled_results >= 2,
        "nested and outer results settle cancelled: {cancelled_results}"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_latency_complete_compaction_unblocks_promptly() -> HarnessResult<()> {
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
    let mut slow_summary = MockResponse::sse(&final_text_sse("resp_summary", "M"));
    slow_summary.chunk_delay = Duration::from_secs(30);
    environment.server().push("/v1/responses", slow_summary);
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    harness.send_message("Build two blocks", Vec::new()).await?;
    let worker_pid = harness
        .environment()
        .runtime
        .worker_pid(harness.environment().session_id);
    let stop_future = async {
        wait_for(
            "compaction summary request",
            Duration::from_secs(10),
            || harness.captured_requests().len() >= 4,
        )
        .await?;
        stop_now(&harness).await
    };
    let (full_result, stop_result) = within("complete compaction Stop", async {
        let (full, stop) = tokio::join!(harness.full_compaction(), stop_future);
        Ok((full?, stop?))
    })
    .await?;
    let full_events = full_result;
    let (elapsed, _stop_events) = stop_result;
    assert!(
        elapsed < Duration::from_secs(5),
        "Stop must unblock complete compaction summarization promptly: {elapsed:?}"
    );
    assert!(
        full_events.iter().any(|event| matches!(
            event,
            UiEvent::CompactionProgress {
                status: CompactionStatus::Cancelled,
            }
        )),
        "complete compaction reports cancelled"
    );
    harness.assert_gap_free()?;
    let events = harness.events()?;
    let starts: Vec<CompactionTrigger> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionStart { trigger, .. } => Some(*trigger),
            _ => None,
        })
        .collect();
    let ends: Vec<CompactionStatus> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionEnd { status, .. } => Some(status.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        starts,
        vec![CompactionTrigger::ManualComplete],
        "cancelled compaction logs one manual complete start"
    );
    assert_eq!(
        ends,
        vec![CompactionStatus::Cancelled],
        "cancelled compaction logs one cancelled end"
    );
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::CompactionSummary { .. })),
        "cancelled summarization commits no summary"
    );
    if let Some(pid) = worker_pid {
        assert_eq!(
            harness
                .environment()
                .runtime
                .worker_pid(harness.environment().session_id),
            Some(pid),
            "compaction Stop leaves the session's persistent worker untouched"
        );
    }
    harness.close().await?;
    // The persistent session worker is owned by the runtime; `MontyRuntime::close` discards it,
    // and this explicit reset is a defensive follow-up that must also leave no process behind.
    if let Some(pid) = worker_pid {
        harness
            .environment()
            .runtime
            .reset(harness.environment().session_id, ResetReason::AppRestart);
        assert!(
            wait_process_gone(pid, Duration::from_secs(5)).await,
            "discarded persistent worker {pid} exits"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_latency_model_discovery_unblocks_promptly() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let mut delayed = MockResponse::json(200, json!({"object": "list", "data": []}));
    delayed.chunk_delay = Duration::from_secs(30);
    environment.server().push("/v1/models", delayed);
    let discovery = ModelDiscovery::new(environment.xdg.cache_dir());
    let cache_file = discovery.cache_file();
    let request = ModelDiscoveryRequest {
        provider: ProviderId::try_new("mock")?,
        base_url: BaseUrl::parse(&environment.server().base_url())?,
        api: ApiProtocol::Responses,
    };
    let cancel = CancelToken::new();
    let fetch_cancel = cancel.clone();
    let fetch_task = tokio::spawn(async move {
        let secret = SecretString::from("offline-test-secret");
        discovery.fetch(&request, &secret, fetch_cancel).await
    });
    wait_for(
        "GET /models request captured",
        Duration::from_secs(10),
        || {
            environment
                .server()
                .captured_requests()
                .iter()
                .any(|request| request.path == "/v1/models")
        },
    )
    .await?;
    let started = Instant::now();
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(5), fetch_task)
        .await
        .map_err(|error| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("discovery did not cancel promptly: {error}"),
            )
        })??;
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "Stop must unblock GET /models discovery promptly: {elapsed:?}"
    );
    let error = result.expect_err("cancelled discovery must return an error");
    assert_eq!(
        error.kind,
        ProviderErrorKind::Cancelled,
        "discovery reports cancellation"
    );
    assert!(
        !cache_file.exists(),
        "cancelled discovery writes no capability cache"
    );
    assert!(
        environment
            .runtime
            .worker_pid(environment.session_id)
            .is_none(),
        "discovery Stop spawns no worker process"
    );
    environment.runtime.close().await;
    Ok(())
}

// --- Real SIGKILL crash recovery tests ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FaultWindow {
    AfterOuterToolCall,
    AfterNestedToolCall,
    AfterToolResult,
    AfterCompactionStart,
    AfterCompactionSummary,
    TornLine,
}

impl FaultWindow {
    fn matches(self, events: &[SessionEvent]) -> bool {
        match self {
            Self::AfterOuterToolCall => events.iter().any(|event| {
                matches!(
                    event,
                    SessionEvent::ToolCall {
                        payload: ToolCallPayload::RunCode(_),
                        ..
                    }
                )
            }),
            Self::AfterNestedToolCall => events.iter().any(|event| {
                matches!(
                    event,
                    SessionEvent::ToolCall {
                        payload: ToolCallPayload::HostTool { .. },
                        ..
                    }
                )
            }),
            Self::AfterToolResult => events
                .iter()
                .any(|event| matches!(event, SessionEvent::ToolResult { .. })),
            Self::AfterCompactionStart => events
                .iter()
                .any(|event| matches!(event, SessionEvent::CompactionStart { .. })),
            Self::AfterCompactionSummary => events
                .iter()
                .any(|event| matches!(event, SessionEvent::CompactionSummary { .. })),
            Self::TornLine => events
                .iter()
                .any(|event| matches!(event, SessionEvent::UserMessage { .. })),
        }
    }
}

#[derive(Debug, Default)]
struct FaultGate {
    window: Mutex<Option<FaultWindow>>,
}

impl FaultGate {
    fn arm(&self, window: FaultWindow) {
        *self
            .window
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(window);
    }

    fn current(&self) -> Option<FaultWindow> {
        *self
            .window
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn disarm(&self) {
        *self
            .window
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }
}

struct FaultSink {
    inner: SessionEventSink,
    gate: Arc<FaultGate>,
    ready_path: PathBuf,
    events_path: PathBuf,
}

impl EventSink for FaultSink {
    fn append_batch(&self, events: &[SessionEvent]) -> Result<Vec<Seq>, ToolError> {
        let window = self.gate.current();
        let matched = window.is_some_and(|candidate| candidate.matches(events));
        let result = self.inner.append_batch(events);
        if result.is_ok() && matched {
            self.gate.disarm();
            if window == Some(FaultWindow::TornLine) {
                let next_seq = result
                    .as_ref()
                    .ok()
                    .and_then(|seqs| seqs.last())
                    .map_or(0, |seq| seq.0.saturating_add(1));
                let fragment = format!(
                    "{{\"kind\":\"event\",\"seq\":{next_seq},\"ts\":\"2026-01-01T00:00:00Z\",\"event\":{{\"type\":\"assistant/message\",\"data\":{{\"turn_id\":\""
                );
                let mut file = OpenOptions::new()
                    .append(true)
                    .open(&self.events_path)
                    .unwrap();
                file.write_all(fragment.as_bytes()).unwrap();
                file.sync_data().unwrap();
            }
            std::fs::write(&self.ready_path, b"ready").unwrap();
            std::thread::sleep(Duration::from_secs(3600));
        }
        result
    }
}

struct CrashedChild {
    root: PathBuf,
    workspace: PathBuf,
    session_id: SessionId,
}

async fn wait_for_ready_file(path: &Path, child: &mut Child) -> HarnessResult<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        if path.exists() {
            return Ok(());
        }
        if let Some(status) = child.try_wait()? {
            return Err(io::Error::other(format!(
                "fault child exited before reaching the crash window: {status}"
            ))
            .into());
        }
        if tokio::time::Instant::now() >= deadline {
            let _ignored = child.kill();
            let _ignored = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for fault child crash window",
            )
            .into());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn spawn_and_kill_fault_child(scenario: &str) -> HarnessResult<CrashedChild> {
    let exe = std::env::current_exe()?;
    let mut child = Command::new(exe)
        .args(["--ignored", "--exact", "helper_fault_child", "--nocapture"])
        .env("HARUTAL_FAULT_SCENARIO", scenario)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("fault child stdout was not piped"))?;
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let marker_json = loop {
        line.clear();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            let _ignored = child.kill();
            let _ignored = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "fault child exited before reporting harness paths",
            )
            .into());
        }
        if let Some(rest) = line.trim_end().strip_prefix("HARUTAL_FAULT_CHILD ") {
            break rest.to_owned();
        }
    };
    let parsed: Value = match serde_json::from_str(&marker_json) {
        Ok(value) => value,
        Err(error) => {
            let _ignored = child.kill();
            let _ignored = child.wait();
            return Err(error.into());
        }
    };
    let Some(workspace) = parsed.get("workspace").and_then(Value::as_str) else {
        let _ignored = child.kill();
        let _ignored = child.wait();
        return Err(io::Error::other("fault child marker missing workspace").into());
    };
    let workspace = PathBuf::from(workspace);
    let Some(Ok(session_id)) = parsed
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::parse::<SessionId>)
    else {
        let _ignored = child.kill();
        let _ignored = child.wait();
        return Err(io::Error::other("fault child marker missing session id").into());
    };
    let Some(ready_path) = parsed.get("ready_path").and_then(Value::as_str) else {
        let _ignored = child.kill();
        let _ignored = child.wait();
        return Err(io::Error::other("fault child marker missing ready path").into());
    };
    let ready_path = PathBuf::from(ready_path);
    wait_for_ready_file(&ready_path, &mut child).await?;
    let child_pids = child_processes(child.id());
    child.kill()?;
    let _status = child.wait()?;
    let mut leaked = Vec::new();
    for pid in &child_pids {
        if !wait_process_gone(*pid, Duration::from_secs(10)).await {
            leaked.push(*pid);
        }
    }
    if !leaked.is_empty() {
        for pid in &leaked {
            let _ignored = kill(Pid::from_raw(i32::try_from(*pid).unwrap()), Signal::SIGKILL);
        }
        return Err(io::Error::other(format!(
            "orphaned child processes survived SIGKILL: {leaked:?}"
        ))
        .into());
    }
    let root = workspace
        .parent()
        .ok_or_else(|| io::Error::other("fault child workspace has no parent"))?
        .to_path_buf();
    Ok(CrashedChild {
        root,
        workspace,
        session_id,
    })
}

struct RecoveryResources {
    environment: HarnessEnvironment,
    log: JsonlLog,
    config: SessionActorConfig,
}

impl RecoveryResources {
    async fn new(crashed: &CrashedChild) -> HarnessResult<Self> {
        let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
        let child_xdg = XdgRoots::for_home(&crashed.root)?;
        let session_dir = SessionDir::for_session(&child_xdg.sessions_dir(), &crashed.session_id);
        let log = JsonlLog::for_session(&session_dir);
        let sink: Arc<dyn EventSink> = Arc::new(SessionEventSink::new(log.clone()));
        let reset_sink = Arc::new(SessionResetSink::new(crashed.session_id, Arc::clone(&sink)));
        let config = SessionActorConfig {
            session_id: crashed.session_id,
            workspace: crashed.workspace.clone(),
            xdg: child_xdg,
            config: environment.config.clone(),
            worker_binary: environment.worker_binary.clone(),
            resolver: Arc::clone(&environment.resolver) as Arc<dyn ProviderResolver>,
            llm: Arc::clone(&environment.llm) as Arc<dyn LlmClient>,
            runtime: Arc::clone(&environment.runtime) as Arc<dyn CodeRuntime>,
            clock: Arc::clone(&environment.runtime) as Arc<dyn ProgramClockPause>,
            sink,
            cancel: Arc::new(Mutex::new(CancelToken::new())),
            reset_sink,
            child_observer: None,
        };
        Ok(Self {
            environment,
            log,
            config,
        })
    }

    async fn close_runtime(&self) {
        self.environment.runtime.close().await;
    }
}

async fn accept_next_turn_after_recovery(
    resources: &RecoveryResources,
    expected_after_recovery: &[EventEnvelope],
) -> HarnessResult<(Vec<EventEnvelope>, String)> {
    let mut actor = SessionActor::new(resources.config.clone())?;
    let after_second_open = resources.log.read_valid_prefix()?.events;
    assert_eq!(
        after_second_open, expected_after_recovery,
        "repeated writer open is idempotent and appends nothing"
    );
    assert!(
        resources.environment.server().strict(),
        "post-recovery next turn uses the strict mock server"
    );
    resources.environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_after_crash", "After crash.")),
    );
    let ui = actor
        .handle(SessionCommand::SendMessage {
            text: "after crash".to_owned(),
            images: Vec::new(),
        })
        .await?;
    assert!(
        ui.iter().any(|event| matches!(
            event,
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::TurnEnd {
                    reason: TurnEndReason::Complete,
                    ..
                },
                ..
            })
        )),
        "post-recovery turn completes"
    );
    let requests = resources.environment.server().captured_requests();
    assert_eq!(requests.len(), 1, "one strict mock request after recovery");
    let body = requests[0].json()?;
    let body_text = body["input"].to_string();
    assert!(
        body_text.contains("after crash"),
        "new user message is present in the post-recovery request"
    );
    let after_turn = resources.log.read_valid_prefix()?.events;
    assert!(
        !after_turn
            .iter()
            .any(|env| matches!(env.event, SessionEvent::RequestFailed { .. })),
        "strict mock accepted the post-recovery request"
    );
    actor.close().await?;
    Ok((after_turn, body_text))
}

fn expect_marker_and_block(recovery: &[EventEnvelope], index: usize, block_id: BlockId) {
    match &recovery[index].event {
        SessionEvent::Diagnostic(SessionDiagnostic::Warning(
            DiagnosticWarning::CrashRecoveredBlock { block_id: marked },
        )) => assert_eq!(*marked, block_id, "recovery marks block {block_id:?}"),
        other => panic!("expected crash-recovered block marker, got {other:?}"),
    }
    match &recovery[index + 1].event {
        SessionEvent::BlockCompleted {
            block_id: completed,
            ..
        } => assert_eq!(
            *completed, block_id,
            "recovery completes block {block_id:?}"
        ),
        other => panic!("expected recovered block/completed, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigkill_after_outer_tool_call_recovers_interrupted_result() -> HarnessResult<()> {
    let crashed = spawn_and_kill_fault_child("outer_tool_call").await?;
    let resources = RecoveryResources::new(&crashed).await?;
    let before = resources.log.read_valid_prefix()?.events;
    let outer_call = before
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::ToolCall {
                call_id,
                payload: ToolCallPayload::RunCode(_),
                ..
            } => Some(call_id.clone()),
            _ => None,
        })
        .ok_or_else(|| io::Error::other("crash log must contain an outer tool/call"))?;
    assert!(
        !before
            .iter()
            .any(|env| matches!(env.event, SessionEvent::ToolResult { .. })),
        "outer tool/call crash window has no tool/result"
    );
    assert!(
        !before
            .iter()
            .any(|env| matches!(env.event, SessionEvent::ProgramStart { .. })),
        "outer tool/call crash window has not started the program"
    );
    let mut actor = SessionActor::new(resources.config.clone())?;
    let after_recovery = resources.log.read_valid_prefix()?.events;
    assert_eq!(
        after_recovery.len(),
        before.len() + 4,
        "recovery appends four repair events"
    );
    let recovery = &after_recovery[before.len()..];
    match &recovery[0].event {
        SessionEvent::ToolResult {
            call_id,
            outcome: ToolOutcome::Err(ToolError::Interrupted),
            duration,
        } => {
            assert_eq!(
                *call_id, outer_call,
                "recovery interrupts the unmatched outer call"
            );
            assert_eq!(
                *duration,
                Duration::ZERO,
                "synthetic interrupted result has zero duration"
            );
        }
        other => panic!("expected interrupted outer tool/result, got {other:?}"),
    }
    expect_marker_and_block(recovery, 1, BlockId::new(0));
    match &recovery[3].event {
        SessionEvent::TurnEnd { reason, .. } => {
            assert_eq!(
                *reason,
                TurnEndReason::Interrupted,
                "open turn ends interrupted"
            );
        }
        other => panic!("expected interrupted turn/end, got {other:?}"),
    }
    assert!(
        !recovery
            .iter()
            .any(|env| matches!(env.event, SessionEvent::RuntimeReset { .. })),
        "no runtime reset is needed before any program started"
    );
    actor.close().await?;
    let (_after_turn, body_text) =
        accept_next_turn_after_recovery(&resources, &after_recovery).await?;
    assert!(
        body_text.contains("INTERRUPTED"),
        "recovered interrupted result is sent to the model"
    );
    assert!(
        body_text.contains("crash me"),
        "interrupted user message remains in history"
    );
    resources.close_runtime().await;
    std::fs::remove_dir_all(&crashed.root)?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigkill_after_outer_tool_result_recovers_block_and_turn() -> HarnessResult<()> {
    let crashed = spawn_and_kill_fault_child("outer_tool_result").await?;
    let resources = RecoveryResources::new(&crashed).await?;
    let before = resources.log.read_valid_prefix()?.events;
    assert!(
        before
            .iter()
            .any(|env| matches!(env.event, SessionEvent::ToolResult { .. })),
        "outer tool/result crash window has a committed tool/result"
    );
    assert!(
        !before
            .iter()
            .any(|env| matches!(env.event, SessionEvent::BlockCompleted { .. })),
        "outer tool/result crash window has no block/completed"
    );
    assert!(
        !before
            .iter()
            .any(|env| matches!(env.event, SessionEvent::TurnEnd { .. })),
        "outer tool/result crash window leaves the turn open"
    );
    let mut actor = SessionActor::new(resources.config.clone())?;
    let after_recovery = resources.log.read_valid_prefix()?.events;
    assert_eq!(
        after_recovery.len(),
        before.len() + 4,
        "recovery appends four repair events"
    );
    let recovery = &after_recovery[before.len()..];
    expect_marker_and_block(recovery, 0, BlockId::new(0));
    match &recovery[2].event {
        SessionEvent::TurnEnd { reason, .. } => {
            assert_eq!(
                *reason,
                TurnEndReason::Interrupted,
                "open turn ends interrupted"
            );
        }
        other => panic!("expected interrupted turn/end, got {other:?}"),
    }
    match &recovery[3].event {
        SessionEvent::RuntimeReset { reason } => {
            assert_eq!(
                *reason,
                ResetReason::AppRestart,
                "prior program state is lost on restart"
            );
        }
        other => panic!("expected app_restart runtime reset, got {other:?}"),
    }
    actor.close().await?;
    let (_after_turn, body_text) =
        accept_next_turn_after_recovery(&resources, &after_recovery).await?;
    assert!(
        body_text.contains("outer-result-crash"),
        "committed tool result remains in post-recovery history"
    );
    resources.close_runtime().await;
    std::fs::remove_dir_all(&crashed.root)?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigkill_after_nested_tool_call_pair_recovers_outer_only() -> HarnessResult<()> {
    let crashed = spawn_and_kill_fault_child("nested_tool_call").await?;
    let resources = RecoveryResources::new(&crashed).await?;
    let before = resources.log.read_valid_prefix()?.events;
    let outer_call = before
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::ToolCall {
                call_id,
                payload: ToolCallPayload::RunCode(_),
                ..
            } => Some(call_id.clone()),
            _ => None,
        })
        .ok_or_else(|| io::Error::other("crash log must contain an outer tool/call"))?;
    let nested_call = before
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::ToolCall {
                call_id,
                payload: ToolCallPayload::HostTool { .. },
                ..
            } => Some(call_id.clone()),
            _ => None,
        })
        .ok_or_else(|| io::Error::other("crash log must contain a nested host tool/call"))?;
    let nested_result_call = before
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::ToolResult { call_id, .. } => Some(call_id.clone()),
            _ => None,
        })
        .ok_or_else(|| io::Error::other("nested tool/call pair has no result"))?;
    assert_eq!(
        nested_result_call, nested_call,
        "nested host tool/call and tool/result commit in one atomic batch"
    );
    assert!(
        !before.iter().any(|env| matches!(
            &env.event,
            SessionEvent::ToolResult { call_id, .. } if *call_id == outer_call
        )),
        "outer tool/result is not durable at the nested pair boundary"
    );
    let mut actor = SessionActor::new(resources.config.clone())?;
    let after_recovery = resources.log.read_valid_prefix()?.events;
    assert_eq!(
        after_recovery.len(),
        before.len() + 5,
        "recovery appends five repair events"
    );
    let recovery = &after_recovery[before.len()..];
    match &recovery[0].event {
        SessionEvent::ToolResult {
            call_id,
            outcome: ToolOutcome::Err(ToolError::Interrupted),
            ..
        } => {
            assert_eq!(
                *call_id, outer_call,
                "recovery interrupts only the outer call"
            );
            assert_ne!(*call_id, nested_call, "nested host call is left untouched");
        }
        other => panic!("expected interrupted outer tool/result, got {other:?}"),
    }
    expect_marker_and_block(recovery, 1, BlockId::new(0));
    match &recovery[2].event {
        SessionEvent::BlockCompleted { tool_results, .. } => {
            assert_eq!(
                *tool_results, 1,
                "recovered block counts only the outer result"
            );
        }
        other => panic!("expected recovered block/completed, got {other:?}"),
    }
    match &recovery[3].event {
        SessionEvent::TurnEnd { reason, .. } => {
            assert_eq!(
                *reason,
                TurnEndReason::Interrupted,
                "open turn ends interrupted"
            );
        }
        other => panic!("expected interrupted turn/end, got {other:?}"),
    }
    match &recovery[4].event {
        SessionEvent::RuntimeReset { reason } => {
            assert_eq!(
                *reason,
                ResetReason::AppRestart,
                "prior program state is lost on restart"
            );
        }
        other => panic!("expected app_restart runtime reset, got {other:?}"),
    }
    assert!(
        !recovery.iter().any(|env| matches!(
            &env.event,
            SessionEvent::ToolResult { call_id, .. } if *call_id == nested_call
        )),
        "recovery never synthesizes a result for a nested host call"
    );
    actor.close().await?;
    let (_after_turn, body_text) =
        accept_next_turn_after_recovery(&resources, &after_recovery).await?;
    assert!(
        body_text.contains("INTERRUPTED"),
        "outer interrupted result is sent to the model"
    );
    resources.close_runtime().await;
    std::fs::remove_dir_all(&crashed.root)?;
    Ok(())
}

async fn assert_mid_compaction_crash(scenario: &str) -> HarnessResult<()> {
    let crashed = spawn_and_kill_fault_child(scenario).await?;
    let resources = RecoveryResources::new(&crashed).await?;
    let before = resources.log.read_valid_prefix()?.events;
    let open_compaction = before
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::CompactionStart { compaction_id, .. }
                if !before.iter().any(|other| {
                    matches!(
                        &other.event,
                        SessionEvent::CompactionEnd {
                            compaction_id: ended,
                            ..
                        } if ended == compaction_id
                    )
                }) =>
            {
                Some(*compaction_id)
            }
            _ => None,
        })
        .ok_or_else(|| io::Error::other("crash log must contain an unclosed compaction/start"))?;
    let has_partial_summary = before.iter().any(|env| {
        matches!(
            &env.event,
            SessionEvent::CompactionSummary { compaction_id, .. } if *compaction_id == open_compaction
        )
    });
    if scenario == "compaction_summary" {
        assert!(
            has_partial_summary,
            "summary crash window persisted the partial summary"
        );
    } else {
        assert!(
            !has_partial_summary,
            "start crash window persisted no summary yet"
        );
    }
    let mut actor = SessionActor::new(resources.config.clone())?;
    let after_recovery = resources.log.read_valid_prefix()?.events;
    assert_eq!(
        after_recovery.len(),
        before.len() + 2,
        "recovery appends two repair events"
    );
    let recovery = &after_recovery[before.len()..];
    match &recovery[0].event {
        SessionEvent::CompactionEnd {
            compaction_id,
            status: CompactionStatus::Failed { error },
        } => {
            assert_eq!(
                *compaction_id, open_compaction,
                "recovery closes the open compaction"
            );
            assert_eq!(
                error, COMPACTION_RECOVERY_ERROR,
                "recovery records the standard failure text"
            );
        }
        other => panic!("expected failed compaction/end, got {other:?}"),
    }
    match &recovery[1].event {
        SessionEvent::RuntimeReset { reason } => {
            assert_eq!(
                *reason,
                ResetReason::AppRestart,
                "prior program state is lost on restart"
            );
        }
        other => panic!("expected app_restart runtime reset, got {other:?}"),
    }
    actor.close().await?;
    let (_after_turn, body_text) =
        accept_next_turn_after_recovery(&resources, &after_recovery).await?;
    assert!(
        !body_text.contains("<compacted-summary>"),
        "failed compaction summary is ignored in projection"
    );
    assert!(
        !body_text.contains("[summary b0"),
        "failed summary tag is not rendered"
    );
    resources.close_runtime().await;
    std::fs::remove_dir_all(&crashed.root)?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigkill_mid_compaction_start_recovers_failed_transaction() -> HarnessResult<()> {
    assert_mid_compaction_crash("compaction_start").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigkill_mid_compaction_summary_recovers_failed_transaction() -> HarnessResult<()> {
    assert_mid_compaction_crash("compaction_summary").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigkill_mid_jsonl_line_truncated_write_requires_explicit_repair() -> HarnessResult<()> {
    let crashed = spawn_and_kill_fault_child("torn_line").await?;
    let resources = RecoveryResources::new(&crashed).await?;
    let scan = resources.log.scan()?;
    let trailing_bytes = match &scan.trailing {
        Some(TrailingCorruption::UnterminatedFragment { bytes }) => *bytes,
        other => {
            return Err(io::Error::other(format!(
                "expected an unterminated trailing fragment, got {other:?}"
            ))
            .into());
        }
    };
    assert!(
        trailing_bytes > 0,
        "torn write leaves a non-empty unterminated trailing fragment"
    );
    let raw = std::fs::read(resources.log.path())?;
    let valid_len = usize::try_from(scan.valid_bytes)?;
    let torn_tail = raw[valid_len..].to_vec();
    assert_eq!(
        torn_tail.len() as u64,
        trailing_bytes,
        "trailing fragment bytes match the damaged tail"
    );
    assert!(
        !torn_tail.ends_with(b"\n"),
        "torn JSONL fragment is not newline-terminated"
    );
    assert!(
        matches!(
            resources.log.read_valid_prefix(),
            Err(StoreError::TruncatedLog { .. })
        ),
        "truncated log does not open as an intact valid prefix"
    );
    match SessionActor::new(resources.config.clone()) {
        Ok(mut actor) => {
            actor.close().await?;
            return Err(
                io::Error::other("truncated log must not open normally for writing").into(),
            );
        }
        Err(AgentError::Store(StoreError::TruncatedLog { .. })) => {}
        Err(other) => {
            return Err(io::Error::other(format!(
                "expected TruncatedLog writer refusal, got {other:?}"
            ))
            .into());
        }
    }
    let report = resources.log.repair_truncated_tail()?;
    assert!(
        report.repaired,
        "explicit repair truncates the damaged tail"
    );
    assert_eq!(
        report.preserved_bytes, trailing_bytes,
        "repair preserves the exact damaged tail byte count"
    );
    assert_eq!(
        report.valid_bytes, scan.valid_bytes,
        "repair truncates only to the longest valid prefix"
    );
    let artifact = report
        .preserved_artifact
        .ok_or_else(|| io::Error::other("repair must report the preserved crash artifact"))?;
    assert_eq!(
        artifact,
        resources.log.truncated_artifact_path(),
        "repair preserves the deterministic sibling artifact"
    );
    assert_eq!(
        std::fs::read(&artifact)?,
        torn_tail,
        "repair preserves damaged tail bytes byte-for-byte"
    );
    let second_repair = resources.log.repair_truncated_tail()?;
    assert!(
        !second_repair.repaired,
        "repair is idempotent on an intact log"
    );
    let before = resources.log.read_valid_prefix()?.events;
    assert!(
        before
            .iter()
            .any(|env| matches!(env.event, SessionEvent::TurnStart { .. })),
        "valid prefix contains the crashed open turn"
    );
    assert!(
        !before
            .iter()
            .any(|env| matches!(env.event, SessionEvent::TurnEnd { .. })),
        "valid prefix has no turn/end before recovery"
    );
    let mut actor = SessionActor::new(resources.config.clone())?;
    let after_recovery = resources.log.read_valid_prefix()?.events;
    assert_eq!(
        after_recovery.len(),
        before.len() + 1,
        "recovery appends one interrupted turn end"
    );
    match &after_recovery[before.len()].event {
        SessionEvent::TurnEnd { reason, .. } => {
            assert_eq!(
                *reason,
                TurnEndReason::Interrupted,
                "open turn ends interrupted"
            );
        }
        other => panic!("expected interrupted turn/end, got {other:?}"),
    }
    actor.close().await?;
    let (_after_turn, body_text) =
        accept_next_turn_after_recovery(&resources, &after_recovery).await?;
    assert!(
        body_text.contains("crash me"),
        "pre-crash user message remains in history"
    );
    resources.close_runtime().await;
    std::fs::remove_dir_all(&crashed.root)?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn defect_monty_runtime_close_leaves_session_worker_alive() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_defect",
            "call_defect",
            "fc_defect",
            "return \"x\"",
            1000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_defect_done", "Done.")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let ui = harness.send_message("Run a program", Vec::new()).await?;
    let events = harness.events()?;
    assert!(
        events.iter().any(|env| matches!(
            &env.event,
            SessionEvent::TurnEnd {
                reason: TurnEndReason::Complete,
                ..
            }
        )),
        "initial program turn completes; ui={ui:?}"
    );
    let pid = wait_for_worker_pid(harness.environment()).await?;
    harness.close().await?;
    assert!(
        wait_process_gone(pid, Duration::from_secs(2)).await,
        "MontyRuntime::close must terminate session worker {pid}"
    );
    Ok(())
}

#[ignore = "child process helper spawned by fault injection SIGKILL tests"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn helper_fault_child() -> HarnessResult<()> {
    let scenario = std::env::var("HARUTAL_FAULT_SCENARIO")?;
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let mut compaction = false;
    let window = match scenario.as_str() {
        "outer_tool_call" => {
            environment.server().push(
                "/v1/responses",
                MockResponse::sse(&tool_call_sse(
                    "resp_crash",
                    "call_outer",
                    "fc_outer",
                    "return \"outer-crash\"",
                    1000,
                )),
            );
            FaultWindow::AfterOuterToolCall
        }
        "outer_tool_result" => {
            environment.server().push(
                "/v1/responses",
                MockResponse::sse(&tool_call_sse(
                    "resp_crash",
                    "call_outer",
                    "fc_outer",
                    "return \"outer-result-crash\"",
                    1000,
                )),
            );
            FaultWindow::AfterToolResult
        }
        "nested_tool_call" => {
            std::fs::write(
                environment.workspace.join("marker.txt"),
                "fault-marker-content",
            )?;
            environment.server().push(
                "/v1/responses",
                MockResponse::sse(&tool_call_sse(
                    "resp_crash",
                    "call_outer",
                    "fc_outer",
                    "res = await tools.fs.read(path=\"marker.txt\")\nreturn \"nested-done\"",
                    1000,
                )),
            );
            FaultWindow::AfterNestedToolCall
        }
        "compaction_start" | "compaction_summary" => {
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
                MockResponse::sse(&final_text_sse("resp_summary", "M")),
            );
            compaction = true;
            if scenario == "compaction_start" {
                FaultWindow::AfterCompactionStart
            } else {
                FaultWindow::AfterCompactionSummary
            }
        }
        "torn_line" => {
            environment.server().push(
                "/v1/responses",
                MockResponse::sse(&final_text_sse("resp_unused", "Unused.")),
            );
            FaultWindow::TornLine
        }
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unexpected fault scenario {other}"),
            )
            .into());
        }
    };
    let events_path = environment.session_dir.events_path();
    let ready_path = events_path
        .parent()
        .ok_or_else(|| io::Error::other("session events path has no parent"))?
        .join("fault.ready");
    let gate = Arc::new(FaultGate::default());
    let sink: Arc<dyn EventSink> = Arc::new(FaultSink {
        inner: SessionEventSink::new(JsonlLog::for_session(&environment.session_dir)),
        gate: Arc::clone(&gate),
        ready_path: ready_path.clone(),
        events_path: events_path.clone(),
    });
    let mut config = environment.actor_config();
    config.sink = Arc::clone(&sink);
    config.reset_sink = Arc::new(SessionResetSink::new(
        environment.session_id,
        Arc::clone(&sink),
    ));
    let marker = json!({
        "workspace": environment.workspace.to_string_lossy(),
        "session_id": environment.session_id.to_string(),
        "events_path": events_path.to_string_lossy(),
        "ready_path": ready_path.to_string_lossy(),
    });
    {
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout, "HARUTAL_FAULT_CHILD {marker}")?;
        stdout.flush()?;
    }
    let mut actor = SessionActor::new(config)?;
    if compaction {
        let _ = actor
            .handle(SessionCommand::SendMessage {
                text: "Build two blocks".to_owned(),
                images: Vec::new(),
            })
            .await?;
        gate.arm(window);
        let _ = actor.handle(SessionCommand::FullCompaction).await?;
    } else {
        gate.arm(window);
        let _ = actor
            .handle(SessionCommand::SendMessage {
                text: "crash me".to_owned(),
                images: Vec::new(),
            })
            .await?;
    }
    Ok(())
}
