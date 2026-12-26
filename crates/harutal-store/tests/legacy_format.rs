//! Regression tests for opening session logs written by previous schema versions.

use std::path::PathBuf;

use harutal_core::events::{SessionEvent, ToolOutcome, ToolResultPayload};
use harutal_core::tools::HostToolOutput;
use harutal_store::JsonlLog;

#[test]
fn legacy_format_fixture_opens_and_deserializes() {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/legacy_format/events.jsonl");
    let log = JsonlLog::new(path);
    let prefix = log.read_valid_prefix().unwrap();
    assert!(prefix.is_intact());
    assert_eq!(prefix.header.format.get(), 1);
    assert_eq!(prefix.events.len(), 4);

    let SessionEvent::ToolResult {
        outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::ContextStats(stats))),
        ..
    } = &prefix.events[1].event
    else {
        panic!("fixture must contain the legacy context.stats tool result");
    };
    let range = stats.range.as_ref().unwrap();
    assert_eq!(range.blocks_total, 2);
    assert_eq!(range.blocks_offset, 0);
    assert!(!range.truncated);
    assert_eq!(range.blocks.len(), 2);
    assert_eq!(range.blocks[0].turn_id, None);
    assert_eq!(range.blocks[0].measured_tokens, None);
    assert_eq!(stats.last_cached_input_tokens, None);
    assert_eq!(stats.protected_user_seq, None);
    assert_eq!(stats.chars_freed, None);
}
