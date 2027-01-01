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
        vec![
            "context.stats",
            "context.compact",
            "context.recall",
            "context.source",
        ]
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

fn write_segmented_session(
    root: &Path,
    session_id: SessionId,
    segments: usize,
    old_text: &str,
    recent_text: &str,
) -> (Vec<EventEnvelope>, Vec<String>) {
    let dir = SessionDir::for_session(root, &session_id);
    dir.ensure_layout().unwrap();
    let log = JsonlLog::for_session(&dir);
    let header = SessionHeader::new(
        session_id,
        "2026-01-02T03:04:05.006Z".parse().unwrap(),
        PathBuf::from("/workspace"),
        "0.0.0",
    );
    log.create(&header).unwrap();
    let mut seq = 0u64;
    let mut initial = Vec::new();
    let system_text = "harness prompt";
    initial.push(EventEnvelope::new(
        Seq(seq),
        "2026-01-02T03:04:05.006Z".parse().unwrap(),
        SessionEvent::SystemMessage {
            text: system_text.to_owned(),
            sha256: Sha256Digest::from_bytes(system_text.as_bytes()),
        },
    ));
    seq += 1;
    log.append_batch(&initial).unwrap();
    let mut shadowed: Vec<u64> = Vec::new();
    let mut prev_summary: Option<(u64, u64)> = None;
    let mut segment_paths = Vec::new();
    for i in 0..segments {
        let text = if i == 0 {
            old_text.to_owned()
        } else {
            format!("old-block-{i}")
        };
        let assistant_seq = seq;
        let compaction_id: CompactionId = format!("0190f3a0-7c1e-7b2a-9d55-{:012x}", 0x2000 + i)
            .parse()
            .unwrap();
        let anchor = prev_summary.map_or(assistant_seq, |(_, anchor)| anchor);
        if let Some((prev_event, prev_anchor)) = prev_summary {
            shadowed.push(prev_event);
            shadowed.push(prev_anchor);
        }
        shadowed.push(assistant_seq);
        let cycle = vec![
            EventEnvelope::new(
                Seq(seq),
                "2026-01-02T03:04:05.006Z".parse().unwrap(),
                assistant(&text),
            ),
            EventEnvelope::new(
                Seq(seq + 1),
                "2026-01-02T03:04:05.006Z".parse().unwrap(),
                block_completed(i as u64, assistant_seq, assistant_seq, 0, &text),
            ),
            EventEnvelope::new(
                Seq(seq + 2),
                "2026-01-02T03:04:05.006Z".parse().unwrap(),
                SessionEvent::Usage {
                    request_id: request_id(),
                    attempt: NonZeroU32::MIN,
                    input_tokens: 1_000 + i as u64,
                    output_tokens: 10,
                    reasoning_tokens: None,
                    cached_input_tokens: Some(500 + i as u64),
                },
            ),
            EventEnvelope::new(
                Seq(seq + 3),
                "2026-01-02T03:04:05.006Z".parse().unwrap(),
                SessionEvent::CompactionStart {
                    compaction_id,
                    trigger: CompactionTrigger::ModelBlocks,
                },
            ),
            EventEnvelope::new(
                Seq(seq + 4),
                "2026-01-02T03:04:05.006Z".parse().unwrap(),
                SessionEvent::CompactionSummary {
                    compaction_id,
                    block_range: BlockRange::new(BlockId::new(0), BlockId::new(i as u64)).unwrap(),
                    anchor_seq: Seq(anchor),
                    shadowed_seqs: shadowed.iter().map(|seq| Seq(*seq)).collect(),
                    text: "live summary".to_owned(),
                    chars: 12,
                    chars_freed: None,
                    model: None,
                },
            ),
            EventEnvelope::new(
                Seq(seq + 5),
                "2026-01-02T03:04:05.006Z".parse().unwrap(),
                SessionEvent::CompactionEnd {
                    compaction_id,
                    status: CompactionStatus::Ok,
                },
            ),
        ];
        let summary_seq = seq + 4;
        log.append_batch(&cycle).unwrap();
        let report = log
            .split_after_compaction(6, "2026-01-02T03:04:05.006Z".parse().unwrap())
            .unwrap()
            .expect("each cycle should split");
        segment_paths.push(report.segment_path);
        prev_summary = Some((summary_seq, anchor));
        seq = report.checkpoint_seq.0 + 1;
    }
    let recent_assistant_seq = seq;
    let tail = vec![
        EventEnvelope::new(
            Seq(seq),
            "2026-01-02T03:04:05.006Z".parse().unwrap(),
            assistant(recent_text),
        ),
        EventEnvelope::new(
            Seq(seq + 1),
            "2026-01-02T03:04:05.006Z".parse().unwrap(),
            block_completed(
                segments as u64,
                recent_assistant_seq,
                recent_assistant_seq,
                0,
                recent_text,
            ),
        ),
    ];
    log.append_batch(&tail).unwrap();
    (log.read_valid_prefix().unwrap().events, segment_paths)
}

