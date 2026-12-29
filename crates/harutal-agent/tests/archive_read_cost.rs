//! Finding 13 measurement fixture: archive read cost as sealed history grows.
//!
//! Builds deterministic synthetic sessions with identical live context and 1, 10, and 100
//! sealed segments, then measures active-only opens, full reconstruction, `context.stats`,
//! recent/old `context.recall`, and consecutive pages from the same old block. The fixture is a
//! manual benchmark (`#[ignore]`); it uses no network and only local temporary files.
//!
//! Run with:
//! `cargo test --release -p harutal-agent --test archive_read_cost -- --ignored --nocapture`
//!
//! Set `HARUTAL_ARCHIVE_COST_SEGMENTS=1,10,100` to choose segment counts, and
//! `HARUTAL_ARCHIVE_COST_SAMPLES=21` to choose warm samples.

#![expect(
    clippy::expect_used,
    clippy::let_underscore_must_use,
    clippy::print_stdout,
    clippy::return_and_then,
    clippy::unwrap_used,
    reason = "manual ignored benchmark fixture"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use harutal_agent::{ContextBudget, ContextTools, SecretRedactor};
use harutal_core::content::{AssistantPart, OriginIdentity};
use harutal_core::events::{
    CompactionStatus, CompactionTrigger, EventEnvelope, SessionEvent, SessionHeader,
};
use harutal_core::ids::{
    ApiProtocol, BaseUrl, BlockId, BlockRange, CompactionId, ModelId, ProviderId, Seq, SessionId,
    Sha256Digest, StepId, TurnId,
};
use harutal_core::policy::{PermissionMode, ToolContext};
use harutal_core::tools::{ContextRecallArgs, ContextStatsArgs};
use harutal_store::fs::SessionDir;
use harutal_store::jsonl::JsonlLog;
use harutal_store::projection::ProjectionEngine;
use jiff::Timestamp;

const CANARY: &str = "secret-canary";
const RECENT_TEXT: &str = "recent live answer";

