//! Behavioral compaction suites A and B over the real actor, store, Monty runtime, and strict
//! loopback provider: spans, recall, image drops, head absorption, AGENTS refresh, reminders,
//! validation rejections, and crash recovery.

#[expect(
    dead_code,
    reason = "shared Wave 0 harness exposes helpers used by later behavioral suites"
)]
mod common;

use std::collections::BTreeMap;
use std::io::{self, BufRead as _, BufReader, Write as _};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{
    ActorHarness, CrashEventSink, CrashWindow, HarnessEnvironment, HarnessOptions, HarnessResult,
};
use harutal_agent::compaction::validate::{dropped_tool_result_placeholder, image_placeholder};
use harutal_agent::protocol::{UiEvent, UserImageAttachment};
use harutal_agent::tools::pipeline::EventSink;
use harutal_agent::{
    ProgramClockPause, SessionActor, SessionActorConfig, SessionCommand,
    SessionCommandHandler as _, SessionResetSink,
};
use harutal_config::schema::ResponseState;
use harutal_config::xdg::XdgRoots;
use harutal_core::compaction::ContextStats;
use harutal_core::content::{ImageRef, UserContentPart};
use harutal_core::error::{CompactionError, DiagnosticWarning, SessionDiagnostic, ToolError};
use harutal_core::events::{
    CompactionStatus, CompactionTrigger, EventEnvelope, PruneAction, ReminderTier, ResetReason,
    SessionEvent, ToolOutcome, ToolResultPayload, TurnEndReason,
};
use harutal_core::ids::{BlockId, BlockRange, CallId, Seq, SessionId, Sha256Digest};
use harutal_core::tools::{ContextRecallOutput, HostToolOutput};
use harutal_core::traits::{CancelToken, CodeRuntime, LlmClient};
use harutal_llm::ProviderResolver;
use harutal_llm::test_support::MockResponse;
use harutal_store::fs::SessionDir;
use harutal_store::jsonl::JsonlLog;
use harutal_store::recovery::COMPACTION_RECOVERY_ERROR;
use serde_json::{Value, json};

const EFFECTIVE_INPUT_DEFAULT: u64 = 869_952;
const SOFT_INPUT: u64 = 400_000;
const HARD_INPUT: u64 = 500_000;

