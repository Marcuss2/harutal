use std::collections::BTreeMap;
use std::fs;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::Duration;

use harutal_core::content::{AssistantPart, ProgramValue, UserContentPart};
use harutal_core::error::ToolError;
use harutal_core::events::{
    CompactionStatus, CompactionTrigger, OutputStream, ProgramOutcome, ResetReason, SessionEvent,
    ToolCallPayload, ToolOutcome, ToolResultPayload, TurnEndReason,
};
use harutal_core::export::{ExportFormat, ExportSessionRequest};
use harutal_core::ids::{
    BlockId, BlockRange, CallId, CompactionId, RequestId, Seq, SessionId, Sha256Digest, ToolName,
    TurnId,
};
use harutal_core::redactor::SecretRedactor;
use harutal_core::subagent::{
    BoardParticipation, SubagentDepth, SubagentLineage, SubagentName, SubagentWorkspace,
};
use harutal_core::tools::{FsListArgs, FsListOutput, HostToolCall, HostToolOutput, RunCodeArgs};
use jiff::Timestamp;

use super::{export_session, map_transcript_item};
use crate::fs::{SessionDir, StoreError};
use crate::jsonl::JsonlLog;
use harutal_core::events::SessionHeader;

fn sid(n: u64) -> SessionId {
    format!("00000000-0000-7000-8000-{n:012x}").parse().unwrap()
}

fn tid(n: u64) -> TurnId {
    format!("00000000-0000-7000-8000-{n:012x}").parse().unwrap()
}

fn ts(offset_secs: i64) -> Timestamp {
    Timestamp::from_second(1_800_000_000 + offset_secs).unwrap()
}

fn subagent_name(name: &str) -> SubagentName {
    SubagentName::try_new(name).unwrap()
}

fn lineage(root: SessionId, parent: SessionId, depth: u32, name: &str) -> SubagentLineage {
    SubagentLineage {
        root_session_id: root,
        parent_session_id: parent,
        depth: SubagentDepth::new(NonZeroU32::new(depth).unwrap()),
        name: subagent_name(name),
        role: None,
        workspace: SubagentWorkspace::Inherit,
        board: BoardParticipation::Isolated,
    }
}

fn write_session(
    sessions_root: &Path,
    session_id: SessionId,
    created_offset: i64,
    lineage: Option<SubagentLineage>,
    events: Vec<SessionEvent>,
) -> JsonlLog {
    let dir = SessionDir::for_session(sessions_root, &session_id);
    dir.ensure_layout().unwrap();
    let log = JsonlLog::for_session(&dir);
    let created = ts(created_offset);
    log.create(
        &SessionHeader::new(session_id, created, PathBuf::from("/workspace"), "0.0.1")
            .with_lineage(lineage),
    )
    .unwrap();
    let envelopes: Vec<_> = events
        .into_iter()
        .enumerate()
        .map(|(index, event)| {
            let offset = i64::try_from(index).unwrap();
            harutal_core::events::EventEnvelope::new(
                Seq(index as u64),
                ts(created_offset + offset),
                event,
            )
        })
        .collect();
    if !envelopes.is_empty() {
        log.append_batch(&envelopes).unwrap();
    }
    log
}