#[test]
fn stats_uses_active_checkpoint_and_matches_full_reconstruction() {
    let root = tempfile::tempdir().unwrap();
    let session_id = session(20);
    let old_text = format!("old-block-0-{}", "x".repeat(120));
    let recent_text = "recent live answer";
    let (full_events, _segments) =
        write_segmented_session(root.path(), session_id, 3, &old_text, recent_text);
    let context = tools(&root, SecretRedactor::empty());
    let ctx = tool_context(session_id);
    let stats = context.stats(&ctx, &ContextStatsArgs::default()).unwrap();
    let origin = placeholder_origin();
    let full = ProjectionEngine::derive_model_history(&full_events, &origin, None);
    assert_eq!(stats.last_input_tokens, full.last_input_tokens);
    assert_eq!(
        stats.last_cached_input_tokens,
        full.last_cached_input_tokens
    );
    assert_eq!(stats.session_cache, full.session_cache);
    assert_eq!(stats.session_cache.requests, 3);
    assert_eq!(stats.since_compaction_cache, full.since_compaction_cache);
    assert_eq!(stats.protected_user_seq, full.protected_user_seq);
    assert_eq!(stats.images, full.images);
    assert_eq!(stats.compactable, full.compactable_aggregate());
    assert_eq!(stats.summaries, full.summary_aggregate());
    assert_eq!(stats.compactable.count, 1);
    assert_eq!(stats.summaries.count, 1);
    assert_eq!(stats.compactable.from(), Some(BlockId::new(3)));

    let range = context
        .stats(
            &ctx,
            &ContextStatsArgs {
                range: Some(BlockRange::new(BlockId::new(0), BlockId::new(3)).unwrap()),
                limit: None,
                offset: None,
            },
        )
        .unwrap()
        .range
        .expect("range stats present");
    assert_eq!(range.blocks_total, 1);
    assert_eq!(range.blocks.len(), 1);
    assert_eq!(range.blocks[0].id, BlockId::new(3));
    assert_eq!(range.summaries.len(), 1);
}

#[test]
fn recall_reads_shadowed_blocks_from_sealed_history_with_exact_paging() {
    let root = tempfile::tempdir().unwrap();
    let session_id = session(21);
    let old_text = format!("old-block-0-{}", "é中😀".repeat(3_000));
    let recent_text = "recent live answer";
    let (_full_events, _segments) =
        write_segmented_session(root.path(), session_id, 3, &old_text, recent_text);
    let context = tools(&root, SecretRedactor::empty());
    let ctx = tool_context(session_id);
    let whole = context
        .recall(
            &ctx,
            &ContextRecallArgs {
                block_id: BlockId::new(0),
                offset: None,
                limit: Some(16_000),
            },
        )
        .unwrap();
    assert_eq!(whole.text, old_text);
    assert_eq!(
        whole.total_chars,
        u64::try_from(old_text.chars().count()).unwrap()
    );
    assert!(!whole.truncated);

    let first = context
        .recall(
            &ctx,
            &ContextRecallArgs {
                block_id: BlockId::new(0),
                offset: None,
                limit: Some(8_000),
            },
        )
        .unwrap();
    let second = context
        .recall(
            &ctx,
            &ContextRecallArgs {
                block_id: BlockId::new(0),
                offset: Some(8_000),
                limit: Some(8_000),
            },
        )
        .unwrap();
    assert_eq!(first.text.chars().count(), 8_000);
    assert!(first.truncated);
    assert_eq!(
        first.text,
        context
            .recall(
                &ctx,
                &ContextRecallArgs {
                    block_id: BlockId::new(0),
                    offset: None,
                    limit: Some(8_000),
                },
            )
            .unwrap()
            .text
    );
    assert_eq!(second.offset, 8_000);
    let joined: String = first.text.chars().chain(second.text.chars()).collect();
    assert_eq!(joined, old_text);

    let recent = context
        .recall(
            &ctx,
            &ContextRecallArgs {
                block_id: BlockId::new(3),
                offset: None,
                limit: None,
            },
        )
        .unwrap();
    assert_eq!(recent.text, recent_text);
}

