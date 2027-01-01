//! Outer-output deduplication for unchanged live `fs.read` dumps (ADR 0059).
//!
//! Inside Python, `tools.fs.read` always returns full raw UTF-8 `content` so parsing, regexes,
//! and edit-hunk construction keep working unmodified. When finalizing the outer `run_code` result
//! text, verbatim substrings (`>= 512` bytes) from non-forced `fs.read` calls whose exact
//! `(sha256, content)` already appears verbatim in an uncompacted, non-dropped live block are
//! replaced with a concise omission notice. Non-verbatim dumps of unchanged live files in large
//! outputs (`>= 4,096` bytes) receive a trailing one-line hint instead of altering formatted text.

use std::collections::{BTreeMap, BTreeSet};

use harutal_core::content::OriginIdentity;
use harutal_core::events::{
    EventEnvelope, SessionEvent, ToolCallPayload, ToolOutcome, ToolResultPayload,
};
use harutal_core::ids::{BlockId, CallId, Sha256Digest};
use harutal_core::tools::{FsReadArgs, FsReadOutput, HostToolCall, HostToolOutput};
use harutal_store::projection::ProjectionEngine;

/// Minimum byte length of an `fs.read` payload eligible for outer-output deduplication.
pub(crate) const LIVE_FS_READ_DEDUP_MIN_BYTES: usize = 512;

/// Minimum outer `run_code` output length before appending a non-verbatim live-file hint.
pub(crate) const LIVE_FS_READ_NOTE_MIN_OUTPUT_BYTES: usize = 4_096;

/// One verbatim file snapshot known to be live in an earlier uncompacted block.
struct LiveFileSnapshot {
    sha256: Sha256Digest,
    start_line: u64,
    end_line: u64,
    block_id: BlockId,
    content: String,
}

/// Deduplicates unchanged live `fs.read` outputs in the finalized outer `run_code` result.
pub(crate) fn dedup_live_fs_reads(
    events_before: &[EventEnvelope],
    events_after: &[EventEnvelope],
    origin: &OriginIdentity,
    parent_call_id: &CallId,
    outcome: &mut ToolOutcome,
) {
    let ToolOutcome::Ok(ToolResultPayload::RunCode { text }) = outcome else {
        return;
    };
    if text.len() < LIVE_FS_READ_DEDUP_MIN_BYTES {
        return;
    }

    let current_reads = collect_current_program_reads(events_after, parent_call_id);
    if current_reads.is_empty() {
        return;
    }

    let snapshots = collect_live_snapshots(events_before, origin);
    if snapshots.is_empty() {
        return;
    }

    let mut matched: Vec<(&FsReadArgs, &FsReadOutput, BlockId)> = Vec::new();
    for (args, out) in &current_reads {
        if args.force == Some(true) || out.content.len() < LIVE_FS_READ_DEDUP_MIN_BYTES {
            continue;
        }
        // Prefer the most recent live block holding the exact unchanged content.
        if let Some(snap) = snapshots.iter().rev().find(|snap| {
            snap.sha256 == out.sha256
                && snap.start_line <= out.start_line
                && snap.end_line >= out.end_line
                && snap.content.contains(out.content.as_str())
        }) {
            matched.push((args, out, snap.block_id));
        }
    }
    if matched.is_empty() {
        return;
    }

    // Replace longer substrings first so sub-slices never break larger matches.
    matched.sort_by_key(|item| std::cmp::Reverse(item.1.content.len()));

    let mut non_verbatim_unchanged: Vec<(String, BlockId)> = Vec::new();
    let mut seen_notes: BTreeSet<(String, BlockId)> = BTreeSet::new();

    for (args, out, block_id) in matched {
        if text.contains(out.content.as_str()) {
            let short_sha = short_digest(&out.sha256);
            let notice = format!(
                "[fs.read omitted: {} lines {}..={} unchanged since {block_id} (sha256 {short_sha}); already live in context — pass force=True to tools.fs.read or recall {block_id} if needed]",
                args.path, out.start_line, out.end_line
            );
            *text = text.replace(out.content.as_str(), &notice);
        } else {
            let key = (args.path.clone(), block_id);
            if seen_notes.insert(key.clone()) {
                non_verbatim_unchanged.push(key);
            }
        }
    }

    if !non_verbatim_unchanged.is_empty() && text.len() >= LIVE_FS_READ_NOTE_MIN_OUTPUT_BYTES {
        let items: Vec<String> = non_verbatim_unchanged
            .into_iter()
            .map(|(path, block_id)| format!("{path} ({block_id})"))
            .collect();
        text.push_str(&format!(
            "\n[note: unchanged live file(s) already in context: {} — avoid re-printing unchanged live files]",
            items.join(", ")
        ));
    }
}