fn session_id(fill: u8) -> SessionId {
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

fn origin() -> OriginIdentity {
    OriginIdentity {
        provider: ProviderId::try_new("archive.bench".to_owned()).unwrap(),
        base_url: BaseUrl::parse("http://localhost").unwrap(),
        model: ModelId::try_new("bench".to_owned()).unwrap(),
        api: ApiProtocol::ChatCompletions,
        prompt_sha256: Sha256Digest::from_bytes(b""),
        sdk_sha256: Sha256Digest::from_bytes(b""),
    }
}

fn varied_text(prefix: &str, chars: usize) -> String {
    let mut text = String::with_capacity(prefix.len() + chars);
    text.push_str(prefix);
    for index in 0..chars {
        let value = (index * 31 + index / 7 * 17) % 26;
        text.push(char::from(b'a' + u8::try_from(value).unwrap()));
    }
    text
}

fn block_completed(id: u64, first: u64, last: u64, text: &str) -> SessionEvent {
    SessionEvent::BlockCompleted {
        block_id: BlockId::new(id),
        first_seq: Seq(first),
        last_seq: Seq(last),
        chars: u64::try_from(text.chars().count()).unwrap_or(u64::MAX),
        tool_results: 0,
        tools: BTreeMap::new(),
        preview: text.chars().take(80).collect(),
    }
}

struct Fixture {
    session_id: SessionId,
    old_text: String,
    active_bytes: u64,
    sealed_compressed_bytes: u64,
    sealed_uncompressed_bytes: u64,
}

fn build_fixture(root: &Path, segments: usize, old_chars: usize) -> Fixture {
    let session_id = session_id(0x13);
    let dir = SessionDir::for_session(root, &session_id);
    dir.ensure_layout().unwrap();
    let log = JsonlLog::for_session(&dir);
    let header = SessionHeader::new(
        session_id,
        Timestamp::now(),
        PathBuf::from("/workspace"),
        "bench",
    );
    log.create(&header).unwrap();
    let mut seq = 0u64;
    let system_text = "harness prompt";
    log.append_batch(&[
        EventEnvelope::new(
            Seq(seq),
            Timestamp::now(),
            SessionEvent::SystemMessage {
                text: system_text.to_owned(),
                sha256: Sha256Digest::from_bytes(system_text.as_bytes()),
            },
        ),
        EventEnvelope::new(
            Seq(seq + 1),
            Timestamp::now(),
            SessionEvent::InstructionsSnapshot {
                sha256: Sha256Digest::from_bytes(b"agents"),
                files: vec![PathBuf::from("/workspace/AGENTS.md")],
                text: "agents".to_owned(),
            },
        ),
    ])
    .unwrap();
    seq += 2;
    let old_text = format!("old-block-0-{CANARY}-{}", varied_text("", old_chars));
    let mut shadowed: BTreeSet<Seq> = BTreeSet::new();
    let mut previous_summary: Option<(u64, u64)> = None;
    let mut sealed_uncompressed_bytes = 0u64;
    let mut sealed_compressed_bytes = 0u64;
    for index in 0..segments {
        let text = if index == 0 {
            old_text.clone()
        } else {
            varied_text(&format!("old-block-{index}-"), 64)
        };
        let assistant_seq = seq;
        let compaction_id: CompactionId =
            format!("0190f3a0-7c1e-7b2a-9d55-{:012x}", 0x1000 + index)
                .parse()
                .unwrap();
        let anchor = previous_summary.map_or(assistant_seq, |(_, anchor)| anchor);
        if let Some((previous_event, previous_anchor)) = previous_summary {
            shadowed.insert(Seq(previous_event));
            shadowed.insert(Seq(previous_anchor));
        }
        shadowed.insert(Seq(assistant_seq));
        let summary_seq = seq + 4;
        let cycle = vec![
            EventEnvelope::new(
                Seq(seq),
                Timestamp::now(),
                SessionEvent::AssistantMessage {
                    turn_id: turn_id(),
                    step_id: step_id(),
                    content: vec![AssistantPart::Text { text: text.clone() }],
                    provider_items: vec![],
                    finish_reason: None,
                },
            ),
            EventEnvelope::new(
                Seq(seq + 1),
                Timestamp::now(),
                block_completed(index as u64, assistant_seq, assistant_seq, &text),
            ),
            EventEnvelope::new(
                Seq(seq + 2),
                Timestamp::now(),
                SessionEvent::Usage {
                    request_id: "00000000-0000-7000-8000-000000000030".parse().unwrap(),
                    attempt: NonZeroU32::MIN,
                    input_tokens: 1_000 + index as u64,
                    output_tokens: 10,
                    reasoning_tokens: None,
                    cached_input_tokens: Some(500 + index as u64),
                },
            ),
            EventEnvelope::new(
                Seq(seq + 3),
                Timestamp::now(),
                SessionEvent::CompactionStart {
                    compaction_id,
                    trigger: CompactionTrigger::ModelBlocks,
                },
            ),
            EventEnvelope::new(
                Seq(seq + 4),
                Timestamp::now(),
                SessionEvent::CompactionSummary {
                    compaction_id,
                    block_range: BlockRange::new(BlockId::new(0), BlockId::new(index as u64))
                        .unwrap(),
                    anchor_seq: Seq(anchor),
                    shadowed_seqs: shadowed.iter().copied().collect(),
                    text: "live summary".to_owned(),
                    chars: 12,
                    chars_freed: None,
                    model: None,
                },
            ),
            EventEnvelope::new(
                Seq(seq + 5),
                Timestamp::now(),
                SessionEvent::CompactionEnd {
                    compaction_id,
                    status: CompactionStatus::Ok,
                },
            ),
        ];
        log.append_batch(&cycle).unwrap();
        let uncompressed_bytes = std::fs::metadata(log.path()).unwrap().len();
        let report = log
            .split_after_compaction(6, Timestamp::now())
            .unwrap()
            .expect("each cycle should split");
        let segment_path = log.path().parent().unwrap().join(&report.segment_path);
        sealed_uncompressed_bytes += uncompressed_bytes;
        sealed_compressed_bytes += std::fs::metadata(segment_path).unwrap().len();
        previous_summary = Some((summary_seq, anchor));
        seq = report.checkpoint_seq.0 + 1;
    }
    let recent_assistant_seq = seq;
    log.append_batch(&[
        EventEnvelope::new(
            Seq(seq),
            Timestamp::now(),
            SessionEvent::AssistantMessage {
                turn_id: turn_id(),
                step_id: step_id(),
                content: vec![AssistantPart::Text {
                    text: RECENT_TEXT.to_owned(),
                }],
                provider_items: vec![],
                finish_reason: None,
            },
        ),
        EventEnvelope::new(
            Seq(seq + 1),
            Timestamp::now(),
            block_completed(
                segments as u64,
                recent_assistant_seq,
                recent_assistant_seq,
                RECENT_TEXT,
            ),
        ),
    ])
    .unwrap();
    Fixture {
        session_id,
        old_text,
        active_bytes: std::fs::metadata(log.path()).unwrap().len(),
        sealed_compressed_bytes,
        sealed_uncompressed_bytes,
    }
}

fn percentile(samples: &[Duration], fraction: f64) -> f64 {
    let mut sorted = samples.to_vec();
    sorted.sort();
    let index = ((sorted.len() as f64 * fraction).ceil() as usize)
        .saturating_sub(1)
        .min(sorted.len().saturating_sub(1));
    sorted[index].as_secs_f64() * 1000.0
}

fn io_rchar() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/self/io").ok()?;
    text.lines().find_map(|line| {
        line.strip_prefix("rchar:")
            .and_then(|value| value.trim().parse().ok())
    })
}

