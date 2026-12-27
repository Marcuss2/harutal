//! Unit tests for `context_read`.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::path::Path;
use std::time::Duration;

use harutal_core::compaction::CompactionThresholds;
use harutal_core::content::{ImageMediaType, ImageRef};
use harutal_core::error::ToolErrorCode;
use harutal_core::events::{
    CompactionStatus, CompactionTrigger, PruneAction, SessionHeader, TurnEndReason,
};
use harutal_core::ids::{
    BlockId, BlockRange, CallId, CompactionId, RequestId, StepId, ToolName, TurnId,
};
use harutal_core::policy::PermissionMode;
use harutal_core::tools::RunCodeArgs;
use harutal_store::projection::compute_block_chars;
use tempfile::TempDir;

use super::*;

fn session(fill: u8) -> SessionId {
    format!("00000000-0000-7000-8000-0000000000{fill:02x}")
        .parse()
        .unwrap()
}

fn turn_id() -> TurnId {
    "00000000-0000-7000-8000-000000000010".parse().unwrap()
}

fn step_id() -> StepId {
    "00000000-0000-7000-8000-000000000020".parse().unwrap()
}

fn request_id() -> RequestId {
    "00000000-0000-7000-8000-000000000030".parse().unwrap()
}

fn compaction_id() -> CompactionId {
    "00000000-0000-7000-8000-000000000040".parse().unwrap()
}

fn call_id() -> CallId {
    CallId::try_new("call_1".to_owned()).unwrap()
}

fn tool_context(session_id: SessionId) -> ToolContext {
    ToolContext {
        session_id,
        workspace_root: PathBuf::from("/workspace"),
        permission_mode: PermissionMode::ReadOnly,
    }
}

fn envelope(seq: u64, event: &SessionEvent) -> EventEnvelope {
    let mut value = serde_json::to_value(event).unwrap();
    let map = value.as_object_mut().unwrap();
    map.insert("seq".to_owned(), serde_json::json!(seq));
    map.insert(
        "ts".to_owned(),
        serde_json::json!("2026-01-02T03:04:05.006Z"),
    );
    serde_json::from_value(value).unwrap()
}

fn write_session(
    root: &Path,
    session_id: SessionId,
    events: Vec<SessionEvent>,
) -> Vec<EventEnvelope> {
    let dir = SessionDir::for_session(root, &session_id);
    dir.ensure_layout().unwrap();
    let header: SessionHeader = serde_json::from_value(serde_json::json!({
        "kind": "header",
        "format": 1,
        "session_id": session_id.to_string(),
        "created_at": "2026-01-02T03:04:05.006Z",
        "workspace": "/workspace",
        "app_version": "0.0.0",
    }))
    .unwrap();
    let log = JsonlLog::for_session(&dir);
    log.create(&header).unwrap();
    let envelopes: Vec<EventEnvelope> = events
        .into_iter()
        .enumerate()
        .map(|(index, event)| envelope(index as u64, &event))
        .collect();
    log.append_batch(&envelopes).unwrap();
    envelopes
}

fn assistant(text: &str) -> SessionEvent {
    SessionEvent::AssistantMessage {
        turn_id: turn_id(),
        step_id: step_id(),
        content: vec![AssistantPart::Text {
            text: text.to_owned(),
        }],
        provider_items: vec![],
        finish_reason: None,
    }
}

fn usage(input_tokens: u64) -> SessionEvent {
    SessionEvent::Usage {
        request_id: request_id(),
        attempt: NonZeroU32::new(1).unwrap(),
        input_tokens,
        output_tokens: 10,
        reasoning_tokens: None,
        cached_input_tokens: None,
    }
}

fn block_completed(
    id: u64,
    first: u64,
    last: u64,
    tool_results: u32,
    preview: &str,
) -> SessionEvent {
    SessionEvent::BlockCompleted {
        block_id: BlockId::new(id),
        first_seq: Seq(first),
        last_seq: Seq(last),
        chars: 0,
        tool_results,
        tools: BTreeMap::new(),
        preview: preview.to_owned(),
    }
}

fn compaction_start() -> SessionEvent {
    SessionEvent::CompactionStart {
        compaction_id: compaction_id(),
        trigger: CompactionTrigger::ModelBlocks,
    }
}

