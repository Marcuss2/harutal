//! Evidence fixtures for finding 16: user-only corrections across compaction.
//!
//! These tests intentionally assert the current (pre-decision) behavior: an original
//! `user/message` stays in the append-only log and in the UI timeline, but once a committed
//! summary shadows it, `context.recall(block_id=...)` cannot reconstruct its words unless some
//! completed block echoes them. The contrast fixture shows an echoing block remaining
//! recoverable through `context.recall`.

#[expect(
    dead_code,
    reason = "shared behavioral harness exposes helpers used by later suites"
)]
mod common;

use common::{HarnessEnvironment, HarnessOptions, HarnessResult};
use harutal_agent::protocol::{SessionStatus, UiEvent, UserImageAttachment};
use harutal_agent::{ContextBudget, ContextTools, SecretRedactor, SessionActor};
use harutal_core::content::UserContentPart;
use harutal_core::error::ToolError;
use harutal_core::events::{
    EventEnvelope, SessionEvent, SessionHeader, ToolOutcome, ToolResultPayload,
};
use harutal_core::ids::{Seq, SessionId};
use harutal_core::tools::{ContextSourceArgs, HostToolOutput};
use harutal_llm::test_support::MockResponse;
use harutal_store::fs::SessionDir;
use harutal_store::jsonl::JsonlLog;
use harutal_store::projection::{ProjectionEngine, UiTimelineItem};
use serde_json::{Value, json};

const CORRECTION: &str = "The CSV export requirement changed: use CRLF line endings instead of LF.";
const NEUTRAL_FOLLOW_UP: &str = "Continue with the next step.";
const NEUTRAL_RESTART: &str = "Check the exporter.";
const S1: &str = "Earlier exporter scaffold work summarized.";
const S2: &str = "Merged summary of earlier exporter setup and follow-up.";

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

fn push_tool(env: &HarnessEnvironment, index: usize, code: &str) {
    env.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            &format!("resp_step_{index}"),
            &format!("call_run_{index}"),
            &format!("fc_{index}"),
            code,
            1_000 + 100 * u64::try_from(index).unwrap_or(0),
        )),
    );
}

fn push_final(env: &HarnessEnvironment, index: usize, text: &str) {
    env.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse(&format!("resp_final_{index}"), text)),
    );
}

#[expect(
    clippy::expect_used,
    reason = "evidence fixture asserts the scripted user message is present"
)]
fn user_message_seq(events: &[EventEnvelope], text: &str) -> Seq {
    events
        .iter()
        .find_map(|env| {
            match &env.event {
            SessionEvent::UserMessage { content, .. }
                if content.iter().any(|part| {
                    matches!(part, UserContentPart::Text { text: part_text } if part_text == text)
                }) =>
            {
                Some(env.seq)
            }
            _ => None,
        }
        })
        .expect("user message is present in the log")
}

#[expect(
    clippy::expect_used,
    reason = "evidence fixture asserts the scripted summary is present"
)]
fn summary_by_text<'a>(events: &'a [EventEnvelope], text: &str) -> (&'a [Seq], Seq) {
    events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::CompactionSummary {
                shadowed_seqs,
                text: summary_text,
                ..
            } if summary_text == text => Some((shadowed_seqs.as_slice(), env.seq)),
            _ => None,
        })
        .expect("summary event is present")
}

fn recall_outputs(events: &[EventEnvelope]) -> Vec<harutal_core::tools::ContextRecallOutput> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::ToolResult {
                outcome:
                    ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::ContextRecall(
                        out,
                    ))),
                ..
            } => Some(out.clone()),
            _ => None,
        })
        .collect()
}