fn short_digest(digest: &Sha256Digest) -> String {
    let hex = digest.to_hex();
    hex.chars().take(12).collect()
}

fn collect_live_snapshots(
    events_before: &[EventEnvelope],
    origin: &OriginIdentity,
) -> Vec<LiveFileSnapshot> {
    let history = ProjectionEngine::derive_model_history(events_before, origin, None);
    let mut snapshots = Vec::new();

    for block in &history.live_blocks {
        let block_events: Vec<&EventEnvelope> = events_before
            .iter()
            .filter(|env| env.seq >= block.first_seq && env.seq <= block.last_seq)
            .collect();
        if block_events.is_empty() {
            continue;
        }

        // Collect outer run_code source and result text (only when tool results are still live).
        let mut outer_sources: Vec<&str> = Vec::new();
        let mut outer_results: Vec<&str> = Vec::new();
        let mut nested_reads: BTreeMap<CallId, &FsReadArgs> = BTreeMap::new();
        let mut nested_writes: BTreeMap<CallId, &str> = BTreeMap::new();

        for env in &block_events {
            match &env.event {
                SessionEvent::ToolCall {
                    payload: ToolCallPayload::RunCode(args),
                    ..
                } => {
                    outer_sources.push(args.code.as_str());
                }
                SessionEvent::ToolResult {
                    outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { text }),
                    ..
                } if block.tool_results > 0 => {
                    outer_results.push(text.as_str());
                }
                SessionEvent::ToolCall {
                    call_id,
                    payload: ToolCallPayload::HostTool { call, .. },
                    ..
                } => match call {
                    HostToolCall::FsRead(args) => {
                        nested_reads.insert(call_id.clone(), args);
                    }
                    HostToolCall::FsWrite(args) => {
                        nested_writes.insert(call_id.clone(), args.content.as_str());
                    }
                    _ => {}
                },
                _ => {}
            }
        }

        for env in &block_events {
            let SessionEvent::ToolResult {
                call_id,
                outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(output)),
                ..
            } = &env.event
            else {
                continue;
            };
            match output {
                HostToolOutput::FsRead(out) => {
                    if block.tool_results > 0
                        && nested_reads.contains_key(call_id)
                        && out.content.len() >= LIVE_FS_READ_DEDUP_MIN_BYTES
                        && outer_results
                            .iter()
                            .any(|outer| outer.contains(out.content.as_str()))
                    {
                        snapshots.push(LiveFileSnapshot {
                            sha256: out.sha256,
                            start_line: out.start_line,
                            end_line: out.end_line,
                            block_id: block.block_id,
                            content: out.content.clone(),
                        });
                    }
                }
                HostToolOutput::FsWrite(out) => {
                    if let Some(written) = nested_writes.get(call_id)
                        && written.len() >= LIVE_FS_READ_DEDUP_MIN_BYTES
                        && outer_sources.iter().any(|source| source.contains(*written))
                    {
                        snapshots.push(LiveFileSnapshot {
                            sha256: out.sha256,
                            start_line: 1,
                            end_line: out.lines,
                            block_id: block.block_id,
                            content: (*written).to_owned(),
                        });
                    }
                }
                _ => {}
            }
        }
    }

    snapshots
}