fn compaction_end() -> SessionEvent {
    SessionEvent::CompactionEnd {
        compaction_id: compaction_id(),
        status: CompactionStatus::Ok,
    }
}

fn summary(from: u64, to: u64, anchor: u64, shadowed: Vec<u64>, text: &str) -> SessionEvent {
    SessionEvent::CompactionSummary {
        compaction_id: compaction_id(),
        block_range: BlockRange::new(BlockId::new(from), BlockId::new(to)).unwrap(),
        anchor_seq: Seq(anchor),
        shadowed_seqs: shadowed.into_iter().map(Seq).collect(),
        text: text.to_owned(),
        chars: u64::try_from(text.chars().count()).unwrap(),
        chars_freed: None,
        model: None,
    }
}

fn image() -> ImageRef {
    ImageRef {
        sha256: Sha256Digest::from_bytes(b"image-bytes"),
        media_type: ImageMediaType::Png,
        bytes: NonZeroU64::new(123).unwrap(),
        width: NonZeroU32::new(4).unwrap(),
        height: NonZeroU32::new(5).unwrap(),
        name: Some("pic.png".to_owned()),
    }
}

fn tools(root: &TempDir, redactor: SecretRedactor) -> ContextTools {
    ContextTools::new(
        root.path().to_path_buf(),
        redactor,
        ContextBudget::default(),
    )
}

#[test]
fn descriptors_expose_v1_context_tool_shapes() {
    let descriptors = descriptors();
    let names: Vec<String> = descriptors
        .iter()
        .map(|descriptor| descriptor.name.to_string())
        .collect();
    assert_eq!(
        names,
        vec!["context.stats", "context.compact", "context.recall"]
    );
    let stats = &descriptors[0];
    let stats_params: Vec<&str> = stats
        .params
        .iter()
        .map(|param| param.name.as_str())
        .collect();
    assert_eq!(stats_params, vec!["range", "limit", "offset"]);
    assert!(stats.annotations.read_only, "stats is read-only");
    let compact = &descriptors[1];
    let compact_params: Vec<&str> = compact
        .params
        .iter()
        .map(|param| param.name.as_str())
        .collect();
    assert_eq!(compact_params, vec!["ranges", "drop_images_before"]);
    assert!(!compact.annotations.read_only, "compact mutates projection");
    let recall = &descriptors[2];
    let recall_params: Vec<&str> = recall
        .params
        .iter()
        .map(|param| param.name.as_str())
        .collect();
    assert_eq!(recall_params, vec!["block_id", "offset", "limit"]);
    assert!(recall.annotations.read_only, "recall is read-only");
}

#[test]
fn stats_reports_exact_budget_and_empty_compactable() {
    let root = tempfile::tempdir().unwrap();
    let session_id = session(1);
    write_session(
        root.path(),
        session_id,
        vec![
            SessionEvent::TurnStart { turn_id: turn_id() },
            SessionEvent::UserMessage {
                turn_id: turn_id(),
                content: vec![UserContentPart::Text {
                    text: "hello".to_owned(),
                }],
            },
        ],
    );
    let context = tools(&root, SecretRedactor::empty());
    let stats = context
        .stats(&tool_context(session_id), &ContextStatsArgs::default())
        .unwrap();
    assert_eq!(stats.last_input_tokens, None);
    assert_eq!(stats.context_window.get(), 1_000_000);
    assert_eq!(stats.output_limit_tokens.get(), 128_000);
    assert_eq!(stats.effective_input_tokens, 869_952);
    let thresholds = CompactionThresholds::default();
    assert_eq!(
        stats.reminder_ratio,
        thresholds.reminder.as_ratio_of(1_000_000)
    );
    assert_eq!(
        stats.hard_push_ratio,
        thresholds.hard_push.as_ratio_of(1_000_000)
    );
    assert_eq!(
        stats.enforce_ratio,
        thresholds.enforce.as_ratio_of(1_000_000)
    );
    assert_eq!(
        stats.complete_ratio,
        thresholds.complete.as_ratio_of(1_000_000)
    );
    assert_eq!(stats.images.count, 0);
    assert_eq!(stats.images.bytes, 0);
    assert_eq!(stats.compactable.count, 0);
    assert_eq!(stats.compactable.from(), None);
    assert_eq!(stats.compactable.to(), None);
    assert_eq!(stats.compactable.chars, 0);
    assert_eq!(stats.compactable.tool_results, 0);
    assert_eq!(stats.summaries.count, 0);
    assert_eq!(stats.summaries.chars, 0);
    assert_eq!(stats.range, None);
    let wire = serde_json::to_value(&stats).unwrap();
    assert!(wire["last_input_tokens"].is_null(), "no usage yet");
    assert!(wire["compactable"]["from"].is_null(), "empty from is null");
    assert!(wire["compactable"]["to"].is_null(), "empty to is null");
    assert_eq!(wire["effective_input_tokens"], 869_952);
    assert_eq!(wire["reminder_ratio"], 0.4);
}