#[test]
fn recall_reports_integrity_errors_when_sealed_history_is_damaged() {
    let root = tempfile::tempdir().unwrap();
    let session_id = session(22);
    let old_text = "old shadowed block";
    let recent_text = "recent live answer";
    let (_full_events, segments) =
        write_segmented_session(root.path(), session_id, 2, old_text, recent_text);
    let dir = SessionDir::for_session(root.path(), &session_id);
    let oldest = dir.events_path().parent().unwrap().join(&segments[0]);
    std::fs::remove_file(&oldest).unwrap();
    let context = tools(&root, SecretRedactor::empty());
    let ctx = tool_context(session_id);
    let error = context
        .recall(
            &ctx,
            &ContextRecallArgs {
                block_id: BlockId::new(0),
                offset: None,
                limit: None,
            },
        )
        .unwrap_err();
    assert!(matches!(error, ToolError::Io { .. }), "{error:?}");
    assert!(
        error.to_string().contains("corrupt") || error.to_string().contains("sealed"),
        "{error}"
    );
    let recent = context
        .recall(
            &ctx,
            &ContextRecallArgs {
                block_id: BlockId::new(2),
                offset: None,
                limit: None,
            },
        )
        .unwrap();
    assert_eq!(recent.text, recent_text);
    let stats = context.stats(&ctx, &ContextStatsArgs::default()).unwrap();
    assert_eq!(stats.compactable.from(), Some(BlockId::new(2)));
    assert_eq!(stats.summaries.count, 1);
}

#[test]
fn recall_reads_block_compacted_inside_the_active_segment_from_active_events() {
    let root = tempfile::tempdir().unwrap();
    let session_id = session(27);
    let old_text = "old sealed block";
    let recent_text = "recent live answer";
    write_segmented_session(root.path(), session_id, 2, old_text, recent_text);
    let dir = SessionDir::for_session(root.path(), &session_id);
    let log = JsonlLog::for_session(&dir);
    let active = log.read_active_prefix().unwrap();
    let segment = active
        .header
        .segment()
        .expect("active segment metadata after a split");
    let next = active.next_seq();
    let active_first = segment.first_seq;
    let active_text = "block compacted inside the active segment";
    let completed_seq = next.0 + 1;
    let compaction_id: CompactionId = "0190f3a0-7c1e-7b2a-9d55-00000000a027".parse().unwrap();
    let ts: jiff::Timestamp = "2026-01-02T03:04:05.006Z".parse().unwrap();
    let cycle = vec![
        EventEnvelope::new(Seq(next.0), ts, assistant(active_text)),
        EventEnvelope::new(
            Seq(completed_seq),
            ts,
            block_completed(3, next.0, next.0, 0, active_text),
        ),
        EventEnvelope::new(
            Seq(completed_seq + 1),
            ts,
            SessionEvent::CompactionStart {
                compaction_id,
                trigger: CompactionTrigger::ModelBlocks,
            },
        ),
        EventEnvelope::new(
            Seq(completed_seq + 2),
            ts,
            SessionEvent::CompactionSummary {
                compaction_id,
                block_range: BlockRange::new(BlockId::new(3), BlockId::new(3)).unwrap(),
                anchor_seq: Seq(next.0),
                shadowed_seqs: vec![Seq(next.0)],
                text: "active summary".to_owned(),
                chars: 14,
                chars_freed: None,
                model: None,
            },
        ),
        EventEnvelope::new(
            Seq(completed_seq + 3),
            ts,
            SessionEvent::CompactionEnd {
                compaction_id,
                status: CompactionStatus::Ok,
            },
        ),
    ];
    log.append_batch(&cycle).unwrap();
    assert!(
        next >= active_first,
        "new block is created inside the active segment's sequence range"
    );
    assert!(
        log.read_active_prefix().unwrap().header.segment().is_some(),
        "session stays segmented without another split"
    );
    let context = tools(&root, SecretRedactor::empty());
    let recalled = context
        .recall(
            &tool_context(session_id),
            &ContextRecallArgs {
                block_id: BlockId::new(3),
                offset: None,
                limit: None,
            },
        )
        .unwrap();
    assert_eq!(recalled.text, active_text);
}

#[test]
fn stats_range_includes_archived_user_message_provenance_for_sealed_summaries() {
    let root = tempfile::tempdir().unwrap();
    let session_id = session(28);
    let old_text = "old correction CRLF";
    let _paths = write_segmented_user_source_session(root.path(), session_id, old_text);
    let context = tools(&root, SecretRedactor::empty());
    let stats = context
        .stats(
            &tool_context(session_id),
            &ContextStatsArgs {
                range: Some(BlockRange::new(BlockId::new(0), BlockId::new(0)).unwrap()),
                limit: None,
                offset: None,
            },
        )
        .unwrap()
        .range
        .expect("range stats present");
    assert_eq!(stats.summaries.len(), 1);
    assert_eq!(stats.summaries[0].user_sources, vec![Seq(2)]);
    assert_eq!(stats.summaries[0].user_source_count, 1);
    assert!(!stats.summaries[0].user_sources_truncated);
}

