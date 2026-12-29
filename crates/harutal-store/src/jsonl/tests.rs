//! Unit tests for `jsonl`.

use std::num::NonZeroU32;
use std::path::PathBuf;
use std::time::Duration;

use harutal_core::content::OriginIdentity;
use harutal_core::content::ProgramValue;
use harutal_core::events::{
    CompactionStatus, CompactionTrigger, ProgramOutcome, SessionEvent, ToolOutcome,
    ToolResultPayload, TurnEndReason,
};
use harutal_core::ids::{
    ApiProtocol, BaseUrl, BlockId, BlockRange, CallId, CompactionId, ModelId, ProviderId,
    SessionId, Sha256Digest, TurnId,
};
use harutal_core::tools::HostToolOutput;

use super::*;
use crate::fs::SessionDir;
use crate::projection::ProjectionEngine;

fn session_id() -> SessionId {
    "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11".parse().unwrap()
}

fn turn_id() -> TurnId {
    "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c12".parse().unwrap()
}

fn timestamp() -> jiff::Timestamp {
    "2026-01-02T03:04:05.006Z".parse().unwrap()
}

fn header() -> SessionHeader {
    SessionHeader::new(
        session_id(),
        timestamp(),
        PathBuf::from("/workspace"),
        "0.0.0",
    )
}

fn envelope(seq: u64, event: SessionEvent) -> EventEnvelope {
    EventEnvelope::new(Seq(seq), timestamp(), event)
}

fn turn_start(seq: u64) -> EventEnvelope {
    envelope(seq, SessionEvent::TurnStart { turn_id: turn_id() })
}

fn turn_end(seq: u64) -> EventEnvelope {
    envelope(
        seq,
        SessionEvent::TurnEnd {
            turn_id: turn_id(),
            reason: TurnEndReason::Complete,
        },
    )
}

fn new_log() -> (tempfile::TempDir, SessionDir, JsonlLog) {
    let temp = tempfile::tempdir().unwrap();
    let dir = SessionDir::new(temp.path().join("session"));
    dir.ensure_layout().unwrap();
    let log = JsonlLog::for_session(&dir);
    log.create(&header()).unwrap();
    (temp, dir, log)
}

fn raw_log(dir: &SessionDir, bytes: &[u8]) -> JsonlLog {
    let log = JsonlLog::for_session(dir);
    fs::write(log.path(), bytes).unwrap();
    log
}

fn event_line(envelope: &EventEnvelope) -> String {
    let mut line = serde_json::to_string(&LogRecord::Event(envelope.clone())).unwrap();
    line.push('\n');
    line
}

fn header_line(header: &SessionHeader) -> String {
    let mut line = serde_json::to_string(&LogRecord::Header(header.clone())).unwrap();
    line.push('\n');
    line
}

#[test]
fn create_writes_header_and_refuses_existing_log() {
    let temp = tempfile::tempdir().unwrap();
    let dir = SessionDir::new(temp.path().join("session"));
    dir.ensure_layout().unwrap();
    let log = JsonlLog::for_session(&dir);
    log.create(&header()).unwrap();
    let bytes = fs::read(log.path()).unwrap();
    assert!(bytes.ends_with(b"\n"));
    let first = bytes.split(|&b| b == b'\n').next().unwrap();
    let record: LogRecord = serde_json::from_slice(first).unwrap();
    assert!(matches!(record, LogRecord::Header(_)));
    assert_eq!(log.read_header().unwrap(), header());
    let error = log.create(&header()).unwrap_err();
    assert!(matches!(error, StoreError::AlreadyExists { .. }));
}

#[test]
fn append_batch_is_gap_free_and_round_trips() {
    let (_temp, _dir, log) = new_log();
    assert!(log.append_batch(&[]).unwrap().is_empty());
    let seqs = log.append_batch(&[turn_start(0), turn_end(1)]).unwrap();
    assert_eq!(seqs, vec![Seq(0), Seq(1)]);
    let prefix = log.read_valid_prefix().unwrap();
    assert!(prefix.is_intact());
    assert_eq!(prefix.events.len(), 2);
    assert_eq!(prefix.next_seq(), Seq(2));
    assert_eq!(prefix.last_seq(), Some(Seq(1)));
    assert_eq!(prefix.events[0], turn_start(0));
    assert_eq!(prefix.events[1], turn_end(1));
    assert_eq!(prefix.valid_bytes, prefix.total_bytes);
    let lines = fs::read_to_string(log.path()).unwrap();
    assert_eq!(lines.lines().count(), 3);
}

#[test]
fn append_batch_rejects_non_contiguous_batch_without_writing() {
    let (_temp, _dir, log) = new_log();
    let before = fs::read(log.path()).unwrap();
    let error = log.append_batch(&[turn_start(0), turn_end(2)]).unwrap_err();
    assert!(matches!(
        error,
        StoreError::BatchSequenceMismatch {
            expected: Seq(1),
            found: Seq(2),
            index: 1
        }
    ));
    assert_eq!(fs::read(log.path()).unwrap(), before);
    let error = log.append_batch(&[turn_start(1)]).unwrap_err();
    assert!(matches!(
        error,
        StoreError::BatchSequenceMismatch {
            expected: Seq(0),
            found: Seq(1),
            index: 0
        }
    ));
    assert_eq!(fs::read(log.path()).unwrap(), before);
}

#[test]
fn append_batch_serialization_failure_is_atomic() {
    let (_temp, _dir, log) = new_log();
    let before = fs::read(log.path()).unwrap();
    let call_id = CallId::try_new("call_1".to_owned()).unwrap();
    let bad = envelope(
        1,
        SessionEvent::ProgramEnd {
            call_id,
            outcome: ProgramOutcome::Ok {
                value: Some(ProgramValue::Float(f64::NAN)),
            },
            duration: Duration::ZERO,
        },
    );
    let error = log.append_batch(&[turn_start(0), bad]).unwrap_err();
    assert!(matches!(error, StoreError::Serialize { .. }));
    assert_eq!(fs::read(log.path()).unwrap(), before);
    log.read_valid_prefix().unwrap();
}