fn rich_events() -> Vec<SessionEvent> {
    let t1 = tid(1001);
    let step = harutal_core::ids::StepId::from_u128(5001);
    let call_a = CallId::try_new("call_outer_1").unwrap();
    let call_b = CallId::try_new("call_nested_1").unwrap();
    let call_c = CallId::try_new("call_denied_1").unwrap();
    let compaction_id = CompactionId::from_u128(6001);
    let tool_name = ToolName::try_new("fs.list").unwrap();
    vec![
        SessionEvent::SystemMessage {
            text: "system prompt (not a transcript row)".to_owned(),
            sha256: Sha256Digest::from_bytes(b"system prompt (not a transcript row)"),
        },
        SessionEvent::TurnStart { turn_id: t1 },
        SessionEvent::UserMessage {
            turn_id: t1,
            content: vec![UserContentPart::Text {
                text: "Please list files and run a check".to_owned(),
            }],
        },
        SessionEvent::AssistantMessage {
            turn_id: t1,
            step_id: step,
            content: vec![
                AssistantPart::Reasoning {
                    text: "Let me think about the directory layout".to_owned(),
                },
                AssistantPart::Text {
                    text: "I will list the files.".to_owned(),
                },
            ],
            provider_items: Vec::new(),
            finish_reason: None,
        },
        SessionEvent::ToolCall {
            call_id: call_a.clone(),
            turn_id: t1,
            step_id: step,
            payload: ToolCallPayload::RunCode(RunCodeArgs {
                code: "result = await tools.fs.list(path=\".\")\nprint('```inside```')".to_owned(),
                timeout: None,
            }),
        },
        SessionEvent::ProgramOutput {
            call_id: call_a.clone(),
            stream: OutputStream::Stdout,
            text: "partial stdout".to_owned(),
        },
        SessionEvent::ToolCall {
            call_id: call_b.clone(),
            turn_id: t1,
            step_id: step,
            payload: ToolCallPayload::HostTool {
                parent_call_id: call_a.clone(),
                call: HostToolCall::FsList(FsListArgs {
                    path: Some("src".to_owned()),
                }),
            },
        },
        SessionEvent::ToolResult {
            call_id: call_b,
            outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsList(
                FsListOutput {
                    entries: Vec::new(),
                },
            ))),
            duration: Duration::from_millis(17),
        },
        SessionEvent::ProgramEnd {
            call_id: call_a.clone(),
            outcome: ProgramOutcome::Ok {
                value: Some(ProgramValue::Map(BTreeMap::from([(
                    "ok".to_owned(),
                    ProgramValue::Bool(true),
                )]))),
            },
            duration: Duration::from_millis(40),
        },
        SessionEvent::ToolResult {
            call_id: call_a,
            outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                text: "outer result ok".to_owned(),
            }),
            duration: Duration::from_millis(45),
        },
        SessionEvent::ToolCall {
            call_id: call_c.clone(),
            turn_id: t1,
            step_id: step,
            payload: ToolCallPayload::HostTool {
                parent_call_id: CallId::try_new("call_parent_x").unwrap(),
                call: HostToolCall::FsList(FsListArgs { path: None }),
            },
        },
        SessionEvent::ToolResult {
            call_id: call_c,
            outcome: ToolOutcome::Err(ToolError::ApprovalDenied { tool: tool_name }),
            duration: Duration::from_millis(3),
        },
        SessionEvent::RuntimeReset {
            reason: ResetReason::Timeout,
        },
        SessionEvent::CompactionStart {
            compaction_id,
            trigger: CompactionTrigger::ManualComplete,
        },
        SessionEvent::CompactionSummary {
            compaction_id,
            block_range: BlockRange {
                from: BlockId::new(0),
                to: BlockId::new(0),
            },
            anchor_seq: Seq(1),
            shadowed_seqs: vec![Seq(2)],
            text: "Compacted summary of earlier work".to_owned(),
            chars: 33,
            chars_freed: Some(100),
            model: None,
        },
        SessionEvent::CompactionEnd {
            compaction_id,
            status: CompactionStatus::Ok,
        },
        SessionEvent::Usage {
            request_id: RequestId::from_u128(7001),
            attempt: NonZeroU32::MIN,
            input_tokens: 100,
            output_tokens: 20,
            reasoning_tokens: Some(5),
            cached_input_tokens: Some(40),
        },
        SessionEvent::Usage {
            request_id: RequestId::from_u128(7002),
            attempt: NonZeroU32::MIN,
            input_tokens: 150,
            output_tokens: 30,
            reasoning_tokens: None,
            cached_input_tokens: Some(60),
        },
        SessionEvent::TurnEnd {
            turn_id: t1,
            reason: TurnEndReason::Complete,
        },
    ]
}

fn request(
    session_id: SessionId,
    format: ExportFormat,
    include_children: bool,
) -> ExportSessionRequest {
    ExportSessionRequest {
        session_id,
        format,
        include_children,
    }
}

fn item_seqs(doc: &harutal_core::export::SessionExportDocument, index: usize) -> Vec<u64> {
    doc.sessions[index]
        .items
        .iter()
        .map(|entry| entry.seq.0)
        .collect()
}