#[test]
fn recall_redacts_shadowed_segments_the_same_as_full_reconstruction() {
    let root = tempfile::tempdir().unwrap();
    let session_id = session(23);
    let old_text = "old secret-canary text";
    let recent_text = "recent live answer";
    write_segmented_session(root.path(), session_id, 2, old_text, recent_text);
    let redactor = SecretRedactor::new(["secret-canary"]).unwrap();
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
    assert_eq!(recalled.text, "old [REDACTED] text");
    assert!(!recalled.text.contains("secret-canary"));
}

#[test]
fn source_returns_live_and_summarized_states_with_redaction_and_paging() {
    let root = tempfile::tempdir().unwrap();
    let summarized_session = session(24);
    write_session(
        root.path(),
        summarized_session,
        vec![
            SessionEvent::TurnStart { turn_id: turn_id() },
            SessionEvent::UserMessage {
                turn_id: turn_id(),
                content: vec![
                    UserContentPart::Text {
                        text: "look ".to_owned(),
                    },
                    UserContentPart::Image(image()),
                    UserContentPart::Text {
                        text: "secret-canary é中😀abc".to_owned(),
                    },
                ],
            },
            compaction_start(),
            summary(0, 0, 1, vec![1], "s"),
            compaction_end(),
        ],
    );
    let live_session = session(25);
    write_session(
        root.path(),
        live_session,
        vec![
            SessionEvent::TurnStart { turn_id: turn_id() },
            SessionEvent::UserMessage {
                turn_id: turn_id(),
                content: vec![UserContentPart::Text {
                    text: "live message".to_owned(),
                }],
            },
        ],
    );
    let redactor = SecretRedactor::new(["secret-canary"]).unwrap();
    let context = tools(&root, redactor);
    let ctx = tool_context(summarized_session);
    let whole = context
        .source(
            &ctx,
            &ContextSourceArgs {
                seq: Seq(1),
                offset: None,
                limit: None,
            },
        )
        .unwrap();
    let expected = "look [image omitted][REDACTED] é中😀abc";
    assert_eq!(whole.text, expected);
    assert_eq!(whole.source.seq(), Seq(1));
    assert_eq!(
        whole.state,
        SourceState::Summarized {
            summary_seq: Seq(3),
            block_range: BlockRange::new(BlockId::new(0), BlockId::new(0)).unwrap(),
        }
    );
    assert!(whole.redacted, "redaction flag reflects changed text");
    assert_eq!(
        whole.total_chars,
        u64::try_from(expected.chars().count()).unwrap()
    );
    assert!(!whole.truncated);
    assert!(!whole.text.contains("secret-canary"));
    assert!(!whole.text.contains("pic.png"));
    assert!(!whole.text.contains("image-bytes"));

    let first = context
        .source(
            &ctx,
            &ContextSourceArgs {
                seq: Seq(1),
                offset: Some(0),
                limit: Some(6),
            },
        )
        .unwrap();
    assert_eq!(first.text, "look [");
    assert!(first.truncated);
    let second = context
        .source(
            &ctx,
            &ContextSourceArgs {
                seq: Seq(1),
                offset: Some(6),
                limit: Some(10),
            },
        )
        .unwrap();
    assert_eq!(second.offset, 6);
    assert!(second.text.starts_with("image omit"));
    let joined: String = [first.text.clone(), second.text.clone()].concat();
    assert!(expected.starts_with(&joined));
    assert!(matches!(
        context.source(
            &ctx,
            &ContextSourceArgs {
                seq: Seq(1),
                offset: None,
                limit: Some(0),
            },
        ),
        Err(ToolError::Validation { .. })
    ));
    assert!(matches!(
        context.source(
            &ctx,
            &ContextSourceArgs {
                seq: Seq(1),
                offset: None,
                limit: Some(16_001),
            },
        ),
        Err(ToolError::Validation { .. })
    ));

    let live = context
        .source(
            &tool_context(live_session),
            &ContextSourceArgs {
                seq: Seq(1),
                offset: None,
                limit: None,
            },
        )
        .unwrap();
    assert_eq!(live.state, SourceState::Live);
    assert_eq!(live.text, "live message");
    assert!(!live.redacted);

    let kind = context
        .source(
            &ctx,
            &ContextSourceArgs {
                seq: Seq(0),
                offset: None,
                limit: None,
            },
        )
        .unwrap_err();
    assert!(matches!(
        kind,
        ToolError::SourceKindMismatch { seq: Seq(0) }
    ));
    assert_eq!(
        kind.to_wire_record().code,
        ToolErrorCode::SourceKindMismatch
    );
    let unknown = context
        .source(
            &ctx,
            &ContextSourceArgs {
                seq: Seq(99),
                offset: None,
                limit: None,
            },
        )
        .unwrap_err();
    assert!(matches!(unknown, ToolError::UnknownSource { seq: Seq(99) }));
    assert_eq!(unknown.to_wire_record().code, ToolErrorCode::UnknownSource);
}