fn collect_current_program_reads(
    events_after: &[EventEnvelope],
    parent_call_id: &CallId,
) -> Vec<(FsReadArgs, FsReadOutput)> {
    let mut calls: BTreeMap<CallId, FsReadArgs> = BTreeMap::new();
    let mut reads = Vec::new();
    for env in events_after {
        match &env.event {
            SessionEvent::ToolCall {
                call_id,
                payload:
                    ToolCallPayload::HostTool {
                        parent_call_id: call_parent,
                        call: HostToolCall::FsRead(args),
                    },
                ..
            } if call_parent == parent_call_id => {
                calls.insert(call_id.clone(), args.clone());
            }
            SessionEvent::ToolResult {
                call_id,
                outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsRead(out))),
                ..
            } => {
                if let Some(args) = calls.remove(call_id) {
                    reads.push((args, out.clone()));
                }
            }
            _ => {}
        }
    }
    reads
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use harutal_core::content::AssistantPart;
    use harutal_core::events::{CompactionStatus, CompactionTrigger, PruneAction};
    use harutal_core::ids::{
        ApiProtocol, BaseUrl, CompactionId, ModelId, ProviderId, Seq, StepId, TurnId,
    };
    use harutal_core::tools::{FsWriteArgs, FsWriteOutput, RunCodeArgs};
    use jiff::Timestamp;

    use super::*;

    fn test_origin() -> OriginIdentity {
        OriginIdentity {
            provider: ProviderId::try_new("mock").unwrap(),
            base_url: BaseUrl::parse("https://example.test/v1").unwrap(),
            model: ModelId::try_new("mock-model").unwrap(),
            api: ApiProtocol::ChatCompletions,
            prompt_sha256: Sha256Digest::from_bytes(b"prompt"),
            sdk_sha256: Sha256Digest::from_bytes(b"sdk"),
        }
    }

    fn make_envelopes(events: Vec<SessionEvent>) -> Vec<EventEnvelope> {
        let ts = Timestamp::now();
        events
            .into_iter()
            .enumerate()
            .map(|(idx, event)| EventEnvelope::new(Seq(idx as u64), ts, event))
            .collect()
    }

    fn sample_file(tag: &str, lines: usize) -> (String, Sha256Digest) {
        let mut body = String::new();
        for i in 1..=lines {
            body.push_str(&format!(
                "line {i:03} for {tag}: abcdefghijklmnopqrstuvwxyz\n"
            ));
        }
        let digest = Sha256Digest::from_bytes(body.as_bytes());
        (body, digest)
    }

    fn read_args(
        path: &str,
        start: Option<u64>,
        end: Option<u64>,
        force: Option<bool>,
    ) -> FsReadArgs {
        FsReadArgs {
            path: path.to_owned(),
            offset: start,
            limit: None,
            end_line: end,
            force,
        }
    }

    #[derive(Clone, Copy)]
    struct ReadBlockSpec<'a> {
        block_idx: u64,
        first_seq: u64,
        turn_id: TurnId,
        path: &'a str,
        content: &'a str,
        sha256: Sha256Digest,
        start_line: u64,
        end_line: u64,
        print_to_stdout: bool,
    }

    fn read_block_events(spec: ReadBlockSpec<'_>) -> Vec<SessionEvent> {
        let step_id = StepId::from_u128(
            0x0190_f3a0_7c1e_7b2a_9d55_0000_0000_0001 + u128::from(spec.block_idx),
        );
        let outer_id = CallId::try_new(format!("outer-{}", spec.block_idx)).unwrap();
        let inner_id = CallId::try_new(format!("inner-{}", spec.block_idx)).unwrap();
        let outer_text = if spec.print_to_stdout {
            format!("=== {} ===\n{}", spec.path, spec.content)
        } else {
            "ok".to_owned()
        };
        let last_seq = spec.first_seq + 5;
        vec![
            SessionEvent::AssistantMessage {
                turn_id: spec.turn_id,
                step_id,
                content: vec![AssistantPart::Text {
                    text: "reading".to_owned(),
                }],
                provider_items: Vec::new(),
                finish_reason: None,
            },
            SessionEvent::ToolCall {
                call_id: outer_id.clone(),
                turn_id: spec.turn_id,
                step_id,
                payload: ToolCallPayload::RunCode(RunCodeArgs {
                    code: format!("r = await tools.fs.read(path=\"{}\")", spec.path),
                    timeout: None,
                }),
            },
            SessionEvent::ToolCall {
                call_id: inner_id.clone(),
                turn_id: spec.turn_id,
                step_id,
                payload: ToolCallPayload::HostTool {
                    parent_call_id: outer_id.clone(),
                    call: HostToolCall::FsRead(read_args(
                        spec.path,
                        Some(spec.start_line),
                        Some(spec.end_line),
                        None,
                    )),
                },
            },
            SessionEvent::ToolResult {
                call_id: inner_id,
                outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsRead(
                    FsReadOutput {
                        content: spec.content.to_owned(),
                        start_line: spec.start_line,
                        end_line: spec.end_line,
                        total_lines: spec.end_line,
                        truncated: false,
                        sha256: spec.sha256,
                    },
                ))),
                duration: Duration::from_millis(1),
            },
            SessionEvent::ToolResult {
                call_id: outer_id,
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { text: outer_text }),
                duration: Duration::from_millis(2),
            },
            SessionEvent::BlockCompleted {
                block_id: BlockId::new(spec.block_idx),
                first_seq: Seq(spec.first_seq),
                last_seq: Seq(last_seq),
                chars: spec.content.chars().count() as u64,
                tool_results: 1,
                tools: BTreeMap::new(),
                preview: "reading".to_owned(),
            },
        ]
    }

    struct CurrentReadSpec<'a> {
        turn_id: TurnId,
        parent_id: &'a CallId,
        args: FsReadArgs,
        content: &'a str,
        sha256: Sha256Digest,
        start_line: u64,
        end_line: u64,
    }

    fn current_read_events(
        base_events: &[EventEnvelope],
        spec: CurrentReadSpec<'_>,
    ) -> Vec<EventEnvelope> {
        let step_id = StepId::from_u128(0x0190_f3a0_7c1e_7b2a_9d55_0000_0000_9999);
        let inner_id = CallId::try_new("inner-cur").unwrap();
        let mut all = base_events.to_vec();
        let ts = Timestamp::now();
        for (next, event) in (all.len() as u64..).zip([
            SessionEvent::ToolCall {
                call_id: inner_id.clone(),
                turn_id: spec.turn_id,
                step_id,
                payload: ToolCallPayload::HostTool {
                    parent_call_id: spec.parent_id.clone(),
                    call: HostToolCall::FsRead(spec.args),
                },
            },
            SessionEvent::ToolResult {
                call_id: inner_id,
                outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsRead(
                    FsReadOutput {
                        content: spec.content.to_owned(),
                        start_line: spec.start_line,
                        end_line: spec.end_line,
                        total_lines: 30,
                        truncated: false,
                        sha256: spec.sha256,
                    },
                ))),
                duration: Duration::from_millis(1),
            },
        ]) {
            all.push(EventEnvelope::new(Seq(next), ts, event));
        }
        all
    }

    #[test]
    fn verbatim_reread_is_replaced_with_omission_notice() {
        let turn_id = TurnId::from_u128(0x0190_f3a0_7c1e_7b2a_9d55_0000_0001_0001);
        let (content, sha) = sample_file("alpha", 30);
        let events_before = make_envelopes(read_block_events(ReadBlockSpec {
            block_idx: 0,
            first_seq: 0,
            turn_id,
            path: "src/lib.rs",
            content: &content,
            sha256: sha,
            start_line: 1,
            end_line: 30,
            print_to_stdout: true,
        }));
        let parent_id = CallId::try_new("outer-cur").unwrap();
        let events_after = current_read_events(
            &events_before,
            CurrentReadSpec {
                turn_id,
                parent_id: &parent_id,
                args: read_args("src/lib.rs", Some(1), Some(30), None),
                content: &content,
                sha256: sha,
                start_line: 1,
                end_line: 30,
            },
        );
        let mut outcome = ToolOutcome::Ok(ToolResultPayload::RunCode {
            text: format!("HEAD\n{content}\nTAIL"),
        });

        dedup_live_fs_reads(
            &events_before,
            &events_after,
            &test_origin(),
            &parent_id,
            &mut outcome,
        );

        let ToolOutcome::Ok(ToolResultPayload::RunCode { text }) = outcome else {
            panic!("expected RunCode ok");
        };
        assert!(!text.contains(&content));
        assert!(
            text.contains(
                "HEAD\n[fs.read omitted: src/lib.rs lines 1..=30 unchanged since block 0"
            ),
            "{text}"
        );
        assert!(text.contains("force=True"), "{text}");
        assert!(text.contains("recall block 0"), "{text}");
        assert!(text.ends_with("\nTAIL"), "{text}");
    }

    #[test]
    fn subrange_reread_of_live_full_read_is_replaced() {
        let turn_id = TurnId::from_u128(0x0190_f3a0_7c1e_7b2a_9d55_0000_0001_0002);
        let (content, sha) = sample_file("subrange", 30);
        let slice: String = content
            .lines()
            .skip(9)
            .take(15)
            .map(|l| format!("{l}\n"))
            .collect();
        assert!(slice.len() >= LIVE_FS_READ_DEDUP_MIN_BYTES);

        let events_before = make_envelopes(read_block_events(ReadBlockSpec {
            block_idx: 0,
            first_seq: 0,
            turn_id,
            path: "src/db.rs",
            content: &content,
            sha256: sha,
            start_line: 1,
            end_line: 30,
            print_to_stdout: true,
        }));
        let parent_id = CallId::try_new("outer-cur").unwrap();
        let events_after = current_read_events(
            &events_before,
            CurrentReadSpec {
                turn_id,
                parent_id: &parent_id,
                args: read_args("src/db.rs", Some(10), Some(24), None),
                content: &slice,
                sha256: sha,
                start_line: 10,
                end_line: 24,
            },
        );
        let mut outcome = ToolOutcome::Ok(ToolResultPayload::RunCode {
            text: slice.clone(),
        });

        dedup_live_fs_reads(
            &events_before,
            &events_after,
            &test_origin(),
            &parent_id,
            &mut outcome,
        );

        let ToolOutcome::Ok(ToolResultPayload::RunCode { text }) = outcome else {
            panic!("expected RunCode ok");
        };
        assert!(!text.contains(&slice));
        assert!(
            text.contains("src/db.rs lines 10..=24 unchanged since block 0"),
            "{text}"
        );
    }

    #[test]
    fn earlier_verbatim_fs_write_deduplicates_later_fs_read() {
        let turn_id = TurnId::from_u128(0x0190_f3a0_7c1e_7b2a_9d55_0000_0001_0003);
        let step_id = StepId::from_u128(0x0190_f3a0_7c1e_7b2a_9d55_0000_0002_0003);
        let (content, sha) = sample_file("written", 30);
        let outer_id = CallId::try_new("outer-w").unwrap();
        let inner_id = CallId::try_new("inner-w").unwrap();
        let events_before = make_envelopes(vec![
            SessionEvent::AssistantMessage {
                turn_id,
                step_id,
                content: vec![AssistantPart::Text {
                    text: "writing".to_owned(),
                }],
                provider_items: Vec::new(),
                finish_reason: None,
            },
            SessionEvent::ToolCall {
                call_id: outer_id.clone(),
                turn_id,
                step_id,
                payload: ToolCallPayload::RunCode(RunCodeArgs {
                    code: format!(
                        "await tools.fs.write(path=\"src/wal.rs\", content='''{content}''')"
                    ),
                    timeout: None,
                }),
            },
            SessionEvent::ToolCall {
                call_id: inner_id.clone(),
                turn_id,
                step_id,
                payload: ToolCallPayload::HostTool {
                    parent_call_id: outer_id.clone(),
                    call: HostToolCall::FsWrite(FsWriteArgs {
                        path: "src/wal.rs".to_owned(),
                        content: content.clone(),
                        expected_sha256: None,
                    }),
                },
            },
            SessionEvent::ToolResult {
                call_id: inner_id,
                outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsWrite(
                    FsWriteOutput {
                        bytes: content.len() as u64,
                        lines: 30,
                        created: true,
                        diff: None,
                        sha256: sha,
                    },
                ))),
                duration: Duration::from_millis(1),
            },
            SessionEvent::ToolResult {
                call_id: outer_id,
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode {
                    text: "wrote 30 lines".to_owned(),
                }),
                duration: Duration::from_millis(2),
            },
            SessionEvent::BlockCompleted {
                block_id: BlockId::new(0),
                first_seq: Seq(0),
                last_seq: Seq(5),
                chars: content.chars().count() as u64,
                tool_results: 1,
                tools: BTreeMap::new(),
                preview: "writing".to_owned(),
            },
        ]);

        let parent_id = CallId::try_new("outer-cur").unwrap();
        let events_after = current_read_events(
            &events_before,
            CurrentReadSpec {
                turn_id,
                parent_id: &parent_id,
                args: read_args("src/wal.rs", Some(1), Some(30), None),
                content: &content,
                sha256: sha,
                start_line: 1,
                end_line: 30,
            },
        );
        let mut outcome = ToolOutcome::Ok(ToolResultPayload::RunCode {
            text: content.clone(),
        });

        dedup_live_fs_reads(
            &events_before,
            &events_after,
            &test_origin(),
            &parent_id,
            &mut outcome,
        );

        let ToolOutcome::Ok(ToolResultPayload::RunCode { text }) = outcome else {
            panic!("expected RunCode ok");
        };
        assert!(
            text.contains("[fs.read omitted: src/wal.rs lines 1..=30 unchanged since block 0"),
            "{text}"
        );
    }

    #[test]
    fn force_true_keeps_full_output() {
        let turn_id = TurnId::from_u128(0x0190_f3a0_7c1e_7b2a_9d55_0000_0001_0004);
        let (content, sha) = sample_file("forced", 30);
        let events_before = make_envelopes(read_block_events(ReadBlockSpec {
            block_idx: 0,
            first_seq: 0,
            turn_id,
            path: "src/lib.rs",
            content: &content,
            sha256: sha,
            start_line: 1,
            end_line: 30,
            print_to_stdout: true,
        }));
        let parent_id = CallId::try_new("outer-cur").unwrap();
        let events_after = current_read_events(
            &events_before,
            CurrentReadSpec {
                turn_id,
                parent_id: &parent_id,
                args: read_args("src/lib.rs", Some(1), Some(30), Some(true)),
                content: &content,
                sha256: sha,
                start_line: 1,
                end_line: 30,
            },
        );
        let mut outcome = ToolOutcome::Ok(ToolResultPayload::RunCode {
            text: content.clone(),
        });

        dedup_live_fs_reads(
            &events_before,
            &events_after,
            &test_origin(),
            &parent_id,
            &mut outcome,
        );

        let ToolOutcome::Ok(ToolResultPayload::RunCode { text }) = outcome else {
            panic!("expected RunCode ok");
        };
        assert_eq!(text, content);
    }

    #[test]
    fn changed_sha256_is_not_deduplicated() {
        let turn_id = TurnId::from_u128(0x0190_f3a0_7c1e_7b2a_9d55_0000_0001_0005);
        let (old_content, old_sha) = sample_file("old", 30);
        let (new_content, new_sha) = sample_file("new", 30);
        let events_before = make_envelopes(read_block_events(ReadBlockSpec {
            block_idx: 0,
            first_seq: 0,
            turn_id,
            path: "src/lib.rs",
            content: &old_content,
            sha256: old_sha,
            start_line: 1,
            end_line: 30,
            print_to_stdout: true,
        }));
        let parent_id = CallId::try_new("outer-cur").unwrap();
        let events_after = current_read_events(
            &events_before,
            CurrentReadSpec {
                turn_id,
                parent_id: &parent_id,
                args: read_args("src/lib.rs", Some(1), Some(30), None),
                content: &new_content,
                sha256: new_sha,
                start_line: 1,
                end_line: 30,
            },
        );
        let mut outcome = ToolOutcome::Ok(ToolResultPayload::RunCode {
            text: new_content.clone(),
        });

        dedup_live_fs_reads(
            &events_before,
            &events_after,
            &test_origin(),
            &parent_id,
            &mut outcome,
        );

        let ToolOutcome::Ok(ToolResultPayload::RunCode { text }) = outcome else {
            panic!("expected RunCode ok");
        };
        assert_eq!(text, new_content);
    }

    #[test]
    fn unprinted_earlier_fs_read_does_not_deduplicate() {
        let turn_id = TurnId::from_u128(0x0190_f3a0_7c1e_7b2a_9d55_0000_0001_0006);
        let (content, sha) = sample_file("silent", 30);
        let events_before = make_envelopes(read_block_events(ReadBlockSpec {
            block_idx: 0,
            first_seq: 0,
            turn_id,
            path: "src/lib.rs",
            content: &content,
            sha256: sha,
            start_line: 1,
            end_line: 30,
            print_to_stdout: false,
        }));
        let parent_id = CallId::try_new("outer-cur").unwrap();
        let events_after = current_read_events(
            &events_before,
            CurrentReadSpec {
                turn_id,
                parent_id: &parent_id,
                args: read_args("src/lib.rs", Some(1), Some(30), None),
                content: &content,
                sha256: sha,
                start_line: 1,
                end_line: 30,
            },
        );
        let mut outcome = ToolOutcome::Ok(ToolResultPayload::RunCode {
            text: content.clone(),
        });

        dedup_live_fs_reads(
            &events_before,
            &events_after,
            &test_origin(),
            &parent_id,
            &mut outcome,
        );

        let ToolOutcome::Ok(ToolResultPayload::RunCode { text }) = outcome else {
            panic!("expected RunCode ok");
        };
        assert_eq!(text, content);
    }

    #[test]
    fn dropped_or_compacted_block_does_not_deduplicate() {
        let turn_id = TurnId::from_u128(0x0190_f3a0_7c1e_7b2a_9d55_0000_0001_0007);
        let (content, sha) = sample_file("dropped", 30);
        let mut raw = read_block_events(ReadBlockSpec {
            block_idx: 0,
            first_seq: 0,
            turn_id,
            path: "src/lib.rs",
            content: &content,
            sha256: sha,
            start_line: 1,
            end_line: 30,
            print_to_stdout: true,
        });
        let cid = CompactionId::from_u128(0x0190_f3a0_7c1e_7b2a_9d55_0000_0003_0007);
        raw.push(SessionEvent::CompactionStart {
            compaction_id: cid,
            trigger: CompactionTrigger::ModelBlocks,
        });
        raw.push(SessionEvent::CompactionPrune {
            compaction_id: cid,
            target_seq: Seq(4),
            action: PruneAction::ToolResultsDropped {
                block_id: BlockId::new(0),
                replacement_text: "[dropped]".to_owned(),
            },
        });
        raw.push(SessionEvent::CompactionEnd {
            compaction_id: cid,
            status: CompactionStatus::Ok,
        });
        let events_before = make_envelopes(raw);
        let parent_id = CallId::try_new("outer-cur").unwrap();
        let events_after = current_read_events(
            &events_before,
            CurrentReadSpec {
                turn_id,
                parent_id: &parent_id,
                args: read_args("src/lib.rs", Some(1), Some(30), None),
                content: &content,
                sha256: sha,
                start_line: 1,
                end_line: 30,
            },
        );
        let mut outcome = ToolOutcome::Ok(ToolResultPayload::RunCode {
            text: content.clone(),
        });

        dedup_live_fs_reads(
            &events_before,
            &events_after,
            &test_origin(),
            &parent_id,
            &mut outcome,
        );

        let ToolOutcome::Ok(ToolResultPayload::RunCode { text }) = outcome else {
            panic!("expected RunCode ok");
        };
        assert_eq!(text, content);
    }

    #[test]
    fn large_non_verbatim_dump_appends_note_without_altering_output() {
        let turn_id = TurnId::from_u128(0x0190_f3a0_7c1e_7b2a_9d55_0000_0001_0008);
        let (content, sha) = sample_file("formatted", 30);
        let events_before = make_envelopes(read_block_events(ReadBlockSpec {
            block_idx: 0,
            first_seq: 0,
            turn_id,
            path: "src/lib.rs",
            content: &content,
            sha256: sha,
            start_line: 1,
            end_line: 30,
            print_to_stdout: true,
        }));
        let parent_id = CallId::try_new("outer-cur").unwrap();
        let events_after = current_read_events(
            &events_before,
            CurrentReadSpec {
                turn_id,
                parent_id: &parent_id,
                args: read_args("src/lib.rs", Some(1), Some(30), None),
                content: &content,
                sha256: sha,
                start_line: 1,
                end_line: 30,
            },
        );
        let formatted: String = (0..120)
            .map(|i| format!("numbered {i:03}: xxxxxxxxxxxxxxxxxxxxxxxxxx\n"))
            .collect();
        assert!(formatted.len() >= LIVE_FS_READ_NOTE_MIN_OUTPUT_BYTES);
        assert!(!formatted.contains(&content));
        let mut outcome = ToolOutcome::Ok(ToolResultPayload::RunCode {
            text: formatted.clone(),
        });

        dedup_live_fs_reads(
            &events_before,
            &events_after,
            &test_origin(),
            &parent_id,
            &mut outcome,
        );

        let ToolOutcome::Ok(ToolResultPayload::RunCode { text }) = outcome else {
            panic!("expected RunCode ok");
        };
        assert!(text.starts_with(&formatted));
        assert!(
            text.contains("[note: unchanged live file(s) already in context: src/lib.rs (block 0)"),
            "{text}"
        );
    }
}