fn sse_frame(event: &str, data: &Value) -> String {
    format!(
        r#"event: {event}
data: {data}

"#
    )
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

fn final_text_sse(response_id: &str, text: &str) -> String {
    final_text_sse_with_usage(response_id, text, 2_000)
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

fn stateful_options() -> HarnessOptions {
    HarnessOptions {
        response_state: ResponseState::Stateful,
        ..HarnessOptions::default()
    }
}

fn write_file(dir: &Path, name: &str, content: &str) -> HarnessResult<()> {
    std::fs::write(dir.join(name), content)?;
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

fn compaction_prunes(events: &[EventEnvelope]) -> Vec<(Seq, PruneAction)> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionPrune {
                target_seq, action, ..
            } => Some((*target_seq, action.clone())),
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

fn user_image_ref(events: &[EventEnvelope], text: &str) -> Option<ImageRef> {
    events.iter().find_map(|env| match &env.event {
        SessionEvent::UserMessage { content, .. } if user_text(content) == text => {
            content.iter().find_map(|part| match part {
                UserContentPart::Image(image) => Some(image.clone()),
                UserContentPart::Text { .. } => None,
            })
        }
        _ => None,
    })
}

fn input_json(body: &Value) -> String {
    body.get("input").map(Value::to_string).unwrap_or_default()
}

fn escaped_fragment(text: &str) -> String {
    let quoted = serde_json::to_string(text).unwrap_or_default();
    let mut chars = quoted.chars();
    let _ = chars.next();
    let _ = chars.next_back();
    chars.collect()
}

fn request_occurrences(body: &Value, needle: &str) -> usize {
    input_json(body).matches(needle).count()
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

fn assert_strict_success(
    harness: &ActorHarness<SessionActor>,
    expected_requests: usize,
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
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::RequestFailed { .. })),
        "strict mock accepted every request with HTTP 200"
    );
    harness.request_json()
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

struct CrashedChild {
    root: PathBuf,
    workspace: PathBuf,
    session_id: SessionId,
}

async fn wait_for_child_event(
    events_path: &Path,
    marker: &str,
    child: &mut Child,
) -> HarnessResult<()> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(text) = std::fs::read_to_string(events_path)
            && text.contains(marker)
        {
            return Ok(());
        }
        if let Some(status) = child.try_wait()? {
            return Err(
                io::Error::other(format!("crash child exited before {marker}: {status}")).into(),
            );
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("timed out waiting for crash child event {marker}"),
            )
            .into());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn spawn_and_kill_crash_child(window: &str, marker: &str) -> HarnessResult<CrashedChild> {
    let exe = std::env::current_exe()?;
    let mut child = Command::new(exe)
        .args([
            "--ignored",
            "--exact",
            "helper_crash_during_compaction_child",
            "--nocapture",
        ])
        .env("HARUTAL_AB_CHILD_WINDOW", window)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("crash child stdout was not piped"))?;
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
                "crash child exited before reporting its harness paths",
            )
            .into());
        }
        if let Some(rest) = line.trim_end().strip_prefix("HARUTAL_AB_CHILD ") {
            break rest.to_owned();
        }
    };
    let parsed: Value = serde_json::from_str(&marker_json)?;
    let workspace = PathBuf::from(
        parsed
            .get("workspace")
            .and_then(Value::as_str)
            .ok_or_else(|| io::Error::other("crash child marker missing workspace"))?,
    );
    let session_id_text = parsed
        .get("session_id")
        .and_then(Value::as_str)
        .ok_or_else(|| io::Error::other("crash child marker missing session id"))?;
    let session_id: SessionId = session_id_text.parse().map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid session id: {error}"),
        )
    })?;
    let events_path = parsed
        .get("events_path")
        .and_then(Value::as_str)
        .ok_or_else(|| io::Error::other("crash child marker missing events path"))?;
    wait_for_child_event(Path::new(events_path), marker, &mut child).await?;
    child.kill()?;
    let _status = child.wait()?;
    let root = workspace
        .parent()
        .ok_or_else(|| io::Error::other("crash child workspace has no parent"))?
        .to_path_buf();
    Ok(CrashedChild {
        root,
        workspace,
        session_id,
    })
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a1_multi_step_compact_recall_and_merge() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    write_file(
        &environment.workspace,
        "a1-marker.txt",
        "b1-exact-line-a1c4",
    )?;
    let marker = "b1-exact-line-a1c4";
    let first_summary = "Summary of b0-b2: exploration complete.";
    let second_summary = "Merged b0-b6 summary after recall.";
    let programs = [
        r#"return "step-b0""#.to_owned(),
        r#"res = await tools.fs.read(path="a1-marker.txt")
return res["content"]"#
            .to_owned(),
        r#"return "step-b2""#.to_owned(),
        r#"res = await tools.context.compact(ranges=[{"from": "block 0", "to": "block 2", "remove_block": True, "summary": "Summary of b0-b2: exploration complete."}])
return res"#
            .to_owned(),
        r#"recalled = await tools.context.recall(block_id="block 1")
return recalled["text"]"#
            .to_owned(),
        r#"return "continued-after-recall""#.to_owned(),
        r#"return "step-b6""#.to_owned(),
        r#"res = await tools.context.compact(ranges=[{"from": "block 0", "to": "block 6", "remove_block": True, "summary": "Merged b0-b6 summary after recall."}])
return res"#
            .to_owned(),
    ];
    for (index, program) in programs.iter().enumerate() {
        let input_tokens = 1_000 + 100 * u64::try_from(index).unwrap_or(0);
        environment.server().push(
            "/v1/responses",
            MockResponse::sse(&tool_call_sse(
                &format!("resp_step_{index}"),
                &format!("call_run_{index}"),
                &format!("fc_{index}"),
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
        .send_message("Implement feature A1", Vec::new())
        .await?;
    assert_turn_complete(&ui_events, "a1 turn");
    harness.assert_gap_free()?;
    let bodies = assert_strict_success(&harness, 9)?;
    let events = harness.events()?;
    assert_eq!(
        turn_end_reasons(&events),
        vec![TurnEndReason::Complete],
        "one completed turn"
    );
    let blocks = block_seqs(&events);
    assert_eq!(blocks.len(), 9, "blocks b0 through b8");
    assert_eq!(
        compaction_starts(&events),
        vec![
            CompactionTrigger::ModelBlocks,
            CompactionTrigger::ModelBlocks
        ],
        "two model compaction transactions"
    );
    assert_eq!(
        compaction_ends(&events),
        vec![CompactionStatus::Ok, CompactionStatus::Ok],
        "both transactions commit ok"
    );
    let summaries = summary_records(&events);
    assert_eq!(summaries.len(), 2, "first summary and merged summary");
    let s1 = &summaries[0];
    assert_eq!(
        s1.block_range,
        BlockRange::new(BlockId::new(0), BlockId::new(2))?,
        "first summary covers b0 through b2"
    );
    assert_eq!(
        s1.anchor_seq,
        blocks[&BlockId::new(0)].0,
        "first summary anchors at b0"
    );
    assert_eq!(s1.text, first_summary, "first summary text");
    assert_eq!(
        s1.chars,
        u64::try_from(first_summary.chars().count()).unwrap(),
        "first summary exact char count"
    );
    for block_id in 0..=2 {
        let (first, last) = blocks[&BlockId::new(block_id)];
        for value in first.0..=last.0 {
            assert!(
                s1.shadowed_seqs.contains(&Seq(value)),
                "first summary closure contains block b{block_id} seq {value}"
            );
        }
    }
    let s2 = &summaries[1];
    assert_eq!(
        s2.block_range,
        BlockRange::new(BlockId::new(0), BlockId::new(6))?,
        "merged summary covers b0 through b6"
    );
    assert_eq!(
        s2.anchor_seq,
        blocks[&BlockId::new(0)].0,
        "merged summary anchors at b0"
    );
    assert_eq!(s2.text, second_summary, "merged summary text");
    assert_eq!(
        s2.chars,
        u64::try_from(second_summary.chars().count()).unwrap(),
        "merged summary exact char count"
    );
    assert!(
        s2.shadowed_seqs.contains(&s1.event_seq),
        "merged summary shadows S1 event seq"
    );
    assert!(
        s2.shadowed_seqs.contains(&s1.anchor_seq),
        "merged summary shadows S1 anchor seq"
    );
    for seq in &s1.shadowed_seqs {
        assert!(
            s2.shadowed_seqs.contains(seq),
            "merged summary shadows S1 closure seq {}",
            seq.0
        );
    }
    for block_id in 3..=6 {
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
                s2.shadowed_seqs.contains(&seq),
                "merged summary closure contains block b{block_id} seq {value}"
            );
        }
    }
    assert!(
        s2.event_seq.0 > s1.event_seq.0,
        "merged summary commits after first summary"
    );
    let original = outer_run_code_result(&events, "call_run_1")
        .ok_or_else(|| io::Error::other("b1 outer result present"))?;
    assert!(
        original.contains(marker),
        "original b1 result remains in events.jsonl"
    );
    let compact_stats = context_compact_stats(&events);
    assert_eq!(
        compact_stats.len(),
        2,
        "both model context.compact calls succeeded"
    );
    assert_eq!(
        compact_stats[0].summaries.count, 1,
        "first compaction has one summary"
    );
    assert_eq!(
        compact_stats[0].summaries.chars, s1.chars,
        "first compaction summary chars"
    );
    assert_eq!(
        compact_stats[0].last_input_tokens, None,
        "compaction clears cached input tokens"
    );
    assert_eq!(
        compact_stats[0].compactable.count, 0,
        "first compaction leaves no live block at call time"
    );
    assert_eq!(
        compact_stats[1].summaries.count, 1,
        "merge compaction has one summary"
    );
    assert_eq!(
        compact_stats[1].summaries.chars, s2.chars,
        "merge compaction summary chars"
    );
    assert_eq!(
        compact_stats[1].last_input_tokens, None,
        "merge clears cached input tokens"
    );
    assert_eq!(
        compact_stats[1].compactable.count, 0,
        "merge leaves no live block at call time"
    );
    let recalls = context_recall_outputs(&events);
    assert_eq!(recalls.len(), 1, "one context.recall result");
    assert_eq!(recalls[0].block_id, BlockId::new(1), "recall names b1");
    assert!(
        recalls[0].text.contains(marker),
        "recall returns the original b1 text"
    );
    let recall_outer = outer_run_code_result(&events, "call_run_4")
        .ok_or_else(|| io::Error::other("recall outer result present"))?;
    assert!(
        recall_outer.contains(marker),
        "recall step outer result carries the marker"
    );
    assert!(
        input_json(&bodies[3]).contains(marker),
        "marker visible before compaction"
    );
    assert!(
        !input_json(&bodies[4]).contains(marker),
        "after compacting b0..b2 the next request omits b1 content"
    );
    assert!(
        input_json(&bodies[4]).contains("<compacted-summary>"),
        "summary wrapper present"
    );
    assert!(
        input_json(&bodies[4]).contains(first_summary),
        "first summary text present"
    );
    assert!(
        input_json(&bodies[4]).contains("[summary block 0–2]"),
        "first summary tag present"
    );
    assert!(
        input_json(&bodies[4]).contains("Implement feature A1"),
        "protected active user message remains"
    );
    assert!(
        input_json(&bodies[5]).contains(marker),
        "recall result reaches the next request"
    );
    assert!(
        input_json(&bodies[8]).contains(second_summary),
        "merged summary replaces first summary"
    );
    assert!(
        input_json(&bodies[8]).contains("[summary block 0–6]"),
        "merged summary tag present"
    );
    assert!(
        !input_json(&bodies[8]).contains("[summary block 0–2]"),
        "old summary tag is superseded"
    );
    assert!(
        !input_json(&bodies[8]).contains(marker),
        "b3..b6 including recall block are folded into merged summary"
    );
    assert!(
        input_json(&bodies[8]).contains("Implement feature A1"),
        "active user message remains after merge"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a2_drop_tool_results_placeholder_and_recall() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    write_file(
        &environment.workspace,
        "a2-marker.txt",
        "a2-original-result-marker-7d91",
    )?;
    let marker = "a2-original-result-marker-7d91";
    let programs = [
        r#"res = await tools.fs.read(path="a2-marker.txt")
return res["content"]"#
            .to_owned(),
        r#"res = await tools.context.compact(ranges=[{"from": "block 0", "to": "block 0", "drop_tool_results": True}])
return res"#
            .to_owned(),
        r#"recalled = await tools.context.recall(block_id="block 0")
return recalled["text"]"#
            .to_owned(),
    ];
    for (index, program) in programs.iter().enumerate() {
        environment.server().push(
            "/v1/responses",
            MockResponse::sse(&tool_call_sse(
                &format!("resp_a2_{index}"),
                &format!("call_run_{index}"),
                &format!("fc_a2_{index}"),
                program,
                1_000,
            )),
        );
    }
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_a2_final", "A2 done.")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let ui_events = harness
        .send_message("Drop tool results A2", Vec::new())
        .await?;
    assert_turn_complete(&ui_events, "a2 turn");
    harness.assert_gap_free()?;
    let bodies = assert_strict_success(&harness, 4)?;
    let events = harness.events()?;
    assert_eq!(
        compaction_starts(&events),
        vec![CompactionTrigger::ModelBlocks],
        "one drop transaction"
    );
    assert_eq!(
        compaction_ends(&events),
        vec![CompactionStatus::Ok],
        "drop transaction commits ok"
    );
    assert!(
        summary_records(&events).is_empty(),
        "no summary for drop-only compaction"
    );
    let outer_result_seq = events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::ToolResult {
                call_id,
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { .. }),
                ..
            } if call_id.as_ref() == "call_run_0" => Some(env.seq),
            _ => None,
        })
        .ok_or_else(|| io::Error::other("b0 outer result event present"))?;
    let expected_placeholder = dropped_tool_result_placeholder(
        BlockId::new(0),
        &CallId::try_new("call_run_0".to_owned()).unwrap(),
        outer_result_seq,
    );
    let prunes = compaction_prunes(&events);
    assert_eq!(prunes.len(), 1, "one dropped tool result prune");
    assert_eq!(
        prunes[0].0, outer_result_seq,
        "prune targets the b0 outer result seq"
    );
    match &prunes[0].1 {
        PruneAction::ToolResultsDropped {
            block_id,
            replacement_text,
        } => {
            assert_eq!(*block_id, BlockId::new(0), "prune names block b0");
            assert_eq!(
                replacement_text, &expected_placeholder,
                "placeholder names block, call, seq, and recall"
            );
        }
        PruneAction::ImagesDropped { .. } => {
            panic!("expected ToolResultsDropped, got ImagesDropped")
        }
    }
    assert!(
        input_json(&bodies[1]).contains(marker),
        "original result visible before drop"
    );
    let after_drop = input_json(&bodies[2]);
    assert!(
        after_drop.contains(&escaped_fragment(&expected_placeholder)),
        "placeholder present after drop"
    );
    assert!(
        after_drop.contains("context.recall"),
        "placeholder points to recall"
    );
    assert!(
        !after_drop.contains(marker),
        "original result absent from the request"
    );
    assert!(
        !after_drop.contains("[block 0]"),
        "dropped result has no block footer"
    );
    assert!(
        input_json(&bodies[3]).contains(marker),
        "recall result reaches the next request"
    );
    let recalls = context_recall_outputs(&events);
    assert_eq!(recalls.len(), 1, "one context.recall result");
    assert_eq!(recalls[0].block_id, BlockId::new(0), "recall names b0");
    assert!(
        recalls[0].text.contains(marker),
        "recall returns the original result from the log"
    );
    let original = outer_run_code_result(&events, "call_run_0")
        .ok_or_else(|| io::Error::other("b0 original result present"))?;
    assert!(
        original.contains(marker),
        "original result remains in events.jsonl"
    );
    let stats = context_compact_stats(&events);
    assert_eq!(stats.len(), 1, "one context.compact result");
    assert_eq!(
        stats[0].last_input_tokens, None,
        "drop clears cached input tokens"
    );
    assert_eq!(stats[0].summaries.count, 0, "drop creates no summary");
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a3_drop_images_before_removed_completed_block() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let tool_programs = [
        r#"return "A3-B0-CONTENT""#.to_owned(),
        r#"return "A3-B1-CONTENT""#.to_owned(),
        r#"res = await tools.context.compact(ranges=[{"from": "block 1", "to": "block 1", "remove_block": True, "summary": "S b1"}])
return res"#
            .to_owned(),
        r#"res = await tools.context.compact(drop_images_before="block 1")
return res"#
            .to_owned(),
    ];
    for (index, program) in tool_programs.iter().enumerate() {
        environment.server().push(
            "/v1/responses",
            MockResponse::sse(&tool_call_sse(
                &format!("resp_a3_{index}"),
                &format!("call_a3_{index}"),
                &format!("fc_a3_{index}"),
                program,
                1_000,
            )),
        );
        if index == 1 {
            environment.server().push(
                "/v1/responses",
                MockResponse::sse(&final_text_sse("resp_a3_t1", "A3 turn one done")),
            );
        }
    }
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_a3_t2", "A3 turn two done")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let turn1 = harness
        .send_message("U1-A3", vec![image_attachment("a3-a.png", png(2, 2))])
        .await?;
    assert_turn_complete(&turn1, "a3 turn one");
    let turn2 = harness
        .send_message("U2-A3", vec![image_attachment("a3-b.png", png(3, 3))])
        .await?;
    assert_turn_complete(&turn2, "a3 turn two");
    harness.assert_gap_free()?;
    let bodies = assert_strict_success(&harness, 6)?;
    let events = harness.events()?;
    assert_eq!(
        turn_end_reasons(&events),
        vec![TurnEndReason::Complete, TurnEndReason::Complete],
        "both turns complete"
    );
    let blocks = block_seqs(&events);
    assert_eq!(blocks.len(), 6, "blocks b0 through b5");
    let u1 =
        user_message_seq(&events, "U1-A3").ok_or_else(|| io::Error::other("u1 message present"))?;
    let u2 =
        user_message_seq(&events, "U2-A3").ok_or_else(|| io::Error::other("u2 message present"))?;
    let summaries = summary_records(&events);
    assert_eq!(summaries.len(), 1, "one remove summary");
    assert_eq!(
        summaries[0].block_range,
        BlockRange::new(BlockId::new(1), BlockId::new(1))?,
        "summary covers removed block b1"
    );
    assert_eq!(
        summaries[0].anchor_seq,
        blocks[&BlockId::new(1)].0,
        "summary anchors at b1"
    );
    assert!(summaries[0].text == "S b1", "summary text");
    assert!(
        !summaries[0].shadowed_seqs.contains(&u1),
        "u1 is not shadowed"
    );
    assert!(
        !summaries[0].shadowed_seqs.contains(&u2),
        "u2 is not shadowed"
    );
    assert_eq!(
        compaction_starts(&events),
        vec![
            CompactionTrigger::ModelBlocks,
            CompactionTrigger::ModelBlocks
        ],
        "remove and image drop are separate transactions"
    );
    assert_eq!(
        compaction_ends(&events),
        vec![CompactionStatus::Ok, CompactionStatus::Ok],
        "both transactions commit ok"
    );
    let prunes = compaction_prunes(&events);
    assert_eq!(prunes.len(), 1, "one image drop prune");
    assert_eq!(prunes[0].0, u1, "prune targets u1 image message");
    let image_a = user_image_ref(&events, "U1-A3")
        .ok_or_else(|| io::Error::other("u1 image reference present"))?;
    let expected_replacement = vec![
        UserContentPart::Text {
            text: "U1-A3".to_owned(),
        },
        UserContentPart::Text {
            text: image_placeholder(&image_a),
        },
    ];
    match &prunes[0].1 {
        PruneAction::ImagesDropped { replacement } => {
            assert_eq!(
                replacement, &expected_replacement,
                "dropped image replacement preserves text and names the image"
            );
        }
        PruneAction::ToolResultsDropped { .. } => {
            panic!("expected ImagesDropped, got ToolResultsDropped")
        }
    }
    assert_eq!(
        count_input_images(&bodies[3]),
        2,
        "turn two starts with both user images"
    );
    assert_eq!(
        count_input_images(&bodies[4]),
        2,
        "remove b1 leaves images unchanged"
    );
    let after_drop = input_json(&bodies[5]);
    assert_eq!(
        count_input_images(&bodies[5]),
        1,
        "u1 image is dropped while u2 image remains"
    );
    assert!(
        after_drop.contains(&image_placeholder(&image_a)),
        "u1 image placeholder appears in the next request"
    );
    assert!(after_drop.contains("U1-A3"), "u1 text remains");
    assert!(after_drop.contains("U2-A3"), "u2 text remains");
    assert!(
        after_drop.contains("[summary block 1]"),
        "b1 summary remains visible"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a4_drop_images_before_active_after_cancelled_turn() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a4_0",
            "call_a4_0",
            "fc_a4_0",
            r#"return "A4-B0-CONTENT""#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_a4_t1", "A4 turn one done")),
    );
    let partial = sse_frame(
        "response.output_text.delta",
        &json!({
            "type": "response.output_text.delta",
            "item_id": "msg_slow",
            "output_index": 0,
            "delta": "Partial",
        }),
    );
    let completed = sse_frame(
        "response.completed",
        &json!({
            "type": "response.completed",
            "response": {"id": "resp_a4_slow", "status": "completed"},
        }),
    );
    let mut slow = MockResponse::sse(&format!("{partial}{completed}"));
    slow.chunk_delay = Duration::from_millis(1_000);
    environment.server().push("/v1/responses", slow);
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a4_2",
            "call_a4_2",
            "fc_a4_2",
            r#"res = await tools.context.compact(drop_images_before="active")