fn write_segmented_user_source_session(
    root: &Path,
    session_id: SessionId,
    old_text: &str,
) -> Vec<String> {
    let dir = SessionDir::for_session(root, &session_id);
    dir.ensure_layout().unwrap();
    let log = JsonlLog::for_session(&dir);
    let header = SessionHeader::new(
        session_id,
        "2026-01-02T03:04:05.006Z".parse().unwrap(),
        PathBuf::from("/workspace"),
        "0.0.0",
    );
    log.create(&header).unwrap();
    let system_text = "harness prompt";
    let compaction_id = compaction_id();
    let cycle = vec![
        EventEnvelope::new(
            Seq(0),
            "2026-01-02T03:04:05.006Z".parse().unwrap(),
            SessionEvent::SystemMessage {
                text: system_text.to_owned(),
                sha256: Sha256Digest::from_bytes(system_text.as_bytes()),
            },
        ),
        EventEnvelope::new(
            Seq(1),
            "2026-01-02T03:04:05.006Z".parse().unwrap(),
            SessionEvent::TurnStart { turn_id: turn_id() },
        ),
        EventEnvelope::new(
            Seq(2),
            "2026-01-02T03:04:05.006Z".parse().unwrap(),
            SessionEvent::UserMessage {
                turn_id: turn_id(),
                content: vec![UserContentPart::Text {
                    text: old_text.to_owned(),
                }],
            },
        ),
        EventEnvelope::new(
            Seq(3),
            "2026-01-02T03:04:05.006Z".parse().unwrap(),
            assistant("old answer"),
        ),
        EventEnvelope::new(
            Seq(4),
            "2026-01-02T03:04:05.006Z".parse().unwrap(),
            block_completed(0, 3, 3, 0, "old answer"),
        ),
        EventEnvelope::new(
            Seq(5),
            "2026-01-02T03:04:05.006Z".parse().unwrap(),
            SessionEvent::CompactionStart {
                compaction_id,
                trigger: CompactionTrigger::ModelBlocks,
            },
        ),
        EventEnvelope::new(
            Seq(6),
            "2026-01-02T03:04:05.006Z".parse().unwrap(),
            SessionEvent::CompactionSummary {
                compaction_id,
                block_range: BlockRange::new(BlockId::new(0), BlockId::new(0)).unwrap(),
                anchor_seq: Seq(2),
                shadowed_seqs: vec![Seq(2), Seq(3)],
                text: "old summary".to_owned(),
                chars: 11,
                chars_freed: None,
                model: None,
            },
        ),
        EventEnvelope::new(
            Seq(7),
            "2026-01-02T03:04:05.006Z".parse().unwrap(),
            SessionEvent::CompactionEnd {
                compaction_id,
                status: CompactionStatus::Ok,
            },
        ),
    ];
    log.append_batch(&cycle).unwrap();
    let report = log
        .split_after_compaction(6, "2026-01-02T03:04:05.006Z".parse().unwrap())
        .unwrap()
        .expect("segmented source session should split");
    let mut paths = vec![report.segment_path];
    // Append one live user message in the active segment after the checkpoint.
    let live_seq = report.checkpoint_seq.0 + 1;
    log.append_batch(&[
        EventEnvelope::new(
            Seq(live_seq),
            "2026-01-02T03:04:05.006Z".parse().unwrap(),
            SessionEvent::TurnStart { turn_id: turn_id() },
        ),
        EventEnvelope::new(
            Seq(live_seq + 1),
            "2026-01-02T03:04:05.006Z".parse().unwrap(),
            SessionEvent::UserMessage {
                turn_id: turn_id(),
                content: vec![UserContentPart::Text {
                    text: "live correction".to_owned(),
                }],
            },
        ),
    ])
    .unwrap();
    paths.push(format!("{}", live_seq + 1));
    paths
}