fn assert_strictly_ascending(seqs: &[u64]) {
    assert!(
        seqs.windows(2).all(|pair| pair[0] < pair[1]),
        "expected strictly ascending seqs, got {seqs:?}"
    );
}

#[test]
fn markdown_and_json_export_formatting_and_schema_round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let sessions_root = tmp.path().join("sessions");
    let root_id = sid(1);
    write_session(&sessions_root, root_id, 0, None, rich_events());

    let md1 = export_session(
        &sessions_root,
        &request(root_id, ExportFormat::Markdown, false),
        &SecretRedactor::empty(),
    )
    .unwrap();
    let md2 = export_session(
        &sessions_root,
        &request(root_id, ExportFormat::Markdown, false),
        &SecretRedactor::empty(),
    )
    .unwrap();
    assert_eq!(md1.content, md2.content, "Markdown export is deterministic");
    assert_eq!(md1.format, ExportFormat::Markdown);
    assert!(md1.notice.is_none());

    for expected in [
        "Please list files and run a check",
        "Let me think about the directory layout",
        "I will list the files.",
        "print('```inside```')",
        "partial stdout",
        "outer result ok",
        "fs.list",
        "approval_denied",
        "`timeout`",
        "Compacted summary of earlier work",
        "reason `complete`",
        "input=250 tokens, output=50 tokens",
        "cached input=100 tokens",
    ] {
        assert!(
            md1.content.contains(expected),
            "Markdown missing `{expected}`:\n{}",
            md1.content
        );
    }
    assert!(
        !md1.content.contains("system prompt (not a transcript row)"),
        "system prompt boilerplate is not a transcript item"
    );

    let json1 = export_session(
        &sessions_root,
        &request(root_id, ExportFormat::Json, false),
        &SecretRedactor::empty(),
    )
    .unwrap();
    assert_eq!(json1.format, ExportFormat::Json);
    let doc: harutal_core::export::SessionExportDocument =
        serde_json::from_str(&json1.content).unwrap();
    assert_eq!(doc.session_id, root_id);
    assert_eq!(doc.sessions.len(), 1);
    assert!(doc.notice.is_none());
    let session = &doc.sessions[0];
    assert_eq!(session.totals.turns, 1);
    assert_eq!(session.totals.user_messages, 1);
    assert_eq!(session.totals.assistant_messages, 1);
    assert_eq!(session.totals.tool_calls, 3);
    assert_eq!(session.totals.tool_results, 3);
    assert_eq!(session.totals.compaction_summaries, 1);
    assert_eq!(session.totals.runtime_resets, 1);
    assert_eq!(session.totals.usage.input_tokens, 250);
    assert_eq!(session.totals.usage.output_tokens, 50);
    assert_eq!(session.totals.usage.cached_input_tokens, Some(100));
    assert_eq!(session.totals.usage.reasoning_tokens, Some(5));
    assert_eq!(session.totals.entries as usize, session.items.len());
    assert_eq!(session.turns.len(), 1);
    assert_eq!(session.turns[0].reason, Some(TurnEndReason::Complete));
    assert_eq!(session.turns[0].usage.input_tokens, 250);
    assert_eq!(session.turns[0].usage.output_tokens, 50);
    assert_strictly_ascending(&item_seqs(&doc, 0));

    // Round-trip equality and byte-identical re-serialization.
    let re_serialized = format!("{}\n", serde_json::to_string_pretty(&doc).unwrap());
    assert_eq!(re_serialized, json1.content);
    let round_trip: harutal_core::export::SessionExportDocument =
        serde_json::from_str(&re_serialized).unwrap();
    assert_eq!(round_trip, doc);

    // Wire serde names for ExportFormat are snake_case.
    assert_eq!(
        serde_json::to_string(&ExportFormat::Markdown).unwrap(),
        "\"markdown\""
    );
    assert_eq!(
        serde_json::to_string(&ExportFormat::Json).unwrap(),
        "\"json\""
    );
}