#[test]
fn stats_reports_the_last_cached_input_tokens_and_clears_them_on_compaction() {
    let root = tempfile::tempdir().unwrap();
    let session_id = session(11);
    write_session(
        root.path(),
        session_id,
        vec![
            SessionEvent::TurnStart { turn_id: turn_id() },
            assistant("hello"),
            SessionEvent::Usage {
                request_id: request_id(),
                attempt: NonZeroU32::new(1).unwrap(),
                input_tokens: 647_976,
                output_tokens: 10,
                reasoning_tokens: None,
                cached_input_tokens: Some(647_436),
            },
            block_completed(0, 1, 1, 0, "hello"),
        ],
    );
    let context = tools(&root, SecretRedactor::empty());
    let ctx = tool_context(session_id);
    let stats = context.stats(&ctx, &ContextStatsArgs::default()).unwrap();
    assert_eq!(stats.last_input_tokens, Some(647_976));
    assert_eq!(stats.last_cached_input_tokens, Some(647_436));
    assert_eq!(stats.session_cache.input_tokens, 647_976);
    assert_eq!(stats.session_cache.cached_input_tokens, 647_436);
    assert_eq!(stats.session_cache.requests, 1);
    assert_eq!(stats.since_compaction_cache, stats.session_cache);

    let compacted_session = session(12);
    write_session(
        root.path(),
        compacted_session,
        vec![
            SessionEvent::TurnStart { turn_id: turn_id() },
            assistant("hello"),
            SessionEvent::Usage {
                request_id: request_id(),
                attempt: NonZeroU32::new(1).unwrap(),
                input_tokens: 647_976,
                output_tokens: 10,
                reasoning_tokens: None,
                cached_input_tokens: Some(647_436),
            },
            block_completed(0, 1, 1, 0, "hello"),
            compaction_start(),
            summary(0, 0, 2, vec![2, 3], "summary b0"),
            compaction_end(),
        ],
    );
    let cleared = context
        .stats(
            &tool_context(compacted_session),
            &ContextStatsArgs::default(),
        )
        .unwrap();
    assert_eq!(cleared.last_input_tokens, None);
    assert_eq!(cleared.last_cached_input_tokens, None);
    assert_eq!(cleared.session_cache.input_tokens, 647_976);
    assert_eq!(cleared.session_cache.cached_input_tokens, 647_436);
    assert!(!cleared.since_compaction_cache.has_rate());
    let wire = serde_json::to_value(&cleared).unwrap();
    assert_eq!(wire["session_cache"]["cached_input_tokens"], 647_436);
    assert_eq!(wire["since_compaction_cache"]["requests"], 0);
}

#[test]
fn stats_range_rejects_unknown_endpoints() {
    let root = tempfile::tempdir().unwrap();
    let session_id = session(14);
    write_session(
        root.path(),
        session_id,
        vec![
            SessionEvent::TurnStart { turn_id: turn_id() },
            assistant("hello"),
            block_completed(0, 1, 1, 0, "hello"),
        ],
    );
    let context = tools(&root, SecretRedactor::empty());
    let unknown = context.stats(
        &tool_context(session_id),
        &ContextStatsArgs {
            range: Some(BlockRange::new(BlockId::new(0), BlockId::new(9)).unwrap()),
            ..ContextStatsArgs::default()
        },
    );
    assert!(
        matches!(
            unknown,
            Err(ToolError::Compaction(CompactionError::UnknownBlock { .. }))
        ),
        "{unknown:?}"
    );
}