#[test]
fn source_reads_archived_user_message_and_reports_unavailable_sealed_history() {
    let root = tempfile::tempdir().unwrap();
    let session_id = session(26);
    let old_text = "old correction CRLF";
    let _paths = write_segmented_user_source_session(root.path(), session_id, old_text);
    let context = tools(&root, SecretRedactor::empty());
    let ctx = tool_context(session_id);
    let archived = context
        .source(
            &ctx,
            &ContextSourceArgs {
                seq: Seq(2),
                offset: None,
                limit: None,
            },
        )
        .unwrap();
    assert_eq!(archived.state, SourceState::Archived);
    assert_eq!(archived.text, old_text);
    let live_seq = {
        let dir = SessionDir::for_session(root.path(), &session_id);
        let prefix = JsonlLog::for_session(&dir).read_active_prefix().unwrap();
        prefix
            .events
            .iter()
            .find_map(|envelope| match &envelope.event {
                SessionEvent::UserMessage { content, .. }
                    if matches!(&content[0], UserContentPart::Text { text } if text == "live correction") =>
                {
                    Some(envelope.seq)
                }
                _ => None,
            })
            .expect("live user message in active segment")
    };
    let live = context
        .source(
            &ctx,
            &ContextSourceArgs {
                seq: live_seq,
                offset: None,
                limit: None,
            },
        )
        .unwrap();
    assert_eq!(live.state, SourceState::Live);
    assert_eq!(live.text, "live correction");

    // Remove the oldest sealed segment; archived lookup must be a typed unavailable error.
    let dir = SessionDir::for_session(root.path(), &session_id);
    let segment_file = dir.events_path().parent().unwrap().join(&_paths[0]);
    std::fs::remove_file(segment_file).unwrap();
    let unavailable = context
        .source(
            &ctx,
            &ContextSourceArgs {
                seq: Seq(2),
                offset: None,
                limit: None,
            },
        )
        .unwrap_err();
    assert!(
        matches!(unavailable, ToolError::SourceUnavailable { .. }),
        "{unavailable:?}"
    );
    assert_eq!(
        unavailable.to_wire_record().code,
        ToolErrorCode::SourceUnavailable
    );
    assert!(
        unavailable.to_string().contains("corrupt") || unavailable.to_string().contains("sealed"),
        "{unavailable}"
    );
}

#[test]
fn source_resolves_through_transitive_summary_absorption_and_ui_exposes_closure() {
    let root = tempfile::tempdir().unwrap();
    let session_id = session(31);
    let c1 = compaction_id();
    let c2 = CompactionId::from_u128(0x0190_f3a0_7c1e_7b2a_9d55_0000_0000_c002);
    let events = vec![
        SessionEvent::TurnStart { turn_id: turn_id() },
        SessionEvent::UserMessage {
            turn_id: turn_id(),
            content: vec![UserContentPart::Text {
                text: "turn one original requirement".to_owned(),
            }],
        },
        assistant("b0"),
        block_completed(0, 2, 2, 0, "b0"),
        SessionEvent::CompactionStart {
            compaction_id: c1,
            trigger: CompactionTrigger::ModelBlocks,
        },
        SessionEvent::CompactionSummary {
            compaction_id: c1,
            block_range: BlockRange::new(BlockId::new(0), BlockId::new(0)).unwrap(),
            anchor_seq: Seq(1),
            shadowed_seqs: vec![Seq(1), Seq(2)],
            text: "summary one".to_owned(),
            chars: 11,
            chars_freed: None,
            model: None,
        },
        SessionEvent::CompactionEnd {
            compaction_id: c1,
            status: CompactionStatus::Ok,
        },
        assistant("b1"),
        block_completed(1, 7, 7, 0, "b1"),
        SessionEvent::CompactionStart {
            compaction_id: c2,
            trigger: CompactionTrigger::ModelBlocks,
        },
        // Raw shadowed_seqs references seq 5 (the first summary's event_seq), NOT seq 1 directly.
        SessionEvent::CompactionSummary {
            compaction_id: c2,
            block_range: BlockRange::new(BlockId::new(0), BlockId::new(1)).unwrap(),
            anchor_seq: Seq(7),
            shadowed_seqs: vec![Seq(5), Seq(7)],
            text: "summary two".to_owned(),
            chars: 11,
            chars_freed: None,
            model: None,
        },
        SessionEvent::CompactionEnd {
            compaction_id: c2,
            status: CompactionStatus::Ok,
        },
    ];
    write_session(root.path(), session_id, events);
    let context = tools(&root, SecretRedactor::empty());
    let src = context
        .source(
            &tool_context(session_id),
            &ContextSourceArgs {
                seq: Seq(1),
                offset: None,
                limit: None,
            },
        )
        .expect("transitive absorption must not return SOURCE_UNAVAILABLE");
    assert_eq!(
        src.state,
        SourceState::Summarized {
            summary_seq: Seq(10),
            block_range: BlockRange::new(BlockId::new(0), BlockId::new(1)).unwrap(),
        }
    );
    assert_eq!(src.text, "turn one original requirement");

    let dir = SessionDir::for_session(root.path(), &session_id);
    let prefix = JsonlLog::for_session(&dir).read_active_prefix().unwrap();
    let ui = ProjectionEngine::derive_ui_state(&prefix.events);
    let active_summary = ui
        .timeline
        .iter()
        .find_map(|item| match item {
            harutal_store::projection::UiTimelineItem::Compaction(card) => {
                card.summaries.iter().find(|s| s.active)
            }
            _ => None,
        })
        .expect("active summary card");
    assert_eq!(active_summary.seq, Seq(10));
    assert!(
        active_summary.shadowed_seqs.contains(&Seq(1)),
        "UI summary card must expose transitive shadowed_seqs"
    );
}