#[test]
fn sequence_gap_in_log_is_fatal_and_not_repairable() {
    let temp = tempfile::tempdir().unwrap();
    let dir = SessionDir::new(temp.path());
    dir.ensure_layout().unwrap();
    let mut bytes = header_line(&header());
    bytes.push_str(&event_line(&turn_start(0)));
    bytes.push_str(&event_line(&turn_end(2)));
    let log = raw_log(&dir, bytes.as_bytes());
    let error = log.read_valid_prefix().unwrap_err();
    assert!(matches!(
        error,
        StoreError::SequenceGap {
            expected: Seq(1),
            found: Seq(2),
            line: 3,
            ..
        }
    ));
    let repair = log.repair_truncated_tail().unwrap_err();
    assert!(matches!(repair, StoreError::SequenceGap { .. }));
    assert_eq!(fs::read(log.path()).unwrap(), bytes.as_bytes());
}

#[test]
fn malformed_trailing_line_is_truncated_until_explicitly_repaired() {
    let temp = tempfile::tempdir().unwrap();
    let dir = SessionDir::new(temp.path());
    dir.ensure_layout().unwrap();
    let valid_prefix = format!("{}{}", header_line(&header()), event_line(&turn_start(0)));
    let tail = "{malformed trailing line\n";
    let mut bytes = valid_prefix.clone().into_bytes();
    bytes.extend_from_slice(tail.as_bytes());
    let log = raw_log(&dir, &bytes);

    let error = log.read_valid_prefix().unwrap_err();
    assert!(error.is_repairable());
    assert!(matches!(
        error,
        StoreError::TruncatedLog {
            valid_events: 1,
            valid_bytes,
            total_bytes,
            ..
        } if valid_bytes == valid_prefix.len() as u64
            && total_bytes == bytes.len() as u64
    ));
    let scan = log.scan().unwrap();
    assert!(!scan.is_intact());
    assert_eq!(scan.events.len(), 1);
    assert_eq!(scan.valid_bytes, valid_prefix.len() as u64);
    assert!(matches!(
        scan.trailing,
        Some(TrailingCorruption::MalformedLine { line: 3, .. })
    ));
    assert_eq!(fs::read(log.path()).unwrap(), bytes);
    assert!(matches!(
        log.append_batch(&[turn_end(1)]).unwrap_err(),
        StoreError::TruncatedLog { .. }
    ));

    let artifact = log.truncated_artifact_path();
    assert_eq!(
        artifact,
        log.path().with_file_name("events.jsonl.truncated")
    );
    assert!(!artifact.exists());

    let report = log.repair_truncated_tail().unwrap();
    assert!(report.repaired);
    assert_eq!(report.removed_bytes, tail.len() as u64);
    assert_eq!(report.preserved_bytes, tail.len() as u64);
    assert_eq!(report.valid_bytes, valid_prefix.len() as u64);
    assert_eq!(report.valid_events, 1);
    assert_eq!(
        report.preserved_artifact.as_deref(),
        Some(artifact.as_path())
    );
    assert_eq!(fs::read(&artifact).unwrap(), tail.as_bytes());
    assert_eq!(fs::read(log.path()).unwrap(), valid_prefix.as_bytes());
    let prefix = log.read_valid_prefix().unwrap();
    assert!(prefix.is_intact());
    assert_eq!(prefix.events.len(), 1);
    assert_eq!(prefix.events[0], turn_start(0));

    let second = log.repair_truncated_tail().unwrap();
    assert!(!second.repaired);
    assert_eq!(second.removed_bytes, 0);
    assert_eq!(second.preserved_bytes, 0);
    assert_eq!(second.preserved_artifact, None);
    assert_eq!(fs::read(&artifact).unwrap(), tail.as_bytes());
    assert_eq!(fs::read(log.path()).unwrap(), valid_prefix.as_bytes());
    assert_eq!(log.append_batch(&[turn_end(1)]).unwrap(), vec![Seq(1)]);
}

#[test]
fn unterminated_trailing_fragment_is_truncated_until_repaired() {
    let temp = tempfile::tempdir().unwrap();
    let dir = SessionDir::new(temp.path());
    dir.ensure_layout().unwrap();
    let valid_prefix = format!("{}{}", header_line(&header()), event_line(&turn_start(0)));
    let tail = "{\"kind\":\"event\",\"seq\":1";
    let mut bytes = valid_prefix.clone().into_bytes();
    bytes.extend_from_slice(tail.as_bytes());
    let log = raw_log(&dir, &bytes);
    let error = log.read_valid_prefix().unwrap_err();
    assert!(matches!(
        error,
        StoreError::TruncatedLog {
            valid_events: 1,
            ..
        }
    ));
    let scan = log.scan().unwrap();
    assert_eq!(
        scan.trailing,
        Some(TrailingCorruption::UnterminatedFragment {
            bytes: tail.len() as u64
        })
    );
    let report = log.repair_truncated_tail().unwrap();
    assert!(report.repaired);
    let artifact = log.truncated_artifact_path();
    assert_eq!(
        report.preserved_artifact.as_deref(),
        Some(artifact.as_path())
    );
    assert_eq!(report.preserved_bytes, tail.len() as u64);
    assert_eq!(fs::read(&artifact).unwrap(), tail.as_bytes());
    assert_eq!(fs::read(log.path()).unwrap(), valid_prefix.as_bytes());
    assert_eq!(log.read_valid_prefix().unwrap().events.len(), 1);
}

#[test]
fn truncated_artifact_path_is_deterministic_sibling() {
    let log = JsonlLog::new("/data/sessions/s/events.jsonl");
    assert_eq!(
        log.truncated_artifact_path(),
        PathBuf::from("/data/sessions/s/events.jsonl.truncated")
    );
}

#[test]
fn repair_preserves_exact_non_utf8_tail_bytes_byte_for_byte() {
    let temp = tempfile::tempdir().unwrap();
    let dir = SessionDir::new(temp.path());
    dir.ensure_layout().unwrap();
    let valid_prefix = format!("{}{}", header_line(&header()), event_line(&turn_start(0)));
    let tail: &[u8] = b"\xff\xfe{\x80\x00partial";
    let mut bytes = valid_prefix.clone().into_bytes();
    bytes.extend_from_slice(tail);
    let log = raw_log(&dir, &bytes);
    assert!(matches!(
        log.read_valid_prefix().unwrap_err(),
        StoreError::TruncatedLog { .. }
    ));
    let report = log.repair_truncated_tail().unwrap();
    assert!(report.repaired);
    let artifact = log.truncated_artifact_path();
    assert_eq!(report.preserved_bytes, tail.len() as u64);
    assert_eq!(fs::read(&artifact).unwrap(), tail);
    assert_eq!(fs::read(log.path()).unwrap(), valid_prefix.as_bytes());
    assert_eq!(log.read_valid_prefix().unwrap().events.len(), 1);
}