/// Builds a rolled-over log with two sealed segments and an active format-2 segment.
fn build_rolled_log(sessions_root: &Path, root_id: SessionId) -> (JsonlLog, Vec<String>) {
    let first_compaction = CompactionId::from_u128(9101);
    let second_compaction = CompactionId::from_u128(9102);
    let t1 = tid(8101);
    let t2 = tid(8102);
    let mut initial = vec![
        SessionEvent::SystemMessage {
            text: "system".to_owned(),
            sha256: Sha256Digest::from_bytes(b"system"),
        },
        SessionEvent::TurnStart { turn_id: t1 },
        SessionEvent::UserMessage {
            turn_id: t1,
            content: vec![UserContentPart::Text {
                text: "sealed-first-user-canary".to_owned(),
            }],
        },
        SessionEvent::AssistantMessage {
            turn_id: t1,
            step_id: harutal_core::ids::StepId::from_u128(8201),
            content: vec![AssistantPart::Text {
                text: "sealed-first-assistant".to_owned(),
            }],
            provider_items: Vec::new(),
            finish_reason: None,
        },
        SessionEvent::TurnEnd {
            turn_id: t1,
            reason: TurnEndReason::Complete,
        },
        SessionEvent::CompactionStart {
            compaction_id: first_compaction,
            trigger: CompactionTrigger::ManualComplete,
        },
        SessionEvent::CompactionSummary {
            compaction_id: first_compaction,
            block_range: BlockRange {
                from: BlockId::new(0),
                to: BlockId::new(0),
            },
            anchor_seq: Seq(2),
            shadowed_seqs: vec![Seq(1), Seq(2), Seq(3), Seq(4), Seq(5)],
            text: "first sealed summary".to_owned(),
            chars: 19,
            chars_freed: None,
            model: None,
        },
        SessionEvent::CompactionEnd {
            compaction_id: first_compaction,
            status: CompactionStatus::Ok,
        },
    ];
    let log = write_session(sessions_root, root_id, 0, None, initial.clone());
    let r1 = log.split_after_compaction(1, ts(100)).unwrap().unwrap();

    let mid = vec![
        SessionEvent::TurnStart { turn_id: t2 },
        SessionEvent::UserMessage {
            turn_id: t2,
            content: vec![UserContentPart::Text {
                text: "middle-live-user-canary".to_owned(),
            }],
        },
        SessionEvent::TurnEnd {
            turn_id: t2,
            reason: TurnEndReason::Limit,
        },
        SessionEvent::CompactionStart {
            compaction_id: second_compaction,
            trigger: CompactionTrigger::ManualComplete,
        },
        SessionEvent::CompactionSummary {
            compaction_id: second_compaction,
            block_range: BlockRange {
                from: BlockId::new(1),
                to: BlockId::new(1),
            },
            anchor_seq: Seq(10),
            shadowed_seqs: Vec::new(),
            text: "second live summary".to_owned(),
            chars: 19,
            chars_freed: None,
            model: None,
        },
        SessionEvent::CompactionEnd {
            compaction_id: second_compaction,
            status: CompactionStatus::Ok,
        },
    ];
    initial = mid;
    let mut next_seq = r1.checkpoint_seq.0 + 1;
    let envs: Vec<_> = initial
        .into_iter()
        .map(|event| {
            let seq = Seq(next_seq);
            next_seq += 1;
            harutal_core::events::EventEnvelope::new(seq, ts(200), event)
        })
        .collect();
    log.append_batch(&envs).unwrap();
    let r2 = log.split_after_compaction(1, ts(300)).unwrap().unwrap();

    let last_seq = r2.checkpoint_seq.0 + 1;
    let t3 = tid(8103);
    let tail = vec![
        harutal_core::events::EventEnvelope::new(
            Seq(last_seq),
            ts(400),
            SessionEvent::TurnStart { turn_id: t3 },
        ),
        harutal_core::events::EventEnvelope::new(
            Seq(last_seq + 1),
            ts(401),
            SessionEvent::UserMessage {
                turn_id: t3,
                content: vec![UserContentPart::Text {
                    text: "active-final-user-canary".to_owned(),
                }],
            },
        ),
        harutal_core::events::EventEnvelope::new(
            Seq(last_seq + 2),
            ts(402),
            SessionEvent::TurnEnd {
                turn_id: t3,
                reason: TurnEndReason::Complete,
            },
        ),
    ];
    log.append_batch(&tail).unwrap();
    (log, vec![r1.segment_path, r2.segment_path])
}