fn measure<F>(samples: usize, mut operation: F) -> (f64, f64, f64, Option<u64>)
where
    F: FnMut(),
{
    let rchar_before = io_rchar();
    let first = Instant::now();
    operation();
    let cold_ms = first.elapsed().as_secs_f64() * 1000.0;
    let cold_rchar = rchar_before
        .zip(io_rchar())
        .map(|(before, after)| after.saturating_sub(before));
    let mut timings = Vec::with_capacity(samples);
    for _ in 0..samples {
        let started = Instant::now();
        operation();
        timings.push(started.elapsed());
    }
    (
        cold_ms,
        percentile(&timings, 0.50),
        percentile(&timings, 0.95),
        cold_rchar,
    )
}

fn cpu_model() -> String {
    std::fs::read_to_string("/proc/cpuinfo")
        .ok()
        .and_then(|text| {
            text.lines()
                .find(|line| line.starts_with("model name"))
                .and_then(|line| line.split_once(':'))
                .map(|(_, value)| value.trim().to_owned())
        })
        .unwrap_or_else(|| "unknown".to_owned())
}

fn vm_hwm_kib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status.lines().find_map(|line| {
        line.strip_prefix("VmHWM:")
            .and_then(|value| value.split_whitespace().next())
            .and_then(|value| value.parse().ok())
    })
}