#[test]
fn repair_refuses_to_clobber_existing_crash_artifact() {
    let temp = tempfile::tempdir().unwrap();
    let dir = SessionDir::new(temp.path());
    dir.ensure_layout().unwrap();
    let valid_prefix = format!("{}{}", header_line(&header()), event_line(&turn_start(0)));
    let tail = "{damaged tail\n";
    let mut bytes = valid_prefix.clone().into_bytes();
    bytes.extend_from_slice(tail.as_bytes());
    let log = raw_log(&dir, &bytes);
    let artifact = log.truncated_artifact_path();
    let existing: &[u8] = b"\xff\x00older crash artifact bytes";
    fs::write(&artifact, existing).unwrap();

    let error = log.repair_truncated_tail().unwrap_err();
    match error {
        StoreError::AlreadyExists { path } => assert_eq!(path, artifact),
        other => panic!("expected AlreadyExists, got {other:?}"),
    }
    assert_eq!(fs::read(&artifact).unwrap().as_slice(), existing);
    assert_eq!(fs::read(log.path()).unwrap(), bytes);
    assert!(matches!(
        log.read_valid_prefix().unwrap_err(),
        StoreError::TruncatedLog { .. }
    ));

    fs::remove_file(&artifact).unwrap();
    let report = log.repair_truncated_tail().unwrap();
    assert!(report.repaired);
    assert_eq!(fs::read(&artifact).unwrap(), tail.as_bytes());
    assert_eq!(fs::read(log.path()).unwrap(), valid_prefix.as_bytes());
}

#[test]
fn repair_resumes_when_exact_crash_artifact_already_exists() {
    let temp = tempfile::tempdir().unwrap();
    let dir = SessionDir::new(temp.path());
    dir.ensure_layout().unwrap();
    let valid_prefix = format!("{}{}", header_line(&header()), event_line(&turn_start(0)));
    let tail: &[u8] = b"\xff\xfe{damaged\n";
    let mut bytes = valid_prefix.clone().into_bytes();
    bytes.extend_from_slice(tail);
    let log = raw_log(&dir, &bytes);
    let artifact = log.truncated_artifact_path();
    // Simulate an earlier repair that durably preserved the exact tail, then crashed before
    // truncating events.jsonl.
    fs::write(&artifact, tail).unwrap();

    let report = log.repair_truncated_tail().unwrap();
    assert!(report.repaired);
    assert_eq!(
        report.preserved_artifact.as_deref(),
        Some(artifact.as_path())
    );
    assert_eq!(report.preserved_bytes, tail.len() as u64);
    assert_eq!(report.removed_bytes, tail.len() as u64);
    assert_eq!(report.valid_bytes, valid_prefix.len() as u64);
    assert_eq!(report.valid_events, 1);
    assert_eq!(fs::read(&artifact).unwrap().as_slice(), tail);
    assert_eq!(fs::read(log.path()).unwrap(), valid_prefix.as_bytes());
    assert_eq!(log.read_valid_prefix().unwrap().events[0], turn_start(0));
}

#[test]
fn existing_artifact_on_intact_log_is_a_noop() {
    let (_temp, _dir, log) = new_log();
    log.append_batch(&[turn_start(0)]).unwrap();
    let log_bytes = fs::read(log.path()).unwrap();
    let artifact = log.truncated_artifact_path();
    fs::write(&artifact, b"existing artifact bytes").unwrap();

    let report = log.repair_truncated_tail().unwrap();
    assert!(!report.repaired);
    assert_eq!(report.removed_bytes, 0);
    assert_eq!(report.preserved_bytes, 0);
    assert_eq!(report.preserved_artifact, None);
    assert_eq!(fs::read(log.path()).unwrap(), log_bytes);
    assert_eq!(fs::read(&artifact).unwrap(), b"existing artifact bytes");
}

#[test]
fn mid_log_corruption_is_fatal_and_never_repaired() {
    let temp = tempfile::tempdir().unwrap();
    let dir = SessionDir::new(temp.path());
    dir.ensure_layout().unwrap();
    let mut bytes = header_line(&header());
    bytes.push_str(&event_line(&turn_start(0)));
    bytes.push_str("{not json}\n");
    bytes.push_str(&event_line(&turn_end(2)));
    let log = raw_log(&dir, bytes.as_bytes());
    let error = log.read_valid_prefix().unwrap_err();
    assert!(matches!(error, StoreError::CorruptLog { line: 3, .. }));
    assert!(!error.is_repairable());
    assert!(matches!(
        log.scan().unwrap_err(),
        StoreError::CorruptLog { line: 3, .. }
    ));
    assert!(matches!(
        log.repair_truncated_tail().unwrap_err(),
        StoreError::CorruptLog { line: 3, .. }
    ));
    assert_eq!(fs::read(log.path()).unwrap(), bytes.as_bytes());
    assert!(!log.truncated_artifact_path().exists());
}

#[test]
fn malformed_line_before_a_trailing_fragment_is_fatal() {
    let temp = tempfile::tempdir().unwrap();
    let dir = SessionDir::new(temp.path());
    dir.ensure_layout().unwrap();
    let mut bytes = header_line(&header());
    bytes.push_str(&event_line(&turn_start(0)));
    bytes.push_str("{bad line}\n");
    bytes.push_str("{partial");
    let log = raw_log(&dir, bytes.as_bytes());
    assert!(matches!(
        log.read_valid_prefix().unwrap_err(),
        StoreError::CorruptLog { line: 3, .. }
    ));
    assert!(matches!(
        log.repair_truncated_tail().unwrap_err(),
        StoreError::CorruptLog { line: 3, .. }
    ));
    assert_eq!(fs::read(log.path()).unwrap(), bytes.as_bytes());
    assert!(!log.truncated_artifact_path().exists());
}

#[test]
fn duplicate_header_after_line_one_is_not_an_event() {
    let temp = tempfile::tempdir().unwrap();
    let dir = SessionDir::new(temp.path());
    dir.ensure_layout().unwrap();
    let bytes = format!("{}{}", header_line(&header()), header_line(&header()));
    let log = raw_log(&dir, bytes.as_bytes());
    assert!(matches!(
        log.read_valid_prefix().unwrap_err(),
        StoreError::TruncatedLog {
            valid_events: 0,
            ..
        }
    ));
}