#[test]
fn multi_segment_rollover_exports_sealed_and_active_events_exactly_once() {
    let tmp = tempfile::tempdir().unwrap();
    let sessions_root = tmp.path().join("sessions");
    let root_id = sid(10);
    let (log, segments) = build_rolled_log(&sessions_root, root_id);
    assert_eq!(segments.len(), 2);

    let full = log.read_valid_prefix().unwrap();
    let expected_seqs: Vec<u64> = full
        .events
        .iter()
        .filter(|env| !matches!(env.event, SessionEvent::ContextCheckpoint { .. }))
        .filter(|env| map_transcript_item(&env.event).is_some())
        .map(|env| env.seq.0)
        .collect();

    let json = export_session(
        &sessions_root,
        &request(root_id, ExportFormat::Json, false),
        &SecretRedactor::empty(),
    )
    .unwrap();
    let doc: harutal_core::export::SessionExportDocument =
        serde_json::from_str(&json.content).unwrap();
    assert!(doc.notice.is_none());
    assert_strictly_ascending(&item_seqs(&doc, 0));
    assert_eq!(item_seqs(&doc, 0), expected_seqs);
    assert_eq!(doc.sessions[0].totals.compaction_summaries, 2);
    assert_eq!(doc.sessions[0].totals.user_messages, 3);

    let md = export_session(
        &sessions_root,
        &request(root_id, ExportFormat::Markdown, false),
        &SecretRedactor::empty(),
    )
    .unwrap();
    for text in [
        "sealed-first-user-canary",
        "sealed-first-assistant",
        "middle-live-user-canary",
        "active-final-user-canary",
        "first sealed summary",
        "second live summary",
    ] {
        assert_eq!(
            md.content.matches(text).count(),
            1,
            "`{text}` must appear exactly once in full Markdown export"
        );
    }
}

#[test]
fn missing_or_corrupt_sealed_segment_degrades_with_visible_notice_in_both_formats() {
    for mode in ["missing", "corrupt"] {
        let tmp = tempfile::tempdir().unwrap();
        let sessions_root = tmp.path().join("sessions");
        let root_id = sid(20);
        let (log, segments) = build_rolled_log(&sessions_root, root_id);
        let session_dir = log.path().parent().unwrap().to_path_buf();
        let target = session_dir.join(&segments[0]);
        if mode == "missing" {
            fs::remove_file(&target).unwrap();
        } else {
            fs::write(&target, b"not a valid zstd segment").unwrap();
        }

        let md = export_session(
            &sessions_root,
            &request(root_id, ExportFormat::Markdown, false),
            &SecretRedactor::empty(),
        )
        .unwrap();
        assert!(md.notice.is_some(), "{mode}: notice must be set");
        assert!(
            md.content.contains("> **Warning:**"),
            "{mode}: visible Markdown warning blockquote"
        );
        assert!(
            md.content
                .contains("Sealed session history is missing or corrupt")
        );
        assert!(
            md.content.contains("active-final-user-canary"),
            "{mode}: active events still exported"
        );
        assert!(
            md.content.contains("middle-live-user-canary"),
            "{mode}: checkpoint live events expanded"
        );

        let json = export_session(
            &sessions_root,
            &request(root_id, ExportFormat::Json, false),
            &SecretRedactor::empty(),
        )
        .unwrap();
        let doc: harutal_core::export::SessionExportDocument =
            serde_json::from_str(&json.content).unwrap();
        assert_eq!(doc.notice, json.notice);
        assert!(doc.notice.is_some());
        assert!(doc.sessions[0].notice.is_some());
        assert_strictly_ascending(&item_seqs(&doc, 0));
        assert_eq!(doc.sessions[0].totals.user_messages, 2);
        let md_from_redacted = json.content.clone();
        assert!(md_from_redacted.contains("Sealed session history is missing or corrupt"));
    }
}