#[test]
fn stats_reports_block_turn_ids_and_the_protected_user_seq() {
    let root = tempfile::tempdir().unwrap();
    let session_id = session(13);
    write_session(
        root.path(),
        session_id,
        vec![
            SessionEvent::TurnStart { turn_id: turn_id() },
            SessionEvent::UserMessage {
                turn_id: turn_id(),
                content: vec![UserContentPart::Text {
                    text: "do work".to_owned(),
                }],
            },
            assistant("answer"),
            block_completed(0, 2, 2, 0, "answer"),
        ],
    );
    let context = tools(&root, SecretRedactor::empty());
    let stats = context
        .stats(
            &tool_context(session_id),
            &ContextStatsArgs {
                range: Some(BlockRange::new(BlockId::new(0), BlockId::new(0)).unwrap()),
                ..ContextStatsArgs::default()
            },
        )
        .unwrap();
    assert_eq!(stats.protected_user_seq, Some(Seq(1)));
    let range = stats.range.unwrap();
    assert_eq!(range.blocks.len(), 1);
    assert_eq!(range.blocks[0].turn_id, Some(turn_id()));
}

#[test]
fn stats_range_pages_block_rows_with_a_default_limit_and_validates_the_window() {
    let root = tempfile::tempdir().unwrap();
    let session_id = session(9);
    let mut events = vec![SessionEvent::TurnStart { turn_id: turn_id() }];
    for index in 0..5u64 {
        let seq = index * 2 + 1;
        events.push(assistant(&format!("answer {index}")));
        events.push(block_completed(
            index,
            seq,
            seq,
            0,
            &format!("answer {index}"),
        ));
    }
    write_session(root.path(), session_id, events);
    let context = tools(&root, SecretRedactor::empty());
    let ctx = tool_context(session_id);
    let range = BlockRange::new(BlockId::new(0), BlockId::new(4)).unwrap();

    let all = context
        .stats(
            &ctx,
            &ContextStatsArgs {
                range: Some(range),
                ..ContextStatsArgs::default()
            },
        )
        .unwrap()
        .range
        .unwrap();
    assert_eq!(all.blocks_total, 5);
    assert_eq!(all.blocks_offset, 0);
    assert!(!all.truncated);
    assert_eq!(all.blocks.len(), 5);
    assert_eq!(all.blocks[0].id, BlockId::new(0));

    let page = context
        .stats(
            &ctx,
            &ContextStatsArgs {
                range: Some(range),
                limit: Some(2),
                offset: None,
            },
        )
        .unwrap()
        .range
        .unwrap();
    assert_eq!(page.blocks_total, 5);
    assert!(page.truncated);
    assert_eq!(
        page.blocks.iter().map(|row| row.id).collect::<Vec<_>>(),
        vec![BlockId::new(0), BlockId::new(1)]
    );
    assert_eq!(page.chars, all.chars, "totals cover the whole range");

    let second = context
        .stats(
            &ctx,
            &ContextStatsArgs {
                range: Some(range),
                limit: Some(2),
                offset: Some(2),
            },
        )
        .unwrap()
        .range
        .unwrap();
    assert_eq!(second.blocks_offset, 2);
    assert!(second.truncated);
    assert_eq!(
        second.blocks.iter().map(|row| row.id).collect::<Vec<_>>(),
        vec![BlockId::new(2), BlockId::new(3)]
    );

    let last = context
        .stats(
            &ctx,
            &ContextStatsArgs {
                range: Some(range),
                limit: Some(2),
                offset: Some(4),
            },
        )
        .unwrap()
        .range
        .unwrap();
    assert!(!last.truncated);
    assert_eq!(
        last.blocks.iter().map(|row| row.id).collect::<Vec<_>>(),
        vec![BlockId::new(4)]
    );

    let zero = context.stats(
        &ctx,
        &ContextStatsArgs {
            range: Some(range),
            limit: Some(0),
            offset: None,
        },
    );
    assert!(matches!(zero, Err(ToolError::Validation { .. })));

    let huge = context.stats(
        &ctx,
        &ContextStatsArgs {
            range: Some(range),
            limit: Some(MAX_STATS_RANGE_LIMIT + 1),
            offset: None,
        },
    );
    assert!(matches!(huge, Err(ToolError::Validation { .. })));

    let without_range = context.stats(
        &ctx,
        &ContextStatsArgs {
            range: None,
            limit: Some(2),
            offset: None,
        },
    );
    assert!(matches!(without_range, Err(ToolError::Validation { .. })));
}

