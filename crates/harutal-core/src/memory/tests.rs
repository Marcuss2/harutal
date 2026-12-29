use serde_json::json;

use super::*;
use crate::events::{EventEnvelope, SessionEvent};
use crate::ids::{BlockId, CallId, Seq, StepId};

fn key(value: &str) -> MemoryKey {
    MemoryKey::try_new(value.to_owned()).unwrap()
}

fn entry(value: &str, json_value: Value) -> MemoryEntry {
    MemoryEntry {
        key: key(value),
        value: json_value,
    }
}

fn commit(seq: u64, ops: Vec<MemoryOp>) -> EventEnvelope {
    EventEnvelope::new(
        Seq(seq),
        jiff::Timestamp::UNIX_EPOCH,
        SessionEvent::MemorySessionCommit(MemorySessionCommit {
            call_id: CallId::try_new("call".to_owned()).unwrap(),
            step_id: StepId::nil(),
            ops,
            keys: 0,
            bytes: 0,
        }),
    )
}

#[test]
fn canonical_bytes_and_depth_are_exact() {
    assert_eq!(value_bytes(&json!({"b": 1, "a": [true, null]})), 23);
    assert_eq!(value_bytes(&json!("é")), 4);
    assert_eq!(value_depth(&json!({"a": {"b": 1}})), 2);
    assert_eq!(value_depth(&json!(1)), 0);
}

#[test]
fn reducer_preserves_top_level_order_and_stamps() {
    let events = vec![
        commit(
            1,
            vec![
                MemoryOp::Set {
                    key: key("a"),
                    value: json!(1),
                },
                MemoryOp::Set {
                    key: key("b"),
                    value: json!(2),
                },
            ],
        ),
        commit(
            2,
            vec![
                MemoryOp::Delete { key: key("a") },
                MemoryOp::Set {
                    key: key("a"),
                    value: json!(3),
                },
            ],
        ),
    ];
    let state = MemoryState::from_events(&events);
    let keys: Vec<&str> = state
        .entries()
        .iter()
        .map(|entry| entry.key.as_ref())
        .collect();
    assert_eq!(keys, vec!["b", "a"]);
    assert_eq!(state.stamp(&key("a")).unwrap().seq, Seq(2));
    assert_eq!(state.stamp(&key("a")).unwrap().block, Some(BlockId::new(0)));
}

#[test]
fn diff_ops_reproduce_move_to_end() {
    let mut state = MemoryState::default();
    state.apply_commit(
        Seq(1),
        None,
        &[
            MemoryOp::Set {
                key: key("a"),
                value: json!(1),
            },
            MemoryOp::Set {
                key: key("b"),
                value: json!(2),
            },
        ],
    );
    let ops = state.diff_ops(&[entry("b", json!(2)), entry("a", json!(1))]);
    assert_eq!(
        ops,
        vec![
            MemoryOp::Delete { key: key("a") },
            MemoryOp::Set {
                key: key("a"),
                value: json!(1),
            },
        ]
    );
}