#[test]
fn include_children_exports_root_and_descendants_in_deterministic_lineage_order() {
    let tmp = tempfile::tempdir().unwrap();
    let sessions_root = tmp.path().join("sessions");

    let root = sid(30);
    let alpha = sid(31); // depth 1, name alpha, created later than beta -> name wins
    let beta = sid(32); // depth 1, name beta
    let aardvark = sid(33); // depth 2 under beta, name aardvark (sorts before beta at same name key, but depth 2 after depth 1)
    let gamma = sid(34); // depth 1, name gamma
    let zeta = sid(35); // depth 2 under alpha, name zeta

    write_session(
        &sessions_root,
        root,
        0,
        None,
        vec![SessionEvent::RuntimeNotice {
            text: "root note".to_owned(),
        }],
    );
    write_session(
        &sessions_root,
        beta,
        10,
        Some(lineage(root, root, 1, "beta")),
        vec![SessionEvent::RuntimeNotice {
            text: "beta note".to_owned(),
        }],
    );
    write_session(
        &sessions_root,
        alpha,
        20,
        Some(lineage(root, root, 1, "alpha")),
        vec![SessionEvent::RuntimeNotice {
            text: "alpha note".to_owned(),
        }],
    );
    write_session(
        &sessions_root,
        aardvark,
        30,
        Some(lineage(root, beta, 2, "aardvark")),
        vec![SessionEvent::RuntimeNotice {
            text: "aardvark note".to_owned(),
        }],
    );
    write_session(
        &sessions_root,
        gamma,
        40,
        Some(lineage(root, root, 1, "gamma")),
        vec![SessionEvent::RuntimeNotice {
            text: "gamma note".to_owned(),
        }],
    );
    write_session(
        &sessions_root,
        zeta,
        5,
        Some(lineage(root, alpha, 2, "zeta")),
        vec![SessionEvent::RuntimeNotice {
            text: "zeta note".to_owned(),
        }],
    );

    // Unrelated root tree that must be excluded.
    let other_root = sid(90);
    write_session(&sessions_root, other_root, 1, None, vec![]);
    write_session(
        &sessions_root,
        sid(91),
        2,
        Some(lineage(other_root, other_root, 1, "rogue")),
        vec![],
    );

    let json = export_session(
        &sessions_root,
        &request(root, ExportFormat::Json, true),
        &SecretRedactor::empty(),
    )
    .unwrap();
    let doc: harutal_core::export::SessionExportDocument =
        serde_json::from_str(&json.content).unwrap();
    let ids: Vec<SessionId> = doc.sessions.iter().map(|s| s.session_id).collect();
    assert_eq!(ids, vec![root, alpha, beta, gamma, aardvark, zeta]);
    assert_eq!(doc.sessions[0].parent_session_id, None);
    assert_eq!(doc.sessions[1].parent_session_id, Some(root));
    assert_eq!(doc.sessions[4].parent_session_id, Some(beta));
    assert_eq!(
        doc.sessions[4].lineage.as_ref().map(|l| l.depth.get()),
        Some(2)
    );
    assert_eq!(doc.sessions[5].parent_session_id, Some(alpha));

    let md = export_session(
        &sessions_root,
        &request(root, ExportFormat::Markdown, true),
        &SecretRedactor::empty(),
    )
    .unwrap();
    assert!(md.content.contains("## Session tree"));
    let expected_tree = format!(
        "## Session tree\n\n\
         - {root}\n  \
         - alpha (`{alpha}`)\n    \
         - zeta (`{zeta}`)\n  \
         - beta (`{beta}`)\n    \
         - aardvark (`{aardvark}`)\n  \
         - gamma (`{gamma}`)\n\n"
    );
    assert!(
        md.content.contains(&expected_tree),
        "expected DFS parent-child Markdown tree:\n{expected_tree}\ngot:\n{}",
        md.content
    );
    assert!(md.content.contains(&format!("- Parent session: `{beta}`")));
    assert!(md.content.contains(&format!("- Root session: `{root}`")));
    assert!(md.content.contains("aardvark note"));
    assert!(!md.content.contains("rogue"));

    // Without include_children only the requested session is exported.
    let single = export_session(
        &sessions_root,
        &request(root, ExportFormat::Json, false),
        &SecretRedactor::empty(),
    )
    .unwrap();
    let single_doc: harutal_core::export::SessionExportDocument =
        serde_json::from_str(&single.content).unwrap();
    assert_eq!(single_doc.sessions.len(), 1);

    // Exporting a non-root subtree includes only that child and its own descendants.
    let subtree = export_session(
        &sessions_root,
        &request(alpha, ExportFormat::Json, true),
        &SecretRedactor::empty(),
    )
    .unwrap();
    let subtree_doc: harutal_core::export::SessionExportDocument =
        serde_json::from_str(&subtree.content).unwrap();
    let subtree_ids: Vec<SessionId> = subtree_doc.sessions.iter().map(|s| s.session_id).collect();
    assert_eq!(subtree_ids, vec![alpha, zeta]);
}