#[test]
fn stats_counts_live_blocks_summaries_images_and_intersecting_rows() {
    let root = tempfile::tempdir().unwrap();
    let session_id = session(2);
    let envelopes = write_session(
        root.path(),
        session_id,
        vec![
            SessionEvent::TurnStart { turn_id: turn_id() },
            SessionEvent::UserMessage {
                turn_id: turn_id(),
                content: vec![
                    UserContentPart::Text {
                        text: "look".to_owned(),
                    },
                    UserContentPart::Image(image()),
                ],
            },
            assistant("hello"),
            SessionEvent::ToolCall {
                call_id: call_id(),
                turn_id: turn_id(),
                step_id: step_id(),
                payload: ToolCallPayload::RunCode(RunCodeArgs {
                    code: "print(1)".to_owned(),
                    timeout: None,
                }),
            },
            SessionEvent::ToolResult {
                call_id: call_id(),
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                    text: "1".to_owned(),
                }),
                duration: Duration::ZERO,
            },
            block_completed(0, 2, 4, 1, "hello"),
            assistant("world"),
            block_completed(1, 6, 6, 0, "world"),
            compaction_start(),
            summary(0, 0, 2, vec![2, 3, 4, 5], "summary b0"),
            compaction_end(),
            usage(500_000),
        ],
    );
    let context = tools(&root, SecretRedactor::empty());
    let ctx = tool_context(session_id);
    let stats = context.stats(&ctx, &ContextStatsArgs::default()).unwrap();
    assert_eq!(stats.last_input_tokens, Some(500_000));
    assert_eq!(stats.images.count, 1);
    assert_eq!(stats.images.bytes, 123);
    assert_eq!(stats.compactable.count, 1);
    assert_eq!(stats.compactable.from(), Some(BlockId::new(1)));
    assert_eq!(stats.compactable.to(), Some(BlockId::new(1)));
    let b1_chars = compute_block_chars(&envelopes, Seq(6), Seq(6), BlockId::new(1));
    assert_eq!(b1_chars, 5);
    assert_eq!(stats.compactable.chars, b1_chars);
    assert_eq!(stats.compactable.tool_results, 0);
    assert_eq!(stats.summaries.count, 1);
    assert_eq!(stats.summaries.chars, 10);
    let full = context
        .stats(
            &ctx,
            &ContextStatsArgs {
                range: Some(BlockRange::new(BlockId::new(0), BlockId::new(1)).unwrap()),
                ..ContextStatsArgs::default()
            },
        )
        .unwrap();
    let range = full.range.unwrap();
    assert_eq!(range.from, BlockId::new(0));
    assert_eq!(range.to, BlockId::new(1));
    assert_eq!(range.chars, b1_chars);
    assert_eq!(range.tool_results, 0);
    assert_eq!(range.blocks.len(), 1);
    assert_eq!(range.blocks[0].id, BlockId::new(1));
    assert_eq!(range.blocks[0].chars, b1_chars);
    assert_eq!(range.blocks[0].preview, "world");
    assert_eq!(range.summaries.len(), 1);
    assert_eq!(range.summaries[0].block_range.from, BlockId::new(0));
    assert_eq!(range.summaries[0].block_range.to, BlockId::new(0));
    assert_eq!(range.summaries[0].chars, 10);
    let partial = context
        .stats(
            &ctx,
            &ContextStatsArgs {
                range: Some(BlockRange::new(BlockId::new(0), BlockId::new(0)).unwrap()),
                ..ContextStatsArgs::default()
            },
        )
        .unwrap();
    let partial_range = partial.range.unwrap();
    assert!(partial_range.blocks.is_empty(), "no live blocks in b0..b0");
    assert_eq!(partial_range.chars, 0);
    assert_eq!(partial_range.tool_results, 0);
    assert_eq!(partial_range.summaries.len(), 1);
    assert_eq!(
        partial_range.summaries[0].block_range,
        BlockRange::new(BlockId::new(0), BlockId::new(0)).unwrap()
    );
}