#[test]
fn format_one_context_stats_result_without_paging_fields_opens() {
    let temp = tempfile::tempdir().unwrap();
    let dir = SessionDir::new(temp.path());
    dir.ensure_layout().unwrap();
    let event = r#"{"kind":"event","seq":0,"ts":"2026-01-02T03:04:05.006Z","type":"tool/result","data":{"call_id":"0","duration_ms":14,"outcome":{"ok":{"host_tool":{"tool":"context.stats","result":{"last_input_tokens":null,"context_window":1000000,"output_limit_tokens":128000,"effective_input_tokens":869952,"reminder_ratio":0.4,"hard_push_ratio":0.5,"enforce_ratio":0.6,"complete_ratio":0.8,"images":{"count":0,"bytes":0},"compactable":{"from":null,"to":null,"count":0,"chars":0,"tool_results":0},"summaries":{"count":0,"chars":0},"range":{"from":"block 0","to":"block 1","chars":123,"tool_results":2,"blocks":[{"id":"block 0","chars":100,"tool_results":1,"tools":{},"preview":"fs.read"}],"summaries":[]}}}}}}}"#;
    let bytes = format!("{}{event}\n", header_line(&header()));
    let log = raw_log(&dir, bytes.as_bytes());
    let prefix = log.read_valid_prefix().unwrap();
    assert_eq!(prefix.events.len(), 1);
    let SessionEvent::ToolResult {
        outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::ContextStats(stats))),
        ..
    } = &prefix.events[0].event
    else {
        panic!("expected a context.stats host tool result");
    };
    let range = stats.range.as_ref().unwrap();
    assert_eq!(range.blocks_total, 1);
    assert_eq!(range.blocks_offset, 0);
    assert!(!range.truncated);
}

#[test]
fn newer_format_opens_read_only_but_prefix_read_is_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let dir = SessionDir::new(temp.path());
    dir.ensure_layout().unwrap();
    let newer = SessionHeader::with_format(
        NonZeroU32::new(3).unwrap(),
        session_id(),
        timestamp(),
        PathBuf::from("/workspace"),
        "0.0.0",
    );
    let log = JsonlLog::for_session(&dir);
    log.create(&newer).unwrap();
    assert_eq!(log.read_header().unwrap().format.get(), 3);
    assert!(matches!(
        log.read_valid_prefix().unwrap_err(),
        StoreError::UnsupportedFormat { found, supported, .. }
            if found.get() == 3 && supported.get() == 2
    ));
    assert!(matches!(
        log.repair_truncated_tail().unwrap_err(),
        StoreError::UnsupportedFormat { .. }
    ));
}

#[test]
fn missing_or_invalid_header_is_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let dir = SessionDir::new(temp.path());
    dir.ensure_layout().unwrap();
    let log = JsonlLog::for_session(&dir);
    assert!(matches!(
        log.read_valid_prefix().unwrap_err(),
        StoreError::Io { .. }
    ));
    fs::write(log.path(), b"").unwrap();
    assert!(matches!(
        log.read_valid_prefix().unwrap_err(),
        StoreError::EmptyLog { .. }
    ));
    fs::write(log.path(), b"{not a header}").unwrap();
    assert!(matches!(
        log.read_valid_prefix().unwrap_err(),
        StoreError::InvalidHeader { .. }
    ));
    fs::write(log.path(), event_line(&turn_start(0))).unwrap();
    assert!(matches!(
        log.read_valid_prefix().unwrap_err(),
        StoreError::InvalidHeader { .. }
    ));
    fs::write(log.path(), b"{\"kind\":\"header\"}").unwrap();
    assert!(matches!(
        log.read_valid_prefix().unwrap_err(),
        StoreError::InvalidHeader { .. }
    ));
}

#[test]
fn scan_of_intact_log_has_no_trailing_corruption() {
    let (_temp, _dir, log) = new_log();
    log.append_batch(&[turn_start(0)]).unwrap();
    let prefix = log.scan().unwrap();
    assert!(prefix.is_intact());
    assert!(prefix.trailing.is_none());
    assert_eq!(prefix.valid_bytes, prefix.total_bytes);
    assert_eq!(prefix.header, header());
}

#[test]
fn image_metadata_is_written_without_raw_bytes_or_base64() {
    let (_temp, _dir, log) = new_log();
    let image_bytes = b"\x89PNG\r\n\x1a\nSENTINEL-RAW-IMAGE-BYTES";
    let digest = Sha256Digest::from_bytes(image_bytes);
    let image = harutal_core::content::ImageRef {
        sha256: digest,
        media_type: harutal_core::content::ImageMediaType::Png,
        bytes: std::num::NonZeroU64::new(image_bytes.len() as u64).unwrap(),
        width: std::num::NonZeroU32::new(16).unwrap(),
        height: std::num::NonZeroU32::new(16).unwrap(),
        name: Some("shot.png".to_owned()),
    };
    let message = envelope(
        0,
        SessionEvent::UserMessage {
            turn_id: turn_id(),
            content: vec![harutal_core::content::UserContentPart::Image(image)],
        },
    );
    log.append_batch(&[message]).unwrap();
    let written = fs::read(log.path()).unwrap();
    let text = String::from_utf8(written.clone()).unwrap();
    assert!(text.contains(&digest.to_hex()));
    assert!(text.contains("\"image\""));
    assert!(!text.contains("SENTINEL-RAW-IMAGE-BYTES"));
    assert!(!text.contains("iVBORw0KGgo"));
    assert!(!text.contains("data:image"));
    assert!(!text.contains("base64"));
    assert!(
        !written
            .windows(8)
            .any(|window| window == b"\x89PNG\r\n\x1a\n")
    );
}

#[test]
fn writer_handle_tracks_next_seq_and_validates_batches() {
    let (_temp, _dir, log) = new_log();
    let mut writer = JsonlWriter::open(log.clone()).unwrap();
    assert_eq!(writer.next_seq(), Seq(0));
    assert_eq!(
        writer.file_len(),
        fs::metadata(log.path()).unwrap().len(),
        "open tracks the on-disk prefix length"
    );
    assert_eq!(writer.log().path(), log.path());
    assert_eq!(writer.append_batch(&[turn_start(0)]).unwrap(), vec![Seq(0)]);
    assert_eq!(writer.next_seq(), Seq(1));
    assert_eq!(writer.file_len(), fs::metadata(log.path()).unwrap().len());
    assert_eq!(writer.append_batch(&[turn_end(1)]).unwrap(), vec![Seq(1)]);
    assert_eq!(writer.next_seq(), Seq(2));
    assert_eq!(writer.file_len(), fs::metadata(log.path()).unwrap().len());
    let error = writer.append_batch(&[turn_start(3)]).unwrap_err();
    assert!(matches!(
        error,
        StoreError::BatchSequenceMismatch {
            expected: Seq(2),
            found: Seq(3),
            index: 0
        }
    ));
    assert_eq!(writer.next_seq(), Seq(2));
    assert!(writer.append_batch(&[]).unwrap().is_empty());
    assert_eq!(writer.file_len(), fs::metadata(log.path()).unwrap().len());
    let prefix = log.read_valid_prefix().unwrap();
    assert_eq!(prefix.events.len(), 2);
    assert_eq!(prefix.next_seq(), Seq(2));
}