#[test]
fn bare_stats_lists_live_summarized_and_archived_user_sources_and_degrades_gracefully() {
    let root = tempfile::tempdir().unwrap();
    let session_id = session(32);
    let paths =
        write_segmented_user_source_session(root.path(), session_id, "old secret-canary CRLF");
    let context = tools(&root, SecretRedactor::new(["secret-canary"]).unwrap());
    let stats = context
        .stats(&tool_context(session_id), &ContextStatsArgs::default())
        .unwrap();
    let manifest = stats.user_sources.expect("top-level user_sources present");
    assert_eq!(manifest.count, 2);
    assert!(!manifest.truncated);
    assert_eq!(manifest.sources[0].seq, Seq(2));
    assert_eq!(manifest.sources[0].state, SourceState::Archived);
    assert_eq!(manifest.sources[0].chars, None);
    assert_eq!(manifest.sources[1].state, SourceState::Live);
    assert_eq!(
        manifest.sources[1].chars,
        Some(u64::try_from("live correction".chars().count()).unwrap())
    );

    // Remove the sealed segment: bare context.stats() must still succeed without error.
    let dir = SessionDir::for_session(root.path(), &session_id);
    std::fs::remove_file(dir.events_path().parent().unwrap().join(&paths[0])).unwrap();
    let degraded = context
        .stats(&tool_context(session_id), &ContextStatsArgs::default())
        .expect("bare stats degrades gracefully when sealed segment is missing");
    let degraded_manifest = degraded
        .user_sources
        .expect("live user source still listed");
    assert_eq!(degraded_manifest.count, 1);
    assert_eq!(degraded_manifest.sources[0].state, SourceState::Live);

    // Redacted chars and 64-entry cap on active user sources.
    let many_id = session(33);
    let mut events = Vec::new();
    for i in 0..70u32 {
        events.push(SessionEvent::UserMessage {
            turn_id: turn_id(),
            content: vec![UserContentPart::Text {
                text: format!("msg {i} secret-canary\nline2"),
            }],
        });
    }
    write_session(root.path(), many_id, events);
    let many_stats = context
        .stats(&tool_context(many_id), &ContextStatsArgs::default())
        .unwrap();
    let many = many_stats.user_sources.expect("manifest present");
    assert_eq!(many.count, 70);
    assert!(many.truncated);
    assert_eq!(many.sources.len(), 64);
    assert_eq!(
        many.sources[0].chars,
        Some(u64::try_from("msg 0 [REDACTED]\nline2".chars().count()).unwrap()),
        "chars must reflect the redacted text length"
    );

    // Error hints point to tools.context.stats() / user_sources.
    let err = context
        .source(
            &tool_context(many_id),
            &ContextSourceArgs {
                seq: Seq(999),
                offset: None,
                limit: None,
            },
        )
        .unwrap_err();
    assert!(err.to_string().contains("context.stats()"), "{err}");
    assert!(err.to_string().contains("user_sources"), "{err}");
}