#[test]
fn stats_measured_tokens_are_exact_or_omitted_and_cleared_after_compaction() {
    let root = tempfile::tempdir().unwrap();

    let measured_session = session(3);
    write_session(
        root.path(),
        measured_session,
        vec![
            usage(1_000),
            assistant("alpha"),
            SessionEvent::ToolCall {
                call_id: call_id(),
                turn_id: turn_id(),
                step_id: step_id(),
                payload: ToolCallPayload::RunCode(RunCodeArgs {
                    code: "print(1)".to_owned(),
                    timeout: None,
                }),
            },
            SessionEvent::ToolResult {
                call_id: call_id(),
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                    text: "1".to_owned(),
                }),
                duration: Duration::ZERO,
            },
            block_completed(0, 1, 3, 1, "alpha"),
            usage(2_500),
        ],
    );
    let context = tools(&root, SecretRedactor::empty());
    let measured = context
        .stats(
            &tool_context(measured_session),
            &ContextStatsArgs {
                range: Some(BlockRange::new(BlockId::new(0), BlockId::new(0)).unwrap()),
                ..ContextStatsArgs::default()
            },
        )
        .unwrap();
    assert_eq!(measured.last_input_tokens, Some(2_500));
    let row = &measured.range.unwrap().blocks[0];
    assert_eq!(row.measured_tokens, Some(1_500));
    assert_eq!(row.tool_results, 1);

    let inexact_session = session(4);
    write_session(
        root.path(),
        inexact_session,
        vec![
            usage(1_000),
            assistant("a"),
            block_completed(0, 1, 1, 0, "a"),
            assistant("b"),
            block_completed(1, 3, 3, 0, "b"),
            usage(3_000),
        ],
    );
    let inexact = context
        .stats(
            &tool_context(inexact_session),
            &ContextStatsArgs {
                range: Some(BlockRange::new(BlockId::new(0), BlockId::new(1)).unwrap()),
                ..ContextStatsArgs::default()
            },
        )
        .unwrap();
    for row in &inexact.range.unwrap().blocks {
        assert_eq!(
            row.measured_tokens, None,
            "another block between usages makes the delta inexact"
        );
    }

    let cleared_session = session(5);
    write_session(
        root.path(),
        cleared_session,
        vec![
            usage(100),
            assistant("x"),
            block_completed(0, 1, 1, 0, "x"),
            compaction_start(),
            summary(0, 0, 1, vec![1, 2], "s"),
            compaction_end(),
        ],
    );
    let cleared = context
        .stats(&tool_context(cleared_session), &ContextStatsArgs::default())
        .unwrap();
    assert_eq!(
        cleared.last_input_tokens, None,
        "committed compaction clears provider usage"
    );
    assert_eq!(cleared.compactable.count, 0);
    assert_eq!(cleared.summaries.count, 1);
    assert_eq!(cleared.summaries.chars, 1);
}

#[test]
fn recall_renders_original_content_without_reasoning_after_compaction() {
    let root = tempfile::tempdir().unwrap();
    let session_id = session(6);
    write_session(
        root.path(),
        session_id,
        vec![
            SessionEvent::TurnStart { turn_id: turn_id() },
            SessionEvent::UserMessage {
                turn_id: turn_id(),
                content: vec![UserContentPart::Text {
                    text: "please check".to_owned(),
                }],
            },
            SessionEvent::AssistantMessage {
                turn_id: turn_id(),
                step_id: step_id(),
                content: vec![
                    AssistantPart::Text {
                        text: "Let me check.".to_owned(),
                    },
                    AssistantPart::Reasoning {
                        text: "hidden reasoning canary".to_owned(),
                    },
                ],
                provider_items: vec![],
                finish_reason: None,
            },
            SessionEvent::ToolCall {
                call_id: call_id(),
                turn_id: turn_id(),
                step_id: step_id(),
                payload: ToolCallPayload::RunCode(RunCodeArgs {
                    code: "print(42)".to_owned(),
                    timeout: None,
                }),
            },
            SessionEvent::ToolResult {
                call_id: call_id(),
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                    text: "42\n".to_owned(),
                }),
                duration: Duration::ZERO,
            },
            block_completed(0, 2, 4, 1, "Let me check."),
            assistant("second answer"),
            block_completed(1, 6, 6, 0, "second answer"),
            compaction_start(),
            SessionEvent::CompactionPrune {
                compaction_id: compaction_id(),
                target_seq: Seq(4),
                action: PruneAction::ToolResultsDropped {
                    block_id: BlockId::new(0),
                    replacement_text: "[block 0 · tool result dropped]".to_owned(),
                },
            },
            summary(0, 1, 2, vec![2, 3, 4, 5, 6, 7], "merged summary"),
            compaction_end(),
        ],
    );
    let context = tools(&root, SecretRedactor::empty());
    let ctx = tool_context(session_id);
    let recalled = context
        .recall(
            &ctx,
            &ContextRecallArgs {
                block_id: BlockId::new(0),
                offset: None,
                limit: None,
            },
        )
        .unwrap();
    let expected = "Let me check.\n\n[tool call call_1] run_code\n{\"code\":\"print(42)\"}\n\n[tool result call_1]\n42\n";
    assert_eq!(recalled.text, expected);
    assert_eq!(recalled.offset, 0);
    assert_eq!(
        recalled.total_chars,
        u64::try_from(expected.chars().count()).unwrap()
    );
    assert!(!recalled.truncated, "the whole block fits one page");
    assert!(!recalled.text.contains("hidden reasoning canary"));
    assert!(!recalled.text.contains("merged summary"));
    assert!(!recalled.text.contains("tool result dropped"));
    let second = context
        .recall(
            &ctx,
            &ContextRecallArgs {
                block_id: BlockId::new(1),
                offset: None,
                limit: None,
            },
        )
        .unwrap();
    assert_eq!(second.text, "second answer");
}