return res"#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_a4_t3", "A4 turn three done")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let turn1 = harness
        .send_message("U1-A4", vec![image_attachment("a4-a.png", png(2, 2))])
        .await?;
    assert_turn_complete(&turn1, "a4 turn one");
    let stop_future = async {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if harness.captured_requests().len() >= 3 {
                break;
            }
            assert!(Instant::now() < deadline, "turn two request was captured");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        harness.stop().await
    };
    let (turn2_result, stop_result) = tokio::join!(
        harness.send_message("U2-A4", vec![image_attachment("a4-b.png", png(3, 3))]),
        stop_future
    );
    let turn2 = turn2_result?;
    assert!(
        stop_result?.is_empty(),
        "stop command returns no immediate events"
    );
    assert!(
        turn2.iter().any(|event| matches!(
            event,
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::TurnEnd {
                    reason: TurnEndReason::Cancelled,
                    ..
                },
                ..
            })
        )),
        "turn two is cancelled mid-stream"
    );
    let turn3 = harness
        .send_message("U3-A4", vec![image_attachment("a4-c.png", png(4, 4))])
        .await?;
    assert_turn_complete(&turn3, "a4 turn three");
    harness.assert_gap_free()?;
    let bodies = assert_strict_success(&harness, 5)?;
    let events = harness.events()?;
    assert_eq!(
        turn_end_reasons(&events),
        vec![
            TurnEndReason::Complete,
            TurnEndReason::Cancelled,
            TurnEndReason::Complete,
        ],
        "complete, cancelled, complete turns"
    );
    let blocks = block_seqs(&events);
    assert_eq!(blocks.len(), 4, "cancelled turn created no block");
    assert!(
        blocks.keys().all(|block_id| block_id.0 <= 3),
        "blocks are b0 through b3 only"
    );
    let u1 =
        user_message_seq(&events, "U1-A4").ok_or_else(|| io::Error::other("u1 message present"))?;
    let u2 =
        user_message_seq(&events, "U2-A4").ok_or_else(|| io::Error::other("u2 message present"))?;
    let u3 =
        user_message_seq(&events, "U3-A4").ok_or_else(|| io::Error::other("u3 message present"))?;
    let prunes = compaction_prunes(&events);
    assert_eq!(prunes.len(), 2, "two older images are dropped");
    assert_eq!(prunes[0].0, u1, "first prune targets u1");
    assert_eq!(prunes[1].0, u2, "second prune targets cancelled turn u2");
    let image_a = user_image_ref(&events, "U1-A4")
        .ok_or_else(|| io::Error::other("u1 image reference present"))?;
    let image_b = user_image_ref(&events, "U2-A4")
        .ok_or_else(|| io::Error::other("u2 image reference present"))?;
    let expected_u1 = vec![
        UserContentPart::Text {
            text: "U1-A4".to_owned(),
        },
        UserContentPart::Text {
            text: image_placeholder(&image_a),
        },
    ];
    let expected_u2 = vec![
        UserContentPart::Text {
            text: "U2-A4".to_owned(),
        },
        UserContentPart::Text {
            text: image_placeholder(&image_b),
        },
    ];
    match &prunes[0].1 {
        PruneAction::ImagesDropped { replacement } => {
            assert_eq!(replacement, &expected_u1, "u1 image replacement");
        }
        PruneAction::ToolResultsDropped { .. } => {
            panic!("expected ImagesDropped, got ToolResultsDropped")
        }
    }
    match &prunes[1].1 {
        PruneAction::ImagesDropped { replacement } => {
            assert_eq!(replacement, &expected_u2, "u2 image replacement");
        }
        PruneAction::ToolResultsDropped { .. } => {
            panic!("expected ImagesDropped, got ToolResultsDropped")
        }
    }
    assert!(
        !prunes.iter().any(|(seq, _)| *seq == u3),
        "active user image is protected"
    );
    assert_eq!(
        compaction_starts(&events),
        vec![CompactionTrigger::ModelBlocks],
        "one image drop transaction"
    );
    assert_eq!(
        compaction_ends(&events),
        vec![CompactionStatus::Ok],
        "image drop commits ok"
    );
    assert_eq!(
        count_input_images(&bodies[3]),
        3,
        "turn three starts with three user images"
    );
    assert_eq!(
        count_input_images(&bodies[4]),
        1,
        "only the active user image remains"
    );
    let after_drop = input_json(&bodies[4]);
    assert!(
        after_drop.contains(&image_placeholder(&image_a)),
        "u1 image placeholder present"
    );
    assert!(
        after_drop.contains(&image_placeholder(&image_b)),
        "cancelled turn image placeholder present"
    );
    assert!(after_drop.contains("U1-A4"), "u1 text remains");
    assert!(after_drop.contains("U2-A4"), "u2 text remains");
    assert!(after_drop.contains("U3-A4"), "u3 text remains");
    assert!(
        !after_drop.contains("<compacted-summary>"),
        "image drop creates no summary"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a5_head_absorption_iff_b0_and_agents_refresh() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    write_file(&environment.workspace, "AGENTS.md", "AGENTS-A5-V1")?;
    write_file(&environment.workspace, "a5-b0.txt", "A5-B0-UNIQUE-CONTENT")?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a5_0",
            "call_a5_0",
            "fc_a5_0",
            r#"res = await tools.fs.read(path="a5-b0.txt")
return res["content"]"#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a5_1",
            "call_a5_1",
            "fc_a5_1",
            r#"return "A5-B1-CONTENT""#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_a5_t1", "A5 turn one done")),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a5_3",
            "call_a5_3",
            "fc_a5_3",
            r#"res = await tools.context.compact(ranges=[{"from": "block 1", "to": "block 1", "remove_block": True, "summary": "S b1"}])
return res"#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a5_4",
            "call_a5_4",
            "fc_a5_4",
            r#"res = await tools.context.compact(ranges=[{"from": "block 0", "to": "block 0", "drop_tool_results": True}])
return res"#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a5_5",
            "call_a5_5",
            "fc_a5_5",
            r#"res = await tools.context.compact(ranges=[{"from": "block 0", "to": "block 1", "remove_block": True, "summary": "S head"}])
return res"#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_a5_t2", "A5 turn two done")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let turn1 = harness.send_message("U1-A5-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn1, "a5 turn one");
    write_file(
        harness.environment().workspace.as_path(),
        "AGENTS.md",
        "AGENTS-A5-V2",
    )?;
    let turn2 = harness.send_message("U2-A5-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn2, "a5 turn two");
    harness.assert_gap_free()?;
    let bodies = assert_strict_success(&harness, 7)?;
    let events = harness.events()?;
    let snapshots: Vec<(Seq, Sha256Digest, Vec<PathBuf>, String)> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::InstructionsSnapshot {
                sha256,
                files,
                text,
            } => Some((env.seq, *sha256, files.clone(), text.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        snapshots.len(),
        2,
        "initial v1 snapshot and refreshed v2 snapshot"
    );
    assert_eq!(
        snapshots[0].1,
        Sha256Digest::from_bytes(snapshots[0].3.as_bytes()),
        "v1 snapshot digest matches its text"
    );
    assert!(
        snapshots[0].3.contains("AGENTS-A5-V1"),
        "initial snapshot carries v1"
    );
    assert!(
        snapshots[0]
            .2
            .iter()
            .any(|path| path.ends_with("AGENTS.md")),
        "snapshot lists the AGENTS file"
    );
    assert_eq!(
        snapshots[1].1,
        Sha256Digest::from_bytes(snapshots[1].3.as_bytes()),
        "v2 snapshot digest matches its text"
    );
    assert!(
        snapshots[1].3.contains("AGENTS-A5-V2"),
        "refreshed snapshot carries v2"
    );
    let system_messages = events
        .iter()
        .filter(|env| matches!(env.event, SessionEvent::SystemMessage { .. }))
        .count();
    assert_eq!(system_messages, 1, "system prompt never changes");
    let first_input = bodies[0]["input"][0]["content"][0]["text"]
        .as_str()
        .ok_or_else(|| io::Error::other("first request user text present"))?;
    assert!(
        first_input.starts_with("<project-instructions>"),
        "project instructions lead the first input after system and tools"
    );
    assert!(
        first_input.contains("AGENTS-A5-V1"),
        "first input carries pinned v1"
    );
    let instructions = bodies[0]["instructions"]
        .as_str()
        .ok_or_else(|| io::Error::other("system prompt string present"))?;
    assert!(
        !instructions.contains("AGENTS-A5-V1"),
        "AGENTS is not inside the system prompt"
    );
    assert!(
        bodies[0]["tools"].is_array(),
        "tools are present before the instructions item"
    );
    assert!(
        input_json(&bodies[3]).contains("AGENTS-A5-V1"),
        "turn two still uses pinned v1 after disk edit"
    );
    assert!(
        !input_json(&bodies[3]).contains("AGENTS-A5-V2"),
        "v2 is not loaded before head replacement"
    );
    assert!(
        input_json(&bodies[4]).contains("[summary block 1]"),
        "range from b1 creates summary without head absorption"
    );
    assert!(
        input_json(&bodies[4]).contains("U1-A5-MARKER"),
        "u1 remains unshadowed when from is not b0"
    );
    assert!(
        input_json(&bodies[4]).contains("AGENTS-A5-V1"),
        "v1 remains pinned after non-head compaction"
    );
    let expected_placeholder = dropped_tool_result_placeholder(
        BlockId::new(0),
        &CallId::try_new("call_a5_0".to_owned()).unwrap(),
        events
            .iter()
            .find_map(|env| match &env.event {
                SessionEvent::ToolResult {
                    call_id,
                    outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { .. }),
                    ..
                } if call_id.as_ref() == "call_a5_0" => Some(env.seq),
                _ => None,
            })
            .ok_or_else(|| io::Error::other("b0 outer result seq present"))?,
    );
    assert!(
        input_json(&bodies[5]).contains(&escaped_fragment(&expected_placeholder)),
        "drop-only from b0 creates no summary and drops the result"
    );
    assert!(
        !input_json(&bodies[5]).contains("A5-B0-UNIQUE-CONTENT"),
        "dropped b0 result content is absent"
    );
    assert!(
        input_json(&bodies[5]).contains("U1-A5-MARKER"),
        "drop-only from b0 does not absorb the leading user message"
    );
    assert!(
        input_json(&bodies[5]).contains("AGENTS-A5-V1"),
        "drop-only does not refresh AGENTS"
    );
    assert!(
        !input_json(&bodies[5]).contains("AGENTS-A5-V2"),
        "v2 still not loaded before head removal"
    );
    let summaries = summary_records(&events);
    assert_eq!(
        summaries.len(),
        2,
        "two summaries: b1 and head-absorbing b0..b1"
    );
    assert_eq!(
        summaries[0].block_range,
        BlockRange::new(BlockId::new(1), BlockId::new(1))?,
        "first summary covers b1"
    );
    assert_eq!(
        summaries[1].block_range,
        BlockRange::new(BlockId::new(0), BlockId::new(1))?,
        "head summary covers b0..b1"
    );
    let u1_seq = user_message_seq(&events, "U1-A5-MARKER")
        .ok_or_else(|| io::Error::other("u1 message present"))?;
    assert_eq!(
        summaries[1].anchor_seq, u1_seq,
        "head absorption anchors at u1"
    );
    assert!(
        summaries[1].shadowed_seqs.contains(&u1_seq),
        "head summary shadows u1"
    );
    let s1 = &summaries[0];
    assert!(
        summaries[1].shadowed_seqs.contains(&s1.event_seq),
        "head summary shadows S1 event seq"
    );
    assert!(
        summaries[1].shadowed_seqs.contains(&s1.anchor_seq),
        "head summary shadows S1 anchor seq"
    );
    for seq in &s1.shadowed_seqs {
        assert!(
            summaries[1].shadowed_seqs.contains(seq),
            "head summary shadows S1 closure seq {}",
            seq.0
        );
    }
    let ends = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionEnd {
                status: CompactionStatus::Ok,
                ..
            } => Some(env.seq),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(ends.len(), 3, "three committed compaction transactions");
    assert!(
        snapshots[1].0.0 > ends[2].0,
        "v2 snapshot is appended after the head compaction commits"
    );
    let after_head = input_json(&bodies[6]);
    assert!(
        after_head.contains("AGENTS-A5-V2"),
        "next request renders v2"
    );
    assert!(
        !after_head.contains("AGENTS-A5-V1"),
        "v1 is no longer rendered"
    );
    assert!(
        after_head.contains("[summary block 0–1]"),
        "consolidated head summary tag present"
    );
    assert!(
        !after_head.contains("[summary block 1]"),
        "old S1 tag is superseded"
    );
    assert!(
        !after_head.contains("U1-A5-MARKER"),
        "absorbed u1 no longer appears standalone"
    );
    assert!(
        after_head.contains("U2-A5-MARKER"),
        "active user message remains"
    );
    let prompt_shas: Vec<Sha256Digest> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::RequestHeader { origin, .. } => Some(origin.prompt_sha256),
            _ => None,
        })
        .collect();
    assert_eq!(prompt_shas.len(), 7, "one origin per request");
    assert!(
        prompt_shas.iter().all(|sha| *sha == prompt_shas[0]),
        "prompt_sha256 is unchanged by AGENTS refresh"
    );
    harness.close().await?;
    Ok(())
}

struct ReminderRecord {
    tier: ReminderTier,
    message: String,
    input_tokens: u64,
    effective_input_tokens: u64,
    compactable_count: u32,
    compactable_chars: u64,
    summaries_count: u32,
    summaries_chars: u64,
    images_count: u32,
}