#[test]
#[ignore = "manual deterministic measurement fixture for finding 13"]
fn archive_read_cost_scales_with_sealed_segments() {
    let segments = std::env::var("HARUTAL_ARCHIVE_COST_SEGMENTS")
        .ok()
        .map(|value| {
            value
                .split(',')
                .map(|part| part.trim().parse::<usize>().unwrap())
                .collect::<Vec<_>>()
        })
        .unwrap_or_else(|| vec![1, 10, 100]);
    let samples = std::env::var("HARUTAL_ARCHIVE_COST_SAMPLES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(21);
    println!(
        "machine os={} arch={} cpus={:?} cpu={:?}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        std::thread::available_parallelism()
            .ok()
            .map(|value| value.get()),
        cpu_model()
    );
    let root = tempfile::tempdir().unwrap();
    let redactor = SecretRedactor::new([CANARY]).unwrap();
    for segment_count in segments {
        let case_root = root.path().join(format!("segments-{segment_count}"));
        std::fs::create_dir_all(&case_root).unwrap();
        let fixture = build_fixture(&case_root, segment_count, 9_000);
        let dir = SessionDir::for_session(&case_root, &fixture.session_id);
        let log = JsonlLog::for_session(&dir);
        let ctx = ToolContext {
            session_id: fixture.session_id,
            workspace_root: PathBuf::from("/workspace"),
            permission_mode: PermissionMode::ReadOnly,
        };
        let tools = ContextTools::new(
            case_root.clone(),
            redactor.clone(),
            ContextBudget::default(),
        );
        let redacted_old = redactor.redact(&fixture.old_text);
        let old_args = || ContextRecallArgs {
            block_id: BlockId::new(0),
            offset: None,
            limit: Some(16_000),
        };
        let recent_args = || ContextRecallArgs {
            block_id: BlockId::new(segment_count as u64),
            offset: None,
            limit: None,
        };

        // Validate exact results against full reconstruction before timing.
        let full_events = log.read_valid_prefix().unwrap().events;
        let full_projection = ProjectionEngine::derive_model_history(&full_events, &origin(), None);
        let stats = tools.stats(&ctx, &ContextStatsArgs::default()).unwrap();
        assert_eq!(stats.compactable, full_projection.compactable_aggregate());
        assert_eq!(stats.summaries, full_projection.summary_aggregate());
        assert_eq!(stats.session_cache, full_projection.session_cache);
        assert_eq!(
            stats.since_compaction_cache,
            full_projection.since_compaction_cache
        );
        assert_eq!(stats.last_input_tokens, full_projection.last_input_tokens);
        let recalled = tools.recall(&ctx, &old_args()).unwrap();
        assert_eq!(recalled.text, redacted_old);
        let recent = tools.recall(&ctx, &recent_args()).unwrap();
        assert_eq!(recent.text, RECENT_TEXT);
        assert!(!recalled.text.contains(CANARY));

        println!(
            "case segments={segment_count} active_bytes={} sealed_compressed_bytes={} sealed_uncompressed_bytes={} live_text_chars={} samples={samples}",
            fixture.active_bytes,
            fixture.sealed_compressed_bytes,
            fixture.sealed_uncompressed_bytes,
            fixture.old_text.chars().count()
        );
        let report = |name: &str, stats: (f64, f64, f64, Option<u64>), segments_visited: usize| {
            println!(
                "op={name} segments_visited={segments_visited} cold_ms={:.3} median_ms={:.3} p95_ms={:.3} cold_read_bytes={:?}",
                stats.0, stats.1, stats.2, stats.3
            );
        };
        let stats = measure(samples, || {
            let _ = log.read_active_prefix().unwrap();
        });
        report("active_open", stats, 0);
        let stats = measure(samples, || {
            let _ = log.read_valid_prefix().unwrap();
        });
        report("full_open", stats, segment_count);
        let stats = measure(samples, || {
            let prefix = log.read_active_prefix().unwrap();
            let _ = ProjectionEngine::derive_model_history(&prefix.events, &origin(), None);
        });
        report("restart_request", stats, 0);
        let stats = measure(samples, || {
            let _ = tools.stats(&ctx, &ContextStatsArgs::default()).unwrap();
        });
        report("stats", stats, 0);
        let stats = measure(samples, || {
            let _ = tools.recall(&ctx, &recent_args()).unwrap();
        });
        report("recent_recall", stats, 0);
        let stats = measure(samples, || {
            let _ = tools.recall(&ctx, &old_args()).unwrap();
        });
        report("old_recall", stats, segment_count);
        let stats = measure(samples, || {
            let first = tools
                .recall(
                    &ctx,
                    &ContextRecallArgs {
                        block_id: BlockId::new(0),
                        offset: Some(0),
                        limit: Some(8_000),
                    },
                )
                .unwrap();
            let second = tools
                .recall(
                    &ctx,
                    &ContextRecallArgs {
                        block_id: BlockId::new(0),
                        offset: Some(8_000),
                        limit: Some(8_000),
                    },
                )
                .unwrap();
            assert_eq!(first.offset, 0);
            assert_eq!(second.offset, 8_000);
        });
        report("consecutive_pages", stats, segment_count);
        if let Some(hwm) = vm_hwm_kib() {
            println!("case_end segments={segment_count} vm_hwm_kib={hwm}");
        }
    }
}