#[test]
fn suffix_read_returns_only_the_appended_events() {
    let (_temp, _dir, log) = new_log();
    log.append_batch(&[turn_start(0), turn_end(1)]).unwrap();
    let prefix = log.read_valid_prefix().unwrap();
    let mut cursor = LogCursor::after_prefix(&prefix);
    assert_eq!(cursor.next_seq(), Seq(2));
    assert_eq!(cursor.valid_bytes(), prefix.valid_bytes);

    log.append_batch(&[turn_start(2), turn_end(3), turn_start(4)])
        .unwrap();
    let suffix = log.read_suffix(cursor).unwrap();
    assert!(suffix.trailing.is_none());
    assert!(suffix.is_intact());
    assert_eq!(
        suffix.events,
        vec![turn_start(2), turn_end(3), turn_start(4)]
    );
    assert_eq!(suffix.valid_bytes, suffix.total_bytes);
    cursor.advance(&suffix);
    assert_eq!(cursor.next_seq(), Seq(5));
    assert_eq!(cursor.valid_bytes(), suffix.total_bytes);

    let unchanged = log.read_suffix(cursor).unwrap();
    assert!(unchanged.is_empty());
    assert_eq!(unchanged.valid_bytes, cursor.valid_bytes());
    assert_eq!(
        log.read_valid_prefix().unwrap().events.len(),
        5,
        "the full read still sees every event"
    );
}

#[test]
fn suffix_read_reports_a_malformed_trailing_line_with_its_line_number() {
    let (_temp, _dir, log) = new_log();
    log.append_batch(&[turn_start(0)]).unwrap();
    let cursor = LogCursor::after_prefix(&log.read_valid_prefix().unwrap());
    let valid_bytes = fs::metadata(log.path()).unwrap().len();
    let mut file = OpenOptions::new().append(true).open(log.path()).unwrap();
    file.write_all(b"{not-json\n").unwrap();
    drop(file);

    let suffix = log.read_suffix(cursor).unwrap();
    assert!(suffix.events.is_empty());
    assert_eq!(suffix.valid_bytes, valid_bytes);
    assert_eq!(suffix.total_bytes, valid_bytes + 10);
    assert_eq!(
        suffix.trailing,
        Some(TrailingCorruption::MalformedLine {
            line: 3,
            bytes: 10,
            reason: suffix_trailing_reason(&suffix),
        })
    );
    assert!(!suffix.is_intact());
}

fn suffix_trailing_reason(suffix: &LogSuffix) -> String {
    match suffix.trailing.as_ref() {
        Some(TrailingCorruption::MalformedLine { reason, .. }) => reason.clone(),
        other => panic!("expected a malformed trailing line, got {other:?}"),
    }
}

#[test]
fn suffix_read_rejects_a_cursor_that_no_longer_describes_the_file() {
    let (_temp, _dir, log) = new_log();
    log.append_batch(&[turn_start(0), turn_end(1)]).unwrap();
    let prefix = log.read_valid_prefix().unwrap();
    let cursor = LogCursor::after_prefix(&prefix);

    let mid_line = LogCursor::after_prefix(&LogPrefix {
        valid_bytes: prefix.valid_bytes - 3,
        ..prefix.clone()
    });
    assert!(matches!(
        log.read_suffix(mid_line).unwrap_err(),
        StoreError::InvalidCursor { .. }
    ));
    let before_header = LogCursor::after_prefix(&LogPrefix {
        valid_bytes: 0,
        ..prefix.clone()
    });
    assert!(matches!(
        log.read_suffix(before_header).unwrap_err(),
        StoreError::InvalidCursor { .. }
    ));
    let past_end = LogCursor::after_prefix(&LogPrefix {
        valid_bytes: prefix.total_bytes + 1,
        ..prefix
    });
    assert!(matches!(
        log.read_suffix(past_end).unwrap_err(),
        StoreError::InvalidCursor { .. }
    ));

    log.append_batch(&[turn_start(2)]).unwrap();
    assert_eq!(
        log.read_suffix(cursor).unwrap().events,
        vec![turn_start(2)],
        "the cursor still works after another append"
    );
}

#[test]
fn suffix_read_rejects_a_sequence_gap() {
    let temp = tempfile::tempdir().unwrap();
    let dir = SessionDir::new(temp.path());
    dir.ensure_layout().unwrap();
    let mut bytes = header_line(&header());
    bytes.push_str(&event_line(&turn_start(0)));
    let log = raw_log(&dir, bytes.as_bytes());
    let cursor = LogCursor::after_prefix(&log.scan().unwrap());
    let mut file = OpenOptions::new().append(true).open(log.path()).unwrap();
    file.write_all(event_line(&turn_end(2)).as_bytes()).unwrap();
    drop(file);
    assert!(matches!(
        log.read_suffix(cursor).unwrap_err(),
        StoreError::SequenceGap {
            expected,
            found,
            line: 3,
            ..
        } if expected == Seq(1) && found == Seq(2)
    ));
}

#[test]
fn header_read_takes_only_the_first_line() {
    let (_temp, _dir, log) = new_log();
    log.append_batch(&[turn_start(0)]).unwrap();
    let header = log.read_header().unwrap();
    assert_eq!(header.session_id, session_id());
    let mut bytes = fs::read(log.path()).unwrap();
    bytes.extend_from_slice(b"{not-json\n");
    fs::write(log.path(), bytes).unwrap();
    assert_eq!(
        log.read_header().unwrap().session_id,
        session_id(),
        "a damaged tail does not affect the header read"
    );
}

