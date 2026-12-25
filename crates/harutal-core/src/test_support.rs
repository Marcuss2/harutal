//! Deterministic primitive fixtures shared by core unit tests.

use jiff::Timestamp;
use newtype_uuid::{TypedUuid, TypedUuidKind, TypedUuidTag};
use serde_json::{Value, json};
use uuid::Uuid;

struct ProbeUuidKind;

impl TypedUuidKind for ProbeUuidKind {
    fn tag() -> TypedUuidTag {
        const TAG: TypedUuidTag = TypedUuidTag::new("m1_probe");
        TAG
    }
}

type ProbeUuid = TypedUuid<ProbeUuidKind>;

pub(crate) fn fixed_timestamp() -> Timestamp {
    "2026-01-02T03:04:05.006Z".parse().unwrap()
}

pub(crate) fn fixed_uuid(fill: u8) -> Uuid {
    Uuid::from_bytes([fill; 16])
}

pub(crate) fn raw_log_record(kind: &str, fields: &Value) -> Value {
    let mut record = json!({ "kind": kind });
    record
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    record
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixtures_are_stable() {
        assert_eq!(fixed_timestamp().to_string(), "2026-01-02T03:04:05.006Z");
        assert_eq!(fixed_uuid(7), Uuid::from_bytes([7; 16]));
        assert_eq!(
            raw_log_record(
                "event",
                &json!({ "seq": 0, "type": "turn/start", "data": {} })
            ),
            json!({ "kind": "event", "seq": 0, "type": "turn/start", "data": {} })
        );
    }

    #[test]
    fn typed_uuid_v7_spike_is_offline_and_serializable() {
        let timestamp = uuid::Timestamp::from_unix(uuid::NoContext, 1, 0);
        let id = ProbeUuid::new_v7(timestamp);
        assert_eq!(id.get_version_num(), 7);
        assert_eq!(
            serde_json::from_str::<ProbeUuid>(&serde_json::to_string(&id).unwrap()).unwrap(),
            id
        );
    }
}