#[test]
fn recall_pages_by_unicode_characters_and_validates_limits() {
    let root = tempfile::tempdir().unwrap();
    let session_id = session(7);
    write_session(
        root.path(),
        session_id,
        vec![
            assistant("é中😀abc"),
            block_completed(0, 0, 0, 0, "unicode"),
        ],
    );
    let context = tools(&root, SecretRedactor::empty());
    let ctx = tool_context(session_id);
    let page = |offset: Option<u64>, limit: Option<u64>| {
        context.recall(
            &ctx,
            &ContextRecallArgs {
                block_id: BlockId::new(0),
                offset,
                limit,
            },
        )
    };
    let whole = page(None, None).unwrap();
    assert_eq!(whole.text, "é中😀abc");
    assert_eq!(whole.total_chars, 6);
    assert!(!whole.truncated, "six characters fit the default page");
    let first = page(Some(0), Some(2)).unwrap();
    assert_eq!(first.text, "é中");
    assert_eq!(first.offset, 0);
    assert_eq!(first.total_chars, 6);
    assert!(first.truncated, "more characters remain");
    let second = page(Some(2), Some(2)).unwrap();
    assert_eq!(second.text, "😀a");
    assert_eq!(second.offset, 2);
    assert!(second.truncated, "more characters remain");
    let third = page(Some(4), Some(2)).unwrap();
    assert_eq!(third.text, "bc");
    assert_eq!(third.offset, 4);
    assert!(!third.truncated, "last page is complete");
    let exact_end = page(Some(6), Some(2)).unwrap();
    assert_eq!(exact_end.text, "");
    assert_eq!(exact_end.offset, 6);
    assert_eq!(exact_end.total_chars, 6);
    assert!(!exact_end.truncated);
    let past_end = page(Some(100), Some(2)).unwrap();
    assert_eq!(past_end.text, "");
    assert_eq!(past_end.offset, 100);
    assert!(!past_end.truncated);
    assert!(matches!(
        page(None, Some(0)),
        Err(ToolError::Validation { .. })
    ));
    assert!(matches!(
        page(None, Some(16_001)),
        Err(ToolError::Validation { .. })
    ));
    assert!(page(None, Some(16_000)).is_ok(), "16000 is the maximum");

    let long_session = session(8);
    write_session(
        root.path(),
        long_session,
        vec![
            assistant(&"x".repeat(9_000)),
            block_completed(0, 0, 0, 0, "long"),
        ],
    );
    let long = context
        .recall(
            &tool_context(long_session),
            &ContextRecallArgs {
                block_id: BlockId::new(0),
                offset: None,
                limit: None,
            },
        )
        .unwrap();
    assert_eq!(long.text.chars().count(), 8_000);
    assert_eq!(long.total_chars, 9_000);
    assert!(long.truncated, "default page truncates a long block");
}