#[test]
fn export_redacts_secrets_in_all_string_fields_and_keeps_json_valid() {
    let tmp = tempfile::tempdir().unwrap();
    let sessions_root = tmp.path().join("sessions");
    let root_id = sid(50);
    let canary = "super-secret-token-9f8e7d";
    let mut events = rich_events();
    for event in &mut events {
        if let SessionEvent::UserMessage { content, .. } = event {
            content.push(UserContentPart::Text {
                text: format!("token is {canary} and quoted \"{canary}\" with newline\n{canary}"),
            });
        }
    }
    events.push(SessionEvent::ToolResult {
        call_id: CallId::try_new("call_secret").unwrap(),
        outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
            text: format!("shell echoed {canary}"),
        }),
        duration: Duration::from_millis(1),
    });
    write_session(&sessions_root, root_id, 0, None, events);

    let redactor = SecretRedactor::new([canary]).unwrap();
    let md = export_session(
        &sessions_root,
        &request(root_id, ExportFormat::Markdown, false),
        &redactor,
    )
    .unwrap();
    let json = export_session(
        &sessions_root,
        &request(root_id, ExportFormat::Json, false),
        &redactor,
    )
    .unwrap();
    assert!(!md.content.contains(canary));
    assert!(md.content.contains("[REDACTED]"));
    assert!(!json.content.contains(canary));
    assert!(json.content.contains("[REDACTED]"));
    let doc: harutal_core::export::SessionExportDocument =
        serde_json::from_str(&json.content).unwrap();
    assert!(serde_json::to_string(&doc).unwrap().contains("[REDACTED]"));
}

#[test]
fn include_children_reports_corrupt_header_directory_in_notice() {
    let tmp = tempfile::tempdir().unwrap();
    let sessions_root = tmp.path().join("sessions");
    let root = sid(40);
    let corrupt_id = sid(41);
    write_session(&sessions_root, root, 0, None, vec![]);
    let corrupt_dir = SessionDir::for_session(&sessions_root, &corrupt_id);
    corrupt_dir.ensure_layout().unwrap();
    fs::write(corrupt_dir.events_path(), b"{not valid json\n").unwrap();

    let json = export_session(
        &sessions_root,
        &request(root, ExportFormat::Json, true),
        &SecretRedactor::empty(),
    )
    .unwrap();
    let doc: harutal_core::export::SessionExportDocument =
        serde_json::from_str(&json.content).unwrap();
    let expected = format!(
        "Session {corrupt_id} header could not be read and could not be checked for descendant lineage"
    );
    assert_eq!(json.notice.as_deref(), Some(expected.as_str()));
    assert_eq!(doc.notice.as_deref(), Some(expected.as_str()));
    assert!(!json.content.contains(&sessions_root.display().to_string()));

    let md = export_session(
        &sessions_root,
        &request(root, ExportFormat::Markdown, true),
        &SecretRedactor::empty(),
    )
    .unwrap();
    assert!(md.content.contains(&expected));
    assert!(md.content.contains("> **Warning:**"));
}