fn reminder_records(events: &[EventEnvelope]) -> Vec<ReminderRecord> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionReminder {
                tier,
                message,
                input_tokens,
                effective_input_tokens,
                images,
                compactable,
                summaries,
                memory: _,
            } => Some(ReminderRecord {
                tier: *tier,
                message: message.clone(),
                input_tokens: *input_tokens,
                effective_input_tokens: *effective_input_tokens,
                compactable_count: compactable.count,
                compactable_chars: compactable.chars,
                summaries_count: summaries.count,
                summaries_chars: summaries.chars,
                images_count: images.count,
            }),
            _ => None,
        })
        .collect()
}

fn completed_block_chars(events: &[EventEnvelope]) -> Vec<u64> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::BlockCompleted { chars, .. } => Some(*chars),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a6_separated_non_overlapping_ranges_are_atomic() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a6_0",
            "call_a6_0",
            "fc_a6_0",
            r#"return "A6-B0-CONTENT""#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a6_1",
            "call_a6_1",
            "fc_a6_1",
            r#"return "A6-B1-CONTENT""#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_a6_t1", "A6 turn one done")),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a6_3",
            "call_a6_3",
            "fc_a6_3",
            r#"return "A6-B3-CONTENT""#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a6_4",
            "call_a6_4",
            "fc_a6_4",
            r#"res = await tools.context.compact(ranges=[{"from": "block 0", "to": "block 0", "remove_block": True, "summary": "A6-LEFT"}, {"from": "block 3", "to": "block 3", "remove_block": True, "summary": "A6-RIGHT"}])