#[test]
fn writer_open_refuses_truncated_log_and_failed_append_poisons_handle() {
    let temp = tempfile::tempdir().unwrap();
    let dir = SessionDir::new(temp.path());
    dir.ensure_layout().unwrap();
    let valid_prefix = format!("{}{}", header_line(&header()), event_line(&turn_start(0)));
    let mut bytes = valid_prefix.into_bytes();
    bytes.extend_from_slice(b"{partial");
    let log = raw_log(&dir, &bytes);
    assert!(matches!(
        JsonlWriter::open(log.clone()).unwrap_err(),
        StoreError::TruncatedLog { .. }
    ));
    let report = log.repair_truncated_tail().unwrap();
    assert!(report.repaired);
    let mut writer = JsonlWriter::open(log.clone()).unwrap();
    assert_eq!(writer.next_seq(), Seq(1));
    fs::remove_file(log.path()).unwrap();
    assert!(matches!(
        writer.append_batch(&[turn_end(1)]).unwrap_err(),
        StoreError::Io { .. }
    ));
    assert!(matches!(
        writer.append_batch(&[turn_end(1)]).unwrap_err(),
        StoreError::Io { .. }
    ));
    log.create(&header()).unwrap();
    assert!(matches!(
        writer.append_batch(&[turn_end(1)]).unwrap_err(),
        StoreError::Io { .. }
    ));
}

fn tamper_last_event_line(log: &JsonlLog, edit: impl FnOnce(&mut serde_json::Value)) {
    let text = fs::read_to_string(log.path()).unwrap();
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let last = lines.last_mut().unwrap();
    let mut value: serde_json::Value = serde_json::from_str(last).unwrap();
    edit(&mut value);
    *last = serde_json::to_string(&value).unwrap();
    fs::write(log.path(), format!("{}\n", lines.join("\n"))).unwrap();
}

#[test]
fn new_records_carry_sha256_checksums() {
    let (_temp, _dir, log) = new_log();
    log.append_batch(&[turn_start(0), turn_end(1)]).unwrap();
    let text = fs::read_to_string(log.path()).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3);
    for line in lines {
        let value: serde_json::Value = serde_json::from_str(line).unwrap();
        let checksum = value["checksum"].as_str().unwrap();
        assert_eq!(checksum.len(), 64);
        assert!(
            checksum
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        );
    }
    let prefix = log.read_valid_prefix().unwrap();
    assert!(prefix.header.checksum().is_some());
    assert!(prefix.events.iter().all(|event| event.checksum().is_none()));
}

#[test]
fn checksum_mismatch_in_last_record_is_repairable_tail_corruption() {
    let (_temp, _dir, log) = new_log();
    log.append_batch(&[turn_start(0), turn_end(1)]).unwrap();
    tamper_last_event_line(&log, |value| {
        value["data"]["reason"] = serde_json::Value::String("error".to_owned());
    });
    let error = log.read_valid_prefix().unwrap_err();
    assert!(
        matches!(error, StoreError::TruncatedLog { .. }),
        "{error:?}"
    );
    let scan = log.scan().unwrap();
    assert_eq!(scan.events.len(), 1);
    assert!(scan.trailing.is_some());
    let artifact = log.truncated_artifact_path();
    let report = log.repair_truncated_tail().unwrap();
    assert!(report.repaired);
    assert_eq!(report.valid_events, 1);
    assert!(fs::read_to_string(artifact).unwrap().contains("checksum"));
    assert_eq!(log.read_valid_prefix().unwrap().events.len(), 1);
}

#[test]
fn checksum_mismatch_before_last_record_is_fatal_corruption() {
    let (_temp, _dir, log) = new_log();
    log.append_batch(&[turn_end(0), turn_start(1)]).unwrap();
    let text = fs::read_to_string(log.path()).unwrap();
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let mut first_event: serde_json::Value = serde_json::from_str(&lines[1]).unwrap();
    first_event["data"]["reason"] = serde_json::Value::String("error".to_owned());
    lines[1] = serde_json::to_string(&first_event).unwrap();
    fs::write(log.path(), format!("{}\n", lines.join("\n"))).unwrap();
    let error = log.read_valid_prefix().unwrap_err();
    assert!(matches!(error, StoreError::CorruptLog { .. }), "{error:?}");
    assert!(!log.truncated_artifact_path().exists());
    assert!(matches!(
        log.repair_truncated_tail().unwrap_err(),
        StoreError::CorruptLog { .. }
    ));
}

#[test]
fn missing_event_checksum_is_rejected_for_checksummed_sessions() {
    let (_temp, _dir, log) = new_log();
    log.append_batch(&[turn_start(0)]).unwrap();
    tamper_last_event_line(&log, |value| {
        value.as_object_mut().unwrap().remove("checksum");
    });
    let error = log.read_valid_prefix().unwrap_err();
    assert!(
        matches!(error, StoreError::TruncatedLog { .. }),
        "{error:?}"
    );
}

#[test]
fn tampered_header_is_rejected() {
    let (_temp, _dir, log) = new_log();
    let text = fs::read_to_string(log.path()).unwrap();
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let mut header: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
    header["workspace"] = serde_json::Value::String("/tampered".to_owned());
    lines[0] = serde_json::to_string(&header).unwrap();
    fs::write(log.path(), format!("{}\n", lines.join("\n"))).unwrap();
    let error = log.read_header().unwrap_err();
    assert!(
        matches!(error, StoreError::InvalidHeader { .. }),
        "{error:?}"
    );
    assert!(matches!(
        log.read_valid_prefix().unwrap_err(),
        StoreError::InvalidHeader { .. }
    ));
}

#[test]
fn legacy_log_without_checksums_stays_readable_and_new_appends_are_verified() {
    let temp = tempfile::tempdir().unwrap();
    let dir = SessionDir::new(temp.path().join("session"));
    dir.ensure_layout().unwrap();
    let raw = format!("{}{}", header_line(&header()), event_line(&turn_start(0)));
    let log = raw_log(&dir, raw.as_bytes());
    let prefix = log.read_valid_prefix().unwrap();
    assert_eq!(prefix.events.len(), 1);
    assert!(prefix.header.checksum().is_none());
    let cursor = LogCursor::after_prefix(&prefix);
    log.append_batch(&[turn_end(1)]).unwrap();
    let suffix = log.read_suffix(cursor).unwrap();
    assert_eq!(suffix.events.len(), 1);
    assert!(suffix.trailing.is_none());
    let text = fs::read_to_string(log.path()).unwrap();
    let last = text.lines().last().unwrap();
    assert!(serde_json::from_str::<serde_json::Value>(last).unwrap()["checksum"].is_string());
}