#[test]
fn recall_unknown_and_uncompleted_blocks_return_typed_unknown_block() {
    let root = tempfile::tempdir().unwrap();
    let completed_session = session(9);
    write_session(
        root.path(),
        completed_session,
        vec![assistant("x"), block_completed(0, 0, 0, 0, "x")],
    );
    let uncompleted_session = session(10);
    write_session(root.path(), uncompleted_session, vec![assistant("x")]);
    let context = tools(&root, SecretRedactor::empty());
    let unknown = context
        .recall(
            &tool_context(completed_session),
            &ContextRecallArgs {
                block_id: BlockId::new(1),
                offset: None,
                limit: None,
            },
        )
        .unwrap_err();
    assert!(matches!(
        unknown,
        ToolError::Compaction(CompactionError::UnknownBlock { .. })
    ));
    assert_eq!(unknown.to_wire_record().code, ToolErrorCode::UnknownBlock);
    let uncompleted = context
        .recall(
            &tool_context(uncompleted_session),
            &ContextRecallArgs {
                block_id: BlockId::new(0),
                offset: None,
                limit: None,
            },
        )
        .unwrap_err();
    assert!(matches!(
        uncompleted,
        ToolError::Compaction(CompactionError::UnknownBlock { .. })
    ));
}

#[test]
fn recall_redacts_secrets_and_omits_image_metadata() {
    let root = tempfile::tempdir().unwrap();
    let session_id = session(11);
    write_session(
        root.path(),
        session_id,
        vec![
            SessionEvent::UserMessage {
                turn_id: turn_id(),
                content: vec![
                    UserContentPart::Text {
                        text: "look ".to_owned(),
                    },
                    UserContentPart::Image(image()),
                ],
            },
            assistant("recall-secret-canary"),
            block_completed(0, 0, 1, 0, "redact"),
        ],
    );
    let redactor = SecretRedactor::new(["recall-secret-canary"]).unwrap();
    let context = tools(&root, redactor);
    let recalled = context
        .recall(
            &tool_context(session_id),
            &ContextRecallArgs {
                block_id: BlockId::new(0),
                offset: None,
                limit: None,
            },
        )
        .unwrap();
    assert_eq!(recalled.text, "look [image omitted]\n\n[REDACTED]");
    assert!(!recalled.text.contains("recall-secret-canary"));
    assert!(!recalled.text.contains("pic.png"));
    assert!(!recalled.text.contains("image-bytes"));
    assert!(
        !recalled
            .text
            .contains(&Sha256Digest::from_bytes(b"image-bytes").to_hex())
    );
}

#[test]
fn recall_of_merged_summary_originals_still_works() {
    let root = tempfile::tempdir().unwrap();
    let session_id = session(12);
    write_session(
        root.path(),
        session_id,
        vec![
            assistant("original zero"),
            block_completed(0, 0, 0, 0, "zero"),
            assistant("original one"),
            block_completed(1, 2, 2, 0, "one"),
            compaction_start(),
            summary(0, 1, 0, vec![0, 1, 2, 3], "first summary"),
            compaction_end(),
            compaction_start(),
            summary(0, 1, 0, vec![0, 1, 2, 3, 5, 7], "merged summary"),
            compaction_end(),
        ],
    );
    let context = tools(&root, SecretRedactor::empty());
    let ctx = tool_context(session_id);
    for (block_id, expected) in [(0u64, "original zero"), (1, "original one")] {
        let recalled = context
            .recall(
                &ctx,
                &ContextRecallArgs {
                    block_id: BlockId::new(block_id),
                    offset: None,
                    limit: None,
                },
            )
            .unwrap();
        assert_eq!(recalled.text, expected);
    }
}

#[test]
fn turn_end_events_do_not_change_stats_compactable() {
    let root = tempfile::tempdir().unwrap();
    let session_id = session(13);
    write_session(
        root.path(),
        session_id,
        vec![
            SessionEvent::TurnStart { turn_id: turn_id() },
            assistant("answer"),
            block_completed(0, 1, 1, 0, "answer"),
            SessionEvent::TurnEnd {
                turn_id: turn_id(),
                reason: TurnEndReason::Complete,
            },
        ],
    );
    let context = tools(&root, SecretRedactor::empty());
    let stats = context
        .stats(&tool_context(session_id), &ContextStatsArgs::default())
        .unwrap();
    assert_eq!(stats.compactable.count, 1);
    assert_eq!(stats.compactable.from(), Some(BlockId::new(0)));
    let tools_map: BTreeMap<ToolName, u32> = stats
        .range
        .map(|range| range.blocks[0].tools.clone())
        .unwrap_or_default();
    assert!(tools_map.is_empty(), "no nested tool calls recorded");
}