return res"#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_a6_t2", "A6 turn two done")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let turn1 = harness.send_message("U1-A6-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn1, "a6 turn one");
    let turn2 = harness.send_message("U2-A6-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn2, "a6 turn two");
    harness.assert_gap_free()?;
    let bodies = assert_strict_success(&harness, 6)?;
    let events = harness.events()?;
    assert_eq!(
        turn_end_reasons(&events),
        vec![TurnEndReason::Complete, TurnEndReason::Complete],
        "both turns complete"
    );
    let blocks = block_seqs(&events);
    assert_eq!(blocks.len(), 6, "blocks b0 through b5");
    let u1 = user_message_seq(&events, "U1-A6-MARKER")
        .ok_or_else(|| io::Error::other("u1 message present"))?;
    let u2 = user_message_seq(&events, "U2-A6-MARKER")
        .ok_or_else(|| io::Error::other("u2 message present"))?;
    assert_eq!(
        compaction_starts(&events),
        vec![CompactionTrigger::ModelBlocks],
        "one atomic batch transaction"
    );
    assert_eq!(
        compaction_ends(&events),
        vec![CompactionStatus::Ok],
        "batch commits ok"
    );
    assert!(compaction_prunes(&events).is_empty(), "no prune events");
    let summaries = summary_records(&events);
    assert_eq!(summaries.len(), 2, "two summaries in one transaction");
    assert_eq!(
        summaries[0].block_range,
        BlockRange::new(BlockId::new(0), BlockId::new(0))?,
        "left summary covers b0"
    );
    assert_eq!(
        summaries[0].anchor_seq, u1,
        "left summary absorbs u1 and anchors at it"
    );
    assert!(
        summaries[0].shadowed_seqs.contains(&u1),
        "left summary shadows u1"
    );
    assert!(
        !summaries[0].shadowed_seqs.contains(&u2),
        "left summary does not cross active u2"
    );
    assert_eq!(
        summaries[1].block_range,
        BlockRange::new(BlockId::new(3), BlockId::new(3))?,
        "right summary covers b3"
    );
    assert_eq!(
        summaries[1].anchor_seq,
        blocks[&BlockId::new(3)].0,
        "right summary anchors at b3"
    );
    assert!(
        !summaries[1].shadowed_seqs.contains(&u2),
        "right summary does not shadow active u2"
    );
    let stats = context_compact_stats(&events);
    assert_eq!(stats.len(), 1, "one context.compact result");
    assert_eq!(
        stats[0].summaries.count, 2,
        "stats expose two live summaries"
    );
    assert_eq!(
        stats[0].compactable.count, 2,
        "untouched b1 and b2 remain live"
    );
    assert_eq!(
        stats[0].last_input_tokens, None,
        "batch clears cached input tokens"
    );
    let final_request = input_json(&bodies[5]);
    assert!(final_request.contains("A6-LEFT"), "left summary present");
    assert!(final_request.contains("A6-RIGHT"), "right summary present");
    assert!(
        final_request.contains("[summary block 0]"),
        "left summary tag present"
    );
    assert!(
        final_request.contains("[summary block 3]"),
        "right summary tag present"
    );
    assert!(
        !final_request.contains("A6-B0-CONTENT"),
        "b0 content is folded"
    );
    assert!(
        !final_request.contains("A6-B3-CONTENT"),
        "b3 content is folded"
    );
    assert!(
        final_request.contains("A6-B1-CONTENT"),
        "untouched b1 remains"
    );
    assert!(
        !final_request.contains("U1-A6-MARKER"),
        "absorbed u1 is not standalone"
    );
    assert!(final_request.contains("U2-A6-MARKER"), "active u2 remains");
    let left_at = final_request
        .find("A6-LEFT")
        .ok_or_else(|| io::Error::other("left summary position present"))?;
    let u2_at = final_request
        .find("U2-A6-MARKER")
        .ok_or_else(|| io::Error::other("u2 position present"))?;
    let right_at = final_request
        .find("A6-RIGHT")
        .ok_or_else(|| io::Error::other("right summary position present"))?;
    assert!(
        left_at < u2_at && u2_at < right_at,
        "summaries stay on their respective sides of the protected user message"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a7_stateless_reminder_repeats_only_after_the_token_interval() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a7_0",
            "call_a7_0",
            "fc_a7_0",
            r#"return "A7-B0-CONTENT""#,
            SOFT_INPUT,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a7_1",
            "call_a7_1",
            "fc_a7_1",
            r#"return "A7-B1-CONTENT""#,
            SOFT_INPUT,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse_with_usage(
            "resp_a7_final",
            "A7 done.",
            SOFT_INPUT,
        )),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let ui_events = harness.send_message("A7 reminder work", Vec::new()).await?;
    assert_turn_complete(&ui_events, "a7 turn");
    harness.assert_gap_free()?;
    let bodies = assert_strict_success(&harness, 3)?;
    let events = harness.events()?;
    let needle = "Context usage is 400000 of 1000000 context tokens";
    let reminders = reminder_records(&events);
    assert_eq!(
        reminders.len(),
        1,
        "stateless reminders repeat only after the configured token interval"
    );
    for reminder in &reminders {
        assert_eq!(reminder.tier, ReminderTier::Soft, "soft tier reminder");
        assert_eq!(
            reminder.input_tokens, SOFT_INPUT,
            "exact provider input tokens"
        );
        assert_eq!(
            reminder.effective_input_tokens, EFFECTIVE_INPUT_DEFAULT,
            "exact effective input budget"
        );
        assert_eq!(reminder.summaries_count, 0, "no live summaries");
        assert_eq!(reminder.summaries_chars, 0, "zero summary chars");
        assert_eq!(reminder.images_count, 0, "no projected images");
        assert!(
            reminder.message.contains(needle),
            "reminder text records exact usage"
        );
    }
    let block_chars = completed_block_chars(&events);
    assert_eq!(block_chars.len(), 3, "three completed blocks");
    assert_eq!(reminders[0].compactable_count, 1, "reminder sees b0");
    assert_eq!(
        reminders[0].compactable_chars, block_chars[0],
        "reminder compactable chars equal b0 chars"
    );
    // The final-text step ends the turn: its discarded reminder tail is neither logged nor
    // marked delivered, so only the one due step that continues the turn emits a reminder.
    assert!(
        compaction_starts(&events).is_empty(),
        "reminders trigger no compaction"
    );
    assert!(
        summary_records(&events).is_empty(),
        "reminders create no summary"
    );
    assert_eq!(
        request_occurrences(&bodies[0], needle),
        0,
        "first request has no reminder before usage is known"
    );
    assert_eq!(
        request_occurrences(&bodies[1], needle),
        1,
        "second request carries exactly the current soft reminder"
    );
    assert_eq!(
        request_occurrences(&bodies[2], needle),
        0,
        "third request omits the reminder because the tier did not rise and the input did not grow by the interval"
    );
    let second_input = bodies[1]["input"]
        .as_array()
        .ok_or_else(|| io::Error::other("second request input array"))?;
    let second_last = second_input
        .last()
        .ok_or_else(|| io::Error::other("second request last item"))?;
    assert_eq!(
        second_last["type"],
        json!("function_call_output"),
        "reminder is suffixed to the trailing tool result"
    );
    let second_output = second_last["output"]
        .as_str()
        .ok_or_else(|| io::Error::other("second tool output string"))?;
    assert!(
        second_output.contains("[block 0]"),
        "frozen footer precedes the reminder"
    );
    assert!(
        second_output.contains("<harutal-runtime>"),
        "reminder uses runtime tag"
    );
    assert!(
        second_output.contains(needle),
        "reminder text suffixed after footer"
    );
    let third_input = bodies[2]["input"]
        .as_array()
        .ok_or_else(|| io::Error::other("third request input array"))?;
    let third_last = third_input
        .last()
        .ok_or_else(|| io::Error::other("third request last item"))?;
    assert_eq!(
        third_last["type"],
        json!("function_call_output"),
        "third tool result stays at the tail"
    );
    let third_output = third_last["output"]
        .as_str()
        .ok_or_else(|| io::Error::other("third tool output string"))?;
    assert!(third_output.contains("[block 1]"), "b1 footer present");
    assert!(
        !third_output.contains(needle),
        "third request does not repeat the reminder"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a8_stateful_reminders_transition_only() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(stateful_options()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a8_0",
            "call_a8_0",
            "fc_a8_0",
            r#"return "A8-B0-CONTENT""#,
            SOFT_INPUT,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a8_1",
            "call_a8_1",
            "fc_a8_1",
            r#"return "A8-B1-CONTENT""#,
            SOFT_INPUT,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a8_2",
            "call_a8_2",
            "fc_a8_2",
            r#"return "A8-B2-CONTENT""#,
            HARD_INPUT,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse_with_usage(
            "resp_a8_final",
            "A8 done.",
            HARD_INPUT,
        )),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let ui_events = harness.send_message("A8 stateful work", Vec::new()).await?;
    assert_turn_complete(&ui_events, "a8 turn");
    harness.assert_gap_free()?;
    let bodies = assert_strict_success(&harness, 4)?;
    let events = harness.events()?;
    let soft_needle = "Context usage is 400000 of 1000000 context tokens";
    let hard_needle = "Context usage is 500000 of 1000000 context tokens";
    let reminders = reminder_records(&events);
    assert_eq!(
        reminders.len(),
        2,
        "only tier transitions deliver reminders"
    );
    assert_eq!(
        reminders[0].tier,
        ReminderTier::Soft,
        "first delivery is soft"
    );
    assert_eq!(reminders[0].input_tokens, SOFT_INPUT, "soft input tokens");
    assert_eq!(reminders[0].compactable_count, 1, "soft reminder sees b0");
    assert_eq!(
        reminders[1].tier,
        ReminderTier::Hard,
        "second delivery is hard"
    );
    assert_eq!(reminders[1].input_tokens, HARD_INPUT, "hard input tokens");
    assert_eq!(
        reminders[1].compactable_count, 3,
        "hard reminder sees b0..b2"
    );
    for reminder in &reminders {
        assert_eq!(
            reminder.effective_input_tokens, EFFECTIVE_INPUT_DEFAULT,
            "exact effective input budget"
        );
    }
    let chain_ids: Vec<_> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::ResponseChain { chain_id, .. } => Some(*chain_id),
            _ => None,
        })
        .collect();
    assert_eq!(
        chain_ids.len(),
        4,
        "one chain advance per completed response"
    );
    assert!(
        chain_ids.iter().all(|chain_id| *chain_id == chain_ids[0]),
        "continuation keeps one chain id"
    );
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::ResponseChainReset { .. })),
        "no chain reset occurred"
    );
    assert!(
        bodies[0].get("previous_response_id").is_none(),
        "first request starts a chain"
    );
    assert_eq!(
        request_occurrences(&bodies[0], soft_needle),
        0,
        "first request has no reminder"
    );
    assert_eq!(
        bodies[1]["previous_response_id"],
        json!("resp_a8_0"),
        "second request continues the chain"
    );
    assert_eq!(
        request_occurrences(&bodies[1], soft_needle),
        1,
        "soft transition delivered once"
    );
    assert_eq!(
        bodies[2]["previous_response_id"],
        json!("resp_a8_1"),
        "third request continues the chain"
    );
    assert_eq!(
        request_occurrences(&bodies[2], "Context usage is"),
        0,
        "unchanged soft tier is not repeated"
    );
    assert_eq!(
        bodies[3]["previous_response_id"],
        json!("resp_a8_2"),
        "fourth request continues the chain"
    );
    assert_eq!(
        request_occurrences(&bodies[3], hard_needle),
        1,
        "hard transition delivered once"
    );
    assert_eq!(
        request_occurrences(&bodies[3], soft_needle),
        0,
        "old soft reminder is not repeated"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a9_settings_change_keeps_agents_pin_until_head_refresh() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    write_file(&environment.workspace, "AGENTS.md", "AGENTS-A9-V1")?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a9_0",
            "call_a9_0",
            "fc_a9_0",
            r#"return "A9-B0-CONTENT""#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_a9_t1", "A9 turn one done")),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a9_2",
            "call_a9_2",
            "fc_a9_2",
            r#"return "A9-B2-CONTENT""#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a9_3",
            "call_a9_3",
            "fc_a9_3",
            r#"res = await tools.context.compact(ranges=[{"from": "block 0", "to": "block 0", "remove_block": True, "summary": "A9 head summary"}])
return res"#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_a9_4",
            "call_a9_4",
            "fc_a9_4",
            r#"out = []
try:
    await tools.context.compact(ranges=[{"from": "block 0", "to": "block 0", "remove_block": True, "summary": "A9 head summary"}])
except Exception as err:
    out.append(str(err))
return out"#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_a9_t2", "A9 turn two done")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let turn1 = harness.send_message("U1-A9-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn1, "a9 turn one");
    write_file(
        harness.environment().workspace.as_path(),
        "AGENTS.md",
        "AGENTS-A9-V2",
    )?;
    let mut updated = harness.environment().config.clone();
    updated.agent.system_prompt = "A9 settings system prompt".to_owned();
    updated.validate()?;
    harness.update_settings(updated).await?;
    let turn2 = harness.send_message("U2-A9-MARKER", Vec::new()).await?;
    assert_turn_complete(&turn2, "a9 turn two");
    harness.assert_gap_free()?;
    let bodies = assert_strict_success(&harness, 6)?;
    let events = harness.events()?;
    assert_eq!(
        turn_end_reasons(&events),
        vec![TurnEndReason::Complete, TurnEndReason::Complete],
        "both turns complete"
    );
    let snapshots: Vec<(Seq, Sha256Digest, Vec<PathBuf>, String)> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::InstructionsSnapshot {
                sha256,
                files,
                text,
            } => Some((env.seq, *sha256, files.clone(), text.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        snapshots.len(),
        2,
        "v1 pin and v2 refresh after settings change"
    );
    assert_eq!(
        snapshots[0].1,
        Sha256Digest::from_bytes(snapshots[0].3.as_bytes()),
        "v1 snapshot digest matches text"
    );
    assert!(
        snapshots[0].3.contains("AGENTS-A9-V1"),
        "initial v1 snapshot"
    );
    assert_eq!(
        snapshots[1].1,
        Sha256Digest::from_bytes(snapshots[1].3.as_bytes()),
        "v2 snapshot digest matches text"
    );
    assert!(
        snapshots[1].3.contains("AGENTS-A9-V2"),
        "refreshed v2 snapshot"
    );
    let system_texts: Vec<String> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::SystemMessage { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        system_texts.len(),
        2,
        "settings change appends a new system message"
    );
    assert!(
        system_texts[1].contains("A9 settings system prompt"),
        "new system prompt rendered"
    );
    let prompt_shas: Vec<Sha256Digest> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::RequestHeader { origin, .. } => Some(origin.prompt_sha256),
            _ => None,
        })
        .collect();
    assert_eq!(prompt_shas.len(), 6, "one origin per request");
    assert!(
        prompt_shas[0] == prompt_shas[1],
        "turn one keeps one prompt digest"
    );
    assert!(
        prompt_shas[2..].iter().all(|sha| *sha == prompt_shas[2]),
        "turn two keeps the new prompt digest"
    );
    assert!(
        prompt_shas[2] != prompt_shas[0],
        "settings change updates prompt_sha256"
    );
    let instructions = bodies[2]["instructions"]
        .as_str()
        .ok_or_else(|| io::Error::other("settings system prompt string present"))?;
    assert!(
        instructions.contains("A9 settings system prompt"),
        "next request uses the updated system prompt"
    );
    assert!(
        input_json(&bodies[2]).contains("AGENTS-A9-V1"),
        "settings change keeps the pinned v1 instructions"
    );
    assert!(
        !input_json(&bodies[2]).contains("AGENTS-A9-V2"),
        "settings change does not load v2 from disk"
    );
    let summaries = summary_records(&events);
    assert_eq!(summaries.len(), 1, "one head summary");
    assert_eq!(
        summaries[0].block_range,
        BlockRange::new(BlockId::new(0), BlockId::new(0))?,
        "head summary covers b0"
    );
    let u1 = user_message_seq(&events, "U1-A9-MARKER")
        .ok_or_else(|| io::Error::other("u1 message present"))?;
    assert_eq!(
        summaries[0].anchor_seq, u1,
        "head summary absorbs and anchors at u1"
    );
    assert!(
        summaries[0].shadowed_seqs.contains(&u1),
        "head summary shadows u1"
    );
    let ends: Vec<Seq> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionEnd {
                status: CompactionStatus::Ok,
                ..
            } => Some(env.seq),
            _ => None,
        })
        .collect();
    assert_eq!(ends.len(), 1, "one committed head compaction");
    assert!(
        snapshots[1].0.0 > ends[0].0,
        "v2 snapshot appended after compaction/end ok"
    );
    let after_head = input_json(&bodies[4]);
    assert!(
        after_head.contains("AGENTS-A9-V2"),
        "head replacement renders v2"
    );
    assert!(
        !after_head.contains("AGENTS-A9-V1"),
        "v1 is no longer rendered"
    );
    assert!(
        after_head.contains("[summary block 0]"),
        "head summary tag present"
    );
    assert!(
        after_head.contains("U2-A9-MARKER"),
        "active user message remains"
    );
    assert!(
        !after_head.contains("U1-A9-MARKER"),
        "absorbed u1 is not standalone"
    );
    let errors = compaction_error_events(&events);
    assert_eq!(
        errors.len(),
        1,
        "rejected head compaction returns one error"
    );
    match &errors[0].1 {
        CompactionError::SummaryNotSmaller {
            summary_chars,
            span_chars,
        } => {
            assert_eq!(*summary_chars, 15, "proposed summary length");
            assert_eq!(*span_chars, 15, "removed summary span length");
        }
        other => panic!("expected SummaryNotSmaller, got {other:?}"),
    }
    assert_eq!(
        compaction_starts(&events).len(),
        1,
        "rejected compaction appends no start"
    );
    assert_eq!(
        compaction_ends(&events).len(),
        1,
        "rejected compaction appends no end"
    );
    assert_eq!(
        events
            .iter()
            .filter(|env| matches!(env.event, SessionEvent::InstructionsSnapshot { .. }))
            .count(),
        2,
        "rejected compaction never refreshes AGENTS"
    );
    let after_rejection = input_json(&bodies[5]);
    assert!(
        after_rejection.contains("AGENTS-A9-V2"),
        "v2 remains rendered"
    );
    assert!(!after_rejection.contains("AGENTS-A9-V1"), "v1 stays absent");
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b1_unknown_reversed_uncompleted_and_in_flight_ranges() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(stateful_options()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_b1_0",
            "call_run_0",
            "fc_b1_0",
            r#"return "B1-B0-CONTENT""#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_b1_1",
            "call_run_1",
            "fc_b1_1",
            r#"return "B1-B1-CONTENT""#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_b1_2",
            "call_run_2",
            "fc_b1_2",
            r#"out = []
try:
    await tools.context.compact(ranges=[{"from": "block 99", "to": "block 99", "remove_block": True, "summary": "S"}])
except Exception as err:
    out.append(str(err))
try:
    await tools.context.compact(ranges=[{"from": "block 1", "to": "block 0", "remove_block": True, "summary": "S"}])
except Exception as err:
    out.append(str(err))
try:
    await tools.context.compact(ranges=[{"from": "block 0", "to": "block 2", "remove_block": True, "summary": "S"}])
except Exception as err:
    out.append(str(err))
return out"#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_b1_final", "B1 done.")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let ui_events = harness
        .send_message("B1 validation work", Vec::new())
        .await?;
    assert_turn_complete(&ui_events, "b1 turn");
    harness.assert_gap_free()?;
    let bodies = assert_strict_success(&harness, 4)?;
    let events = harness.events()?;
    assert_eq!(
        turn_end_reasons(&events),
        vec![TurnEndReason::Complete],
        "turn completes"
    );
    let errors = compaction_error_events(&events);
    assert_eq!(errors.len(), 3, "three rejected compaction calls");
    match &errors[0].1 {
        CompactionError::UnknownBlock { block_id } => {
            assert_eq!(block_id, "block 99", "unknown endpoint rejected");
        }
        other => panic!("expected UnknownBlock, got {other:?}"),
    }
    match &errors[1].1 {
        CompactionError::InvalidRange { reason } => {
            assert!(
                reason.contains("after"),
                "reversed range reports order failure"
            );
        }
        other => panic!("expected InvalidRange, got {other:?}"),
    }
    match &errors[2].1 {
        CompactionError::UnknownBlock { block_id } => {
            assert_eq!(
                block_id, "block 2",
                "in-flight block endpoint is not completed"
            );
        }
        other => panic!("expected UnknownBlock for in-flight block, got {other:?}"),
    }
    let program_result = outer_run_code_result(&events, "call_run_2")
        .ok_or_else(|| io::Error::other("b1 validation program result present"))?;
    assert_eq!(
        program_result.matches("UNKNOWN_BLOCK").count(),
        2,
        "program catches two UNKNOWN_BLOCK errors"
    );
    assert!(
        program_result.contains("INVALID_RANGE"),
        "program catches the reversed-range error"
    );
    assert!(
        compaction_starts(&events).is_empty(),
        "no compaction/start for rejected calls"
    );
    assert!(
        compaction_ends(&events).is_empty(),
        "no compaction/end for rejected calls"
    );
    assert!(summary_records(&events).is_empty(), "no summaries appended");
    assert!(compaction_prunes(&events).is_empty(), "no prunes appended");
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.event, SessionEvent::ResponseChainReset { .. })),
        "rejected calls reset no stateful chain"
    );
    let chain_ids: Vec<_> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::ResponseChain { chain_id, .. } => Some(*chain_id),
            _ => None,
        })
        .collect();
    assert_eq!(chain_ids.len(), 4, "four chain advances");
    assert!(
        chain_ids.iter().all(|chain_id| *chain_id == chain_ids[0]),
        "one continuous chain"
    );
    assert!(
        bodies[0].get("previous_response_id").is_none(),
        "first request starts chain"
    );
    assert_eq!(
        bodies[1]["previous_response_id"],
        json!("resp_b1_0"),
        "second request continues chain"
    );
    assert_eq!(
        bodies[2]["previous_response_id"],
        json!("resp_b1_1"),
        "third request continues chain"
    );
    assert_eq!(
        bodies[3]["previous_response_id"],
        json!("resp_b1_2"),
        "request after rejected calls still reuses previous_response_id"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b2_overlapping_and_partial_summary_ranges_with_guidance() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let programs = [
        r#"return "B2-B0-CONTENT""#.to_owned(),
        r#"return "B2-B1-CONTENT""#.to_owned(),
        r#"return "B2-B2-CONTENT""#.to_owned(),
        r#"return "B2-B3-CONTENT""#.to_owned(),
        r#"return "B2-B4-CONTENT""#.to_owned(),
        r#"res = await tools.context.compact(ranges=[{"from": "block 1", "to": "block 2", "remove_block": True, "summary": "S1 b1-b2"}])
return res"#
            .to_owned(),
        r#"out = []
try:
    await tools.context.compact(ranges=[{"from": "block 0", "to": "block 1", "remove_block": True, "summary": "bad left"}])
except Exception as err:
    out.append(str(err))
try:
    await tools.context.compact(ranges=[{"from": "block 2", "to": "block 3", "remove_block": True, "summary": "bad right"}])
except Exception as err:
    out.append(str(err))
try:
    await tools.context.compact(ranges=[{"from": "block 0", "to": "block 3", "remove_block": True, "summary": "overlap one"}, {"from": "block 3", "to": "block 4", "remove_block": True, "summary": "overlap two"}])
except Exception as err:
    out.append(str(err))
return out"#
            .to_owned(),
        r#"res = await tools.context.compact(ranges=[{"from": "block 1", "to": "block 3", "remove_block": True, "summary": "S2 merged b1-b3"}])
return res"#
            .to_owned(),
    ];
    for (index, program) in programs.iter().enumerate() {
        environment.server().push(
            "/v1/responses",
            MockResponse::sse(&tool_call_sse(
                &format!("resp_b2_{index}"),
                &format!("call_b2_{index}"),
                &format!("fc_b2_{index}"),
                program,
                1_000,
            )),
        );
    }
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_b2_final", "B2 done.")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let ui_events = harness
        .send_message("B2 summary merge work", Vec::new())
        .await?;
    assert_turn_complete(&ui_events, "b2 turn");
    harness.assert_gap_free()?;
    let bodies = assert_strict_success(&harness, 9)?;
    let events = harness.events()?;
    let blocks = block_seqs(&events);
    assert_eq!(blocks.len(), 9, "blocks b0 through b8");
    let errors = compaction_error_events(&events);
    assert_eq!(errors.len(), 3, "three rejected calls in the invalid step");
    let conflict = BlockRange::new(BlockId::new(1), BlockId::new(2))?;
    for (_, error) in &errors[..2] {
        match error {
            CompactionError::PartialSummaryOverlap { conflict: actual } => {
                assert_eq!(*actual, conflict, "conflict names the live summary range");
            }
            other => panic!("expected PartialSummaryOverlap, got {other:?}"),
        }
        assert!(
            error
                .to_string()
                .contains("start at the summary's start or after its end"),
            "guidance tells the model where to start"
        );
    }
    match &errors[2].1 {
        CompactionError::InvalidRange { reason } => {
            assert!(reason.contains("overlap"), "overlapping batch rejected");
        }
        other => panic!("expected InvalidRange, got {other:?}"),
    }
    let start_seqs: Vec<Seq> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionStart { .. } => Some(env.seq),
            _ => None,
        })
        .collect();
    let end_seqs: Vec<Seq> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionEnd { .. } => Some(env.seq),
            _ => None,
        })
        .collect();
    assert_eq!(start_seqs.len(), 2, "only two accepted transactions start");
    assert_eq!(end_seqs.len(), 2, "only two accepted transactions end");
    assert!(
        errors[0].0.0 > end_seqs[0].0,
        "rejected batch appends nothing after S1 commits"
    );
    assert!(
        errors[2].0.0 < start_seqs[1].0,
        "valid merge starts only after the rejected calls"
    );
    let summaries = summary_records(&events);
    assert_eq!(summaries.len(), 2, "S1 and merged S2");
    let s1 = &summaries[0];
    assert_eq!(s1.block_range, conflict, "S1 covers b1..b2");
    assert_eq!(
        s1.anchor_seq,
        blocks[&BlockId::new(1)].0,
        "S1 anchors at b1"
    );
    assert_eq!(s1.text, "S1 b1-b2", "S1 text");
    assert_eq!(s1.chars, 8, "S1 char count");
    let s2 = &summaries[1];
    assert_eq!(
        s2.block_range,
        BlockRange::new(BlockId::new(1), BlockId::new(3))?,
        "S2 covers b1..b3"
    );
    assert_eq!(
        s2.anchor_seq,
        blocks[&BlockId::new(1)].0,
        "S2 anchors at b1"
    );
    assert_eq!(s2.text, "S2 merged b1-b3", "S2 text");
    assert_eq!(
        s2.chars,
        u64::try_from("S2 merged b1-b3".chars().count()).unwrap(),
        "S2 char count"
    );
    assert!(
        s2.shadowed_seqs.contains(&s1.event_seq),
        "S2 shadows S1 event seq"
    );
    assert!(
        s2.shadowed_seqs.contains(&s1.anchor_seq),
        "S2 shadows S1 anchor seq"
    );
    for seq in &s1.shadowed_seqs {
        assert!(
            s2.shadowed_seqs.contains(seq),
            "S2 shadows S1 closure seq {}",
            seq.0
        );
    }
    let b3_first = blocks[&BlockId::new(3)].0;
    let b3_last = blocks[&BlockId::new(3)].1;
    for value in b3_first.0..=b3_last.0 {
        assert!(
            s2.shadowed_seqs.contains(&Seq(value)),
            "S2 shadows block b3 seq {value}"
        );
    }
    assert!(
        input_json(&bodies[6]).contains("[summary block 1–2]"),
        "request after S1 shows the S1 tag"
    );
    assert!(
        input_json(&bodies[7]).contains("[summary block 1–2]"),
        "rejected batch leaves projection unchanged"
    );
    assert!(
        !input_json(&bodies[7]).contains("[summary block 1–3]"),
        "rejected merge is not projected"
    );
    let final_request = input_json(&bodies[8]);
    assert!(
        final_request.contains("S2 merged b1-b3"),
        "merged summary text present"
    );
    assert!(
        final_request.contains("[summary block 1–3]"),
        "merged summary tag present"
    );
    assert!(
        !final_request.contains("[summary block 1–2]"),
        "S1 tag is superseded"
    );
    assert!(final_request.contains("B2-B0-CONTENT"), "b0 remains live");
    assert!(final_request.contains("B2-B4-CONTENT"), "b4 remains live");
    assert!(
        !final_request.contains("B2-B3-CONTENT"),
        "b3 is folded into merged summary"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b3_drop_only_noop_rejected_without_events_or_chain_reset() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(stateful_options()).await?;
    write_file(&environment.workspace, "b3-b0.txt", "B3-B0-ORIGINAL-MARKER")?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_b3_0",
            "call_run_0",
            "fc_b3_0",
            r#"res = await tools.fs.read(path="b3-b0.txt")
return res["content"]"#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_b3_1", "B3 turn one done")),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_b3_2",
            "call_run_2",
            "fc_b3_2",
            r#"out = []