#[test]
fn suffix_read_reports_a_tampered_checksummed_append() {
    let (_temp, _dir, log) = new_log();
    log.append_batch(&[turn_start(0)]).unwrap();
    let cursor = LogCursor::after_prefix(&log.read_valid_prefix().unwrap());
    log.append_batch(&[turn_end(1)]).unwrap();
    tamper_last_event_line(&log, |value| {
        value["data"]["reason"] = serde_json::Value::String("error".to_owned());
    });
    let suffix = log.read_suffix(cursor).unwrap();
    assert!(suffix.trailing.is_some());
    assert!(suffix.events.is_empty());
}

#[test]
fn streaming_scan_handles_many_records() {
    let (_temp, _dir, log) = new_log();
    let events: Vec<EventEnvelope> = (0..2048).map(turn_start).collect();
    log.append_batch(&events).unwrap();
    let prefix = log.read_valid_prefix().unwrap();
    assert_eq!(prefix.events.len(), 2048);
    assert!(prefix.is_intact());
}

#[test]
fn split_after_compaction_seals_segment_and_checkpoint_reconstructs_context() {
    let (_temp, _dir, log) = new_log();
    let compaction_id: CompactionId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c16".parse().unwrap();
    let system_text = "harness prompt";
    let instructions_text = "agents";
    let events = vec![
        envelope(
            0,
            SessionEvent::SystemMessage {
                text: system_text.to_owned(),
                sha256: Sha256Digest::from_bytes(system_text.as_bytes()),
            },
        ),
        envelope(
            1,
            SessionEvent::InstructionsSnapshot {
                sha256: Sha256Digest::from_bytes(instructions_text.as_bytes()),
                files: vec![PathBuf::from("/workspace/AGENTS.md")],
                text: instructions_text.to_owned(),
            },
        ),
        turn_start(2),
        turn_end(3),
        envelope(
            4,
            SessionEvent::CompactionStart {
                compaction_id,
                trigger: CompactionTrigger::ManualComplete,
            },
        ),
        envelope(
            5,
            SessionEvent::CompactionSummary {
                compaction_id,
                block_range: BlockRange {
                    from: BlockId::new(0),
                    to: BlockId::new(0),
                },
                anchor_seq: Seq(2),
                shadowed_seqs: vec![Seq(2), Seq(3)],
                text: "summary".to_owned(),
                chars: 7,
                chars_freed: None,
                model: None,
            },
        ),
        envelope(
            6,
            SessionEvent::CompactionEnd {
                compaction_id,
                status: CompactionStatus::Ok,
            },
        ),
    ];
    log.append_batch(&events).unwrap();
    let report = log
        .split_after_compaction(5, timestamp())
        .unwrap()
        .expect("compaction-end threshold should split");
    assert_eq!(report.first_seq, Seq(0));
    assert_eq!(report.last_seq, Seq(6));
    assert_eq!(report.event_count, 7);
    assert_eq!(report.checkpoint_seq, Seq(7));
    assert!(
        log.path()
            .parent()
            .unwrap()
            .join(&report.segment_path)
            .is_file()
    );

    let active = log.read_active_prefix().unwrap();
    assert_eq!(active.header.format, SessionHeader::SEGMENTED_FORMAT);
    assert_eq!(active.events.len(), 1);
    assert_eq!(active.events[0].seq, Seq(7));
    let checkpoint = match &active.events[0].event {
        SessionEvent::ContextCheckpoint {
            source_seq, events, ..
        } => {
            assert_eq!(*source_seq, Seq(6));
            events
        }
        other => panic!("expected checkpoint event, got {other:?}"),
    };
    assert!(
        checkpoint
            .iter()
            .any(|event| matches!(event.event, SessionEvent::SystemMessage { .. }))
    );
    assert!(
        checkpoint
            .iter()
            .any(|event| matches!(event.event, SessionEvent::InstructionsSnapshot { .. }))
    );
    assert!(
        checkpoint
            .iter()
            .any(|event| matches!(event.event, SessionEvent::CompactionSummary { .. }))
    );

    let full = log.read_valid_prefix().unwrap();
    assert_eq!(full.events.len(), 8);
    assert_eq!(full.next_seq(), Seq(8));
    assert_eq!(full.last_seq(), Some(Seq(7)));
    let origin = OriginIdentity {
        provider: ProviderId::try_new("deepseek".to_owned()).unwrap(),
        base_url: BaseUrl::parse("https://api.deepseek.com/v1").unwrap(),
        model: ModelId::try_new("deepseek-v4".to_owned()).unwrap(),
        api: ApiProtocol::Responses,
        prompt_sha256: Sha256Digest::from_bytes(b"prompt"),
        sdk_sha256: Sha256Digest::from_bytes(b"sdk"),
    };
    let full_projection = ProjectionEngine::derive_model_history(&full.events, &origin, None);
    let active_projection = ProjectionEngine::derive_model_history(&active.events, &origin, None);
    assert_eq!(
        active_projection.system_prompt,
        full_projection.system_prompt
    );
    assert_eq!(
        active_projection.instructions_snapshot,
        full_projection.instructions_snapshot
    );
    assert_eq!(active_projection.items, full_projection.items);
    assert_eq!(active_projection.live_blocks, full_projection.live_blocks);
    assert_eq!(
        active_projection.live_summaries,
        full_projection.live_summaries
    );
    assert_eq!(
        active_projection.current_projected_chars,
        full_projection.current_projected_chars
    );

    log.append_batch(&[turn_start(8)]).unwrap();
    let full_after = log.read_valid_prefix().unwrap();
    assert_eq!(full_after.events.len(), 9);
    assert_eq!(full_after.last_seq(), Some(Seq(8)));
    let active_after = log.read_active_prefix().unwrap();
    assert_eq!(active_after.events.len(), 2);
    assert_eq!(active_after.events[1].seq, Seq(8));

    let second_compaction: CompactionId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c26".parse().unwrap();
    log.append_batch(&[
        turn_end(9),
        envelope(
            10,
            SessionEvent::CompactionStart {
                compaction_id: second_compaction,
                trigger: CompactionTrigger::ManualComplete,
            },
        ),
        envelope(
            11,
            SessionEvent::CompactionEnd {
                compaction_id: second_compaction,
                status: CompactionStatus::Ok,
            },
        ),
    ])
    .unwrap();
    let second = log
        .split_after_compaction(5, timestamp())
        .unwrap()
        .expect("second compaction-end threshold should split");
    assert_eq!(second.checkpoint_seq, Seq(12));
    let full_two = log.read_valid_prefix().unwrap();
    assert_eq!(full_two.events.len(), 13);
    assert_eq!(full_two.next_seq(), Seq(13));
    let active_two = log.read_active_prefix().unwrap();
    assert_eq!(active_two.events.len(), 1);
    assert_eq!(active_two.events[0].seq, Seq(12));
    let full_two_projection =
        ProjectionEngine::derive_model_history(&full_two.events, &origin, None);
    let active_two_projection =
        ProjectionEngine::derive_model_history(&active_two.events, &origin, None);
    assert_eq!(
        active_two_projection.system_prompt,
        full_two_projection.system_prompt
    );
    assert_eq!(active_two_projection.items, full_two_projection.items);

    // Routine active-context reads stay active-only even when sealed history is intact.
    let active_context = log.read_context_prefix().unwrap();
    assert!(active_context.sealed_history_error.is_none());
    assert_eq!(active_context.prefix.events.len(), 1);
    assert_eq!(active_context.prefix.events[0].seq, Seq(12));

    let segment_path = log.path().parent().unwrap().join(&second.segment_path);
    let mut damaged = fs::read(&segment_path).unwrap();
    damaged.push(b'x');
    fs::write(&segment_path, damaged).unwrap();
    assert!(matches!(
        log.read_valid_prefix().unwrap_err(),
        StoreError::CorruptSegment { .. }
    ));
    // Routine active-context loads never decompress sealed history, so a damaged segment
    // neither fails them nor reports a sealed-history error.
    let context = log.read_context_prefix().unwrap();
    assert!(context.sealed_history_error.is_none());
    assert_eq!(context.prefix.events.len(), 1);
    let context_projection =
        ProjectionEngine::derive_model_history(&context.prefix.events, &origin, None);
    assert_eq!(
        context_projection.system_prompt,
        full_two_projection.system_prompt
    );
    assert_eq!(context_projection.items, full_two_projection.items);
    // Explicit full-history context reads report the integrity failure in the fallback.
    let full_context = log.read_full_history_context_prefix().unwrap();
    assert!(full_context.sealed_history_error.is_some());
    assert_eq!(full_context.prefix.events.len(), 1);
    let active_corrupt = log.read_active_prefix().unwrap();
    assert_eq!(active_corrupt.events.len(), 1);
    let corrupt_projection =
        ProjectionEngine::derive_model_history(&active_corrupt.events, &origin, None);
    assert_eq!(
        corrupt_projection.system_prompt,
        full_two_projection.system_prompt
    );
    assert_eq!(corrupt_projection.items, full_two_projection.items);

    log.append_batch(&[turn_end(13)]).unwrap();
    let active_after_corrupt = log.read_active_prefix().unwrap();
    assert_eq!(active_after_corrupt.events.len(), 2);
    assert_eq!(active_after_corrupt.events[1].seq, Seq(13));
}

