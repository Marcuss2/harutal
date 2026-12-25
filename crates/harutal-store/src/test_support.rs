//! Raw log, blob, and temporary-directory fixtures shared by store unit tests.

use serde_json::{Value, json};
use tempfile::TempDir;

pub(crate) fn raw_header(session_id: &str) -> Value {
    json!({
        "kind": "header",
        "format": 1,
        "session_id": session_id,
        "created_at": "2026-01-02T03:04:05.006Z",
        "workspace": "/workspace",
        "app_version": "0.0.0"
    })
}

pub(crate) fn raw_event(seq: u64, event_type: &str, data: &Value) -> Value {
    json!({ "kind": "event", "seq": seq, "type": event_type, "data": data })
}

pub(crate) fn raw_log(lines: &[Value]) -> Vec<u8> {
    let mut bytes = lines
        .iter()
        .map(|line| format!("{line}\n"))
        .collect::<String>()
        .into_bytes();
    bytes.extend_from_slice(b"{malformed trailing line");
    bytes
}

pub(crate) fn temp_session_dir() -> TempDir {
    tempfile::tempdir().unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_suffix_does_not_change_valid_prefix() {
        let valid = format!("{}\n", raw_header("00000000-0000-7000-8000-000000000000"));
        let bytes = raw_log(&[raw_header("00000000-0000-7000-8000-000000000000")]);
        assert!(bytes.starts_with(valid.as_bytes()));
        assert_eq!(
            raw_event(0, "turn/start", &json!({})).get("seq"),
            Some(&json!(0))
        );
        assert!(temp_session_dir().path().is_absolute());
    }
}