try:
    await tools.context.compact(ranges=[{"from": "block 1", "to": "block 1", "drop_tool_results": True}])
except Exception as err:
    out.append(str(err))
return out"#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_b3_3",
            "call_run_3",
            "fc_b3_3",
            r#"out = []
res = await tools.context.compact(ranges=[{"from": "block 0", "to": "block 0", "drop_tool_results": True}])
try:
    await tools.context.compact(ranges=[{"from": "block 0", "to": "block 0", "drop_tool_results": True}])
except Exception as err:
    out.append(str(err))
return out"#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_b3_final", "B3 turn two done")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let turn1 = harness.send_message("B3-U1", Vec::new()).await?;
    assert_turn_complete(&turn1, "b3 turn one");
    let turn2 = harness.send_message("B3-U2", Vec::new()).await?;
    assert_turn_complete(&turn2, "b3 turn two");
    harness.assert_gap_free()?;
    let bodies = assert_strict_success(&harness, 5)?;
    let events = harness.events()?;
    assert_eq!(
        turn_end_reasons(&events),
        vec![TurnEndReason::Complete, TurnEndReason::Complete],
        "both turns complete"
    );
    let errors = compaction_error_events(&events);
    assert_eq!(errors.len(), 2, "two NOOP_COMPACTION rejections");
    for (_, error) in &errors {
        match error {
            CompactionError::Noop { reason } => {
                assert!(
                    reason.contains("matches no live un-dropped outer tool result"),
                    "noop reason names the zero-effect drop"
                );
            }
            other => panic!("expected Noop, got {other:?}"),
        }
    }
    let step2_result = outer_run_code_result(&events, "call_run_2")
        .ok_or_else(|| io::Error::other("step2 outer result present"))?;
    assert!(
        step2_result.contains("NOOP_COMPACTION"),
        "program catches NOOP_COMPACTION for final-text block"
    );
    let step3_result = outer_run_code_result(&events, "call_run_3")
        .ok_or_else(|| io::Error::other("step3 outer result present"))?;
    assert!(
        step3_result.contains("NOOP_COMPACTION"),
        "program catches NOOP_COMPACTION for already dropped result"
    );
    let start_seqs: Vec<Seq> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionStart { .. } => Some(env.seq),
            _ => None,
        })
        .collect();
    let end_seqs: Vec<Seq> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::CompactionEnd { .. } => Some(env.seq),
            _ => None,
        })
        .collect();
    assert_eq!(start_seqs.len(), 1, "only the effective drop starts");
    assert_eq!(end_seqs.len(), 1, "only the effective drop ends");
    assert_eq!(
        compaction_starts(&events),
        vec![CompactionTrigger::ModelBlocks],
        "one model compaction transaction"
    );
    assert_eq!(
        compaction_ends(&events),
        vec![CompactionStatus::Ok],
        "transaction commits ok"
    );
    assert!(
        errors[0].0.0 < start_seqs[0].0,
        "first NOOP appends no compaction/start"
    );
    assert!(
        errors[1].0.0 < end_seqs[0].0,
        "second NOOP is caught against the pending drop and the deferred commit lands after program work"
    );
    assert!(
        summary_records(&events).is_empty(),
        "drop-only creates no summary"
    );
    let prunes = compaction_prunes(&events);
    assert_eq!(prunes.len(), 1, "one dropped result prune");
    let outer_result_seq = events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::ToolResult {
                call_id,
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { .. }),
                ..
            } if call_id.as_ref() == "call_run_0" => Some(env.seq),
            _ => None,
        })
        .ok_or_else(|| io::Error::other("b0 outer result present"))?;
    let expected_placeholder = dropped_tool_result_placeholder(
        BlockId::new(0),
        &CallId::try_new("call_run_0".to_owned()).unwrap(),
        outer_result_seq,
    );
    assert_eq!(
        prunes[0].0, outer_result_seq,
        "prune targets b0 outer result"
    );
    match &prunes[0].1 {
        PruneAction::ToolResultsDropped {
            block_id,
            replacement_text,
        } => {
            assert_eq!(*block_id, BlockId::new(0), "prune names b0");
            assert_eq!(replacement_text, &expected_placeholder, "placeholder text");
        }
        PruneAction::ImagesDropped { .. } => {
            panic!("expected ToolResultsDropped, got ImagesDropped")
        }
    }
    let resets: Vec<(String, Option<String>)> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::ResponseChainReset {
                reason,
                previous_response_id,
            } => Some((
                format!("{reason:?}"),
                previous_response_id
                    .as_ref()
                    .map(|id| id.as_ref().to_owned()),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(resets.len(), 1, "one chain reset from the committed drop");
    assert_eq!(resets[0].0, "Compaction", "reset reason is compaction");
    assert_eq!(
        resets[0].1.as_deref(),
        Some("resp_b3_3"),
        "reset records the previous response id"
    );
    let chain_ids: Vec<_> = events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::ResponseChain { chain_id, .. } => Some(*chain_id),
            _ => None,
        })
        .collect();
    assert_eq!(chain_ids.len(), 5, "five chain advances");
    assert!(
        chain_ids[..4]
            .iter()
            .all(|chain_id| *chain_id == chain_ids[0]),
        "first four responses share the original chain"
    );
    assert_ne!(
        chain_ids[4], chain_ids[0],
        "post-compaction response starts a new chain"
    );
    assert!(
        bodies[0].get("previous_response_id").is_none(),
        "first request starts chain"
    );
    assert_eq!(
        bodies[1]["previous_response_id"],
        json!("resp_b3_0"),
        "second request continues chain"
    );
    assert_eq!(
        bodies[2]["previous_response_id"],
        json!("resp_b3_1"),
        "third request continues chain"
    );
    assert_eq!(
        bodies[3]["previous_response_id"],
        json!("resp_b3_2"),
        "request after NOOP still reuses previous_response_id"
    );
    assert!(
        bodies[3].get("previous_response_id").is_some(),
        "NOOP did not reset the chain"
    );
    assert!(
        !input_json(&bodies[3]).contains(&escaped_fragment(&expected_placeholder)),
        "placeholder not yet present"
    );
    assert!(
        bodies[4].get("previous_response_id").is_none(),
        "compaction resets to full history"
    );
    assert!(
        input_json(&bodies[4]).contains(&escaped_fragment(&expected_placeholder)),
        "placeholder present after committed drop"
    );
    assert!(
        !input_json(&bodies[4]).contains("B3-B0-ORIGINAL-MARKER"),
        "original result absent after drop"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b4_missing_oversized_and_non_shrinking_summaries() -> HarnessResult<()> {
    let mut environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.config.compaction.max_summary_chars = NonZeroU64::new(80).unwrap();
    environment.config.validate()?;
    let large = "L".repeat(200);
    let oversized = "O".repeat(81);
    let same = "X".repeat(12);
    let step0 = format!(r#"return "{large}""#);
    let invalid = r#"out = []
try:
    await tools.context.compact(ranges=[{"from": "block 0", "to": "block 0", "remove_block": True}])
except Exception as err:
    out.append(str(err))
try:
    await tools.context.compact(ranges=[{"from": "block 0", "to": "block 0", "remove_block": True, "summary": "__OVERSIZED__"}])
except Exception as err:
    out.append(str(err))
try:
    await tools.context.compact(ranges=[{"from": "block 1", "to": "block 1", "remove_block": True, "summary": "__SAME__"}])
except Exception as err:
    out.append(str(err))
return out"#
        .replace("__OVERSIZED__", &oversized)
        .replace("__SAME__", &same);
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_b4_0",
            "call_run_0",
            "fc_b4_0",
            &step0,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_b4_1", "B4-FINAL-HI")),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_b4_2",
            "call_run_2",
            "fc_b4_2",
            &invalid,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_b4_final", "B4 done.")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let turn1 = harness.send_message("B4-U1", Vec::new()).await?;
    assert_turn_complete(&turn1, "b4 turn one");
    let turn2 = harness.send_message("B4-U2", Vec::new()).await?;
    assert_turn_complete(&turn2, "b4 turn two");
    harness.assert_gap_free()?;
    let bodies = assert_strict_success(&harness, 4)?;
    let events = harness.events()?;
    assert_eq!(
        turn_end_reasons(&events),
        vec![TurnEndReason::Complete, TurnEndReason::Complete],
        "both turns complete"
    );
    let errors = compaction_error_events(&events);
    assert_eq!(errors.len(), 3, "three rejected summaries");
    match &errors[0].1 {
        CompactionError::InvalidRange { reason } => {
            assert!(
                reason.contains("requires a summary"),
                "missing summary names the requirement"
            );
        }
        other => panic!("expected InvalidRange for missing summary, got {other:?}"),
    }
    match &errors[1].1 {
        CompactionError::SummaryTooLarge {
            summary_chars,
            limit,
        } => {
            assert_eq!(*summary_chars, 81, "oversized summary char count");
            assert_eq!(limit.get(), 80, "configured max summary chars");
        }
        other => panic!("expected SummaryTooLarge, got {other:?}"),
    }
    match &errors[2].1 {
        CompactionError::SummaryNotSmaller {
            summary_chars,
            span_chars,
        } => {
            assert_eq!(*summary_chars, 12, "non-shrinking summary char count");
            assert_eq!(*span_chars, 11, "removed final-text block char count");
        }
        other => panic!("expected SummaryNotSmaller, got {other:?}"),
    }
    let program_result = outer_run_code_result(&events, "call_run_2")
        .ok_or_else(|| io::Error::other("b4 validation result present"))?;
    assert!(
        program_result.contains("INVALID_RANGE"),
        "missing summary code caught"
    );
    assert!(
        program_result.contains("SUMMARY_TOO_LARGE"),
        "oversized summary code caught"
    );
    assert!(
        program_result.contains("SUMMARY_NOT_SMALLER"),
        "non-shrinking summary code caught"
    );
    assert!(
        compaction_starts(&events).is_empty(),
        "no compaction/start for rejected summaries"
    );
    assert!(
        compaction_ends(&events).is_empty(),
        "no compaction/end for rejected summaries"
    );
    assert!(summary_records(&events).is_empty(), "no summaries appended");
    assert!(compaction_prunes(&events).is_empty(), "no prunes appended");
    let final_request = input_json(&bodies[3]);
    assert!(
        final_request.contains(&large),
        "original large block content remains"
    );
    assert!(
        final_request.contains("B4-FINAL-HI"),
        "final-text block remains"
    );
    assert!(
        !final_request.contains("<compacted-summary>"),
        "no summary reaches the next request"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b5_combined_remove_and_drop_is_valid() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    write_file(&environment.workspace, "b5-b0.txt", "B5-B0-ORIGINAL-MARKER")?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_b5_0",
            "call_run_0",
            "fc_b5_0",
            r#"res = await tools.fs.read(path="b5-b0.txt")
return res["content"]"#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_b5_t1", "B5 turn one done")),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_b5_2",
            "call_run_2",
            "fc_b5_2",
            r#"res = await tools.context.compact(ranges=[{"from": "block 0", "to": "block 0", "drop_tool_results": True}])
return res"#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_b5_3",
            "call_run_3",
            "fc_b5_3",
            r#"res = await tools.context.compact(ranges=[{"from": "block 0", "to": "block 0", "remove_block": True, "drop_tool_results": True, "summary": "B5-S"}])
return res"#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_b5_t2", "B5 turn two done")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let turn1 = harness.send_message("B5-U1", Vec::new()).await?;
    assert_turn_complete(&turn1, "b5 turn one");
    let turn2 = harness.send_message("B5-U2", Vec::new()).await?;
    assert_turn_complete(&turn2, "b5 turn two");
    harness.assert_gap_free()?;
    let bodies = assert_strict_success(&harness, 5)?;
    let events = harness.events()?;
    assert_eq!(
        turn_end_reasons(&events),
        vec![TurnEndReason::Complete, TurnEndReason::Complete],
        "both turns complete"
    );
    assert!(
        compaction_error_events(&events).is_empty(),
        "combined call is not a noop"
    );
    let compaction_types: Vec<&str> = events
        .iter()
        .map(|env| env.event.event_type())
        .filter(|name| name.starts_with("compaction/"))
        .collect();
    assert_eq!(
        compaction_types,
        vec![
            "compaction/start",
            "compaction/prune",
            "compaction/end",
            "compaction/start",
            "compaction/summary",
            "compaction/end",
        ],
        "drop transaction then combined remove transaction"
    );
    let outer_result_seq = events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::ToolResult {
                call_id,
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { .. }),
                ..
            } if call_id.as_ref() == "call_run_0" => Some(env.seq),
            _ => None,
        })
        .ok_or_else(|| io::Error::other("b0 outer result present"))?;
    let expected_placeholder = dropped_tool_result_placeholder(
        BlockId::new(0),
        &CallId::try_new("call_run_0".to_owned()).unwrap(),
        outer_result_seq,
    );
    let prunes = compaction_prunes(&events);
    assert_eq!(prunes.len(), 1, "one prune in the first transaction");
    assert_eq!(prunes[0].0, outer_result_seq, "prune targets b0 result");
    match &prunes[0].1 {
        PruneAction::ToolResultsDropped {
            block_id,
            replacement_text,
        } => {
            assert_eq!(*block_id, BlockId::new(0), "prune names b0");
            assert_eq!(replacement_text, &expected_placeholder, "placeholder text");
        }
        PruneAction::ImagesDropped { .. } => {
            panic!("expected ToolResultsDropped, got ImagesDropped")
        }
    }
    let summaries = summary_records(&events);
    assert_eq!(summaries.len(), 1, "combined call records one summary");
    assert_eq!(
        summaries[0].block_range,
        BlockRange::new(BlockId::new(0), BlockId::new(0))?,
        "summary covers b0"
    );
    assert_eq!(summaries[0].text, "B5-S", "summary text");
    assert_eq!(summaries[0].chars, 4, "summary char count");
    let u1 =
        user_message_seq(&events, "B5-U1").ok_or_else(|| io::Error::other("u1 message present"))?;
    assert_eq!(summaries[0].anchor_seq, u1, "head absorption anchors at u1");
    assert!(
        summaries[0].shadowed_seqs.contains(&u1),
        "combined removal absorbs u1"
    );
    let stats = context_compact_stats(&events);
    assert_eq!(stats.len(), 2, "two context.compact results");
    assert_eq!(
        stats[0].summaries.count, 0,
        "drop transaction creates no summary"
    );
    assert_eq!(
        stats[0].last_input_tokens, None,
        "drop clears cached input tokens"
    );
    assert_eq!(
        stats[1].summaries.count, 1,
        "combined transaction has one summary"
    );
    assert_eq!(
        stats[1].summaries.chars, 4,
        "combined transaction summary chars"
    );
    assert_eq!(
        stats[1].last_input_tokens, None,
        "combined clears cached input tokens"
    );
    assert!(
        input_json(&bodies[3]).contains(&escaped_fragment(&expected_placeholder)),
        "placeholder visible after first drop"
    );
    assert!(
        !input_json(&bodies[3]).contains("B5-B0-ORIGINAL-MARKER"),
        "original result absent after first drop"
    );
    let final_request = input_json(&bodies[4]);
    assert!(
        final_request.contains("B5-S"),
        "summary present after combined call"
    );
    assert!(
        final_request.contains("[summary block 0]"),
        "summary tag present after combined call"
    );
    assert!(
        !final_request.contains(&escaped_fragment(&expected_placeholder)),
        "summary replaces the placeholder"
    );
    assert!(
        !final_request.contains("B5-B0-ORIGINAL-MARKER"),
        "original result stays absent"
    );
    assert!(
        final_request.contains("B5-U2"),
        "active user message remains"
    );
    assert!(
        !final_request.contains("B5-U1"),
        "absorbed u1 is not standalone"
    );
    let original = outer_run_code_result(&events, "call_run_0")
        .ok_or_else(|| io::Error::other("b0 original result present"))?;
    assert!(
        original.contains("B5-B0-ORIGINAL-MARKER"),
        "original result remains in events.jsonl"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b6_zero_effect_batch_rejected_atomically() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    write_file(&environment.workspace, "b6-b0.txt", "B6-B0-ORIGINAL-MARKER")?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_b6_0",
            "call_run_0",
            "fc_b6_0",
            r#"res = await tools.fs.read(path="b6-b0.txt")
return res["content"]"#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_b6_t1", "B6 turn one done")),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_b6_2",
            "call_run_2",
            "fc_b6_2",
            r#"res = await tools.context.compact(ranges=[{"from": "block 0", "to": "block 0", "drop_tool_results": True}], drop_images_before="block 0")