#[test]
fn read_sealed_segment_for_range_locates_history_and_reports_damage() {
    let (_temp, _dir, log) = new_log();
    let mut next = 0u64;
    let mut splits = Vec::new();
    for index in 0..3u8 {
        let compaction_id: CompactionId =
            format!("0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c{:02x}", 0x30 + index)
                .parse()
                .unwrap();
        log.append_batch(&[
            turn_start(next),
            turn_end(next + 1),
            envelope(
                next + 2,
                SessionEvent::CompactionStart {
                    compaction_id,
                    trigger: CompactionTrigger::ManualComplete,
                },
            ),
            envelope(
                next + 3,
                SessionEvent::CompactionEnd {
                    compaction_id,
                    status: CompactionStatus::Ok,
                },
            ),
        ])
        .unwrap();
        let report = log
            .split_after_compaction(4, timestamp())
            .unwrap()
            .expect("cycle should split");
        next = report.checkpoint_seq.0 + 1;
        splits.push(report);
    }
    assert_eq!((splits[0].first_seq, splits[0].last_seq), (Seq(0), Seq(3)));
    assert_eq!((splits[1].first_seq, splits[1].last_seq), (Seq(4), Seq(8)));
    assert_eq!((splits[2].first_seq, splits[2].last_seq), (Seq(9), Seq(13)));

    let oldest = log.read_sealed_segment_for_range(Seq(0), Seq(1)).unwrap();
    assert_eq!(oldest.events.first().map(|event| event.seq), Some(Seq(0)));
    assert_eq!(oldest.events.last().map(|event| event.seq), Some(Seq(3)));
    assert!(
        oldest.header.segment().is_none(),
        "oldest segment is format 1"
    );

    let middle = log.read_sealed_segment_for_range(Seq(5), Seq(6)).unwrap();
    assert_eq!(middle.events.first().map(|event| event.seq), Some(Seq(4)));
    assert_eq!(middle.events.last().map(|event| event.seq), Some(Seq(8)));
    assert_eq!(
        middle.header.segment().map(|segment| segment.index),
        Some(1)
    );

    let newest = log.read_sealed_segment_for_range(Seq(10), Seq(11)).unwrap();
    assert_eq!(newest.events.first().map(|event| event.seq), Some(Seq(9)));
    assert_eq!(newest.events.last().map(|event| event.seq), Some(Seq(13)));
    assert_eq!(
        newest.header.segment().map(|segment| segment.index),
        Some(2)
    );

    assert!(matches!(
        log.read_sealed_segment_for_range(Seq(100), Seq(100)),
        Err(StoreError::CorruptSegment { .. })
    ));

    let newest_path = log.path().parent().unwrap().join(&splits[2].segment_path);
    fs::remove_file(&newest_path).unwrap();
    assert!(matches!(
        log.read_sealed_segment_for_range(Seq(0), Seq(1)),
        Err(StoreError::CorruptSegment { .. })
    ));
    assert!(matches!(
        log.read_sealed_segment_for_range(Seq(10), Seq(11)),
        Err(StoreError::CorruptSegment { .. })
    ));
}

#[test]
fn read_sealed_segment_for_range_rejects_single_file_logs() {
    let (_temp, _dir, log) = new_log();
    log.append_batch(&[turn_start(0)]).unwrap();
    assert!(matches!(
        log.read_sealed_segment_for_range(Seq(0), Seq(0)),
        Err(StoreError::CorruptSegment { .. })
    ));
}