fn body_text(request: &Value) -> String {
    request.to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_only_correction_is_shadowed_but_kept_in_gui_history() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;

    // Turn 1: the correction exists only in the user's words; no block echoes it.
    push_tool(&environment, 0, r#"return "scaffolded exporter""#);
    push_final(&environment, 1, "Initial exporter scaffold is ready.");

    // Turn 2: compact block 0..1 (head absorption folds the non-active first user message),
    // then do neutral follow-up work and end the turn.
    push_tool(
        &environment,
        2,
        &format!(
            r#"res = await tools.context.compact(ranges=[{{"from": "block 0", "to": "block 1", "remove_block": True, "summary": "{S1}"}}])
return res"#
        ),
    );
    push_tool(&environment, 3, r#"return "follow-up work""#);
    push_final(&environment, 4, "Follow-up done.");

    // Turn 3: merge the summary with the follow-up blocks. U2 is now a non-active interior
    // user message, so the merged span folds it too while U3 stays protected.
    push_tool(
        &environment,
        5,
        &format!(
            r#"res = await tools.context.compact(ranges=[{{"from": "block 0", "to": "block 4", "remove_block": True, "summary": "{S2}"}}])
return res"#
        ),
    );
    push_final(&environment, 6, "All set.");

    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    for (message, images) in [
        (CORRECTION.to_owned(), Vec::new()),
        (NEUTRAL_FOLLOW_UP.to_owned(), Vec::new()),
        ("All set.".to_owned(), Vec::new()),
    ] {
        let ui_events = harness.send_message(message, images).await?;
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
    }

    let events = harness.events()?;
    let correction_seq = user_message_seq(&events, CORRECTION);
    let (s2_shadowed, s2_event_seq) = summary_by_text(&events, S2);
    assert!(
        s2_shadowed.contains(&correction_seq),
        "merged summary shadows the original user correction seq {correction_seq:?}"
    );
    assert!(
        events.iter().any(|env| env.seq == correction_seq
            && matches!(&env.event, SessionEvent::UserMessage { content, .. }
                if content.iter().any(|part| matches!(part, UserContentPart::Text { text } if text == CORRECTION)))),
        "original user correction remains in the append-only log"
    );
    assert!(
        !events.iter().any(|env| match &env.event {
            SessionEvent::CompactionSummary { text, .. } =>
                text.contains("CRLF") || text.contains("LF "),
            _ => false,
        }),
        "the scripted summaries do not preserve the correction (the failure case under study)"
    );

    // GUI history: the original message is retained with its text and marked shadowed, and the
    // active summary closure identifies the source seq for navigation.
    let ui = ProjectionEngine::derive_ui_state(&events);
    let correction_item = ui
        .timeline
        .iter()
        .find_map(|item| match item {
            UiTimelineItem::UserMessage {
                seq,
                content,
                shadowed,
                protected,
                ..
            } if *seq == correction_seq => Some((content.clone(), *shadowed, *protected)),
            _ => None,
        })
        .expect("GUI projection retains the shadowed user message");
    assert!(correction_item.1, "GUI marks the original message shadowed");
    assert!(
        !correction_item.2,
        "the original message is no longer the protected current prompt"
    );
    assert!(
        correction_item
            .0
            .iter()
            .any(|part| matches!(part, UserContentPart::Text { text } if text == CORRECTION)),
        "GUI history still renders the user's exact words"
    );
    let summary_card = ui
        .timeline
        .iter()
        .find_map(|item| match item {
            UiTimelineItem::Compaction(card) => card
                .summaries
                .iter()
                .find(|summary| summary.text == S2)
                .map(|summary| summary.shadowed_seqs.clone()),
            _ => None,
        })
        .expect("compaction card carries the merged summary");
    assert!(
        summary_card.contains(&correction_seq),
        "UI compaction card closure exposes the shadowed user-message seq"
    );
    assert!(ui.protected_user_seq.is_some());

    // Restart and inspect the actual next request.
    let before_restart = harness.captured_requests().len();
    harness.reopen().await?;
    push_tool(
        harness.environment(),
        7,
        r#"recalled = await tools.context.recall(block_id="block 0")
return recalled["text"]"#,
    );
    push_final(harness.environment(), 8, "Checked.");
    let ui_events = harness.send_message(NEUTRAL_RESTART, Vec::new()).await?;
    assert!(
        !ui_events
            .iter()
            .any(|event| matches!(event, UiEvent::Error(_))),
        "no error after restart"
    );
    let bodies = harness.request_json()?;
    let next_request = body_text(
        bodies
            .get(before_restart)
            .ok_or_else(|| std::io::Error::other("post-restart request captured"))?,
    );
    assert!(
        next_request.contains(S2),
        "next request carries the merged summary"
    );
    assert!(
        next_request.contains(NEUTRAL_RESTART),
        "the protected current user message is present"
    );
    assert!(
        !next_request.contains("CRLF"),
        "the original user correction is absent from the actual next request"
    );

    // Block recall cannot reconstruct the user-only correction: no block ever contained it.
    let events = harness.events()?;
    let recalls = recall_outputs(&events);
    assert_eq!(recalls.len(), 1);
    assert!(
        !recalls[0].text.contains("CRLF"),
        "recalling block 0 returns block text without the user-only correction"
    );
    assert!(
        events.iter().any(|env| env.seq == s2_event_seq
            && matches!(&env.event, SessionEvent::CompactionSummary { .. })),
        "summary event remains durable"
    );

    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn echoing_block_remains_recoverable_through_context_recall() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;

    // Contrast: an older block echoes the correction in its tool result.
    push_tool(&environment, 0, r#"return "echo: use CRLF line endings""#);
    push_final(&environment, 1, "Done.");

    push_tool(
        &environment,
        2,
        &format!(
            r#"res = await tools.context.compact(ranges=[{{"from": "block 0", "to": "block 1", "remove_block": True, "summary": "{S1}"}}])
return res"#
        ),
    );
    push_final(&environment, 3, "Done.");

    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    for message in [CORRECTION.to_owned(), NEUTRAL_FOLLOW_UP.to_owned()] {
        let ui_events = harness.send_message(message, Vec::new()).await?;
        assert!(
            !ui_events
                .iter()
                .any(|event| matches!(event, UiEvent::Error(_))),
            "no turn error was reported"
        );
    }

    // The next request carries the summary (no correction), but recall of the echoing block does.
    push_tool(
        harness.environment(),
        4,
        r#"recalled = await tools.context.recall(block_id="block 0")
return recalled["text"]"#,
    );
    push_final(harness.environment(), 5, "Checked.");
    let ui_events = harness.send_message(NEUTRAL_RESTART, Vec::new()).await?;
    assert!(
        !ui_events
            .iter()
            .any(|event| matches!(event, UiEvent::Error(_))),
        "no error"
    );

    let bodies = harness.request_json()?;
    let before_recall = body_text(
        bodies
            .get(4)
            .ok_or_else(|| std::io::Error::other("pre-recall request captured"))?,
    );
    assert!(before_recall.contains(S1));
    assert!(
        !before_recall.contains("CRLF"),
        "summary omits the correction, so the request does not contain it"
    );
    let after_recall = body_text(
        bodies
            .get(5)
            .ok_or_else(|| std::io::Error::other("post-recall request captured"))?,
    );
    assert!(
        after_recall.contains("CRLF"),
        "context.recall(block_id=block 0) returns the echoing block text to the model"
    );

    let events = harness.events()?;
    let recalls = recall_outputs(&events);
    assert_eq!(recalls.len(), 1);
    assert!(recalls[0].text.contains("CRLF"));
    let correction_seq = user_message_seq(&events, CORRECTION);
    let (s1_shadowed, _) = summary_by_text(&events, S1);
    assert!(
        s1_shadowed.contains(&correction_seq),
        "head absorption shadowed the original user message"
    );

    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn newer_contradictory_correction_and_protected_image_are_kept() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;

    // Turn 1: old correction with an image; no block echoes either.
    push_tool(&environment, 0, r#"return "scaffolded exporter""#);
    push_final(&environment, 1, "Ready.");
    // Turn 2: newer contradictory correction with an image; compact block 0..0 so the old
    // user message (and its image) is shadowed while U2 stays protected.
    push_tool(
        &environment,
        2,
        &format!(
            r#"res = await tools.context.compact(ranges=[{{"from": "block 0", "to": "block 0", "remove_block": True, "summary": "{S1}"}}])
return res"#
        ),
    );
    push_final(&environment, 3, "Okay.");

    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let old_message = "The CSV export must use CRLF line endings.";
    let new_message = "Correction: the CSV export must use LF line endings instead.";
    let first = harness
        .send_message(
            old_message.to_owned(),
            vec![image_attachment("old.png", png(2, 2))],
        )
        .await?;
    assert!(!first.iter().any(|event| matches!(event, UiEvent::Error(_))));
    let second = harness
        .send_message(
            new_message.to_owned(),
            vec![image_attachment("new.png", png(3, 3))],
        )
        .await?;
    assert!(
        !second
            .iter()
            .any(|event| matches!(event, UiEvent::Error(_)))
    );

    let events = harness.events()?;
    let old_seq = user_message_seq(&events, old_message);
    let new_seq = user_message_seq(&events, new_message);
    let (s1_shadowed, _) = summary_by_text(&events, S1);
    assert!(s1_shadowed.contains(&old_seq));
    assert!(
        !s1_shadowed.contains(&new_seq),
        "the protected current user message is never shadowed"
    );
    let ui = ProjectionEngine::derive_ui_state(&events);
    let old_item = ui
        .timeline
        .iter()
        .find_map(|item| match item {
            UiTimelineItem::UserMessage {
                seq,
                content,
                shadowed,
                ..
            } if *seq == old_seq => Some((content.clone(), *shadowed)),
            _ => None,
        })
        .expect("old user message retained in GUI history");
    assert!(old_item.1);
    assert!(
        old_item
            .0
            .iter()
            .any(|part| matches!(part, UserContentPart::Image(_))),
        "GUI history retains the original image metadata"
    );
    let new_item = ui
        .timeline
        .iter()
        .find_map(|item| match item {
            UiTimelineItem::UserMessage {
                seq,
                content,
                shadowed,
                protected,
                ..
            } if *seq == new_seq => Some((content.clone(), *shadowed, *protected)),
            _ => None,
        })
        .expect("new user message retained");
    assert!(!new_item.1);
    assert!(new_item.2, "newer user message is protected");
    assert!(
        new_item
            .0
            .iter()
            .any(|part| matches!(part, UserContentPart::Image(_))),
        "the current message keeps its image"
    );

    // The request that ran the compact step was before compaction; the final-text request after
    // it shows only the newer instruction and the summary.
    let bodies = harness.request_json()?;
    let after_compact = body_text(
        bodies
            .get(3)
            .ok_or_else(|| std::io::Error::other("post-compaction request captured"))?,
    );
    assert!(after_compact.contains(S1));
    assert!(
        after_compact.contains(new_message),
        "newer contradictory correction remains in the next request"
    );
    assert!(
        !after_compact.contains(old_message),
        "older contradictory correction is no longer in the next request"
    );
    assert_eq!(
        after_compact.matches("data:image/png;base64,").count(),
        1,
        "only the protected current message's image is sent; the shadowed old image is gone"
    );

    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_source_reports_summarized_state_and_stats_lists_user_sources() -> HarnessResult<()>
{
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    push_tool(&environment, 0, r#"return "scaffolded exporter""#);
    push_final(&environment, 1, "Initial exporter scaffold is ready.");

    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let ui_events = harness
        .send_message(CORRECTION.to_owned(), Vec::new())
        .await?;
    assert!(
        !ui_events
            .iter()
            .any(|event| matches!(event, UiEvent::Error(_)))
    );
    let events = harness.events()?;
    let correction_seq = user_message_seq(&events, CORRECTION);
    push_tool(
        harness.environment(),
        2,
        &format!(
            r#"await tools.context.compact(ranges=[{{"from": "block 0", "to": "block 1", "remove_block": True, "summary": "{S1}"}}])
src = await tools.context.source(seq={})
st = await tools.context.stats(range={{"from": "block 0", "to": "block 1"}})
return src["tag"] + "\n" + src["text"]"#,
            correction_seq.0
        ),
    );
    push_final(harness.environment(), 3, "Done.");
    let ui_events = harness
        .send_message(NEUTRAL_FOLLOW_UP.to_owned(), Vec::new())
        .await?;
    assert!(
        !ui_events
            .iter()
            .any(|event| matches!(event, UiEvent::Error(_)))
    );
    let events = harness.events()?;
    let source = events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::ToolResult {
                outcome:
                    ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::ContextSource(
                        out,
                    ))),
                ..
            } => Some(out.clone()),
            _ => None,
        })
        .expect("context.source host result present");
    assert_eq!(
        source.source,
        harutal_core::ids::UserMessageRef::new(correction_seq)
    );
    assert_eq!(source.text, CORRECTION);
    assert!(
        matches!(
            source.state,
            harutal_core::source::SourceState::Summarized { .. }
        ),
        "shadowed source reports summarized state: {:?}",
        source.state
    );
    assert!(source.tag.contains("<historical-user-source"));
    assert!(source.tag.contains("state=\"summarized\""));
    assert!(!source.redacted);
    assert!(!source.truncated);

    let stats =
        events
            .iter()
            .find_map(|env| match &env.event {
                SessionEvent::ToolResult {
                    outcome:
                        ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::ContextStats(
                            stats,
                        ))),
                    ..
                } => Some(stats.clone()),
                _ => None,
            })
            .expect("context.stats host result present");
    let range = stats.range.expect("stats range present");
    assert_eq!(range.summaries.len(), 1);
    assert_eq!(range.summaries[0].user_sources, vec![correction_seq]);
    assert_eq!(range.summaries[0].user_source_count, 1);
    assert!(!range.summaries[0].user_sources_truncated);

    let bodies = harness.request_json()?;
    let before = body_text(
        bodies
            .get(2)
            .ok_or_else(|| std::io::Error::other("request captured"))?,
    );
    assert!(
        before.contains("CRLF"),
        "the correction is still live before the compaction step"
    );
    let after = body_text(
        bodies
            .get(3)
            .ok_or_else(|| std::io::Error::other("request captured"))?,
    );
    assert!(after.contains(S1), "the summary is projected");
    assert!(
        after.contains("<historical-user-source"),
        "the explicit retrieval result carries its host historical tag"
    );
    assert!(
        after.contains("CRLF"),
        "the explicit retrieval result reaches the model"
    );
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_reattach_records_audit_event_and_new_user_message() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    push_tool(&environment, 0, r#"return "scaffolded exporter""#);
    push_final(&environment, 1, "Initial exporter scaffold is ready.");
    push_tool(
        &environment,
        2,
        &format!(
            r#"res = await tools.context.compact(ranges=[{{"from": "block 0", "to": "block 1", "remove_block": True, "summary": "{S1}"}}])
return res"#
        ),
    );
    push_final(&environment, 3, "Follow-up done.");
    push_final(&environment, 4, "Reattached.");

    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    for message in [CORRECTION.to_owned(), NEUTRAL_FOLLOW_UP.to_owned()] {
        let ui_events = harness.send_message(message, Vec::new()).await?;
        assert!(
            !ui_events
                .iter()
                .any(|event| matches!(event, UiEvent::Error(_)))
        );
    }
    let events = harness.events()?;
    let correction_seq = user_message_seq(&events, CORRECTION);
    let (_, summary_seq) = summary_by_text(&events, S1);
    let state = harutal_core::source::SourceState::Summarized {
        summary_seq,
        block_range: harutal_core::ids::BlockRange::new(
            harutal_core::ids::BlockId::new(0),
            harutal_core::ids::BlockId::new(1),
        )?,
    };
    let quote = CORRECTION.to_owned();
    let prompt_text = format!(
        "Reattached user source (seq {}, summarized in summary seq {} (block 0–1); exact text):\n> {}\n\nPlease reapply this requirement.",
        correction_seq.0, summary_seq.0, quote
    );
    let reattachment = harutal_agent::protocol::SourceReattachment {
        source: harutal_core::ids::UserMessageRef::new(correction_seq),
        state,
        quote: quote.clone(),
        truncated: false,
        redacted: false,
    };
    let ui_events = harness
        .send_message_with_sources(prompt_text, Vec::new(), vec![reattachment])
        .await?;
    assert!(
        !ui_events
            .iter()
            .any(|event| matches!(event, UiEvent::Error(_)))
    );

    let events = harness.events()?;
    let audit = events
        .iter()
        .find_map(|env| match &env.event {
            SessionEvent::SourceReattach {
                source,
                state,
                sha256,
                chars,
                truncated,
                redacted,
            } => Some((*source, *state, *sha256, *chars, *truncated, *redacted)),
            _ => None,
        })
        .expect("source/reattach audit event present");
    assert_eq!(
        audit.0,
        harutal_core::ids::UserMessageRef::new(correction_seq)
    );
    assert_eq!(audit.1, state);
    assert_eq!(
        audit.2,
        harutal_core::ids::Sha256Digest::from_bytes(quote.as_bytes())
    );
    assert_eq!(audit.3, u64::try_from(quote.chars().count()).unwrap());
    assert!(!audit.4);
    assert!(!audit.5);

    let ui = ProjectionEngine::derive_ui_state(&events);
    let reattached = ui
        .timeline
        .iter()
        .find_map(|item| {
            match item {
            UiTimelineItem::UserMessage {
                content,
                reattached_sources,
                protected,
                ..
            } if content.iter().any(|part| {
                matches!(part, UserContentPart::Text { text } if text.contains("Please reapply"))
            }) =>
            {
                Some((reattached_sources.clone(), *protected))
            }
            _ => None,
        }
        })
        .expect("reattached user message present");
    assert!(
        reattached.1,
        "reattached message is the protected current message"
    );
    assert_eq!(reattached.0.len(), 1);
    assert_eq!(reattached.0[0].source.seq(), correction_seq);
    assert_eq!(reattached.0[0].state, state);

    let bodies = harness.request_json()?;
    let before = body_text(
        bodies
            .get(3)
            .ok_or_else(|| std::io::Error::other("request captured"))?,
    );
    assert!(!before.contains("CRLF"), "no automatic source injection");
    let after = body_text(
        bodies
            .get(4)
            .ok_or_else(|| std::io::Error::other("request captured"))?,
    );
    assert!(after.contains("Please reapply this requirement."));
    assert!(after.contains("> The CSV export requirement changed"));
    assert!(after.contains(&format!("Reattached user source (seq {}", correction_seq.0)));
    harness.close().await?;
    Ok(())
}

fn write_source_session(
    root: &std::path::Path,
    session_id: SessionId,
    messages: &[(u64, &str)],
) -> std::io::Result<()> {
    let dir = SessionDir::for_session(root, &session_id);
    dir.ensure_layout()
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let log = JsonlLog::for_session(&dir);
    let ts: jiff::Timestamp = "2026-01-02T03:04:05.006Z"
        .parse::<jiff::Timestamp>()
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    log.create(&SessionHeader::new(
        session_id,
        ts,
        std::path::PathBuf::from("/workspace"),
        "0.0.0",
    ))
    .map_err(|error| std::io::Error::other(error.to_string()))?;
    let turn_id: harutal_core::ids::TurnId = "00000000-0000-7000-8000-000000000010"
        .parse::<harutal_core::ids::TurnId>()
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let max_seq = messages.iter().map(|(seq, _)| *seq).max().unwrap_or(0);
    let mut events = Vec::new();
    for seq in 0..=max_seq {
        let event = if let Some((_, text)) = messages.iter().find(|(target, _)| *target == seq) {
            SessionEvent::UserMessage {
                turn_id,
                content: vec![UserContentPart::Text {
                    text: (*text).to_owned(),
                }],
            }
        } else if seq == 0 {
            SessionEvent::TurnStart { turn_id }
        } else {
            SessionEvent::TurnEnd {
                turn_id,
                reason: harutal_core::events::TurnEndReason::Complete,
            }
        };
        events.push(EventEnvelope::new(Seq(seq), ts, event));
    }
    log.append_batch(&events)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_source_is_scoped_to_the_requested_session() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let session_a = environment.session_id;
    let session_b = SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 2, 0));
    let sessions_root = environment.xdg.sessions_dir();
    write_source_session(&sessions_root, session_a, &[(1, "session A requirement")])?;
    write_source_session(&sessions_root, session_b, &[(3, "session B requirement")])?;

    let tools = ContextTools::new(
        sessions_root,
        SecretRedactor::empty(),
        ContextBudget::default(),
    );
    let args = ContextSourceArgs {
        seq: Seq(3),
        offset: None,
        limit: None,
    };
    // Seq 3 exists as a user/message in session B, but lookup from session A is unknown.
    let error = tools
        .source_for_session(session_a, &args)
        .expect_err("session B's existing user/message seq is unknown in session A");
    assert!(
        matches!(error, ToolError::UnknownSource { seq } if seq == Seq(3)),
        "{error:?}"
    );
    assert_eq!(
        error.to_wire_record().code,
        harutal_core::error::ToolErrorCode::UnknownSource
    );
    let from_b = tools.source_for_session(session_b, &args).unwrap();
    assert_eq!(from_b.source.seq(), Seq(3));
    assert_eq!(from_b.text, "session B requirement");
    let from_a = tools
        .source_for_session(
            session_a,
            &ContextSourceArgs {
                seq: Seq(1),
                offset: None,
                limit: None,
            },
        )
        .unwrap();
    assert_eq!(from_a.text, "session A requirement");
    Ok(())
}