return res"#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_b6_3",
            "call_run_3",
            "fc_b6_3",
            r#"out = []
try:
    await tools.context.compact(ranges=[{"from": "block 0", "to": "block 0", "drop_tool_results": True}, {"from": "block 1", "to": "block 1", "drop_tool_results": True}], drop_images_before="block 0")
except Exception as err:
    out.append(str(err))
try:
    await tools.context.compact()
except Exception as err:
    out.append(str(err))
return out"#,
            1_000,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_b6_t2", "B6 turn two done")),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let turn1 = harness
        .send_message("B6-U1", vec![image_attachment("b6-a.png", png(2, 2))])
        .await?;
    assert_turn_complete(&turn1, "b6 turn one");
    let turn2 = harness.send_message("B6-U2", Vec::new()).await?;
    assert_turn_complete(&turn2, "b6 turn two");
    harness.assert_gap_free()?;
    let bodies = assert_strict_success(&harness, 5)?;
    let events = harness.events()?;
    assert_eq!(
        turn_end_reasons(&events),
        vec![TurnEndReason::Complete, TurnEndReason::Complete],
        "both turns complete"
    );
    let blocks = block_seqs(&events);
    assert_eq!(blocks.len(), 5, "blocks b0 through b4");
    let errors = compaction_error_events(&events);
    assert_eq!(errors.len(), 2, "two zero-effect rejections");
    match &errors[0].1 {
        CompactionError::Noop { reason } => {
            assert!(
                reason.contains("matches no live un-dropped outer tool result"),
                "first zero-effect range reports dropped result"
            );
        }
        other => panic!("expected Noop, got {other:?}"),
    }
    match &errors[1].1 {
        CompactionError::Noop { reason } => {
            assert!(
                reason.contains("requires at least one range or drop_images_before"),
                "empty compact call reports missing arguments"
            );
        }
        other => panic!("expected Noop, got {other:?}"),
    }
    let step3_result = outer_run_code_result(&events, "call_run_3")
        .ok_or_else(|| io::Error::other("b6 zero-effect program result present"))?;
    assert_eq!(
        step3_result.matches("NOOP_COMPACTION").count(),
        2,
        "program catches both zero-effect rejections"
    );
    assert_eq!(
        compaction_starts(&events),
        vec![CompactionTrigger::ModelBlocks],
        "only the effective batch starts"
    );
    assert_eq!(
        compaction_ends(&events),
        vec![CompactionStatus::Ok],
        "only the effective batch ends"
    );
    assert!(summary_records(&events).is_empty(), "no summaries created");
    let prunes = compaction_prunes(&events);
    assert_eq!(prunes.len(), 2, "one tool-result prune and one image prune");
    let outer_result_seq = events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::ToolResult {
                call_id,
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { .. }),
                ..
            } if call_id.as_ref() == "call_run_0" => Some(env.seq),
            _ => None,
        })
        .ok_or_else(|| io::Error::other("b0 outer result present"))?;
    let expected_placeholder = dropped_tool_result_placeholder(
        BlockId::new(0),
        &CallId::try_new("call_run_0".to_owned()).unwrap(),
        outer_result_seq,
    );
    assert_eq!(
        prunes[0].0, outer_result_seq,
        "first prune targets b0 result"
    );
    match &prunes[0].1 {
        PruneAction::ToolResultsDropped {
            block_id,
            replacement_text,
        } => {
            assert_eq!(*block_id, BlockId::new(0), "tool prune names b0");
            assert_eq!(replacement_text, &expected_placeholder, "placeholder text");
        }
        PruneAction::ImagesDropped { .. } => {
            panic!("expected ToolResultsDropped, got ImagesDropped")
        }
    }
    let u1 =
        user_message_seq(&events, "B6-U1").ok_or_else(|| io::Error::other("u1 message present"))?;
    assert_eq!(prunes[1].0, u1, "second prune targets u1 image message");
    let image_a = user_image_ref(&events, "B6-U1")
        .ok_or_else(|| io::Error::other("u1 image reference present"))?;
    let expected_replacement = vec![
        UserContentPart::Text {
            text: "B6-U1".to_owned(),
        },
        UserContentPart::Text {
            text: image_placeholder(&image_a),
        },
    ];
    match &prunes[1].1 {
        PruneAction::ImagesDropped { replacement } => {
            assert_eq!(
                replacement, &expected_replacement,
                "image prune preserves text and names the image"
            );
        }
        PruneAction::ToolResultsDropped { .. } => {
            panic!("expected ImagesDropped, got ToolResultsDropped")
        }
    }
    assert_eq!(
        count_input_images(&bodies[2]),
        1,
        "request before drop carries the image"
    );
    assert!(
        input_json(&bodies[2]).contains("B6-B0-ORIGINAL-MARKER"),
        "request before drop carries the original result"
    );
    let after_drop = input_json(&bodies[3]);
    assert!(
        after_drop.contains(&escaped_fragment(&expected_placeholder)),
        "placeholder present after drop"
    );
    assert!(
        after_drop.contains(&image_placeholder(&image_a)),
        "image placeholder present after drop"
    );
    assert_eq!(
        count_input_images(&bodies[3]),
        0,
        "no images remain after drop"
    );
    assert!(
        !after_drop.contains("<compacted-summary>"),
        "no summary after drop"
    );
    assert!(
        !after_drop.contains("B6-B0-ORIGINAL-MARKER"),
        "original result absent after drop"
    );
    let after_rejection = input_json(&bodies[4]);
    assert!(
        after_rejection.contains(&escaped_fragment(&expected_placeholder)),
        "zero-effect batch leaves placeholder unchanged"
    );
    assert!(
        after_rejection.contains(&image_placeholder(&image_a)),
        "zero-effect batch leaves image placeholder unchanged"
    );
    assert_eq!(
        count_input_images(&bodies[4]),
        0,
        "zero-effect batch drops no new images"
    );
    assert!(
        !after_rejection.contains("<compacted-summary>"),
        "zero-effect batch creates no summary"
    );
    assert!(
        !after_rejection.contains("B6-B0-ORIGINAL-MARKER"),
        "zero-effect batch keeps original result absent"
    );
    let stats = context_compact_stats(&events);
    assert_eq!(stats.len(), 1, "one context.compact result");
    assert_eq!(stats[0].summaries.count, 0, "no summary after drop");
    assert_eq!(
        stats[0].last_input_tokens, None,
        "drop clears cached input tokens"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b7_crash_mid_compaction_recovers_failed_and_ignores_partial_summary() -> HarnessResult<()>
{
    for (window, marker) in [
        ("start", "compaction/start"),
        ("summary", "compaction/summary"),
    ] {
        let crashed = spawn_and_kill_crash_child(window, marker).await?;
        let child_xdg = XdgRoots::for_home(&crashed.root)?;
        let session_dir = SessionDir::for_session(&child_xdg.sessions_dir(), &crashed.session_id);
        let log = JsonlLog::for_session(&session_dir);
        let before = log.read_valid_prefix()?.events;
        let open_id = before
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
            .ok_or_else(|| {
                io::Error::other("child log must contain an unclosed compaction/start")
            })?;
        assert!(
            !before.iter().any(|env| matches!(
                &env.event,
                SessionEvent::CompactionEnd { compaction_id, .. } if *compaction_id == open_id
            )),
            "crashed transaction has no compaction/end"
        );
        let has_partial_summary = before.iter().any(|env| {
            matches!(
                &env.event,
                SessionEvent::CompactionSummary { compaction_id, .. } if *compaction_id == open_id
            )
        });
        if window == "summary" {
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
        assert!(
            !before
                .iter()
                .any(|env| matches!(env.event, SessionEvent::TurnEnd { .. })),
            "crashed turn is still open"
        );
        let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
        let child_sink = Arc::new(CrashEventSink::new(JsonlLog::for_session(&session_dir)));
        let sink: Arc<dyn EventSink> = child_sink;
        let reset_sink = Arc::new(SessionResetSink::new(crashed.session_id, Arc::clone(&sink)));
        let actor_config = SessionActorConfig {
            session_id: crashed.session_id,
            workspace: crashed.workspace.clone(),
            xdg: child_xdg.clone(),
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
        let second_config = actor_config.clone();
        let mut actor = SessionActor::new(actor_config)?;
        let after_recovery = log.read_valid_prefix()?.events;
        assert_eq!(
            after_recovery.len(),
            before.len() + 6,
            "recovery appends six repair events"
        );
        let recovery = &after_recovery[before.len()..];
        match &recovery[0].event {
            SessionEvent::CompactionEnd {
                compaction_id,
                status: CompactionStatus::Failed { error },
            } => {
                assert_eq!(
                    *compaction_id, open_id,
                    "recovery closes the open compaction"
                );
                assert_eq!(
                    error, COMPACTION_RECOVERY_ERROR,
                    "recovery records the standard failure text"
                );
            }
            other => panic!("expected failed compaction/end, got {other:?}"),
        }
        let expected_call = CallId::try_new("call_compact".to_owned()).unwrap();
        match &recovery[1].event {
            SessionEvent::ToolResult {
                call_id,
                outcome: ToolOutcome::Err(ToolError::Interrupted),
                duration,
            } => {
                assert_eq!(
                    *call_id, expected_call,
                    "unmatched outer compact call is interrupted"
                );
                assert_eq!(
                    *duration,
                    Duration::ZERO,
                    "synthetic interrupted result has zero duration"
                );
            }
            other => panic!("expected interrupted outer tool/result, got {other:?}"),
        }
        let synthetic_result_seq = recovery[1].seq;
        let step_assistant_seq = before
            .iter()
            .rev()
            .find_map(|env| match &env.event {
                SessionEvent::AssistantMessage { .. } => Some(env.seq),
                _ => None,
            })
            .ok_or_else(|| io::Error::other("child log must contain assistant messages"))?;
        match &recovery[2].event {
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::CrashRecoveredBlock { block_id },
            )) => {
                assert_eq!(
                    *block_id,
                    BlockId::new(1),
                    "recovery marks the missing step block b1"
                );
            }
            other => panic!("expected crash-recovered block marker, got {other:?}"),
        }
        match &recovery[3].event {
            SessionEvent::BlockCompleted {
                block_id,
                first_seq,
                last_seq,
                tool_results,
                ..
            } => {
                assert_eq!(*block_id, BlockId::new(1), "recovered block is b1");
                assert_eq!(
                    *first_seq, step_assistant_seq,
                    "block starts at the step assistant message"
                );
                assert_eq!(
                    *last_seq, synthetic_result_seq,
                    "block ends at the synthetic interrupted result"
                );
                assert_eq!(
                    *tool_results, 1,
                    "block records the interrupted outer result"
                );
            }
            other => panic!("expected recovered block/completed, got {other:?}"),
        }
        let open_turn = before
            .iter()
            .find_map(|env| match &env.event {
                SessionEvent::TurnStart { turn_id } => Some(*turn_id),
                _ => None,
            })
            .ok_or_else(|| io::Error::other("child log must contain a turn start"))?;
        match &recovery[4].event {
            SessionEvent::TurnEnd { turn_id, reason } => {
                assert_eq!(*turn_id, open_turn, "recovery closes the open turn");
                assert_eq!(
                    *reason,
                    TurnEndReason::Interrupted,
                    "open turn ends interrupted"
                );
            }
            other => panic!("expected interrupted turn/end, got {other:?}"),
        }
        match &recovery[5].event {
            SessionEvent::RuntimeReset { reason } => {
                assert_eq!(
                    *reason,
                    ResetReason::AppRestart,
                    "prior program state is lost on restart"
                );
            }
            other => panic!("expected app_restart runtime reset, got {other:?}"),
        }
        environment.server().push(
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
        let requests = environment.server().captured_requests();
        assert_eq!(requests.len(), 1, "one strict mock request after recovery");
        let body = requests[0].json()?;
        let body_text = input_json(&body);
        assert!(
            !body_text.contains("<compacted-summary>"),
            "failed compaction summary is ignored in projection"
        );
        assert!(
            !body_text.contains("[summary block 0"),
            "failed summary tag is not rendered"
        );
        assert!(
            body_text.contains("CRASH-B0-UNIQUE-CONTENT"),
            "original b0 result remains in history"
        );
        assert!(
            body_text.contains("INTERRUPTED"),
            "recovered interrupted result is sent to the model"
        );
        assert!(
            body_text.contains("after crash"),
            "new user message is present"
        );
        let events_after_turn = log.read_valid_prefix()?.events;
        assert!(
            !events_after_turn
                .iter()
                .any(|env| matches!(env.event, SessionEvent::RequestFailed { .. })),
            "strict mock accepted post-recovery request"
        );
        assert_eq!(
            events_after_turn
                .iter()
                .filter(|env| matches!(
                    &env.event,
                    SessionEvent::CompactionEnd { compaction_id, .. } if *compaction_id == open_id
                ))
                .count(),
            1,
            "recovery appends exactly one failed end for the crashed transaction"
        );
        actor.close().await?;
        let before_second = log.read_valid_prefix()?.events;
        let mut second_actor = SessionActor::new(second_config)?;
        let after_second = log.read_valid_prefix()?.events;
        assert_eq!(
            after_second, before_second,
            "second writer open is idempotent and appends nothing"
        );
        second_actor.close().await?;
        environment.runtime.close().await;
        std::fs::remove_dir_all(&crashed.root)?;
    }
    Ok(())
}

#[ignore = "child process helper spawned by the B7 crash recovery test"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn helper_crash_during_compaction_child() -> HarnessResult<()> {
    let window_name = std::env::var("HARUTAL_AB_CHILD_WINDOW").unwrap_or_default();
    let window = match window_name.as_str() {
        "start" => CrashWindow::AfterCompactionStart,
        "summary" => CrashWindow::AfterCompactionSummary,
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unexpected child window {other}"),
            )
            .into());
        }
    };
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_crash_0",
            "call_work",
            "fc_work",
            r#"return "CRASH-B0-UNIQUE-CONTENT""#,
            1_000,
        )),
    );
    let compact_program = r#"res = await tools.context.compact(ranges=[{"from": "block 0", "to": "block 0", "remove_block": True, "summary": "partial crash summary"}])
return res"#;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_crash_1",
            "call_compact",
            "fc_compact",
            compact_program,
            1_000,
        )),
    );
    environment.sink.barrier().arm(window);
    let marker = json!({
        "workspace": environment.workspace.to_string_lossy(),
        "session_id": environment.session_id.to_string(),
        "events_path": environment.session_dir.events_path().to_string_lossy(),
    });
    {
        let mut stdout = io::stdout().lock();
        writeln!(stdout, "HARUTAL_AB_CHILD {marker}")?;
        stdout.flush()?;
    }
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let _ignored = harness
        .send_message("Crash during compaction", Vec::new())
        .await;
    Ok(())
}