#[test]
fn export_redacts_map_keys_nested_fields_children_and_survives_schema_keyword_secrets() {
    let tmp = tempfile::tempdir().unwrap();
    let sessions_root = tmp.path().join("sessions");
    let root_id = sid(60);
    let child_id = sid(61);
    let key_canary = "secret-map-key-a1b2c3";
    let val_canary = "secret-map-val-d4e5f6";
    let call_canary = "secret-host-call-7g8h9i";
    let out_canary = "secret-prog-out-0j1k2l";
    let sum_canary = "secret-summary-3m4n5o";
    let child_canary = "secret-child-6p7q8r";

    let t1 = tid(6001);
    let step = harutal_core::ids::StepId::from_u128(6002);
    let call_outer = CallId::try_new("call_outer_sec").unwrap();
    let call_host = CallId::try_new("call_host_sec").unwrap();
    let compaction_id = CompactionId::from_u128(6003);

    write_session(
        &sessions_root,
        root_id,
        0,
        None,
        vec![
            SessionEvent::TurnStart { turn_id: t1 },
            SessionEvent::ToolCall {
                call_id: call_host,
                turn_id: t1,
                step_id: step,
                payload: ToolCallPayload::HostTool {
                    parent_call_id: call_outer.clone(),
                    call: HostToolCall::FsList(FsListArgs {
                        path: Some(format!("dir/{call_canary}")),
                    }),
                },
            },
            SessionEvent::ProgramOutput {
                call_id: call_outer.clone(),
                stream: OutputStream::Stdout,
                text: format!("stdout {out_canary}"),
            },
            SessionEvent::ProgramEnd {
                call_id: call_outer,
                outcome: ProgramOutcome::Ok {
                    value: Some(ProgramValue::Map(BTreeMap::from([(
                        key_canary.to_owned(),
                        ProgramValue::Str(val_canary.to_owned()),
                    )]))),
                },
                duration: Duration::from_millis(5),
            },
            SessionEvent::CompactionSummary {
                compaction_id,
                block_range: BlockRange {
                    from: BlockId::new(0),
                    to: BlockId::new(0),
                },
                anchor_seq: Seq(0),
                shadowed_seqs: Vec::new(),
                text: format!("summary {sum_canary}"),
                chars: 29,
                chars_freed: None,
                model: None,
            },
            SessionEvent::TurnEnd {
                turn_id: t1,
                reason: TurnEndReason::Complete,
            },
        ],
    );
    write_session(
        &sessions_root,
        child_id,
        5,
        Some(lineage(root_id, root_id, 1, "child")),
        vec![SessionEvent::RuntimeNotice {
            text: format!("child note {child_canary}"),
        }],
    );

    // Include schema keywords ("complete", "text") in the redactor to prove structural redaction
    // leaves enum discriminants and JSON keys intact.
    let redactor = SecretRedactor::new([
        key_canary,
        val_canary,
        call_canary,
        out_canary,
        sum_canary,
        child_canary,
        "complete",
        "text",
    ])
    .unwrap();
    let json = export_session(
        &sessions_root,
        &request(root_id, ExportFormat::Json, true),
        &redactor,
    )
    .unwrap();
    let doc: harutal_core::export::SessionExportDocument =
        serde_json::from_str(&json.content).unwrap();
    assert_eq!(doc.sessions.len(), 2);
    for canary in [
        key_canary,
        val_canary,
        call_canary,
        out_canary,
        sum_canary,
        child_canary,
    ] {
        assert!(!json.content.contains(canary), "JSON leaked `{canary}`");
    }
    assert!(json.content.contains("\"[REDACTED]\""));
    assert!(json.content.contains("\"reason\": \"complete\""));

    let md = export_session(
        &sessions_root,
        &request(root_id, ExportFormat::Markdown, true),
        &redactor,
    )
    .unwrap();
    for canary in [
        key_canary,
        val_canary,
        call_canary,
        out_canary,
        sum_canary,
        child_canary,
    ] {
        assert!(!md.content.contains(canary), "Markdown leaked `{canary}`");
    }
}

#[test]
fn missing_root_session_returns_error_without_writing_outputs() {
    let tmp = tempfile::tempdir().unwrap();
    let sessions_root = tmp.path().join("sessions");
    let err = export_session(
        &sessions_root,
        &request(sid(999), ExportFormat::Markdown, false),
        &SecretRedactor::empty(),
    )
    .unwrap_err();
    assert!(matches!(err, StoreError::Io { .. }));
}