#[test]
fn context_source_warns_with_block_location_only_when_live() {
    let root = tempfile::tempdir().unwrap();
    let session_id = session(34);
    let turn1 = turn_id();
    let turn2 = turn_id();
    let turn3 = turn_id();
    let step0 = step_id();
    let step1 = step_id();
    let events = vec![
        // seq 0: live Turn 1 message immediately before block 0 (seqs 1..=2)
        SessionEvent::UserMessage {
            turn_id: turn1,
            content: vec![UserContentPart::Text {
                text: "turn 1 prompt".to_owned(),
            }],
        },
        SessionEvent::AssistantMessage {
            turn_id: turn1,
            step_id: step0,
            content: vec![AssistantPart::Text {
                text: "step 0".to_owned(),
            }],
            provider_items: Vec::new(),
            finish_reason: None,
        },
        SessionEvent::BlockCompleted {
            block_id: BlockId::new(0),
            first_seq: Seq(1),
            last_seq: Seq(2),
            chars: 6,
            tool_results: 0,
            tools: std::collections::BTreeMap::new(),
            preview: "step 0".to_owned(),
        },
        // seq 3: live Turn 2 message immediately before block 1 (seqs 4..=5)
        SessionEvent::UserMessage {
            turn_id: turn2,
            content: vec![UserContentPart::Text {
                text: "turn 2 prompt".to_owned(),
            }],
        },
        SessionEvent::AssistantMessage {
            turn_id: turn2,
            step_id: step1,
            content: vec![AssistantPart::Text {
                text: "step 1".to_owned(),
            }],
            provider_items: Vec::new(),
            finish_reason: None,
        },
        SessionEvent::BlockCompleted {
            block_id: BlockId::new(1),
            first_seq: Seq(4),
            last_seq: Seq(5),
            chars: 6,
            tool_results: 0,
            tools: std::collections::BTreeMap::new(),
            preview: "step 1".to_owned(),
        },
        // seq 6: live Turn 3 message in the current active turn (no block after it)
        SessionEvent::UserMessage {
            turn_id: turn3,
            content: vec![UserContentPart::Text {
                text: "turn 3 prompt".to_owned(),
            }],
        },
    ];
    write_session(root.path(), session_id, events);
    let context = tools(&root, SecretRedactor::empty());

    let out0 = context
        .source(
            &tool_context(session_id),
            &ContextSourceArgs {
                seq: Seq(0),
                offset: None,
                limit: None,
            },
        )
        .unwrap();
    assert_eq!(out0.state, SourceState::Live);
    assert_eq!(out0.text, "turn 1 prompt");
    let w0 = out0.warning.expect("live turn 1 source should warn");
    assert!(w0.contains("seq 0"), "{w0}");
    assert!(w0.contains("immediately before block 0"), "{w0}");

    let out3 = context
        .source(
            &tool_context(session_id),
            &ContextSourceArgs {
                seq: Seq(3),
                offset: None,
                limit: None,
            },
        )
        .unwrap();
    assert_eq!(out3.state, SourceState::Live);
    let w3 = out3.warning.expect("live turn 2 source should warn");
    assert!(w3.contains("seq 3"), "{w3}");
    assert!(w3.contains("immediately before block 1"), "{w3}");

    let out6 = context
        .source(
            &tool_context(session_id),
            &ContextSourceArgs {
                seq: Seq(6),
                offset: None,
                limit: None,
            },
        )
        .unwrap();
    assert_eq!(out6.state, SourceState::Live);
    let w6 = out6.warning.expect("live active turn source should warn");
    assert!(w6.contains("seq 6"), "{w6}");
    assert!(w6.contains("in the current active turn"), "{w6}");

    // Archived source must NOT carry a live warning.
    let seg_id = session(35);
    write_segmented_user_source_session(root.path(), seg_id, "archived prompt");
    let archived = context
        .source(
            &tool_context(seg_id),
            &ContextSourceArgs {
                seq: Seq(2),
                offset: None,
                limit: None,
            },
        )
        .unwrap();
    assert_eq!(archived.state, SourceState::Archived);
    assert_eq!(archived.warning, None);

    // Summarized source must NOT carry a live warning.
    let sum_id = session(36);
    let sum_turn = turn_id();
    let sum_step = step_id();
    let compaction_id = CompactionId::from_u128(0x0190_f3a0_7c1e_7b2a_9d55_0000_0000_c036);
    let sum_events = vec![
        SessionEvent::UserMessage {
            turn_id: sum_turn,
            content: vec![UserContentPart::Text {
                text: "summarized prompt".to_owned(),
            }],
        },
        SessionEvent::AssistantMessage {
            turn_id: sum_turn,
            step_id: sum_step,
            content: vec![AssistantPart::Text {
                text: "work".to_owned(),
            }],
            provider_items: Vec::new(),
            finish_reason: None,
        },
        SessionEvent::BlockCompleted {
            block_id: BlockId::new(0),
            first_seq: Seq(1),
            last_seq: Seq(2),
            chars: 4,
            tool_results: 0,
            tools: std::collections::BTreeMap::new(),
            preview: "work".to_owned(),
        },
        SessionEvent::CompactionStart {
            compaction_id,
            trigger: harutal_core::events::CompactionTrigger::ModelBlocks,
        },
        SessionEvent::CompactionSummary {
            compaction_id,
            block_range: BlockRange {
                from: BlockId::new(0),
                to: BlockId::new(0),
            },
            anchor_seq: Seq(0),
            shadowed_seqs: vec![Seq(0), Seq(1), Seq(2)],
            text: "summary".to_owned(),
            chars: 7,
            chars_freed: None,
            model: None,
        },
        SessionEvent::CompactionEnd {
            compaction_id,
            status: harutal_core::events::CompactionStatus::Ok,
        },
    ];
    write_session(root.path(), sum_id, sum_events);
    let summarized = context
        .source(
            &tool_context(sum_id),
            &ContextSourceArgs {
                seq: Seq(0),
                offset: None,
                limit: None,
            },
        )
        .unwrap();
    assert!(matches!(summarized.state, SourceState::Summarized { .. }));
    assert_eq!(summarized.warning, None);
}
